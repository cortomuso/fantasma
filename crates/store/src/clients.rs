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
    /// May write the shared external ID mappings with a `client_credentials` token.
    pub registry_writer: bool,
    pub created_at: OffsetDateTime,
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
    /// An operator-created web client allowed both grants, confidential when it has a secret.
    pub async fn create_client(
        &self,
        name: &str,
        redirect_uris: &[String],
        secret_hash: Option<&TokenHash>,
    ) -> Result<Client, Error> {
        self.insert_client(name, redirect_uris, secret_hash, false)
            .await
    }

    /// An operator-created confidential client that may also write the external ID mappings.
    pub async fn create_registry_writer(
        &self,
        name: &str,
        redirect_uris: &[String],
        secret_hash: &TokenHash,
    ) -> Result<Client, Error> {
        self.insert_client(name, redirect_uris, Some(secret_hash), true)
            .await
    }

    async fn insert_client(
        &self,
        name: &str,
        redirect_uris: &[String],
        secret_hash: Option<&TokenHash>,
        registry_writer: bool,
    ) -> Result<Client, Error> {
        let method = if secret_hash.is_some() {
            "client_secret_basic"
        } else {
            "none"
        };
        Ok(sqlx::query_as!(
            Client,
            "INSERT INTO clients (name, redirect_uris, secret_hash, application_type,
                                  token_endpoint_auth_method, grant_types, registry_writer)
             VALUES ($1, $2, $3, 'web', $4, '{authorization_code,refresh_token}', $5)
             RETURNING id, name, redirect_uris, secret_hash, application_type,
                       token_endpoint_auth_method, grant_types, registry_writer, created_at",
            name,
            redirect_uris,
            secret_hash.map(|hash| &hash[..]),
            method,
            registry_writer,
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
                       token_endpoint_auth_method, grant_types, registry_writer, created_at",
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
                    token_endpoint_auth_method, grant_types, registry_writer, created_at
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
                    token_endpoint_auth_method, grant_types, registry_writer, created_at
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
                       token_endpoint_auth_method, grant_types, registry_writer, created_at",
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
