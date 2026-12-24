use super::*;

use boring::asn1::Asn1Time;
use boring::hash::MessageDigest;
use boring::pkey::PKey;
use boring::rsa::Rsa;
use boring::ssl::{SslContextBuilder, SslMethod};
use boring::x509::{X509, X509NameBuilder};

fn self_signed_server_config() -> quiche::Config {
    let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
    let mut name = X509NameBuilder::new().unwrap();
    name.append_entry_by_text("CN", "localhost").unwrap();
    let name = name.build();
    let mut certificate = X509::builder().unwrap();
    certificate.set_version(2).unwrap();
    certificate.set_subject_name(&name).unwrap();
    certificate.set_issuer_name(&name).unwrap();
    certificate.set_pubkey(&key).unwrap();
    certificate
        .set_not_before(&Asn1Time::days_from_now(0).unwrap())
        .unwrap();
    certificate
        .set_not_after(&Asn1Time::days_from_now(1).unwrap())
        .unwrap();
    certificate.sign(&key, MessageDigest::sha256()).unwrap();

    let mut server_tls = SslContextBuilder::new(SslMethod::tls_server()).unwrap();
    server_tls.set_certificate(&certificate.build()).unwrap();
    server_tls.set_private_key(&key).unwrap();
    let mut configuration =
        quiche::Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, server_tls).unwrap();
    configuration.set_application_protos(&[EDGE_ALPN]).unwrap();
    configuration.set_initial_max_data(CONNECTION_RECEIVE_WINDOW);
    configuration.set_initial_max_stream_data_bidi_local(STREAM_RECEIVE_WINDOW);
    configuration
}

fn handshake_in_memory(
    local: SocketAddr,
    peer: SocketAddr,
) -> (quiche::Connection, quiche::Connection) {
    handshake_with(in_memory_client_config(), Duration::ZERO, local, peer)
}

fn in_memory_client_config() -> quiche::Config {
    let mut client_configuration = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
    // Ephemeral self-signed peer exists only inside this test.
    client_configuration.verify_peer(false);
    client_configuration
        .set_application_protos(&[EDGE_ALPN])
        .unwrap();
    client_configuration.set_initial_rtt(Duration::from_millis(1));
    client_configuration.set_initial_max_data(CONNECTION_RECEIVE_WINDOW);
    client_configuration.set_initial_max_stream_data_bidi_remote(STREAM_RECEIVE_WINDOW);
    client_configuration.set_initial_max_streams_bidi(MAXIMUM_INCOMING_STREAMS);
    client_configuration
}

fn handshake_with(
    mut client_configuration: quiche::Config,
    round_trip: Duration,
    local: SocketAddr,
    peer: SocketAddr,
) -> (quiche::Connection, quiche::Connection) {
    let mut server_configuration = self_signed_server_config();
    let mut client = quiche::connect(
        Some("localhost"),
        &quiche::ConnectionId::from_ref(&[1; 16]),
        local,
        peer,
        &mut client_configuration,
    )
    .unwrap();
    let mut server = quiche::accept(
        &quiche::ConnectionId::from_ref(&[2; 16]),
        None,
        peer,
        local,
        &mut server_configuration,
    )
    .unwrap();

    let mut packet = [0u8; 65535];
    for _ in 0..16 {
        while let Ok((length, send_information)) = client.send(&mut packet) {
            server
                .recv(
                    &mut packet[..length],
                    quiche::RecvInfo {
                        from: local,
                        to: send_information.to,
                    },
                )
                .unwrap();
        }
        std::thread::sleep(round_trip);
        while let Ok((length, send_information)) = server.send(&mut packet) {
            client
                .recv(
                    &mut packet[..length],
                    quiche::RecvInfo {
                        from: peer,
                        to: send_information.to,
                    },
                )
                .unwrap();
        }
        if client.is_established() && server.is_established() {
            break;
        }
    }
    assert!(client.is_established() && server.is_established());
    (client, server)
}

#[tokio::test]
async fn quiche_close_and_wait_emits_connection_close_before_stopping_driver() {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let local = socket.local_addr().unwrap();
    let peer = peer_socket.local_addr().unwrap();
    socket.connect(peer).await.unwrap();

    let (client, mut server) = handshake_in_memory(local, peer);
    let inner = Arc::new(Mutex::new(Inner {
        connection: client,
        read_wakers: HashMap::new(),
        write_wakers: HashMap::new(),
        stop_wakers: HashMap::new(),
        accepted: HashSet::from([0]),
        finished: VecDeque::new(),
        established: true,
        closed: false,
        timed_out: false,
        close_reason: None,
    }));
    let notify = Arc::new(Notify::new());
    let (sequence_tx, mut sequence_rx) = watch::channel(0);
    let socket = Arc::new(socket);
    let driver = crate::edge::OwnedTask::spawn(drive(
        socket.clone(),
        inner.clone(),
        notify.clone(),
        sequence_tx.clone(),
    ));
    let mut connection = QuicConnection {
        inner,
        notify,
        sequence_tx,
        socket,
        driver,
    };

    // Wait for the driver to park before waking it with close().
    tokio::time::timeout(Duration::from_secs(1), sequence_rx.changed())
        .await
        .unwrap()
        .unwrap();

    let mut packet = [0u8; 65535];
    let receive_close = async {
        loop {
            let (length, from) = peer_socket.recv_from(&mut packet).await.unwrap();
            server
                .recv(&mut packet[..length], quiche::RecvInfo { from, to: peer })
                .unwrap();
            if let Some(error) = server.peer_error() {
                assert!(error.is_app);
                assert_eq!(error.error_code, 0);
                break;
            }
        }
    };
    let ((), received) = tokio::join!(
        connection.close_and_wait(Duration::from_secs(1)),
        tokio::time::timeout(Duration::from_secs(1), receive_close),
    );
    received.expect("peer must decode CONNECTION_CLOSE before the driver stops");
}

/// A client `QuicConnection` driven over a real UDP socket, and the in-memory
/// server end that the test drives by hand.
async fn driven_pair() -> (QuicConnection, quiche::Connection, UdpSocket) {
    driven_pair_with(Duration::ZERO).await
}

async fn driven_pair_with(round_trip: Duration) -> (QuicConnection, quiche::Connection, UdpSocket) {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let peer_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let local = socket.local_addr().unwrap();
    let peer = peer_socket.local_addr().unwrap();
    socket.connect(peer).await.unwrap();
    let (client, server) = handshake_with(in_memory_client_config(), round_trip, local, peer);
    let inner = Arc::new(Mutex::new(Inner {
        connection: client,
        read_wakers: HashMap::new(),
        write_wakers: HashMap::new(),
        stop_wakers: HashMap::new(),
        accepted: HashSet::from([0]),
        finished: VecDeque::new(),
        established: true,
        closed: false,
        timed_out: false,
        close_reason: None,
    }));
    let notify = Arc::new(Notify::new());
    let (sequence_tx, _) = watch::channel(0);
    let socket = Arc::new(socket);
    let driver = crate::edge::OwnedTask::spawn(drive(
        socket.clone(),
        inner.clone(),
        notify.clone(),
        sequence_tx.clone(),
    ));
    let connection = QuicConnection {
        inner,
        notify,
        sequence_tx,
        socket,
        driver,
    };
    (connection, server, peer_socket)
}

/// Flushes the server's packets and feeds it whatever the client sends back
/// within a short wait.
async fn exchange(server: &mut quiche::Connection, peer_socket: &UdpSocket) {
    let mut packet = [0u8; 65535];
    while let Ok((length, send_information)) = server.send(&mut packet) {
        peer_socket
            .send_to(&packet[..length], send_information.to)
            .await
            .unwrap();
    }
    let to = peer_socket.local_addr().unwrap();
    while let Ok(Ok((length, from))) = tokio::time::timeout(
        Duration::from_millis(10),
        peer_socket.recv_from(&mut packet),
    )
    .await
    {
        let _ = server.recv(&mut packet[..length], quiche::RecvInfo { from, to });
    }
}

/// Accepts the stream the server opened, reading the first two bytes the way
/// the serve loop reads a signature.
async fn accept_and_read(
    connection: &QuicConnection,
    server: &mut quiche::Connection,
    peer_socket: &UdpSocket,
) -> QuicStream {
    use futures_util::io::AsyncReadExt;
    let accept = async {
        let mut stream = connection.accept_stream().await.unwrap().unwrap();
        let mut prefix = [0u8; 2];
        stream.read_exact(&mut prefix).await.unwrap();
        stream
    };
    tokio::pin!(accept);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            tokio::select! {
                stream = &mut accept => return stream,
                () = exchange(server, peer_socket) => {}
            }
        }
    })
    .await
    .expect("client must accept the server's stream")
}

#[tokio::test]
async fn quiche_dropped_stream_is_ended_and_stopped() {
    let (connection, mut server, peer_socket) = driven_pair().await;
    // Server-initiated bidirectional stream: a request the client abandons.
    server.stream_send(1, b"unread request", false).unwrap();
    let stream = accept_and_read(&connection, &mut server, &peer_socket).await;
    assert_eq!(stream.id(), 1);
    drop(stream);

    let mut buffer = [0u8; 64];
    let (mut finished, mut stopped) = (false, false);
    let outcome = tokio::time::timeout(Duration::from_secs(2), async {
        while !(finished && stopped) {
            exchange(&mut server, &peer_socket).await;
            if matches!(
                server.stream_recv(1, &mut buffer),
                Ok((0, true)) | Err(quiche::Error::StreamReset(_))
            ) {
                finished = true;
            }
            // STOP_SENDING makes the stream unwritable (or, once the FIN was
            // read, completes it and quiche collects it).
            if server.stream_writable(1, 1).is_err() {
                stopped = true;
            }
        }
    })
    .await;
    assert!(
        outcome.is_ok(),
        "edge must see the abandoned stream end (finished: {finished}, stopped: {stopped})"
    );
}

#[tokio::test]
async fn quiche_released_stream_is_not_accepted_again() {
    let (connection, mut server, peer_socket) = driven_pair().await;
    server.stream_send(1, b"unread request", false).unwrap();
    let stream = accept_and_read(&connection, &mut server, &peer_socket).await;
    drop(stream);

    // More bytes (and the FIN) for the abandoned stream arrive afterwards.
    let _ = server.stream_send(1, b" with a body", true);
    let accepted_again = tokio::time::timeout(Duration::from_millis(500), async {
        let accept = connection.accept_stream();
        tokio::pin!(accept);
        loop {
            tokio::select! {
                accepted = &mut accept => return accepted.unwrap().map(|stream| stream.id()),
                () = exchange(&mut server, &peer_socket) => {}
            }
        }
    })
    .await;
    assert!(
        accepted_again.is_err(),
        "a finished stream must not be accepted again, got {accepted_again:?}"
    );
}

#[tokio::test]
async fn quiche_dropped_connection_sends_connection_close() {
    let (connection, mut server, peer_socket) = driven_pair().await;
    // Let the driver park, as it does while the connection serves requests.
    exchange(&mut server, &peer_socket).await;
    drop(connection);

    let mut packet = [0u8; 65535];
    let to = peer_socket.local_addr().unwrap();
    let received = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let (length, from) = peer_socket.recv_from(&mut packet).await.unwrap();
            let _ = server.recv(&mut packet[..length], quiche::RecvInfo { from, to });
            if let Some(error) = server.peer_error() {
                assert!(error.is_app);
                assert_eq!(error.error_code, 0);
                break;
            }
        }
    })
    .await;
    assert!(
        received.is_ok(),
        "the edge must receive CONNECTION_CLOSE when the connection is dropped"
    );
}

/// How the server saw the client end a stream: the bytes it received, and
/// whether the stream ended with a FIN (`true`) or a reset (`false`).
async fn server_reads_to_end(
    server: &mut quiche::Connection,
    peer_socket: &UdpSocket,
    stream_identifier: u64,
) -> (Vec<u8>, bool) {
    let mut received = Vec::new();
    let mut buffer = [0u8; 4096];
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            exchange(server, peer_socket).await;
            loop {
                match server.stream_recv(stream_identifier, &mut buffer) {
                    Ok((length, finished)) => {
                        received.extend_from_slice(&buffer[..length]);
                        if finished {
                            return true;
                        }
                    }
                    Err(quiche::Error::StreamReset(_)) => return false,
                    Err(quiche::Error::Done) => break,
                    Err(error) => panic!("unexpected stream error: {error:?}"),
                }
            }
        }
    })
    .await
    .map(|finished| (received, finished))
    .expect("the stream must end")
}

#[tokio::test]
async fn quiche_stream_dropped_before_finish_is_reset() {
    use futures_util::io::AsyncWriteExt;
    let (connection, mut server, peer_socket) = driven_pair().await;
    server.stream_send(1, b"request", true).unwrap();
    let mut stream = accept_and_read(&connection, &mut server, &peer_socket).await;
    // A response cut short, as when its task is aborted or panics.
    stream.write_all(b"partial response").await.unwrap();
    drop(stream);
    let (_, finished) = server_reads_to_end(&mut server, &peer_socket, 1).await;
    assert!(
        !finished,
        "a response dropped before finish must be reset, not ended cleanly"
    );
}

#[tokio::test]
async fn quiche_finished_stream_keeps_its_fin_when_dropped() {
    use futures_util::io::AsyncWriteExt;
    let (connection, mut server, peer_socket) = driven_pair().await;
    server.stream_send(1, b"request", true).unwrap();
    let mut stream = accept_and_read(&connection, &mut server, &peer_socket).await;
    stream.write_all(b"whole response").await.unwrap();
    stream.finish();
    drop(stream);
    let (received, finished) = server_reads_to_end(&mut server, &peer_socket, 1).await;
    assert!(finished);
    assert_eq!(received, b"whole response");
}

/// Moves every packet `from` has queued to `to`.
fn deliver(from: &mut quiche::Connection, to: &mut quiche::Connection, from_address: SocketAddr) {
    let mut packet = [0u8; 65535];
    while let Ok((length, send_information)) = from.send(&mut packet) {
        let _ = to.recv(
            &mut packet[..length],
            quiche::RecvInfo {
                from: from_address,
                to: send_information.to,
            },
        );
    }
}

/// libcfd queues the FIN when the origin body ends, a step after the last
/// data. If the edge's acknowledgement of that data is processed before the
/// FIN is sent, quiche before 0.30 took the stream as complete and collected
/// it with the FIN unsent, so the edge never saw the response end.
#[test]
fn fin_queued_after_all_data_was_acknowledged_reaches_the_peer() {
    let local: SocketAddr = "127.0.0.1:4001".parse().unwrap();
    let peer: SocketAddr = "127.0.0.1:4002".parse().unwrap();
    let (mut client, mut server) = handshake_in_memory(local, peer);
    // The edge opens a request stream and ends its request body.
    let stream = 1;
    server.stream_send(stream, b"request", true).unwrap();
    deliver(&mut server, &mut client, peer);
    let mut buffer = [0u8; 64];
    let (_, request_finished) = client.stream_recv(stream, &mut buffer).unwrap();
    assert!(request_finished);
    // libcfd sends the response body; the edge reads and acknowledges it.
    let acknowledged_before = client.stats().acked_bytes;
    client.stream_send(stream, b"response", false).unwrap();
    deliver(&mut client, &mut server, local);
    let (length, finished) = server.stream_recv(stream, &mut buffer).unwrap();
    assert_eq!((&buffer[..length], finished), (&b"response"[..], false));
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    // The origin body ends before the acknowledgement arrives.
    client.stream_send(stream, b"", true).unwrap();
    while client.stats().acked_bytes == acknowledged_before {
        assert!(
            std::time::Instant::now() < deadline,
            "the edge never acknowledged"
        );
        // The edge delays its acknowledgement up to its max_ack_delay.
        std::thread::sleep(Duration::from_millis(5));
        server.on_timeout();
        deliver(&mut server, &mut client, peer);
    }
    deliver(&mut client, &mut server, local);
    let finished = match server.stream_recv(stream, &mut buffer) {
        Ok((0, finished)) => finished,
        other => panic!("expected the end of the response, got {other:?}"),
    };
    assert!(finished, "the edge never saw the response end");
}

#[test]
fn response_crosses_a_path_with_a_1280_byte_mtu() {
    /// The largest UDP payload over IPv4 on such a path, as with many VPNs.
    const PATH_PAYLOAD: usize = 1252;
    const RESPONSE: usize = 8 * 1024;
    let local: SocketAddr = "127.0.0.1:4001".parse().unwrap();
    let peer: SocketAddr = "127.0.0.1:4002".parse().unwrap();
    let mut configuration = client_configuration(true, None).unwrap();
    // Ephemeral self-signed peer exists only inside this test.
    configuration.verify_peer(false);
    let (mut client, mut server) = handshake_with(configuration, Duration::ZERO, local, peer);
    server.stream_send(1, b"request", true).unwrap();
    deliver(&mut server, &mut client, peer);
    client.stream_send(1, &[7u8; RESPONSE], true).unwrap();

    let mut packet = [0u8; 65535];
    let mut received = 0;
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while received < RESPONSE {
        assert!(
            std::time::Instant::now() < deadline,
            "only {received} of {RESPONSE} bytes reached the edge"
        );
        while let Ok((length, send_information)) = client.send(&mut packet) {
            if length <= PATH_PAYLOAD {
                let information = quiche::RecvInfo {
                    from: local,
                    to: send_information.to,
                };
                let _ = server.recv(&mut packet[..length], information);
            }
        }
        while let Ok((length, _)) = server.stream_recv(1, &mut packet) {
            received += length;
        }
        deliver(&mut server, &mut client, peer);
        std::thread::sleep(Duration::from_millis(5));
        client.on_timeout();
        server.on_timeout();
    }
}

#[tokio::test]
async fn quiche_reads_keep_failing_after_a_reset_or_a_stop() {
    use futures_util::io::AsyncReadExt;
    let (connection, mut server, peer_socket) = driven_pair().await;
    server.stream_send(1, b"request", false).unwrap();
    server.stream_send(5, b"request", false).unwrap();
    let mut buffer = [0u8; 16];
    for reset in [true, false] {
        let mut stream = accept_and_read(&connection, &mut server, &peer_socket).await;
        let mut reader = stream.clone();
        if reset {
            server
                .stream_shutdown(stream.id(), quiche::Shutdown::Write, 7)
                .unwrap();
            exchange(&mut server, &peer_socket).await;
        } else {
            stream.stop_read();
        }
        // The first failure reaches one reader, a later read must fail too.
        while stream.read(&mut buffer).await.is_ok() {}
        let again = tokio::time::timeout(Duration::from_secs(1), reader.read(&mut buffer)).await;
        assert!(
            matches!(again, Ok(Err(_))),
            "a read after the stream ended (reset: {reset}) got {again:?}"
        );
    }
}

#[tokio::test]
async fn quiche_edge_close_ends_the_connection_at_once() {
    // quiche drains for several round trips after a close, here over a second.
    let (connection, mut server, peer_socket) = driven_pair_with(Duration::from_millis(300)).await;
    exchange(&mut server, &peer_socket).await;
    server.close(true, 7, b"edge restarting").unwrap();
    exchange(&mut server, &peer_socket).await;

    let accepted =
        tokio::time::timeout(Duration::from_millis(500), connection.accept_stream()).await;
    assert!(
        matches!(accepted, Ok(Ok(None))),
        "the connection stayed open after the edge closed it"
    );
    assert_eq!(
        connection.close_reason().as_deref(),
        Some("closed by the edge: edge restarting (code 7)")
    );
}

/// A failed send must not take the packets after it along.
#[tokio::test]
async fn packets_after_a_failed_send_still_go_out() {
    let edge = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let address = edge.local_addr().unwrap();
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    socket.connect(address).await.unwrap();
    // While the port is closed a packet is refused, which the socket reports
    // on its next send.
    drop(edge);
    socket.send(b"refused").await.unwrap();
    let edge = UdpSocket::bind(address).await.unwrap();

    let mut buffer = vec![0u8; 3 * PACKET_SIZE];
    for (index, slot) in buffer.chunks_mut(PACKET_SIZE).enumerate() {
        slot[0] = u8::try_from(index).unwrap();
    }
    send_packets(&socket, &buffer, &[1, 1, 1]).await;

    let mut received = Vec::new();
    let mut packet = [0u8; 16];
    while received.last() != Some(&2) {
        let length = tokio::time::timeout(Duration::from_secs(1), edge.recv(&mut packet))
            .await
            .expect("the last packet was never sent")
            .unwrap();
        received.extend_from_slice(&packet[..length]);
    }
    assert!(received.ends_with(&[1, 2]), "{received:?}");
}

#[test]
fn quiche_edge_can_hold_many_concurrent_request_streams() {
    let local: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let peer: SocketAddr = "127.0.0.1:2".parse().unwrap();
    let (_client, mut server) = handshake_in_memory(local, peer);
    // Each long-lived request (a WebSocket, a TCP stream, an event stream)
    // holds one server-initiated bidirectional stream open.
    for index in 0..4096u64 {
        let identifier = 4 * index + 1;
        assert!(
            server.stream_send(identifier, b"x", false).is_ok(),
            "the edge could not open concurrent request stream {index}"
        );
    }
}

/// A response body that never produces data, like an idle event stream.
struct IdleBody;

impl futures_util::io::AsyncRead for IdleBody {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        _context: &mut std::task::Context<'_>,
        _buffer: &mut [u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Pending
    }
}

#[tokio::test]
async fn quiche_http_stream_ends_when_edge_stops_an_idle_response_body() {
    use crate::origin::{Body, HttpResponder, Origin, Request, Response};
    use libcfd_rpc::quic::{
        ConnectRequest, ConnectionType, DATA_STREAM_PROTOCOL_SIGNATURE, PROTOCOL_V1,
        encode_connect_request,
    };

    let (connection, mut server, peer_socket) = driven_pair().await;
    let connection = Arc::new(connection);
    let mut request = DATA_STREAM_PROTOCOL_SIGNATURE.to_vec();
    request.extend_from_slice(PROTOCOL_V1);
    request.extend(encode_connect_request(&ConnectRequest {
        destination: "http://localhost/events".into(),
        connection_type: ConnectionType::Http,
        metadata: vec![("HttpMethod".into(), "GET".into())],
    }));
    server.stream_send(1, &request, true).unwrap();
    let origin = Origin::http(|_: Request, respond: HttpResponder| {
        respond.send(Response::new(
            http::StatusCode::OK,
            http::HeaderMap::new(),
            Body::from_reader(IdleBody),
        ));
    });
    let mut serving = tokio::spawn({
        let connection = connection.clone();
        async move {
            let stream = connection.accept_stream().await?.expect("a request stream");
            let configuration_handler =
                crate::edge::configuration::EdgeConfigurationHandler::new(None);
            super::super::serve::serve_stream(&origin, &configuration_handler, stream).await
        }
    });

    // The response head reaches the edge; the body stays idle.
    let mut buffer = [0u8; 4096];
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            exchange(&mut server, &peer_socket).await;
            if matches!(server.stream_recv(1, &mut buffer), Ok((length, _)) if length > 0) {
                break;
            }
        }
    })
    .await
    .expect("the edge must receive the response head");

    // The visitor goes away: the edge stops the response.
    server
        .stream_shutdown(1, quiche::Shutdown::Read, 0)
        .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            tokio::select! {
                joined = &mut serving => return joined,
                () = exchange(&mut server, &peer_socket) => {}
            }
        }
    })
    .await;
    assert!(
        ended.is_ok(),
        "the stream task kept waiting on the origin body after the edge stopped the stream"
    );
}

#[tokio::test]
async fn quiche_stream_stopped_after_its_response_finished_is_released() {
    use futures_util::io::AsyncWriteExt;
    let (connection, mut server, peer_socket) = driven_pair().await;
    server.stream_send(1, b"request", true).unwrap();
    let mut stream = accept_and_read(&connection, &mut server, &peer_socket).await;
    let mut request = [0u8; 16];
    while futures_util::io::AsyncReadExt::read(&mut stream, &mut request)
        .await
        .unwrap()
        > 0
    {}
    // The whole response is queued, but the visitor leaves after its first packet.
    stream.write_all(&[7u8; 8 * 1024]).await.unwrap();
    stream.finish();
    drop(stream);
    let mut packet = [0u8; 65535];
    let to = peer_socket.local_addr().unwrap();
    while !server.stream_readable(1) {
        let (length, from) = peer_socket.recv_from(&mut packet).await.unwrap();
        let _ = server.recv(&mut packet[..length], quiche::RecvInfo { from, to });
    }
    server
        .stream_shutdown(1, quiche::Shutdown::Read, 0)
        .unwrap();
    for _ in 0..20 {
        exchange(&mut server, &peer_socket).await;
    }

    // quiche returns the edge's stream credit only for streams it released.
    let state = connection
        .inner
        .lock()
        .unwrap()
        .connection
        .stream_capacity(1);
    assert!(
        matches!(state, Err(quiche::Error::InvalidStreamState(1))),
        "the stopped stream is still held: {state:?}"
    );
}

#[tokio::test]
async fn quiche_http_stream_ends_when_edge_stops_it_before_the_response() {
    use crate::origin::{HttpResponder, Origin, Request};
    use libcfd_rpc::quic::{
        ConnectRequest, ConnectionType, DATA_STREAM_PROTOCOL_SIGNATURE, PROTOCOL_V1,
        encode_connect_request,
    };

    let (connection, mut server, peer_socket) = driven_pair().await;
    let connection = Arc::new(connection);
    let mut request = DATA_STREAM_PROTOCOL_SIGNATURE.to_vec();
    request.extend_from_slice(PROTOCOL_V1);
    request.extend(encode_connect_request(&ConnectRequest {
        destination: "http://localhost/events".into(),
        connection_type: ConnectionType::Http,
        metadata: vec![("HttpMethod".into(), "GET".into())],
    }));
    server.stream_send(1, &request, true).unwrap();
    let (kept_tx, kept) = std::sync::mpsc::channel();
    let origin = Origin::http(move |_: Request, respond: HttpResponder| {
        // A long poll: the handler holds its responder.
        kept_tx.send(respond).unwrap();
    });
    let mut serving = tokio::spawn({
        let connection = connection.clone();
        async move {
            let stream = connection.accept_stream().await?.expect("a request stream");
            let configuration_handler =
                crate::edge::configuration::EdgeConfigurationHandler::new(None);
            super::super::serve::serve_stream(&origin, &configuration_handler, stream).await
        }
    });

    let _responder = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            exchange(&mut server, &peer_socket).await;
            if let Ok(responder) = kept.try_recv() {
                break responder;
            }
        }
    })
    .await
    .expect("the handler must get the request");

    // The visitor goes away: the edge stops the response.
    server
        .stream_shutdown(1, quiche::Shutdown::Read, 0)
        .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            tokio::select! {
                joined = &mut serving => return joined,
                () = exchange(&mut server, &peer_socket) => {}
            }
        }
    })
    .await;
    assert!(
        ended.is_ok(),
        "the stream task kept waiting for the handler after the edge stopped the stream"
    );
}

#[tokio::test]
async fn quiche_sends_the_first_handshake_packet() {
    let edge = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let connect = QuicConnection::connect(edge.local_addr().unwrap(), true, None, None);
    let mut packet = [0; 2048];
    tokio::select! {
        result = connect => panic!("handshake ended without a peer response: {:?}", result.err()),
        received = tokio::time::timeout(Duration::from_secs(2), edge.recv_from(&mut packet)) => {
            let (length, _) = received.expect("edge should receive the initial flight").unwrap();
            assert!(length >= 1200);
        }
    }
}
