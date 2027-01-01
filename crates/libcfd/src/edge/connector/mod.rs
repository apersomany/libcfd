//! EdgeConnector: edge discovery, connection establishment, retries, and
//! transport selection.

mod backoff;
mod options;
mod runtime;

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::edge::Error as EdgeError;
use crate::edge::configuration::EdgeConfigurationHandler;
use crate::edge::discover_edges;
use crate::edge::discovery::EdgeAddress;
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
use runtime::{ActiveConnectionTracker, EdgeConnection, EdgeRunParameters, ServeAttempt};

const DISCOVERY_CACHE_TTL: Duration = Duration::from_secs(30);

struct CachedEdges {
    edges: Arc<[EdgeAddress]>,
    fetched_at: Instant,
}

/// Coordinates edge DNS discovery across HA workers so startup resolves once
/// and reconnects share a fresh cached edge ordering.
pub(crate) struct EdgeDiscoveryCoordinator {
    cache: tokio::sync::Mutex<Option<CachedEdges>>,
    ttl: Duration,
}

impl EdgeDiscoveryCoordinator {
    pub(crate) fn new(ttl: Duration) -> Self {
        Self {
            cache: tokio::sync::Mutex::new(None),
            ttl,
        }
    }

    pub(crate) async fn edges(
        &self,
        edge_addresses: &[std::net::SocketAddr],
        region: Option<&str>,
        ip_version: Option<&str>,
        configure_socket: Option<&ConfigureSocket>,
    ) -> Result<Arc<[EdgeAddress]>> {
        let mut cache = self.cache.lock().await;
        if let Some(ref cached) = *cache
            && cached.fetched_at.elapsed() < self.ttl
        {
            return Ok(Arc::clone(&cached.edges));
        }
        let edges: Arc<[EdgeAddress]> =
            discover_edges(edge_addresses, region, ip_version, configure_socket)
                .await?
                .into();
        *cache = Some(CachedEdges {
            edges: Arc::clone(&edges),
            fetched_at: Instant::now(),
        });
        Ok(edges)
    }
}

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
        if !self.options.edge_addresses.is_empty() && self.options.region.is_some() {
            return Err(EdgeError::EdgeDiscovery(
                "`edge_addresses` and `region` options are mutually exclusive".into(),
            )
            .into());
        }

        let shutdown_flag = Arc::new(Event::new());
        let tunnel = Arc::new(tunnel);
        let origin = Arc::new(origin);
        let configuration_handler = Arc::new(EdgeConfigurationHandler::new(
            self.options.on_remote_configuration.clone(),
        ));
        let connection_tracker = Arc::new(ActiveConnectionTracker::new(
            self.options.on_connected.clone(),
        ));
        let discovery = Arc::new(EdgeDiscoveryCoordinator::new(DISCOVERY_CACHE_TTL));

        let count = self.options.effective_ha_connections();
        run_ha_workers(count, shutdown, shutdown_flag.clone(), move |conn_index| {
            run_connection_worker(
                self.options.clone(),
                tunnel.clone(),
                origin.clone(),
                shutdown_flag.clone(),
                conn_index,
                configuration_handler.clone(),
                connection_tracker.clone(),
                discovery.clone(),
            )
        })
        .await
    }
}

async fn run_ha_workers<F, Fut>(
    count: u8,
    shutdown: impl Future<Output = ()> + Send + 'static,
    shutdown_flag: Arc<Event>,
    mut make_worker: F,
) -> Result<()>
where
    F: FnMut(u8) -> Fut,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    tokio::pin!(shutdown);
    let count = count.max(1);
    if count == 1 {
        let worker = make_worker(0);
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
        set.spawn(make_worker(conn_index));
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
                    Some(Ok(Err(error))) => {
                        first_error.get_or_insert(error);
                        shutdown_flag.fire();
                        break;
                    }
                    Some(Err(join_err)) => {
                        tracing::warn!("edge worker task failed: {join_err}");
                        first_error.get_or_insert_with(|| Error::worker_panic(join_err.to_string()));
                        shutdown_flag.fire();
                        break;
                    }
                    None => break,
                }
            }
        }
    }

    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                first_error.get_or_insert(error);
            }
            Err(join_err) => {
                tracing::warn!("edge worker task failed during shutdown: {join_err}");
                first_error.get_or_insert_with(|| Error::worker_panic(join_err.to_string()));
            }
        }
    }

    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_connection_worker(
    options: EdgeOptions,
    tunnel: Arc<Tunnel>,
    origin: Arc<Origin>,
    shutdown_flag: Arc<Event>,
    conn_index: u8,
    configuration_handler: Arc<EdgeConfigurationHandler>,
    connection_tracker: Arc<ActiveConnectionTracker>,
    discovery: Arc<EdgeDiscoveryCoordinator>,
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
        let resolved = tokio::select! {
            _ = shutdown_flag.notified() => return Ok(()),
            result = discovery.edges(
                &options.edge_addresses,
                region.as_deref(),
                options.edge_ip_version.as_deref(),
                options.configure_socket.as_ref(),
            ) => result,
        };
        let edges = match resolved {
            Ok(edges) => edges,
            // Retrying cannot fix an incompatible list of pre-resolved addresses.
            Err(error) if !options.edge_addresses.is_empty() => return Err(error),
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
        let offset = (conn_index as usize) % edges.len();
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
                    options.load_system_roots,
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
                            configuration_handler: configuration_handler.clone(),
                            connection_tracker: connection_tracker.clone(),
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

    #[tokio::test]
    async fn ha_workers_shutdown_drains_all_workers() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let shutdown_flag = Arc::new(Event::new());
        let started = Arc::new(AtomicUsize::new(0));
        let drained = Arc::new(AtomicUsize::new(0));
        let trigger = Arc::new(tokio::sync::Notify::new());

        let result = run_ha_workers(
            4,
            {
                let trigger = trigger.clone();
                let started = started.clone();
                async move {
                    while started.load(Ordering::SeqCst) < 4 {
                        tokio::task::yield_now().await;
                    }
                    trigger.notified().await;
                }
            },
            shutdown_flag.clone(),
            {
                let started = started.clone();
                let drained = drained.clone();
                let shutdown_flag = shutdown_flag.clone();
                let trigger = trigger.clone();
                move |_conn_index| {
                    let started = started.clone();
                    let drained = drained.clone();
                    let shutdown_flag = shutdown_flag.clone();
                    let trigger = trigger.clone();
                    async move {
                        if started.fetch_add(1, Ordering::SeqCst) == 3 {
                            trigger.notify_one();
                        }
                        shutdown_flag.notified().await;
                        drained.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }
                }
            },
        )
        .await;

        assert!(result.is_ok(), "clean shutdown should return Ok(())");
        assert_eq!(drained.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn ha_workers_propagate_permanent_error_and_shut_down_peers() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let shutdown_flag = Arc::new(Event::new());
        let drained = Arc::new(AtomicUsize::new(0));

        let result = run_ha_workers(4, std::future::pending::<()>(), shutdown_flag.clone(), {
            let drained = drained.clone();
            let shutdown_flag = shutdown_flag.clone();
            move |conn_index| {
                let drained = drained.clone();
                let shutdown_flag = shutdown_flag.clone();
                async move {
                    if conn_index == 2 {
                        return Err(Error::registration(
                            libcfd_rpc::tunnel::RegistrationFailure::Permanent(
                                "unauthorized".into(),
                            ),
                        ));
                    }
                    shutdown_flag.notified().await;
                    drained.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            }
        })
        .await;

        assert!(matches!(
            result,
            Err(Error::Edge(EdgeError::Registration(
                libcfd_rpc::tunnel::RegistrationFailure::Permanent(_)
            )))
        ));
        assert_eq!(drained.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn ha_workers_propagate_worker_panic_as_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let shutdown_flag = Arc::new(Event::new());
        let drained = Arc::new(AtomicUsize::new(0));

        let result = run_ha_workers(4, std::future::pending::<()>(), shutdown_flag.clone(), {
            let drained = drained.clone();
            let shutdown_flag = shutdown_flag.clone();
            move |conn_index| {
                let drained = drained.clone();
                let shutdown_flag = shutdown_flag.clone();
                async move {
                    if conn_index == 1 {
                        panic!("worker exploded");
                    }
                    shutdown_flag.notified().await;
                    drained.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            }
        })
        .await;

        assert!(
            matches!(result, Err(Error::Edge(EdgeError::WorkerPanic(_)))),
            "worker panic must return Err, got {result:?}"
        );
        assert_eq!(drained.load(Ordering::SeqCst), 3);
    }
}
