//! TLS configuration for the QUIC edge connection.
//!
//! quiche 0.29 only ships the BoringSSL backend, so the client context is
//! built with the `boring` crate: verify the peer against the system trust
//! store plus the Cloudflare origin roots that cloudflared bundles, with an
//! optional user CA appended.

use boring::ssl::{SslContextBuilder, SslMethod, SslVerifyMode};
use boring::x509::X509;

use crate::edge::transport::roots;
use crate::error::{Error, Result};

/// Builds a `quiche::Config` for a client connection to the edge.
pub(crate) fn client_config(ca_certificate_pem: Option<&[u8]>) -> Result<quiche::Config> {
    let mut builder = SslContextBuilder::new(SslMethod::tls_client())
        .map_err(|error| Error::tls(error.to_string()))?;
    builder.set_verify(SslVerifyMode::PEER);
    {
        let store = builder.cert_store_mut();
        if let Some(system_pem) = roots::system_root_pem() {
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

fn add_system_pem_certificates(store: &mut boring::x509::store::X509StoreBuilderRef, pem: &[u8]) {
    const BEGIN_MARKER: &[u8] = b"-----BEGIN ";
    const END_MARKER: &[u8] = b"-----END ";
    let mut offset = 0;
    while let Some(begin_relative) = find_subslice(&pem[offset..], BEGIN_MARKER) {
        let begin = offset + begin_relative;
        let after_begin = begin + BEGIN_MARKER.len();
        let Some(end_relative) = find_subslice(&pem[after_begin..], END_MARKER) else {
            break;
        };
        if let Some(next_begin_relative) =
            find_subslice(&pem[after_begin..after_begin + end_relative], BEGIN_MARKER)
        {
            offset = after_begin + next_begin_relative;
            continue;
        }
        let end_line_start = after_begin + end_relative;
        let end = match find_subslice(&pem[end_line_start..], b"\n") {
            Some(newline) => end_line_start + newline + 1,
            None => pem.len(),
        };
        if let Ok(certificate) = X509::from_pem(&pem[begin..end]) {
            let _ = store.add_cert(certificate);
        }
        offset = end;
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    #[test]
    fn bundled_cloudflare_roots_parse() {
        let pem = include_bytes!("../cloudflare_origin_ca.pem");
        let certificates =
            boring::x509::X509::stack_from_pem(pem).expect("bundled roots are valid pem");
        assert_eq!(certificates.len(), 3);
    }
}
