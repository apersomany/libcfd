//! Top-level orchestration entry points.
//!
//! [`run_quick_tunnel`] runs a quick tunnel with an HTTP-only origin over
//! QUIC. Use [`EdgeConnector`] for named tunnels, WebSocket and TCP origins,
//! or HTTP/2 transport.

use std::time::Duration;

use crate::edge::{EdgeConnector, EdgeOptions, Transport, default_configuration_json};
use crate::error::Result;
use crate::origin::{HttpOrigin, Origin};
use crate::socket::ConfigureSocket;
use crate::tunnel::{QuickTunnel, Tunnel};

/// Options for [`run_quick_tunnel`].
///
/// Always uses QUIC; use [`EdgeConnector`] and [`EdgeOptions`] to select
/// other transports or run named tunnels.
#[derive(Clone)]
pub struct RunOptions {
    /// Edge region prefix for SRV discovery (for example, `"us"`); `None`
    /// uses the default `_v2-origintunneld` SRV record.
    pub region: Option<String>,
    /// Extra PEM-encoded CA certificates to trust for edge connections. See
    /// [`EdgeOptions::ca_certificate_pem`](crate::EdgeOptions::ca_certificate_pem).
    pub ca_certificate_pem: Option<Vec<u8>>,
    /// JSON configuration pushed to the edge via `updateLocalConfiguration`
    /// for locally managed tunnels.
    pub configuration_json: Vec<u8>,
    /// Per-connection establishment timeout.
    pub connect_timeout: Duration,
    /// Base reconnect delay between failed attempts (exponential backoff,
    /// up to 32 times this base).
    pub backoff: Duration,
    /// Adjusts each socket opened for the edge. See
    /// [`EdgeOptions::configure_socket`](crate::EdgeOptions::configure_socket).
    pub configure_socket: Option<ConfigureSocket>,
}

impl std::fmt::Debug for RunOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RunOptions")
            .field("region", &self.region)
            .field("ca_certificate_pem", &self.ca_certificate_pem)
            .field("configuration_json", &self.configuration_json)
            .field("connect_timeout", &self.connect_timeout)
            .field("backoff", &self.backoff)
            .field(
                "configure_socket",
                &self.configure_socket.as_ref().map(|_| "<callback>"),
            )
            .finish()
    }
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            region: None,
            ca_certificate_pem: None,
            configuration_json: default_configuration_json().into(),
            connect_timeout: Duration::from_secs(15),
            backoff: Duration::from_secs(1),
            configure_socket: None,
        }
    }
}

impl From<&RunOptions> for EdgeOptions {
    fn from(options: &RunOptions) -> Self {
        Self {
            transport: Transport::Quic,
            region: options.region.clone(),
            ca_certificate_pem: options.ca_certificate_pem.clone(),
            configuration_json: options.configuration_json.clone(),
            connect_timeout: options.connect_timeout,
            backoff: options.backoff,
            configure_socket: options.configure_socket.clone(),
            ..Default::default()
        }
    }
}

/// Runs a quick tunnel over QUIC, dispatching HTTP requests to `origin`
/// until `shutdown` resolves or a permanent error occurs.
///
/// Requires an active Tokio runtime with I/O and time enabled. Reconnect,
/// shutdown, and cancellation semantics match [`EdgeConnector::run`].
pub async fn run_quick_tunnel<O>(
    tunnel: QuickTunnel,
    origin: O,
    shutdown: impl Future<Output = ()> + Send + 'static,
    options: &RunOptions,
) -> Result<()>
where
    O: HttpOrigin + 'static,
{
    let connector = EdgeConnector::new(EdgeOptions::from(options));
    connector
        .run(Tunnel::quick(tunnel), Origin::http(origin), shutdown)
        .await
}
