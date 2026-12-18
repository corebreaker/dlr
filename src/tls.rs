//! TLS: the configuration, which is the only part depending on the choice of the crypto
//! provider, and plain explanations of TLS failures.
//!
//! rustls runs with `rustls-rustcrypto`, a provider written entirely in Rust: the usual ones,
//! `ring` and `aws-lc-rs`, compile C code. Root certificates are Mozilla's, embedded by
//! `webpki-roots`, unless `--cacert` gives others.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use std::{fs, io};

use anyhow::{Context, Result, bail};
use rustls::pki_types::UnixTime;
use rustls::{AlertDescription, CertificateError, Error as TlsError};
use ureq::tls::{Certificate, PemItem, RootCerts, TlsConfig, TlsProvider, parse_pem};

/// The servers to trust.
pub enum Trust {
    /// Those certified by Mozilla's authorities.
    Mozilla,
    /// Those certified by these authorities only: `--cacert`.
    Authorities(Vec<Certificate<'static>>),
    /// Any server, its certificate unchecked: `--insecure`.
    Anyone,
}

/// The certificates of a PEM file, for `--cacert`.
pub fn authorities(path: &Path) -> Result<Vec<Certificate<'static>>> {
    let pem = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    let mut certificates = Vec::new();
    for item in parse_pem(&pem) {
        let item = item.with_context(|| format!("{} is not a valid PEM file", path.display()))?;
        if let PemItem::Certificate(certificate) = item {
            certificates.push(certificate);
        }
    }
    if certificates.is_empty() {
        bail!("{} holds no certificate in PEM format", path.display());
    }
    Ok(certificates)
}

/// TLS configuration of the HTTP agent.
pub fn config(trust: Trust) -> TlsConfig {
    let builder = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .unversioned_rustls_crypto_provider(Arc::new(rustls_rustcrypto::provider()));
    match trust {
        Trust::Mozilla => builder.root_certs(RootCerts::WebPki),
        Trust::Authorities(certificates) => {
            builder.root_certs(RootCerts::new_with_certs(&certificates))
        }
        Trust::Anyone => builder.disable_verification(true),
    }
    .build()
}

/// The rustls error behind a ureq error, if any.
///
/// `ureq::Error` does not expose its cause through `source()`: the variants must be opened.
pub fn find(err: &ureq::Error) -> Option<&TlsError> {
    match err {
        ureq::Error::Rustls(err) => Some(err),
        ureq::Error::Io(err) => find_in_io(err),
        _ => None,
    }
}

/// The rustls error behind an I/O error, such as those returned while reading a body.
pub fn find_in_io(err: &io::Error) -> Option<&TlsError> {
    let inner = err.get_ref()?;
    inner
        .downcast_ref::<TlsError>()
        .or_else(|| inner.downcast_ref::<ureq::Error>().and_then(find))
}

/// A TLS failure in plain words.
pub fn explain(err: &TlsError) -> String {
    match err {
        TlsError::InvalidCertificate(err) => explain_certificate(err),
        TlsError::AlertReceived(AlertDescription::ProtocolVersion) => {
            "the server only supports TLS versions older than 1.2, which dlr refuses as insecure"
                .to_owned()
        }
        TlsError::AlertReceived(
            AlertDescription::HandshakeFailure | AlertDescription::InsufficientSecurity,
        ) => "the server refused the TLS handshake; it probably only offers old TLS versions or \
              ciphers, which dlr refuses as insecure"
            .to_owned(),
        TlsError::PeerIncompatible(why) => format!(
            "the server offers no TLS version or cipher that dlr supports ({why:?}); TLS 1.2 or \
             later with modern ciphers is required"
        ),
        other => other.to_string(),
    }
}

fn explain_certificate(err: &CertificateError) -> String {
    match err {
        CertificateError::Expired => "the server's certificate has expired".to_owned(),
        CertificateError::ExpiredContext { not_after, .. } => {
            format!("the server's certificate expired on {}", date(*not_after))
        }
        CertificateError::NotValidYet => {
            "the server's certificate is not valid yet; check the system clock".to_owned()
        }
        CertificateError::NotValidYetContext { not_before, .. } => format!(
            "the server's certificate is only valid from {}; check the system clock",
            date(*not_before)
        ),
        CertificateError::NotValidForName => {
            "the server's certificate belongs to another host name".to_owned()
        }
        CertificateError::NotValidForNameContext {
            expected,
            presented,
        } => {
            let host = expected.to_str();
            let names: Vec<&str> = presented.iter().map(|name| bare_name(name)).collect();
            if names.is_empty() {
                format!("the server's certificate is not valid for {host}")
            } else {
                let names = names.join(", ");
                format!("the server's certificate is not valid for {host}, only for {names}")
            }
        }
        CertificateError::UnknownIssuer => "the server's certificate is not signed by a trusted \
            authority: self-signed certificate, private authority or incomplete chain"
            .to_owned(),
        CertificateError::BadSignature
        | CertificateError::UnsupportedSignatureAlgorithmContext { .. }
        | CertificateError::UnsupportedSignatureAlgorithmForPublicKeyContext { .. } => {
            "the server's certificate has an invalid or obsolete signature, such as SHA-1"
                .to_owned()
        }
        CertificateError::Revoked => "the server's certificate has been revoked".to_owned(),
        other => format!("the server's certificate is invalid: {other}"),
    }
}

/// `DnsName("example.org")`, as rustls lists the names of a certificate, becomes `example.org`.
fn bare_name(presented: &str) -> &str {
    presented
        .strip_prefix("DnsName(\"")
        .and_then(|name| name.strip_suffix("\")"))
        .unwrap_or(presented)
}

/// A certificate date, as an HTTP date: `Sun, 12 Apr 2015 23:59:59 GMT`.
fn date(time: UnixTime) -> String {
    httpdate::fmt_http_date(SystemTime::UNIX_EPOCH + Duration::from_secs(time.as_secs()))
}

#[cfg(test)]
mod tests {
    use rustls::pki_types::ServerName;

    use super::*;

    fn certificate(err: CertificateError) -> String {
        explain(&TlsError::InvalidCertificate(err))
    }

    fn time(seconds: u64) -> UnixTime {
        UnixTime::since_unix_epoch(Duration::from_secs(seconds))
    }

    #[test]
    fn explains_expired_certificates_with_their_date() {
        let err = CertificateError::ExpiredContext {
            time: time(1_797_610_208),
            not_after: time(1_428_883_199),
        };
        assert_eq!(
            certificate(err),
            "the server's certificate expired on Sun, 12 Apr 2015 23:59:59 GMT"
        );
    }

    #[test]
    fn explains_names_without_debug_noise() {
        let err = CertificateError::NotValidForNameContext {
            expected: ServerName::try_from("wrong.host.badssl.com").unwrap(),
            presented: vec![
                r#"DnsName("*.badssl.com")"#.into(),
                r#"DnsName("badssl.com")"#.into(),
            ],
        };
        assert_eq!(
            certificate(err),
            "the server's certificate is not valid for wrong.host.badssl.com, \
             only for *.badssl.com, badssl.com"
        );
    }

    #[test]
    fn explains_untrusted_issuers_and_refused_handshakes() {
        assert!(certificate(CertificateError::UnknownIssuer).contains("not signed by a trusted"));
        let alert = TlsError::AlertReceived(AlertDescription::HandshakeFailure);
        assert!(explain(&alert).contains("refused the TLS handshake"));
        let old = TlsError::AlertReceived(AlertDescription::ProtocolVersion);
        assert!(explain(&old).contains("older than 1.2"));
    }

    #[test]
    fn finds_rustls_errors_inside_ureq_and_io_errors() {
        let tls = || TlsError::InvalidCertificate(CertificateError::UnknownIssuer);
        let wrapped = ureq::Error::Io(io::Error::new(io::ErrorKind::InvalidData, tls()));
        assert_eq!(find(&wrapped), Some(&tls()));
        let body = io::Error::other(ureq::Error::Rustls(tls()));
        assert_eq!(find_in_io(&body), Some(&tls()));
        assert_eq!(find(&ureq::Error::HostNotFound), None);
    }
}
