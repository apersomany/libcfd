//! QUIC connection to the Cloudflare edge, built on quiche.

mod stream;
mod tls;

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Waker;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::{Notify, watch};

use crate::error::{Error, Result};
use crate::socket::{self, ConfigureSocket, SocketPurpose};

use super::{
    CONNECTION_RECEIVE_WINDOW, EDGE_ALPN, EDGE_SNI, KEEPALIVE_INTERVAL,
    MAXIMUM_CONNECTION_RECEIVE_WINDOW, MAXIMUM_DATAGRAM_SIZE, MAXIMUM_IDLE_TIMEOUT,
    MAXIMUM_INCOMING_STREAMS, MAXIMUM_INCOMING_UNIDIRECTIONAL_STREAMS,
    MAXIMUM_STREAM_RECEIVE_WINDOW, STREAM_RECEIVE_WINDOW,
};

pub(crate) use stream::QuicStream;

pub(crate) struct Inner {
    pub(crate) connection: quiche::Connection,
    pub(crate) read_wakers: HashMap<u64, Waker>,
    pub(crate) write_wakers: HashMap<u64, Waker>,
    /// Tasks waiting for the edge to stop a stream. Woken only by a stop:
    /// quiche lists every idle stream as writable, so waking them like
    /// writers would wake every open stream on each packet.
    pub(crate) stop_wakers: HashMap<u64, Waker>,
    /// Streams handed to the serve loop and still held; the control stream
    /// (id 0) is served by the RPC client, not the request path.
    pub(crate) accepted: HashSet<u64>,
    /// The streams finished last, whose data the edge may still be missing.
    pub(crate) finished: VecDeque<u64>,
    pub(crate) established: bool,
    pub(crate) closed: bool,
    pub(crate) timed_out: bool,
    pub(crate) close_reason: Option<String>,
}

/// A QUIC connection to the edge.
pub(crate) struct QuicConnection {
    pub(crate) inner: Arc<Mutex<Inner>>,
    notify: Arc<Notify>,
    sequence_tx: watch::Sender<u64>,
    socket: Arc<UdpSocket>,
    driver: crate::edge::OwnedTask<()>,
}

impl Drop for QuicConnection {
    fn drop(&mut self) {
        // The driver dies with the connection, so send the CONNECTION_CLOSE
        // here; otherwise the edge keeps routing to this connection until its
        // idle timeout. Closing and flushing under one lock keeps the driver
        // from draining the packet and then being aborted before sending it.
        self.driver.abort();
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        self.close_locked(&mut guard);
        let mut packet = [0u8; MAXIMUM_DATAGRAM_SIZE as usize];
        while let Ok((written, _)) = guard.connection.send(&mut packet) {
            let _ = self.socket.try_send(&packet[..written]);
        }
    }
}

impl QuicConnection {
    /// Dials the edge over QUIC and returns once the handshake completes.
    pub(crate) async fn connect(
        peer: SocketAddr,
        load_system_roots: bool,
        ca_certificate_pem: Option<&[u8]>,
        configure_socket: Option<&ConfigureSocket>,
    ) -> Result<QuicConnection> {
        let socket = Arc::new(UdpSocket::from_std(socket::bind_udp(
            peer,
            SocketPurpose::Edge,
            configure_socket,
        )?)?);
        socket.connect(peer).await?;
        let local = socket.local_addr()?;

        let mut configuration = client_configuration(load_system_roots, ca_certificate_pem)?;
        let mut source_connection_id = [0u8; quiche::MAX_CONN_ID_LEN];
        boring::rand::rand_bytes(&mut source_connection_id)
            .map_err(|error| Error::tls(error.to_string()))?;
        let source_connection_id = quiche::ConnectionId::from_ref(&source_connection_id);

        let connection = quiche::connect(
            Some(EDGE_SNI),
            &source_connection_id,
            local,
            peer,
            &mut configuration,
        )
        .map_err(|error| Error::quic(error.to_string()))?;

        let inner = Arc::new(Mutex::new(Inner {
            connection,
            read_wakers: HashMap::new(),
            write_wakers: HashMap::new(),
            stop_wakers: HashMap::new(),
            accepted: HashSet::from([0]),
            finished: VecDeque::new(),
            established: false,
            closed: false,
            timed_out: false,
            close_reason: None,
        }));
        let notify = Arc::new(Notify::new());
        let (sequence_tx, _) = watch::channel(0u64);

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
        connection.wait_established().await?;
        Ok(connection)
    }

    async fn wait_established(&self) -> Result<()> {
        let mut rx = self.sequence_tx.subscribe();
        loop {
            let (established, closed, close_reason) = {
                let guard = self.inner.lock().unwrap();
                (guard.established, guard.closed, guard.close_reason.clone())
            };
            if closed {
                return Err(Error::quic(format!(
                    "connection closed during handshake: {}",
                    close_reason.unwrap_or_else(|| "closed".into())
                )));
            }
            if established {
                return Ok(());
            }
            rx.changed()
                .await
                .map_err(|_| Error::quic("connection driver stopped during handshake"))?;
        }
    }

    /// Opens the control stream (the first client stream, id 0).
    pub(crate) async fn open_control_stream(&self) -> Result<QuicStream> {
        Ok(QuicStream::new(self.inner.clone(), self.notify.clone(), 0))
    }

    /// Accepts the next data stream opened by the edge, or `None` once the
    /// connection closes.
    pub(crate) async fn accept_stream(&self) -> Result<Option<QuicStream>> {
        let mut rx = self.sequence_tx.subscribe();
        loop {
            let identifier = {
                let mut guard = self.inner.lock().unwrap();
                if guard.closed {
                    return Ok(None);
                }
                guard
                    .connection
                    .readable()
                    .find(|identifier| guard.accepted.insert(*identifier))
            };
            if let Some(identifier) = identifier {
                return Ok(Some(QuicStream::new(
                    self.inner.clone(),
                    self.notify.clone(),
                    identifier,
                )));
            }
            if rx.changed().await.is_err() {
                return Ok(None);
            }
        }
    }

    /// The reason the connection closed, if it has.
    pub(crate) fn close_reason(&self) -> Option<String> {
        self.inner.lock().unwrap().close_reason.clone()
    }

    /// Whether the connection ended with an idle timeout.
    pub(crate) fn timed_out(&self) -> bool {
        self.inner.lock().unwrap().timed_out
    }

    /// Lets the edge receive what finished streams still have in flight, then
    /// closes the connection and waits up to `grace_period` for the driver
    /// task to flush and exit, aborting it if the timeout expires.
    pub(crate) async fn close_and_wait(&mut self, grace_period: Duration) {
        let limit = grace_period.min(DELIVERY_TIMEOUT);
        let _ = tokio::time::timeout(limit, self.finished_streams_delivered()).await;
        self.close();
        if tokio::time::timeout(grace_period, &mut self.driver)
            .await
            .is_err()
        {
            self.driver.abort();
            let _ = (&mut self.driver).await;
        }
    }

    /// quiche drops a stream once the edge has received all of it and ended
    /// its own side, but does not signal it, so this checks at an interval.
    async fn finished_streams_delivered(&self) {
        loop {
            {
                let mut guard = self.inner.lock().unwrap();
                let Inner {
                    connection,
                    finished,
                    closed,
                    ..
                } = &mut *guard;
                finished.retain(|identifier| connection.stream_capacity(*identifier).is_ok());
                if *closed || finished.is_empty() {
                    return;
                }
            }
            tokio::time::sleep(DELIVERY_CHECK_INTERVAL).await;
        }
    }

    /// Gracefully closes the connection.
    pub(crate) fn close(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        self.close_locked(&mut guard);
    }

    fn close_locked(&self, guard: &mut Inner) {
        let _ = guard.connection.close(true, 0x00, b"");
        guard.closed = true;
        for waker in guard.read_wakers.values() {
            waker.wake_by_ref();
        }
        for waker in guard.write_wakers.values() {
            waker.wake_by_ref();
        }
        for waker in guard.stop_wakers.values() {
            waker.wake_by_ref();
        }
        guard.read_wakers.clear();
        guard.write_wakers.clear();
        guard.stop_wakers.clear();
        self.notify.notify_one();
        let current = *self.sequence_tx.borrow();
        let _ = self.sequence_tx.send(current.wrapping_add(1));
    }
}

/// The TLS and transport settings of an edge connection.
fn client_configuration(
    load_system_roots: bool,
    ca_certificate_pem: Option<&[u8]>,
) -> Result<quiche::Config> {
    let mut configuration = tls::client_configuration(load_system_roots, ca_certificate_pem)?;
    configuration
        .set_application_protos(&[EDGE_ALPN])
        .map_err(|error| Error::quic(error.to_string()))?;
    configuration.set_max_idle_timeout(
        u64::try_from(MAXIMUM_IDLE_TIMEOUT.as_millis()).expect("idle timeout fits"),
    );
    configuration.set_max_recv_udp_payload_size(usize::from(MAXIMUM_DATAGRAM_SIZE));
    configuration.set_max_send_udp_payload_size(usize::from(MAXIMUM_DATAGRAM_SIZE));
    // Start at 1200 bytes and probe up to the size above. quiche never goes
    // back to smaller packets, so on a path that drops larger ones (a VPN
    // with a 1280-byte MTU) every full packet would otherwise be lost.
    configuration.discover_pmtu(true);
    configuration.set_initial_max_data(CONNECTION_RECEIVE_WINDOW);
    configuration.set_initial_max_stream_data_bidi_local(STREAM_RECEIVE_WINDOW);
    configuration.set_initial_max_stream_data_bidi_remote(STREAM_RECEIVE_WINDOW);
    configuration.set_initial_max_stream_data_uni(STREAM_RECEIVE_WINDOW);
    // quiche grows the windows as they fill; cap them where cloudflared does.
    configuration.set_max_stream_window(MAXIMUM_STREAM_RECEIVE_WINDOW);
    configuration.set_max_connection_window(MAXIMUM_CONNECTION_RECEIVE_WINDOW);
    configuration.set_initial_max_streams_bidi(MAXIMUM_INCOMING_STREAMS);
    configuration.set_initial_max_streams_uni(MAXIMUM_INCOMING_UNIDIRECTIONAL_STREAMS);
    configuration.set_disable_active_migration(true);
    Ok(configuration)
}

/// Why a connection closed, for errors and logs.
fn describe_close(connection: &quiche::Connection) -> String {
    let describe = |error: &quiche::ConnectionError| {
        let reason = String::from_utf8_lossy(&error.reason);
        // A QUIC error code of 0x100 to 0x1ff is a TLS alert.
        let code = match error.error_code.checked_sub(0x100) {
            Some(alert @ 0..=0xff) if !error.is_app => format!("TLS alert {alert}"),
            _ => format!("code {}", error.error_code),
        };
        if reason.is_empty() {
            code
        } else {
            format!("{} ({code})", reason.escape_debug())
        }
    };
    if let Some(error) = connection.peer_error() {
        return format!("closed by the edge: {}", describe(error));
    }
    if connection.is_timed_out() {
        return "idle timeout".into();
    }
    match connection.local_error() {
        Some(error) if !error.is_app => format!("closed by libcfd: {}", describe(error)),
        _ => "connection closed".into(),
    }
}

/// Finished streams to remember: more than can end within the round trip or
/// two their last data takes to arrive.
const FINISHED_STREAMS: usize = 1024;
/// How long closing waits for the data of finished streams to arrive.
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(2);
const DELIVERY_CHECK_INTERVAL: Duration = Duration::from_millis(5);
const WRITER_RETRY_INTERVAL: Duration = Duration::from_millis(50);
/// Packets the driver takes from quiche per lock of the connection.
const SEND_BATCH: usize = 16;
const PACKET_SIZE: usize = MAXIMUM_DATAGRAM_SIZE as usize;
/// Datagrams the driver reads before handing them to quiche under one lock.
const RECEIVE_BATCH: usize = 16;
/// Room for one received datagram. The edge must keep to the 1350-byte
/// maximum libcfd advertises; a datagram over this size would be cut short,
/// fail decryption and be dropped by quiche.
const RECEIVE_SLOT: usize = 4096;

/// Sends the packets of the given lengths, one per slot of `buffer`.
async fn send_packets(socket: &UdpSocket, buffer: &[u8], lengths: &[usize]) {
    for (slot, &length) in buffer.chunks(PACKET_SIZE).zip(lengths) {
        // Migration is disabled. macOS rejects send_to on connected sockets.
        // An awaited send, not try_send: its cooperative-scheduling check lets
        // stream tasks on this worker run between packets. Without it,
        // downloads at a 20 ms round trip were 40% slower.
        if let Err(error) = socket.send(&slot[..length]).await {
            // The error is about this packet (too big for the interface) or an
            // earlier one (refused), so the rest can still go out.
            tracing::debug!(?error, "udp send error");
        }
    }
}

pub(crate) async fn drive(
    socket: Arc<UdpSocket>,
    inner: Arc<Mutex<Inner>>,
    notify: Arc<Notify>,
    sequence_tx: watch::Sender<u64>,
) {
    // The socket is bound and connected before the driver starts, so its
    // address does not change; reading it once saves a system call per wake.
    let local = socket
        .local_addr()
        .unwrap_or_else(|_| ([0, 0, 0, 0], 0).into());
    let mut receive_buffer = vec![0u8; RECEIVE_BATCH * RECEIVE_SLOT];
    let mut received = [(0usize, local); RECEIVE_BATCH];
    let mut send_buffer = vec![0u8; SEND_BATCH * PACKET_SIZE];
    let mut lengths = [0usize; SEND_BATCH];
    let mut sequence: u64 = 0;
    let mut last_keepalive = std::time::Instant::now();
    let mut last_writer_retry = std::time::Instant::now();
    let mut first_iteration = true;
    loop {
        // Send a PING each keepalive interval so the edge does not treat the connection as idle (cloudflared's KeepAlivePeriod is 1s).
        if last_keepalive.elapsed() >= KEEPALIVE_INTERVAL {
            let mut guard = inner.lock().unwrap();
            if guard.connection.is_established() {
                let _ = guard.connection.send_ack_eliciting();
            }
            last_keepalive = std::time::Instant::now();
        }
        loop {
            // Take a batch of packets under one lock, then send them without it.
            let mut batch = 0;
            {
                let mut guard = inner.lock().unwrap();
                while batch < SEND_BATCH {
                    let slot = &mut send_buffer[batch * PACKET_SIZE..(batch + 1) * PACKET_SIZE];
                    match guard.connection.send(slot) {
                        Ok((written, _)) => {
                            lengths[batch] = written;
                            batch += 1;
                        }
                        Err(quiche::Error::Done) => break,
                        Err(error) => {
                            tracing::debug!(?error, "quiche send error");
                            break;
                        }
                    }
                }
            }
            send_packets(&socket, &send_buffer, &lengths[..batch]).await;
            if batch < SEND_BATCH {
                break;
            }
        }

        let timeout = inner.lock().unwrap().connection.timeout();
        let notified = notify.notified();
        tokio::pin!(notified);
        let sleep = async {
            match timeout {
                Some(duration) => tokio::time::sleep(duration).await,
                None => futures_util::future::pending().await,
            }
        };
        tokio::pin!(sleep);
        // Periodic kick retries blocked writers and flushes buffered data even when the peer sends no packets.
        let kick = tokio::time::sleep(WRITER_RETRY_INTERVAL);
        tokio::pin!(kick);
        let mut read_packets = false;
        tokio::select! {
            _ = &mut notified => {}
            result = socket.readable() => {
                if let Err(error) = result {
                    let (wake_read, wake_write, wake_stop) = {
                        let mut guard = inner.lock().unwrap();
                        guard.closed = true;
                        guard
                            .close_reason
                            .get_or_insert_with(|| format!("udp socket error: {error}"));
                        (
                            guard
                                .read_wakers
                                .drain()
                                .map(|(_, waker)| waker)
                                .collect::<Vec<_>>(),
                            guard
                                .write_wakers
                                .drain()
                                .map(|(_, waker)| waker)
                                .collect::<Vec<_>>(),
                            guard
                                .stop_wakers
                                .drain()
                                .map(|(_, waker)| waker)
                                .collect::<Vec<_>>(),
                        )
                    };
                    for waker in wake_read {
                        waker.wake();
                    }
                    for waker in wake_write.into_iter().chain(wake_stop) {
                        waker.wake();
                    }
                    let _ = sequence_tx.send(sequence.wrapping_add(1));
                    break;
                }
                read_packets = true;
            }
            _ = &mut sleep => {
                inner.lock().unwrap().connection.on_timeout();
            }
            _ = &mut kick => {}
        }

        if read_packets {
            // Read a batch of datagrams, then hand them to quiche under one lock.
            loop {
                let mut batch = 0;
                let mut drained = false;
                while batch < RECEIVE_BATCH {
                    let slot =
                        &mut receive_buffer[batch * RECEIVE_SLOT..(batch + 1) * RECEIVE_SLOT];
                    match socket.try_recv_from(slot) {
                        Ok((length, from)) => {
                            received[batch] = (length, from);
                            batch += 1;
                        }
                        Err(error) => {
                            if error.kind() != std::io::ErrorKind::WouldBlock {
                                tracing::debug!(?error, "udp recv error");
                            }
                            drained = true;
                            break;
                        }
                    }
                }
                if batch > 0 {
                    let mut guard = inner.lock().unwrap();
                    for (index, &(length, from)) in received[..batch].iter().enumerate() {
                        let start = index * RECEIVE_SLOT;
                        let receive_information = quiche::RecvInfo { to: local, from };
                        if let Err(error) = guard.connection.recv(
                            &mut receive_buffer[start..start + length],
                            receive_information,
                        ) {
                            tracing::trace!(?error, "ignoring unprocessable packet");
                        }
                    }
                }
                if drained {
                    break;
                }
            }
        }

        let mut wake_read = Vec::new();
        let mut wake_write = Vec::new();
        let mut announce = first_iteration;
        first_iteration = false;
        let closed = {
            let mut guard = inner.lock().unwrap();
            if !guard.established && guard.connection.is_established() {
                guard.established = true;
                announce = true;
            }
            for identifier in guard.connection.readable() {
                if let Some(waker) = guard.read_wakers.remove(&identifier) {
                    wake_read.push(waker);
                } else if !guard.accepted.contains(&identifier) {
                    // A stream the serve loop has not accepted yet.
                    announce = true;
                }
            }
            for identifier in guard.connection.writable() {
                if let Some(waker) = guard.write_wakers.remove(&identifier) {
                    wake_write.push(waker);
                } else if guard.stop_wakers.contains_key(&identifier) {
                    if guard.connection.stream_capacity(identifier).is_err() {
                        wake_write.extend(guard.stop_wakers.remove(&identifier));
                    }
                } else if !guard.accepted.contains(&identifier) {
                    // quiche keeps a stream the edge stopped until the stop
                    // is reported. No handle is left to write to this one, so
                    // read the stop here and let quiche release the stream.
                    let _ = guard.connection.stream_capacity(identifier);
                }
            }
            // quiche's writable() can miss writers blocked on connection-level flow
            // control, so retry every blocked writer at a fixed interval, measured
            // by time rather than by the kick timer, which steady traffic keeps
            // resetting.
            if last_writer_retry.elapsed() >= WRITER_RETRY_INTERVAL {
                wake_write.extend(guard.write_wakers.drain().map(|(_, waker)| waker));
                last_writer_retry = std::time::Instant::now();
            }
            // The local stop signal must not skip quiche's close-frame flush and
            // draining. Once the edge has closed the connection there is
            // nothing left to send, so do not wait out quiche's draining period
            // (three probe timeouts) before ending requests and reconnecting.
            let closed = guard.connection.is_closed() || guard.connection.peer_error().is_some();
            if closed {
                guard.closed = true;
                guard.timed_out = guard.connection.is_timed_out();
                guard.close_reason = Some(describe_close(&guard.connection));
                wake_read.extend(guard.read_wakers.drain().map(|(_, waker)| waker));
                wake_write.extend(guard.write_wakers.drain().map(|(_, waker)| waker));
                wake_write.extend(guard.stop_wakers.drain().map(|(_, waker)| waker));
            }
            closed
        };
        for waker in wake_read {
            waker.wake();
        }
        for waker in wake_write {
            waker.wake();
        }
        if closed {
            let _ = sequence_tx.send(sequence.wrapping_add(1));
            break;
        }
        // Watch subscribers (wait_established, accept_stream) re-check the
        // connection on each change, so announce only what they wait for:
        // the handshake, a stream not yet accepted, and the first pass.
        if announce {
            sequence = sequence.wrapping_add(1);
            let _ = sequence_tx.send(sequence);
        }
    }
}

#[cfg(test)]
mod tests;
