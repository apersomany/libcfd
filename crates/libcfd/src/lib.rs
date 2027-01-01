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
//! The public API is runtime-agnostic and exposes no executor types, and every
//! public future is `Send`. Network execution runs on Tokio, so the application
//! must provide a Tokio runtime with I/O and time enabled; the library never
//! creates a runtime itself.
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
//! | `named-tunnel` | ✓ | [`NamedTunnel`] from credentials files or connector tokens |
//! | `quic-edge` | ✓ | QUIC transport (enables `quic-edge-quinn`) |
//! | `quic-edge-quinn` | ✓ | QUIC transport using quinn (pure-Rust rustls/ring) |
//! | `h2-edge` | ✓ | HTTP/2 transport |
//! | `quic-edge-quiche` | | QUIC transport using quiche (BoringSSL); replaces quinn when enabled |
//! | `axum-origin` | | `AxumOrigin` adapter for axum routers (HTTP only) |
//!
//! [`EdgeConnector`] requires at least one tunnel feature and one transport.
//! [`Transport::Auto`] falls back from QUIC to HTTP/2 and requires both.

// Transports require a tunnel identity, so build.rs gates edge behind edge_connection.
#[cfg(edge_connection)]
pub mod edge;
mod error;
pub mod origin;
#[cfg(all(test, libcfd_perf))]
mod perf_support;
#[cfg(all(feature = "quick-tunnel", quic_any))]
mod run;
#[cfg(any(edge_connection, feature = "quick-tunnel"))]
mod socket;
#[cfg(any(feature = "quick-tunnel", h2_any, all(edge_connection, quic_quinn)))]
mod tls;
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
#[cfg(any(edge_connection, feature = "quick-tunnel"))]
pub use socket::{ConfigureSocket, NewSocket, SocketKind, SocketPurpose};
#[cfg(feature = "named-tunnel")]
pub use tunnel::NamedTunnel;
#[cfg(any_tunnel)]
pub use tunnel::Tunnel;
#[cfg(feature = "quick-tunnel")]
pub use tunnel::{QuickTunnel, QuickTunnelOptions, create_quick_tunnel};
