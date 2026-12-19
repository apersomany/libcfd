//! Configuring the sockets libcfd opens.
//!
//! Set `configure_socket` on [`EdgeOptions`](crate::EdgeOptions),
//! [`RunOptions`](crate::RunOptions) or
//! [`QuickTunnelOptions`](crate::QuickTunnelOptions) to adjust each socket
//! before it binds or connects: bind it to a network interface, set a
//! firewall mark, change buffer sizes, and so on. The callback gets a
//! [`NewSocket`], which borrows the operating-system socket, so any socket
//! library works with it. With `socket2`:
//!
//! ```no_run
//! # #[cfg(target_os = "linux")]
//! # fn example() {
//! use std::sync::Arc;
//!
//! let configure_socket: libcfd::ConfigureSocket = Arc::new(|socket| {
//!     socket2::SockRef::from(socket).bind_device(Some(b"wg0"))
//! });
//! # }
//! ```
//!
//! Host names are still resolved by the system resolver, which the callback
//! does not reach.
//!
//! HTTP/2 edge connections have TCP keep-alive turned on before the callback
//! runs, so a dead network path ends the connection and libcfd reconnects.
//! TCP sockets also have Nagle's algorithm turned off (`TCP_NODELAY`), and
//! QUIC edge sockets ask for 7 MiB receive and send buffers, as cloudflared's
//! do. The callback can change or turn off those settings.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use socket2::{Domain, Protocol, Socket, Type};

/// Called with every socket libcfd opens, before the socket binds or
/// connects. Returning an error abandons that socket, and the operation that
/// needed it fails with the error.
pub type ConfigureSocket = Arc<dyn Fn(&NewSocket<'_>) -> io::Result<()> + Send + Sync>;

/// The transport protocol of a [`NewSocket`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketKind {
    /// A TCP stream.
    Tcp,
    /// A UDP socket.
    Udp,
}

/// What libcfd opens a socket for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SocketPurpose {
    /// A connection to the edge: QUIC over UDP or HTTP/2 over TCP.
    Edge,
    /// The DNS query that looks up edge addresses.
    EdgeDiscovery,
    /// A request to the quick tunnel API.
    QuickTunnelApi,
}

/// A socket libcfd has just created and not yet bound or connected.
///
/// Implements `AsFd` on Unix and `AsSocket` on Windows, so socket libraries
/// can borrow it.
#[derive(Debug)]
pub struct NewSocket<'a> {
    socket: &'a Socket,
    kind: SocketKind,
    purpose: SocketPurpose,
    peer: SocketAddr,
}

impl NewSocket<'_> {
    /// Whether this is a TCP or UDP socket.
    pub fn kind(&self) -> SocketKind {
        self.kind
    }

    /// What libcfd will use the socket for.
    pub fn purpose(&self) -> SocketPurpose {
        self.purpose
    }

    /// The address the socket will connect or send to.
    pub fn peer(&self) -> SocketAddr {
        self.peer
    }
}

#[cfg(unix)]
impl std::os::fd::AsFd for NewSocket<'_> {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.socket.as_fd()
    }
}

#[cfg(windows)]
impl std::os::windows::io::AsSocket for NewSocket<'_> {
    fn as_socket(&self) -> std::os::windows::io::BorrowedSocket<'_> {
        self.socket.as_socket()
    }
}

/// Idle time before the first keep-alive probe on an HTTP/2 edge connection,
/// and the time between probes. These are the defaults of Go's dialer, which
/// cloudflared uses for its HTTP/2 edge connections.
#[cfg(feature = "h2-edge")]
const EDGE_KEEPALIVE: std::time::Duration = std::time::Duration::from_secs(15);

#[cfg(feature = "h2-edge")]
fn edge_keepalive() -> socket2::TcpKeepalive {
    let keepalive = socket2::TcpKeepalive::new().with_time(EDGE_KEEPALIVE);
    #[cfg(any(
        target_os = "android",
        target_os = "freebsd",
        target_os = "ios",
        target_os = "linux",
        target_os = "macos",
        target_os = "netbsd",
        target_os = "windows",
    ))]
    let keepalive = keepalive.with_interval(EDGE_KEEPALIVE);
    keepalive
}

/// Creates a socket for `peer`, applies libcfd's defaults, lets `configure`
/// adjust it, and returns it in non-blocking mode.
/// The UDP receive and send buffer sizes requested for QUIC edge sockets.
const EDGE_UDP_BUFFER_SIZE: usize = 7 * 1024 * 1024;

fn create(
    kind: SocketKind,
    purpose: SocketPurpose,
    peer: SocketAddr,
    configure: Option<&ConfigureSocket>,
) -> io::Result<Socket> {
    let (socket_type, protocol) = match kind {
        SocketKind::Tcp => (Type::STREAM, Protocol::TCP),
        SocketKind::Udp => (Type::DGRAM, Protocol::UDP),
    };
    let socket = Socket::new(Domain::for_address(peer), socket_type, Some(protocol))?;
    // Go turns off Nagle's algorithm on every TCP connection, so cloudflared
    // sends small HTTP/2 frames at once instead of waiting for an ACK.
    if kind == SocketKind::Tcp {
        socket.set_tcp_nodelay(true)?;
    }
    // Without keep-alive an idle HTTP/2 connection never notices a dead path,
    // because libcfd only writes when the edge sends a request.
    #[cfg(feature = "h2-edge")]
    if kind == SocketKind::Tcp && purpose == SocketPurpose::Edge {
        socket.set_tcp_keepalive(&edge_keepalive())?;
    }
    // quic-go, which cloudflared uses, asks for 7 MiB UDP buffers so bursts
    // of packets are not dropped before they are read. The system may grant
    // less (Linux caps it at net.core.rmem_max and wmem_max); that is fine.
    if kind == SocketKind::Udp && purpose == SocketPurpose::Edge {
        let _ = socket.set_recv_buffer_size(EDGE_UDP_BUFFER_SIZE);
        let _ = socket.set_send_buffer_size(EDGE_UDP_BUFFER_SIZE);
    }
    if let Some(configure) = configure {
        configure(&NewSocket {
            socket: &socket,
            kind,
            purpose,
            peer,
        })?;
    }
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// Opens a TCP connection to `peer`.
#[cfg(any(feature = "h2-edge", feature = "quick-tunnel"))]
pub(crate) async fn connect_tcp(
    peer: SocketAddr,
    purpose: SocketPurpose,
    configure: Option<&ConfigureSocket>,
) -> io::Result<tokio::net::TcpStream> {
    let socket = create(SocketKind::Tcp, purpose, peer, configure)?;
    tokio::net::TcpSocket::from_std_stream(socket.into())
        .connect(peer)
        .await
}

/// Opens a UDP socket bound to an ephemeral port in `peer`'s address family.
/// If `configure` already bound it, that binding is kept.
#[cfg(edge_connection)]
pub(crate) fn bind_udp(
    peer: SocketAddr,
    purpose: SocketPurpose,
    configure: Option<&ConfigureSocket>,
) -> io::Result<std::net::UdpSocket> {
    let socket = create(SocketKind::Udp, purpose, peer, configure)?;
    let bound = socket
        .local_addr()
        .ok()
        .and_then(|local| local.as_socket())
        .is_some_and(|local| local.port() != 0);
    if !bound {
        let unspecified: SocketAddr = match peer {
            SocketAddr::V4(_) => (std::net::Ipv4Addr::UNSPECIFIED, 0).into(),
            SocketAddr::V6(_) => (std::net::Ipv6Addr::UNSPECIFIED, 0).into(),
        };
        socket.bind(&unspecified.into())?;
    }
    Ok(socket.into())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    fn recording(
        calls: Arc<Mutex<Vec<(SocketKind, SocketPurpose, SocketAddr)>>>,
    ) -> ConfigureSocket {
        Arc::new(move |socket| {
            let unconnected = socket2::SockRef::from(socket).peer_addr().is_err();
            assert!(unconnected, "the callback must run before connecting");
            calls
                .lock()
                .unwrap()
                .push((socket.kind(), socket.purpose(), socket.peer()));
            Ok(())
        })
    }

    #[cfg(any(feature = "h2-edge", feature = "quick-tunnel"))]
    #[tokio::test]
    async fn tcp_socket_is_configured_before_connecting() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = listener.local_addr().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let configure = recording(calls.clone());

        let stream = connect_tcp(peer, SocketPurpose::Edge, Some(&configure))
            .await
            .unwrap();

        assert_eq!(stream.peer_addr().unwrap(), peer);
        assert_eq!(
            *calls.lock().unwrap(),
            [(SocketKind::Tcp, SocketPurpose::Edge, peer)]
        );
    }

    #[cfg(feature = "h2-edge")]
    #[tokio::test]
    async fn edge_tcp_connection_uses_keepalive() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = listener.local_addr().unwrap();

        let stream = connect_tcp(peer, SocketPurpose::Edge, None).await.unwrap();

        let socket = socket2::SockRef::from(&stream);
        assert!(socket.keepalive().unwrap());
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert_eq!(socket.tcp_keepalive_time().unwrap(), EDGE_KEEPALIVE);
    }

    #[cfg(any(feature = "h2-edge", feature = "quick-tunnel"))]
    #[tokio::test]
    async fn tcp_connection_turns_off_nagle() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = listener.local_addr().unwrap();

        let stream = connect_tcp(peer, SocketPurpose::Edge, None).await.unwrap();

        assert!(stream.nodelay().unwrap());
    }

    #[cfg(feature = "h2-edge")]
    #[tokio::test]
    async fn configure_can_turn_off_edge_keepalive() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = listener.local_addr().unwrap();
        let configure: ConfigureSocket =
            Arc::new(|socket| socket2::SockRef::from(socket).set_keepalive(false));

        let stream = connect_tcp(peer, SocketPurpose::Edge, Some(&configure))
            .await
            .unwrap();

        assert!(!socket2::SockRef::from(&stream).keepalive().unwrap());
    }

    #[cfg(any(feature = "h2-edge", feature = "quick-tunnel"))]
    #[tokio::test]
    async fn tcp_configure_error_prevents_connecting() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = listener.local_addr().unwrap();
        let configure: ConfigureSocket =
            Arc::new(|_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "refused")));

        let error = connect_tcp(peer, SocketPurpose::Edge, Some(&configure))
            .await
            .unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        let accepted =
            tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept()).await;
        assert!(accepted.is_err(), "no connection should reach the peer");
    }

    #[cfg(edge_connection)]
    #[test]
    fn udp_socket_is_configured_before_binding() {
        let peer: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorder = recording(calls.clone());
        let configure: ConfigureSocket = Arc::new(move |socket| {
            let local = socket2::SockRef::from(socket).local_addr()?;
            assert_eq!(local.as_socket().map(|address| address.port()), Some(0));
            recorder(socket)
        });

        let socket = bind_udp(peer, SocketPurpose::EdgeDiscovery, Some(&configure)).unwrap();

        assert_ne!(socket.local_addr().unwrap().port(), 0);
        assert_eq!(
            *calls.lock().unwrap(),
            [(SocketKind::Udp, SocketPurpose::EdgeDiscovery, peer)]
        );
    }

    #[cfg(edge_connection)]
    #[test]
    fn udp_binding_made_by_the_callback_is_kept() {
        let peer: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let reserved = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let chosen = reserved.local_addr().unwrap();
        drop(reserved);
        let configure: ConfigureSocket =
            Arc::new(move |socket| socket2::SockRef::from(socket).bind(&chosen.into()));

        let socket = bind_udp(peer, SocketPurpose::Edge, Some(&configure)).unwrap();

        assert_eq!(socket.local_addr().unwrap(), chosen);
    }
}
