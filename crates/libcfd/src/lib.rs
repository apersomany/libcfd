#![warn(missing_docs)]

//! A Cloudflare Tunnel client library.
//!
//! `libcfd` connects to the Cloudflare edge and serves tunnel traffic through
//! handlers in your own process.
//!
//! # Getting started
//!
//! [`create_quick_tunnel`] requests a temporary `*.trycloudflare.com`
//! tunnel, and [`run_quick_tunnel`] serves it with an HTTP handler:
//!
//! ```no_run
//! # #[cfg(all(feature = "quick-tunnel", feature = "quic-edge"))]
//! # mod example {
//! use libcfd::{
//!     Body, HttpOrigin, HttpResponder, QuickTunnelOptions, Request, Response, RunOptions,
//!     create_quick_tunnel, run_quick_tunnel,
//! };
//!
//! struct Hello;
//!
//! impl HttpOrigin for Hello {
//!     fn handle(&self, _request: Request, respond: HttpResponder) {
//!         respond.send(Response::new(
//!             http::StatusCode::OK,
//!             http::HeaderMap::new(),
//!             Body::from_bytes(b"hello from libcfd".to_vec()),
//!         ));
//!     }
//! }
//!
//! pub async fn run() -> Result<(), libcfd::Error> {
//!     let tunnel = create_quick_tunnel(&QuickTunnelOptions::default()).await?;
//!     println!("listening on {}", tunnel.url());
//!
//!     let shutdown = async {
//!         let _ = tokio::signal::ctrl_c().await;
//!     };
//!     run_quick_tunnel(tunnel, Hello, shutdown, &RunOptions::default()).await
//! }
//! # }
//! # fn main() {}
//! ```
//!
//! [`EdgeConnector`] is the general entry point. It accepts any [`Tunnel`],
//! including a [`NamedTunnel`] loaded from a credentials file or connector
//! token. It also takes an [`Origin`] with optional WebSocket and TCP
//! handlers, and an [`EdgeOptions`] that selects the [`Transport`] and
//! tunes retries and shutdown.
//!
//! # Runtime
//!
//! The public API exposes no executor types, and every public future is
//! `Send`. Network operations use Tokio internally, so they must run inside a
//! Tokio runtime with I/O and time enabled. The library never creates a
//! runtime itself.
//!
//! [`HttpOrigin::handle`] and [`StreamOrigin::connect`] are synchronous and
//! must not block. Respond immediately, or move the single-use responder into
//! a task you spawn yourself.
//!
//! # Feature flags
//!
//! | Feature | Default | Description |
//! |---|:---:|---|
//! | `quick-tunnel` | ✓ | [`QuickTunnel`] and [`create_quick_tunnel`] |
//! | `named-tunnel` | ✓ | [`NamedTunnel`] |
//! | `quic-edge` | ✓ | QUIC transport using quinn |
//! | `h2-edge` | ✓ | HTTP/2 transport |
//! | `quic-edge-quiche` | | QUIC transport using quiche; replaces quinn when enabled |
//! | `axum-origin` | | `AxumOrigin` adapter for axum routers (HTTP only) |
//!
//! [`EdgeConnector`] requires at least one tunnel feature and one transport.
//! [`Transport::Auto`] falls back from QUIC to HTTP/2 and requires both.

// The edge_connection cfg (any tunnel + any edge transport) is emitted by build.rs; transports compile only with a tunnel feature so every feature combination stays buildable.
#[cfg(edge_connection)]
pub mod edge;
mod error;
pub mod origin;
#[cfg(all(feature = "quick-tunnel", quic_any))]
mod run;
#[cfg(any_tunnel)]
pub mod tunnel;

#[cfg(edge_connection)]
pub use edge::{
    EdgeConnector, EdgeOptions, RemoteConfiguration, Transport, default_configuration_json,
};
pub use error::Error;
#[cfg(feature = "axum-origin")]
pub use origin::axum::AxumOrigin;
pub use origin::{
    Body, HttpOrigin, HttpResponder, Origin, ReadHalf, Request, Response, Stream, StreamOrigin,
    StreamResponder, TcpResponder, WebSocketConnection, WebSocketResponder, WriteHalf,
    websocket_accept,
};
#[cfg(all(feature = "quick-tunnel", quic_any))]
pub use run::{RunOptions, run_quick_tunnel};
#[cfg(feature = "named-tunnel")]
pub use tunnel::NamedTunnel;
#[cfg(any_tunnel)]
pub use tunnel::Tunnel;
#[cfg(feature = "quick-tunnel")]
pub use tunnel::{QuickTunnel, QuickTunnelOptions, create_quick_tunnel};
