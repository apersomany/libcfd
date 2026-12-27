//! Rustls client configuration shared by the HTTP/2 and QUIC (quinn) edge
//! transports.

use crate::edge::transport::roots;
use crate::error::Result;

/// Builds a `rustls::ClientConfig` trusting the optional system CA PEM bundle (on
/// Unix-like systems), bundled Cloudflare origin roots, bundled
/// `webpki-roots`, and any extra CA.
pub(crate) fn tls_client_configuration(
    load_system_roots: bool,
    ca_certificate_pem: Option<&[u8]>,
) -> Result<rustls::ClientConfig> {
    let mut store = rustls::RootCertStore::empty();
    if let Some(system_pem) = roots::system_root_pem(load_system_roots) {
        add_pem_certificates(&mut store, &system_pem);
    }
    add_pem_certificates(&mut store, roots::CLOUDFLARE_ORIGIN_CA_PEM);
    if let Some(custom_pem) = ca_certificate_pem {
        add_pem_certificates(&mut store, custom_pem);
    }
    // Always include bundled web PKI roots so verification works on platforms without a system CA PEM bundle.
    #[cfg(any(
        feature = "quick-tunnel",
        feature = "quic-edge-quinn",
        feature = "h2-edge"
    ))]
    {
        store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    Ok(rustls::ClientConfig::builder()
        .with_root_certificates(store)
        .with_no_client_auth())
}

fn add_pem_certificates(store: &mut rustls::RootCertStore, pem: &[u8]) {
    for certificate in rustls_pki_types::pem::PemObject::pem_slice_iter(pem).flatten() {
        let _ = store.add(certificate);
    }
}
