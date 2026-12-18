//! Guard of the "100 % Rust" constraint (see CLAUDE.md).
//!
//! The dependency graph that is actually compiled, for every target and including build and dev
//! dependencies, must contain no crate that builds or links C code, and no curl, OpenSSL, ring or
//! aws-lc. `cargo tree` gives that graph; `Cargo.lock` does not, as it also lists optional
//! dependencies that are never compiled: `ring` appears there through the weak feature
//! `ring?/alloc` of `rustls-webpki`.

use std::collections::BTreeSet;
use std::process::Command;

/// Crates that compile or link non-Rust code, or wrap a TLS, HTTP or compression library in C.
const FORBIDDEN: &[&str] = &[
    // Build tools for native code.
    "cc",
    "cmake",
    "bindgen",
    "pkg-config",
    "vcpkg",
    "nasm-rs",
    "autotools",
    // curl.
    "curl",
    "curl-sys",
    // TLS and cryptography in C.
    "openssl",
    "openssl-sys",
    "openssl-src",
    "native-tls",
    "ring",
    "aws-lc-rs",
    "aws-lc-sys",
    "aws-lc-fips-sys",
    "boring",
    "boring-sys",
    // Compression in C.
    "libz-sys",
    "libz-ng-sys",
    "zstd-sys",
    "bzip2-sys",
    "lzma-sys",
    "brotli-sys",
];

#[test]
fn dependency_graph_is_pure_rust() {
    let output = Command::new(env!("CARGO"))
        .args([
            "tree",
            "--target",
            "all",
            "--edges",
            "normal,build,dev",
            "--prefix",
            "none",
        ])
        .args([
            "--manifest-path",
            concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
        ])
        .output()
        .expect("run cargo tree");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "cargo tree failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let crates: BTreeSet<&str> = stdout
        .lines()
        .filter_map(|line| line.split_whitespace().next())
        .collect();
    assert!(
        crates.contains("ureq") && crates.contains("rustls-rustcrypto"),
        "unexpected cargo tree output:\n{stdout}"
    );

    let found: Vec<&str> = FORBIDDEN
        .iter()
        .copied()
        .filter(|name| crates.contains(name))
        .collect();
    assert!(
        found.is_empty(),
        "forbidden crates in the dependency graph: {found:?}\n\
         see who pulls them with: cargo tree --target all -e normal,build,dev -i <crate>"
    );
}
