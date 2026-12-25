//! Loopback benchmark support, built only with `--cfg libcfd_perf` in test
//! builds. Run with:
//!
//! ```text
//! RUSTFLAGS="--cfg libcfd_perf" cargo test --release --all-features \
//!     --lib perf_ -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Each benchmark drives libcfd's real request handlers from a local edge
//! stand-in and prints wall time, process CPU time and heap allocations.

use std::alloc::{GlobalAlloc, Layout, System};
use std::future::Future as _;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures_util::io::{AsyncRead, AsyncWrite};

use crate::origin::{Body, HttpResponder, Origin, Request, Response, Stream, StreamOrigin};
use crate::origin::{TcpResponder, WebSocketConnection, WebSocketResponder};

struct CountingAllocator;

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        ALLOCATED_BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) }
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        ALLOCATED_BYTES.fetch_add(new_size as u64, Ordering::Relaxed);
        unsafe { System.realloc(pointer, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

/// CPU time used by all of the process's threads so far (Linux scheduler
/// statistics, nanosecond resolution; zero elsewhere). Threads that already
/// exited are not counted, so benchmarks keep their runtime alive.
fn cpu_time() -> Duration {
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return Duration::ZERO;
    };
    let nanoseconds: u64 = tasks
        .flatten()
        .filter_map(|task| std::fs::read_to_string(task.path().join("schedstat")).ok())
        .filter_map(|stat| stat.split_whitespace().next()?.parse::<u64>().ok())
        .sum();
    Duration::from_nanos(nanoseconds)
}

pub(crate) struct Sample {
    pub wall: Duration,
    pub cpu: Duration,
    pub allocations: u64,
    pub allocated_bytes: u64,
}

pub(crate) struct Meter {
    wall: Instant,
    cpu: Duration,
    allocations: u64,
    allocated_bytes: u64,
}

impl Meter {
    pub(crate) fn start() -> Self {
        Self {
            wall: Instant::now(),
            cpu: cpu_time(),
            allocations: ALLOCATIONS.load(Ordering::Relaxed),
            allocated_bytes: ALLOCATED_BYTES.load(Ordering::Relaxed),
        }
    }
    pub(crate) fn stop(self) -> Sample {
        Sample {
            wall: self.wall.elapsed(),
            cpu: cpu_time().saturating_sub(self.cpu),
            allocations: ALLOCATIONS.load(Ordering::Relaxed) - self.allocations,
            allocated_bytes: ALLOCATED_BYTES.load(Ordering::Relaxed) - self.allocated_bytes,
        }
    }
}

/// Runs `run` `rounds` times after one warm-up and prints the median round.
/// `units` is requests or bytes per round, named by `unit`.
pub(crate) async fn report<F, Fut>(name: &str, rounds: usize, units: u64, unit: &str, mut run: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut samples = Vec::with_capacity(rounds);
    for round in 0..=rounds {
        let meter = Meter::start();
        if tokio::time::timeout(Duration::from_secs(60), run())
            .await
            .is_err()
        {
            println!("PERF {name:<34} TIMED OUT (a round took over 60 s)");
            return;
        }
        // Round 0 is a warm-up.
        if round > 0 {
            samples.push(meter.stop());
        }
    }
    samples.sort_by_key(|sample| sample.wall);
    let median = &samples[samples.len() / 2];
    let seconds = median.wall.as_secs_f64();
    let rate = match unit {
        "B" => format!("{:.1} MiB/s", units as f64 / seconds / (1024.0 * 1024.0)),
        _ => format!("{:.0} {unit}/s", units as f64 / seconds),
    };
    let per_unit = |value: f64| match unit {
        "B" => value / (units as f64 / (1024.0 * 1024.0)),
        _ => value / units as f64,
    };
    let per = if unit == "B" { "MiB" } else { unit };
    println!(
        "PERF {name:<34} wall {:>8.1} ms  {rate:>14}  cpu {:>7.1} us/{per}  allocs {:>8.1}/{per}  alloc {:>10.0} B/{per}",
        seconds * 1000.0,
        per_unit(median.cpu.as_secs_f64() * 1e6),
        per_unit(median.allocations as f64),
        per_unit(median.allocated_bytes as f64),
    );
}

/// Yields `remaining` zero bytes, as much as each read asks for.
pub(crate) struct ZeroReader {
    pub remaining: u64,
}

impl AsyncRead for ZeroReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        buffer: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        let count = (buffer.len() as u64).min(self.remaining) as usize;
        buffer[..count].fill(0);
        self.remaining -= count as u64;
        Poll::Ready(Ok(count))
    }
}

/// Accepts and discards writes.
pub(crate) struct Discard;

impl AsyncWrite for Discard {
    fn poll_write(
        self: Pin<&mut Self>,
        _context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Poll::Ready(Ok(buffer.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_close(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

pub(crate) const SMALL_BODY: &[u8] = b"hello from the origin";
pub(crate) const BYTES_BODY_SIZE: usize = 1024 * 1024;

/// The benchmark origin. The request path picks the reply:
/// `/small` a short body with a few headers, `/bytes` a 1 MiB
/// `Body::from_bytes`, `/stream/N` N zero bytes from a reader, `/upload`
/// reads the whole request body then answers `/small`.
pub(crate) fn origin() -> Origin {
    Origin::http(|mut request: Request, respond: HttpResponder| {
        let path = request.uri.path().to_string();
        if path == "/upload" {
            tokio::spawn(async move {
                let mut sink = Discard;
                let _ = futures_util::io::copy(&mut request.body, &mut sink).await;
                respond.send(small_response());
            });
            return;
        }
        if path == "/slow-end" {
            // A short body whose end comes 50 ms after its data, like an
            // origin that streams and then closes.
            let reader = SlowEnd {
                sent: false,
                sleep: None,
            };
            return respond.send(Response::new(
                http::StatusCode::OK,
                http::HeaderMap::new(),
                Body::from_reader(reader),
            ));
        }
        if path == "/small" {
            return respond.send(small_response());
        }
        if path == "/bytes" {
            return respond.send(Response::new(
                http::StatusCode::OK,
                http::HeaderMap::new(),
                Body::from_bytes(vec![7u8; BYTES_BODY_SIZE]),
            ));
        }
        if let Some(size) = path.strip_prefix("/stream/") {
            let remaining = size.parse().unwrap();
            return respond.send(Response::new(
                http::StatusCode::OK,
                http::HeaderMap::new(),
                Body::from_reader(ZeroReader { remaining }),
            ));
        }
        respond.fail("unknown benchmark path");
    })
    .with_tcp(TcpSource)
    .with_websocket(WebSocketSource)
}

fn small_response() -> Response {
    let mut headers = http::HeaderMap::new();
    headers.insert(http::header::CONTENT_TYPE, "text/plain".parse().unwrap());
    headers.insert(
        http::header::CONTENT_LENGTH,
        SMALL_BODY.len().to_string().parse().unwrap(),
    );
    headers.insert("x-request-id", "0123456789abcdef".parse().unwrap());
    headers.insert(http::header::CACHE_CONTROL, "no-store".parse().unwrap());
    Response::new(
        http::StatusCode::OK,
        headers,
        Body::from_bytes(SMALL_BODY.to_vec()),
    )
}

/// The TCP destination's port is the number of bytes it sends back; what the
/// edge sends is discarded.
struct TcpSource;

impl StreamOrigin<TcpResponder> for TcpSource {
    fn connect(&self, request: Request, respond: TcpResponder) {
        let remaining = request.uri.port_u16().map_or(0, u64::from) * 8192;
        respond.stream(Stream::new(ZeroReader { remaining }, Discard));
    }
}

struct WebSocketSource;

impl StreamOrigin<WebSocketResponder> for WebSocketSource {
    fn connect(&self, _request: Request, respond: WebSocketResponder) {
        respond.upgrade(WebSocketConnection {
            response: Response::new(
                http::StatusCode::SWITCHING_PROTOCOLS,
                http::HeaderMap::new(),
                Body::empty(),
            ),
            origin: Stream::new(ZeroReader { remaining: 0 }, Discard),
        });
    }
}

/// A TCP relay that delays every chunk by `one_way` in each direction, like
/// a link with that latency and no bandwidth limit. Returns its address.
pub(crate) async fn delayed_tcp_relay(
    target: std::net::SocketAddr,
    one_way: Duration,
) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((inbound, _)) = listener.accept().await {
            let outbound = tokio::net::TcpStream::connect(target).await.unwrap();
            inbound.set_nodelay(true).unwrap();
            outbound.set_nodelay(true).unwrap();
            let (inbound_read, inbound_write) = inbound.into_split();
            let (outbound_read, outbound_write) = outbound.into_split();
            tokio::spawn(delayed_copy(inbound_read, outbound_write, one_way));
            tokio::spawn(delayed_copy(outbound_read, inbound_write, one_way));
        }
    });
    address
}

async fn delayed_copy(
    mut read: tokio::net::tcp::OwnedReadHalf,
    mut write: tokio::net::tcp::OwnedWriteHalf,
    one_way: Duration,
) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
    tokio::spawn(async move {
        while let Some((due, chunk)) = rx.recv().await {
            tokio::time::sleep_until(due).await;
            if write.write_all(&chunk).await.is_err() {
                return;
            }
        }
        let _ = write.shutdown().await;
    });
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        match read.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(count) => {
                let due = tokio::time::Instant::now() + one_way;
                if tx.send((due, buffer[..count].to_vec())).is_err() {
                    return;
                }
            }
        }
    }
}

/// A bound UDP socket with 4 MiB buffers, so the edge stand-in and the relay,
/// like an edge server and the routers on a real path, do not drop bursts
/// that fit in a congestion window.
pub(crate) fn udp_socket(address: std::net::SocketAddr) -> std::net::UdpSocket {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(address),
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )
    .unwrap();
    socket.set_recv_buffer_size(4 * 1024 * 1024).unwrap();
    socket.set_send_buffer_size(4 * 1024 * 1024).unwrap();
    socket.bind(&address.into()).unwrap();
    socket.set_nonblocking(true).unwrap();
    socket.into()
}

/// A UDP relay between one client and `target` that delays every datagram by
/// `one_way`. Returns the address the client should send to.
pub(crate) async fn delayed_udp_relay(
    target: std::net::SocketAddr,
    one_way: Duration,
) -> std::net::SocketAddr {
    use std::sync::Arc;
    let local = "127.0.0.1:0".parse().unwrap();
    let front = Arc::new(tokio::net::UdpSocket::from_std(udp_socket(local)).unwrap());
    let back = Arc::new(tokio::net::UdpSocket::from_std(udp_socket(local)).unwrap());
    back.connect(target).await.unwrap();
    let address = front.local_addr().unwrap();
    let client = Arc::new(tokio::sync::OnceCell::<std::net::SocketAddr>::new());
    let (to_target_tx, mut to_target_rx) =
        tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
    let (to_client_tx, mut to_client_rx) =
        tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
    {
        let front = front.clone();
        let client = client.clone();
        tokio::spawn(async move {
            let mut buffer = vec![0u8; 65535];
            while let Ok((count, from)) = front.recv_from(&mut buffer).await {
                let _ = client.set(from);
                let due = tokio::time::Instant::now() + one_way;
                if to_target_tx.send((due, buffer[..count].to_vec())).is_err() {
                    return;
                }
            }
        });
    }
    {
        let back = back.clone();
        tokio::spawn(async move {
            let mut buffer = vec![0u8; 65535];
            while let Ok(count) = back.recv(&mut buffer).await {
                let due = tokio::time::Instant::now() + one_way;
                if to_client_tx.send((due, buffer[..count].to_vec())).is_err() {
                    return;
                }
            }
        });
    }
    {
        let back = back.clone();
        tokio::spawn(async move {
            while let Some((due, datagram)) = to_target_rx.recv().await {
                tokio::time::sleep_until(due).await;
                let _ = back.send(&datagram).await;
            }
        });
    }
    tokio::spawn(async move {
        while let Some((due, datagram)) = to_client_rx.recv().await {
            tokio::time::sleep_until(due).await;
            if let Some(client) = client.get() {
                let _ = front.send_to(&datagram, client).await;
            }
        }
    });
    address
}

/// Yields a short chunk, then ends 50 ms later.
pub(crate) struct SlowEnd {
    sent: bool,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl AsyncRead for SlowEnd {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut [u8],
    ) -> Poll<std::io::Result<usize>> {
        if !self.sent {
            self.sent = true;
            buffer[..SMALL_BODY.len()].copy_from_slice(SMALL_BODY);
            return Poll::Ready(Ok(SMALL_BODY.len()));
        }
        let sleep = self
            .sleep
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(Duration::from_millis(50))));
        match sleep.as_mut().poll(context) {
            Poll::Ready(()) => Poll::Ready(Ok(0)),
            Poll::Pending => Poll::Pending,
        }
    }
}
