//! Transport-neutral request, response and body types.

use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::io::{self, AsyncRead};

/// Incoming HTTP request from the edge.
#[derive(Debug)]
pub struct Request {
    /// HTTP method sent by the edge.
    pub method: http::Method,
    /// Request target URI as received from the edge.
    pub uri: http::Uri,
    /// Request headers forwarded from the edge (internal tunnel headers are stripped).
    pub headers: http::HeaderMap,
    /// Request body streamed incrementally from the edge without pre-buffering.
    ///
    /// Handlers may respond before consuming the full body; both QUIC and
    /// HTTP/2 attempt a bounded drain of unread bytes after sending the
    /// response to release flow-control credit.
    pub body: Body,
}

impl Request {
    /// Builds a request from its parts.
    pub fn new(method: http::Method, uri: http::Uri, headers: http::HeaderMap, body: Body) -> Self {
        Self {
            method,
            uri,
            headers,
            body,
        }
    }

    /// Builds the TCP-proxy request the transports hand to a
    /// [`StreamOrigin<TcpResponder>`](crate::StreamOrigin):
    /// the destination host rides in the URI (`http://<host>[:port]`).
    #[cfg(edge_connection)]
    pub(crate) fn tcp(host: &str) -> Self {
        let uri = http::Uri::try_from(format!("http://{host}")).unwrap_or_default();
        Self::new(
            http::Method::GET,
            uri,
            http::HeaderMap::new(),
            Body::empty(),
        )
    }
}

/// HTTP response to send back to the edge.
#[derive(Debug)]
pub struct Response {
    /// HTTP status code sent back to the edge.
    pub status: http::StatusCode,
    /// Response headers forwarded to the client.
    pub headers: http::HeaderMap,
    /// Response body streamed back to the edge.
    pub body: Body,
}

impl Response {
    /// Builds a response from its parts.
    pub fn new(status: http::StatusCode, headers: http::HeaderMap, body: Body) -> Self {
        Self {
            status,
            headers,
            body,
        }
    }

    /// Drops the body where HTTP allows none: in every response to `HEAD`, and
    /// in 204 and 304 responses. HTTP servers do this for their handlers, so
    /// handlers written for one leave it to the transport.
    #[cfg(edge_connection)]
    pub(crate) fn without_forbidden_body(mut self, method: &http::Method) -> Self {
        if *method == http::Method::HEAD
            || self.status == http::StatusCode::NO_CONTENT
            || self.status == http::StatusCode::NOT_MODIFIED
        {
            self.body = Body::empty();
        }
        self
    }
}

/// Streaming byte body backed by owned bytes or an on-demand reader.
///
/// Implements `futures_io::AsyncRead`.
pub struct Body {
    inner: BodyInner,
    size_hint: Option<u64>,
}

enum BodyInner {
    Empty,
    Bytes(futures_util::io::Cursor<Vec<u8>>),
    Reader(Pin<Box<dyn AsyncRead + Send>>),
}

impl Body {
    /// An empty body.
    pub fn empty() -> Self {
        Self {
            inner: BodyInner::Empty,
            size_hint: Some(0),
        }
    }

    /// A body backed by bytes owned in memory.
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        let size_hint = Some(bytes.len() as u64);
        Self {
            inner: BodyInner::Bytes(futures_util::io::Cursor::new(bytes)),
            size_hint,
        }
    }

    /// A streaming body backed by a reader that produces chunks on demand.
    pub fn from_reader(reader: impl AsyncRead + Send + 'static) -> Self {
        Self {
            inner: BodyInner::Reader(Box::pin(reader)),
            size_hint: None,
        }
    }

    /// The expected body length, when known.
    pub fn size_hint(&self) -> Option<u64> {
        self.size_hint
    }

    /// Takes the unread bytes of a body built with [`Body::from_bytes`], so a
    /// transport can send them without copying them through a read buffer.
    /// Leaves an empty body behind. Returns `None` for other bodies.
    #[cfg_attr(not(edge_connection), allow(dead_code))]
    pub(crate) fn take_bytes(&mut self) -> Option<Vec<u8>> {
        if !matches!(self.inner, BodyInner::Bytes(_)) {
            return None;
        }
        let BodyInner::Bytes(cursor) = std::mem::replace(&mut self.inner, BodyInner::Empty) else {
            unreachable!("checked above");
        };
        self.size_hint = Some(0);
        let position = usize::try_from(cursor.position()).unwrap_or(usize::MAX);
        let mut bytes = cursor.into_inner();
        bytes.drain(..position.min(bytes.len()));
        Some(bytes)
    }

    /// Reads the whole body into memory.
    pub async fn collect(&mut self) -> std::io::Result<Vec<u8>> {
        let mut buffer = Vec::new();
        io::copy(self, &mut buffer).await?;
        Ok(buffer)
    }
}

impl AsyncRead for Body {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        match &mut self.inner {
            BodyInner::Empty => Poll::Ready(Ok(0)),
            BodyInner::Bytes(cursor) => {
                futures_util::io::AsyncRead::poll_read(Pin::new(&mut *cursor), context, buffer)
            }
            BodyInner::Reader(reader) => reader.as_mut().poll_read(context, buffer),
        }
    }
}

impl std::fmt::Debug for Body {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Body")
            .field("size_hint", &self.size_hint)
            .finish()
    }
}

#[cfg(all(test, edge_connection))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn take_bytes_returns_only_the_unread_bytes() {
        use futures_util::io::AsyncReadExt as _;
        let mut body = Body::from_bytes(b"hello world".to_vec());
        let mut first = [0u8; 6];
        body.read_exact(&mut first).await.unwrap();
        assert_eq!(body.take_bytes().as_deref(), Some(&b"world"[..]));
        assert_eq!(body.size_hint(), Some(0));
        assert_eq!(body.take_bytes().as_deref(), None);
        assert!(
            Body::from_reader(futures_util::io::empty())
                .take_bytes()
                .is_none()
        );
    }

    #[test]
    fn only_responses_that_may_have_a_body_keep_it() {
        use http::{HeaderMap, Method, StatusCode};
        let kept = |method: Method, status: StatusCode| {
            Response::new(status, HeaderMap::new(), Body::from_bytes(vec![0; 5]))
                .without_forbidden_body(&method)
                .body
                .size_hint()
                == Some(5)
        };
        assert!(kept(Method::GET, StatusCode::OK));
        assert!(kept(Method::POST, StatusCode::NOT_FOUND));
        assert!(!kept(Method::HEAD, StatusCode::OK));
        assert!(!kept(Method::GET, StatusCode::NO_CONTENT));
        assert!(!kept(Method::GET, StatusCode::NOT_MODIFIED));
    }

    #[test]
    fn tcp_request_sets_destination_uri() {
        let request = Request::tcp("10.0.0.1:8080");
        assert_eq!(request.uri.to_string(), "http://10.0.0.1:8080/");
    }
}
