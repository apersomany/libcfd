//! External-consumer tests for the public API.
//!
//! These run offline with plain `cargo test`: no network access, no
//! credentials, no ignored tests.

#[cfg(feature = "named-tunnel")]
struct TempFile(std::path::PathBuf);

#[cfg(feature = "named-tunnel")]
impl TempFile {
    fn unique(prefix: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        Self(std::env::temp_dir().join(format!("libcfd-{prefix}-{pid}-{sequence}.json")))
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

#[cfg(feature = "named-tunnel")]
impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(feature = "quick-tunnel")]
fn sample_quick_tunnel() -> libcfd::QuickTunnel {
    libcfd::QuickTunnel {
        tunnel_identifier: "6ea05ba1-9e0e-4f0d-9e9e-3d0f0f0f0f0f".into(),
        name: String::new(),
        hostname: "example.trycloudflare.com".into(),
        account_tag: "tag".into(),
        tunnel_secret: vec![1, 2, 3],
    }
}

#[cfg(all(feature = "quick-tunnel", edge_connection))]
fn send_check_tunnel() -> libcfd::Tunnel {
    libcfd::Tunnel::quick(sample_quick_tunnel())
}

#[cfg(all(
    feature = "named-tunnel",
    not(feature = "quick-tunnel"),
    edge_connection
))]
fn send_check_tunnel() -> libcfd::Tunnel {
    libcfd::Tunnel::named(libcfd::NamedTunnel {
        account_tag: "tag".into(),
        tunnel_secret: vec![1, 2, 3],
        tunnel_identifier: "6ea05ba1-9e0e-4f0d-9e9e-3d0f0f0f0f0f".into(),
        endpoint: None,
    })
}

#[cfg(any(edge_connection, feature = "quick-tunnel"))]
#[test]
fn public_futures_are_send() {
    fn assert_send<T: Send>(_value: T) {}

    #[cfg(feature = "quick-tunnel")]
    {
        let options = libcfd::QuickTunnelOptions::default();
        assert_send(libcfd::create_quick_tunnel(&options));
    }
    #[cfg(all(feature = "quick-tunnel", quic_any))]
    {
        let origin = |_request: libcfd::Request, respond: libcfd::HttpResponder| {
            respond.send(libcfd::Response::new(
                http::StatusCode::OK,
                http::HeaderMap::new(),
                libcfd::Body::empty(),
            ));
        };
        let shutdown = async {};
        let options = libcfd::RunOptions::default();
        assert_send(libcfd::run_quick_tunnel(
            sample_quick_tunnel(),
            origin,
            shutdown,
            &options,
        ));
    }
    #[cfg(edge_connection)]
    {
        let origin = libcfd::Origin::http(
            |_request: libcfd::Request, respond: libcfd::HttpResponder| {
                respond.send(libcfd::Response::new(
                    http::StatusCode::OK,
                    http::HeaderMap::new(),
                    libcfd::Body::empty(),
                ));
            },
        );
        let shutdown = async {};
        let connector = libcfd::EdgeConnector::new(libcfd::EdgeOptions::default());
        assert_send(connector.run(send_check_tunnel(), origin, shutdown));
    }
}

#[test]
fn public_error_types_are_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<libcfd::Error>();
    assert_send_sync::<libcfd_rpc::RpcError>();
    assert_send_sync::<libcfd_rpc::tunnel::RegistrationFailure>();
}

#[test]
fn websocket_accept_matches_rfc6455_vector() {
    // RFC 6455 Section 1.3 example key and expected Sec-WebSocket-Accept value.
    assert_eq!(
        libcfd::websocket_accept("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );
}

#[cfg(feature = "quick-tunnel")]
#[test]
fn quick_tunnel_deserializes_like_cloudflared_state() {
    let json = r#"{"tunnel_id":"6ea05ba1-9e0e-4f0d-9e9e-3d0f0f0f0f0f","name":"","hostname":"x.trycloudflare.com","account_tag":"a","secret":"c2VjcmV0"}"#;
    let tunnel: libcfd::QuickTunnel = serde_json::from_str(json).unwrap();
    assert_eq!(tunnel.url(), "https://x.trycloudflare.com");
    assert_eq!(tunnel.tunnel_identifier_bytes().unwrap().len(), 16);

    let json = r#"{"type":"quick","tunnel_id":"6ea05ba1-9e0e-4f0d-9e9e-3d0f0f0f0f0f","name":"","hostname":"x.trycloudflare.com","account_tag":"a","secret":"c2VjcmV0"}"#;
    let tunnel: libcfd::Tunnel = serde_json::from_str(json).unwrap();
    assert_eq!(tunnel.hostname(), Some("x.trycloudflare.com"));
    assert_eq!(tunnel.account_tag(), "a");
}

#[cfg(feature = "named-tunnel")]
#[test]
fn named_tunnel_token_matches_credentials_file_round_trip() {
    use base64::Engine as _;
    let payload =
        br#"{"a":"abc123","s":"dG9wLXNlY3JldA==","t":"550e8400-e29b-41d4-a716-446655440000"}"#;
    let token = base64::engine::general_purpose::STANDARD.encode(payload);
    let tunnel = libcfd::NamedTunnel::from_token(&token).unwrap();
    assert_eq!(tunnel.account_tag, "abc123");
    assert_eq!(tunnel.tunnel_secret, b"top-secret");
    assert_eq!(tunnel.endpoint, None);

    let file = TempFile::unique("public-api-named-credentials");
    std::fs::write(file.path(), serde_json::to_vec(&tunnel).unwrap()).unwrap();
    let reloaded = libcfd::NamedTunnel::from_credentials_file(file.path()).unwrap();
    assert_eq!(reloaded.tunnel_identifier, tunnel.tunnel_identifier);
    assert_eq!(reloaded.account_tag, tunnel.account_tag);
    assert_eq!(reloaded.tunnel_secret, tunnel.tunnel_secret);
}

#[cfg(edge_connection)]
#[test]
fn default_configuration_json_is_valid_ingress() {
    let value: serde_json::Value =
        serde_json::from_str(libcfd::default_configuration_json()).unwrap();
    assert!(value["ingress"].is_array());
}

#[cfg(edge_connection)]
#[test]
fn default_transport_matches_enabled_features() {
    let options = libcfd::EdgeOptions::default();
    #[cfg(all(quic_any, feature = "h2-edge"))]
    assert_eq!(options.transport, libcfd::Transport::Auto);
    #[cfg(all(quic_any, not(feature = "h2-edge")))]
    assert_eq!(options.transport, libcfd::Transport::Quic);
    #[cfg(all(not(quic_any), feature = "h2-edge"))]
    assert_eq!(options.transport, libcfd::Transport::H2);
}

#[cfg(edge_connection)]
#[test]
fn edge_options_debug_formats_callbacks() {
    use std::sync::Arc;

    let options = libcfd::EdgeOptions {
        on_connected: Some(Arc::new(|| {})),
        on_remote_configuration: Some(Arc::new(|_| {})),
        configure_socket: Some(Arc::new(|_| Ok(()))),
        ..Default::default()
    };

    let debug_output = format!("{options:?}");
    assert!(debug_output.contains("on_connected: Some(\"<callback>\")"));
    assert!(debug_output.contains("on_remote_configuration: Some(\"<callback>\")"));
    assert!(debug_output.contains("configure_socket: Some(\"<callback>\")"));
}

#[cfg(feature = "quick-tunnel")]
#[tokio::test]
async fn quick_tunnel_api_socket_goes_through_configure_socket() {
    use std::sync::{Arc, Mutex};

    use libcfd::{SocketKind, SocketPurpose};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let options = libcfd::QuickTunnelOptions {
        service_url: format!("https://{address}"),
        configure_socket: Some({
            let seen = seen.clone();
            Arc::new(move |socket| {
                seen.lock()
                    .unwrap()
                    .push((socket.kind(), socket.purpose(), socket.peer()));
                Err(std::io::Error::other("refused by configure_socket"))
            })
        }),
        ..Default::default()
    };

    let error = libcfd::create_quick_tunnel(&options).await.unwrap_err();

    assert!(
        error.to_string().contains("refused by configure_socket"),
        "{error}"
    );
    assert_eq!(
        *seen.lock().unwrap(),
        [(SocketKind::Tcp, SocketPurpose::QuickTunnelApi, address)]
    );
}

#[cfg(edge_connection)]
fn unused_origin() -> libcfd::Origin {
    libcfd::Origin::http(|_: libcfd::Request, respond: libcfd::HttpResponder| {
        respond.fail("unexpected request");
    })
}

#[cfg(edge_connection)]
#[tokio::test]
async fn empty_edge_addresses_allow_normal_shutdown_during_discovery() {
    let options = libcfd::EdgeOptions::default();
    assert!(options.edge_addresses.is_empty());
    libcfd::EdgeConnector::new(options)
        .run(send_check_tunnel(), unused_origin(), std::future::ready(()))
        .await
        .unwrap();
}

#[cfg(edge_connection)]
#[tokio::test]
async fn explicit_edges_with_no_matching_ip_family_fail_without_retries() {
    let connector = libcfd::EdgeConnector::new(libcfd::EdgeOptions {
        edge_addresses: vec!["[::1]:7844".parse().unwrap()],
        edge_ip_version: Some("4".into()),
        ..Default::default()
    });
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        connector.run(send_check_tunnel(), unused_origin(), std::future::pending()),
    )
    .await
    .expect("invalid addresses should fail without retries");
    assert!(matches!(
        result,
        Err(libcfd::Error::Edge(libcfd::edge::Error::EdgeDiscovery(_)))
    ));
}

#[cfg(edge_connection)]
#[tokio::test]
async fn explicit_edges_conflict_with_region() {
    let connector = libcfd::EdgeConnector::new(libcfd::EdgeOptions {
        edge_addresses: vec!["127.0.0.1:7844".parse().unwrap()],
        region: Some("us".into()),
        configure_socket: Some(std::sync::Arc::new(|_| {
            Err(std::io::Error::other("refuse connection"))
        })),
        ..Default::default()
    });
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        connector.run(send_check_tunnel(), unused_origin(), std::future::pending()),
    )
    .await
    .expect("conflicting options should fail without retries");
    assert!(matches!(
        result,
        Err(libcfd::Error::Edge(libcfd::edge::Error::EdgeDiscovery(_)))
    ));
}

#[cfg(edge_connection)]
#[tokio::test]
async fn explicit_edges_skip_discovery_and_keep_matching_addresses_in_order() {
    use std::net::SocketAddr;
    use std::sync::Arc;

    let edges: [SocketAddr; 3] =
        ["127.0.0.2:7844", "[::1]:7844", "127.0.0.1:7844"].map(|address| address.parse().unwrap());
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let connector = libcfd::EdgeConnector::new(libcfd::EdgeOptions {
        edge_addresses: edges.to_vec(),
        edge_ip_version: Some("4".into()),
        configure_socket: Some(Arc::new(move |socket| {
            assert_eq!(socket.purpose(), libcfd::SocketPurpose::Edge);
            sender.send(socket.peer()).unwrap();
            Err(std::io::Error::other("refuse connection"))
        })),
        backoff: std::time::Duration::ZERO,
        ..Default::default()
    });
    let shutdown = async move {
        // The second pass should reuse the same list without discovery.
        for expected in [edges[0], edges[2], edges[0], edges[2]] {
            assert_eq!(receiver.recv().await, Some(expected));
        }
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        connector.run(send_check_tunnel(), unused_origin(), shutdown),
    )
    .await
    .unwrap()
    .unwrap();
}

#[cfg(edge_connection)]
fn bound_edge_options(
    transport: libcfd::Transport,
    edge: std::net::SocketAddr,
    local: std::net::SocketAddr,
) -> libcfd::EdgeOptions {
    libcfd::EdgeOptions {
        transport,
        edge_addresses: vec![edge],
        configure_socket: Some(std::sync::Arc::new(move |socket| {
            socket2::SockRef::from(socket).bind(&local.into())
        })),
        // Longer than the test may take, so only the edge's reply can end an
        // attempt in time.
        connect_timeout: std::time::Duration::from_secs(60),
        backoff: std::time::Duration::from_millis(10),
        ..Default::default()
    }
}

/// Runs a connector until the simulated `edge` has seen what it expects.
#[cfg(edge_connection)]
async fn run_until_edge_finishes(
    options: libcfd::EdgeOptions,
    edge: impl Future<Output = ()> + Send + 'static,
) {
    // quinn keeps a failed connection's socket open for about 3 seconds, and
    // the next attempt cannot bind the same port until it closes.
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        libcfd::EdgeConnector::new(options).run(send_check_tunnel(), unused_origin(), edge),
    )
    .await
    .expect("the edge should see two connection attempts")
    .unwrap();
}

#[cfg(quic_any)]
#[tokio::test]
async fn quic_edge_traffic_uses_the_address_bound_by_configure_socket() {
    let edge = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let edge_address = edge.local_addr().unwrap();
    let reserved = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let local = reserved.local_addr().unwrap();
    drop(reserved);

    let options = bound_edge_options(libcfd::Transport::Quic, edge_address, local);
    run_until_edge_finishes(options, async move {
        let mut packet = [0; 2048];
        let mut first_attempt = None;
        loop {
            let (length, source) = edge.recv_from(&mut packet).await.unwrap();
            assert_eq!(source, local);

            // A QUIC Initial starts with flags (1 byte), version (4 bytes) and
            // the length-prefixed destination and source connection IDs.
            let (destination, rest) = packet[5..length].split_at(1 + usize::from(packet[5]));
            let source_id = &rest[..1 + usize::from(rest[0])];
            // A new destination ID means a new attempt, not a retransmission.
            if first_attempt.get_or_insert_with(|| destination.to_vec()) != destination {
                break;
            }

            // Version Negotiation offering only an unknown version makes the
            // client give up, but only if the reply reaches its socket.
            let mut reply = vec![0x80, 0, 0, 0, 0];
            reply.extend_from_slice(source_id);
            reply.extend_from_slice(destination);
            reply.extend_from_slice(&[0x1a, 0x2a, 0x3a, 0x4a]);
            edge.send_to(&reply, local).await.unwrap();
        }
    })
    .await;
}

#[cfg(h2_any)]
#[tokio::test]
async fn h2_edge_traffic_uses_the_address_bound_by_configure_socket() {
    let edge = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let edge_address = edge.local_addr().unwrap();
    let reserved = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let local = reserved.local_addr().unwrap();
    drop(reserved);

    let options = bound_edge_options(libcfd::Transport::H2, edge_address, local);
    run_until_edge_finishes(options, async move {
        for _ in 0..2 {
            let (stream, source) = edge.accept().await.unwrap();
            assert_eq!(source, local);
            // Reset the connection so neither side holds the port in TIME_WAIT
            // and the client can reconnect from it at once.
            socket2::SockRef::from(&stream)
                .set_linger(Some(std::time::Duration::ZERO))
                .unwrap();
        }
    })
    .await;
}
