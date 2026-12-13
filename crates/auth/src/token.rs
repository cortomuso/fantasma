use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

const BYTES: usize = 32;

/// A 256-bit secret from the OS random source, shown to its holder once and stored only as a hash.
#[derive(Clone, PartialEq, Eq)]
pub struct Token([u8; BYTES]);

impl Token {
    /// # Panics
    /// When the OS random source fails, which leaves no safe way to mint credentials.
    #[must_use]
    pub fn generate() -> Self {
        let mut bytes = [0; BYTES];
        getrandom::fill(&mut bytes).expect("OS random source");
        Self(bytes)
    }

    /// Parses the URL-safe form; anything that is not exactly a token is `None`.
    #[must_use]
    pub fn parse(encoded: &str) -> Option<Self> {
        let mut bytes = [0; BYTES];
        match URL_SAFE_NO_PAD.decode_slice(encoded, &mut bytes) {
            Ok(BYTES) => Some(Self(bytes)),
            _ => None,
        }
    }

    /// URL- and cookie-safe base64, 43 characters.
    #[must_use]
    pub fn encode(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.0)
    }

    pub(crate) fn from_bytes(bytes: [u8; BYTES]) -> Self {
        Self(bytes)
    }

    pub(crate) fn as_bytes(&self) -> &[u8; BYTES] {
        &self.0
    }

    #[must_use]
    pub fn hash(&self) -> [u8; 32] {
        Sha256::digest(self.0).into()
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_its_encoding() {
        let token = Token::generate();
        let encoded = token.encode();
        assert_eq!(encoded.len(), 43);
        assert_eq!(Token::parse(&encoded), Some(token));
    }

    #[test]
    fn generates_distinct_tokens() {
        assert_ne!(Token::generate(), Token::generate());
    }

    #[test]
    fn rejects_anything_but_a_token() {
        let encoded = Token::generate().encode();
        for bad in [
            "",
            "not base64!",
            &encoded[..42],
            &format!("{encoded}A"),
            &format!("{encoded}AAAA"),
        ] {
            assert_eq!(Token::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn hashes_with_sha256() {
        let token = Token([0; BYTES]);
        assert_eq!(
            token.hash()[..4],
            [0x66, 0x68, 0x7a, 0xad],
            "SHA-256 of 32 zero bytes"
        );
        assert_ne!(token.hash(), Token::generate().hash());
    }

    #[test]
    fn never_prints_the_secret() {
        let token = Token::generate();
        assert_eq!(format!("{token:?}"), "Token(..)");
    }
}
