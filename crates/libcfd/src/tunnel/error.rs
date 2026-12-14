//! Errors from tunnel identities and the quick tunnel HTTP API.

use thiserror::Error;

/// Errors from tunnel identities and the quick tunnel HTTP API.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    /// The quick tunnel HTTP API rejected the request or returned an error.
    #[cfg(feature = "quick-tunnel")]
    #[error("quick tunnel API error: {0}")]
    QuickTunnelApi(String),
    /// The quick tunnel HTTP API answered with an HTTP error status, such as
    /// 429 when it is rate-limiting this address.
    #[cfg(feature = "quick-tunnel")]
    #[error("quick tunnel API returned status {status}: {message}")]
    QuickTunnelStatus {
        /// The HTTP status code.
        status: u16,
        /// The start of the response body, decoded as UTF-8 with invalid
        /// bytes replaced and control characters escaped.
        message: String,
    },
    /// The quick tunnel HTTP API response could not be parsed.
    #[cfg(feature = "quick-tunnel")]
    #[error("quick tunnel API response was malformed: {0}")]
    QuickTunnelResponse(String),
    /// The HTTP request to the quick tunnel API failed.
    #[cfg(feature = "quick-tunnel")]
    #[error("quick tunnel API request failed: {0}")]
    QuickTunnelRequest(#[source] std::io::Error),
    /// Named tunnel credentials file or connector token could not be loaded or parsed.
    #[cfg(feature = "named-tunnel")]
    #[error("named tunnel credentials error: {0}")]
    NamedTunnelCredentials(String),
    /// A tunnel id could not be parsed as a UUID.
    #[error("invalid tunnel id: {0}")]
    InvalidTunnelIdentifier(String),
}
