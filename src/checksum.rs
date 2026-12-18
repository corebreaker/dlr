//! SHA-256 checks of downloads.

use std::fmt;

use sha2::{Digest, Sha256};

/// A SHA-256 digest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sha256Digest([u8; 32]);

impl Sha256Digest {
    /// Parses 64 hexadecimal digits, in either case, optionally prefixed with `sha256:` as some
    /// sites publish them.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        let hex = text.strip_prefix("sha256:").unwrap_or(text);
        if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err("expected 64 hexadecimal digits".to_owned());
        }
        let mut digest = [0; 32];
        for (byte, pair) in digest.iter_mut().zip(hex.as_bytes().chunks(2)) {
            *byte = (hex_value(pair[0]) << 4) | hex_value(pair[1]);
        }
        Ok(Self(digest))
    }
}

impl fmt::Display for Sha256Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// Value of an ASCII hexadecimal digit, already checked.
fn hex_value(digit: u8) -> u8 {
    match digit {
        b'0'..=b'9' => digit - b'0',
        b'a'..=b'f' => digit - b'a' + 10,
        _ => digit - b'A' + 10,
    }
}

/// Running SHA-256 of the bytes of a download.
#[derive(Clone, Default)]
pub struct Hasher(Sha256);

impl Hasher {
    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    pub fn digest(self) -> Sha256Digest {
        let mut digest = [0; 32];
        digest.copy_from_slice(&self.0.finalize());
        Sha256Digest(digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SHA-256 of `abc`, from FIPS 180-2.
    const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn parse_and_display_round_trip() {
        let digest = Sha256Digest::parse(ABC).unwrap();
        assert_eq!(digest.to_string(), ABC);
        assert_eq!(Sha256Digest::parse(&ABC.to_uppercase()), Ok(digest));
        assert_eq!(Sha256Digest::parse(&format!(" sha256:{ABC} ")), Ok(digest));
    }

    #[test]
    fn parse_rejects_bad_digests() {
        assert!(Sha256Digest::parse(&ABC[1..]).is_err());
        assert!(Sha256Digest::parse(&format!("{}g", &ABC[1..])).is_err());
        assert!(Sha256Digest::parse(&format!("+{}", &ABC[1..])).is_err());
        assert!(Sha256Digest::parse("").is_err());
    }

    #[test]
    fn hasher_matches_the_reference() {
        let mut hasher = Hasher::default();
        hasher.update(b"a");
        hasher.update(b"bc");
        assert_eq!(hasher.digest().to_string(), ABC);
    }
}
