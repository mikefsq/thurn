//! One rustls provider and one set of roots for every connection.

/// Supply a default for dependencies that consult the process-wide rustls provider.
pub fn ensure_crypto() {
    use tokio_rustls::rustls::crypto::{CryptoProvider, aws_lc_rs};

    if CryptoProvider::get_default().is_none() {
        // A concurrent initializer may already have installed the provider.
        let _ = aws_lc_rs::default_provider().install_default();
    }
}

pub fn tls_provider() -> std::sync::Arc<tokio_rustls::rustls::crypto::CryptoProvider> {
    ensure_crypto();
    tokio_rustls::rustls::crypto::CryptoProvider::get_default()
        .expect("rustls provider installed by ensure_crypto")
        .clone()
}

/// IMAP and OAuth use the bundled WebPKI roots on all platforms.
pub fn webpki_tls_config() -> tokio_rustls::rustls::ClientConfig {
    use tokio_rustls::rustls::{ClientConfig, RootCertStore};

    let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    ClientConfig::builder_with_provider(tls_provider())
        .with_safe_default_protocol_versions()
        .expect("rustls provider supports the default TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth()
}
