# dlr

A command-line downloader, simpler to use than curl, written in Rust.

## Language

- Everything in the repository is in English: code, comments, documentation, CLI messages,
  commit messages and branch names.

## Absolute constraint: 100% Rust

- No dependency in C or in any other language: no curl (neither a crate nor a subprocess),
  no OpenSSL, no `ring`, no `aws-lc-rs`. The project must build without a C compiler.
- TLS: rustls 0.23, crypto provider `rustls-rustcrypto`, Mozilla roots from `webpki-roots`.
  Everything that depends on the crypto choice stays in `src/tls.rs`.
- The default features of rustls and ureq enable `aws-lc-rs`, hence C.
  Every dependency that pulls rustls, dev-dependencies included, is declared with `default-features = false`;
  for ureq, use the `rustls-no-provider` feature, never `rustls`.
- ureq is pinned to `~3.6`, because `rustls-no-provider` and `unversioned_rustls_crypto_provider` are unstable:
  they may change in a minor version. Upgrade on purpose, after reading the CHANGELOG.
- `ring` appears in `Cargo.lock` without being compiled: `rustls-webpki` names it in a weak feature (`ring?/alloc`).
  Check the graph actually compiled with `cargo tree --target all -e normal,build,dev`, not with `Cargo.lock`.
  The test in `tests/pure_rust.rs` runs this check and must stay green.

## Tests

- Network tests (badssl.com, public sites) are ignored by default: `cargo test --test network -- --ignored`.
- The Ctrl+C tests of `tests/parallel.rs` need a console: without one, they print `skipped: …` and pass.
  Check that they ran with `cargo test --test parallel ctrl_c -- --nocapture`.
- The HTTPS tests use the certificates of `tests/data`, valid until 2126; their private key is public on purpose.
  `sh generate.sh`, run in that directory, makes new ones with OpenSSL 3 or later:
  a tool for this script only, never a dependency of the build.
