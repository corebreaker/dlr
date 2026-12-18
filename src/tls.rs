//! TLS settings: the only module that depends on the choice of the crypto provider.
//!
//! rustls runs with `rustls-rustcrypto`, a provider written entirely in Rust: the usual ones,
//! `ring` and `aws-lc-rs`, compile C code. Root certificates are Mozilla's, embedded by
//! `webpki-roots`.

use std::sync::Arc;

use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

/// TLS configuration of the HTTP agent.
pub fn config() -> TlsConfig {
    TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::WebPki)
        .unversioned_rustls_crypto_provider(Arc::new(rustls_rustcrypto::provider()))
        .build()
}
