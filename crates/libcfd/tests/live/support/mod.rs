//! Shared support for the libcfd `live` integration target.

/// Minimal HTTPS client used to verify public tunnel hostnames.
pub mod http;

/// Tunnel state shared by every checkout: the cached quick tunnel, the
/// rate-limit cooldown, named-tunnel credentials, and the run lock.
pub mod state;

/// Origin handlers used by the live tests.
pub mod origins;

/// Tunnel run scaffolding: start, poll, and shut down a live tunnel.
pub mod run;

/// Minimal WebSocket client used to verify WebSocket routes.
#[cfg(quic_quinn)]
pub mod websocket;

/// Socket setup for every socket libcfd opens during a live test. Set
/// `LIBCFD_LIVE_BIND_DEVICE` to bind them to one network interface, for
/// example a VPN that can reach the edge when the default route cannot.
pub fn configure_socket() -> Option<libcfd::ConfigureSocket> {
    let device = std::env::var("LIBCFD_LIVE_BIND_DEVICE").ok()?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        tracing::info!(%device, "binding libcfd sockets to a network interface");
        Some(std::sync::Arc::new(move |socket| {
            socket2::SockRef::from(socket).bind_device(Some(device.as_bytes()))
        }))
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    panic!("LIBCFD_LIVE_BIND_DEVICE={device} is only supported on Linux")
}

/// Initializes a tracing subscriber once; safe to call from every test.
pub fn initialize_logging() {
    let level = std::env::var("RUST_LOG")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(tracing::Level::INFO);
    let _ = tracing_subscriber::fmt().with_max_level(level).try_init();
}

/// How long to keep polling a public hostname for the origin response.
pub const POLL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
/// How long to wait for a tunnel run's first edge connection.
pub const CONNECT_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
/// How long to wait for a freshly created quick tunnel's hostname to resolve.
#[cfg(feature = "quick-tunnel")]
pub const DNS_WAIT: std::time::Duration = std::time::Duration::from_secs(90);
/// How long to wait for a named tunnel's remote configuration push.
#[cfg(feature = "named-tunnel")]
pub const CONFIGURATION_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
/// How long a tunnel run may take to shut down after the shutdown signal.
pub const SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
/// How long to wait between polls.
pub const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(2);
