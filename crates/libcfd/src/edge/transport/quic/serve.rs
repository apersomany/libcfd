//! Serving incoming edge streams to the origin handlers.

use std::sync::Arc;
use std::time::Duration;

use futures_util::io::{AsyncReadExt, AsyncWriteExt};
use libcfd_rpc::quic::{
    ConnectRequest, ConnectResponse, ConnectionType, DATA_STREAM_PROTOCOL_SIGNATURE, HTTP_HOST_KEY,
    HTTP_METHOD_KEY, HTTP_STATUS_KEY, PROTOCOL_V1, RPC_STREAM_PROTOCOL_SIGNATURE,
    read_connect_request, write_connect_response,
};

use crate::edge::configuration::EdgeConfigurationHandler;
use crate::edge::transport::quic::{QuicConnection, QuicStream};
use crate::error::{Error, Result};
use crate::origin::{
    Body, HttpResponder, Origin, Request, Response, TcpResponder, WebSocketResponder, pump,
    wait_outcome,
};

const HEADER_KEY_PREFIX: &str = "HttpHeader:";
/// Max bytes drained from an unread request body after the handler returns.
const DRAIN_LIMIT: u64 = 256 * 1024;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Accepts incoming streams and dispatches each new data stream to a
/// per-request task. The control stream (id 0) is never yielded by
/// `accept_stream`. Completed streams are removed from the active set so it
/// stays bounded. Once `stop_accepting` fires, in-flight streams get the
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
                        let stream_id = stream.id();
                        let origin = origin.clone();
                        let configuration_handler = configuration_handler.clone();
                        let connection = connection.clone();
                        tasks.spawn(async move {
                            let result = serve_stream(
                                origin.as_ref(),
                                configuration_handler.as_ref(),
                                stream,
                            )
                            .await;
                            connection.release(stream_id);
                            result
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

async fn serve_stream(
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

async fn handle_quic_http(
    origin: &Origin,
    connect: ConnectRequest,
    stream: QuicStream,
) -> Result<()> {
    let request = build_request(&connect, Body::from_reader(stream.clone()))?;

    let (responder, receiver) = HttpResponder::channel();
    origin.http.handle(request, responder);
    let response = match wait_outcome(receiver).await {
        Ok(response) => response,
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
    let copied = futures_util::io::copy(&mut body, &mut response_stream).await;
    match copied {
        Ok(_) => {}
        Err(error) => {
            stream.cancel_write();
            return Err(Error::edge_io(error));
        }
    }
    tracing::trace!(stream = stream.id(), "response sent");

    // Drain unconsumed request body bytes so the edge's flow-control credit is not held forever.
    response_stream.finish();
    drain_unread(stream).await;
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
    let connection = match wait_outcome(receiver).await {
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

    pump(connection.origin, stream.clone(), stream.clone()).await;
    Ok(())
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
    let origin_stream = match wait_outcome(receiver).await {
        Ok(origin_stream) => origin_stream,
        Err(message) => return write_stream_error(&stream, &message).await,
    };

    let mut response_stream = stream.clone();
    write_response_preamble(&mut response_stream, &ConnectResponse::default()).await?;

    pump(origin_stream, stream.clone(), stream.clone()).await;
    Ok(())
}

/// Handles edge-initiated RPC streams: the edge bootstraps the connector's
/// `CloudflaredServer` interface and calls `updateConfiguration` to push the
/// remotely-managed tunnel configuration (and UDP session methods, which
/// libcfd answers with an error).
async fn handle_rpc_stream(
    mut stream: QuicStream,
    configuration_handler: &EdgeConfigurationHandler,
) -> Result<()> {
    libcfd_rpc::serve_cloudflared(&mut stream, configuration_handler)
        .await
        .map_err(Error::from)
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

async fn write_response_preamble(
    stream: &mut QuicStream,
    response: &ConnectResponse,
) -> Result<()> {
    stream.write_all(&DATA_STREAM_PROTOCOL_SIGNATURE).await?;
    stream.write_all(PROTOCOL_V1).await?;
    write_connect_response(stream, response).await?;
    Ok(())
}

fn build_request(connect: &ConnectRequest, body: Body) -> Result<Request> {
    let mut method = http::Method::GET;
    let mut headers = http::HeaderMap::new();
    for (key, value) in &connect.metadata {
        if key == HTTP_METHOD_KEY {
            method = http::Method::from_bytes(value.as_bytes()).unwrap_or(http::Method::GET);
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
    let mut drain = stream;
    let mut buffer = [0u8; 8192];
    let mut total: u64 = 0;
    let mut read = 0;
    let mut gave_up = false;
    loop {
        let result = tokio::time::timeout(DRAIN_TIMEOUT, drain.read(&mut buffer)).await;
        match result {
            Ok(Ok(bytes_read)) if bytes_read > 0 => {
                total = total.saturating_add(bytes_read as u64);
                if total >= DRAIN_LIMIT {
                    gave_up = true;
                    break;
                }
            }
            Ok(Ok(_)) => break, // EOF
            Ok(Err(_)) => {
                gave_up = true;
                break;
            }
            Err(_) => {
                gave_up = true;
                break; // drain timed out; give up
            }
        }
        read += 1;
        if read > 4096 {
            gave_up = true;
            break;
        }
    }
    if gave_up {
        // Stop the read side so abandoned uploads beyond the drain limit do not hold the flow-control window open (cloudflared cancels the stream too).
        drain.stop_read();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn classifies_http_request() {
        let request = build_request(&http_request(), Body::empty()).unwrap();
        assert_eq!(request.method, http::Method::POST);
        assert_eq!(request.uri, "http://example.com/path");
        assert_eq!(request.headers[http::header::HOST], "example.com");
        assert_eq!(request.headers["content-type"], "text/plain");
    }

    #[test]
    fn classifies_tcp_request() {
        let connect = ConnectRequest {
            destination: "10.0.0.1:8080".into(),
            connection_type: ConnectionType::Tcp,
            metadata: vec![],
        };
        let request = Request::tcp(&connect.destination);
        assert_eq!(request.uri.to_string(), "http://10.0.0.1:8080/");
    }

    #[test]
    fn encodes_response_metadata() {
        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::CONTENT_TYPE, "text/plain".parse().unwrap());
        let response = Response::new(http::StatusCode::OK, headers, Body::empty());
        let metadata = encode_response_metadata(&response);
        assert!(metadata.contains(&("HttpStatus".into(), "200".into())));
        assert!(metadata.contains(&("HttpHeader:content-type".into(), "text/plain".into())));
    }
}
