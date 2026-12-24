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

    /// The configured edge region, or the `Endpoint` that named tunnel
    /// credentials can carry, which acts as one.
    fn region(&self, tunnel: &Tunnel) -> Option<String> {
        self.options
            .region
            .clone()
            .filter(|region| !region.is_empty())
            .or_else(|| tunnel.region_override())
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
        if !self.options.edge_addresses.is_empty() && self.options.region.is_some() {
            return Err(EdgeError::EdgeDiscovery(
                "`edge_addresses` and `region` options are mutually exclusive".into(),
            )
            .into());
        }

        // An id that is not a UUID can never register, so fail before connecting.
        tunnel.tunnel_identifier_bytes()?;
        let shutdown_flag = Arc::new(Event::new());
        tokio::pin!(shutdown);
        let tunnel = Arc::new(tunnel);
        let origin = Arc::new(origin);
        #[cfg(quic_any)]
        let mut quic_failures: u8 = 0;
        #[cfg(not(quic_any))]
        let quic_failures: u8 = 0;
        let mut attempt: u32 = 0;

        loop {
            let transport = select_transport(
                self.options.transport,
                quic_failures,
                self.options.maximum_quic_failures,
            );
            let region = self.region(&tunnel);
            let discovery = tokio::select! {
                _ = &mut shutdown => return Ok(()),
                result = discover_edges(
                    &self.options.edge_addresses,
                    region.as_deref(),
                    self.options.edge_ip_version.as_deref(),
                    self.options.configure_socket.as_ref(),
                ) => result,
            };
            let edges = match discovery {
                Ok(edges) => edges,
                // Retrying cannot fix an incompatible list of pre-resolved addresses.
                Err(error) if !self.options.edge_addresses.is_empty() => return Err(error),
                Err(error) => {
                    // Discovery failure is retryable; cloudflared keeps retrying rather than aborting.
                    tracing::warn!("edge discovery failed, retrying: {error}");
                    attempt = attempt.saturating_add(1);
                    let delay = retry_delay(attempt, self.options.backoff);
                    tracing::debug!(attempt, ?delay, "retrying edge discovery");
                    tokio::select! {
                        _ = &mut shutdown => return Ok(()),
                        _ = tokio::time::sleep(delay) => {}
                    }
                    continue;
                }
            };
            for edge in &edges {
                let established = tokio::select! {
                    _ = &mut shutdown => return Ok(()),
                    result = build_connection(
                        transport,
                        edge.address,
                        self.options.load_system_roots,
                        self.options.ca_certificate_pem.as_deref(),
                        self.options.configure_socket.as_ref(),
                        self.options.connect_timeout,
                    ) => result,
                };
                let attempt_result = match established {
                    Ok(connection) => {
                        let run = connection.run(EdgeRunParameters {
                            edge: edge.address,
                            tunnel: tunnel.clone(),
                            origin: origin.clone(),
                            shutdown: shutdown_flag.clone(),
                            configuration_json: self.options.configuration_json.clone(),
                            grace_period: self.options.grace_period,
                            attempt,
                            on_remote_configuration: self.options.on_remote_configuration.clone(),
                            on_connected: self.options.on_connected.clone(),
                        });
                        tokio::pin!(run);
                        tokio::select! {
                            _ = &mut shutdown => {
                                shutdown_flag.fire();
                                run.await
                            }
                            result = &mut run => result,
                        }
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
                        tracing::warn!(address = %edge.address, "duplicate connection, trying next edge");
                        continue;
                    }
                    Err(error) if error.is_permanent() => return Err(error),
                    Err(error) => {
                        tracing::warn!(address = %edge.address, ?transport, "edge connection failed: {error}");
                    }
                }
                let healthy = registered_at.is_some_and(|registered_at| {
                    registered_at.elapsed() >= self.options.grace_period
                });
                if healthy {
                    attempt = 0;
                    tracing::debug!("reconnect backoff reset after a healthy connection period");
                }
                #[cfg(quic_any)]
                if transport == Transport::Quic {
                    quic_failures = if healthy {
                        0
                    } else if quic_timed_out {
                        // An idle timeout means UDP is being dropped, so fall
                        // back at once, as cloudflared does.
                        self.options.maximum_quic_failures
                    } else {
                        quic_failures.saturating_add(1)
                    };
                    let next = select_transport(
                        self.options.transport,
                        quic_failures,
                        self.options.maximum_quic_failures,
                    );
                    if next != Transport::Quic {
                        tracing::info!(quic_failures, "falling back from QUIC to HTTP/2");
                        break;
                    }
                }
            }
            attempt = attempt.saturating_add(1);
            let delay = retry_delay(attempt, self.options.backoff);
            tracing::debug!(attempt, ?delay, "reconnecting after edge failure");
            tokio::select! {
                _ = &mut shutdown => return Ok(()),
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }
}

/// Establishes a connection for a transport and boxes it behind the
/// [`EdgeConnection`] abstraction.
async fn build_connection(
    transport: Transport,
    edge: std::net::SocketAddr,
    load_system_roots: bool,
    ca_certificate_pem: Option<&[u8]>,
    configure_socket: Option<&ConfigureSocket>,
    connect_timeout: std::time::Duration,
) -> Result<Box<dyn EdgeConnection>> {
    match transport {
        #[cfg(quic_any)]
        Transport::Quic => {
            let connection = tokio::time::timeout(
                connect_timeout,
                QuicConnection::connect(
                    edge,
                    load_system_roots,
                    ca_certificate_pem,
                    configure_socket,
                ),
            )
            .await
            .map_err(|_| Error::quic("edge connection timed out"))??;
            Ok(Box::new(connection))
        }
        #[cfg(feature = "h2-edge")]
        Transport::H2 => {
            let connection = tokio::time::timeout(
                connect_timeout,
                H2EdgeConnection::connect(
                    edge,
                    load_system_roots,
                    ca_certificate_pem,
                    configure_socket,
                ),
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
            true,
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

    /// A tunnel id that is not a UUID can never register, so the run must end
    /// with an error instead of reconnecting forever.
    #[tokio::test]
    async fn run_fails_on_an_invalid_tunnel_identifier() {
        #[cfg(feature = "quick-tunnel")]
        let tunnel = {
            let mut tunnel = crate::tunnel::sample_quick_tunnel();
            tunnel.tunnel_identifier = "not-a-uuid".into();
            Tunnel::quick(tunnel)
        };
        #[cfg(not(feature = "quick-tunnel"))]
        let tunnel = Tunnel::named(crate::tunnel::NamedTunnel {
            account_tag: "tag".into(),
            tunnel_secret: b"secret".to_vec(),
            tunnel_identifier: "not-a-uuid".into(),
            endpoint: None,
        });
        let origin = Origin::http(|_: crate::Request, _: crate::HttpResponder| {});

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            EdgeConnector::new(EdgeOptions::default()).run(tunnel, origin, std::future::pending()),
        )
        .await
        .expect("the run kept retrying");

        assert!(
            matches!(
                result,
                Err(Error::Tunnel(
                    crate::tunnel::Error::InvalidTunnelIdentifier(_)
                ))
            ),
            "{result:?}"
        );
    }

    #[cfg(feature = "named-tunnel")]
    #[test]
    fn empty_region_option_keeps_the_credentials_endpoint() {
        let tunnel = Tunnel::named(crate::tunnel::NamedTunnel {
            account_tag: "tag".into(),
            tunnel_secret: b"secret".to_vec(),
            tunnel_identifier: "550e8400-e29b-41d4-a716-446655440000".into(),
            endpoint: Some("us".into()),
        });
        let region = |region: Option<&str>| {
            EdgeConnector::new(EdgeOptions {
                region: region.map(str::to_string),
                ..EdgeOptions::default()
            })
            .region(&tunnel)
        };
        assert_eq!(region(None).as_deref(), Some("us"));
        assert_eq!(region(Some("")).as_deref(), Some("us"));
        assert_eq!(region(Some("eu")).as_deref(), Some("eu"));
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
