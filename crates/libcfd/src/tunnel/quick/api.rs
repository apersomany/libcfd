//! Minimal HTTPS client used for the quick tunnel HTTP API.
//!
//! Hand-rolled HTTP/1.1 over tokio-rustls so the crate does not need a full
//! HTTP client stack. Only used for `POST https://<api>/tunnel`.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use http::header::HeaderName;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::error::{Error, Result};
use crate::socket::{self, ConfigureSocket, SocketPurpose};

const MAXIMUM_RESPONSE_BYTES: usize = 1024 * 1024;

/// Sends a POST request with an empty body and returns the HTTP status code
/// and decoded response body.
pub(crate) async fn post_empty(
    url: &str,
    headers: &[(HeaderName, String)],
    timeout: Duration,
    configure_socket: Option<&ConfigureSocket>,
) -> Result<(u16, Vec<u8>)> {
    let uri = http::Uri::try_from(url)
        .map_err(|error| Error::quick_tunnel_response(format!("invalid api url: {error}")))?;
    let scheme = uri.scheme_str().unwrap_or("https");
    if scheme != "https" {
        return Err(Error::quick_tunnel_response(format!(
            "unsupported scheme {scheme}"
        )));
    }
    let host = uri
        .host()
        .ok_or_else(|| Error::quick_tunnel_response("missing host"))?;
    // An IPv6 literal is bracketed in a URL but not as an address.
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    let port = uri.port_u16().unwrap_or(443);
    let server_name = ServerName::try_from(host.to_string())
        .map_err(|error| Error::quick_tunnel_response(format!("invalid host: {error}")))?;

    let configuration = rustls::ClientConfig::builder()
        .with_root_certificates(root_store())
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(configuration));

    let request = request_head(&uri, headers);

    let deadline = tokio::time::Instant::now() + timeout;
    let response = tokio::time::timeout_at(deadline, async {
        let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
            .await
            .map_err(Error::quick_tunnel_request)?
            .collect();
        if addresses.is_empty() {
            return Err(Error::quick_tunnel_response(format!(
                "could not resolve {host}:{port}"
            )));
        }

        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let tcp = connect_any(&addresses, left, |address| {
            socket::connect_tcp(address, SocketPurpose::QuickTunnelApi, configure_socket)
        })
        .await
        .map_err(Error::quick_tunnel_request)?;

        let mut stream = connector
            .connect(server_name, tcp)
            .await
            .map_err(|error| Error::quick_tunnel_request(io::Error::other(error)))?;

        stream
            .write_all(request.as_bytes())
            .await
            .map_err(Error::quick_tunnel_request)?;
        stream.flush().await.map_err(Error::quick_tunnel_request)?;

        read_response(stream).await
    })
    .await
    .map_err(|_| {
        Error::quick_tunnel_request(io::Error::new(
            io::ErrorKind::TimedOut,
            "quick tunnel api request timed out",
        ))
    })??;

    parse_http_response(&response.bytes, response.unclean_close)
}

/// Builds the head of the bodyless POST request.
fn request_head(uri: &http::Uri, headers: &[(HeaderName, String)]) -> String {
    let path = if uri.path().is_empty() {
        "/"
    } else {
        uri.path()
    };
    let query = uri
        .query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    let host = uri.host().unwrap_or_default();
    let host = match uri.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    let mut request = format!(
        "POST {path}{query} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: 0\r\nConnection: close\r\n"
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    request
}

/// The raw bytes of a response and whether the connection ended without a
/// TLS `close_notify`.
struct RawResponse {
    bytes: Vec<u8>,
    unclean_close: bool,
}

/// Connects to the first address that accepts, in resolver order, as Go's
/// dialer does. A host with an IPv6 address but no IPv6 route still reaches
/// the API over IPv4. Each address gets an even share of the time left, so
/// one that never answers leaves time for the next.
async fn connect_any<T, C: Future<Output = io::Result<T>>>(
    addresses: &[SocketAddr],
    timeout: Duration,
    connect: impl Fn(SocketAddr) -> C,
) -> io::Result<T> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last_error = None;
    for (index, &address) in addresses.iter().enumerate() {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let untried = u32::try_from(addresses.len() - index).unwrap_or(u32::MAX);
        let result = tokio::time::timeout(left / untried, connect(address))
            .await
            .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()));
        match result {
            Ok(connected) => return Ok(connected),
            Err(error) => {
                tracing::debug!(%address, "quick tunnel API connect failed: {error}");
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("no addresses to connect to")))
}

/// Reads the response until the server closes the connection.
///
/// Many servers close without a TLS `close_notify`, which rustls reports as
/// `UnexpectedEof`. That ends the response, but the parser accepts it only
/// when explicit framing shows the response is complete.
async fn read_response<S>(stream: S) -> Result<RawResponse>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    let mut limited = stream.take((MAXIMUM_RESPONSE_BYTES + 1) as u64);
    let unclean_close = match limited.read_to_end(&mut bytes).await {
        Ok(_) => false,
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => true,
        Err(error) => return Err(Error::quick_tunnel_request(error)),
    };
    if bytes.len() > MAXIMUM_RESPONSE_BYTES {
        return Err(Error::quick_tunnel_response(
            "response exceeded 1 MiB limit",
        ));
    }
    Ok(RawResponse {
        bytes,
        unclean_close,
    })
}

fn unexpected_eof() -> Error {
    Error::quick_tunnel_request(io::Error::from(io::ErrorKind::UnexpectedEof))
}

fn root_store() -> rustls::RootCertStore {
    let mut store = rustls::RootCertStore::empty();
    store
        .roots
        .extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    store
}

/// Parses a minimal HTTP/1.1 response into its status code and decoded body.
///
/// After an unclean close only a response whose explicit framing is complete
/// is accepted; anything else may have been cut short.
fn parse_http_response(bytes: &[u8], unclean_close: bool) -> Result<(u16, Vec<u8>)> {
    let header_end = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| {
            if unclean_close {
                unexpected_eof()
            } else {
                Error::quick_tunnel_response("missing response headers")
            }
        })?;
    let head = std::str::from_utf8(&bytes[..header_end])
        .map_err(|_| Error::quick_tunnel_response("response headers not utf-8"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| Error::quick_tunnel_response("empty status line"))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| Error::quick_tunnel_response("malformed status line"))?
        .parse()
        .map_err(|_| Error::quick_tunnel_response("malformed status code"))?;

    let mut content_length = None;
    let mut chunked = false;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let trimmed_name = name.trim();
        let trimmed_value = value.trim();
        if trimmed_name.eq_ignore_ascii_case("content-length") {
            let parsed = trimmed_value
                .parse::<usize>()
                .map_err(|_| Error::quick_tunnel_response("malformed content-length"))?;
            content_length = Some(parsed);
        } else if trimmed_name.eq_ignore_ascii_case("transfer-encoding")
            && trimmed_value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
        {
            chunked = true;
        }
    }

    let raw_body = &bytes[header_end + 4..];
    let body = if chunked {
        decode_chunked(raw_body).map_err(|error| {
            if unclean_close {
                unexpected_eof()
            } else {
                error
            }
        })?
    } else if let Some(length) = content_length {
        if raw_body.len() < length {
            if unclean_close {
                return Err(unexpected_eof());
            }
            return Err(Error::quick_tunnel_response("truncated response body"));
        }
        raw_body[..length].to_vec()
    } else if unclean_close {
        return Err(unexpected_eof());
    } else {
        raw_body.to_vec()
    };
    Ok((status, body))
}

fn decode_chunked(mut remaining: &[u8]) -> Result<Vec<u8>> {
    let mut decoded = Vec::new();
    loop {
        let Some(line_end) = find_crlf(remaining) else {
            return Err(Error::quick_tunnel_response("malformed chunk header"));
        };
        let size_line = std::str::from_utf8(&remaining[..line_end])
            .map_err(|_| Error::quick_tunnel_response("chunk size is not utf-8"))?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        if size_hex.is_empty() {
            return Err(Error::quick_tunnel_response("empty chunk size"));
        }
        let chunk_size = usize::from_str_radix(size_hex, 16)
            .map_err(|_| Error::quick_tunnel_response("invalid chunk size"))?;
        remaining = &remaining[line_end + 2..];
        if chunk_size == 0 {
            loop {
                let Some(trailer_end) = find_crlf(remaining) else {
                    return Err(Error::quick_tunnel_response(
                        "unterminated chunked response",
                    ));
                };
                remaining = &remaining[trailer_end + 2..];
                if trailer_end == 0 {
                    return Ok(decoded);
                }
            }
        }
        let needed = chunk_size
            .checked_add(2)
            .ok_or_else(|| Error::quick_tunnel_response("chunk size overflow"))?;
        if remaining.len() < needed {
            return Err(Error::quick_tunnel_response("truncated chunk data"));
        }
        if &remaining[chunk_size..needed] != b"\r\n" {
            return Err(Error::quick_tunnel_response("missing chunk terminator"));
        }
        decoded.extend_from_slice(&remaining[..chunk_size]);
        remaining = &remaining[needed..];
    }
}

fn find_crlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(2).position(|window| window == b"\r\n")
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use std::time::Duration;

    use super::{connect_any, parse_http_response, post_empty, read_response, request_head};
    use crate::error::Error;
    use crate::tunnel::Error as TunnelError;

    #[tokio::test]
    async fn timeout_is_reported_as_a_failed_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        // Accept the connection and never answer the TLS handshake.
        let _server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
            drop(socket);
        });

        let error = post_empty(
            &format!("https://{address}/tunnel"),
            &[],
            Duration::from_millis(200),
            None,
        )
        .await
        .unwrap_err();

        match error {
            Error::Tunnel(TunnelError::QuickTunnelRequest(error)) => {
                assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
            }
            other => panic!("expected a timed-out request, got {other:?}"),
        }
    }

    #[test]
    fn request_host_header_names_a_non_default_port() {
        let head = |url: &str| request_head(&url.parse().unwrap(), &[]);
        assert!(
            head("https://api.example.com:8443/tunnel")
                .starts_with("POST /tunnel HTTP/1.1\r\nHost: api.example.com:8443\r\n")
        );
        assert!(
            head("https://api.example.com/tunnel")
                .starts_with("POST /tunnel HTTP/1.1\r\nHost: api.example.com\r\n")
        );
    }

    #[tokio::test]
    async fn ipv6_literal_service_url_is_connected_to() {
        // Nothing listens on the port, so the request must fail to connect.
        let error = post_empty("https://[::1]:1/tunnel", &[], Duration::from_secs(5), None)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                Error::Tunnel(TunnelError::QuickTunnelRequest(ref error))
                    if error.kind() != std::io::ErrorKind::InvalidInput
            ),
            "{error:?}"
        );
    }

    /// Yields `data`, then fails the way rustls does when the peer closes
    /// the TCP connection without a TLS `close_notify`.
    struct UncleanClose(std::io::Cursor<Vec<u8>>);

    impl tokio::io::AsyncRead for UncleanClose {
        fn poll_read(
            mut self: Pin<&mut Self>,
            context: &mut Context<'_>,
            buffer: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let before = buffer.filled().len();
            let polled = Pin::new(&mut self.0).poll_read(context, buffer);
            if buffer.filled().len() == before {
                return Poll::Ready(Err(std::io::ErrorKind::UnexpectedEof.into()));
            }
            polled
        }
    }

    #[tokio::test]
    async fn response_survives_a_close_without_close_notify() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello".to_vec();
        let bytes = read_response(UncleanClose(std::io::Cursor::new(response.clone())))
            .await
            .expect("the whole response arrived");
        assert_eq!(bytes.bytes, response);
        let (status, body) = parse_http_response(&bytes.bytes, bytes.unclean_close).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"hello");
    }

    #[tokio::test]
    async fn response_cut_short_by_an_unclean_close_is_rejected() {
        let response = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello".to_vec();
        let bytes = read_response(UncleanClose(std::io::Cursor::new(response)))
            .await
            .unwrap();
        assert!(parse_http_response(&bytes.bytes, bytes.unclean_close).is_err());
    }

    async fn assert_unclean_close_is_unexpected_eof(response: &[u8]) {
        let bytes = read_response(UncleanClose(std::io::Cursor::new(response.to_vec())))
            .await
            .unwrap();
        match parse_http_response(&bytes.bytes, bytes.unclean_close) {
            Err(Error::Tunnel(TunnelError::QuickTunnelRequest(error))) => {
                assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
            }
            other => panic!("expected an unexpected end of file, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn eof_delimited_body_ended_by_an_unclean_close_is_rejected() {
        assert_unclean_close_is_unexpected_eof(b"HTTP/1.1 500 Internal Server Error\r\n\r\nbo")
            .await;
    }

    #[tokio::test]
    async fn headers_cut_short_by_an_unclean_close_are_rejected() {
        assert_unclean_close_is_unexpected_eof(b"").await;
        assert_unclean_close_is_unexpected_eof(b"HTTP/1.1 200 OK\r\nContent-Le").await;
    }

    /// As on a network whose IPv6 route silently drops packets.
    #[tokio::test]
    async fn an_address_that_never_answers_leaves_time_for_the_next() {
        let silent = "[2001:db8::1]:443".parse().unwrap();
        let answering = "192.0.2.1:443".parse().unwrap();
        let connect = |address| async move {
            if address == silent {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(address)
        };
        let addresses = [silent, answering];
        let connected = connect_any(&addresses, Duration::from_millis(200), connect);
        let connected = tokio::time::timeout(Duration::from_secs(5), connected)
            .await
            .expect("the silent address used up all the time");
        assert_eq!(connected.unwrap(), answering);
    }

    #[tokio::test]
    async fn connect_falls_back_to_the_next_resolved_address() {
        let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let unreachable = closed.local_addr().unwrap();
        drop(closed);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let reachable = listener.local_addr().unwrap();

        let stream = connect_any(
            &[unreachable, reachable],
            Duration::from_secs(10),
            tokio::net::TcpStream::connect,
        )
        .await
        .expect("the second address accepts");

        assert_eq!(stream.peer_addr().unwrap(), reachable);
    }

    #[test]
    fn http_response_parses_content_length_body() {
        let bytes =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 5\r\n\r\nhello";
        let (status, body) = parse_http_response(bytes, false).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"hello");
    }

    #[test]
    fn http_response_parses_eof_delimited_body() {
        let bytes = b"HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\n\r\nboom";
        let (status, body) = parse_http_response(bytes, false).unwrap();
        assert_eq!(status, 500);
        assert_eq!(body, b"boom");
    }

    #[test]
    fn http_response_decodes_chunked_body_and_rejects_malformed_chunks() {
        let bytes = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\n\r\n";
        let (status, body) = parse_http_response(bytes, false).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"hello world");

        assert!(
            parse_http_response(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel",
                false
            )
            .is_err()
        );
        assert!(
            parse_http_response(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nhello\r\n0\r\n\r\n",
                false
            )
            .is_err()
        );
        assert!(
            parse_http_response(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhelloXX0\r\n\r\n",
                false
            )
            .is_err()
        );
        assert!(
            parse_http_response(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n",
                false
            )
            .is_err()
        );
    }

    #[test]
    fn http_response_rejects_truncated_content_length_body() {
        let bytes = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort";
        assert!(parse_http_response(bytes, false).is_err());
    }

    #[test]
    fn http_response_rejects_missing_header_terminator() {
        assert!(parse_http_response(b"HTTP/1.1 200 OK\r\nX: y", false).is_err());
        assert!(parse_http_response(b"", false).is_err());
    }

    #[test]
    fn http_response_rejects_malformed_status_line() {
        assert!(parse_http_response(b"garbage\r\n\r\n", false).is_err());
        assert!(parse_http_response(b"HTTP/1.1 OK\r\n\r\n", false).is_err());
    }

    #[test]
    fn http_response_rejects_non_utf8_headers() {
        assert!(parse_http_response(b"HTTP/1.1 200 OK\r\nX: \xff\xfe\r\n\r\n", false).is_err());
    }
}
