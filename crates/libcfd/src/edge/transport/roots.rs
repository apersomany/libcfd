//! Trust store assembly shared by the QUIC and HTTP/2 edge transports.
//!
//! By default, loads the first readable system CA PEM bundle on
//! Unix-like systems, then appends bundled Cloudflare origin roots and any
//! extra CA. Does not query a native platform trust store; the rustls-backed
//! transports and quick-tunnel creation also load bundled `webpki-roots`.

const SYSTEM_CA_PATHS: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/cert.pem",
];

/// Bundled Cloudflare origin root certificates.
pub(crate) const CLOUDFLARE_ORIGIN_CA_PEM: &[u8] = include_bytes!("quic/cloudflare_origin_ca.pem");

/// Loads the first readable system CA PEM bundle on Unix-like systems.
pub(crate) fn system_root_pem(load_system_roots: bool) -> Option<Vec<u8>> {
    if !load_system_roots {
        return None;
    }
    #[cfg(not(target_os = "windows"))]
    {
        for path in SYSTEM_CA_PATHS {
            if let Ok(bytes) = std::fs::read(path) {
                return Some(bytes);
            }
        }
        tracing::warn!("no system CA bundle found; using bundled roots only");
    }
    None
}

#[cfg(test)]
mod tests {
    use rustls_pki_types::CertificateDer;
    use rustls_pki_types::pem::PemObject as _;

    use super::CLOUDFLARE_ORIGIN_CA_PEM;

    #[test]
    fn system_ca_files_are_optional_for_edge_connections() {
        assert!(crate::edge::EdgeOptions::default().load_system_roots);
        assert!(super::system_root_pem(false).is_none());
    }

    #[test]
    fn bundled_cloudflare_roots_parse_as_pem_certificates() {
        let certificates: Vec<_> = CertificateDer::pem_slice_iter(CLOUDFLARE_ORIGIN_CA_PEM)
            .collect::<std::result::Result<_, _>>()
            .expect("bundled Cloudflare roots must be valid PEM certificates");
        assert!(!certificates.is_empty());
    }

    #[cfg(any(
        feature = "quick-tunnel",
        feature = "quic-edge-quinn",
        feature = "h2-edge"
    ))]
    #[test]
    fn bundled_web_pki_roots_leave_out_distrusted_emsign_root() {
        // RUSTSEC-2026-0381: paths through this root's distrusted
        // intermediates must not verify.
        let distrusted = b"emSign ECC Root CA - G3";
        assert!(!webpki_roots::TLS_SERVER_ROOTS.iter().any(|anchor| {
            anchor
                .subject
                .windows(distrusted.len())
                .any(|window| window == distrusted)
        }));
    }
}
