//! Minimal HTTPS client used for the quick tunnel HTTP API.
//!
//! Hand-rolled HTTP/1.1 over tokio-rustls so the crate does not need a full
//! HTTP client stack. Only used for `POST https://<api>/tunnel`.

use std::io;
use std::sync::Arc;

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
    timeout: std::time::Duration,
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
    let port = uri.port_u16().unwrap_or(443);
    let path = if uri.path().is_empty() {
        "/"
    } else {
        uri.path()
    };
    let query = uri
        .query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default();

    let server_name = ServerName::try_from(host.to_string())
        .map_err(|error| Error::quick_tunnel_response(format!("invalid host: {error}")))?;

    let configuration = rustls::ClientConfig::builder()
        .with_root_certificates(root_store())
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(configuration));

    let mut request = format!(
        "POST {path}{query} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: 0\r\nConnection: close\r\n"
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");

    let buffer = tokio::time::timeout(timeout, async {
        let address = tokio::net::lookup_host((host, port))
            .await
            .map_err(Error::quick_tunnel_request)?
            .next()
            .ok_or_else(|| {
                Error::quick_tunnel_response(format!("could not resolve {host}:{port}"))
            })?;

        let tcp = socket::connect_tcp(address, SocketPurpose::QuickTunnelApi, configure_socket)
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

        let mut buffer = Vec::new();
        let mut limited = stream.take((MAXIMUM_RESPONSE_BYTES + 1) as u64);
        limited
            .read_to_end(&mut buffer)
            .await
            .map_err(Error::quick_tunnel_request)?;
        if buffer.len() > MAXIMUM_RESPONSE_BYTES {
            return Err(Error::quick_tunnel_response(
                "response exceeded 1 MiB limit",
            ));
        }
        Ok(buffer)
    })
    .await
    .map_err(|_| Error::quick_tunnel_api("quick tunnel api request timed out"))??;

    parse_http_response(&buffer)
}

fn root_store() -> rustls::RootCertStore {
    let mut store = rustls::RootCertStore::empty();
    store
        .roots
        .extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    store
}

/// Parses a minimal HTTP/1.1 response into its status code and decoded body.
fn parse_http_response(bytes: &[u8]) -> Result<(u16, Vec<u8>)> {
    let header_end = bytes
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| Error::quick_tunnel_response("missing response headers"))?;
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
        decode_chunked(raw_body)?
    } else if let Some(length) = content_length {
        if raw_body.len() < length {
            return Err(Error::quick_tunnel_response("truncated response body"));
        }
        raw_body[..length].to_vec()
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
    use super::parse_http_response;

    #[test]
    fn http_response_parses_content_length_body() {
        let bytes =
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 5\r\n\r\nhello";
        let (status, body) = parse_http_response(bytes).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"hello");
    }

    #[test]
    fn http_response_parses_eof_delimited_body() {
        let bytes = b"HTTP/1.1 500 Internal Server Error\r\nConnection: close\r\n\r\nboom";
        let (status, body) = parse_http_response(bytes).unwrap();
        assert_eq!(status, 500);
        assert_eq!(body, b"boom");
    }

    #[test]
    fn http_response_decodes_chunked_body_and_rejects_malformed_chunks() {
        let bytes = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6;ext=1\r\n world\r\n0\r\n\r\n";
        let (status, body) = parse_http_response(bytes).unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"hello world");

        assert!(
            parse_http_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhel")
                .is_err()
        );
        assert!(
            parse_http_response(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\nhello\r\n0\r\n\r\n"
            )
            .is_err()
        );
        assert!(
            parse_http_response(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhelloXX0\r\n\r\n"
            )
            .is_err()
        );
        assert!(
            parse_http_response(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n"
            )
            .is_err()
        );
    }

    #[test]
    fn http_response_rejects_truncated_content_length_body() {
        let bytes = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nshort";
        assert!(parse_http_response(bytes).is_err());
    }

    #[test]
    fn http_response_rejects_missing_header_terminator() {
        assert!(parse_http_response(b"HTTP/1.1 200 OK\r\nX: y").is_err());
        assert!(parse_http_response(b"").is_err());
    }

    #[test]
    fn http_response_rejects_malformed_status_line() {
        assert!(parse_http_response(b"garbage\r\n\r\n").is_err());
        assert!(parse_http_response(b"HTTP/1.1 OK\r\n\r\n").is_err());
    }

    #[test]
    fn http_response_rejects_non_utf8_headers() {
        assert!(parse_http_response(b"HTTP/1.1 200 OK\r\nX: \xff\xfe\r\n\r\n").is_err());
    }
}
