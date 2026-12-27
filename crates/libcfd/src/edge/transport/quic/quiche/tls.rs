//! TLS configuration for the quiche QUIC edge connection.
//!
//! quiche 0.29 uses BoringSSL via `boring`. The client context verifies the
//! peer against the optional system CA PEM bundle (on Unix-like systems), the bundled
//! Cloudflare origin roots, and any extra CA in `ca_certificate_pem`; it does
//! not load bundled `webpki-roots`.

use boring::ssl::{SslContextBuilder, SslMethod, SslVerifyMode};
use boring::x509::X509;
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;

use crate::edge::transport::roots;
use crate::error::{Error, Result};

/// Builds a `quiche::Config` for a client connection to the edge.
pub(crate) fn client_configuration(
    load_system_roots: bool,
    ca_certificate_pem: Option<&[u8]>,
) -> Result<quiche::Config> {
    let mut builder = SslContextBuilder::new(SslMethod::tls_client())
        .map_err(|error| Error::tls(error.to_string()))?;
    builder.set_verify(SslVerifyMode::PEER);
    {
        let store = builder.cert_store_mut();
        if let Some(system_pem) = roots::system_root_pem(load_system_roots) {
            add_system_pem_certificates(store, &system_pem);
        }
        for certificate in X509::stack_from_pem(roots::CLOUDFLARE_ORIGIN_CA_PEM)
            .map_err(|error| Error::tls(error.to_string()))?
        {
            let _ = store.add_cert(certificate);
        }
        if let Some(custom_pem) = ca_certificate_pem {
            let certificates =
                X509::stack_from_pem(custom_pem).map_err(|error| Error::tls(error.to_string()))?;
            if certificates.is_empty() {
                return Err(Error::quic(
                    "ca_certificate_pem contained no valid certificates",
                ));
            }
            for certificate in certificates {
                store
                    .add_cert(certificate)
                    .map_err(|error| Error::tls(error.to_string()))?;
            }
        }
    }
    let mut configuration =
        quiche::Config::with_boring_ssl_ctx_builder(quiche::PROTOCOL_VERSION, builder)
            .map_err(|error| Error::quic(error.to_string()))?;
    configuration.verify_peer(true);
    Ok(configuration)
}

/// Adds every certificate in a PEM bundle, skipping blocks that do not parse
/// so one bad entry in a system bundle does not disable the rest.
fn add_system_pem_certificates(store: &mut boring::x509::store::X509StoreBuilderRef, pem: &[u8]) {
    for der in CertificateDer::pem_slice_iter(pem).flatten() {
        if let Ok(certificate) = X509::from_der(&der) {
            let _ = store.add_cert(certificate);
        }
    }
}
