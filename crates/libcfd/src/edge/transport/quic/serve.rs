//! Serving incoming edge streams to the origin handlers.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use libcfd_rpc::quic::{
    ConnectRequest, ConnectResponse, ConnectionType, DATA_STREAM_PROTOCOL_SIGNATURE, HTTP_HOST_KEY,
    HTTP_METHOD_KEY, HTTP_STATUS_KEY, PROTOCOL_V1, RPC_STREAM_PROTOCOL_SIGNATURE,
    encode_connect_response, read_connect_request,
};
use libcfd_rpc::{AsyncStream, CloudflaredHandler};
use tokio::sync::oneshot;

use crate::edge::configuration::EdgeConfigurationHandler;
use crate::edge::control::RPC_TIMEOUT;
use crate::edge::transport::quic::{QuicConnection, QuicStream};
use crate::error::{Error, Result};
use crate::origin::{
    Body, CopyBuffer, HttpResponder, Origin, Request, Response, Stream, TcpResponder,
    WebSocketResponder, pump, wait_outcome,
};

const HEADER_KEY_PREFIX: &str = "HttpHeader:";
/// Max bytes drained from an unread request body after the handler returns.
const DRAIN_LIMIT: u64 = 256 * 1024;
/// Max time spent draining an unread request body after the handler returns.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// How long after the response the handler has to drop the request body for
/// libcfd to drain the rest of it.
const BODY_DROP_TIMEOUT: Duration = Duration::from_millis(500);

/// Accepts incoming streams and dispatches each new data stream to a
/// per-request task. The control stream (id 0) is never yielded by
/// `accept_stream`. A stream is released once its last handle drops. Once `stop_accepting` fires, in-flight streams get the
/// grace period to finish.
pub(crate) async fn serve_requests(
    connection: Arc<QuicConnection>,
    origin: Arc<Origin>,
    configuration_handler: Arc<EdgeConfigurationHandler>,
    stop_accepting: Arc<crate::edge::event::Event>,
    grace_period: Duration,
) -> Result<()> {
    let mut tasks = tokio::task::JoinSet::new();
    let result = loop {
        tokio::select! {
            _ = stop_accepting.notified() => break Ok(()),
            joined = tasks.join_next(), if !tasks.is_empty() => {
                match joined {
                    Some(Ok(Err(error))) => {
                        tracing::debug!("request stream failed: {error}");
                    }
                    Some(Ok(Ok(()))) => {}
                    Some(Err(error)) => {
                        tracing::debug!("request stream task failed: {error}");
                    }
                    None => {}
                }
            }
            accepted = connection.accept_stream() => {
                match accepted {
                    Ok(Some(stream)) => {
                        let origin = origin.clone();
                        let configuration_handler = configuration_handler.clone();
                        tasks.spawn(async move {
                            serve_stream(origin.as_ref(), configuration_handler.as_ref(), stream)
                                .await
                        });
                    }
                    Ok(None) => {
                        break Err(Error::quic(
                            connection
                                .close_reason()
                                .unwrap_or_else(|| "connection closed".into()),
                        ));
                    }
                    Err(error) => break Err(error),
                }
            }
        }
    };
    if stop_accepting.is_fired() {
        let _ = tokio::time::timeout(grace_period, async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    result
}

pub(super) async fn serve_stream(
    origin: &Origin,
    configuration_handler: &EdgeConfigurationHandler,
    stream: QuicStream,
) -> Result<()> {
    dispatch_stream(origin, configuration_handler, stream.clone()).await?;
    // Closing the connection drops what the edge has not received yet, so
    // the stream counts as in flight until it has.
    stream.delivered().await;
    Ok(())
}

async fn dispatch_stream(
    origin: &Origin,
    configuration_handler: &EdgeConfigurationHandler,
    mut stream: QuicStream,
) -> Result<()> {
    let mut signature = [0u8; 6];
    stream.read_exact(&mut signature).await?;
    if signature == RPC_STREAM_PROTOCOL_SIGNATURE {
        return handle_rpc_stream(stream, configuration_handler).await;
    }
    if signature != DATA_STREAM_PROTOCOL_SIGNATURE {
        return Err(Error::quic(format!(
            "stream {} has no data-stream signature",
            stream.id()
        )));
    }
    let mut version = [0u8; 2];
    stream.read_exact(&mut version).await?;
    if version != PROTOCOL_V1 {
        return Err(Error::quic(format!(
            "stream {} has unsupported protocol version",
            stream.id()
        )));
    }

    let connect = read_connect_request(&mut stream).await?;
    tracing::trace!(
        stream = stream.id(),
        connection_type = ?connect.connection_type,
        destination = %connect.destination,
        "edge requested a connection"
    );
    match connect.connection_type {
        ConnectionType::Http => handle_quic_http(origin, connect, stream).await,
        ConnectionType::Websocket => handle_quic_websocket(origin, connect, stream).await,
        ConnectionType::Tcp => handle_quic_tcp(origin, connect, stream).await,
    }
}

/// The request body handed to the HTTP handler. The drop of `_reading` tells
/// the serve task that the handler is done with it.
struct RequestBody {
    stream: QuicStream,
    _reading: oneshot::Sender<()>,
}

impl AsyncRead for RequestBody {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_read(context, buffer)
    }
}

async fn handle_quic_http(
    origin: &Origin,
    connect: ConnectRequest,
    stream: QuicStream,
) -> Result<()> {
    let (reading, body_dropped) = oneshot::channel();
    let request_body = RequestBody {
        stream: stream.clone(),
        _reading: reading,
    };
    let request = build_request(&connect, Body::from_reader(request_body))?;

    let method = request.method.clone();
    let (responder, receiver) = HttpResponder::channel();
    origin.http.handle(request, responder);
    let response = match wait_for_origin(&stream, receiver).await? {
        Ok(response) => response.without_forbidden_body(&method),
        Err(message) => return write_stream_error(&stream, &message).await,
    };

    let mut response_stream = stream.clone();
    let metadata = encode_response_metadata(&response);
    let connect_response = ConnectResponse {
        error: String::new(),
        metadata,
    };
    if let Err(error) = write_response_preamble(&mut response_stream, &connect_response).await {
        stream.cancel_write();
        return Err(error);
    }

    let mut body = response.body;
    if let Err(error) = write_body(&mut body, &mut response_stream).await {
        stream.cancel_write();
        return Err(error);
    }
    tracing::trace!(stream = stream.id(), "response sent");

    response_stream.finish();
    // Drain what the handler left of the request body so the edge's
    // flow-control credit is not held forever. A handler that still holds the
    // body may be reading it; the stream is released when it drops the body.
    if tokio::time::timeout(BODY_DROP_TIMEOUT, body_dropped)
        .await
        .is_ok()
    {
        drain_unread(stream).await;
    }
    Ok(())
}

async fn handle_quic_websocket(
    origin: &Origin,
    connect: ConnectRequest,
    stream: QuicStream,
) -> Result<()> {
    let Some(websocket) = &origin.websocket else {
        return write_stream_error(&stream, "no websocket origin handler").await;
    };
    let request = build_request(&connect, Body::empty())?;
    let (responder, receiver) = WebSocketResponder::channel();
    websocket.connect(request, responder);
    let connection = match wait_for_origin(&stream, receiver).await? {
        Ok(connection) => connection,
        Err(message) => return write_stream_error(&stream, &message).await,
    };

    let mut response_stream = stream.clone();
    let metadata = encode_response_metadata(&connection.response);
    let connect_response = ConnectResponse {
        error: String::new(),
        metadata,
    };
    write_response_preamble(&mut response_stream, &connect_response).await?;

    pump_until_stopped(connection.origin, &stream).await
}

async fn handle_quic_tcp(
    origin: &Origin,
    connect: ConnectRequest,
    stream: QuicStream,
) -> Result<()> {
    let Some(tcp) = &origin.tcp else {
        return write_stream_error(&stream, "no tcp origin handler").await;
    };
    let request = Request::tcp(&connect.destination);
    let (responder, receiver) = TcpResponder::channel();
    tcp.connect(request, responder);
    let origin_stream = match wait_for_origin(&stream, receiver).await? {
        Ok(origin_stream) => origin_stream,
        Err(message) => return write_stream_error(&stream, &message).await,
    };

    let mut response_stream = stream.clone();
    write_response_preamble(&mut response_stream, &ConnectResponse::default()).await?;

    pump_until_stopped(origin_stream, &stream).await
}

/// Handles edge-initiated RPC streams: the edge bootstraps the connector's
/// `CloudflaredServer` interface and calls `updateConfiguration` to push the
/// remotely managed tunnel configuration (and UDP session methods, which
/// libcfd answers with an error).
async fn handle_rpc_stream(
    stream: QuicStream,
    configuration_handler: &EdgeConfigurationHandler,
) -> Result<()> {
    let result = serve_rpc_stream(stream.clone(), configuration_handler, RPC_TIMEOUT).await;
    // cloudflared closes the RPC stream gracefully however the exchange ended.
    stream.finish();
    result
}

/// Serves an edge RPC stream for at most `timeout`, then lets it close, as
/// cloudflared bounds each edge RPC stream by its RPC timeout. Otherwise a
/// stream the edge leaves open holds a task and an incoming-stream slot for
/// the rest of the connection.
async fn serve_rpc_stream<S: AsyncStream>(
    mut stream: S,
    handler: &impl CloudflaredHandler,
    timeout: Duration,
) -> Result<()> {
    match tokio::time::timeout(timeout, libcfd_rpc::serve_cloudflared(&mut stream, handler)).await {
        Ok(result) => result.map_err(Error::from),
        Err(_) => {
            tracing::debug!("closing edge RPC stream after {timeout:?}");
            Ok(())
        }
    }
}

/// Waits for the handler's outcome, or fails once the edge stops the stream,
/// so a visitor that leaves before the origin answers does not keep the
/// stream open for as long as the handler takes.
async fn wait_for_origin<T>(
    stream: &QuicStream,
    receiver: tokio::sync::oneshot::Receiver<std::result::Result<T, String>>,
) -> Result<std::result::Result<T, String>> {
    tokio::select! {
        outcome = wait_outcome(receiver) => Ok(outcome),
        () = stream.stopped() => Err(stopped_error(stream)),
    }
}

/// Pumps a WebSocket or TCP stream until both directions end or the edge
/// stops the stream.
async fn pump_until_stopped(origin: Stream, stream: &QuicStream) -> Result<()> {
    tokio::select! {
        () = pump(origin, stream.clone(), stream.clone()) => Ok(()),
        () = stream.stopped() => Err(stopped_error(stream)),
    }
}

fn stopped_error(stream: &QuicStream) -> Error {
    Error::quic(format!("edge stopped stream {}", stream.id()))
}

async fn write_stream_error(stream: &QuicStream, message: &str) -> Result<()> {
    let mut response_stream = stream.clone();
    let connect_response = ConnectResponse {
        error: message.to_string(),
        metadata: vec![(HTTP_STATUS_KEY.to_string(), "502".to_string())],
    };
    write_response_preamble(&mut response_stream, &connect_response).await?;
    response_stream.finish();
    Ok(())
}

/// Writes the data-stream signature, protocol version and connect response
/// in one write, so they leave in as few packets as possible.
async fn write_response_preamble(
    stream: &mut QuicStream,
    response: &ConnectResponse,
) -> Result<()> {
    let message = encode_connect_response(response);
    let mut preamble = Vec::with_capacity(
        DATA_STREAM_PROTOCOL_SIGNATURE.len() + PROTOCOL_V1.len() + message.len(),
    );
    preamble.extend_from_slice(&DATA_STREAM_PROTOCOL_SIGNATURE);
    preamble.extend_from_slice(PROTOCOL_V1);
    preamble.extend_from_slice(&message);
    stream.write_all(&preamble).await?;
    Ok(())
}

/// Copies a response body to the edge until it ends or the edge stops the
/// stream: a [`Body::from_bytes`] body in one write, any other body through a
/// [`CopyBuffer`]. Watching for the stop while the body is idle keeps a
/// visitor that went away from leaving this task, and its stream, waiting on
/// the origin.
async fn write_body(body: &mut Body, stream: &mut QuicStream) -> Result<()> {
    let stopped = stream.stopped();
    tokio::pin!(stopped);
    let identifier = stream.id();
    let stopped_error = || Error::quic(format!("edge stopped stream {identifier}"));
    if let Some(bytes) = body.take_bytes() {
        return tokio::select! {
            written = stream.write_all(&bytes) => written.map_err(Error::edge_io),
            () = &mut stopped => Err(stopped_error()),
        };
    }
    let mut buffer = CopyBuffer::new();
    loop {
        let bytes_read = tokio::select! {
            read = body.read(buffer.as_mut()) => read.map_err(Error::edge_io)?,
            () = &mut stopped => return Err(stopped_error()),
        };
        if bytes_read == 0 {
            return Ok(());
        }
        stream
            .write_all(buffer.filled(bytes_read))
            .await
            .map_err(Error::edge_io)?;
    }
}

fn build_request(connect: &ConnectRequest, body: Body) -> Result<Request> {
    let mut method = http::Method::GET;
    let mut headers = http::HeaderMap::new();
    for (key, value) in &connect.metadata {
        if key == HTTP_METHOD_KEY {
            // Like Go's `http.NewRequest`, an empty method means GET and an invalid one fails the request.
            method = if value.is_empty() {
                http::Method::GET
            } else {
                http::Method::from_bytes(value.as_bytes())
                    .map_err(|_| Error::quic(format!("invalid request method {value:?}")))?
            };
        } else if key == HTTP_HOST_KEY
            && let Ok(header_value) = http::HeaderValue::from_str(value)
        {
            headers.insert(http::header::HOST, header_value);
        } else if let Some(name) = key.strip_prefix(HEADER_KEY_PREFIX)
            && let (Ok(header_name), Ok(header_value)) = (
                http::HeaderName::from_bytes(name.as_bytes()),
                http::HeaderValue::from_str(value),
            )
        {
            headers.append(header_name, header_value);
        }
    }
    let uri = http::Uri::try_from(connect.destination.as_str()).map_err(|error| {
        Error::quic(format!(
            "invalid request destination {:?}: {error}",
            connect.destination
        ))
    })?;
    Ok(Request::new(method, uri, headers, body))
}

fn encode_response_metadata(response: &Response) -> Vec<(String, String)> {
    let mut metadata = vec![(
        HTTP_STATUS_KEY.to_string(),
        response.status.as_u16().to_string(),
    )];
    for (name, value) in response.headers.iter() {
        let value_text = match value.to_str() {
            Ok(text) => text.to_string(),
            Err(_) => String::from_utf8_lossy(value.as_bytes()).to_string(),
        };
        metadata.push((format!("{HEADER_KEY_PREFIX}{name}"), value_text));
    }
    metadata
}

async fn drain_unread(stream: QuicStream) {
    let mut drain = stream.clone();
    if !drain_within_limits(&mut drain, DRAIN_TIMEOUT).await {
        // Stop the read side so abandoned uploads beyond the drain limit do not hold the flow-control window open (cloudflared cancels the stream too).
        stream.stop_read();
    }
}

/// Reads and discards what is left of a request body within the byte, read
/// count and time limits. Returns whether the body ended within them.
async fn drain_within_limits<R: AsyncRead + Unpin>(drain: &mut R, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buffer = [0u8; 8192];
    let mut total: u64 = 0;
    let mut read = 0;
    loop {
        let result = tokio::time::timeout_at(deadline, drain.read(&mut buffer)).await;
        match result {
            Ok(Ok(0)) => return true,
            Ok(Ok(bytes_read)) => {
                total = total.saturating_add(bytes_read as u64);
                if total >= DRAIN_LIMIT {
                    return false;
                }
            }
            Ok(Err(_)) | Err(_) => return false,
        }
        read += 1;
        if read > 4096 {
            return false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_DRAIN_TIMEOUT: Duration = Duration::from_millis(300);

    fn http_request() -> ConnectRequest {
        ConnectRequest {
            destination: "http://example.com/path".into(),
            connection_type: ConnectionType::Http,
            metadata: vec![
                ("HttpMethod".into(), "POST".into()),
                ("HttpHost".into(), "example.com".into()),
                ("HttpHeader:content-type".into(), "text/plain".into()),
            ],
        }
    }

    #[test]
    fn build_request_maps_connect_metadata() {
        let request = build_request(&http_request(), Body::empty()).unwrap();
        assert_eq!(request.method, http::Method::POST);
        assert_eq!(request.uri, "http://example.com/path");
        assert_eq!(request.headers[http::header::HOST], "example.com");
        assert_eq!(request.headers["content-type"], "text/plain");
    }

    #[test]
    fn build_request_rejects_an_invalid_method() {
        let mut connect = http_request();
        connect.metadata[0].1 = "GET /other".into();
        assert!(build_request(&connect, Body::empty()).is_err());

        connect.metadata[0].1 = String::new();
        let request = build_request(&connect, Body::empty()).unwrap();
        assert_eq!(request.method, http::Method::GET);
    }

    #[tokio::test]
    async fn rpc_stream_left_open_by_the_edge_is_closed_after_the_timeout() {
        use tokio_util::compat::TokioAsyncReadCompatExt;

        let (connector, edge) = tokio::io::duplex(64 * 1024);
        let handler = EdgeConfigurationHandler::new(None);
        let serving = serve_rpc_stream(connector.compat(), &handler, Duration::from_millis(100));
        let edge_session = async {
            let mut client = libcfd_rpc::RpcClient::new(edge.compat());
            client.bootstrap().await.unwrap();
            // The edge keeps the stream open without further calls.
            std::future::pending::<()>().await;
        };
        let outcome = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::select! {
                result = serving => result,
                () = edge_session => unreachable!(),
            }
        })
        .await;
        assert!(
            matches!(outcome, Ok(Ok(()))),
            "an idle edge RPC stream must be released after the timeout"
        );
    }

    #[tokio::test]
    async fn draining_a_slowly_sent_body_stops_after_a_bounded_time() {
        use tokio::io::AsyncWriteExt as _;
        use tokio_util::compat::TokioAsyncReadCompatExt;

        let (connector, mut edge) = tokio::io::duplex(64 * 1024);
        // One byte well inside each per-read timeout, for as long as the drain reads.
        tokio::spawn(async move {
            while edge.write_all(b"x").await.is_ok() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        let mut connector = connector.compat();
        let reached_end = tokio::time::timeout(
            TEST_DRAIN_TIMEOUT * 10,
            drain_within_limits(&mut connector, TEST_DRAIN_TIMEOUT),
        )
        .await
        .expect("a slowly sent body kept the drain running");
        assert!(!reached_end);
    }

    #[test]
    fn encode_response_metadata_serializes_status_and_headers() {
        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::CONTENT_TYPE, "text/plain".parse().unwrap());
        let response = Response::new(http::StatusCode::OK, headers, Body::empty());
        let metadata = encode_response_metadata(&response);
        assert!(metadata.contains(&("HttpStatus".into(), "200".into())));
        assert!(metadata.contains(&("HttpHeader:content-type".into(), "text/plain".into())));
    }
}
