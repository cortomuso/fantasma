use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::HeaderValue;
use fantasma_auth::{Kek, KeyError, SigningKey, VerifyingKey};
use fantasma_store::{Db, RotationPolicy};
use time::OffsetDateTime;

use crate::etag;

/// Access and ID tokens live 15 minutes, so a day of overlap after rotation is ample.
pub const ROTATION: RotationPolicy = RotationPolicy {
    rotate_after: Duration::from_hours(30 * 24),
    publish_ahead: Duration::from_hours(1),
    retire_after: Duration::from_hours(24),
};

#[derive(Debug, thiserror::Error)]
pub enum KeysError {
    #[error(transparent)]
    Store(#[from] fantasma_store::Error),
    #[error(transparent)]
    Key(#[from] KeyError),
}

#[derive(Debug)]
pub struct Keyring {
    /// Oldest activation first, each activation by this instance's clock.
    keys: Vec<(OffsetDateTime, SigningKey)>,
    pub jwks: Bytes,
    pub etag: HeaderValue,
}

impl Default for Keyring {
    fn default() -> Self {
        let jwks = Bytes::from_static(br#"{"keys":[]}"#);
        Self {
            keys: Vec::new(),
            etag: etag(&jwks),
            jwks,
        }
    }
}

impl Keyring {
    /// The newest key whose activation has come.
    pub fn signing(&self, now: OffsetDateTime) -> Option<&SigningKey> {
        self.keys
            .iter()
            .rev()
            .find(|(activates_at, _)| *activates_at <= now)
            .map(|(_, key)| key)
    }

    /// Any published key: tokens signed before a rotation keep verifying until their key retires.
    pub fn verifying(&self, kid: &str) -> Option<&VerifyingKey> {
        self.keys
            .iter()
            .map(|(_, key)| key.verifying_key())
            .find(|key| key.kid() == kid)
    }
}

/// The signing keys every request reads, swapped whole on refresh.
#[derive(Debug, Clone, Default)]
pub struct Keys(Arc<RwLock<Arc<Keyring>>>);

impl Keys {
    pub fn current(&self) -> Arc<Keyring> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Mints a successor if rotation is due, then reloads the published keys if they changed.
    pub async fn refresh(&self, db: &Db, kek: &Kek) -> Result<(), KeysError> {
        if db.rotation_due(ROTATION).await? {
            let (candidate, pkcs8) = SigningKey::generate();
            let sealed = kek.seal(candidate.kid(), &pkcs8);
            if db
                .rotate_signing_key(candidate.kid(), &sealed, ROTATION)
                .await?
            {
                tracing::info!(kid = candidate.kid(), "minted a signing key");
            }
        }
        let stored_keys = db.signing_keys().await?;
        if self
            .current()
            .keys
            .iter()
            .map(|(_, key)| key.kid())
            .eq(stored_keys.iter().map(|stored| stored.kid.as_str()))
        {
            return Ok(());
        }
        let mut keys = Vec::new();
        let now = OffsetDateTime::now_utc();
        for stored in stored_keys {
            let key = SigningKey::from_pkcs8(&kek.open(&stored.kid, &stored.sealed_pkcs8)?)?;
            let activates_at = now + time::Duration::milliseconds(stored.activates_in_ms);
            keys.push((activates_at, key));
        }
        let jwks = serde_json::json!({
            "keys": keys.iter().map(|(_, key)| key.verifying_key().jwk()).collect::<Vec<_>>()
        });
        let jwks = Bytes::from(jwks.to_string());
        let keyring = Keyring {
            keys,
            etag: etag(&jwks),
            jwks,
        };
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(keyring);
        Ok(())
    }
}
