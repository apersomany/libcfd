//! Per-stream request handling for the HTTP/2 edge connection.

use std::sync::Arc;

use bytes::Bytes;
use futures_util::io::{AsyncReadExt, AsyncWriteExt};
use h2::RecvStream;
use h2::server::SendResponse;

use crate::error::{Error, Result};
use crate::origin::{
    Body, CopyBuffer, HttpResponder, Request, Response, TcpResponder, WebSocketResponder, pump,
    wait_outcome,
};

use libcfd_rpc::CloudflaredHandler;

use super::H2Shared;
use super::StreamType;
use super::classify;
use super::headers::{
    INTERNAL_UPGRADE_HEADER, RESPONSE_METADATA_CLOUDFLARED, RESPONSE_METADATA_HEADER,
    encode_response_headers,
};
use super::stream::{ReceiveStreamReader, SendStreamWriter, answer_and_drain};
use super::websocket_accept;

pub(crate) async fn handle_stream(
    request: http::Request<RecvStream>,
    respond: SendResponse<Bytes>,
    shared: Arc<H2Shared>,
) -> Result<()> {
    match classify(request.headers()) {
        StreamType::Http => handle_h2_http(request, respond, shared).await,
        StreamType::Websocket => handle_h2_websocket(request, respond, shared).await,
        StreamType::Tcp => handle_h2_tcp(request, respond, shared).await,
        StreamType::Configuration => handle_h2_configuration(request, respond, shared).await,
        StreamType::Control => Ok(()),
    }
}

async fn handle_h2_http(
    request: http::Request<RecvStream>,
    mut respond: SendResponse<Bytes>,
    shared: Arc<H2Shared>,
) -> Result<()> {
    let (parts, body) = request.into_parts();
    let mut headers = parts.headers;
    headers.remove(INTERNAL_UPGRADE_HEADER);
    insert_host_header(&mut headers, &parts.uri);
    let method = parts.method.clone();
    let (reader, unread_body) = ReceiveStreamReader::with_unread_return(body);
    let request = Request::new(parts.method, parts.uri, headers, Body::from_reader(reader));
    let (responder, receiver) = HttpResponder::channel();
    shared.origin.http.handle(request, responder);
    let answer = async move {
        match wait_for_origin(receiver, &mut respond).await? {
            Ok(response) => {
                write_h2_response(respond, response.without_forbidden_body(&method)).await
            }
            Err(message) => write_h2_error(respond, &message),
        }
    };
    answer_and_drain(answer, unread_body).await
}

/// Waits for the origin handler's outcome. Fails once the edge resets the
/// stream, so a request whose visitor left does not keep its task until a slow
/// handler answers.
async fn wait_for_origin<T>(
    receiver: tokio::sync::oneshot::Receiver<std::result::Result<T, String>>,
    respond: &mut SendResponse<Bytes>,
) -> Result<std::result::Result<T, String>> {
    tokio::select! {
        outcome = wait_outcome(receiver) => Ok(outcome),
        reset = std::future::poll_fn(|context| respond.poll_reset(context)) => {
            let reason = reset.map_err(|error| Error::h2(error.to_string()))?;
            Err(Error::h2(format!("edge reset the stream: {reason}")))
        }
    }
}

async fn handle_h2_websocket(
    request: http::Request<RecvStream>,
    mut respond: SendResponse<Bytes>,
    shared: Arc<H2Shared>,
) -> Result<()> {
    let Some(websocket) = &shared.origin.websocket else {
        return write_h2_error(respond, "no websocket origin handler");
    };
    let (parts, body) = request.into_parts();
    let mut headers = parts.headers;
    headers.remove(INTERNAL_UPGRADE_HEADER);
    insert_host_header(&mut headers, &parts.uri);
    let request = Request::new(parts.method, parts.uri, headers, Body::empty());
    let (responder, receiver) = WebSocketResponder::channel();
    websocket.connect(request, responder);
    let connection = match wait_for_origin(receiver, &mut respond).await? {
        Ok(connection) => connection,
        Err(message) => return write_h2_error(respond, &message),
    };
    let send = write_h2_headers(&mut respond, &connection.response)?;
    pump(
        connection.origin,
        ReceiveStreamReader::new(body),
        SendStreamWriter::new(send),
    )
    .await;
    Ok(())
}

async fn handle_h2_tcp(
    request: http::Request<RecvStream>,
    mut respond: SendResponse<Bytes>,
    shared: Arc<H2Shared>,
) -> Result<()> {
    let Some(tcp) = &shared.origin.tcp else {
        return write_h2_error(respond, "no tcp origin handler");
    };
    let (parts, body) = request.into_parts();
    let host = request_host(&parts);
    let request = Request::tcp(&host);
    let (responder, receiver) = TcpResponder::channel();
    tcp.connect(request, responder);
    let origin_stream = match wait_for_origin(receiver, &mut respond).await? {
        Ok(origin_stream) => origin_stream,
        Err(message) => return write_h2_error(respond, &message),
    };
    let mut acknowledgement_headers = http::HeaderMap::new();
    if let Some(key) = parts.headers.get("sec-websocket-key")
        && let Ok(key) = key.to_str()
    {
        acknowledgement_headers.insert("connection", "Upgrade".parse().unwrap());
        acknowledgement_headers.insert("upgrade", "websocket".parse().unwrap());
        acknowledgement_headers.insert(
            "sec-websocket-accept",
            websocket_accept(key).parse().unwrap(),
        );
    }
    let acknowledgement = Response::new(
        http::StatusCode::SWITCHING_PROTOCOLS,
        acknowledgement_headers,
        Body::empty(),
    );
    let send = write_h2_headers(&mut respond, &acknowledgement)?;
    pump(
        origin_stream,
        ReceiveStreamReader::new(body),
        SendStreamWriter::new(send),
    )
    .await;
    Ok(())
}

async fn handle_h2_configuration(
    request: http::Request<RecvStream>,
    mut respond: SendResponse<Bytes>,
    shared: Arc<H2Shared>,
) -> Result<()> {
    #[derive(serde::Deserialize)]
    struct ConfigurationUpdateBody {
        version: i32,
        #[serde(rename = "config")]
        configuration: serde_json::Value,
    }
    let (_, body) = request.into_parts();
    let mut reader = ReceiveStreamReader::new(body);
    let mut data = Vec::new();
    reader.read_to_end(&mut data).await?;
    let parsed = serde_json::from_slice::<ConfigurationUpdateBody>(&data);
    let response = match parsed {
        Ok(body) => {
            let configuration = serde_json::to_vec(&body.configuration)
                .map_err(|error| Error::h2(error.to_string()))?;
            shared
                .configuration_handler
                .update_configuration(body.version, &configuration)
        }
        Err(error) => libcfd_rpc::UpdateConfigurationResponse {
            latest_applied_version: -1,
            error: format!("config update body is not valid JSON: {error}"),
        },
    };
    // cloudflared's reply: `{"lastAppliedVersion":N,"err":null}` on success.
    #[derive(serde::Serialize)]
    struct ConfigurationUpdateReply<'a> {
        #[serde(rename = "lastAppliedVersion")]
        last_applied_version: i32,
        #[serde(rename = "err")]
        error: Option<&'a str>,
    }
    let reply = serde_json::to_string(&ConfigurationUpdateReply {
        last_applied_version: response.latest_applied_version,
        error: (!response.error.is_empty()).then_some(response.error.as_str()),
    })
    .map_err(|error| Error::h2(error.to_string()))?;
    let send = respond
        .send_response(http::Response::new(()), false)
        .map_err(|error| Error::h2(error.to_string()))?;
    let mut writer = SendStreamWriter::new(send);
    writer.write_all(reply.as_bytes()).await?;
    writer.close().await?;
    Ok(())
}

/// Writes an HTTP/2 response and streams the response body.
async fn write_h2_response(mut respond: SendResponse<Bytes>, response: Response) -> Result<()> {
    if response.body.size_hint() == Some(0) {
        let empty = response;
        let mut http_response = http::Response::builder()
            .status(remap_status(empty.status))
            .body(())
            .unwrap();
        *http_response.headers_mut() = encode_response_headers(&empty);
        respond
            .send_response(http_response, true)
            .map_err(|error| Error::h2(error.to_string()))?;
        return Ok(());
    }
    let send = write_h2_headers(&mut respond, &response)?;
    let mut writer = SendStreamWriter::new(send);
    let mut body = response.body;
    if let Some(bytes) = body.take_bytes() {
        writer.write_bytes(Bytes::from(bytes)).await?;
        writer.close().await?;
        return Ok(());
    }
    // Watch for a reset while the origin body is idle: otherwise a client
    // that went away leaves this task waiting on the origin indefinitely.
    let mut buffer = CopyBuffer::new();
    loop {
        let bytes_read = tokio::select! {
            read = body.read(buffer.as_mut()) => read?,
            reset = std::future::poll_fn(|context| writer.poll_reset(context)) => {
                let reason = reset.map_err(|error| Error::h2(error.to_string()))?;
                return Err(Error::h2(format!("edge reset the stream: {reason}")));
            }
        };
        if bytes_read == 0 {
            break;
        }
        writer.write_all(buffer.filled(bytes_read)).await?;
    }
    writer.close().await?;
    Ok(())
}

/// Sends HTTP/2 response headers with end-of-stream unset and returns the body
/// send stream.
fn write_h2_headers(
    respond: &mut SendResponse<Bytes>,
    response: &Response,
) -> Result<h2::SendStream<Bytes>> {
    let mut http_response = http::Response::builder()
        .status(remap_status(response.status))
        .body(())
        .unwrap();
    *http_response.headers_mut() = encode_response_headers(response);
    respond
        .send_response(http_response, false)
        .map_err(|error| Error::h2(format!("failed to send response headers: {error}")))
}

/// Answers a failed request as cloudflared does: a bodyless 502 marked as
/// coming from cloudflared, so the edge shows its own error page. The
/// message stays in the log; it may describe internal addresses.
fn write_h2_error(mut respond: SendResponse<Bytes>, message: &str) -> Result<()> {
    tracing::debug!("origin request failed: {message}");
    let mut http_response = http::Response::builder()
        .status(http::StatusCode::BAD_GATEWAY)
        .body(())
        .unwrap();
    http_response.headers_mut().insert(
        RESPONSE_METADATA_HEADER,
        http::HeaderValue::from_static(RESPONSE_METADATA_CLOUDFLARED),
    );
    respond
        .send_response(http_response, true)
        .map_err(|error| Error::h2(error.to_string()))?;
    Ok(())
}

/// HTTP/2 has no 101; cloudflared remaps it to 200.
fn remap_status(status: http::StatusCode) -> http::StatusCode {
    if status == http::StatusCode::SWITCHING_PROTOCOLS {
        http::StatusCode::OK
    } else {
        status
    }
}

/// Sets `Host` from `:authority`, where the edge's HTTP/2 client puts it, so
/// handlers see the same header as over QUIC.
fn insert_host_header(headers: &mut http::HeaderMap, uri: &http::Uri) {
    if !headers.contains_key(http::header::HOST)
        && let Some(authority) = uri.authority()
        && let Ok(host) = http::HeaderValue::from_str(authority.as_str())
    {
        headers.insert(http::header::HOST, host);
    }
}

/// The TCP destination, like Go's `Request.Host`: the `Host` header or the
/// whole `:authority`, port included.
fn request_host(parts: &http::request::Parts) -> String {
    if let Some(host) = parts.headers.get(http::header::HOST)
        && let Ok(host) = host.to_str()
        && !host.is_empty()
    {
        return host.to_string();
    }
    parts
        .uri
        .authority()
        .map_or("", |authority| authority.as_str())
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "quick-tunnel")]
    use std::time::Duration;

    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn configuration_update_reply_matches_cloudflared() {
        use super::super::test_support;

        let (mut server, mut client) = test_support::pair().await;
        let shared = test_support::shared(crate::origin::Origin::http(
            |_: Request, _: HttpResponder| {},
        ));
        let request = http::Request::post("http://localhost/")
            .header(INTERNAL_UPGRADE_HEADER, super::super::CONFIGURATION_UPDATE)
            .body(())
            .unwrap();
        let (response, mut send) = client.send_request(request, false).unwrap();
        send.send_data(
            Bytes::from_static(br#"{"version":2,"config":{"ingress":[]}}"#),
            true,
        )
        .unwrap();
        let serving = async {
            let (request, respond) = server.accept().await.unwrap().unwrap();
            handle_stream(request, respond, shared).await.unwrap();
            std::future::poll_fn(|context| server.poll_closed(context)).await
        };
        let reply = async {
            let response = response.await.unwrap();
            test_support::read_body(response.into_body()).await.unwrap()
        };
        let reply = tokio::select! {
            reply = reply => reply,
            _ = serving => panic!("connection closed before the reply"),
        };
        assert_eq!(
            String::from_utf8(reply).unwrap(),
            r#"{"lastAppliedVersion":2,"err":null}"#
        );
    }

    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn unread_body_does_not_hold_up_other_uploads_during_a_long_response() {
        use super::super::test_support;

        /// Uploads `length` bytes and returns the response once they are sent.
        async fn upload(
            client: h2::client::SendRequest<Bytes>,
            path: &str,
            length: usize,
        ) -> h2::client::ResponseFuture {
            let request = http::Request::post(format!("http://localhost{path}"))
                .body(())
                .unwrap();
            let (response, mut send) = client
                .ready()
                .await
                .unwrap()
                .send_request(request, false)
                .unwrap();
            let mut data = Bytes::from(vec![0; length]);
            while !data.is_empty() {
                send.reserve_capacity(data.len());
                let capacity = std::future::poll_fn(|context| send.poll_capacity(context)).await;
                let chunk = data.split_to(capacity.unwrap().unwrap().min(data.len()));
                send.send_data(chunk, data.is_empty()).unwrap();
            }
            response
        }

        let (mut server, client) = test_support::pair().await;
        let shared = test_support::shared(crate::origin::Origin::http(
            |mut request: Request, respond: HttpResponder| {
                let respond_with = |respond: HttpResponder, body| {
                    respond.send(Response::new(
                        http::StatusCode::OK,
                        http::HeaderMap::new(),
                        body,
                    ));
                };
                if request.uri.path() == "/events" {
                    // Ignores the body and answers with an event stream that stays open.
                    drop(request);
                    let (reader, writer) = tokio::io::duplex(64);
                    std::mem::forget(writer);
                    let reader = tokio_util::compat::TokioAsyncReadCompatExt::compat(reader);
                    respond_with(respond, Body::from_reader(reader));
                } else {
                    tokio::spawn(async move {
                        request.body.collect().await.unwrap();
                        respond_with(respond, Body::empty());
                    });
                }
            },
        ));
        tokio::spawn(async move {
            while let Some(Ok((request, respond))) = server.accept().await {
                tokio::spawn(handle_stream(request, respond, shared.clone()));
            }
        });

        // h2's default window, for each stream and for the connection.
        const WINDOW: usize = 65_535;
        let events = upload(client.clone(), "/events", WINDOW).await;
        let _events = events.await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            upload(client, "/upload", 1).await.await.unwrap();
        })
        .await
        .expect("an unread request body held the connection's window");
    }

    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn http_stream_ends_when_edge_resets_during_idle_response_body() {
        use super::super::test_support;

        /// A response body that never produces data, like an idle event stream.
        struct IdleBody;

        impl futures_io::AsyncRead for IdleBody {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _context: &mut std::task::Context<'_>,
                _buffer: &mut [u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                std::task::Poll::Pending
            }
        }

        let (mut server, mut client) = test_support::pair().await;
        let shared = test_support::shared(crate::origin::Origin::http(
            |_: Request, respond: HttpResponder| {
                respond.send(Response::new(
                    http::StatusCode::OK,
                    http::HeaderMap::new(),
                    Body::from_reader(IdleBody),
                ));
            },
        ));
        let request = http::Request::get("http://localhost/events")
            .body(())
            .unwrap();
        let (response, send) = client.send_request(request, true).unwrap();
        let (request, respond) = server.accept().await.unwrap().unwrap();
        let handling = tokio::spawn(handle_stream(request, respond, shared));
        let driver = tokio::spawn(async move {
            std::future::poll_fn(|context| server.poll_closed(context)).await
        });
        let response = response.await.unwrap();
        // The client goes away: dropping its handles resets the stream.
        drop(response);
        drop(send);
        let finished = tokio::time::timeout(std::time::Duration::from_secs(2), handling).await;
        driver.abort();
        assert!(
            finished.is_ok(),
            "the stream task kept waiting on the origin body after the edge reset the stream"
        );
    }

    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn tcp_stream_destination_keeps_the_port() {
        use super::super::test_support;
        use crate::origin::{Origin, StreamOrigin, TcpResponder};

        struct Destination(std::sync::mpsc::Sender<http::Uri>);

        impl StreamOrigin<TcpResponder> for Destination {
            fn connect(&self, request: Request, respond: TcpResponder) {
                self.0.send(request.uri).unwrap();
                respond.fail("not connecting in this test");
            }
        }

        let (mut server, mut client) = test_support::pair().await;
        let (destination_tx, destination_rx) = std::sync::mpsc::channel();
        let shared = test_support::shared(
            Origin::http(|_: Request, _: HttpResponder| {}).with_tcp(Destination(destination_tx)),
        );
        // The edge's Go client carries the destination in `:authority`.
        let request = http::Request::get("http://db.internal:5432")
            .header(super::super::INTERNAL_TCP_SOURCE_HEADER, "tcp")
            .body(())
            .unwrap();
        let (_response, _send) = client.send_request(request, false).unwrap();
        let (request, respond) = server.accept().await.unwrap().unwrap();
        let handling = handle_stream(request, respond, shared);
        tokio::select! {
            result = handling => result.unwrap(),
            _ = std::future::poll_fn(|context| server.poll_closed(context)) => {}
        }
        assert_eq!(
            destination_rx
                .try_recv()
                .unwrap()
                .authority()
                .unwrap()
                .as_str(),
            "db.internal:5432"
        );
    }

    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn http_request_carries_the_host_header() {
        use super::super::test_support;

        let (mut server, mut client) = test_support::pair().await;
        let (host_tx, host_rx) = std::sync::mpsc::channel();
        let shared = test_support::shared(crate::origin::Origin::http(
            move |request: Request, respond: HttpResponder| {
                host_tx
                    .send(request.headers.get(http::header::HOST).cloned())
                    .unwrap();
                respond.fail("not answering in this test");
            },
        ));
        // The edge's Go client carries the host in `:authority`, not a Host header.
        let request = http::Request::get("http://app.example.com/path")
            .body(())
            .unwrap();
        let (_response, _send) = client.send_request(request, true).unwrap();
        let (request, respond) = server.accept().await.unwrap().unwrap();
        tokio::select! {
            result = handle_stream(request, respond, shared) => result.unwrap(),
            _ = std::future::poll_fn(|context| server.poll_closed(context)) => {}
        }
        assert_eq!(
            host_rx
                .try_recv()
                .unwrap()
                .as_ref()
                .map(|host| host.to_str().unwrap()),
            Some("app.example.com")
        );
    }

    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn handler_failure_is_reported_as_a_libcfd_error_without_its_message() {
        use super::super::test_support;

        let (mut server, mut client) = test_support::pair().await;
        let shared = test_support::shared(crate::origin::Origin::http(
            |_: Request, respond: HttpResponder| {
                respond.fail("connect to 10.0.0.5:8080 failed");
            },
        ));
        let request = http::Request::get("http://app.example.com/")
            .body(())
            .unwrap();
        let (response, _send) = client.send_request(request, true).unwrap();
        let (request, respond) = server.accept().await.unwrap().unwrap();
        let handling = tokio::spawn(handle_stream(request, respond, shared));
        let driver = tokio::spawn(async move {
            std::future::poll_fn(|context| server.poll_closed(context)).await
        });
        let response = response.await.unwrap();
        handling.await.unwrap().unwrap();
        assert_eq!(response.status(), http::StatusCode::BAD_GATEWAY);
        assert_eq!(
            response.headers().get(RESPONSE_METADATA_HEADER).unwrap(),
            r#"{"src":"cloudflared"}"#,
            "the edge must not pass a libcfd failure to the visitor as an origin response"
        );
        let body = test_support::read_body(response.into_body()).await.unwrap();
        driver.abort();
        assert!(body.is_empty(), "the handler's message reached the visitor");
    }

    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn http_stream_ends_when_edge_resets_before_the_response() {
        use super::super::test_support;

        let (mut server, mut client) = test_support::pair().await;
        // The handler keeps the responder and never answers, like a long poll.
        let (responder_tx, _responder_rx) = std::sync::mpsc::channel();
        let shared = test_support::shared(crate::origin::Origin::http(
            move |_: Request, respond: HttpResponder| responder_tx.send(respond).unwrap(),
        ));
        let request = http::Request::get("http://localhost/poll")
            .body(())
            .unwrap();
        let (_response, mut send) = client.send_request(request, false).unwrap();
        let (request, respond) = server.accept().await.unwrap().unwrap();
        let handling = tokio::spawn(handle_stream(request, respond, shared));
        tokio::spawn(async move { while server.accept().await.is_some() {} });
        send.send_reset(h2::Reason::CANCEL);
        tokio::time::timeout(std::time::Duration::from_secs(2), handling)
            .await
            .expect("the stream task kept waiting for the handler after the reset")
            .unwrap()
            .unwrap_err();
    }

    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn head_response_is_sent_without_its_body() {
        use super::super::test_support;

        let (mut server, mut client) = test_support::pair().await;
        let shared = test_support::shared(crate::origin::Origin::http(
            |_: Request, respond: HttpResponder| {
                let mut headers = http::HeaderMap::new();
                headers.insert(http::header::CONTENT_LENGTH, 5.into());
                respond.send(Response::new(
                    http::StatusCode::OK,
                    headers,
                    Body::from_bytes(b"hello".to_vec()),
                ));
            },
        ));
        let request = http::Request::head("http://app.example.com/")
            .body(())
            .unwrap();
        let (response, _send) = client.send_request(request, true).unwrap();
        let (request, respond) = server.accept().await.unwrap().unwrap();
        handle_stream(request, respond, shared).await.unwrap();
        let driver = tokio::spawn(async move {
            std::future::poll_fn(|context| server.poll_closed(context)).await
        });
        let response = response.await.unwrap();
        assert_eq!(response.headers()[http::header::CONTENT_LENGTH], "5");
        let body = test_support::read_body(response.into_body()).await;
        driver.abort();
        assert!(body.expect("the edge rejected the response").is_empty());
    }

    #[test]
    fn h2_status_remapper_maps_switching_protocols_to_ok() {
        assert_eq!(
            remap_status(http::StatusCode::SWITCHING_PROTOCOLS),
            http::StatusCode::OK
        );
        assert_eq!(remap_status(http::StatusCode::OK), http::StatusCode::OK);
    }
}
