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
