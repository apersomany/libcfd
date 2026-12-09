//! Edge discovery for tunnel connections.
//!
//! Mirrors cloudflared: look up the `_v2-origintunneld._tcp.argotunnel.com`
//! SRV record (region-prefixed when a region is set), resolve each target to
//! an IP, and fall back to the well-known edge hostnames when DNS fails.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use crate::error::{Error, Result};

const SRV_SERVICE: &str = "v2-origintunneld";
const SRV_PROTOCOL: &str = "tcp";
const SRV_NAME: &str = "argotunnel.com";
const FALLBACK_EDGE_PORT: u16 = 7844;
const FALLBACK_EDGES: &[&str] = &["region1.v2.argotunnel.com", "region2.v2.argotunnel.com"];

/// One resolved edge address.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EdgeAddress {
    pub address: SocketAddr,
}

/// Resolves the edge addresses for a connection, preferring the regional SRV
/// records used by cloudflared and falling back to well-known hostnames.
pub(crate) async fn discover_edges(
    region: Option<&str>,
    ip_version: Option<&str>,
) -> Result<Vec<EdgeAddress>> {
    let service = match region {
        Some(region) if !region.is_empty() => format!("{region}-{SRV_SERVICE}"),
        _ => SRV_SERVICE.to_string(),
    };
    let mut edges = Vec::new();
    match srv_lookup(&service, SRV_PROTOCOL, SRV_NAME).await {
        Ok(records) if !records.is_empty() => {
            for (host, port) in records {
                for ip in resolve_host(&host, ip_version).await {
                    let address = EdgeAddress {
                        address: SocketAddr::new(ip, port),
                    };
                    if !edges.contains(&address) {
                        edges.push(address);
                    }
                }
            }
        }
        _ => {
            tracing::debug!("SRV lookup unavailable, using fallback edge hostnames");
            for host in FALLBACK_EDGES {
                for ip in resolve_host(host, ip_version).await {
                    let address = EdgeAddress {
                        address: SocketAddr::new(ip, FALLBACK_EDGE_PORT),
                    };
                    if !edges.contains(&address) {
                        edges.push(address);
                    }
                }
            }
        }
    }
    if edges.is_empty() {
        return Err(Error::edge_discovery("no edge addresses could be resolved"));
    }
    Ok(edges)
}

async fn resolve_host(host: &str, ip_version: Option<&str>) -> Vec<IpAddr> {
    let mut resolved = Vec::new();
    if let Ok(addresses) = tokio::net::lookup_host((host, FALLBACK_EDGE_PORT)).await {
        for address in addresses {
            let ip = address.ip();
            let matches_version = match ip_version {
                Some("4") | Some("v4") => ip.is_ipv4(),
                Some("6") | Some("v6") => ip.is_ipv6(),
                _ => true,
            };
            if matches_version && !resolved.contains(&ip) {
                resolved.push(ip);
            }
        }
    }
    resolved
}

/// Returns `(hostname, port)` pairs from the SRV records.
async fn srv_lookup(service: &str, protocol: &str, name: &str) -> io::Result<Vec<(String, u16)>> {
    let resolver = resolver_address().await;
    for address in resolver {
        match query_srv(address, service, protocol, name).await {
            Ok(records) if !records.is_empty() => return Ok(records),
            Ok(_) => continue,
            Err(error) => tracing::debug!(%address, "srv query failed: {error}"),
        }
    }
    Ok(Vec::new())
}

fn parse_resolv_conf(contents: &str) -> Vec<SocketAddr> {
    let mut addresses = Vec::new();
    for line in contents.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("nameserver") {
            let host = rest.trim();
            if let Ok(ip) = host.parse::<IpAddr>() {
                addresses.push(SocketAddr::new(ip, 53));
            }
        }
    }
    addresses
}

#[cfg(any(target_os = "macos", test))]
fn parse_scutil_dns(contents: &str) -> Vec<SocketAddr> {
    let mut addresses = Vec::new();
    for line in contents.lines() {
        let line = line.trim();
        if line.starts_with("nameserver[")
            && let Some((_, address_text)) = line.split_once(':')
            && let Ok(ip) = address_text.trim().parse::<IpAddr>()
            && !addresses.contains(&SocketAddr::new(ip, 53))
        {
            addresses.push(SocketAddr::new(ip, 53));
        }
    }
    addresses
}

#[cfg(any(target_os = "windows", test))]
fn parse_netsh_dns(contents: &str) -> Vec<SocketAddr> {
    let mut addresses = Vec::new();
    for token in contents.split_whitespace() {
        if let Ok(ip) = token.parse::<IpAddr>() {
            if ip.is_unspecified() {
                continue;
            }
            // Skip Windows site-local IPv6 DNS placeholder addresses (fec0::/10).
            if let IpAddr::V6(ipv6) = ip
                && (ipv6.segments()[0] & 0xffc0) == 0xfec0
            {
                continue;
            }
            let address = SocketAddr::new(ip, 53);
            if !addresses.contains(&address) {
                addresses.push(address);
            }
        }
    }
    addresses
}

async fn resolver_address() -> Vec<SocketAddr> {
    let mut candidates = Vec::new();
    if let Ok(contents) = tokio::fs::read_to_string("/etc/resolv.conf").await {
        candidates.extend(parse_resolv_conf(&contents));
    }
    #[cfg(target_os = "macos")]
    if candidates.is_empty()
        && let Ok(Ok(output)) = tokio::task::spawn_blocking(|| {
            std::process::Command::new("scutil").arg("--dns").output()
        })
        .await
        && output.status.success()
    {
        let stdout = String::from_utf8_lossy(&output.stdout);
        candidates.extend(parse_scutil_dns(&stdout));
    }
    #[cfg(target_os = "windows")]
    if candidates.is_empty()
        && let Ok(addresses) = tokio::task::spawn_blocking(|| {
            let mut found = Vec::new();
            for family in ["ip", "ipv6"] {
                if let Ok(output) = std::process::Command::new("netsh")
                    .args(["interface", family, "show", "dnsservers"])
                    .output()
                    && output.status.success()
                {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    for address in parse_netsh_dns(&stdout) {
                        if !found.contains(&address) {
                            found.push(address);
                        }
                    }
                }
            }
            found
        })
        .await
    {
        candidates.extend(addresses);
    }
    let fallback = SocketAddr::from(([1, 1, 1, 1], 53));
    if !candidates.contains(&fallback) {
        candidates.push(fallback);
    }
    candidates
}

async fn query_srv(
    resolver: SocketAddr,
    service: &str,
    protocol: &str,
    name: &str,
) -> io::Result<Vec<(String, u16)>> {
    let mut question_name = Vec::new();
    encode_name(&mut question_name, service)?;
    encode_name(&mut question_name, protocol)?;
    encode_name(&mut question_name, name)?;
    question_name.push(0);

    let identifier: u16 = random16();
    let mut query = Vec::with_capacity(12 + question_name.len() + 4);
    query.extend_from_slice(&identifier.to_be_bytes());
    query.extend_from_slice(&[0x01, 0x00]); // RD
    query.extend_from_slice(&[0, 1]); // qdcount
    query.extend_from_slice(&[0, 0]); // ancount
    query.extend_from_slice(&[0, 0]); // nscount
    query.extend_from_slice(&[0, 0]); // arcount
    query.extend_from_slice(&question_name);
    query.extend_from_slice(&[0, 33]); // SRV
    query.extend_from_slice(&[0, 1]); // IN

    let socket = tokio::net::UdpSocket::bind(unspecified_bind_address(resolver)).await?;
    socket.connect(resolver).await?;
    socket.send(&query).await?;

    let mut buffer = vec![0u8; 4096];
    let bytes_received = tokio::time::timeout(Duration::from_secs(5), socket.recv(&mut buffer))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "dns timeout"))??;
    if bytes_received == 0 {
        return Ok(Vec::new());
    }
    parse_srv_response(&buffer[..bytes_received], identifier)
}

fn unspecified_bind_address(resolver: SocketAddr) -> SocketAddr {
    match resolver {
        SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    }
}

fn parse_srv_response(bytes: &[u8], identifier: u16) -> io::Result<Vec<(String, u16)>> {
    if bytes.len() < 12 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "short dns header",
        ));
    }
    let response_identifier = u16::from_be_bytes([bytes[0], bytes[1]]);
    if response_identifier != identifier {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "dns id mismatch",
        ));
    }
    let flags = u16::from_be_bytes([bytes[2], bytes[3]]);
    let response_code = flags & 0x000f;
    if response_code != 0 {
        return Err(io::Error::other(format!(
            "dns server returned rcode {response_code}"
        )));
    }
    if (flags & 0x0200) != 0 {
        tracing::debug!("dns srv response was truncated");
    }

    let question_count = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
    let answer_count = u16::from_be_bytes([bytes[6], bytes[7]]) as usize;
    let mut position = 12usize;
    // Skip the question section.
    for _ in 0..question_count {
        position = skip_name(bytes, position)?;
        if position + 4 > bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated dns question",
            ));
        }
        position += 4; // qtype + qclass
    }

    let mut records = Vec::new();
    for _ in 0..answer_count {
        if position >= bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated dns answer",
            ));
        }
        position = skip_name(bytes, position)?;
        if position + 10 > bytes.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "truncated rr"));
        }
        let record_type = u16::from_be_bytes([bytes[position], bytes[position + 1]]);
        let record_class = u16::from_be_bytes([bytes[position + 2], bytes[position + 3]]);
        let record_data_length =
            u16::from_be_bytes([bytes[position + 8], bytes[position + 9]]) as usize;
        position += 10;
        if position + record_data_length > bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated rdata",
            ));
        }
        let record_data = &bytes[position..position + record_data_length];
        position += record_data_length;
        if record_class != 1 {
            continue;
        }
        if record_type == 33 && record_data_length >= 6 {
            let port = u16::from_be_bytes([record_data[4], record_data[5]]);
            let mut target = String::new();
            // The target name starts at rdata offset 6; positions are message-absolute, so resolve relative to the message start.
            let mut name_position = position - record_data_length + 6;
            decode_name(bytes, &mut name_position, &mut target)?;
            records.push((target, port));
        }
    }
    Ok(records)
}

fn skip_name(bytes: &[u8], mut position: usize) -> io::Result<usize> {
    loop {
        if position >= bytes.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "name overflow"));
        }
        let length = bytes[position];
        if length == 0 {
            return Ok(position + 1);
        }
        if length & 0xc0 == 0xc0 {
            if position + 1 >= bytes.len() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "bad pointer"));
            }
            return Ok(position + 2);
        }
        if length & 0xc0 != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad label"));
        }
        position += 1 + length as usize;
    }
}

/// Decodes a (possibly compressed) name into a hostname string. `position` is a
/// message-absolute position and is advanced past the name when it is not
/// compressed.
fn decode_name(bytes: &[u8], position: &mut usize, output: &mut String) -> io::Result<()> {
    let mut cursor = *position;
    let mut jumped = false;
    let mut jumps = 0;
    loop {
        if jumps > 16 || output.len() > 255 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "compression loop or name too long",
            ));
        }
        if cursor >= bytes.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "name overflow"));
        }
        let length = bytes[cursor];
        if length == 0 {
            if !jumped {
                *position = cursor + 1;
            }
            break;
        }
        if length & 0xc0 == 0xc0 {
            if cursor + 1 >= bytes.len() {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "bad pointer"));
            }
            let target = (((length & 0x3f) as usize) << 8) | bytes[cursor + 1] as usize;
            if !jumped {
                *position = cursor + 2;
            }
            cursor = target;
            jumped = true;
            jumps += 1;
            continue;
        }
        if length & 0xc0 != 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad label"));
        }
        if cursor + 1 + length as usize > bytes.len() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "label overflow"));
        }
        let label = &bytes[cursor + 1..cursor + 1 + length as usize];
        if !output.is_empty() {
            output.push('.');
        }
        output.push_str(&String::from_utf8_lossy(label));
        cursor += 1 + length as usize;
    }
    Ok(())
}

fn encode_name(output: &mut Vec<u8>, name: &str) -> io::Result<()> {
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "bad label"));
        }
        output.push(label.len() as u8);
        output.extend_from_slice(label.as_bytes());
    }
    Ok(())
}

fn random16() -> u16 {
    let mut buffer = [0u8; 2];
    let _ = getrandom::fill(&mut buffer);
    u16::from_be_bytes(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_srv_query_name() {
        let mut output = Vec::new();
        encode_name(&mut output, "v2-origintunneld").unwrap();
        encode_name(&mut output, "tcp").unwrap();
        encode_name(&mut output, "argotunnel.com").unwrap();
        output.push(0);
        assert_eq!(
            output,
            [
                16, b'v', b'2', b'-', b'o', b'r', b'i', b'g', b'i', b'n', b't', b'u', b'n', b'n',
                b'e', b'l', b'd', 3, b't', b'c', b'p', 10, b'a', b'r', b'g', b'o', b't', b'u',
                b'n', b'n', b'e', b'l', 3, b'c', b'o', b'm', 0
            ]
        );
    }

    #[test]
    fn parses_srv_response() {
        // A hand-built response: one SRV record for region1.v2.argotunnel.com on port 7844.
        let mut bytes = vec![0x12, 0x34]; // id
        bytes.extend_from_slice(&[0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0]);
        // question: name + SRV + IN
        bytes.extend_from_slice(&[16]);
        bytes.extend_from_slice(b"v2-origintunneld");
        bytes.extend_from_slice(&[3]);
        bytes.extend_from_slice(b"tcp");
        bytes.extend_from_slice(&[10]);
        bytes.extend_from_slice(b"argotunnel");
        bytes.extend_from_slice(&[3]);
        bytes.extend_from_slice(b"com");
        bytes.extend_from_slice(&[0, 0, 33, 0, 1]);
        // answer: name pointer to question name (offset 12)
        bytes.extend_from_slice(&[0xc0, 0x0c]);
        bytes.extend_from_slice(&[0, 33, 0, 1]); // type SRV, class IN
        bytes.extend_from_slice(&[0, 0, 0, 60]); // ttl
        let mut record_data = vec![0, 0, 0, 0]; // priority, weight
        record_data.extend_from_slice(&[0x1e, 0xa4]); // port 7844
        // target: region1.v2.argotunnel.com
        record_data.extend_from_slice(&[7]);
        record_data.extend_from_slice(b"region1");
        record_data.extend_from_slice(&[2, b'v', b'2']);
        record_data.extend_from_slice(&[10]);
        record_data.extend_from_slice(b"argotunnel");
        record_data.extend_from_slice(&[3]);
        record_data.extend_from_slice(b"com");
        record_data.push(0);
        bytes.extend_from_slice(&((record_data.len() as u16).to_be_bytes()));
        bytes.extend_from_slice(&record_data);

        let records = parse_srv_response(&bytes, 0x1234).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].0, "region1.v2.argotunnel.com");
        assert_eq!(records[0].1, 7844);
    }

    #[test]
    fn rejects_truncated_dns_messages() {
        // Shorter than the 12-byte header.
        assert!(parse_srv_response(&[0x12], 0x1234).is_err());
        // Header but no question section.
        assert!(
            parse_srv_response(&[0x12, 0x34, 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0], 0x1234).is_err()
        );
    }

    #[test]
    fn rejects_wrong_dns_identifier() {
        let bytes = [0x00, 0x01, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0];
        assert!(parse_srv_response(&bytes, 0x1234).is_err());
    }

    #[test]
    fn rejects_bad_name_labels() {
        // A label with the 0x40 extension bits set is malformed.
        let bytes = [0x12, 0x34, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0, 0x40, b'x'];
        assert!(parse_srv_response(&bytes, 0x1234).is_err());
    }

    #[test]
    fn rejects_overflowing_name_length() {
        // A label length that runs past the end of the message.
        let bytes = [0x12, 0x34, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0, 0x20, b'x'];
        assert!(parse_srv_response(&bytes, 0x1234).is_err());
    }

    #[test]
    fn rejects_cyclic_dns_compression_pointers() {
        // Construct a circular compression pointer pointing back to itself (offset 12 -> offset 12)
        let bytes = [
            0x12, 0x34, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0, 0xc0,
            0x0c, // Pointer at 12 pointing to 12
        ];
        let mut position = 12;
        let mut output = String::new();
        let result = decode_name(&bytes, &mut position, &mut output);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("compression loop"));
    }

    #[test]
    fn rejects_dns_error_response_code() {
        // rcode 3 (NXDOMAIN) in flags [0x81, 0x83]
        let bytes = [0x12, 0x34, 0x81, 0x83, 0, 1, 0, 0, 0, 0, 0, 0];
        let error = parse_srv_response(&bytes, 0x1234).unwrap_err();
        assert!(error.to_string().contains("rcode 3"));
    }

    #[test]
    fn parses_platform_dns_outputs() {
        let resolv = "nameserver 10.0.0.1\nnameserver 2001:4860:4860::8888\n";
        assert_eq!(
            parse_resolv_conf(resolv),
            vec![
                "10.0.0.1:53".parse().unwrap(),
                "[2001:4860:4860::8888]:53".parse().unwrap(),
            ]
        );

        let scutil = "resolver #1\n  nameserver[0] : 192.168.1.1\n  nameserver[1] : 192.168.1.1\n";
        assert_eq!(
            parse_scutil_dns(scutil),
            vec!["192.168.1.1:53".parse().unwrap()]
        );

        let netsh = "Configuration for interface \"Ethernet\"\n    DNS servers configured through DHCP:  192.168.1.254\n                                          8.8.8.8\n    fec0:0:0:ffff::1\n";
        assert_eq!(
            parse_netsh_dns(netsh),
            vec![
                "192.168.1.254:53".parse().unwrap(),
                "8.8.8.8:53".parse().unwrap(),
            ]
        );
    }

    #[test]
    fn binds_unspecified_address_matching_resolver_family() {
        let ipv4_resolver: SocketAddr = "1.1.1.1:53".parse().unwrap();
        assert_eq!(
            unspecified_bind_address(ipv4_resolver),
            "0.0.0.0:0".parse().unwrap()
        );

        let ipv6_resolver: SocketAddr = "[2606:4700:4700::1111]:53".parse().unwrap();
        assert_eq!(
            unspecified_bind_address(ipv6_resolver),
            "[::]:0".parse().unwrap()
        );
    }

    #[test]
    fn parses_zero_question_srv_response() {
        // Header with zero questions and one SRV answer.
        let mut bytes = vec![0x12, 0x34]; // id
        bytes.extend_from_slice(&[0x81, 0x80, 0, 0, 0, 1, 0, 0, 0, 0]);
        // Answer owner name: root label (0).
        bytes.push(0);
        bytes.extend_from_slice(&[0, 33, 0, 1]); // type SRV, class IN
        bytes.extend_from_slice(&[0, 0, 0, 60]); // ttl
        let mut record_data = vec![0, 0, 0, 0]; // priority, weight
        record_data.extend_from_slice(&7844u16.to_be_bytes());
        record_data.extend_from_slice(&[7]);
        record_data.extend_from_slice(b"region1");
        record_data.extend_from_slice(&[3]);
        record_data.extend_from_slice(b"com");
        record_data.push(0);
        bytes.extend_from_slice(&(record_data.len() as u16).to_be_bytes());
        bytes.extend_from_slice(&record_data);

        let records = parse_srv_response(&bytes, 0x1234).unwrap();
        assert_eq!(records, vec![("region1.com".to_string(), 7844)]);
    }

    #[test]
    fn rejects_truncated_question_trailer() {
        // One question with a complete root name (0) followed by only 2 of the 4 trailer bytes.
        let bytes = [0x12, 0x34, 0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 33];
        let error = parse_srv_response(&bytes, 0x1234).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
