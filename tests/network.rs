//! TLS checks of the rustls + rustls-rustcrypto stack on real servers: badssl.com and a few
//! well-known sites.
//!
//! They need the network, so they are ignored by default:
//! `cargo test --test network -- --ignored`.

use std::process::{Command, Output};

fn fetch(url: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dlr"))
        .args(["--quiet", "--output", "-", url])
        .output()
        .expect("run dlr")
}

#[test]
#[ignore = "needs the network"]
fn accepts_valid_servers() {
    let rejected: Vec<String> = [
        "https://rsa2048.badssl.com/",
        "https://rsa4096.badssl.com/",
        "https://ecc256.badssl.com/",
        "https://ecc384.badssl.com/",
        "https://sha256.badssl.com/",
        "https://tls-v1-2.badssl.com:1012/",
        "https://github.com/",
        "https://www.rust-lang.org/",
        "https://static.rust-lang.org/rustup/release-stable.toml",
        "https://docs.rs/",
    ]
    .into_iter()
    .filter_map(|url| {
        let out = fetch(url);
        let error = String::from_utf8_lossy(&out.stderr);
        (!out.status.success()).then(|| format!("{url}: {}", error.trim()))
    })
    .collect();
    assert!(
        rejected.is_empty(),
        "valid servers rejected:\n{}",
        rejected.join("\n")
    );
}

#[test]
#[ignore = "needs the network"]
fn rejects_invalid_servers() {
    let accepted: Vec<&str> = [
        "https://expired.badssl.com/",
        "https://wrong.host.badssl.com/",
        "https://self-signed.badssl.com/",
        "https://untrusted-root.badssl.com/",
        "https://incomplete-chain.badssl.com/",
        "https://sha1-intermediate.badssl.com/",
        "https://tls-v1-0.badssl.com:1010/",
        "https://tls-v1-1.badssl.com:1011/",
        "https://rc4.badssl.com/",
        "https://null.badssl.com/",
        "https://dh1024.badssl.com/",
    ]
    .into_iter()
    .filter(|url| fetch(url).status.success())
    .collect();
    assert!(
        accepted.is_empty(),
        "invalid servers accepted: {accepted:?}"
    );
}
