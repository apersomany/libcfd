//! Named tunnel identity loaded from a credentials file or connector token.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

use super::{parse_tunnel_identifier, secret};

/// Named tunnel identity loaded from a credentials file or connector token.
///
/// The Serde layout matches cloudflared's credentials file:
/// `AccountTag`, `TunnelSecret` (standard base64), and `TunnelID` (a UUID
/// string), with an optional `Endpoint` edge region override.
#[derive(Clone, Serialize, Deserialize)]
pub struct NamedTunnel {
    /// The account tag that owns the tunnel.
    #[serde(rename = "AccountTag")]
    pub account_tag: String,
    /// The registration secret (sensitive opaque bytes), redacted in `Debug`
    /// but included in serialization.
    #[serde(rename = "TunnelSecret", with = "crate::tunnel::secret")]
    pub tunnel_secret: Vec<u8>,
    /// The tunnel id as a UUID string.
    #[serde(rename = "TunnelID")]
    pub tunnel_identifier: String,
    /// An optional edge region override stored in the credentials.
    #[serde(rename = "Endpoint", default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
}

impl std::fmt::Debug for NamedTunnel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NamedTunnel")
            .field("account_tag", &self.account_tag)
            .field("tunnel_identifier", &self.tunnel_identifier)
            .field("endpoint", &self.endpoint)
            .field("tunnel_secret", &"[REDACTED]")
            .finish()
    }
}

impl NamedTunnel {
    /// Loads tunnel credentials from a cloudflared credentials file.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read, contains invalid JSON, or
    /// fails credential validation.
    pub fn from_credentials_file(path: impl AsRef<Path>) -> Result<NamedTunnel> {
        let bytes = std::fs::read(path.as_ref()).map_err(|error| {
            Error::named_tunnel_credentials(format!("failed to read credentials file: {error}"))
        })?;
        let tunnel: NamedTunnel = serde_json::from_slice(&bytes)
            .map_err(|error| Error::named_tunnel_credentials(error.to_string()))?;
        tunnel.validate()
    }

    /// Parses a Cloudflare dashboard connector token into tunnel credentials.
    ///
    /// Expects the standard-base64 JSON payload shown for
    /// `cloudflared tunnel run --token`, with keys `a` (account tag), `s`
    /// (base64 secret), `t` (tunnel id), and an optional `e` endpoint
    /// (matching cloudflared's `connection.TunnelToken`). Line breaks in the
    /// token, such as the one that ends a token file, are ignored. `Debug`
    /// redacts the registration secret; raw fields and serialization still
    /// contain it.
    ///
    /// # Errors
    ///
    /// Returns an error if the token or embedded secret is invalid base64,
    /// the payload is invalid JSON, or required fields are missing or malformed.
    pub fn from_token(token: &str) -> Result<NamedTunnel> {
        let raw = secret::decode(token).map_err(|error| {
            Error::named_tunnel_credentials(format!("token is not valid base64: {error}"))
        })?;
        let payload: TokenPayload = serde_json::from_slice(&raw).map_err(|error| {
            Error::named_tunnel_credentials(format!("token payload is not valid JSON: {error}"))
        })?;
        let secret = secret::decode(&payload.secret).map_err(|error| {
            Error::named_tunnel_credentials(format!("token secret is not valid base64: {error}"))
        })?;
        let tunnel = NamedTunnel {
            account_tag: payload.account_tag,
            tunnel_secret: secret,
            tunnel_identifier: payload.tunnel_identifier,
            endpoint: payload.endpoint,
        };
        tunnel.validate()
    }

    fn validate(self) -> Result<NamedTunnel> {
        if self.account_tag.is_empty() || self.tunnel_secret.is_empty() {
            return Err(Error::named_tunnel_credentials(
                "tunnel credentials are missing the account tag or secret",
            ));
        }
        parse_tunnel_identifier(&self.tunnel_identifier)?;
        Ok(self)
    }

    /// The 16-byte tunnel id.
    pub fn tunnel_identifier_bytes(&self) -> Result<[u8; 16]> {
        parse_tunnel_identifier(&self.tunnel_identifier)
    }
}

/// The compact JSON shape of a dashboard connector token.
#[derive(Deserialize)]
struct TokenPayload {
    #[serde(rename = "a")]
    account_tag: String,
    #[serde(rename = "s")]
    secret: String,
    #[serde(rename = "t")]
    tunnel_identifier: String,
    #[serde(rename = "e", default)]
    endpoint: Option<String>,
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;

    use super::*;

    #[test]
    fn named_tunnel_credentials_round_trip() {
        let tunnel = NamedTunnel {
            account_tag: "abc123".into(),
            tunnel_secret: b"top-secret".to_vec(),
            tunnel_identifier: "550e8400-e29b-41d4-a716-446655440000".into(),
            endpoint: None,
        };
        let json = serde_json::to_value(&tunnel).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "AccountTag": "abc123",
                "TunnelSecret": "dG9wLXNlY3JldA==",
                "TunnelID": "550e8400-e29b-41d4-a716-446655440000",
            })
        );
        let back: NamedTunnel = serde_json::from_value(json).unwrap();
        assert_eq!(back.account_tag, "abc123");
        assert_eq!(back.tunnel_secret, b"top-secret");
        assert_eq!(
            back.tunnel_identifier,
            "550e8400-e29b-41d4-a716-446655440000"
        );
    }

    #[test]
    fn named_tunnel_token_parses_compact_payload() {
        let payload = br#"{"a":"abc123","s":"dG9wLXNlY3JldA==","t":"550e8400-e29b-41d4-a716-446655440000","e":"us-east-1"}"#;
        let token = base64::engine::general_purpose::STANDARD.encode(payload);
        let tunnel = NamedTunnel::from_token(&token).unwrap();
        assert_eq!(tunnel.account_tag, "abc123");
        assert_eq!(tunnel.tunnel_secret, b"top-secret");
        assert_eq!(
            tunnel.tunnel_identifier,
            "550e8400-e29b-41d4-a716-446655440000"
        );
        assert_eq!(tunnel.endpoint.as_deref(), Some("us-east-1"));
        assert_eq!(tunnel.tunnel_identifier_bytes().unwrap().len(), 16);
    }

    #[test]
    fn named_tunnel_token_endpoint_is_optional() {
        let payload =
            br#"{"a":"abc123","s":"dG9wLXNlY3JldA==","t":"550e8400-e29b-41d4-a716-446655440000"}"#;
        let token = base64::engine::general_purpose::STANDARD.encode(payload);
        let tunnel = NamedTunnel::from_token(&token).unwrap();
        assert_eq!(tunnel.account_tag, "abc123");
        assert_eq!(tunnel.tunnel_secret, b"top-secret");
        assert_eq!(tunnel.endpoint, None);
    }

    /// A token read from a file usually ends with a line break, which Go's
    /// base64 decoder skips.
    #[test]
    fn named_tunnel_token_may_contain_line_breaks() {
        let payload =
            br#"{"a":"abc123","s":"dG9wLXNlY3JldA==","t":"550e8400-e29b-41d4-a716-446655440000"}"#;
        let token = base64::engine::general_purpose::STANDARD.encode(payload);
        let (first, second) = token.split_at(40);
        for token in [
            format!("{token}\n"),
            format!("{token}\r\n"),
            format!("{first}\n{second}"),
        ] {
            let tunnel = NamedTunnel::from_token(&token).unwrap();
            assert_eq!(tunnel.tunnel_secret, b"top-secret");
        }
    }

    #[test]
    fn named_tunnel_token_rejects_malformed_input() {
        assert!(NamedTunnel::from_token("not base64!").is_err());
        let payload = br#"{"a":"abc123","s":"dG9wLXNlY3JldA==","t":"not-a-uuid"}"#;
        let token = base64::engine::general_purpose::STANDARD.encode(payload);
        assert!(NamedTunnel::from_token(&token).is_err());
        let payload = br#"{"a":"","s":"","t":"550e8400-e29b-41d4-a716-446655440000"}"#;
        let token = base64::engine::general_purpose::STANDARD.encode(payload);
        assert!(NamedTunnel::from_token(&token).is_err());
    }

    struct TempFile(std::path::PathBuf);

    impl TempFile {
        fn unique(prefix: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            Self(std::env::temp_dir().join(format!("libcfd-{prefix}-{pid}-{sequence}.json")))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn credentials_file_loader_rejects_missing_file() {
        let file = TempFile::unique("named-missing-credentials");
        assert!(NamedTunnel::from_credentials_file(file.path()).is_err());
    }

    #[test]
    fn credentials_file_loader_rejects_malformed_files() {
        let file = TempFile::unique("named-malformed-credentials");
        let cases: &[&[u8]] = &[
            b"not json",
            br#"{"AccountTag":"a","TunnelSecret":"!!","TunnelID":"550e8400-e29b-41d4-a716-446655440000"}"#,
            br#"{"AccountTag":"a","TunnelSecret":"dG9wLXNlY3JldA==","TunnelID":""}"#,
        ];
        for case in cases {
            std::fs::write(file.path(), case).unwrap();
            assert!(
                NamedTunnel::from_credentials_file(file.path()).is_err(),
                "case {case:?}"
            );
        }
    }
}
