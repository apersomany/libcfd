//! Origin handlers used by the live tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use libcfd::{Body, HttpOrigin, HttpResponder, Request, Response};
#[cfg(quic_quinn)]
use libcfd::{Stream, StreamOrigin, WebSocketConnection, WebSocketResponder, websocket_accept};
#[cfg(quic_quinn)]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(quic_quinn)]
use tokio_util::compat::TokioAsyncReadCompatExt;

/// Responds with `{label}:{request path}` and counts invocations.
#[derive(Clone)]
pub struct PathEchoOrigin {
    label: &'static str,
    served: Arc<AtomicUsize>,
}

impl PathEchoOrigin {
    pub fn new(label: &'static str) -> Self {
        Self {
            label,
            served: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn served(&self) -> usize {
        self.served.load(Ordering::SeqCst)
    }
}

impl HttpOrigin for PathEchoOrigin {
    fn handle(&self, request: Request, respond: HttpResponder) {
        self.served.fetch_add(1, Ordering::SeqCst);
        let body = format!("{}:{}", self.label, request.uri.path());
        respond.send(Response::new(
            http::StatusCode::OK,
            http::HeaderMap::new(),
            Body::from_bytes(body.into_bytes()),
        ));
    }
}

#[cfg(quic_quinn)]
fn echo_stream() -> Stream {
    let (mut application_end, libcfd_end) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let mut buffer = [0u8; 8192];
        loop {
            match application_end.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(bytes_read) => {
                    if application_end
                        .write_all(&buffer[..bytes_read])
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });
    Stream::from_io(libcfd_end.compat())
}

/// Answers WebSocket upgrades with the RFC 6455 handshake and echoes the
/// raw frame bytes back.
#[cfg(quic_quinn)]
#[derive(Clone)]
pub struct WebSocketEchoOrigin;

#[cfg(quic_quinn)]
impl StreamOrigin<WebSocketResponder> for WebSocketEchoOrigin {
    fn connect(&self, request: Request, respond: WebSocketResponder) {
        let origin = echo_stream();
        let mut headers = http::HeaderMap::new();
        let key = request
            .headers
            .get("sec-websocket-key")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        headers.insert(
            http::header::SEC_WEBSOCKET_ACCEPT,
            websocket_accept(key).parse().expect("valid header value"),
        );
        respond.upgrade(WebSocketConnection {
            response: Response::new(
                http::StatusCode::SWITCHING_PROTOCOLS,
                headers,
                Body::empty(),
            ),
            origin,
        });
    }
}
