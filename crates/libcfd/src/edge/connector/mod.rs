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

    /// Runs the tunnel until `shutdown` resolves or a permanent error
    /// occurs, reconnecting with exponential backoff on connection loss.
    ///
    /// Requires an active Tokio runtime with I/O and time enabled for edge
    /// sockets, timers, and internal tasks. Origin dispatch is synchronous;
    /// consumers schedule any asynchronous origin work themselves.
    ///
    /// Discovery and establishment are interruptible. Once connected, shutdown
    /// awaits transport unregister/drain/close attempts with grace-period
    /// timeouts, then aborts and joins remaining library-owned serving tasks.
    /// New requests are accepted until the edge answers the unregister, since
    /// it keeps routing requests to the connection until then.
    /// This does not guarantee completed requests or an overall shutdown bound;
    /// synchronous handlers must not block, and consumer-scheduled work remains
    /// consumer-owned. Dropping this future closes connections and aborts owned
    /// tasks without graceful unregister/drain.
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
            // A named tunnel's credentials can carry an Endpoint that acts as the region (cloudflared treats region and endpoint interchangeably).
            let region = self
                .options
                .region
                .clone()
                .or_else(|| tunnel.region_override());
            let discovery = tokio::select! {
                _ = &mut shutdown => return Ok(()),
                result = discover_edges(region.as_deref(), self.options.edge_ip_version.as_deref()) => result,
            };
            let edges = match discovery {
                Ok(edges) => edges,
                Err(error) => {
                    // Discovery failure is retryable: cloudflared keeps retrying rather than aborting the run.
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
            #[cfg(quic_any)]
            let mut quic_broken = false;
            #[cfg(not(quic_any))]
            let _quic_broken = false;
            for edge in &edges {
                let established = tokio::select! {
                    _ = &mut shutdown => return Ok(()),
                    result = build_connection(
                        transport,
                        edge.address,
                        self.options.ca_certificate_pem.as_deref(),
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
                #[cfg(quic_any)]
                if quic_timed_out && transport == Transport::Quic {
                    quic_broken = true;
                }
                if let Some(registered_at) = registered_at
                    && registered_at.elapsed() >= self.options.grace_period
                {
                    attempt = 0;
                    tracing::debug!("reconnect backoff reset after a healthy connection period");
                }
            }
            #[cfg(quic_any)]
            if transport == Transport::Quic {
                if quic_broken {
                    // An idle-timeout QUIC failure falls back immediately (cloudflared's isQuicBroken path).
                    quic_failures = quic_failures
                        .saturating_add(1)
                        .max(self.options.maximum_quic_failures);
                } else {
                    quic_failures = quic_failures.saturating_add(1);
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
    ca_certificate_pem: Option<&[u8]>,
    connect_timeout: std::time::Duration,
) -> Result<Box<dyn EdgeConnection>> {
    match transport {
        #[cfg(quic_any)]
        Transport::Quic => {
            let connection = tokio::time::timeout(
                connect_timeout,
                QuicConnection::connect(edge, ca_certificate_pem),
            )
            .await
            .map_err(|_| Error::quic("edge connection timed out"))??;
            Ok(Box::new(connection))
        }
        #[cfg(feature = "h2-edge")]
        Transport::H2 => {
            let connection = tokio::time::timeout(
                connect_timeout,
                H2EdgeConnection::connect(edge, ca_certificate_pem),
            )
            .await
            .map_err(|_| Error::h2("edge connection timed out"))??;
            Ok(Box::new(connection))
        }
        #[cfg(all(quic_any, feature = "h2-edge"))]
        Transport::Auto => unreachable!("transport selection resolves auto before connecting"),
    }
}
