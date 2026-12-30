//! QUIC connection to the Cloudflare edge.
//!
//! Two backends are available, selected by feature:
//!
//! - `quic-edge-quinn` (default, implied by `quic-edge`): quinn with the
//!   pure-Rust rustls/ring crypto provider;
//! - `quic-edge-quiche`: quiche with its BoringSSL backend.
//!
//! Feature flags may coexist, but only one backend is selected: enabling
//! `quic-edge-quiche` alongside `quic-edge` or `quic-edge-quinn` selects
//! quiche (see the crate's build.rs), including with `--all-features`.

pub(crate) mod serve;

#[cfg(all(test, libcfd_perf, feature = "quic-edge-quinn"))]
mod perf;
#[cfg(all(test, feature = "quic-edge-quinn"))]
mod tests;

#[cfg(feature = "quic-edge-quiche")]
mod quiche;
#[cfg(quic_quinn)]
mod quinn;

#[cfg(quic_quiche)]
pub(crate) use quiche::{QuicConnection, QuicStream};
#[cfg(quic_quinn)]
pub(crate) use quinn::{QuicConnection, QuicStream};

use std::time::Duration;

/// TLS server name used for the QUIC edge connection (cloudflared uses the
/// same value).
pub(crate) const EDGE_SNI: &str = "quic.cftunnel.com";
/// ALPN protocol advertised on the QUIC edge connection.
pub(crate) const EDGE_ALPN: &[u8] = b"argotunnel";

pub(crate) const MAXIMUM_DATAGRAM_SIZE: u16 = 1350;
pub(crate) const MAXIMUM_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(1);
/// The receive windows quiche starts with; it grows them as they fill.
#[cfg_attr(not(quic_quiche), allow(dead_code))]
pub(crate) const STREAM_RECEIVE_WINDOW: u64 = 512 * 1024;
#[cfg_attr(not(quic_quiche), allow(dead_code))]
pub(crate) const CONNECTION_RECEIVE_WINDOW: u64 = 2 * 1024 * 1024;
/// The largest receive windows libcfd lets a stream and the connection grow
/// to: cloudflared's defaults for `--quic-stream-level-flow-control-limit`
/// (6 MiB) and `--quic-connection-level-flow-control-limit` (30 MiB), up to
/// which quic-go grows its windows from 512 KiB.
pub(crate) const MAXIMUM_STREAM_RECEIVE_WINDOW: u64 = 6 * 1024 * 1024;
pub(crate) const MAXIMUM_CONNECTION_RECEIVE_WINDOW: u64 = 30 * 1024 * 1024;
/// Request streams the edge may hold open at once on one connection. Every
/// long-lived request (a WebSocket, a TCP stream, an event stream) keeps one
/// open for its whole life. cloudflared allows 2^60; quinn reserves a table
/// entry for each allowed stream when the connection starts, so this stays
/// bounded.
pub(crate) const MAXIMUM_INCOMING_STREAMS: u64 = 16 * 1024;
/// The edge opens no unidirectional streams of its own.
pub(crate) const MAXIMUM_INCOMING_UNIDIRECTIONAL_STREAMS: u64 = 256;
