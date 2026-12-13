use std::fmt;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::SystemRandom;
use ring::signature::{
    ECDSA_P256_SHA256_FIXED, ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair,
    UnparsedPublicKey,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeyError {
    #[error("the key-encryption key must be 32 bytes in base64")]
    InvalidKek,
    #[error("a sealed signing key failed to open: wrong key-encryption key or tampered row")]
    Unseal,
    #[error("a signing key is malformed")]
    Malformed,
}

/// The key-encryption key: AES-256-GCM over signing keys at rest, so a database dump alone cannot mint tokens.
pub struct Kek(LessSafeKey);

impl Kek {
    pub fn parse(encoded: &str) -> Result<Self, KeyError> {
        let encoded = encoded.trim();
        let bytes = STANDARD
            .decode(encoded)
            .or_else(|_| URL_SAFE_NO_PAD.decode(encoded))
            .map_err(|_| KeyError::InvalidKek)?;
        let key = UnboundKey::new(&AES_256_GCM, &bytes).map_err(|_| KeyError::InvalidKek)?;
        Ok(Self(LessSafeKey::new(key)))
    }

    /// `nonce || ciphertext || tag`, bound to `kid` so a sealed key cannot be swapped onto another row.
    ///
    /// # Panics
    /// When the OS random source fails.
    #[must_use]
    pub fn seal(&self, kid: &str, plaintext: &[u8]) -> Vec<u8> {
        let mut nonce = [0; NONCE_LEN];
        getrandom::fill(&mut nonce).expect("OS random source");
        let mut sealed = plaintext.to_vec();
        self.0
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(kid),
                &mut sealed,
            )
            .expect("AES-GCM seals any input under 64 GiB");
        let mut out = nonce.to_vec();
        out.append(&mut sealed);
        out
    }

    pub fn open(&self, kid: &str, sealed: &[u8]) -> Result<Vec<u8>, KeyError> {
        let (nonce, ciphertext) = sealed.split_at_checked(NONCE_LEN).ok_or(KeyError::Unseal)?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| KeyError::Unseal)?;
        let mut buffer = ciphertext.to_vec();
        let plaintext = self
            .0
            .open_in_place(nonce, Aad::from(kid), &mut buffer)
            .map_err(|_| KeyError::Unseal)?;
        Ok(plaintext.to_vec())
    }
}

impl fmt::Debug for Kek {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Kek(..)")
    }
}

/// A public P-256 key as published in the JWKS.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Jwk {
    pub kty: &'static str,
    pub crv: &'static str,
    pub x: String,
    pub y: String,
    pub kid: String,
    #[serde(rename = "use")]
    pub usage: &'static str,
    pub alg: &'static str,
}

/// A public key that checks ES256 signatures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyingKey {
    kid: String,
    /// Uncompressed SEC1 point: `0x04 || x || y`.
    point: Vec<u8>,
}

impl VerifyingKey {
    #[must_use]
    pub fn kid(&self) -> &str {
        &self.kid
    }

    #[must_use]
    pub fn verify(&self, message: &[u8], signature: &[u8]) -> bool {
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &self.point)
            .verify(message, signature)
            .is_ok()
    }

    #[must_use]
    pub fn jwk(&self) -> Jwk {
        let (x, y) = self.point[1..].split_at(32);
        Jwk {
            kty: "EC",
            crv: "P-256",
            x: URL_SAFE_NO_PAD.encode(x),
            y: URL_SAFE_NO_PAD.encode(y),
            kid: self.kid.clone(),
            usage: "sig",
            alg: "ES256",
        }
    }
}

/// An ES256 private key. Its `kid` is the RFC 7638 thumbprint of its public half.
pub struct SigningKey {
    pair: EcdsaKeyPair,
    public: VerifyingKey,
}

impl SigningKey {
    /// A fresh key and its PKCS#8 encoding, which is what gets sealed and stored.
    ///
    /// # Panics
    /// When the OS random source fails.
    #[must_use]
    pub fn generate() -> (Self, Vec<u8>) {
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
                .expect("OS random source")
                .as_ref()
                .to_vec();
        let key = Self::from_pkcs8(&pkcs8).expect("a freshly generated key parses");
        (key, pkcs8)
    }

    pub fn from_pkcs8(pkcs8: &[u8]) -> Result<Self, KeyError> {
        let pair = EcdsaKeyPair::from_pkcs8(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            pkcs8,
            &SystemRandom::new(),
        )
        .map_err(|_| KeyError::Malformed)?;
        let point = pair.public_key().as_ref().to_vec();
        let (x, y) = point[1..].split_at(32);
        let thumbprint = format!(
            r#"{{"crv":"P-256","kty":"EC","x":"{}","y":"{}"}}"#,
            URL_SAFE_NO_PAD.encode(x),
            URL_SAFE_NO_PAD.encode(y)
        );
        let kid = URL_SAFE_NO_PAD.encode(Sha256::digest(thumbprint));
        Ok(Self {
            pair,
            public: VerifyingKey { kid, point },
        })
    }

    #[must_use]
    pub fn kid(&self) -> &str {
        &self.public.kid
    }

    #[must_use]
    pub fn verifying_key(&self) -> &VerifyingKey {
        &self.public
    }

    /// # Panics
    /// When the OS random source fails.
    #[must_use]
    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.pair
            .sign(&SystemRandom::new(), message)
            .expect("OS random source")
            .as_ref()
            .to_vec()
    }
}

impl fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigningKey")
            .field("kid", &self.kid())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kek() -> Kek {
        Kek::parse(&STANDARD.encode([7; 32])).expect("kek")
    }

    #[test]
    fn seals_and_opens_bound_to_the_kid() {
        let sealed = kek().seal("kid-1", b"secret");
        assert_ne!(&sealed[NONCE_LEN..], b"secret");
        assert_eq!(kek().open("kid-1", &sealed).expect("open"), b"secret");
        assert_eq!(kek().open("kid-2", &sealed), Err(KeyError::Unseal));
        let other = Kek::parse(&URL_SAFE_NO_PAD.encode([8; 32])).expect("kek");
        assert_eq!(other.open("kid-1", &sealed), Err(KeyError::Unseal));
        assert_eq!(kek().open("kid-1", &sealed[..5]), Err(KeyError::Unseal));
        assert_ne!(
            kek().seal("kid-1", b"secret"),
            sealed,
            "fresh nonce each time"
        );
    }

    #[test]
    fn rejects_a_bad_kek() {
        for bad in ["", "short", &STANDARD.encode([0; 16]), "!!!!"] {
            assert_eq!(
                Kek::parse(bad).map(|_| ()),
                Err(KeyError::InvalidKek),
                "{bad:?}"
            );
        }
        assert_eq!(format!("{:?}", kek()), "Kek(..)");
    }

    #[test]
    fn signs_and_verifies() {
        let (key, pkcs8) = SigningKey::generate();
        let signature = key.sign(b"message");
        assert_eq!(signature.len(), 64);
        assert!(key.verifying_key().verify(b"message", &signature));
        assert!(!key.verifying_key().verify(b"tampered", &signature));

        let reloaded = SigningKey::from_pkcs8(&pkcs8).expect("reload");
        assert_eq!(reloaded.kid(), key.kid());
        assert!(
            key.verifying_key()
                .verify(b"again", &reloaded.sign(b"again"))
        );
        assert_eq!(
            SigningKey::from_pkcs8(b"junk").map(|_| ()),
            Err(KeyError::Malformed)
        );
        assert!(format!("{key:?}").contains(key.kid()));
    }

    #[test]
    fn publishes_a_jwk_whose_kid_is_its_thumbprint() {
        let (key, _) = SigningKey::generate();
        let jwk = key.verifying_key().jwk();
        assert_eq!(
            (jwk.kty, jwk.crv, jwk.alg, jwk.usage),
            ("EC", "P-256", "ES256", "sig")
        );
        assert_eq!(URL_SAFE_NO_PAD.decode(&jwk.x).expect("x").len(), 32);
        assert_eq!(URL_SAFE_NO_PAD.decode(&jwk.y).expect("y").len(), 32);
        let canonical = format!(
            r#"{{"crv":"P-256","kty":"EC","x":"{}","y":"{}"}}"#,
            jwk.x, jwk.y
        );
        assert_eq!(jwk.kid, URL_SAFE_NO_PAD.encode(Sha256::digest(canonical)));
        assert_eq!(jwk.kid, key.kid());
        assert_ne!(SigningKey::generate().0.kid(), key.kid());
    }
}
