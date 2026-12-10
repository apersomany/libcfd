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
    configuration
}

fn handshake_in_memory(
    local: SocketAddr,
    peer: SocketAddr,
) -> (quiche::Connection, quiche::Connection) {
    let mut server_configuration = self_signed_server_config();
    let mut client_configuration = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
    // Ephemeral self-signed peer exists only inside this test.
    client_configuration.verify_peer(false);
    client_configuration
        .set_application_protos(&[EDGE_ALPN])
        .unwrap();
    client_configuration.set_initial_rtt(Duration::from_millis(1));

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
        accepted: HashSet::from([0]),
        established: true,
        closed: false,
        timed_out: false,
        close_reason: None,
    }));
    let notify = Arc::new(Notify::new());
    let (sequence_tx, mut sequence_rx) = watch::channel(0);
    let driver = crate::edge::OwnedTask::spawn(drive(
        socket,
        inner.clone(),
        notify.clone(),
        sequence_tx.clone(),
    ));
    let mut connection = QuicConnection {
        inner,
        notify,
        sequence_tx,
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
