//! Quick tunnel identity and the trycloudflare.com HTTP API client.

mod api;

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::socket::ConfigureSocket;

use super::parse_tunnel_identifier;

/// Longest run of server-supplied text kept in an error message.
const MAXIMUM_ERROR_TEXT_CHARS: usize = 512;

/// Default quick tunnel service (trycloudflare.com).
pub const DEFAULT_QUICK_SERVICE_URL: &str = "https://api.trycloudflare.com";

/// Options for [`create_quick_tunnel`].
#[derive(Clone)]
pub struct QuickTunnelOptions {
    /// Base URL of the quick tunnel service. Defaults to
    /// `"https://api.trycloudflare.com"`.
    pub service_url: String,
    /// HTTP timeout for the creation request.
    pub http_timeout: Duration,
    /// Adjusts the socket opened for the API request before it connects.
    /// See [`ConfigureSocket`].
    pub configure_socket: Option<ConfigureSocket>,
}

impl std::fmt::Debug for QuickTunnelOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("QuickTunnelOptions")
            .field("service_url", &self.service_url)
            .field("http_timeout", &self.http_timeout)
            .field(
                "configure_socket",
                &self.configure_socket.as_ref().map(|_| "<callback>"),
            )
            .finish()
    }
}

impl Default for QuickTunnelOptions {
    fn default() -> Self {
        Self {
            service_url: DEFAULT_QUICK_SERVICE_URL.to_string(),
            http_timeout: Duration::from_secs(15),
            configure_socket: None,
        }
    }
}

/// Quick tunnel created through the trycloudflare.com HTTP API.
///
/// `hostname` is the bare public DNS name; call [`QuickTunnel::url`] to
/// format it with the `https://` scheme. The account tag, tunnel id, and
/// secret are the credentials used to register with the edge.
#[derive(Clone, Serialize, Deserialize)]
pub struct QuickTunnel {
    /// Tunnel id as a UUID string.
    #[serde(rename = "tunnel_id")]
    pub tunnel_identifier: String,
    /// Tunnel name assigned by the service.
    pub name: String,
    /// Bare public DNS hostname (for example, `example.trycloudflare.com`).
    pub hostname: String,
    /// Account tag that owns the tunnel.
    pub account_tag: String,
    /// Registration secret (sensitive opaque bytes), redacted in `Debug`
    /// but included in serialization.
    #[serde(rename = "secret", with = "crate::tunnel::secret")]
    pub tunnel_secret: Vec<u8>,
}

impl std::fmt::Debug for QuickTunnel {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("QuickTunnel")
            .field("tunnel_identifier", &self.tunnel_identifier)
            .field("name", &self.name)
            .field("hostname", &self.hostname)
            .field("account_tag", &self.account_tag)
            .field("tunnel_secret", &"[REDACTED]")
            .finish()
    }
}

impl QuickTunnel {
    /// Public `https://` URL of the quick tunnel.
    pub fn url(&self) -> String {
        if self.hostname.starts_with("https://") {
            self.hostname.clone()
        } else {
            format!("https://{}", self.hostname)
        }
    }

    /// The 16-byte tunnel id, as parsed from the API response.
    pub fn tunnel_identifier_bytes(&self) -> Result<[u8; 16]> {
        parse_tunnel_identifier(&self.tunnel_identifier)
    }
}

#[derive(Deserialize)]
struct QuickTunnelResponse {
    #[serde(default, deserialize_with = "super::null_as_default")]
    success: bool,
    #[serde(default)]
    result: Option<QuickTunnelResult>,
    #[serde(default, deserialize_with = "super::null_as_default")]
    errors: Vec<QuickTunnelError>,
}

#[derive(Deserialize)]
struct QuickTunnelResult {
    #[serde(default, deserialize_with = "super::null_as_default")]
    #[serde(rename = "id")]
    identifier: String,
    #[serde(default, deserialize_with = "super::null_as_default")]
    name: String,
    #[serde(default, deserialize_with = "super::null_as_default")]
    hostname: String,
    #[serde(default, deserialize_with = "super::null_as_default")]
    account_tag: String,
    #[serde(default)]
    #[serde(with = "crate::tunnel::secret")]
    secret: Vec<u8>,
}

#[derive(Debug, Deserialize)]
struct QuickTunnelError {
    #[serde(default, deserialize_with = "super::null_as_default")]
    code: i64,
    #[serde(default, deserialize_with = "super::null_as_default")]
    message: String,
}

/// Requests a new quick tunnel from the service.
///
/// Mirrors `cloudflared tunnel --url` with no account: the service assigns
/// the tunnel and returns its credentials. Requires an active Tokio runtime
/// with I/O and time enabled. HTTPS verification uses bundled `webpki-roots`
/// only, not the system CA PEM bundle or edge `ca_certificate_pem` options.
pub async fn create_quick_tunnel(options: &QuickTunnelOptions) -> Result<QuickTunnel> {
    let url = format!("{}/tunnel", options.service_url.trim_end_matches('/'));
    let headers = vec![(
        http::header::USER_AGENT,
        format!("cloudflared/{}", env!("CARGO_PKG_VERSION")),
    )];
    let (status, body) = api::post_empty(
        &url,
        &headers,
        options.http_timeout,
        options.configure_socket.as_ref(),
    )
    .await?;
    parse_api_response(status, &body)
}

/// Checks the HTTP status of a quick tunnel API response, then decodes it.
fn parse_api_response(status: u16, body: &[u8]) -> Result<QuickTunnel> {
    if status >= 300 {
        // Enough bytes for the longest kept excerpt plus one more character,
        // so a large body is not decoded in full.
        let excerpt = &body[..body.len().min(MAXIMUM_ERROR_TEXT_CHARS * 4 + 4)];
        return Err(Error::Tunnel(crate::tunnel::Error::QuickTunnelStatus {
            status,
            message: error_text(&String::from_utf8_lossy(excerpt)),
        }));
    }
    parse_response(body)
}

/// Keeps server-supplied text short and escapes its control characters, so
/// an error message cannot carry forged log lines or terminal escapes.
fn error_text(text: &str) -> String {
    let mut excerpt = String::new();
    for (index, character) in text.chars().enumerate() {
        if index == MAXIMUM_ERROR_TEXT_CHARS {
            excerpt.push_str("...");
            break;
        }
        if character.is_control() {
            excerpt.extend(character.escape_default());
        } else {
            excerpt.push(character);
        }
    }
    excerpt
}

/// Validates and decodes a quick tunnel API response body.
pub(crate) fn parse_response(body: &[u8]) -> Result<QuickTunnel> {
    let data: QuickTunnelResponse = serde_json::from_slice(body)
        .map_err(|error| Error::quick_tunnel_response(error.to_string()))?;
    if !data.success {
        let message = data
            .errors
            .first()
            .map(|error| format!("{}: {}", error.code, error_text(&error.message)))
            .unwrap_or_else(|| "unknown error".into());
        return Err(Error::quick_tunnel_api(message));
    }
    let result = data
        .result
        .ok_or_else(|| Error::quick_tunnel_response("response has no result"))?;
    if result.identifier.is_empty() || result.hostname.is_empty() {
        return Err(Error::quick_tunnel_response(
            "response result is missing id or hostname",
        ));
    }
    parse_tunnel_identifier(&result.identifier)?;
    let bare_hostname = result
        .hostname
        .strip_prefix("https://")
        .unwrap_or(&result.hostname);
    if rustls_pki_types::DnsName::try_from(bare_hostname).is_err() {
        return Err(Error::quick_tunnel_response(
            "response hostname is not a DNS name",
        ));
    }
    Ok(QuickTunnel {
        tunnel_identifier: result.identifier,
        name: result.name,
        hostname: result.hostname,
        account_tag: result.account_tag,
        tunnel_secret: result.secret,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tunnel::sample_quick_tunnel;

    #[test]
    fn quick_tunnel_url_prepends_scheme() {
        let tunnel = sample_quick_tunnel();
        assert_eq!(tunnel.url(), "https://abc.trycloudflare.com");
    }

    #[test]
    fn quick_tunnel_url_keeps_scheme() {
        let mut tunnel = sample_quick_tunnel();
        tunnel.hostname = "https://abc.trycloudflare.com".into();
        assert_eq!(tunnel.url(), "https://abc.trycloudflare.com");
    }

    #[test]
    fn quick_response_accepts_valid_payload() {
        let body = br#"{"success":true,"result":{"id":"6ea05ba1-9e0e-4f0d-9e9e-3d0f0f0f0f0f","name":"","hostname":"random.trycloudflare.com","account_tag":"abc123","secret":"c2VjcmV0"}}"#;
        let tunnel = parse_response(body).unwrap();
        assert_eq!(
            tunnel.tunnel_identifier,
            "6ea05ba1-9e0e-4f0d-9e9e-3d0f0f0f0f0f"
        );
        assert_eq!(tunnel.hostname, "random.trycloudflare.com");
        assert_eq!(tunnel.account_tag, "abc123");
        assert_eq!(tunnel.tunnel_secret, b"secret");
    }

    #[test]
    fn quick_response_accepts_null_for_unset_fields() {
        let body = br#"{"success":true,"result":{"id":"6ea05ba1-9e0e-4f0d-9e9e-3d0f0f0f0f0f","name":null,"hostname":"random.trycloudflare.com","account_tag":"abc123","secret":"c2VjcmV0"},"errors":null}"#;
        let tunnel = parse_response(body).unwrap();
        assert_eq!(tunnel.name, "");
        assert_eq!(tunnel.tunnel_secret, b"secret");
    }

    #[test]
    fn quick_response_rejects_malformed_json() {
        assert!(parse_response(b"not json").is_err());
        assert!(parse_response(b"").is_err());
        assert!(parse_response(b"{\"success\": true").is_err());
    }

    #[test]
    fn quick_response_rejects_missing_result() {
        assert!(parse_response(br#"{"success":true}"#).is_err());
        assert!(parse_response(br#"{"success":true,"result":null}"#).is_err());
    }

    #[test]
    fn quick_response_rejects_missing_id_or_hostname() {
        let body =
            br#"{"success":true,"result":{"name":"","account_tag":"a","secret":"c2VjcmV0"}}"#;
        let error = parse_response(body).unwrap_err();
        assert!(error.to_string().contains("id or hostname"), "{error}");
    }

    #[test]
    fn quick_response_rejects_an_id_that_is_not_a_uuid() {
        let body = br#"{"success":true,"result":{"id":"tunnel-1","name":"","hostname":"random.trycloudflare.com","account_tag":"abc123","secret":"c2VjcmV0"}}"#;
        let error = parse_response(body).unwrap_err();
        assert!(error.to_string().contains("invalid tunnel id"), "{error}");
    }

    #[test]
    fn quick_response_rejects_hostname_that_is_not_a_dns_name() {
        let response = |hostname: &str| {
            serde_json::to_vec(&serde_json::json!({
                "success": true,
                "result": {
                    "id": "6ea05ba1-9e0e-4f0d-9e9e-3d0f0f0f0f0f",
                    "hostname": hostname,
                    "account_tag": "a",
                    "secret": "c2VjcmV0",
                }
            }))
            .unwrap()
        };
        for hostname in [
            "random.trycloudflare.com\r\nINFO forged",
            "random.trycloudflare.com/path",
            "user@random.trycloudflare.com",
            "random trycloudflare com",
            "https://",
        ] {
            assert!(
                parse_response(&response(hostname)).is_err(),
                "accepted {hostname:?}"
            );
        }
        for hostname in [
            "random.trycloudflare.com",
            "https://random.trycloudflare.com",
        ] {
            let tunnel = parse_response(&response(hostname)).unwrap();
            assert_eq!(tunnel.url(), "https://random.trycloudflare.com");
        }
    }

    #[test]
    fn quick_response_error_status_is_typed() {
        let error = parse_api_response(429, b"rate limited").unwrap_err();
        match error {
            Error::Tunnel(crate::tunnel::Error::QuickTunnelStatus { status, message }) => {
                assert_eq!(status, 429);
                assert_eq!(message, "rate limited");
            }
            other => panic!("expected the HTTP status, got {other:?}"),
        }
    }

    #[test]
    fn quick_api_error_text_is_bounded_and_escaped() {
        let mut body = b"denied\r\nINFO forged log line \x1b[2J".to_vec();
        body.resize(MAXIMUM_ERROR_TEXT_CHARS * 4, b'x');
        let status = parse_api_response(500, &body).unwrap_err().to_string();
        let payload =
            br#"{"success":false,"errors":[{"code":1,"message":"no\r\nINFO forged\u001b[2J"}]}"#;
        let api = parse_response(payload).unwrap_err().to_string();
        for message in [&status, &api] {
            assert!(
                !message.chars().any(char::is_control),
                "control characters in {message:?}"
            );
            assert!(message.contains("INFO forged"), "{message}");
        }
        assert!(
            status.len() < MAXIMUM_ERROR_TEXT_CHARS + 128,
            "{}",
            status.len()
        );
    }

    #[test]
    fn quick_response_rejects_api_error_payload() {
        let body = br#"{"success":false,"errors":[{"code":10000,"message":"nope"}]}"#;
        let error = parse_response(body).unwrap_err();
        assert!(error.to_string().contains("10000: nope"), "{error}");
    }

    #[test]
    fn quick_tunnel_rejects_invalid_secret_base64() {
        let body = br#"{"tunnel_id":"6ea05ba1-9e0e-4f0d-9e9e-3d0f0f0f0f0f","name":"","hostname":"x.trycloudflare.com","account_tag":"a","secret":"not!base64"}"#;
        assert!(serde_json::from_slice::<QuickTunnel>(body).is_err());
    }
}
