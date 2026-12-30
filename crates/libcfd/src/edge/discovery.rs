//! Edge discovery for tunnel connections.
//!
//! Mirrors cloudflared: look up the `_v2-origintunneld._tcp.argotunnel.com`
//! SRV record (region-prefixed when a region is set), resolve each target to
//! an IP, and fall back to the well-known edge hostnames when DNS fails.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use crate::error::{Error, Result};
use crate::socket::{self, ConfigureSocket, SocketPurpose};

const SRV_SERVICE: &str = "v2-origintunneld";
const SRV_PROTOCOL: &str = "tcp";
const SRV_NAME: &str = "argotunnel.com";
const FALLBACK_EDGE_PORT: u16 = 7844;
const FALLBACK_EDGES: &[&str] = &["region1.v2.argotunnel.com", "region2.v2.argotunnel.com"];

const DNS_FLAG_RECURSION_DESIRED: u16 = 0x0100;
const DNS_FLAG_TRUNCATED: u16 = 0x0200;
const DNS_RCODE_MASK: u16 = 0x000f;
const DNS_TYPE_SRV: u16 = 33;
const DNS_CLASS_IN: u16 = 1;
const DNS_QUESTION_TRAILER_BYTES: usize = 4;

/// One resolved edge address.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EdgeAddress {
    pub address: SocketAddr,
}

/// Uses pre-resolved addresses when supplied. Otherwise, prefer regional SRV
/// records used by cloudflared and falling back to well-known hostnames.
pub(crate) async fn discover_edges(
    edge_addresses: &[SocketAddr],
    region: Option<&str>,
    ip_version: Option<&str>,
    configure_socket: Option<&ConfigureSocket>,
) -> Result<Vec<EdgeAddress>> {
    if !edge_addresses.is_empty() {
        let edges: Vec<_> = edge_addresses
            .iter()
            .filter(|address| matches_version(address.ip(), ip_version))
            .map(|&address| EdgeAddress { address })
            .collect();
        if edges.is_empty() {
            return Err(Error::edge_discovery("no usable explicit edge addresses"));
        }
        return Ok(edges);
    }

    let service = match region {
        Some(region) if !region.is_empty() => format!("{region}-{SRV_SERVICE}"),
        _ => SRV_SERVICE.to_string(),
    };
    let mut edges = Vec::new();
    match srv_lookup(&service, SRV_PROTOCOL, SRV_NAME, configure_socket).await {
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
            for host in fallback_edges(region) {
                for ip in resolve_host(&host, ip_version).await {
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

fn matches_version(ip: IpAddr, ip_version: Option<&str>) -> bool {
    match ip_version {
        Some("4") | Some("v4") => ip.is_ipv4(),
        Some("6") | Some("v6") => ip.is_ipv6(),
        _ => true,
    }
}

/// The well-known edge hostnames of a region, such as
/// `us-region1.v2.argotunnel.com`.
fn fallback_edges(region: Option<&str>) -> Vec<String> {
    let region = match region {
        Some(region) if !region.is_empty() => format!("{region}-"),
        _ => String::new(),
    };
    FALLBACK_EDGES
        .iter()
        .map(|host| format!("{region}{host}"))
        .collect()
}

async fn resolve_host(host: &str, ip_version: Option<&str>) -> Vec<IpAddr> {
    let mut resolved = Vec::new();
    if let Ok(addresses) = tokio::net::lookup_host((host, FALLBACK_EDGE_PORT)).await {
        for address in addresses {
            let ip = address.ip();
            if matches_version(ip, ip_version) && !resolved.contains(&ip) {
                resolved.push(ip);
            }
        }
    }
    resolved
}

/// Returns `(hostname, port)` pairs from the SRV records.
async fn srv_lookup(
    service: &str,
    protocol: &str,
    name: &str,
    configure_socket: Option<&ConfigureSocket>,
) -> io::Result<Vec<(String, u16)>> {
    let resolver = resolver_address().await;
    for address in resolver {
        match query_srv(address, service, protocol, name, configure_socket).await {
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
            // Like the C library, take only the address: it ends at
            // whitespace or at a `#` or `;` comment.
            let host = rest
                .trim_start()
                .split(|character: char| {
                    character.is_whitespace() || character == '#' || character == ';'
                })
                .next()
                .unwrap_or("");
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

/// A `netsh` command that opens no console window. Without the flag, a GUI
/// application that has no console flashes a new console window each time
/// discovery runs.
#[cfg(target_os = "windows")]
fn netsh_command() -> std::process::Command {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = std::process::Command::new("netsh");
    command.creation_flags(CREATE_NO_WINDOW);
    command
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
                if let Ok(output) = netsh_command()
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
    configure_socket: Option<&ConfigureSocket>,
) -> io::Result<Vec<(String, u16)>> {
    let mut question_name = Vec::new();
    // SRV service and protocol labels start with an underscore (RFC 2782).
    encode_name(&mut question_name, &format!("_{service}"))?;
    encode_name(&mut question_name, &format!("_{protocol}"))?;
    encode_name(&mut question_name, name)?;
    question_name.push(0);

    let identifier: u16 = random16();
    let mut query = Vec::with_capacity(12 + question_name.len() + 4);
    query.extend_from_slice(&identifier.to_be_bytes());
    query.extend_from_slice(&DNS_FLAG_RECURSION_DESIRED.to_be_bytes());
    query.extend_from_slice(&1u16.to_be_bytes());
    query.extend_from_slice(&0u16.to_be_bytes());
    query.extend_from_slice(&0u16.to_be_bytes());
    query.extend_from_slice(&0u16.to_be_bytes());
    query.extend_from_slice(&question_name);
    query.extend_from_slice(&DNS_TYPE_SRV.to_be_bytes());
    query.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());

    let socket = tokio::net::UdpSocket::from_std(socket::bind_udp(
        resolver,
        SocketPurpose::EdgeDiscovery,
        configure_socket,
    )?)?;
    socket.connect(resolver).await?;
    socket.send(&query).await?;

    let mut buffer = vec![0u8; 4096];
    tokio::time::timeout(Duration::from_secs(5), async {
        for _ in 0..=MAXIMUM_IGNORED_DNS_REPLIES {
            let bytes_received = socket.recv(&mut buffer).await?;
            if bytes_received == 0 {
                return Ok(Vec::new());
            }
            let response = &buffer[..bytes_received];
            // A reply with another ID answers some other query, such as a late
            // reply to an earlier one, so keep waiting for this query's reply.
            if response.len() >= 2 && u16::from_be_bytes([response[0], response[1]]) != identifier {
                tracing::debug!(%resolver, "ignoring dns reply with another id");
                continue;
            }
            return parse_srv_response(response, identifier);
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "too many dns replies with another id",
        ))
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "dns timeout"))?
}

/// Replies with another ID tolerated before a query fails, so a flood cannot
/// keep the lookup spinning until its timeout.
const MAXIMUM_IGNORED_DNS_REPLIES: usize = 64;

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
    let response_code = flags & DNS_RCODE_MASK;
    if response_code != 0 {
        return Err(io::Error::other(format!(
            "dns server returned rcode {response_code}"
        )));
    }
    if (flags & DNS_FLAG_TRUNCATED) != 0 {
        tracing::debug!("dns srv response was truncated");
    }

    let question_count = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
    let answer_count = u16::from_be_bytes([bytes[6], bytes[7]]) as usize;
    let mut position = 12usize;
    for _ in 0..question_count {
        position = skip_name(bytes, position)?;
        if position + DNS_QUESTION_TRAILER_BYTES > bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated dns question",
            ));
        }
        position += DNS_QUESTION_TRAILER_BYTES;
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
        if record_class != DNS_CLASS_IN {
            continue;
        }
        if record_type == DNS_TYPE_SRV && record_data_length >= 6 {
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
    fn fallback_hostnames_stay_in_the_region() {
        let global = ["region1.v2.argotunnel.com", "region2.v2.argotunnel.com"];
        assert_eq!(fallback_edges(None), global);
        assert_eq!(fallback_edges(Some("")), global);
        assert_eq!(
            fallback_edges(Some("us")),
            [
                "us-region1.v2.argotunnel.com",
                "us-region2.v2.argotunnel.com"
            ]
        );
    }

    const TEST_DNS_ID: u16 = 0x1234;
    const STANDARD_RESPONSE_FLAGS: u16 = 0x8180;
    const NXDOMAIN_RESPONSE_FLAGS: u16 = 0x8183;

    fn dns_header(id: u16, flags: u16, questions: u16, answers: u16) -> Vec<u8> {
        let mut header = Vec::with_capacity(12);
        header.extend_from_slice(&id.to_be_bytes());
        header.extend_from_slice(&flags.to_be_bytes());
        header.extend_from_slice(&questions.to_be_bytes());
        header.extend_from_slice(&answers.to_be_bytes());
        header.extend_from_slice(&0u16.to_be_bytes());
        header.extend_from_slice(&0u16.to_be_bytes());
        header
    }

    fn build_srv_response_packet(
        id: u16,
        include_question: bool,
        target: &str,
        port: u16,
    ) -> Vec<u8> {
        let mut bytes = dns_header(id, STANDARD_RESPONSE_FLAGS, u16::from(include_question), 1);
        if include_question {
            encode_name(&mut bytes, SRV_SERVICE).unwrap();
            encode_name(&mut bytes, SRV_PROTOCOL).unwrap();
            encode_name(&mut bytes, SRV_NAME).unwrap();
            bytes.push(0);
            bytes.extend_from_slice(&DNS_TYPE_SRV.to_be_bytes());
            bytes.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
            // Compression pointer to the question name at offset 12.
            bytes.extend_from_slice(&[0xc0, 0x0c]);
        } else {
            bytes.push(0);
        }

        bytes.extend_from_slice(&DNS_TYPE_SRV.to_be_bytes());
        bytes.extend_from_slice(&DNS_CLASS_IN.to_be_bytes());
        bytes.extend_from_slice(&60u32.to_be_bytes());

        let mut record_data = vec![0, 0, 0, 0];
        record_data.extend_from_slice(&port.to_be_bytes());
        encode_name(&mut record_data, target).unwrap();
        record_data.push(0);

        bytes.extend_from_slice(&(record_data.len() as u16).to_be_bytes());
        bytes.extend_from_slice(&record_data);
        bytes
    }

    #[tokio::test]
    async fn srv_query_asks_for_the_underscored_service_name() {
        let resolver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let resolver_address = resolver.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut query = vec![0u8; 512];
            let (length, client) = resolver.recv_from(&mut query).await.unwrap();
            // An empty answer ends the lookup.
            let identifier = u16::from_be_bytes([query[0], query[1]]);
            let answer = dns_header(identifier, STANDARD_RESPONSE_FLAGS, 0, 0);
            resolver.send_to(&answer, client).await.unwrap();
            query[12..length].to_vec()
        });

        query_srv(
            resolver_address,
            "us-v2-origintunneld",
            SRV_PROTOCOL,
            SRV_NAME,
            None,
        )
        .await
        .unwrap();

        let question = server.await.unwrap();
        assert_eq!(
            question.escape_ascii().to_string(),
            r"\x14_us-v2-origintunneld\x04_tcp\nargotunnel\x03com\x00\x00!\x00\x01"
        );
    }

    #[test]
    fn srv_response_parses_target_and_port() {
        let packet =
            build_srv_response_packet(TEST_DNS_ID, true, "region1.v2.argotunnel.com", 7844);
        let records = parse_srv_response(&packet, TEST_DNS_ID).unwrap();
        assert_eq!(
            records,
            vec![("region1.v2.argotunnel.com".to_string(), 7844)]
        );
    }

    #[test]
    fn srv_response_parses_zero_question_packet() {
        let packet = build_srv_response_packet(TEST_DNS_ID, false, "region1.com", 7844);
        let records = parse_srv_response(&packet, TEST_DNS_ID).unwrap();
        assert_eq!(records, vec![("region1.com".to_string(), 7844)]);
    }

    #[test]
    fn srv_response_rejects_truncated_messages() {
        assert!(parse_srv_response(&[0x12], TEST_DNS_ID).is_err());
        let header_only = dns_header(TEST_DNS_ID, STANDARD_RESPONSE_FLAGS, 1, 1);
        assert!(parse_srv_response(&header_only, TEST_DNS_ID).is_err());
    }

    #[test]
    fn srv_response_rejects_truncated_question_trailer() {
        let mut bytes = dns_header(TEST_DNS_ID, STANDARD_RESPONSE_FLAGS, 1, 0);
        bytes.extend_from_slice(&[0, 0, 33]);
        let error = parse_srv_response(&bytes, TEST_DNS_ID).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn srv_response_rejects_mismatched_identifier() {
        let bytes = dns_header(0x0001, STANDARD_RESPONSE_FLAGS, 1, 0);
        assert!(parse_srv_response(&bytes, TEST_DNS_ID).is_err());
    }

    #[test]
    fn srv_response_rejects_bad_name_labels() {
        // 0x40 uses reserved DNS label extension bits.
        let mut bytes = dns_header(TEST_DNS_ID, STANDARD_RESPONSE_FLAGS, 1, 0);
        bytes.extend_from_slice(&[0x40, b'x']);
        assert!(parse_srv_response(&bytes, TEST_DNS_ID).is_err());
    }

    #[test]
    fn srv_response_rejects_overflowing_name_length() {
        let mut bytes = dns_header(TEST_DNS_ID, STANDARD_RESPONSE_FLAGS, 1, 0);
        bytes.extend_from_slice(&[0x20, b'x']);
        assert!(parse_srv_response(&bytes, TEST_DNS_ID).is_err());
    }

    #[test]
    fn dns_name_decoder_rejects_cyclic_compression_pointers() {
        let mut bytes = dns_header(TEST_DNS_ID, STANDARD_RESPONSE_FLAGS, 1, 0);
        // Self-referential pointer at offset 12 pointing back to offset 12.
        bytes.extend_from_slice(&[0xc0, 0x0c]);
        let mut position = 12;
        let mut output = String::new();
        let error = decode_name(&bytes, &mut position, &mut output).unwrap_err();
        assert!(error.to_string().contains("compression loop"));
    }

    #[test]
    fn srv_response_rejects_error_response_code() {
        let bytes = dns_header(TEST_DNS_ID, NXDOMAIN_RESPONSE_FLAGS, 1, 0);
        let error = parse_srv_response(&bytes, TEST_DNS_ID).unwrap_err();
        assert!(error.to_string().contains("rcode 3"));
    }

    #[test]
    fn resolv_conf_parser_ignores_text_after_the_address() {
        let resolv = "nameserver 10.0.0.1 # office\nnameserver 10.0.0.2;backup\nnameserver\t10.0.0.3\textra\n";
        assert_eq!(
            parse_resolv_conf(resolv),
            vec![
                "10.0.0.1:53".parse().unwrap(),
                "10.0.0.2:53".parse().unwrap(),
                "10.0.0.3:53".parse().unwrap(),
            ]
        );
    }

    #[test]
    fn platform_dns_parsers_extract_resolver_addresses() {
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

    #[tokio::test]
    async fn srv_query_skips_a_stale_reply_and_waits_for_its_own() {
        let resolver = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let resolver_address = resolver.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let mut query = vec![0u8; 512];
            let (_, client) = resolver.recv_from(&mut query).await.unwrap();
            let identifier = u16::from_be_bytes([query[0], query[1]]);
            let stale = build_srv_response_packet(
                identifier.wrapping_add(1),
                true,
                "stale.example.com",
                7844,
            );
            resolver.send_to(&stale, client).await.unwrap();
            let answer = build_srv_response_packet(identifier, true, "region.example.com", 7844);
            resolver.send_to(&answer, client).await.unwrap();
        });

        let records = query_srv(resolver_address, SRV_SERVICE, SRV_PROTOCOL, SRV_NAME, None)
            .await
            .expect("the matching reply should be used");

        assert_eq!(records, [("region.example.com".to_string(), 7844)]);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn srv_query_socket_goes_through_configure_socket() {
        let resolver: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let configure: ConfigureSocket = {
            let seen = seen.clone();
            std::sync::Arc::new(move |socket| {
                seen.lock().unwrap().push((socket.purpose(), socket.peer()));
                Err(io::Error::other("refused"))
            })
        };

        let result = query_srv(
            resolver,
            SRV_SERVICE,
            SRV_PROTOCOL,
            SRV_NAME,
            Some(&configure),
        )
        .await;

        assert!(result.is_err());
        assert_eq!(
            *seen.lock().unwrap(),
            [(SocketPurpose::EdgeDiscovery, resolver)]
        );
    }
}
