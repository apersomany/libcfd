//! QUIC connection to the Cloudflare edge, built on quiche.

mod stream;
mod tls;

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::task::Waker;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::sync::{Notify, watch};

use crate::error::{Error, Result};

use super::{
    CONNECTION_RECEIVE_WINDOW, EDGE_ALPN, EDGE_SNI, KEEPALIVE_INTERVAL, MAXIMUM_DATAGRAM_SIZE,
    MAXIMUM_IDLE_TIMEOUT, MAXIMUM_INCOMING_STREAMS, STREAM_RECEIVE_WINDOW,
};

pub(crate) use stream::QuicStream;

pub(crate) struct Inner {
    pub(crate) connection: quiche::Connection,
    pub(crate) read_wakers: HashMap<u64, Waker>,
    pub(crate) write_wakers: HashMap<u64, Waker>,
    /// Streams already handed to the serve loop; the control stream (id 0)
    /// is served by the RPC client, not the request path.
    pub(crate) accepted: HashSet<u64>,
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
    driver: crate::edge::OwnedTask<()>,
}

impl Drop for QuicConnection {
    fn drop(&mut self) {
        self.close();
    }
}

impl QuicConnection {
    /// Dials the edge over QUIC and returns once the handshake completes.
    pub(crate) async fn connect(
        peer: SocketAddr,
        ca_certificate_pem: Option<&[u8]>,
    ) -> Result<QuicConnection> {
        let socket = match peer {
            SocketAddr::V4(_) => UdpSocket::bind("0.0.0.0:0").await?,
            SocketAddr::V6(_) => UdpSocket::bind("[::]:0").await?,
        };
        socket.connect(peer).await?;
        let local = socket.local_addr()?;

        let mut configuration = tls::client_configuration(ca_certificate_pem)?;
        configuration
            .set_application_protos(&[EDGE_ALPN])
            .map_err(|error| Error::quic(error.to_string()))?;
        configuration.set_max_idle_timeout(
            u64::try_from(MAXIMUM_IDLE_TIMEOUT.as_millis()).expect("idle timeout fits"),
        );
        configuration.set_max_recv_udp_payload_size(usize::from(MAXIMUM_DATAGRAM_SIZE));
        configuration.set_max_send_udp_payload_size(usize::from(MAXIMUM_DATAGRAM_SIZE));
        configuration.set_initial_max_data(CONNECTION_RECEIVE_WINDOW);
        configuration.set_initial_max_stream_data_bidi_local(STREAM_RECEIVE_WINDOW);
        configuration.set_initial_max_stream_data_bidi_remote(STREAM_RECEIVE_WINDOW);
        configuration.set_initial_max_stream_data_uni(STREAM_RECEIVE_WINDOW);
        configuration.set_initial_max_streams_bidi(MAXIMUM_INCOMING_STREAMS);
        configuration.set_initial_max_streams_uni(MAXIMUM_INCOMING_STREAMS);
        configuration.set_disable_active_migration(true);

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
            accepted: HashSet::from([0]),
            established: false,
            closed: false,
            timed_out: false,
            close_reason: None,
        }));
        let notify = Arc::new(Notify::new());
        let (sequence_tx, _) = watch::channel(0u64);

        let driver = crate::edge::OwnedTask::spawn(drive(
            socket,
            inner.clone(),
            notify.clone(),
            sequence_tx.clone(),
        ));

        let connection = QuicConnection {
            inner,
            notify,
            sequence_tx,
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

    /// Frees a stream from the accepted set once its serve task completes, so
    /// the set stays bounded over the connection's lifetime.
    pub(crate) fn release(&self, identifier: u64) {
        self.inner.lock().unwrap().accepted.remove(&identifier);
    }

    /// The reason the connection closed, if it has.
    pub(crate) fn close_reason(&self) -> Option<String> {
        self.inner.lock().unwrap().close_reason.clone()
    }

    /// Whether the connection ended with an idle timeout.
    pub(crate) fn timed_out(&self) -> bool {
        self.inner.lock().unwrap().timed_out
    }

    pub(crate) async fn close_and_wait(&mut self, grace_period: Duration) {
        self.close();
        if tokio::time::timeout(grace_period, &mut self.driver)
            .await
            .is_err()
        {
            self.driver.abort();
            let _ = (&mut self.driver).await;
        }
    }

    /// Gracefully closes the connection.
    pub(crate) fn close(&self) {
        let mut guard = self.inner.lock().unwrap();
        let _ = guard.connection.close(true, 0x00, b"");
        guard.closed = true;
        for waker in guard.read_wakers.values() {
            waker.wake_by_ref();
        }
        for waker in guard.write_wakers.values() {
            waker.wake_by_ref();
        }
        guard.read_wakers.clear();
        guard.write_wakers.clear();
        self.notify.notify_waiters();
        let current = *self.sequence_tx.borrow();
        let _ = self.sequence_tx.send(current.wrapping_add(1));
    }
}

const WRITER_RETRY_INTERVAL: Duration = Duration::from_millis(50);

pub(crate) async fn drive(
    socket: UdpSocket,
    inner: Arc<Mutex<Inner>>,
    notify: Arc<Notify>,
    sequence_tx: watch::Sender<u64>,
) {
    let mut receive_buffer = vec![0u8; 65535];
    let mut send_buffer = vec![0u8; usize::from(MAXIMUM_DATAGRAM_SIZE)];
    let mut sequence: u64 = 0;
    let mut last_keepalive = std::time::Instant::now();
    let mut last_writer_retry = std::time::Instant::now();
    loop {
        // Send a PING each keepalive interval so the edge does not treat the connection as idle (cloudflared's KeepAlivePeriod is 1s).
        if last_keepalive.elapsed() >= KEEPALIVE_INTERVAL {
            let mut guard = inner.lock().unwrap();
            if guard.connection.is_established() {
                let _ = guard.connection.send_ack_eliciting();
            }
            last_keepalive = std::time::Instant::now();
        }
        // Flush anything quiche queued (including the initial flight).
        loop {
            let (written, send_information) = {
                let mut guard = inner.lock().unwrap();
                match guard.connection.send(&mut send_buffer) {
                    Ok(packet) => packet,
                    Err(quiche::Error::Done) => break,
                    Err(error) => {
                        tracing::debug!(?error, "quiche send error");
                        break;
                    }
                }
            };
            if let Err(error) = socket
                .send_to(&send_buffer[..written], send_information.to)
                .await
            {
                tracing::debug!(?error, "udp send error");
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
                    let (wake_read, wake_write) = {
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
                        )
                    };
                    for waker in wake_read {
                        waker.wake();
                    }
                    for waker in wake_write {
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
            let to = socket
                .local_addr()
                .unwrap_or_else(|_| ([0, 0, 0, 0], 0).into());
            loop {
                match socket.try_recv_from(&mut receive_buffer) {
                    Ok((length, from)) => {
                        let receive_information = quiche::RecvInfo { to, from };
                        let mut guard = inner.lock().unwrap();
                        if let Err(error) = guard
                            .connection
                            .recv(&mut receive_buffer[..length], receive_information)
                        {
                            tracing::trace!(?error, "ignoring unprocessable packet");
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(error) => {
                        tracing::debug!(?error, "udp recv error");
                        break;
                    }
                }
            }
        }

        // Wake tasks blocked on streams with fresh data or capacity.
        let mut wake_read = Vec::new();
        let mut wake_write = Vec::new();
        let closed = {
            let mut guard = inner.lock().unwrap();
            if !guard.established && guard.connection.is_established() {
                guard.established = true;
            }
            for identifier in guard.connection.readable() {
                if let Some(waker) = guard.read_wakers.remove(&identifier) {
                    wake_read.push(waker);
                }
            }
            for identifier in guard.connection.writable() {
                if let Some(waker) = guard.write_wakers.remove(&identifier) {
                    wake_write.push(waker);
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
            // The local stop signal must not skip quiche's close-frame flush and draining.
            let closed = guard.connection.is_closed();
            if closed {
                guard.closed = true;
                guard.timed_out = guard.connection.is_timed_out();
                guard.close_reason = Some(
                    guard
                        .connection
                        .peer_error()
                        .map(|error| format!("{error:?}"))
                        .unwrap_or_else(|| {
                            if guard.timed_out {
                                "idle timeout".into()
                            } else {
                                "connection closed".into()
                            }
                        }),
                );
                wake_read.extend(guard.read_wakers.drain().map(|(_, waker)| waker));
                wake_write.extend(guard.write_wakers.drain().map(|(_, waker)| waker));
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
        // Bump sequence every loop so watch subscribers (wait_established, accept_stream) wake and re-check state.
        sequence = sequence.wrapping_add(1);
        let _ = sequence_tx.send(sequence);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn close_and_wait_emits_connection_close_before_stopping_driver() {
        use boring::asn1::Asn1Time;
        use boring::hash::MessageDigest;
        use boring::pkey::PKey;
        use boring::rsa::Rsa;
        use boring::ssl::{SslContextBuilder, SslMethod};
        use boring::x509::{X509, X509NameBuilder};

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
        let mut server_configuration =
            quiche::Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, server_tls)
                .unwrap();
        server_configuration
            .set_application_protos(&[EDGE_ALPN])
            .unwrap();
        let mut client_configuration = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
        // This peer and its ephemeral certificate exist only inside this test.
        client_configuration.verify_peer(false);
        client_configuration
            .set_application_protos(&[EDGE_ALPN])
            .unwrap();
        client_configuration.set_initial_rtt(Duration::from_millis(1));

        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let peer_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let local = socket.local_addr().unwrap();
        let peer = peer_socket.local_addr().unwrap();
        socket.connect(peer).await.unwrap();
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
        let mut packet = [0; 65535];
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
        // Wait for the driver to loop and park before waking it with close().
        tokio::time::timeout(Duration::from_secs(1), sequence_rx.changed())
            .await
            .unwrap()
            .unwrap();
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
}
