//! Tests of request serving on whichever backend is built, against a quinn
//! server standing in for the edge.

use std::sync::Arc;
use std::time::Duration;

use futures_util::io::AsyncReadExt;
use libcfd_rpc::quic::{
    ConnectRequest, ConnectionType, DATA_STREAM_PROTOCOL_SIGNATURE, PROTOCOL_V1,
    encode_connect_request,
};
use rustls_pki_types::pem::PemObject;

use super::QuicConnection;
use super::serve::serve_requests;
use crate::edge::configuration::EdgeConfigurationHandler;
use crate::edge::event::Event;
use crate::origin::{Body, HttpResponder, Origin, Request, Response};

/// A throwaway key and certificate for the stand-in edge, then the CA that
/// signed it. Only these tests trust them.
const TEST_EDGE_PEM: &[u8] = b"\
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgHmzND4TK1pLeZBGj
L7MEko9a8W6tT4wshP+ekpIl/PuhRANCAAQw/qOkiIVA/THeGowAJ8vw35+8s94Z
VSw5SObaNsYkFet1Wu7L7Wkw+bc9MJsdU52j4VWYvnXWcc9ME6glh53b
-----END PRIVATE KEY-----
-----BEGIN CERTIFICATE-----
MIIBpDCCAUqgAwIBAgIUSpKKs5+7ghdp1Dx3tMKRBWBvIwowCgYIKoZIzj0EAwIw
GTEXMBUGA1UEAwwObGliY2ZkIHRlc3QgQ0EwIBcNMjYxMjI1MDAyMzQ2WhgPMjEy
NjEyMDEwMDIzNDZaMBwxGjAYBgNVBAMMEXF1aWMuY2Z0dW5uZWwuY29tMFkwEwYH
KoZIzj0CAQYIKoZIzj0DAQcDQgAEMP6jpIiFQP0x3hqMACfL8N+fvLPeGVUsOUjm
2jbGJBXrdVruy+1pMPm3PTCbHVOdo+FVmL511nHPTBOoJYed26NrMGkwHAYDVR0R
BBUwE4IRcXVpYy5jZnR1bm5lbC5jb20wCQYDVR0TBAIwADAdBgNVHQ4EFgQUJOpY
qVzLuy4NBUCUliBEs/z12lYwHwYDVR0jBBgwFoAU6+9VKUS+i97PvHGcbbr/GUMd
eGkwCgYIKoZIzj0EAwIDSAAwRQIhAKt7NISiCItY1IIO5u8XeoeAt/OeQnzsoTsY
ePpCGLOFAiA4C2vMOY5kFDblE4DmWAy8y2iRdFKZN3hAtUh9IVCaNw==
-----END CERTIFICATE-----
-----BEGIN CERTIFICATE-----
MIIBiTCCAS+gAwIBAgIUTgnLTjOgcYw3fyfwBxRhDd0i+aQwCgYIKoZIzj0EAwIw
GTEXMBUGA1UEAwwObGliY2ZkIHRlc3QgQ0EwIBcNMjYxMjI1MDAyMzQ2WhgPMjEy
NjEyMDEwMDIzNDZaMBkxFzAVBgNVBAMMDmxpYmNmZCB0ZXN0IENBMFkwEwYHKoZI
zj0CAQYIKoZIzj0DAQcDQgAEvm8wDFsAFRQVPRSgpIyhGlKQVo+itVUaqUtq0Az6
2rB2iqC7CKh/ZinasgFEFlx7D45WD4rWZfpbE6J99G0Bf6NTMFEwHQYDVR0OBBYE
FOvvVSlEvovez7xxnG26/xlDHXhpMB8GA1UdIwQYMBaAFOvvVSlEvovez7xxnG26
/xlDHXhpMA8GA1UdEwEB/wQFMAMBAf8wCgYIKoZIzj0EAwIDSAAwRQIgMOWXctC/
/ITwSLIx/yQ54UygivVAZ+R8d3TOlWPOJ6kCIQCQbGy+8ShhI+MW0lLi5EOcOJ0q
jsLjhHlidRIKaD5bIQ==
-----END CERTIFICATE-----
";
const GRACE_PERIOD: Duration = Duration::from_secs(2);

/// A libcfd connection serving `origin`, seen from the edge.
struct Edge {
    connection: quinn::Connection,
    /// Asks libcfd to shut the connection down.
    stop: Arc<Event>,
    _serving: tokio::task::JoinSet<()>,
    _endpoint: quinn::Endpoint,
}

async fn serve(origin: Origin) -> Edge {
    serve_with(quinn::TransportConfig::default(), origin).await
}

async fn serve_with(transport: quinn::TransportConfig, origin: Origin) -> Edge {
    let certificates: Vec<_> = rustls_pki_types::CertificateDer::pem_slice_iter(TEST_EDGE_PEM)
        .collect::<Result<_, _>>()
        .unwrap();
    let key = rustls_pki_types::PrivateKeyDer::from_pem_slice(TEST_EDGE_PEM).unwrap();
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certificates, key)
        .unwrap();
    tls.alpn_protocols = vec![super::EDGE_ALPN.to_vec()];
    let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    server.transport_config(Arc::new(transport));
    let endpoint = quinn::Endpoint::server(server, "127.0.0.1:0".parse().unwrap()).unwrap();

    let peer = endpoint.local_addr().unwrap();
    let accepting = async { endpoint.accept().await.unwrap().await.unwrap() };
    let (connection, connector) = tokio::join!(
        accepting,
        QuicConnection::connect(peer, false, Some(TEST_EDGE_PEM), None)
    );
    let connector = Arc::new(connector.unwrap());
    let stop = Arc::new(Event::new());
    let mut serving = tokio::task::JoinSet::new();
    serving.spawn({
        let stop = stop.clone();
        async move {
            let _ = serve_requests(
                connector.clone(),
                Arc::new(origin),
                Arc::new(EdgeConfigurationHandler::new(None)),
                stop,
                GRACE_PERIOD,
            )
            .await;
            Arc::into_inner(connector)
                .expect("no request holds the connection")
                .close_and_wait(GRACE_PERIOD)
                .await;
        }
    });
    Edge {
        connection,
        stop,
        _serving: serving,
        _endpoint: endpoint,
    }
}

impl Edge {
    /// Opens a request stream and sends the request head.
    async fn request(&self) -> (quinn::SendStream, quinn::RecvStream) {
        let (mut send, receive) = self.connection.open_bi().await.unwrap();
        let mut head = DATA_STREAM_PROTOCOL_SIGNATURE.to_vec();
        head.extend_from_slice(PROTOCOL_V1);
        head.extend(encode_connect_request(&ConnectRequest {
            destination: "http://localhost/".into(),
            connection_type: ConnectionType::Http,
            metadata: vec![("HttpMethod".into(), "POST".into())],
        }));
        send.write_all(&head).await.unwrap();
        (send, receive)
    }
}

fn ok(body: Body) -> Response {
    Response::new(http::StatusCode::OK, http::HeaderMap::new(), body)
}

async fn soon<T>(what: &str, future: impl Future<Output = T>) -> T {
    match tokio::time::timeout(Duration::from_secs(10), future).await {
        Ok(output) => output,
        Err(_) => panic!("{what} took too long"),
    }
}

/// A handler may answer before it has read the whole request body, as one that
/// saves an upload in the background does. The rest of the body is still its
/// own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handler_reads_the_whole_body_after_answering() {
    const UPLOAD: usize = 1_000_000;
    let (read_tx, mut read_rx) = tokio::sync::mpsc::unbounded_channel();
    let edge = serve(Origin::http(
        move |mut request: Request, respond: HttpResponder| {
            respond.send(ok(Body::from_bytes(b"accepted".to_vec())));
            let read_tx = read_tx.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let mut body = Vec::new();
                let result = request.body.read_to_end(&mut body).await;
                read_tx.send(result.map(|_| body.len())).unwrap();
            });
        },
    ))
    .await;

    let (mut send, mut receive) = edge.request().await;
    let upload = async {
        for part in vec![7u8; UPLOAD].chunks(50_000) {
            send.write_all(part).await.unwrap();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        send.finish().unwrap();
    };
    let (response, ()) = tokio::join!(receive.read_to_end(4096), upload);
    assert!(response.unwrap().ends_with(b"accepted"));
    let read = soon("reading the body", read_rx.recv()).await.unwrap();
    assert_eq!(read.unwrap(), UPLOAD);
}

/// Shutting down right after a response ends must not cut off its last bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn response_finished_during_shutdown_arrives_whole() {
    const RESPONSE: usize = 1_000_000;
    let edge = serve(Origin::http(|_: Request, respond: HttpResponder| {
        respond.send(ok(Body::from_bytes(vec![7u8; RESPONSE])));
    }))
    .await;

    let (mut send, mut receive) = edge.request().await;
    send.finish().unwrap();
    let mut start = [0u8; 1];
    receive.read_exact(&mut start).await.unwrap();
    edge.stop.fire();
    let response = soon("the response", receive.read_to_end(2 * RESPONSE))
        .await
        .expect("the response was cut off");
    assert!(response.len() > RESPONSE);
}

/// A response larger than the edge's flow-control window goes on as soon as
/// the edge makes room, not when some timer next retries the write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn response_continues_as_soon_as_the_edge_makes_room() {
    const RESPONSE: usize = 4 * 1024 * 1024;
    let mut transport = quinn::TransportConfig::default();
    transport.stream_receive_window(quinn::VarInt::from_u32(64 * 1024));
    let edge = serve_with(
        transport,
        Origin::http(|_: Request, respond: HttpResponder| {
            respond.send(ok(Body::from_bytes(vec![7u8; RESPONSE])));
        }),
    )
    .await;

    let (mut send, mut receive) = edge.request().await;
    send.finish().unwrap();
    let started = std::time::Instant::now();
    let response = receive.read_to_end(2 * RESPONSE).await.unwrap();
    assert!(response.len() > RESPONSE);
    // The 64 windows take milliseconds here, against 50 ms each on a timer.
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(1), "took {elapsed:?}");
}
