//! Consumer-provided origin handling.
//!
//! An [`HttpOrigin`] receives HTTP requests arriving from the Cloudflare edge
//! and produces responses. A [`StreamOrigin`] handles WebSocket upgrades and
//! raw TCP streams; the responder type fixes which contract it satisfies.
//! Outcomes form a hierarchy: [`Response`] (headers plus a one-way body),
//! [`WebSocketConnection`] (a `101` handshake plus a bidirectional
//! [`Stream`]), and a raw [`Stream`] that the transport acknowledges itself.
//! Request and response types are transport-neutral and runtime-agnostic.

mod error;
pub use error::Error;
mod pump;
mod responder;

#[cfg(feature = "axum-origin")]
pub mod axum;
pub mod http;
pub mod stream;

pub use self::http::body::{Body, Request, Response};
pub use http::HttpOrigin;
pub use pump::websocket_accept;
#[cfg(edge_connection)]
pub(crate) use pump::{CopyBuffer, pump};
#[cfg_attr(not(edge_connection), allow(unused_imports))]
pub(crate) use responder::wait_outcome;
pub use responder::{HttpResponder, StreamResponder, TcpResponder, WebSocketResponder};
pub use stream::{ReadHalf, Stream, StreamOrigin, WebSocketConnection, WriteHalf};

use std::sync::Arc;

/// Origin handlers a tunnel run dispatches to.
///
/// Every run requires an [`HttpOrigin`]; WebSocket and TCP stream handlers are
/// optional and enabled with [`Origin::with_websocket`] and
/// [`Origin::with_tcp`].
#[cfg_attr(not(edge_connection), allow(dead_code))]
pub struct Origin {
    pub(crate) http: Arc<dyn HttpOrigin>,
    pub(crate) websocket: Option<Arc<dyn StreamOrigin<WebSocketResponder>>>,
    pub(crate) tcp: Option<Arc<dyn StreamOrigin<TcpResponder>>>,
}

impl Origin {
    /// Creates an origin with an HTTP handler.
    pub fn http<O>(http: O) -> Self
    where
        O: HttpOrigin + 'static,
    {
        Self {
            http: Arc::new(http),
            websocket: None,
            tcp: None,
        }
    }

    /// Adds a WebSocket handler.
    pub fn with_websocket<O>(mut self, websocket: O) -> Self
    where
        O: StreamOrigin<WebSocketResponder> + 'static,
    {
        self.websocket = Some(Arc::new(websocket));
        self
    }

    /// Adds a raw TCP handler.
    ///
    /// The edge opens raw TCP streams for private network routes. A public
    /// hostname with a `tcp://` service, which clients reach through
    /// `cloudflared access tcp`, arrives at the WebSocket handler instead,
    /// with the TCP bytes inside binary messages (see the `tcp_forward`
    /// example).
    pub fn with_tcp<O>(mut self, tcp: O) -> Self
    where
        O: StreamOrigin<TcpResponder> + 'static,
    {
        self.tcp = Some(Arc::new(tcp));
        self
    }
}
