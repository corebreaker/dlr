# dlr

Téléchargeur en ligne de commande, plus simple à utiliser que curl, écrit en Rust.

## Contrainte absolue : 100 % Rust

- Aucune dépendance en C ni dans un autre langage : pas de curl (ni crate, ni sous-processus),
  pas d'OpenSSL, pas de `ring`, pas d'`aws-lc-rs`. Le projet doit se compiler sans compilateur C.
- TLS : rustls 0.23, fournisseur crypto `rustls-rustcrypto`, racines Mozilla de `webpki-roots`.
  Tout ce qui dépend du choix crypto reste dans `src/tls.rs`.
- Les features par défaut de rustls et d'ureq activent `aws-lc-rs`, donc du C.
  Toute dépendance qui tire rustls, dev-dependencies comprises, se déclare avec `default-features = false` ;
  pour ureq, utiliser la feature `rustls-no-provider`, jamais `rustls`.
- ureq est épinglé en `~3.6`, car `rustls-no-provider` et `unversioned_rustls_crypto_provider` sont instables :
  ils peuvent changer dans une version mineure. Monter de version exprès, en lisant le CHANGELOG.
- `ring` figure dans `Cargo.lock` sans être compilé : `rustls-webpki` le cite par une feature faible (`ring?/alloc`).
  Vérifier le graphe réellement compilé avec `cargo tree --target all -e normal,build,dev`, pas avec `Cargo.lock`.
  Le test `tests/pure_rust.rs` fait cette vérification et doit rester vert.

## Tests

- Les tests réseau (badssl.com, sites publics) sont ignorés par défaut : `cargo test --test network -- --ignored`.
