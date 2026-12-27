use time::OffsetDateTime;
use uuid::Uuid;

use crate::{Db, Error, TokenHash};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub id: Uuid,
    pub name: String,
    pub redirect_uris: Vec<String>,
    /// Confidential clients only; public clients authenticate with PKCE alone.
    pub secret_hash: Option<Vec<u8>>,
    /// `web` or `native`.
    pub application_type: String,
    /// `none`, `client_secret_basic` or `client_secret_post`.
    pub token_endpoint_auth_method: String,
    pub grant_types: Vec<String>,
    pub created_at: OffsetDateTime,
    /// Registered by its own developer, so nobody has checked its name; an operator added the rest.
    pub self_registered: bool,
}

/// What a registrant declares about its client (RFC 7591 §2), already validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientMetadata {
    pub name: String,
    pub redirect_uris: Vec<String>,
    pub application_type: String,
    pub token_endpoint_auth_method: String,
    pub grant_types: Vec<String>,
}

impl Db {
    /// An operator-created client allowed both grants, confidential when it has a secret. Only a
    /// `web` one may have it.
    pub async fn create_client(
        &self,
        application_type: &str,
        name: &str,
        redirect_uris: &[String],
        secret_hash: Option<&TokenHash>,
    ) -> Result<Client, Error> {
        let method = if secret_hash.is_some() {
            "client_secret_basic"
        } else {
            "none"
        };
        Ok(sqlx::query_as!(
            Client,
            "INSERT INTO clients (name, redirect_uris, secret_hash, application_type,
                                  token_endpoint_auth_method, grant_types)
             VALUES ($1, $2, $3, $4, $5, '{authorization_code,refresh_token}')
             RETURNING id, name, redirect_uris, secret_hash, application_type,
                       token_endpoint_auth_method, grant_types, created_at,
                       registration_token_hash IS NOT NULL AS \"self_registered!\"",
            name,
            redirect_uris,
            secret_hash.map(|hash| &hash[..]),
            application_type,
            method,
        )
        .fetch_one(self.write())
        .await?)
    }

    /// A self-registered client, managed afterwards with the token whose hash is `registration`.
    pub async fn register_client(
        &self,
        metadata: &ClientMetadata,
        secret_hash: Option<&TokenHash>,
        registration: &TokenHash,
    ) -> Result<Client, Error> {
        Ok(sqlx::query_as!(
            Client,
            "INSERT INTO clients (name, redirect_uris, secret_hash, application_type,
                                  token_endpoint_auth_method, grant_types, registration_token_hash)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             RETURNING id, name, redirect_uris, secret_hash, application_type,
                       token_endpoint_auth_method, grant_types, created_at,
                       registration_token_hash IS NOT NULL AS \"self_registered!\"",
            metadata.name,
            &metadata.redirect_uris,
            secret_hash.map(|hash| &hash[..]),
            metadata.application_type,
            metadata.token_endpoint_auth_method,
            &metadata.grant_types,
            &registration[..],
        )
        .fetch_one(self.write())
        .await?)
    }

    pub async fn client(&self, id: Uuid) -> Result<Option<Client>, Error> {
        Ok(sqlx::query_as!(
            Client,
            "SELECT id, name, redirect_uris, secret_hash, application_type,
                    token_endpoint_auth_method, grant_types, created_at,
                    registration_token_hash IS NOT NULL AS \"self_registered!\"
             FROM clients WHERE id = $1",
            id
        )
        .fetch_optional(self.read())
        .await?)
    }

    /// The client `id`, if `registration` is the hash of its registration access token.
    pub async fn registered_client(
        &self,
        id: Uuid,
        registration: &TokenHash,
    ) -> Result<Option<Client>, Error> {
        Ok(sqlx::query_as!(
            Client,
            "SELECT id, name, redirect_uris, secret_hash, application_type,
                    token_endpoint_auth_method, grant_types, created_at,
                    registration_token_hash IS NOT NULL AS \"self_registered!\"
             FROM clients WHERE id = $1 AND registration_token_hash = $2",
            id,
            &registration[..],
        )
        .fetch_optional(self.write())
        .await?)
    }

    /// Replaces a registered client's metadata. Whether it holds a secret never changes.
    pub async fn update_client(
        &self,
        id: Uuid,
        registration: &TokenHash,
        metadata: &ClientMetadata,
    ) -> Result<Option<Client>, Error> {
        Ok(sqlx::query_as!(
            Client,
            "UPDATE clients SET name = $3, redirect_uris = $4, application_type = $5,
                                token_endpoint_auth_method = $6, grant_types = $7
             WHERE id = $1 AND registration_token_hash = $2
             RETURNING id, name, redirect_uris, secret_hash, application_type,
                       token_endpoint_auth_method, grant_types, created_at,
                       registration_token_hash IS NOT NULL AS \"self_registered!\"",
            id,
            &registration[..],
            metadata.name,
            &metadata.redirect_uris,
            metadata.application_type,
            metadata.token_endpoint_auth_method,
            &metadata.grant_types,
        )
        .fetch_optional(self.write())
        .await?)
    }

    /// Deletes a registered client and, through the foreign keys, every grant, code and refresh
    /// token it holds. Returns whether it existed and the token matched.
    pub async fn delete_client(&self, id: Uuid, registration: &TokenHash) -> Result<bool, Error> {
        let deleted = sqlx::query!(
            "DELETE FROM clients WHERE id = $1 AND registration_token_hash = $2",
            id,
            &registration[..],
        )
        .execute(self.write())
        .await?
        .rows_affected();
        Ok(deleted == 1)
    }
}
