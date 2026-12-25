//! HTTP/2 edge header handling, mirroring cloudflared's
//! `connection/header.go` and `connection/http2.go`.
//!
//! User headers travel base64-serialized inside a single
//! `cf-cloudflared-response-headers` header so HTTP/2 header validation is
//! never applied to HTTP/1 values; `content-length` also passes through as a
//! real HTTP/2 header.

use base64::Engine as _;

use crate::origin::Response;

/// The header carrying base64-serialized origin user headers.
pub(crate) const RESPONSE_USER_HEADERS: &str = "cf-cloudflared-response-headers";
/// Response metadata header (Go canonicalizes to `Cf-Cloudflared-Response-Meta`).
pub(crate) const RESPONSE_METADATA_HEADER: &str = "cf-cloudflared-response-meta";
/// Metadata value cloudflared sets when the response comes from the origin.
const RESPONSE_METADATA_ORIGIN: &str = r#"{"src":"origin"}"#;
/// Metadata value cloudflared sets on its own error responses, so the edge
/// answers the visitor itself instead of passing the response through.
pub(crate) const RESPONSE_METADATA_CLOUDFLARED: &str = r#"{"src":"cloudflared"}"#;
/// The internal upgrade header used to classify edge-initiated streams.
pub(crate) const INTERNAL_UPGRADE_HEADER: &str = "cf-cloudflared-proxy-connection-upgrade";
pub(crate) const INTERNAL_TCP_SOURCE_HEADER: &str = "cf-cloudflared-proxy-src";
pub(crate) const WEBSOCKET_UPGRADE: &str = "websocket";
pub(crate) const CONTROL_STREAM_UPGRADE: &str = "control-stream";
pub(crate) const CONFIGURATION_UPDATE: &str = "update-configuration";

const TRACING_INTERNAL_HEADER: &str = "cf-int-cloudflared-tracing";

/// Serializes HTTP/1 headers as `[base64(name):base64(value);]`, exactly like
/// cloudflared's `SerializeHeaders`, which encodes the raw value bytes.
pub(crate) fn serialize_headers<N: AsRef<[u8]>, V: AsRef<[u8]>>(headers: &[(N, V)]) -> String {
    let encoded_length: usize = headers
        .iter()
        .map(|(name, value)| {
            base64::encoded_len(name.as_ref().len(), false).unwrap_or(0)
                + base64::encoded_len(value.as_ref().len(), false).unwrap_or(0)
                + 2
        })
        .sum();
    let mut output = String::with_capacity(encoded_length);
    for (name, value) in headers {
        if !output.is_empty() {
            output.push(';');
        }
        BASE64.encode_string(name.as_ref(), &mut output);
        output.push(':');
        BASE64.encode_string(value.as_ref(), &mut output);
    }
    output
}

/// Deserializes headers serialized by [`serialize_headers`].
#[cfg(test)]
pub(crate) fn deserialize_headers(serialized: &str) -> Vec<(String, String)> {
    let mut output = Vec::new();
    for pair in serialized.split(';') {
        if pair.is_empty() {
            continue;
        }
        let Some((name, value)) = pair.split_once(':') else {
            continue;
        };
        let Ok(name) = decode_base64(name) else {
            continue;
        };
        let Ok(value) = decode_base64(value) else {
            continue;
        };
        output.push((name, value));
    }
    output
}

const BASE64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD_NO_PAD;

#[cfg(test)]
fn decode_base64(input: &str) -> Result<String, base64::DecodeError> {
    let bytes = BASE64.decode(input)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Builds the HTTP/2 response headers for an origin [`Response`], applying
/// cloudflared's header rules (content-length passthrough, user-header
/// serialization, and response metadata).
pub(crate) fn encode_response_headers(response: &Response) -> http::HeaderMap {
    let mut headers = http::HeaderMap::new();
    let mut user_headers: Vec<(&str, &[u8])> = Vec::with_capacity(response.headers.len());
    for (name, value) in response.headers.iter() {
        // `HeaderName` is always lowercase.
        let lower = name.as_str();
        if name == http::header::CONTENT_LENGTH {
            headers.append(name.clone(), value.clone());
        }
        if lower == TRACING_INTERNAL_HEADER {
            headers.insert(TRACING_INTERNAL_HEADER, value.clone());
            continue;
        }
        if !is_control_response_header(lower) || is_websocket_client_header(lower) {
            user_headers.push((lower, value.as_bytes()));
        }
    }
    if !user_headers.is_empty() {
        headers.insert(
            RESPONSE_USER_HEADERS,
            http::HeaderValue::from_str(&serialize_headers(&user_headers)).unwrap(),
        );
    }
    headers.insert(
        RESPONSE_METADATA_HEADER,
        http::HeaderValue::from_static(RESPONSE_METADATA_ORIGIN),
    );
    headers
}

fn is_control_response_header(name: &str) -> bool {
    name.starts_with(':')
        || name.starts_with("cf-int-")
        || name.starts_with("cf-cloudflared-")
        || name.starts_with("cf-proxy-")
}

fn is_websocket_client_header(name: &str) -> bool {
    matches!(name, "sec-websocket-accept" | "connection" | "upgrade")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_serialization_round_trips() {
        let headers = vec![
            ("Content-Type".to_string(), "text/plain".to_string()),
            ("X-Custom".to_string(), "a:b;c".to_string()),
        ];
        let serialized = serialize_headers(&headers);
        let back = deserialize_headers(&serialized);
        assert_eq!(back, headers);
    }

    #[test]
    fn header_serialization_handles_empty_input() {
        assert_eq!(serialize_headers::<&str, &str>(&[]), "");
        assert!(deserialize_headers("").is_empty());
    }

    #[test]
    fn header_deserializer_skips_malformed_pairs() {
        assert_eq!(
            deserialize_headers("!!!:???"),
            Vec::<(String, String)>::new()
        );
        assert_eq!(
            deserialize_headers("no-colon-here"),
            Vec::<(String, String)>::new()
        );
        assert_eq!(
            deserialize_headers("Q29udGVudC1UeXBl:dGV4dC9wbGFpbg;!!!:???"),
            vec![("Content-Type".to_string(), "text/plain".to_string())]
        );
    }

    #[test]
    fn response_headers_apply_cloudflared_rules() {
        let mut origin_headers = http::HeaderMap::new();
        origin_headers.insert("content-length", "5".parse().unwrap());
        origin_headers.insert("content-type", "text/plain".parse().unwrap());
        origin_headers.insert("upgrade", "websocket".parse().unwrap());
        let response = Response::new(
            http::StatusCode::SWITCHING_PROTOCOLS,
            origin_headers,
            crate::origin::Body::empty(),
        );
        let headers = encode_response_headers(&response);
        assert_eq!(
            headers.get("content-length").unwrap(),
            "5",
            "content-length passes through as a real header"
        );
        assert_eq!(
            headers.get(RESPONSE_METADATA_HEADER).unwrap(),
            RESPONSE_METADATA_ORIGIN
        );
        let serialized = headers
            .get(RESPONSE_USER_HEADERS)
            .unwrap()
            .to_str()
            .unwrap();
        let user = deserialize_headers(serialized);
        assert!(user.contains(&("content-length".to_string(), "5".to_string())));
        assert!(user.contains(&("content-type".to_string(), "text/plain".to_string())));
        assert!(user.contains(&("upgrade".to_string(), "websocket".to_string())));
    }

    #[test]
    fn response_headers_keep_non_utf8_values_byte_for_byte() {
        let value = b"caf\xe9";
        let mut origin_headers = http::HeaderMap::new();
        origin_headers.insert("x-name", http::HeaderValue::from_bytes(value).unwrap());
        let response = Response::new(
            http::StatusCode::OK,
            origin_headers,
            crate::origin::Body::empty(),
        );
        let headers = encode_response_headers(&response);
        let serialized = headers
            .get(RESPONSE_USER_HEADERS)
            .unwrap()
            .to_str()
            .unwrap();
        let (_, encoded_value) = serialized.split_once(':').unwrap();
        let decoded = base64::engine::general_purpose::STANDARD_NO_PAD
            .decode(encoded_value)
            .unwrap();
        assert_eq!(decoded, value);
    }

    #[test]
    fn response_headers_preserve_tracing_header() {
        let mut origin_headers = http::HeaderMap::new();
        origin_headers.insert(
            TRACING_INTERNAL_HEADER,
            http::HeaderValue::from_static("trace-token-123"),
        );
        origin_headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("text/plain"),
        );
        let response = Response::new(
            http::StatusCode::OK,
            origin_headers,
            crate::origin::Body::empty(),
        );
        let headers = encode_response_headers(&response);
        assert_eq!(
            headers.get(TRACING_INTERNAL_HEADER).unwrap(),
            "trace-token-123"
        );
        let serialized = headers
            .get(RESPONSE_USER_HEADERS)
            .unwrap()
            .to_str()
            .unwrap();
        let user = deserialize_headers(serialized);
        assert!(
            !user
                .iter()
                .any(|(header_name, _)| header_name == TRACING_INTERNAL_HEADER)
        );
    }
}
