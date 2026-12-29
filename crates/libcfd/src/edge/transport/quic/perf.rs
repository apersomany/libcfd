//! QUIC loopback benchmarks for whichever backend is built; see
//! `crate::perf_support`. A quinn server stands in for the edge.

use std::sync::Arc;
use std::time::Duration;

use libcfd_rpc::quic::{
    ConnectRequest, ConnectionType, DATA_STREAM_PROTOCOL_SIGNATURE, HTTP_HOST_KEY, HTTP_METHOD_KEY,
    PROTOCOL_V1, decode_connect_response_bytes, encode_connect_request,
};

use super::QuicConnection;
use super::serve::serve_requests;
use crate::edge::configuration::EdgeConfigurationHandler;
use crate::edge::event::Event;
use crate::perf_support::{self, BYTES_BODY_SIZE, report};

#[cfg(quic_quiche)]
const BACKEND: &str = "quiche";
#[cfg(quic_quinn)]
const BACKEND: &str = "quinn";

/// A throwaway CA and an edge certificate it signed for the QUIC server
/// name, made with the `openssl` command. Returns (CA PEM, edge chain PEM,
/// edge key PEM).
fn certificate() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let directory = std::env::temp_dir().join(format!("libcfd-perf-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = |name: &str| directory.join(name).to_string_lossy().into_owned();
    let run = |arguments: &[&str]| {
        let status = std::process::Command::new("openssl")
            .args(arguments)
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "openssl {arguments:?} failed");
    };
    let ec = [
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
    ];
    run(&[
        &["req", "-x509"][..],
        &ec,
        &["-days", "1", "-subj", "/CN=libcfd perf CA"],
        &["-keyout", &path("ca.key"), "-out", &path("ca.pem")],
    ]
    .concat());
    run(&[
        &["req"][..],
        &ec,
        &["-subj", "/CN=quic.cftunnel.com"],
        &["-keyout", &path("edge.key"), "-out", &path("edge.csr")],
    ]
    .concat());
    std::fs::write(
        directory.join("edge.ext"),
        "subjectAltName=DNS:quic.cftunnel.com\nbasicConstraints=CA:FALSE\n",
    )
    .unwrap();
    run(&[
        "x509",
        "-req",
        "-in",
        &path("edge.csr"),
        "-CA",
        &path("ca.pem"),
        "-CAkey",
        &path("ca.key"),
        "-CAcreateserial",
        "-days",
        "1",
        "-extfile",
        &path("edge.ext"),
        "-out",
        &path("edge.pem"),
    ]);
    let read = |name: &str| std::fs::read(directory.join(name)).unwrap();
    let result = (read("ca.pem"), read("edge.pem"), read("edge.key"));
    let _ = std::fs::remove_dir_all(&directory);
    result
}

struct Edge {
    connection: quinn::Connection,
    _endpoint: quinn::Endpoint,
}

/// Starts the edge stand-in and a libcfd connection serving requests to it,
/// optionally through a relay that adds `one_way` latency each way.
async fn connect(one_way: Option<Duration>) -> Edge {
    use rustls_pki_types::pem::PemObject;
    let (ca_pem, certificate_pem, key_pem) = certificate();
    let certificates = rustls_pki_types::CertificateDer::pem_slice_iter(&certificate_pem)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let key = rustls_pki_types::PrivateKeyDer::from_pem_slice(&key_pem).unwrap();
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .unwrap();
    tls.alpn_protocols = vec![super::EDGE_ALPN.to_vec()];
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    let mut transport = quinn::TransportConfig::default();
    // Generous edge windows, so libcfd's own limits set the pace.
    transport.stream_receive_window(quinn::VarInt::from_u32(16 * 1024 * 1024));
    transport.receive_window(quinn::VarInt::from_u32(64 * 1024 * 1024));
    transport.send_window(64 * 1024 * 1024);
    server.transport_config(Arc::new(transport));
    let endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(server),
        perf_support::udp_socket("127.0.0.1:0".parse().unwrap()),
        Arc::new(quinn::TokioRuntime),
    )
    .unwrap();
    let mut peer = endpoint.local_addr().unwrap();
    if let Some(one_way) = one_way {
        peer = perf_support::delayed_udp_relay(peer, one_way).await;
    }
    let accepting = async { endpoint.accept().await.unwrap().await.unwrap() };
    let client = QuicConnection::connect(peer, true, Some(&ca_pem), None);
    let (connection, client) = tokio::join!(accepting, client);
    let client = Arc::new(client.unwrap());
    tokio::spawn(async move {
        let _ = serve_requests(
            client,
            Arc::new(perf_support::origin()),
            Arc::new(EdgeConfigurationHandler::new(None)),
            Arc::new(Event::new()),
            Duration::from_secs(1),
        )
        .await;
    });
    Edge {
        connection,
        _endpoint: endpoint,
    }
}

async fn read_preamble(receive: &mut quinn::RecvStream) {
    let mut preamble = [0u8; 16];
    receive.read_exact(&mut preamble).await.unwrap();
    assert_eq!(preamble[..6], DATA_STREAM_PROTOCOL_SIGNATURE);
    let segments = u32::from_le_bytes(preamble[8..12].try_into().unwrap()) as usize + 1;
    let mut message = preamble[8..].to_vec();
    let table = (4 + 4 * segments + 7) & !7;
    message.resize(table, 0);
    receive.read_exact(&mut message[8..]).await.unwrap();
    let words: usize = (0..segments)
        .map(|index| {
            u32::from_le_bytes(message[4 + 4 * index..8 + 4 * index].try_into().unwrap()) as usize
        })
        .sum();
    let start = message.len();
    message.resize(start + words * 8, 0);
    receive.read_exact(&mut message[start..]).await.unwrap();
    let response = decode_connect_response_bytes(&message).unwrap();
    assert!(response.error.is_empty(), "{}", response.error);
}

async fn request(
    edge: &Edge,
    connection_type: ConnectionType,
    destination: &str,
    method: &str,
    body: u64,
) -> u64 {
    let (mut send, mut receive) = edge.connection.open_bi().await.unwrap();
    let mut head = Vec::with_capacity(256);
    head.extend_from_slice(&DATA_STREAM_PROTOCOL_SIGNATURE);
    head.extend_from_slice(PROTOCOL_V1);
    head.extend_from_slice(&encode_connect_request(&ConnectRequest {
        destination: destination.to_string(),
        connection_type,
        metadata: vec![
            (HTTP_METHOD_KEY.into(), method.into()),
            (HTTP_HOST_KEY.into(), "bench.example".into()),
            ("HttpHeader:Accept".into(), "*/*".into()),
            ("HttpHeader:User-Agent".into(), "libcfd-perf".into()),
        ],
    }));
    send.write_all(&head).await.unwrap();
    let uploading = async {
        let chunk = if body > 0 {
            bytes::Bytes::from(vec![1u8; 64 * 1024])
        } else {
            bytes::Bytes::new()
        };
        let mut remaining = body;
        while remaining > 0 {
            let length = remaining.min(chunk.len() as u64) as usize;
            send.write_chunk(chunk.slice(..length)).await.unwrap();
            remaining -= length as u64;
        }
        let _ = send.finish();
    };
    let downloading = async {
        read_preamble(&mut receive).await;
        let mut total = 0u64;
        while let Some(chunk) = receive.read_chunk(usize::MAX, true).await.unwrap() {
            total += chunk.bytes.len() as u64;
        }
        total
    };
    let ((), total) = tokio::join!(uploading, downloading);
    total
}

async fn get(edge: &Edge, path: &str) -> u64 {
    request(
        edge,
        ConnectionType::Http,
        &format!("http://bench.example{path}"),
        "GET",
        0,
    )
    .await
}

async fn small_requests(edge: &Arc<Edge>, total: usize, concurrency: usize) {
    let mut tasks = tokio::task::JoinSet::new();
    for worker in 0..concurrency {
        let edge = edge.clone();
        let count = total / concurrency + usize::from(worker < total % concurrency);
        tasks.spawn(async move {
            for _ in 0..count {
                get(&edge, "/small").await;
            }
        });
    }
    while let Some(result) = tasks.join_next().await {
        result.unwrap();
    }
}

async fn suite(label: &str, one_way: Option<Duration>, scale: u64) {
    let edge = Arc::new(connect(one_way).await);
    let name = |case: &str| format!("quic-{BACKEND}{label} {case}");
    let requests = 10_000 / scale as usize;
    report(&name("small x1"), 5, (requests / 10) as u64, "req", || {
        small_requests(&edge, requests / 10, 1)
    })
    .await;
    report(&name("small x64"), 5, requests as u64, "req", || {
        small_requests(&edge, requests, 64)
    })
    .await;
    let count = 64 / scale;
    report(
        &name("bytes body 1MiB"),
        5,
        count * BYTES_BODY_SIZE as u64,
        "B",
        || async {
            for _ in 0..count {
                assert_eq!(get(&edge, "/bytes").await, BYTES_BODY_SIZE as u64);
            }
        },
    )
    .await;
    let size: u64 = 128 * 1024 * 1024 / scale;
    report(&name("stream body"), 5, size, "B", || async {
        assert_eq!(get(&edge, &format!("/stream/{size}")).await, size);
    })
    .await;
    report(&name("upload"), 5, size, "B", || async {
        request(
            &edge,
            ConnectionType::Http,
            "http://bench.example/upload",
            "POST",
            size,
        )
        .await;
    })
    .await;
    let blocks = size / 8192;
    report(&name("tcp stream"), 5, size, "B", || async {
        let received = request(
            &edge,
            ConnectionType::Tcp,
            &format!("db.internal:{blocks}"),
            "",
            0,
        )
        .await;
        assert_eq!(received, size);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark"]
async fn perf_quic_loopback() {
    suite("", None, 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark"]
async fn perf_quic_20ms_rtt() {
    suite(" rtt20", Some(Duration::from_millis(10)), 8).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark"]
async fn perf_quic_concurrent_small_requests_finish() {
    let edge = Arc::new(connect(None).await);
    for concurrency in [1usize, 2, 4, 8, 16, 32, 64] {
        let started = std::time::Instant::now();
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            small_requests(&edge, concurrency * 50, concurrency),
        )
        .await;
        println!(
            "CHECK concurrency {concurrency}: {:?} in {:?} open {:?}",
            outcome.is_ok(),
            started.elapsed(),
            edge.connection.close_reason()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark"]
async fn perf_quic_late_end_of_body_finishes() {
    let edge = Arc::new(connect(None).await);
    let mut ended = 0;
    for _ in 0..10 {
        let outcome = tokio::time::timeout(Duration::from_secs(2), get(&edge, "/slow-end")).await;
        ended += usize::from(outcome.is_ok());
    }
    println!("CHECK slow-end responses that ended: {ended} of 10");
}
