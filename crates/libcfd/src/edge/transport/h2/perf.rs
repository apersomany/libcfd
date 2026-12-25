//! HTTP/2 loopback benchmarks; see `crate::perf_support`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;

use super::test_support;
use super::{INTERNAL_TCP_SOURCE_HEADER, streams};
use crate::perf_support::{self, BYTES_BODY_SIZE, report};

/// Starts libcfd's HTTP/2 stream handling on a loopback listener, the way
/// `serve_connection` dispatches request streams, and returns its address.
async fn serve() -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let shared = test_support::shared(perf_support::origin());
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            tcp.set_nodelay(true).unwrap();
            let shared = shared.clone();
            tokio::spawn(async move {
                let mut connection = super::server_builder().handshake(tcp).await.unwrap();
                while let Some(Ok((request, respond))) = connection.accept().await {
                    let shared = shared.clone();
                    tokio::spawn(streams::handle_stream(request, respond, shared));
                }
            });
        }
    });
    address
}

/// The edge's side: an HTTP/2 client with large windows, so libcfd's own
/// behavior sets the pace.
async fn edge(address: SocketAddr) -> h2::client::SendRequest<Bytes> {
    let tcp = tokio::net::TcpStream::connect(address).await.unwrap();
    tcp.set_nodelay(true).unwrap();
    let (client, connection) = h2::client::Builder::new()
        .initial_window_size(16 * 1024 * 1024)
        .initial_connection_window_size(64 * 1024 * 1024)
        .handshake(tcp)
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client.ready().await.unwrap()
}

async fn read_all(mut body: h2::RecvStream) -> u64 {
    let mut total = 0;
    while let Some(chunk) = body.data().await {
        let chunk = chunk.unwrap();
        total += chunk.len() as u64;
        let _ = body.flow_control().release_capacity(chunk.len());
    }
    total
}

async fn get(client: &h2::client::SendRequest<Bytes>, path: &str) -> u64 {
    let request = http::Request::get(format!("http://bench.example{path}"))
        .body(())
        .unwrap();
    let (response, _) = client.clone().send_request(request, true).unwrap();
    let response = response.await.unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);
    read_all(response.into_body()).await
}

async fn upload(client: &h2::client::SendRequest<Bytes>, size: usize) {
    let request = http::Request::post("http://bench.example/upload")
        .body(())
        .unwrap();
    let (response, mut send) = client.clone().send_request(request, false).unwrap();
    let chunk = Bytes::from(vec![1u8; 64 * 1024]);
    let mut remaining = size;
    while remaining > 0 {
        let length = remaining.min(chunk.len());
        send.reserve_capacity(length);
        let available = std::future::poll_fn(|context| send.poll_capacity(context))
            .await
            .unwrap()
            .unwrap();
        let length = length.min(available);
        remaining -= length;
        send.send_data(chunk.slice(..length), remaining == 0)
            .unwrap();
    }
    let response = response.await.unwrap();
    assert_eq!(response.status(), http::StatusCode::OK);
    read_all(response.into_body()).await;
}

async fn tcp_stream(client: &h2::client::SendRequest<Bytes>, blocks: u16) -> u64 {
    let request = http::Request::get(format!("http://db.internal:{blocks}"))
        .header(INTERNAL_TCP_SOURCE_HEADER, "tcp")
        .body(())
        .unwrap();
    let (response, mut send) = client.clone().send_request(request, false).unwrap();
    let response = response.await.unwrap();
    let received = read_all(response.into_body()).await;
    let _ = send.send_data(Bytes::new(), true);
    received
}

async fn small_requests(client: &h2::client::SendRequest<Bytes>, total: usize, concurrency: usize) {
    let mut tasks = tokio::task::JoinSet::new();
    for worker in 0..concurrency {
        let client = client.clone();
        let count = total / concurrency + usize::from(worker < total % concurrency);
        tasks.spawn(async move {
            for _ in 0..count {
                get(&client, "/small").await;
            }
        });
    }
    while let Some(result) = tasks.join_next().await {
        result.unwrap();
    }
}

async fn suite(label: &str, address: SocketAddr, scale: u64) {
    let client = edge(address).await;
    let requests = 20_000 / scale as usize;
    report(
        &format!("h2{label} small x1"),
        5,
        (requests / 10) as u64,
        "req",
        || small_requests(&client, requests / 10, 1),
    )
    .await;
    report(
        &format!("h2{label} small x64"),
        5,
        requests as u64,
        "req",
        || small_requests(&client, requests, 64),
    )
    .await;
    let count = 64 / scale;
    report(
        &format!("h2{label} bytes body 1MiB"),
        5,
        count * BYTES_BODY_SIZE as u64,
        "B",
        || async {
            for _ in 0..count {
                assert_eq!(get(&client, "/bytes").await, BYTES_BODY_SIZE as u64);
            }
        },
    )
    .await;
    let size: u64 = 256 * 1024 * 1024 / scale;
    report(&format!("h2{label} stream body"), 5, size, "B", || async {
        assert_eq!(get(&client, &format!("/stream/{size}")).await, size);
    })
    .await;
    report(&format!("h2{label} upload"), 5, size, "B", || {
        upload(&client, size as usize)
    })
    .await;
    let blocks = (size / 8192) as u16;
    report(&format!("h2{label} tcp stream"), 5, size, "B", || async {
        assert_eq!(tcp_stream(&client, blocks).await, size);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark"]
async fn perf_h2_loopback() {
    suite("", serve().await, 1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark"]
async fn perf_h2_20ms_rtt() {
    let relay = perf_support::delayed_tcp_relay(serve().await, Duration::from_millis(10)).await;
    suite(" rtt20", relay, 16).await;
}

#[allow(dead_code)]
fn _shared_is_send(shared: Arc<super::H2Shared>) -> impl Send {
    shared
}
