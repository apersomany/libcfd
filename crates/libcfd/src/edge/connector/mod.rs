//! EdgeConnector: edge discovery, connection establishment, retries, and
//! transport selection.

mod backoff;
mod options;
mod runtime;

use std::future::Future;
use std::sync::Arc;

use crate::edge::Error as EdgeError;
use crate::edge::discover_edges;
use crate::edge::event::Event;
#[cfg(feature = "h2-edge")]
use crate::edge::transport::h2::H2EdgeConnection;
#[cfg(quic_any)]
use crate::edge::transport::quic::QuicConnection;
use crate::error::{Error, Result};
use crate::origin::Origin;
use crate::socket::ConfigureSocket;
use crate::tunnel::Tunnel;

use options::select_transport;
pub use options::{EdgeOptions, Transport, default_configuration_json};

use backoff::retry_delay;
use runtime::{EdgeConnection, EdgeRunParameters, ServeAttempt};

/// Orchestrates edge discovery, connection establishment, retries, and
/// transport selection for a tunnel.
#[derive(Debug, Clone)]
pub struct EdgeConnector {
    options: EdgeOptions,
}

impl EdgeConnector {
    /// Creates a connector from the given options.
    pub fn new(options: EdgeOptions) -> Self {
        Self { options }
    }

    /// The options this connector was created with.
    pub fn options(&self) -> &EdgeOptions {
        &self.options
    }

    /// Runs the tunnel until `shutdown` resolves or a permanent error occurs,
    /// reconnecting with exponential backoff on connection loss.
    ///
    /// Requires an active Tokio runtime with I/O and time enabled for edge
    /// sockets, timers, and internal tasks. Origin dispatch is synchronous;
    /// consumers schedule any asynchronous origin work themselves and must
    /// not block inside handlers.
    ///
    /// # Cancellation
    ///
    /// Resolving `shutdown` before a connection is up returns immediately.
    /// Once connected, libcfd asks the edge to unregister the connection and
    /// keeps serving until the edge confirms, since the edge routes requests
    /// to it until then. It then waits for in-flight requests and closes the
    /// connection. [`EdgeOptions::grace_period`] limits each of these steps;
    /// the shutdown as a whole has no fixed limit.
    ///
    /// Dropping the future closes the connection and stops libcfd's own tasks
    /// at once, without unregistering. Tasks you spawned for origin work keep
    /// running either way.
    pub async fn run(
        &self,
        tunnel: Tunnel,
        origin: Origin,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<()> {
        let shutdown_flag = Arc::new(Event::new());
        tokio::pin!(shutdown);
        let tunnel = Arc::new(tunnel);
        let origin = Arc::new(origin);

        let on_connected_once: Option<Arc<dyn Fn() + Send + Sync>> =
            self.options.on_connected.as_ref().map(|cb| {
                let cb = cb.clone();
                let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
                Arc::new(move || {
                    if !fired.swap(true, std::sync::atomic::Ordering::AcqRel) {
                        cb();
                    }
                }) as Arc<dyn Fn() + Send + Sync>
            });

        let count = self.options.ha_connections.max(1);
        if count == 1 {
            let worker = run_connection_worker(
                self.options.clone(),
                tunnel,
                origin,
                shutdown_flag.clone(),
                0,
                on_connected_once,
            );
            tokio::pin!(worker);
            return tokio::select! {
                _ = &mut shutdown => {
                    shutdown_flag.fire();
                    worker.await
                }
                result = &mut worker => result,
            };
        }

        let mut set = tokio::task::JoinSet::new();
        for conn_index in 0..count {
            set.spawn(run_connection_worker(
                self.options.clone(),
                tunnel.clone(),
                origin.clone(),
                shutdown_flag.clone(),
                conn_index,
                on_connected_once.clone(),
            ));
        }

        let mut first_error: Option<Error> = None;
        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    shutdown_flag.fire();
                    break;
                }
                joined = set.join_next() => {
                    match joined {
                        Some(Ok(Ok(()))) => {}
                        Some(Ok(Err(e))) => {
                            first_error.get_or_insert(e);
                            shutdown_flag.fire();
                            break;
                        }
                        Some(Err(join_err)) => {
                            tracing::warn!("edge worker task panicked: {join_err}");
                            shutdown_flag.fire();
                            break;
                        }
                        None => break,
                    }
                }
            }
        }

        while let Some(joined) = set.join_next().await {
            if let Ok(Err(e)) = joined {
                first_error.get_or_insert(e);
            }
        }

        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

async fn run_connection_worker(
    options: EdgeOptions,
    tunnel: Arc<Tunnel>,
    origin: Arc<Origin>,
    shutdown_flag: Arc<Event>,
    conn_index: u8,
    on_connected: Option<Arc<dyn Fn() + Send + Sync>>,
) -> Result<()> {
    #[cfg(quic_any)]
    let mut quic_failures: u8 = 0;
    #[cfg(not(quic_any))]
    let quic_failures: u8 = 0;
    let mut attempt: u32 = 0;

    loop {
        if shutdown_flag.is_fired() {
            return Ok(());
        }
        let transport = select_transport(
            options.transport,
            quic_failures,
            options.maximum_quic_failures,
        );
        // A named tunnel's credentials can carry an Endpoint that acts as the region (cloudflared treats region and endpoint interchangeably).
        let region = options.region.clone().or_else(|| tunnel.region_override());
        let discovery = tokio::select! {
            _ = shutdown_flag.notified() => return Ok(()),
            result = discover_edges(
                region.as_deref(),
                options.edge_ip_version.as_deref(),
                options.configure_socket.as_ref(),
            ) => result,
        };
        let edges = match discovery {
            Ok(edges) => edges,
            Err(e) => {
                // Discovery failure is retryable: cloudflared keeps retrying rather than aborting the run.
                tracing::warn!(conn_index, "edge discovery failed, retrying: {e}");
                attempt = attempt.saturating_add(1);
                let delay = retry_delay(attempt, options.backoff);
                tracing::debug!(conn_index, attempt, ?delay, "retrying edge discovery");
                tokio::select! {
                    _ = shutdown_flag.notified() => return Ok(()),
                    _ = tokio::time::sleep(delay) => {}
                }
                continue;
            }
        };
        let offset = if edges.is_empty() {
            0
        } else {
            (conn_index as usize) % edges.len()
        };
        for i in 0..edges.len() {
            if shutdown_flag.is_fired() {
                return Ok(());
            }
            let edge = &edges[(i + offset) % edges.len()];
            let established = tokio::select! {
                _ = shutdown_flag.notified() => return Ok(()),
                result = build_connection(
                    transport,
                    edge.address,
                    options.ca_certificate_pem.as_deref(),
                    options.configure_socket.as_ref(),
                    options.connect_timeout,
                ) => result,
            };
            let attempt_result = match established {
                Ok(connection) => {
                    connection
                        .run(EdgeRunParameters {
                            edge: edge.address,
                            tunnel: tunnel.clone(),
                            origin: origin.clone(),
                            shutdown: shutdown_flag.clone(),
                            configuration_json: options.configuration_json.clone(),
                            grace_period: options.grace_period,
                            attempt,
                            conn_index,
                            on_remote_configuration: options.on_remote_configuration.clone(),
                            on_connected: on_connected.clone(),
                        })
                        .await
                }
                Err(error) => ServeAttempt::failed(error),
            };
            if shutdown_flag.is_fired() {
                return Ok(());
            }
            let ServeAttempt {
                result,
                registered_at,
                quic_timed_out,
            } = attempt_result;
            #[cfg(not(quic_any))]
            let _ = quic_timed_out;
            match result {
                Ok(()) => return Ok(()),
                Err(Error::Edge(EdgeError::DuplicateConnection(_))) => {
                    tracing::warn!(conn_index, address = %edge.address, "duplicate connection, trying next edge");
                    continue;
                }
                Err(error) if error.is_permanent() => return Err(error),
                Err(error) => {
                    tracing::warn!(conn_index, address = %edge.address, ?transport, "edge connection failed: {error}");
                }
            }
            let healthy = registered_at
                .is_some_and(|registered_at| registered_at.elapsed() >= options.grace_period);
            if healthy {
                attempt = 0;
                tracing::debug!(
                    conn_index,
                    "reconnect backoff reset after a healthy connection period"
                );
            }
            #[cfg(quic_any)]
            if transport == Transport::Quic {
                quic_failures = if healthy {
                    0
                } else if quic_timed_out {
                    // An idle timeout means UDP is being dropped, so fall
                    // back at once, as cloudflared does.
                    options.maximum_quic_failures
                } else {
                    quic_failures.saturating_add(1)
                };
                let next = select_transport(
                    options.transport,
                    quic_failures,
                    options.maximum_quic_failures,
                );
                if next != Transport::Quic {
                    tracing::info!(
                        conn_index,
                        quic_failures,
                        "falling back from QUIC to HTTP/2"
                    );
                    break;
                }
            }
        }
        attempt = attempt.saturating_add(1);
        let delay = retry_delay(attempt, options.backoff);
        tracing::debug!(
            conn_index,
            attempt,
            ?delay,
            "reconnecting after edge failure"
        );
        tokio::select! {
            _ = shutdown_flag.notified() => return Ok(()),
            _ = tokio::time::sleep(delay) => {}
        }
    }
}

/// Establishes a connection for a transport and boxes it behind the
/// [`EdgeConnection`] abstraction.
async fn build_connection(
    transport: Transport,
    edge: std::net::SocketAddr,
    ca_certificate_pem: Option<&[u8]>,
    configure_socket: Option<&ConfigureSocket>,
    connect_timeout: std::time::Duration,
) -> Result<Box<dyn EdgeConnection>> {
    match transport {
        #[cfg(quic_any)]
        Transport::Quic => {
            let connection = tokio::time::timeout(
                connect_timeout,
                QuicConnection::connect(edge, ca_certificate_pem, configure_socket),
            )
            .await
            .map_err(|_| Error::quic("edge connection timed out"))??;
            Ok(Box::new(connection))
        }
        #[cfg(feature = "h2-edge")]
        Transport::H2 => {
            let connection = tokio::time::timeout(
                connect_timeout,
                H2EdgeConnection::connect(edge, ca_certificate_pem, configure_socket),
            )
            .await
            .map_err(|_| Error::h2("edge connection timed out"))??;
            Ok(Box::new(connection))
        }
        #[cfg(all(quic_any, feature = "h2-edge"))]
        Transport::Auto => unreachable!("transport selection resolves auto before connecting"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::socket::{SocketKind, SocketPurpose};

    async fn socket_seen_by_callback(transport: Transport) -> (SocketKind, SocketPurpose) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let configure: ConfigureSocket = {
            let seen = seen.clone();
            Arc::new(move |socket| {
                seen.lock().unwrap().push((socket.kind(), socket.purpose()));
                Err(std::io::Error::other("refused"))
            })
        };

        let result = build_connection(
            transport,
            "127.0.0.1:9".parse().unwrap(),
            None,
            Some(&configure),
            Duration::from_secs(5),
        )
        .await;

        assert!(
            result.is_err(),
            "the callback's error should fail the connection"
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        seen[0]
    }

    #[cfg(quic_any)]
    #[tokio::test]
    async fn quic_edge_socket_goes_through_configure_socket() {
        assert_eq!(
            socket_seen_by_callback(Transport::Quic).await,
            (SocketKind::Udp, SocketPurpose::Edge)
        );
    }

    #[cfg(feature = "h2-edge")]
    #[tokio::test]
    async fn h2_edge_socket_goes_through_configure_socket() {
        assert_eq!(
            socket_seen_by_callback(Transport::H2).await,
            (SocketKind::Tcp, SocketPurpose::Edge)
        );
    }
}
