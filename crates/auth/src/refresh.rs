use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

use crate::Token;

const FAMILY: usize = 16;
const SECRET: usize = 32;

/// A refresh token: the family it belongs to, which is stable across rotations, and this
/// generation's secret. The server stores one row per family holding the current secret's hash,
/// so a token whose family is live but whose secret is stale can only be a replayed old one.
#[derive(Clone, PartialEq, Eq)]
pub struct RefreshToken {
    family: [u8; FAMILY],
    secret: Token,
}

impl RefreshToken {
    /// The first token of a new family.
    ///
    /// # Panics
    /// When the OS random source fails.
    #[must_use]
    pub fn first() -> Self {
        let mut family = [0; FAMILY];
        getrandom::fill(&mut family).expect("OS random source");
        Self::next(family)
    }

    /// A fresh secret in an existing family.
    #[must_use]
    pub fn next(family: [u8; FAMILY]) -> Self {
        Self {
            family,
            secret: Token::generate(),
        }
    }

    #[must_use]
    pub fn family(&self) -> [u8; FAMILY] {
        self.family
    }

    /// SHA-256 of this generation's secret.
    #[must_use]
    pub fn hash(&self) -> [u8; 32] {
        self.secret.hash()
    }

    /// URL-safe base64, 64 characters.
    #[must_use]
    pub fn encode(&self) -> String {
        let mut bytes = [0; FAMILY + SECRET];
        bytes[..FAMILY].copy_from_slice(&self.family);
        bytes[FAMILY..].copy_from_slice(self.secret.as_bytes());
        URL_SAFE_NO_PAD.encode(bytes)
    }

    #[must_use]
    pub fn parse(encoded: &str) -> Option<Self> {
        let mut bytes = [0; FAMILY + SECRET];
        if URL_SAFE_NO_PAD.decode_slice(encoded, &mut bytes).ok()? != FAMILY + SECRET {
            return None;
        }
        let (family, secret) = bytes.split_at(FAMILY);
        Some(Self {
            family: family.try_into().ok()?,
            secret: Token::from_bytes(secret.try_into().ok()?),
        })
    }
}

impl fmt::Debug for RefreshToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RefreshToken(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_its_encoding() {
        let token = RefreshToken::first();
        let encoded = token.encode();
        assert_eq!(encoded.len(), 64);
        assert_eq!(RefreshToken::parse(&encoded), Some(token));
    }

    #[test]
    fn rotation_keeps_the_family_and_changes_the_secret() {
        let first = RefreshToken::first();
        let next = RefreshToken::next(first.family());
        assert_eq!(next.family(), first.family());
        assert_ne!(next.hash(), first.hash());
        assert_ne!(RefreshToken::first().family(), first.family());
    }

    #[test]
    fn rejects_anything_but_a_refresh_token() {
        let encoded = RefreshToken::first().encode();
        for bad in [
            "",
            "!!",
            &encoded[..63],
            &format!("{encoded}A"),
            &Token::generate().encode(),
        ] {
            assert_eq!(RefreshToken::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn never_prints_the_secret() {
        assert_eq!(format!("{:?}", RefreshToken::first()), "RefreshToken(..)");
    }
}
