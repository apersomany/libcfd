//! QUIC connection to the Cloudflare edge, built on quinn with the
//! pure-Rust rustls/ring crypto provider.
//!
//! quinn owns the UDP socket and driver tasks; this module adapts its
//! stream handles to the `futures_io` traits the RPC client and request
//! serving code consume. A `QuicStream` shares its `SendStream`/`RecvStream`
//! halves behind an `Arc` so multiple handles can read and write the same
//! edge stream, mirroring how the quiche backend references streams by id.

use std::future::Future;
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

    /// Resolves once the edge stops the write side (STOP_SENDING) or the
    /// stream or connection otherwise ends before the write side finishes.
    pub(crate) fn stopped(&self) -> impl Future<Output = ()> + Send + 'static {
        let stopped = self
            .halves
            .send
            .lock()
            .unwrap()
            .as_ref()
            .map(quinn::SendStream::stopped);
        async move {
            match stopped {
                // A response the edge has received whole is not a stop.
                Some(stopped) => {
                    if matches!(stopped.await, Ok(None)) {
                        std::future::pending::<()>().await;
                    }
                }
                None => std::future::pending().await,
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
    use rustls::sign::CertifiedKey;
    use rustls::{DigitallySignedStruct, SignatureScheme};

    /// Serves a fixed key with a placeholder certificate; the test client
    /// below checks neither.
    #[derive(Debug)]
    struct TestCertificate(Arc<CertifiedKey>);

    impl rustls::server::ResolvesServerCert for TestCertificate {
        fn resolve(&self, _hello: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
            Some(self.0.clone())
        }
    }

    /// Accepts the in-test server; the peer exists only inside this test.
    #[derive(Debug)]
    struct AcceptTestServer;

    impl ServerCertVerifier for AcceptTestServer {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp_response: &[u8],
            _now: UnixTime,
        ) -> std::result::Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _certificate: &CertificateDer<'_>,
            _signature: &DigitallySignedStruct,
        ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _certificate: &CertificateDer<'_>,
            _signature: &DigitallySignedStruct,
        ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            vec![SignatureScheme::ED25519]
        }
    }

    /// A connected (connector, edge) pair of quinn connections over loopback.
    async fn connected_pair() -> (QuinnConnection, QuinnConnection, Endpoint, Endpoint) {
        // PKCS#8 v1 Ed25519 key with a fixed seed.
        let mut key = vec![
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20,
        ];
        key.extend_from_slice(&[7u8; 32]);
        let signing_key =
            rustls::crypto::ring::sign::any_eddsa_type(&PrivatePkcs8KeyDer::from(key)).unwrap();
        let certified = CertifiedKey::new(vec![CertificateDer::from(vec![0u8])], signing_key);
        let mut server_tls =
            rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
                .with_no_client_auth()
                .with_cert_resolver(Arc::new(TestCertificate(Arc::new(certified))));
        server_tls.alpn_protocols = vec![EDGE_ALPN.to_vec()];
        let server_crypto = quinn::crypto::rustls::QuicServerConfig::try_from(server_tls).unwrap();
        let edge_endpoint = Endpoint::server(
            quinn::ServerConfig::with_crypto(Arc::new(server_crypto)),
            "127.0.0.1:0".parse().unwrap(),
        )
        .unwrap();

        let mut client_tls =
            rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(AcceptTestServer))
                .with_no_client_auth();
        client_tls.alpn_protocols = vec![EDGE_ALPN.to_vec()];
        let client_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(client_tls).unwrap();
        let mut connector_endpoint = Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut client_configuration = quinn::ClientConfig::new(Arc::new(client_crypto));
        client_configuration.transport_config(Arc::new(transport_configuration()));
        connector_endpoint.set_default_client_config(client_configuration);

        let connecting = connector_endpoint
            .connect(edge_endpoint.local_addr().unwrap(), "localhost")
            .unwrap();
        let (connector, edge) = tokio::join!(connecting, async {
            edge_endpoint.accept().await.unwrap().await
        });
        (
            connector.unwrap(),
            edge.unwrap(),
            connector_endpoint,
            edge_endpoint,
        )
    }

    /// A response body that never produces data, like an idle event stream.
    struct IdleBody;

    impl AsyncRead for IdleBody {
        fn poll_read(
            self: Pin<&mut Self>,
            _context: &mut Context<'_>,
            _buffer: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Pending
        }
    }

    #[tokio::test]
    async fn quinn_http_stream_ends_when_edge_stops_an_idle_response_body() {
        use crate::origin::{Body, HttpResponder, Origin, Request, Response};
        use libcfd_rpc::quic::{
            ConnectRequest, ConnectionType, DATA_STREAM_PROTOCOL_SIGNATURE, PROTOCOL_V1,
            encode_connect_request,
        };

        let (connector, edge, _connector_endpoint, _edge_endpoint) = connected_pair().await;
        let origin = Origin::http(|_: Request, respond: HttpResponder| {
            respond.send(Response::new(
                http::StatusCode::OK,
                http::HeaderMap::new(),
                Body::from_reader(IdleBody),
            ));
        });
        let serving = tokio::spawn(async move {
            let (send, receive) = connector.accept_bi().await.unwrap();
            let configuration_handler =
                crate::edge::configuration::EdgeConfigurationHandler::new(None);
            let stream = QuicStream::new(Some(send), Some(receive));
            super::super::serve::serve_stream(&origin, &configuration_handler, stream).await
        });

        let (mut send, mut receive) = edge.open_bi().await.unwrap();
        let mut request = DATA_STREAM_PROTOCOL_SIGNATURE.to_vec();
        request.extend_from_slice(PROTOCOL_V1);
        request.extend(encode_connect_request(&ConnectRequest {
            destination: "http://localhost/events".into(),
            connection_type: ConnectionType::Http,
            metadata: vec![("HttpMethod".into(), "GET".into())],
        }));
        send.write_all(&request).await.unwrap();
        send.finish().unwrap();
        // The response head reaches the edge; the body stays idle.
        let mut buffer = [0u8; 4096];
        let head = tokio::time::timeout(Duration::from_secs(2), receive.read(&mut buffer))
            .await
            .expect("the edge must receive the response head")
            .unwrap();
        assert!(head.is_some_and(|length| length > 0));

        // The visitor goes away: the edge stops the response.
        receive.stop(VarInt::from_u32(0)).unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(2), serving).await;
        assert!(
            ended.is_ok(),
            "the stream task kept waiting on the origin body after the edge stopped the stream"
        );
    }

    #[tokio::test]
    async fn quinn_http_stream_ends_when_edge_stops_it_before_the_response() {
        use crate::origin::{HttpResponder, Origin, Request};
        use libcfd_rpc::quic::{
            ConnectRequest, ConnectionType, DATA_STREAM_PROTOCOL_SIGNATURE, PROTOCOL_V1,
            encode_connect_request,
        };

        let (connector, edge, _connector_endpoint, _edge_endpoint) = connected_pair().await;
        let (kept_tx, kept) = std::sync::mpsc::channel();
        let origin = Origin::http(move |_: Request, respond: HttpResponder| {
            // A long poll: the handler holds its responder.
            kept_tx.send(respond).unwrap();
        });
        let serving = tokio::spawn(async move {
            let (send, receive) = connector.accept_bi().await.unwrap();
            let configuration_handler =
                crate::edge::configuration::EdgeConfigurationHandler::new(None);
            let stream = QuicStream::new(Some(send), Some(receive));
            super::super::serve::serve_stream(&origin, &configuration_handler, stream).await
        });

        let (mut send, mut receive) = edge.open_bi().await.unwrap();
        let mut request = DATA_STREAM_PROTOCOL_SIGNATURE.to_vec();
        request.extend_from_slice(PROTOCOL_V1);
        request.extend(encode_connect_request(&ConnectRequest {
            destination: "http://localhost/events".into(),
            connection_type: ConnectionType::Http,
            metadata: vec![("HttpMethod".into(), "GET".into())],
        }));
        send.write_all(&request).await.unwrap();
        send.finish().unwrap();
        let _responder =
            tokio::task::spawn_blocking(move || kept.recv_timeout(Duration::from_secs(2)).unwrap())
                .await
                .unwrap();

        // The visitor goes away: the edge stops the response.
        receive.stop(VarInt::from_u32(0)).unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(2), serving).await;
        assert!(
            ended.is_ok(),
            "the stream task kept waiting for the handler after the edge stopped the stream"
        );
    }
}
