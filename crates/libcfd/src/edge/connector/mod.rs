//! EdgeConnector: edge discovery, connection establishment, retries, and
//! transport selection.

mod backoff;
mod options;
mod runtime;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;

use crate::edge::Error as EdgeError;
use crate::edge::configuration::EdgeConfigurationHandler;
use crate::edge::event::Event;
#[cfg(feature = "h2-edge")]
use crate::edge::transport::h2::H2EdgeConnection;
#[cfg(quic_any)]
use crate::edge::transport::quic::QuicConnection;
use crate::edge::{EdgeAddress, discover_edges};
use crate::error::{Error, Result};
use crate::origin::Origin;
use crate::socket::ConfigureSocket;
use crate::tunnel::Tunnel;

use options::select_transport;
pub use options::{EdgeOptions, Transport, default_configuration_json};

use backoff::retry_delay;
use runtime::{EdgeConnection, EdgeRunParameters, ServeAttempt};

/// How often a registration the edge rejects as unauthorized is tried again.
/// The credentials of a new tunnel take a moment to reach every edge server;
/// with the default backoff this allows for up to a minute.
const MAXIMUM_UNAUTHORIZED_RETRIES: u32 = 5;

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
        let region = self.region(&tunnel);
        let discover = || {
            discover_edges(
                &self.options.edge_addresses,
                region.as_deref(),
                self.options.edge_ip_version.as_deref(),
                self.options.configure_socket.as_ref(),
            )
        };
        let connect = |transport, address| {
            build_connection(
                transport,
                address,
                self.options.load_system_roots,
                self.options.ca_certificate_pem.as_deref(),
                self.options.configure_socket.as_ref(),
                self.options.connect_timeout,
            )
        };
        self.run_on(discover, connect, tunnel, origin, shutdown)
            .await
    }

    /// Runs the tunnel over `connect` on the edge addresses `discover`
    /// returns, asking for them again each time all of them have failed.
    async fn run_on<D, C>(
        &self,
        discover: impl Fn() -> D,
        connect: impl Fn(Transport, SocketAddr) -> C,
        tunnel: Tunnel,
        origin: Origin,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<()>
    where
        D: Future<Output = Result<Vec<EdgeAddress>>>,
        C: Future<Output = Result<Box<dyn EdgeConnection>>>,
    {
        let shutdown_flag = Arc::new(Event::new());
        tokio::pin!(shutdown);
        let tunnel = Arc::new(tunnel);
        let origin = Arc::new(origin);
        let configuration_handler = Arc::new(EdgeConfigurationHandler::new(
            self.options.on_remote_configuration.clone(),
        ));
        #[cfg(quic_any)]
        let mut quic_failures: u8 = 0;
        // Whether a QUIC connection has registered during this run.
        #[cfg(quic_any)]
        let mut quic_works = false;
        #[cfg(not(quic_any))]
        let quic_failures: u8 = 0;
        let mut attempt: u32 = 0;
        let mut unauthorized_retries: u32 = 0;

        loop {
            let transport = select_transport(
                self.options.transport,
                quic_failures,
                self.options.maximum_quic_failures,
            );
            let discovery = tokio::select! {
                _ = &mut shutdown => return Ok(()),
                result = discover() => result,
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
            for (index, edge) in edges.iter().enumerate() {
                let established = tokio::select! {
                    _ = &mut shutdown => return Ok(()),
                    result = connect(transport, edge.address) => result,
                };
                let edge_answered = established.is_ok();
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
                            configuration_handler: configuration_handler.clone(),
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
                // The edge turned the connection away for a reason that has nothing to do with QUIC.
                let mut rejected = false;
                match result {
                    Ok(()) => return Ok(()),
                    Err(Error::Edge(EdgeError::DuplicateConnection(_))) => {
                        tracing::warn!(address = %edge.address, "duplicate connection, trying next edge");
                        rejected = true;
                    }
                    Err(error)
                        if error.is_unauthorized()
                            && unauthorized_retries < MAXIMUM_UNAUTHORIZED_RETRIES =>
                    {
                        unauthorized_retries += 1;
                        rejected = true;
                        tracing::warn!(address = %edge.address, "edge does not know the tunnel yet, retrying: {error}");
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
                    quic_works |= registered_at.is_some();
                }
                #[cfg(quic_any)]
                if transport == Transport::Quic && !rejected {
                    quic_failures = if healthy {
                        0
                    } else if quic_timed_out && !quic_works {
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
                } else if quic_works && !rejected {
                    // QUIC worked before the fallback. If HTTP/2 cannot connect
                    // either, the network was down, so QUIC is not to blame.
                    // Otherwise try QUIC once each time an HTTP/2 connection ends.
                    quic_failures = if registered_at.is_some() {
                        self.options.maximum_quic_failures.saturating_sub(1)
                    } else {
                        0
                    };
                    tracing::info!("returning from HTTP/2 to QUIC");
                    break;
                }
                #[cfg(not(quic_any))]
                let _ = rejected;
                // An address that cannot be reached is skipped at once. An edge that answers and
                // then fails the connection would do so on every address, so wait in between.
                if edge_answered && !healthy && index + 1 < edges.len() {
                    attempt = attempt.saturating_add(1);
                    let delay = retry_delay(attempt, self.options.backoff);
                    tracing::debug!(
                        attempt,
                        ?delay,
                        "trying the next edge address after a delay"
                    );
                    tokio::select! {
                        _ = &mut shutdown => return Ok(()),
                        _ = tokio::time::sleep(delay) => {}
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
    edge: SocketAddr,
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

    /// An edge connection whose registration the edge rejects.
    #[cfg(feature = "quick-tunnel")]
    struct FailingConnection(libcfd_rpc::tunnel::RegistrationFailure);

    #[cfg(feature = "quick-tunnel")]
    impl EdgeConnection for FailingConnection {
        fn run(
            self: Box<Self>,
            _parameters: EdgeRunParameters,
        ) -> std::pin::Pin<Box<dyn Future<Output = ServeAttempt> + Send + 'static>> {
            let attempt = ServeAttempt::failed(Error::registration(self.0));
            Box::pin(std::future::ready(attempt))
        }
    }

    /// The edge addresses tried before the first reconnect delay.
    #[cfg(feature = "quick-tunnel")]
    async fn addresses_tried_at_once(edge_answers: bool) -> usize {
        let addresses: Vec<_> = (1..=5)
            .map(|port| EdgeAddress {
                address: ([127, 0, 0, 1], port).into(),
            })
            .collect();
        let tried = Arc::new(Mutex::new(0));
        let connector = EdgeConnector::new(EdgeOptions {
            // Long enough that no random delay ends within this test.
            backoff: Duration::from_secs(1_000_000),
            ..EdgeOptions::default()
        });
        let running = connector.run_on(
            || std::future::ready(Ok(addresses.clone())),
            |_, _| {
                *tried.lock().unwrap() += 1;
                std::future::ready(if edge_answers {
                    let busy = libcfd_rpc::tunnel::RegistrationFailure::Retryable {
                        cause: "busy".into(),
                        retry_after: 0,
                    };
                    Ok(Box::new(FailingConnection(busy)) as Box<dyn EdgeConnection>)
                } else {
                    Err(std::io::Error::from(std::io::ErrorKind::NetworkUnreachable).into())
                })
            },
            Tunnel::quick(crate::tunnel::sample_quick_tunnel()),
            Origin::http(|_: crate::origin::Request, _: crate::origin::HttpResponder| {}),
            tokio::time::sleep(Duration::from_millis(100)),
        );
        running.await.unwrap();
        *tried.lock().unwrap()
    }

    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn edge_that_rejects_registration_is_retried_after_a_delay() {
        assert_eq!(addresses_tried_at_once(true).await, 1);
    }

    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn unreachable_edge_addresses_are_skipped_without_a_delay() {
        assert_eq!(addresses_tried_at_once(false).await, 5);
    }

    /// The registrations tried before `run` gives up on a permanent rejection.
    #[cfg(feature = "quick-tunnel")]
    async fn registrations_before_giving_up(cause: &str) -> u32 {
        let tried = Mutex::new(0);
        let connector = EdgeConnector::new(EdgeOptions {
            backoff: Duration::ZERO,
            ..EdgeOptions::default()
        });
        let address = ([127, 0, 0, 1], 1).into();
        let running = connector.run_on(
            || std::future::ready(Ok(vec![EdgeAddress { address }])),
            |_, _| {
                *tried.lock().unwrap() += 1;
                let failure = libcfd_rpc::tunnel::RegistrationFailure::Permanent(cause.into());
                let connection: Box<dyn EdgeConnection> = Box::new(FailingConnection(failure));
                std::future::ready(Ok(connection))
            },
            Tunnel::quick(crate::tunnel::sample_quick_tunnel()),
            Origin::http(|_: crate::origin::Request, _: crate::origin::HttpResponder| {}),
            std::future::pending(),
        );
        assert!(running.await.unwrap_err().is_permanent());
        *tried.lock().unwrap()
    }

    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn unauthorized_registration_is_retried_before_giving_up() {
        let new_tunnel = "Unauthorized: Tunnel not found";
        assert_eq!(registrations_before_giving_up(new_tunnel).await, 6);
        assert_eq!(registrations_before_giving_up("Tunnel is banned").await, 1);
    }

    /// An edge connection that registers and then breaks.
    #[cfg(all(quic_any, feature = "h2-edge", feature = "quick-tunnel"))]
    struct BreakingConnection;

    #[cfg(all(quic_any, feature = "h2-edge", feature = "quick-tunnel"))]
    impl EdgeConnection for BreakingConnection {
        fn run(
            self: Box<Self>,
            _parameters: EdgeRunParameters,
        ) -> std::pin::Pin<Box<dyn Future<Output = ServeAttempt> + Send + 'static>> {
            let attempt = ServeAttempt {
                registered_at: Some(std::time::Instant::now()),
                ..ServeAttempt::failed(Error::quic("idle timeout"))
            };
            Box::pin(std::future::ready(attempt))
        }
    }

    /// The transports `Transport::Auto` tries when the connection attempts
    /// succeed or fail as in `reachable`, with two QUIC failures allowed.
    #[cfg(all(quic_any, feature = "h2-edge", feature = "quick-tunnel"))]
    async fn transports_tried(reachable: &[bool]) -> Vec<Transport> {
        let tried = Mutex::new(Vec::new());
        let done = Arc::new(tokio::sync::Notify::new());
        let connector = EdgeConnector::new(EdgeOptions {
            transport: Transport::Auto,
            maximum_quic_failures: 2,
            backoff: Duration::ZERO,
            grace_period: Duration::ZERO,
            ..EdgeOptions::default()
        });
        let edges: Vec<_> = (1..=9)
            .map(|port| EdgeAddress {
                address: ([127, 0, 0, 1], port).into(),
            })
            .collect();
        let running = connector.run_on(
            || std::future::ready(Ok(edges.clone())),
            |transport, _| {
                let mut tried = tried.lock().unwrap();
                let connected = match reachable.get(tried.len()) {
                    Some(true) => Ok(Box::new(BreakingConnection) as Box<dyn EdgeConnection>),
                    Some(false) => {
                        Err(std::io::Error::from(std::io::ErrorKind::NetworkUnreachable).into())
                    }
                    None => {
                        done.notify_one();
                        return futures_util::future::Either::Left(std::future::pending());
                    }
                };
                tried.push(transport);
                futures_util::future::Either::Right(std::future::ready(connected))
            },
            Tunnel::quick(crate::tunnel::sample_quick_tunnel()),
            Origin::http(|_: crate::origin::Request, _: crate::origin::HttpResponder| {}),
            {
                let done = done.clone();
                async move { done.notified().await }
            },
        );
        tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .expect("the connector stopped trying")
            .unwrap();
        tried.into_inner().unwrap()
    }

    #[cfg(all(quic_any, feature = "h2-edge", feature = "quick-tunnel"))]
    #[tokio::test]
    async fn auto_returns_to_quic_after_a_network_outage() {
        use Transport::{H2, Quic};
        // QUIC works, then the network is down for five attempts.
        assert_eq!(
            transports_tried(&[true, false, false, false, false, false, true]).await,
            [Quic, Quic, Quic, H2, Quic, Quic, H2]
        );
        // The next network only lets HTTP/2 through; QUIC gets one try each
        // time that connection ends.
        assert_eq!(
            transports_tried(&[true, false, false, true, false, true, true]).await,
            [Quic, Quic, Quic, H2, Quic, H2, Quic]
        );
    }

    #[cfg(all(quic_any, feature = "h2-edge", feature = "quick-tunnel"))]
    #[tokio::test]
    async fn auto_stays_on_http2_where_quic_never_worked() {
        use Transport::{H2, Quic};
        assert_eq!(
            transports_tried(&[false, false, false, true, false]).await,
            [Quic, Quic, H2, H2, H2]
        );
    }

    /// An edge connection on which the edge pushes a configuration.
    #[cfg(feature = "quick-tunnel")]
    struct PushingConnection(i32);

    #[cfg(feature = "quick-tunnel")]
    impl EdgeConnection for PushingConnection {
        fn run(
            self: Box<Self>,
            parameters: EdgeRunParameters,
        ) -> std::pin::Pin<Box<dyn Future<Output = ServeAttempt> + Send + 'static>> {
            use libcfd_rpc::CloudflaredHandler;
            parameters
                .configuration_handler
                .update_configuration(self.0, br#"{"ingress":[]}"#);
            let broken = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
            Box::pin(std::future::ready(ServeAttempt::failed(broken.into())))
        }
    }

    /// The edge pushes the current configuration on every new connection, and
    /// an edge server that lags behind may push an older one.
    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn applied_configuration_version_survives_a_reconnect() {
        let applied = Arc::new(Mutex::new(Vec::new()));
        let connector = EdgeConnector::new(EdgeOptions {
            backoff: Duration::ZERO,
            on_remote_configuration: Some({
                let applied = applied.clone();
                Arc::new(move |configuration| {
                    applied.lock().unwrap().push(configuration.version);
                })
            }),
            ..EdgeOptions::default()
        });
        let pushes = Mutex::new([5, 5, 4, 6].into_iter());
        let done = Arc::new(tokio::sync::Notify::new());
        let address = ([127, 0, 0, 1], 1).into();
        let running = connector.run_on(
            || std::future::ready(Ok(vec![EdgeAddress { address }])),
            |_, _| {
                std::future::ready(match pushes.lock().unwrap().next() {
                    Some(version) => {
                        Ok(Box::new(PushingConnection(version)) as Box<dyn EdgeConnection>)
                    }
                    None => {
                        done.notify_one();
                        Err(std::io::Error::from(std::io::ErrorKind::NetworkUnreachable).into())
                    }
                })
            },
            Tunnel::quick(crate::tunnel::sample_quick_tunnel()),
            Origin::http(|_: crate::origin::Request, _: crate::origin::HttpResponder| {}),
            {
                let done = done.clone();
                async move { done.notified().await }
            },
        );
        running.await.unwrap();
        assert_eq!(*applied.lock().unwrap(), [5, 6]);
    }
}
