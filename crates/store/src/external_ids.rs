use std::fmt;
use std::str::FromStr;

use uuid::Uuid;

use crate::{Db, Error};

/// Who issued an external id, like `sportmonks`: up to 32 lowercase ASCII letters, digits and
/// hyphens, starting with a letter or digit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Namespace(String);

impl Namespace {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Namespace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A provider's id for a player, written `namespace:id` and split at the first colon. The id is
/// opaque: 1 to 64 visible ASCII characters that Fantasma stores and compares, never interprets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalId {
    namespace: Namespace,
    id: String,
}

impl ExternalId {
    #[must_use]
    pub fn namespace(&self) -> &Namespace {
        &self.namespace
    }

    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InvalidExternalId {
    #[error("an external id is written namespace:id")]
    NoColon,
    #[error(
        "the namespace must be 1 to 32 lowercase letters, digits or hyphens, starting with a letter or digit"
    )]
    Namespace,
    #[error("the id must be 1 to 64 visible ASCII characters")]
    Id,
}

impl FromStr for ExternalId {
    type Err = InvalidExternalId;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (namespace, id) = s.split_once(':').ok_or(InvalidExternalId::NoColon)?;
        let lower_alphanumeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
        let namespace_ok = (1..=32).contains(&namespace.len())
            && namespace.bytes().next().is_some_and(lower_alphanumeric)
            && namespace
                .bytes()
                .all(|byte| lower_alphanumeric(byte) || byte == b'-');
        if !namespace_ok {
            return Err(InvalidExternalId::Namespace);
        }
        if !(1..=64).contains(&id.len()) || !id.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(InvalidExternalId::Id);
        }
        Ok(Self {
            namespace: Namespace(namespace.to_owned()),
            id: id.to_owned(),
        })
    }
}

impl fmt::Display for ExternalId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.namespace, self.id)
    }
}

/// What writing a mapping did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mapping {
    Created,
    /// It named another player.
    Replaced,
    /// It already named this player; who wrote it, and when, stay as they were.
    Unchanged,
    UnknownPlayer,
}

impl Db {
    /// Points `external_id` at `player_id`, recording `client_id` as the writer when that changes
    /// which player it names.
    pub async fn map_external_id(
        &self,
        external_id: &ExternalId,
        player_id: Uuid,
        client_id: Uuid,
    ) -> Result<Mapping, Error> {
        let written = sqlx::query_scalar!(
            r#"INSERT INTO external_ids (namespace, external_id, player_id, client_id)
               VALUES ($1, $2, $3, $4)
               ON CONFLICT (namespace, external_id) DO UPDATE
                   SET player_id = excluded.player_id, client_id = excluded.client_id,
                       updated_at = now()
                   WHERE external_ids.player_id <> excluded.player_id
               RETURNING old.player_id IS NULL AS "created!""#,
            external_id.namespace.as_str(),
            external_id.id,
            player_id,
            client_id,
        )
        .fetch_optional(self.write())
        .await;
        match written {
            Ok(Some(true)) => Ok(Mapping::Created),
            Ok(Some(false)) => Ok(Mapping::Replaced),
            Ok(None) => Ok(Mapping::Unchanged),
            Err(sqlx::Error::Database(error))
                if error.constraint() == Some("external_ids_player_id_fkey") =>
            {
                Ok(Mapping::UnknownPlayer)
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Removes the mapping, if there is one.
    pub async fn unmap_external_id(&self, external_id: &ExternalId) -> Result<(), Error> {
        sqlx::query!(
            "DELETE FROM external_ids WHERE namespace = $1 AND external_id = $2",
            external_id.namespace.as_str(),
            external_id.id,
        )
        .execute(self.write())
        .await?;
        Ok(())
    }

    /// The registry player `external_id` names.
    pub async fn external_id_player(
        &self,
        external_id: &ExternalId,
    ) -> Result<Option<Uuid>, Error> {
        Ok(sqlx::query_scalar!(
            "SELECT player_id FROM external_ids WHERE namespace = $1 AND external_id = $2",
            external_id.namespace.as_str(),
            external_id.id,
        )
        .fetch_optional(self.read())
        .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_at_the_first_colon_and_prints_back() {
        let parsed: ExternalId = "sportmonks:a:b/c".parse().expect("valid");
        assert_eq!(parsed.namespace().as_str(), "sportmonks");
        assert_eq!(parsed.id(), "a:b/c");
        assert_eq!(parsed.to_string(), "sportmonks:a:b/c");
    }

    #[test]
    fn names_what_is_wrong() {
        for (input, error) in [
            ("sportmonks", InvalidExternalId::NoColon),
            (":1", InvalidExternalId::Namespace),
            ("-x:1", InvalidExternalId::Namespace),
            ("Sportmonks:1", InvalidExternalId::Namespace),
            ("sportmonks:", InvalidExternalId::Id),
            ("sportmonks:1 2", InvalidExternalId::Id),
        ] {
            assert_eq!(input.parse::<ExternalId>(), Err(error), "{input}");
        }
    }
}
