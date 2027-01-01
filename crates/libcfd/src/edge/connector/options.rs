//! Transport selection and connection options.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::edge::RemoteConfiguration;
use crate::socket::ConfigureSocket;

/// The transport used for a tunnel connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// QUIC only.
    #[cfg(quic_any)]
    Quic,
    /// HTTP/2 only.
    #[cfg(feature = "h2-edge")]
    H2,
    /// Start with QUIC and fall back to HTTP/2 after repeated QUIC failures.
    #[cfg(all(quic_any, feature = "h2-edge"))]
    Auto,
}

/// Options controlling how a tunnel connects to the edge.
#[derive(Clone)]
pub struct EdgeOptions {
    /// Transport selection policy.
    pub transport: Transport,
    /// Pre-resolved edge destinations in connection order.
    /// An empty list (the default) uses normal, DNS edge discovery.
    /// A nonempty list bypasses DNS, must contain at least one address
    /// matching [`edge_ip_version`](Self::edge_ip_version), and is mutually
    /// exclusive with [`region`](Self::region).
    pub edge_addresses: Vec<SocketAddr>,
    /// Edge region prefix for SRV discovery (for example, `"us"`); `None`
    /// uses the default `_v2-origintunneld` SRV record.
    /// Mutually exclusive with [`edge_addresses`](Self::edge_addresses).
    pub region: Option<String>,
    /// Preferred edge IP version: `"4"` or `"v4"` for IPv4 only, `"6"` or
    /// `"v6"` for IPv6 only; `None` or any other value (such as `"auto"`)
    /// allows both.
    pub edge_ip_version: Option<String>,
    /// Read the system CA bundle for edge connections (default `true`).
    /// Set to `false` to avoid filesystem access for CA files. Verification
    /// still uses bundled roots and any certificates in `ca_certificate_pem`.
    pub load_system_roots: bool,
    /// Extra PEM-encoded CA certificates to trust for edge connections, in
    /// addition to the enabled root certificates.
    ///
    /// Does not apply to [`create_quick_tunnel`](crate::create_quick_tunnel).
    pub ca_certificate_pem: Option<Vec<u8>>,
    /// JSON configuration pushed to the edge via `updateLocalConfiguration`
    /// for locally managed tunnels.
    pub configuration_json: Vec<u8>,
    /// Per-connection establishment timeout.
    pub connect_timeout: Duration,
    /// Base reconnect delay between failed attempts (exponential backoff).
    /// Each delay is random, below a limit that doubles with each failure and
    /// stops at 32 times this base, as in cloudflared. Cloudflared's base is
    /// 1 second.
    pub backoff: Duration,
    /// How long each shutdown step may take: unregistering, waiting for
    /// in-flight requests, and closing the connection. It does not bound the
    /// shutdown as a whole, and requests still running when it expires are
    /// cut off.
    pub grace_period: Duration,
    /// QUIC failures before `Transport::Auto` falls back to HTTP/2.
    /// Cloudflared's default retry count is 5.
    pub maximum_quic_failures: u8,
    /// Called with each configuration pushed by the edge for a remotely
    /// managed tunnel (for example, the hostnames routed to it).
    pub on_remote_configuration: Option<Arc<dyn Fn(RemoteConfiguration) + Send + Sync>>,
    /// Called when the tunnel transitions from `0` to `>= 1` active edge
    /// connections.
    ///
    /// - With `ha_connections == 1`, this fires on initial registration and on
    ///   every subsequent reconnect.
    /// - With `ha_connections > 1`, this fires once when the first connection
    ///   registers, stays silent while at least one connection remains active,
    ///   and fires again only if all connections drop and the tunnel recovers.
    pub on_connected: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Adjusts each socket opened for edge discovery and edge connections
    /// before it binds or connects. See [`ConfigureSocket`].
    pub configure_socket: Option<ConfigureSocket>,
    /// Number of concurrent high-availability edge connections (`conn_index`
    /// `0..ha_connections`). Cloudflare marks tunnels with fewer than 4
    /// connections as degraded; defaults to `1` for library compatibility.
    ///
    /// Values of `0` are clamped to `1`.
    pub ha_connections: u8,
}

impl EdgeOptions {
    pub(crate) fn effective_ha_connections(&self) -> u8 {
        self.ha_connections.max(1)
    }
}

impl std::fmt::Debug for EdgeOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EdgeOptions")
            .field("transport", &self.transport)
            .field("edge_addresses", &self.edge_addresses)
            .field("region", &self.region)
            .field("edge_ip_version", &self.edge_ip_version)
            .field("load_system_roots", &self.load_system_roots)
            .field("ca_certificate_pem", &self.ca_certificate_pem)
            .field("configuration_json", &self.configuration_json)
            .field("connect_timeout", &self.connect_timeout)
            .field("backoff", &self.backoff)
            .field("grace_period", &self.grace_period)
            .field("maximum_quic_failures", &self.maximum_quic_failures)
            .field(
                "on_remote_configuration",
                &self.on_remote_configuration.as_ref().map(|_| "<callback>"),
            )
            .field(
                "on_connected",
                &self.on_connected.as_ref().map(|_| "<callback>"),
            )
            .field(
                "configure_socket",
                &self.configure_socket.as_ref().map(|_| "<callback>"),
            )
            .field("ha_connections", &self.ha_connections)
            .finish()
    }
}

impl Default for EdgeOptions {
    fn default() -> Self {
        Self {
            transport: default_transport(),
            edge_addresses: Vec::new(),
            region: None,
            edge_ip_version: None,
            load_system_roots: true,
            ca_certificate_pem: None,
            configuration_json: default_configuration_json().into(),
            connect_timeout: Duration::from_secs(15),
            backoff: Duration::from_secs(1),
            grace_period: Duration::from_secs(30),
            maximum_quic_failures: 5,
            on_remote_configuration: None,
            on_connected: None,
            configure_socket: None,
            ha_connections: 1,
        }
    }
}

/// The default transport depends on which edge transports are enabled: auto
/// when both are, otherwise the only enabled one.
#[cfg(all(quic_any, feature = "h2-edge"))]
fn default_transport() -> Transport {
    Transport::Auto
}

#[cfg(all(quic_any, not(feature = "h2-edge")))]
fn default_transport() -> Transport {
    Transport::Quic
}

#[cfg(all(not(quic_any), feature = "h2-edge"))]
fn default_transport() -> Transport {
    Transport::H2
}

/// The default local configuration payload, matching the shape cloudflared
/// sends for a quick tunnel (a single catch-all ingress rule).
pub fn default_configuration_json() -> &'static str {
    r#"{"ingress":[{"hostname":"","service":"http://127.0.0.1:8080"}],"warp-routing":{}}"#
}

/// Applies the transport selection policy after `quic_failures` failures.
#[cfg(quic_any)]
#[cfg_attr(not(feature = "h2-edge"), allow(unused_variables))]
pub(crate) fn select_transport(
    requested: Transport,
    quic_failures: u8,
    maximum_quic_failures: u8,
) -> Transport {
    match requested {
        #[cfg(quic_any)]
        Transport::Quic => Transport::Quic,
        #[cfg(feature = "h2-edge")]
        Transport::H2 => Transport::H2,
        #[cfg(all(quic_any, feature = "h2-edge"))]
        Transport::Auto => {
            if quic_failures >= maximum_quic_failures {
                Transport::H2
            } else {
                Transport::Quic
            }
        }
    }
}

/// Without QUIC there is only the HTTP/2 transport to select.
#[cfg(not(quic_any))]
pub(crate) fn select_transport(
    requested: Transport,
    _quic_failures: u8,
    _maximum_quic_failures: u8,
) -> Transport {
    match requested {
        Transport::H2 => Transport::H2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(quic_any)]
    #[test]
    fn quic_only_transport_never_falls_back() {
        assert_eq!(select_transport(Transport::Quic, 100, 5), Transport::Quic);
    }

    #[cfg(all(quic_any, feature = "h2-edge"))]
    #[test]
    fn auto_falls_back_after_maximum_failures() {
        assert_eq!(select_transport(Transport::Auto, 0, 5), Transport::Quic);
        assert_eq!(select_transport(Transport::Auto, 4, 5), Transport::Quic);
        assert_eq!(select_transport(Transport::Auto, 5, 5), Transport::H2);
        assert_eq!(select_transport(Transport::Auto, 9, 5), Transport::H2);
    }

    #[cfg(feature = "h2-edge")]
    #[test]
    fn h2_stays_h2() {
        assert_eq!(select_transport(Transport::H2, 0, 5), Transport::H2);
    }

    #[test]
    fn edge_options_default_backoff_matches_cloudflared() {
        assert_eq!(EdgeOptions::default().backoff, Duration::from_secs(1));
        assert_eq!(EdgeOptions::default().maximum_quic_failures, 5);
    }

    #[test]
    fn ha_connections_defaults_to_one_and_zero_clamps_to_one() {
        let defaults = EdgeOptions::default();
        assert_eq!(defaults.ha_connections, 1);
        assert_eq!(defaults.effective_ha_connections(), 1);

        let zero = EdgeOptions {
            ha_connections: 0,
            ..EdgeOptions::default()
        };
        assert_eq!(zero.effective_ha_connections(), 1);

        let four = EdgeOptions {
            ha_connections: 4,
            ..EdgeOptions::default()
        };
        assert_eq!(four.effective_ha_connections(), 4);
    }
}
