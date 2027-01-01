//! Rustls client configuration shared by the HTTP/2 and QUIC (quinn) edge
//! transports.

use crate::edge::transport::roots;
use crate::error::{Error, Result};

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
    if let Some(custom_pem) = ca_certificate_pem
        && add_pem_certificates(&mut store, custom_pem) == 0
    {
        return Err(Error::tls(
            "ca_certificate_pem contained no valid certificates",
        ));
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
    crate::tls::client_configuration(store).map_err(|error| Error::tls(error.to_string()))
}

/// Adds every certificate in a PEM bundle that is valid as a root, and returns
/// how many were.
fn add_pem_certificates(store: &mut rustls::RootCertStore, pem: &[u8]) -> usize {
    rustls_pki_types::pem::PemObject::pem_slice_iter(pem)
        .flatten()
        .filter(|certificate: &rustls_pki_types::CertificateDer<'_>| {
            store.add(certificate.clone().into_owned()).is_ok()
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// rustls picks no provider by itself when an application enables a
    /// second one. To get that state without another crate, run this with
    /// `--features rustls/custom-provider`.
    #[test]
    fn configuration_needs_no_process_wide_provider() {
        tls_client_configuration(false, None).unwrap();
    }

    /// The quiche backend rejects such a value as well.
    #[test]
    fn custom_ca_without_a_certificate_is_an_error() {
        // A path in place of the file's contents.
        let path = b"/etc/ssl/my-ca.pem";
        assert!(tls_client_configuration(false, Some(path)).is_err());
        let roots = roots::CLOUDFLARE_ORIGIN_CA_PEM;
        assert!(tls_client_configuration(false, Some(roots)).is_ok());
    }
}
