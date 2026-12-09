//! Trust store assembly shared by the QUIC and HTTP/2 edge transports.
//!
//! Loads the first readable system PEM bundle from the paths below, then
//! appends bundled Cloudflare origin roots and any user-supplied CA. This
//! does not query a native platform trust store. The quick-tunnel HTTPS API
//! uses bundled web PKI roots separately.

const SYSTEM_CA_PATHS: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/cert.pem",
];

/// Bundled Cloudflare origin root certificates.
pub(crate) const CLOUDFLARE_ORIGIN_CA_PEM: &[u8] = include_bytes!("quic/cloudflare_origin_ca.pem");

/// Loads the first readable system CA bundle, if one exists on disk.
pub(crate) fn system_root_pem() -> Option<Vec<u8>> {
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
