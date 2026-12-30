//! Tunnel identities: quick tunnels and named tunnels.

mod error;
pub use error::Error;

pub(crate) mod secret;

#[cfg(feature = "named-tunnel")]
mod named;
#[cfg(feature = "quick-tunnel")]
mod quick;

use serde::{Deserialize, Serialize};

#[cfg(feature = "named-tunnel")]
pub use named::NamedTunnel;
#[cfg(feature = "quick-tunnel")]
pub use quick::{QuickTunnel, QuickTunnelOptions, create_quick_tunnel};

use crate::error::{Error as CrateError, Result};

/// Tunnel identity carrying the account tag, tunnel id, and tunnel secret
/// required to register with the edge.
///
/// Quick tunnels are created through the HTTP API and carry a public
/// hostname; named tunnels are provisioned by an administrator and loaded
/// from a credentials file or connector token. `Debug` delegates to the
/// inner types' secret-redacting implementations; serialization still
/// contains secrets.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Tunnel {
    /// Tunnel created through the quick tunnel HTTP API.
    #[cfg(feature = "quick-tunnel")]
    Quick(QuickTunnel),
    /// Tunnel loaded from a credentials file or connector token.
    #[cfg(feature = "named-tunnel")]
    Named(NamedTunnel),
}

impl Tunnel {
    /// Wraps a quick tunnel.
    #[cfg(feature = "quick-tunnel")]
    pub fn quick(tunnel: QuickTunnel) -> Self {
        Self::Quick(tunnel)
    }

    /// Wraps a named tunnel.
    #[cfg(feature = "named-tunnel")]
    pub fn named(tunnel: NamedTunnel) -> Self {
        Self::Named(tunnel)
    }

    /// The account tag that owns the tunnel.
    pub fn account_tag(&self) -> &str {
        match self {
            #[cfg(feature = "quick-tunnel")]
            Self::Quick(tunnel) => &tunnel.account_tag,
            #[cfg(feature = "named-tunnel")]
            Self::Named(tunnel) => &tunnel.account_tag,
        }
    }

    /// The tunnel secret used to prove ownership at registration.
    pub fn tunnel_secret(&self) -> &[u8] {
        match self {
            #[cfg(feature = "quick-tunnel")]
            Self::Quick(tunnel) => &tunnel.tunnel_secret,
            #[cfg(feature = "named-tunnel")]
            Self::Named(tunnel) => &tunnel.tunnel_secret,
        }
    }

    /// The tunnel id as a UUID string.
    pub fn tunnel_identifier(&self) -> &str {
        match self {
            #[cfg(feature = "quick-tunnel")]
            Self::Quick(tunnel) => &tunnel.tunnel_identifier,
            #[cfg(feature = "named-tunnel")]
            Self::Named(tunnel) => &tunnel.tunnel_identifier,
        }
    }

    /// The 16-byte tunnel id.
    pub fn tunnel_identifier_bytes(&self) -> Result<[u8; 16]> {
        parse_tunnel_identifier(self.tunnel_identifier())
    }

    /// The public hostname of a quick tunnel, when this is one.
    #[cfg(feature = "quick-tunnel")]
    pub fn hostname(&self) -> Option<&str> {
        match self {
            Self::Quick(tunnel) => Some(&tunnel.hostname),
            #[cfg(feature = "named-tunnel")]
            Self::Named(_) => None,
        }
    }

    /// The region override carried by the tunnel credentials, if any
    /// (named tunnels can pin an `Endpoint` that acts as the region).
    #[cfg_attr(not(any_edge), allow(dead_code))]
    pub(crate) fn region_override(&self) -> Option<String> {
        match self {
            #[cfg(feature = "named-tunnel")]
            Self::Named(tunnel) => tunnel.endpoint.clone(),
            #[cfg(feature = "quick-tunnel")]
            Self::Quick(_) => None,
        }
    }
}

/// Reads JSON `null` as the default value, as Go's `encoding/json` does. Go
/// services write a list they never filled as `null`.
#[cfg(any(feature = "quick-tunnel", edge_connection))]
pub(crate) fn null_as_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Option::unwrap_or_default)
}

pub(crate) fn parse_tunnel_identifier(identifier: &str) -> Result<[u8; 16]> {
    let uuid = uuid::Uuid::parse_str(identifier).map_err(|error| {
        CrateError::invalid_tunnel_identifier(format!("{identifier:?}: {error}"))
    })?;
    Ok(*uuid.as_bytes())
}

#[cfg(all(test, feature = "quick-tunnel"))]
pub(crate) fn sample_quick_tunnel() -> QuickTunnel {
    QuickTunnel {
        tunnel_identifier: "6ea05ba1-9e0e-4f0d-9e9e-3d0f0f0f0f0f".into(),
        name: String::new(),
        hostname: "abc.trycloudflare.com".into(),
        account_tag: "tag".into(),
        tunnel_secret: b"secret".to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "quick-tunnel")]
    #[test]
    fn tunnel_quick_serializes_to_expected_shape() {
        let tunnel = Tunnel::quick(sample_quick_tunnel());
        let json = serde_json::to_value(&tunnel).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "type": "quick",
                "tunnel_id": "6ea05ba1-9e0e-4f0d-9e9e-3d0f0f0f0f0f",
                "name": "",
                "hostname": "abc.trycloudflare.com",
                "account_tag": "tag",
                "secret": "c2VjcmV0",
            })
        );
    }

    #[cfg(feature = "quick-tunnel")]
    #[test]
    fn tunnel_identifier_bytes_parse() {
        let tunnel = Tunnel::quick(sample_quick_tunnel());
        assert_eq!(
            tunnel.tunnel_identifier_bytes().unwrap(),
            [
                0x6e, 0xa0, 0x5b, 0xa1, 0x9e, 0x0e, 0x4f, 0x0d, 0x9e, 0x9e, 0x3d, 0x0f, 0x0f, 0x0f,
                0x0f, 0x0f
            ]
        );
    }

    #[test]
    fn tunnel_debug_redacts_registration_secrets() {
        #[cfg(feature = "quick-tunnel")]
        {
            let quick = sample_quick_tunnel();
            let secret_bytes = format!("{:?}", quick.tunnel_secret);
            for debug in [format!("{quick:?}"), format!("{:?}", Tunnel::quick(quick))] {
                assert!(debug.contains("abc.trycloudflare.com"));
                assert!(!debug.contains(&secret_bytes));
                assert!(!debug.contains("c2VjcmV0"));
                assert!(!debug.contains("\"secret\""));
            }
        }
        #[cfg(feature = "named-tunnel")]
        {
            let named = NamedTunnel {
                account_tag: "test-account".into(),
                tunnel_secret: b"top-secret".to_vec(),
                tunnel_identifier: "550e8400-e29b-41d4-a716-446655440000".into(),
                endpoint: Some("us-east-1".into()),
            };
            let secret_bytes = format!("{:?}", named.tunnel_secret);
            for debug in [format!("{named:?}"), format!("{:?}", Tunnel::named(named))] {
                assert!(debug.contains("us-east-1"));
                assert!(debug.contains("550e8400-e29b-41d4-a716-446655440000"));
                assert!(!debug.contains(&secret_bytes));
                assert!(!debug.contains("top-secret"));
                assert!(!debug.contains("dG9wLXNlY3JldA=="));
            }
        }
    }

    #[test]
    fn tunnel_identifier_parser_rejects_invalid_uuids() {
        assert!(parse_tunnel_identifier("").is_err());
        assert!(parse_tunnel_identifier("not-a-uuid").is_err());
        assert!(parse_tunnel_identifier("6ea05ba1-9e0e-4f0d-9e9e-3d0f0f0f0f0f").is_ok());
        assert!(parse_tunnel_identifier("6ea05ba1-9e0e-4f0d-9e9e-3d0f0f0f0f0f0").is_err());
    }
}
