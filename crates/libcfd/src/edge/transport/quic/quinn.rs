//! QUIC connection to the Cloudflare edge, built on quinn with the
//! pure-Rust rustls/ring crypto provider.
//!
//! quinn owns the UDP socket and driver tasks; this module adapts its
//! stream handles to the `futures_io` traits the RPC client and request
//! serving code consume. A `QuicStream` shares its `SendStream`/`RecvStream`
//! halves behind an `Arc` so multiple handles can read and write the same
//! edge stream, mirroring how the quiche backend references streams by id.

use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_io::{AsyncRead, AsyncWrite};
use quinn::{
    Connection as QuinnConnection, Endpoint, EndpointConfig, IdleTimeout, TransportConfig, VarInt,
};

use crate::edge::transport::tls;
use crate::error::{Error, Result};
use crate::socket::{self, ConfigureSocket, SocketPurpose};

use super::{
    EDGE_ALPN, EDGE_SNI, KEEPALIVE_INTERVAL, MAXIMUM_CONNECTION_RECEIVE_WINDOW,
    MAXIMUM_DATAGRAM_SIZE, MAXIMUM_IDLE_TIMEOUT, MAXIMUM_INCOMING_STREAMS,
    MAXIMUM_INCOMING_UNIDIRECTIONAL_STREAMS, MAXIMUM_STREAM_RECEIVE_WINDOW,
};

/// A QUIC connection to the edge.
pub(crate) struct QuicConnection {
    connection: QuinnConnection,
    endpoint: OwnedEndpoint,
}

struct OwnedEndpoint(Endpoint);

impl Drop for OwnedEndpoint {
    fn drop(&mut self) {
        self.0.close(VarInt::from_u32(0), b"");
    }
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
        load_system_roots: bool,
        ca_certificate_pem: Option<&[u8]>,
        configure_socket: Option<&ConfigureSocket>,
    ) -> Result<QuicConnection> {
        let socket = socket::bind_udp(peer, SocketPurpose::Edge, configure_socket)?;
        let mut endpoint = Endpoint::new(
            EndpointConfig::default(),
            None,
            socket,
            Arc::new(quinn::TokioRuntime),
        )?;
        let mut client_configuration = client_configuration(load_system_roots, ca_certificate_pem)?;
        client_configuration.transport_config(Arc::new(transport_configuration()));
        endpoint.set_default_client_config(client_configuration);
        let endpoint = OwnedEndpoint(endpoint);
        let connecting = endpoint
            .0
            .connect(peer, EDGE_SNI)
            .map_err(|error| Error::quic(format!("connect failed: {error}")))?;
        let connection = connecting
            .await
            .map_err(|error| Error::quic(format!("handshake failed: {error}")))?;
        Ok(QuicConnection {
            connection,
            endpoint,
        })
    }

    /// Opens the control stream (the first client stream, id 0).
    pub(crate) async fn open_control_stream(&self) -> Result<QuicStream> {
        let (send, receive) = self
            .connection
            .open_bi()
            .await
            .map_err(|error| Error::quic(format!("open control stream failed: {error}")))?;
        Ok(QuicStream::new(Some(send), Some(receive)))
    }

    /// Accepts the next data stream opened by the edge, or `None` once the
    /// connection closes.
    pub(crate) async fn accept_stream(&self) -> Result<Option<QuicStream>> {
        tokio::select! {
            result = self.connection.accept_bi() => {
                accept_outcome(result).map(|streams| {
                    streams.map(|(send, receive)| QuicStream::new(Some(send), Some(receive)))
                })
            }
            result = self.connection.accept_uni() => {
                accept_outcome(result).map(|stream| stream.map(|receive| QuicStream::new(None, Some(receive))))
            }
        }
    }

    /// The reason the connection closed, if it has.
    pub(crate) fn close_reason(&self) -> Option<String> {
        self.connection
            .close_reason()
            .map(|error| error.to_string())
    }

    /// Whether the connection ended with an idle timeout.
    pub(crate) fn timed_out(&self) -> bool {
        matches!(
            self.connection.close_reason(),
            Some(quinn::ConnectionError::TimedOut)
        )
    }

    /// Closes the connection and waits up to `grace_period` for the endpoint
    /// to go idle.
    pub(crate) async fn close_and_wait(&mut self, grace_period: Duration) {
        self.close();
        let _ = tokio::time::timeout(grace_period, self.endpoint.0.wait_idle()).await;
    }

    /// Gracefully closes the connection.
    pub(crate) fn close(&self) {
        self.connection.close(VarInt::from_u32(0), b"");
    }
}

fn accept_outcome<T>(result: std::result::Result<T, quinn::ConnectionError>) -> Result<Option<T>> {
    match result {
        Ok(stream) => Ok(Some(stream)),
        Err(error) if is_connection_close(&error) => Ok(None),
        Err(error) => Err(Error::quic(format!("accept failed: {error}"))),
    }
}

fn is_connection_close(error: &quinn::ConnectionError) -> bool {
    matches!(
        error,
        quinn::ConnectionError::LocallyClosed
            | quinn::ConnectionError::ApplicationClosed(_)
            | quinn::ConnectionError::ConnectionClosed(_)
            | quinn::ConnectionError::Reset
            | quinn::ConnectionError::TimedOut
    )
}

/// QUIC transport parameters matching the quiche backend.
fn transport_configuration() -> TransportConfig {
    let mut configuration = TransportConfig::default();
    configuration.max_idle_timeout(Some(
        IdleTimeout::try_from(MAXIMUM_IDLE_TIMEOUT).expect("idle timeout fits"),
    ));
    configuration.keep_alive_interval(Some(KEEPALIVE_INTERVAL));
    configuration.initial_mtu(MAXIMUM_DATAGRAM_SIZE);
    // quinn's windows do not grow with use, so start at the sizes quic-go
    // grows to; otherwise an upload is held to 512 KiB per round trip.
    configuration.receive_window(
        VarInt::from_u64(MAXIMUM_CONNECTION_RECEIVE_WINDOW).expect("receive window fits"),
    );
    configuration.stream_receive_window(
        VarInt::from_u64(MAXIMUM_STREAM_RECEIVE_WINDOW).expect("stream window fits"),
    );
    configuration.max_concurrent_bidi_streams(
        VarInt::from_u64(MAXIMUM_INCOMING_STREAMS).expect("stream count fits"),
    );
    configuration.max_concurrent_uni_streams(
        VarInt::from_u64(MAXIMUM_INCOMING_UNIDIRECTIONAL_STREAMS).expect("stream count fits"),
    );
    configuration
}

/// Builds a quinn client configuration using the shared rustls trust store
/// (optional system CA PEM bundle, bundled Cloudflare origin roots, bundled
/// `webpki-roots`, and any extra CA).
fn client_configuration(
    load_system_roots: bool,
    ca_certificate_pem: Option<&[u8]>,
) -> Result<quinn::ClientConfig> {
    let mut tls = tls::tls_client_configuration(load_system_roots, ca_certificate_pem)?;
    tls.alpn_protocols = vec![EDGE_ALPN.to_vec()];
    let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls)
        .map_err(|error| Error::quic(format!("quic tls configuration failed: {error}")))?;
    let configuration = quinn::ClientConfig::new(Arc::new(crypto));
    Ok(configuration)
}

/// A bidirectional handle to a single QUIC stream, shareable across tasks.
#[derive(Clone)]
pub(crate) struct QuicStream {
    halves: Arc<StreamHalves>,
}

struct StreamHalves {
    send: Mutex<Option<quinn::SendStream>>,
    receive: Mutex<Option<quinn::RecvStream>>,
    finished: AtomicBool,
}

impl Drop for StreamHalves {
    fn drop(&mut self) {
        // quinn finishes a send stream on drop, which would pass a response
        // cut short (an aborted or panicked task) off as complete; reset it
        // unless it was finished on purpose.
        if !*self.finished.get_mut()
            && let Some(send) = self
                .send
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner)
                .as_mut()
        {
            let _ = send.reset(VarInt::from_u32(0));
        }
    }
}

impl QuicStream {
    fn new(send: Option<quinn::SendStream>, receive: Option<quinn::RecvStream>) -> Self {
        Self {
            halves: Arc::new(StreamHalves {
                send: Mutex::new(send),
                receive: Mutex::new(receive),
                finished: AtomicBool::new(false),
            }),
        }
    }

    /// The QUIC stream identifier, for diagnostics.
    pub(crate) fn id(&self) -> u64 {
        if let Some(identifier) = self
            .halves
            .send
            .lock()
            .unwrap()
            .as_ref()
            .map(|send| u64::from(send.id()))
        {
            return identifier;
        }
        self.halves
            .receive
            .lock()
            .unwrap()
            .as_ref()
            .map(|receive| u64::from(receive.id()))
            .unwrap_or_default()
    }

    /// Sends a FIN for the write side.
    pub(crate) fn finish(&self) {
        self.halves.finished.store(true, Ordering::Relaxed);
        if let Some(send) = self.halves.send.lock().unwrap().as_mut() {
            let _ = send.finish();
        }
    }

    /// Resets the write side (the edge sees a stream reset instead of EOF).
    pub(crate) fn cancel_write(&self) {
        if let Some(send) = self.halves.send.lock().unwrap().as_mut() {
            let _ = send.reset(VarInt::from_u32(0));
        }
    }

    /// Waits until the edge has received everything written to a finished
    /// stream, or no longer wants it.
    pub(crate) async fn delivered(&self) {
        let stopped = self
            .halves
            .send
            .lock()
            .unwrap()
            .as_ref()
            .map(|send| send.stopped());
        if let Some(stopped) = stopped {
            let _ = stopped.await;
        }
    }

    /// Stops reading, releasing the flow-control window for abandoned data.
    pub(crate) fn stop_read(&self) {
        if let Some(receive) = self.halves.receive.lock().unwrap().as_mut() {
            let _ = receive.stop(VarInt::from_u32(0));
        }
    }
}

impl AsyncRead for QuicStream {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let mut receive = self.halves.receive.lock().unwrap();
        match receive.as_mut() {
            Some(receive) => futures_io::AsyncRead::poll_read(Pin::new(receive), context, buffer),
            None => Poll::Ready(Ok(0)),
        }
    }
}

impl AsyncWrite for QuicStream {
    fn poll_write(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut send = self.halves.send.lock().unwrap();
        match send.as_mut() {
            Some(send) => futures_io::AsyncWrite::poll_write(Pin::new(send), context, buffer),
            None => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "write side is closed",
            ))),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let mut send = self.halves.send.lock().unwrap();
        match send.as_mut() {
            Some(send) => futures_io::AsyncWrite::poll_flush(Pin::new(send), context),
            None => Poll::Ready(Ok(())),
        }
    }

    fn poll_close(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.finish();
        Poll::Ready(Ok(()))
    }
}
