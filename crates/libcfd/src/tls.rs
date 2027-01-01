//! The rustls client configuration shared by quick-tunnel creation and the
//! rustls-backed edge transports.

use std::sync::Arc;

use rustls::crypto::CryptoProvider;

/// Builds a client configuration trusting `roots`.
///
/// Uses the cryptography provider the application installed for the process,
/// and ring otherwise. `ClientConfig::builder` would panic instead of using
/// ring once any crate in the build enables a second rustls provider, such as
/// `aws-lc-rs`, which rustls enables by default.
pub(crate) fn client_configuration(
    roots: rustls::RootCertStore,
) -> Result<rustls::ClientConfig, rustls::Error> {
    // Deprecated in rustls for having no post-quantum key exchange; it is the
    // provider `ClientConfig::builder` picks with this crate's features.
    #[allow(deprecated)]
    let provider = CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth())
}
