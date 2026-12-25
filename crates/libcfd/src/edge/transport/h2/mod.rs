//! HTTP/2 edge connection.
//!
//! Mirrors cloudflared's `connection/http2.go`: libcfd dials the edge over
//! TLS (SNI `h2.cftunnel.com`, no ALPN) and acts as the HTTP/2 server; the
//! edge opens streams toward libcfd. The first edge stream carrying
//! `Cf-Cloudflared-Proxy-Connection-Upgrade: control-stream` hosts the
//! registration RPC in its body.

pub(crate) mod headers;
#[cfg(all(test, libcfd_perf, feature = "quick-tunnel"))]
mod perf;
mod register;
pub(crate) mod stream;
mod streams;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::net::TcpStream;

use crate::edge::configuration::EdgeConfigurationHandler;
use crate::edge::control::{self, RegistrationOptions};
use crate::edge::event::Event;
use crate::edge::transport::tls;
use crate::error::{Error, Result};
use crate::origin::Origin;
use crate::socket::{self, ConfigureSocket, SocketPurpose};
use crate::tunnel::Tunnel;

pub(crate) use crate::origin::websocket_accept;
pub(crate) use headers::{
    CONFIGURATION_UPDATE, CONTROL_STREAM_UPGRADE, INTERNAL_TCP_SOURCE_HEADER,
    INTERNAL_UPGRADE_HEADER, WEBSOCKET_UPGRADE,
};

type TlsStream = tokio_rustls::client::TlsStream<TcpStream>;

/// The TLS server name cloudflared uses for HTTP/2 edge connections.
const EDGE_H2_SNI: &str = "h2.cftunnel.com";

/// State shared between the HTTP/2 connection task and per-stream tasks.
pub(crate) struct H2Shared {
    pub tunnel: Arc<Tunnel>,
    pub origin: Arc<Origin>,
    pub registration_options: Arc<RegistrationOptions>,
    pub configuration_json: Arc<Vec<u8>>,
    pub configuration_handler: Arc<EdgeConfigurationHandler>,
    pub shutdown: Arc<Event>,
    pub control_shutdown: Arc<Event>,
    /// Fires once registration completes on the control stream.
    pub registered: Event,
    pub grace_period: Duration,
}

/// An HTTP/2 connection to the edge.
pub(crate) struct H2EdgeConnection {
    connection: h2::server::Connection<TlsStream, Bytes>,
    /// The local socket IP (4 or 16 bytes), sent as `originLocalIp`.
    pub(crate) local_ip: Vec<u8>,
}

impl H2EdgeConnection {
    /// Dials the edge and completes the TLS + HTTP/2 handshakes.
    pub(crate) async fn connect(
        peer: SocketAddr,
        load_system_roots: bool,
        ca_certificate_pem: Option<&[u8]>,
        configure_socket: Option<&ConfigureSocket>,
    ) -> Result<H2EdgeConnection> {
        let configuration = tls::tls_client_configuration(load_system_roots, ca_certificate_pem)?;
        let connector = tokio_rustls::TlsConnector::from(Arc::new(configuration));

        let tcp = socket::connect_tcp(peer, SocketPurpose::Edge, configure_socket).await?;
        let local_ip = control::socket_ip_bytes(&tcp.local_addr()?);
        let server_name = rustls_pki_types::ServerName::try_from(EDGE_H2_SNI.to_string())
            .map_err(|error| Error::h2(format!("invalid edge sni: {error}")))?;
        let tls = connector
            .connect(server_name, tcp)
            .await
            .map_err(|error| Error::h2(format!("tls handshake failed: {error}")))?;

        let connection = server_builder()
            .handshake(tls)
            .await
            .map_err(|error| Error::h2(format!("http2 handshake failed: {error}")))?;
        Ok(H2EdgeConnection {
            connection,
            local_ip,
        })
    }

    /// Serves the connection until the edge closes it or shutdown fires:
    /// accepts edge streams, runs the registration RPC on the control
    /// stream, and dispatches request streams to the origin handlers.
    ///
    /// On shutdown, keeps accepting streams until the control task's
    /// unregister completes, then sends GOAWAY and drives the connection
    /// while draining streams within the grace period before aborting and
    /// joining remaining tasks. Dropping the future aborts its tasks and drops
    /// the underlying connection without graceful cleanup.
    pub(crate) async fn serve(self, shared: Arc<H2Shared>) -> Result<()> {
        serve_connection(self.connection, shared).await
    }
}

/// The receive windows libcfd advertises on HTTP/2 edge connections, per
/// stream and for the whole connection. cloudflared's Go `http2.Server`
/// advertises 1 MiB for both; h2's default of 64 KiB limits each upload to
/// 64 KiB per round trip to the edge.
const RECEIVE_WINDOW: u32 = 1024 * 1024;

/// Requests that may be reset before they are accepted.
const MAXIMUM_PENDING_RESETS: usize = 1 << 16;
/// Overhead that unread small DATA frames may add up to; h2 counts up to 256
/// bytes for each.
const DATA_FRAME_BUDGET: usize = 64 * 1024 * 1024;

/// libcfd's HTTP/2 server settings for edge connections.
fn server_builder() -> h2::server::Builder {
    let mut builder = h2::server::Builder::new();
    builder
        .max_concurrent_streams(u32::MAX)
        // h2 counts the requests it rejects as malformed over the connection's whole life and
        // closes the connection at 1024. Visitors can send such requests, so do not count them.
        .max_local_error_reset_streams(None)
        // By default h2 closes the connection when more than 20 requests are reset before they
        // are accepted, and when a few hundred to a few thousand small DATA frames wait to be
        // read. Visitors cause both, by leaving or by sending small messages, and Go's server, as
        // cloudflared sets it up, has neither limit. The receive window still bounds what is buffered.
        .max_pending_accept_reset_streams(MAXIMUM_PENDING_RESETS)
        .data_frame_budget(DATA_FRAME_BUDGET)
        .initial_window_size(RECEIVE_WINDOW)
        .initial_connection_window_size(RECEIVE_WINDOW);
    builder
}

/// Serves an HTTP/2 edge connection; see [`H2EdgeConnection::serve`].
async fn serve_connection<T>(
    mut connection: h2::server::Connection<T, Bytes>,
    shared: Arc<H2Shared>,
) -> Result<()>
where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (registration_tx, mut registration_rx) = tokio::sync::oneshot::channel();
    let mut registration_tx = Some(registration_tx);
    let mut control_task: Option<crate::edge::OwnedTask<()>> = None;
    let mut registration_done = false;
    let mut unregistering = false;
    let mut control_joined = false;
    let mut stream_tasks: tokio::task::JoinSet<Result<()>> = tokio::task::JoinSet::new();
    let registration_timeout = tokio::time::sleep(control::RPC_TIMEOUT);
    tokio::pin!(registration_timeout);
    let result = loop {
        tokio::select! {
            request = connection.accept() => {
                match request {
                    Some(Ok((request, mut respond))) => {
                        if classify(request.headers()) == StreamType::Control {
                            if control_task.is_none() {
                                let shared = shared.clone();
                                let registration_tx = registration_tx.take().expect("control stream handled once");
                                control_task = Some(crate::edge::OwnedTask::spawn(async move {
                                    register::handle_control_stream(request, respond, shared, registration_tx).await
                                }));
                            } else {
                                let _ = respond.send_response(
                                    http::Response::builder().status(400).body(()).unwrap(),
                                    true,
                                );
                            }
                        } else {
                            let shared = shared.clone();
                            stream_tasks.spawn(async move {
                                streams::handle_stream(request, respond, shared).await
                            });
                        }
                    }
                    Some(Err(error)) => {
                        break Err(Error::h2(format!("connection error: {error}")));
                    }
                    None => {
                        break Ok(());
                    }
                }
            }
            result = &mut registration_rx, if !registration_done => {
                registration_done = true;
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => {
                        break Err(error);
                    }
                    Err(_) => {
                        break Err(Error::h2("control stream ended before registration"));
                    }
                }
            }
            _ = &mut registration_timeout, if !registration_done => {
                break Err(Error::h2("registration timed out"));
            }
            _ = shared.shutdown.notified(), if !unregistering => {
                if !shared.registered.is_fired() {
                    // There is nothing to unregister, and the edge may never answer the registration.
                    if let Some(mut task) = control_task.take() {
                        task.abort();
                        let _ = (&mut task).await;
                    }
                    break Ok(());
                }
                // The edge routes requests here until it processes unregister, so keep accepting until it answers.
                unregistering = true;
                shared.control_shutdown.fire();
                if control_task.is_none() {
                    break Ok(());
                }
            }
            _ = async { control_task.as_mut().expect("unregistering control task").await }, if unregistering => {
                control_joined = true;
                break Ok(());
            }
            joined = stream_tasks.join_next(), if !stream_tasks.is_empty() => {
                if let Some(Ok(Err(error))) = joined {
                    tracing::debug!(%error, "request stream failed");
                }
            }
        }
    };
    shared.control_shutdown.fire();
    if shared.shutdown.is_fired() {
        if shared.registered.is_fired() || !stream_tasks.is_empty() {
            connection.graceful_shutdown();
        } else {
            // Nothing is in flight, so do not wait for an edge that may not answer.
            connection.abrupt_shutdown(h2::Reason::NO_ERROR);
        }
        // The connection must still be driven while streams and unregister use it, and the edge
        // sends requests here until it reads the GOAWAY. `accept` ends once every stream has
        // finished and its last frames are flushed.
        let _ = tokio::time::timeout(shared.grace_period, async {
            loop {
                tokio::select! {
                    request = connection.accept() => match request {
                        Some(Ok((request, respond))) => {
                            let shared = shared.clone();
                            stream_tasks.spawn(streams::handle_stream(request, respond, shared));
                        }
                        _ => return,
                    },
                    Some(_) = stream_tasks.join_next() => {}
                    _ = async { control_task.as_mut().expect("control task to join").await },
                        if control_task.is_some() && !control_joined =>
                    {
                        control_joined = true;
                    }
                }
            }
        })
        .await;
    }
    stream_tasks.abort_all();
    while stream_tasks.join_next().await.is_some() {}
    if let Some(mut task) = control_task {
        // A completed JoinHandle must not be polled twice.
        if !control_joined {
            task.abort();
            let _ = (&mut task).await;
        }
    }
    result
}

/// Which kind of edge stream a request is, per cloudflared's
/// `determineHTTP2Type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamType {
    Http,
    Websocket,
    Tcp,
    Control,
    Configuration,
}

fn classify(headers: &http::HeaderMap) -> StreamType {
    let upgrade = headers
        .get(INTERNAL_UPGRADE_HEADER)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    match upgrade {
        CONFIGURATION_UPDATE => return StreamType::Configuration,
        WEBSOCKET_UPGRADE => return StreamType::Websocket,
        _ => {}
    }
    // Like Go's `Header.Get(..) != ""`: an empty value does not make a TCP stream.
    if headers
        .get(INTERNAL_TCP_SOURCE_HEADER)
        .is_some_and(|value| !value.is_empty())
    {
        return StreamType::Tcp;
    }
    if upgrade == CONTROL_STREAM_UPGRADE {
        return StreamType::Control;
    }
    StreamType::Http
}

/// An in-memory HTTP/2 edge for tests: libcfd serves, the test drives the
/// edge's client side.
#[cfg(all(test, feature = "quick-tunnel"))]
pub(crate) mod test_support {
    use super::*;

    pub(crate) fn shared(origin: Origin) -> Arc<H2Shared> {
        Arc::new(H2Shared {
            tunnel: Arc::new(Tunnel::quick(crate::tunnel::sample_quick_tunnel())),
            origin: Arc::new(origin),
            registration_options: Arc::new(RegistrationOptions::default()),
            configuration_json: Arc::new(Vec::new()),
            configuration_handler: Arc::new(EdgeConfigurationHandler::new(None)),
            shutdown: Arc::new(Event::new()),
            control_shutdown: Arc::new(Event::new()),
            registered: Event::new(),
            grace_period: Duration::from_secs(5),
        })
    }

    /// Returns libcfd's server connection and the edge's client handle; the
    /// client connection is driven by a spawned task.
    pub(crate) async fn pair() -> (
        h2::server::Connection<tokio::io::DuplexStream, Bytes>,
        h2::client::SendRequest<Bytes>,
    ) {
        let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
        let server = tokio::spawn(h2::server::handshake(server_io));
        let (client, connection) = h2::client::handshake(client_io).await.unwrap();
        tokio::spawn(async move {
            let _ = connection.await;
        });
        (server.await.unwrap().unwrap(), client)
    }

    /// Reads a whole response body, releasing flow control as it goes.
    pub(crate) async fn read_body(
        mut body: h2::RecvStream,
    ) -> std::result::Result<Vec<u8>, h2::Error> {
        let mut data = Vec::new();
        while let Some(chunk) = body.data().await {
            let chunk = chunk?;
            let _ = body.flow_control().release_capacity(chunk.len());
            data.extend_from_slice(&chunk);
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers() -> http::HeaderMap {
        http::HeaderMap::new()
    }

    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn responses_finished_during_shutdown_reach_the_edge() {
        use crate::origin::{Body, HttpResponder, Request, Response};

        // Whether the drain or the connection is polled first is random, so
        // repeat to catch a lost response reliably.
        for _ in 0..32 {
            let (server, mut client) = test_support::pair().await;
            let (responder_tx, responder_rx) = std::sync::mpsc::channel();
            let shared =
                test_support::shared(Origin::http(move |_: Request, respond: HttpResponder| {
                    responder_tx.send(respond).unwrap();
                }));
            let serving = tokio::spawn(serve_connection(server, shared.clone()));
            let request = http::Request::get("http://localhost/").body(()).unwrap();
            let (response, _send) = client.send_request(request, true).unwrap();
            let respond = loop {
                if let Ok(respond) = responder_rx.try_recv() {
                    break respond;
                }
                tokio::task::yield_now().await;
            };
            shared.shutdown.fire();
            respond.send(Response::new(
                http::StatusCode::OK,
                http::HeaderMap::new(),
                Body::from_bytes(b"in-flight".to_vec()),
            ));
            let body = tokio::time::timeout(Duration::from_secs(5), async {
                let response = response.await?;
                test_support::read_body(response.into_body()).await
            })
            .await
            .expect("response timed out");
            assert_eq!(body.expect("response was cut off"), b"in-flight");
            serving.await.unwrap().unwrap();
        }
    }

    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn requests_sent_before_the_edge_reads_the_goaway_are_answered() {
        use crate::origin::{Body, HttpResponder, Request, Response};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        const HEADERS: u8 = 1;
        const PING: u8 = 6;
        const GO_AWAY: u8 = 7;

        // The edge's side is written as raw frames, to answer the GOAWAY late.
        fn frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
            let mut frame = u32::try_from(payload.len()).unwrap().to_be_bytes()[1..].to_vec();
            frame.extend([kind, flags]);
            frame.extend(stream.to_be_bytes());
            frame.extend(payload);
            frame
        }
        fn get(stream: u32) -> Vec<u8> {
            // `:method: GET`, `:path: /` and `:scheme: http` from HPACK's static table.
            frame(HEADERS, 0x5, stream, &[0x82, 0x84, 0x86])
        }
        async fn read_until(
            edge: &mut tokio::io::DuplexStream,
            kind: u8,
        ) -> std::io::Result<(u32, Vec<u8>)> {
            loop {
                let mut header = [0u8; 9];
                edge.read_exact(&mut header).await?;
                let length = u32::from_be_bytes([0, header[0], header[1], header[2]]);
                let mut payload = vec![0u8; length as usize];
                edge.read_exact(&mut payload).await?;
                if header[3] == kind {
                    let stream = u32::from_be_bytes(header[5..].try_into().unwrap());
                    return Ok((stream, payload));
                }
            }
        }

        let (mut edge, server_io) = tokio::io::duplex(64 * 1024);
        edge.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
            .await
            .unwrap();
        edge.write_all(&frame(4, 0, 0, &[])).await.unwrap();
        edge.write_all(&get(1)).await.unwrap();
        let server = server_builder().handshake(server_io).await.unwrap();
        let (responder_tx, mut responder_rx) = tokio::sync::mpsc::unbounded_channel();
        let shared =
            test_support::shared(Origin::http(move |_: Request, respond: HttpResponder| {
                responder_tx.send(respond).unwrap();
            }));
        let serving = tokio::spawn(serve_connection(server, shared.clone()));
        let answer = |respond: HttpResponder| {
            respond.send(Response::new(
                http::StatusCode::OK,
                http::HeaderMap::new(),
                Body::empty(),
            ));
        };

        let slow = responder_rx.recv().await.unwrap();
        shared.shutdown.fire();
        read_until(&mut edge, GO_AWAY).await.unwrap();
        // The edge sent this before the GOAWAY reached it.
        edge.write_all(&get(3)).await.unwrap();
        let (_, ping) = read_until(&mut edge, PING).await.unwrap();
        edge.write_all(&frame(PING, 1, 0, &ping)).await.unwrap();
        let late = tokio::time::timeout(Duration::from_secs(2), responder_rx.recv())
            .await
            .expect("a request that arrived during shutdown was not served");
        answer(late.unwrap());
        assert_eq!(read_until(&mut edge, HEADERS).await.unwrap().0, 3);
        answer(slow);
        assert_eq!(read_until(&mut edge, HEADERS).await.unwrap().0, 1);
        tokio::time::timeout(Duration::from_secs(2), serving)
            .await
            .expect("shutdown did not end with the last request")
            .unwrap()
            .unwrap();
    }

    /// Sends raw frames to libcfd in one piece, then one more request, and
    /// returns whether that request was served. Handlers keep every request.
    #[cfg(feature = "quick-tunnel")]
    async fn request_after_raw_frames_is_served(frames: &[u8], next_stream: u32) -> bool {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let (mut edge, server_io) = tokio::io::duplex(1024 * 1024);
        edge.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0")
            .await
            .unwrap();
        let server = server_builder().handshake(server_io).await.unwrap();
        let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = test_support::shared(Origin::http(
            move |request: crate::origin::Request, respond: crate::origin::HttpResponder| {
                request_tx.send((request, respond)).unwrap();
            },
        ));
        let serving = tokio::spawn(serve_connection(server, shared));
        let (mut read, mut write) = tokio::io::split(edge);
        tokio::spawn(async move {
            let mut discarded = vec![0; 4096];
            while read
                .read(&mut discarded)
                .await
                .is_ok_and(|length| length > 0)
            {}
        });
        write.write_all(frames).await.unwrap();
        write
            .write_all(&raw_frame(1, 0x5, next_stream, RAW_LAST_REQUEST))
            .await
            .unwrap();
        let mut requests = Vec::new();
        let served = tokio::time::timeout(Duration::from_secs(2), async {
            while let Some((request, respond)) = request_rx.recv().await {
                let last =
                    request.method == http::Method::POST && request.uri.path() == "/index.html";
                requests.push((request, respond));
                if last {
                    return true;
                }
            }
            false
        })
        .await;
        !serving.is_finished() && served == Ok(true)
    }

    /// `:method: POST`, `:scheme: http` and `:path: /index.html` from HPACK's
    /// static table.
    #[cfg(feature = "quick-tunnel")]
    const RAW_LAST_REQUEST: &[u8] = &[0x83, 0x86, 0x85];

    #[cfg(feature = "quick-tunnel")]
    fn raw_frame(kind: u8, flags: u8, stream: u32, payload: &[u8]) -> Vec<u8> {
        let mut frame = u32::try_from(payload.len()).unwrap().to_be_bytes()[1..].to_vec();
        frame.extend([kind, flags]);
        frame.extend(stream.to_be_bytes());
        frame.extend(payload);
        frame
    }

    /// Many visitors leaving at the same moment.
    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn a_burst_of_reset_requests_does_not_close_the_connection() {
        let mut frames = Vec::new();
        for index in 0..500u32 {
            let stream = index * 2 + 1;
            // `:method: GET`, `:scheme: http`, `:path: /`, then CANCEL.
            frames.extend(raw_frame(1, 0x5, stream, &[0x82, 0x86, 0x84]));
            frames.extend(raw_frame(3, 0, stream, &8u32.to_be_bytes()));
        }
        assert!(request_after_raw_frames_is_served(&frames, 1001).await);
    }

    /// Small WebSocket messages or upload pieces that the origin has not
    /// read yet.
    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn many_small_unread_pieces_do_not_close_the_connection() {
        let mut frames = raw_frame(1, 0x4, 1, &[0x83, 0x86, 0x84]);
        for _ in 0..50_000 {
            frames.extend(raw_frame(0, 0, 1, b"x"));
        }
        assert!(request_after_raw_frames_is_served(&frames, 3).await);
    }

    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn malformed_requests_do_not_close_the_connection() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        // A raw GET request frame; h2's own client cannot build this URL.
        fn get(stream: u32, path: &str) -> Vec<u8> {
            // `:method: GET`, `:scheme: http`, then `:path` with a literal value.
            let mut headers = vec![0x82, 0x86, 0x04, u8::try_from(path.len()).unwrap()];
            headers.extend(path.as_bytes());
            let mut frame = u32::try_from(headers.len()).unwrap().to_be_bytes()[1..].to_vec();
            frame.extend([1, 0x5]);
            frame.extend(stream.to_be_bytes());
            frame.extend(headers);
            frame
        }

        let (mut edge, server_io) = tokio::io::duplex(1024 * 1024);
        edge.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0")
            .await
            .unwrap();
        let server = server_builder().handshake(server_io).await.unwrap();
        let (request_tx, mut request_rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = test_support::shared(Origin::http(
            move |request: crate::origin::Request, _: crate::origin::HttpResponder| {
                request_tx.send(request.uri.path().to_string()).unwrap();
            },
        ));
        let serving = tokio::spawn(serve_connection(server, shared));
        let (mut read, mut write) = tokio::io::split(edge);
        tokio::spawn(async move {
            let mut discarded = vec![0; 4096];
            while read
                .read(&mut discarded)
                .await
                .is_ok_and(|length| length > 0)
            {}
        });
        let malformed = (0..2000).map(|_| "/?q=<b>");
        for (index, path) in malformed.chain(["/ok"]).enumerate() {
            let stream = u32::try_from(index).unwrap() * 2 + 1;
            write.write_all(&get(stream, path)).await.unwrap();
        }
        let served = tokio::time::timeout(Duration::from_secs(2), request_rx.recv()).await;
        assert!(!serving.is_finished(), "the connection was closed");
        assert_eq!(served.unwrap().unwrap(), "/ok");
    }

    #[cfg(feature = "quick-tunnel")]
    #[tokio::test]
    async fn shutdown_during_registration_does_not_wait_for_the_edge() {
        let (server, mut client) = test_support::pair().await;
        let shared = test_support::shared(Origin::http(
            |_: crate::origin::Request, _: crate::origin::HttpResponder| {},
        ));
        let serving = tokio::spawn(serve_connection(server, shared.clone()));
        // The edge opens the control stream but never answers the registration.
        let request = http::Request::get("http://localhost/")
            .header(INTERNAL_UPGRADE_HEADER, CONTROL_STREAM_UPGRADE)
            .body(())
            .unwrap();
        let (response, _send) = client.send_request(request, false).unwrap();
        let _body = response.await.unwrap().into_body();
        shared.shutdown.fire();
        tokio::time::timeout(Duration::from_secs(2), serving)
            .await
            .expect("shutdown waited for a registration the edge never answered")
            .unwrap()
            .unwrap();
    }

    #[test]
    fn h2_classifier_detects_http() {
        assert_eq!(classify(&headers()), StreamType::Http);
    }

    #[test]
    fn h2_classifier_detects_control_stream() {
        let mut headers = headers();
        headers.insert(
            INTERNAL_UPGRADE_HEADER,
            CONTROL_STREAM_UPGRADE.parse().unwrap(),
        );
        assert_eq!(classify(&headers), StreamType::Control);
    }

    #[test]
    fn h2_classifier_detects_websocket() {
        let mut headers = headers();
        headers.insert(INTERNAL_UPGRADE_HEADER, WEBSOCKET_UPGRADE.parse().unwrap());
        assert_eq!(classify(&headers), StreamType::Websocket);
    }

    #[test]
    fn h2_classifier_detects_tcp() {
        let mut headers = headers();
        headers.insert(INTERNAL_TCP_SOURCE_HEADER, "127.0.0.1".parse().unwrap());
        assert_eq!(classify(&headers), StreamType::Tcp);
    }

    #[test]
    fn h2_classifier_ignores_an_empty_tcp_source() {
        let mut headers = headers();
        headers.insert(
            INTERNAL_TCP_SOURCE_HEADER,
            http::HeaderValue::from_static(""),
        );
        assert_eq!(classify(&headers), StreamType::Http);
    }

    #[test]
    fn h2_classifier_detects_configuration() {
        let mut headers = headers();
        headers.insert(
            INTERNAL_UPGRADE_HEADER,
            CONFIGURATION_UPDATE.parse().unwrap(),
        );
        assert_eq!(classify(&headers), StreamType::Configuration);
    }
}
