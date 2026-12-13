mod accounts;
mod clients;
mod grants;
mod oidc;
mod refresh;

use std::time::Duration;

use sqlx::migrate::{MigrateError, Migrator};
use sqlx::postgres::{PgPool, PgPoolOptions};

pub use accounts::{Account, SWEEP_BATCH, Session, SignIn, TokenHash};
pub use clients::{Client, ClientMetadata};
pub use grants::Grant;
pub use oidc::{CodeGrant, RedeemedCode, RotationPolicy, StoredKey};
pub use refresh::{ActiveRefresh, RefreshGrant, RefreshLifetime, Rotation};

pub static MIGRATOR: Migrator = sqlx::migrate!();

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Migrate(#[from] MigrateError),
}

#[derive(Debug, Clone)]
pub struct Config {
    pub write_url: String,
    pub read_url: Option<String>,
    pub max_connections: u32,
    pub acquire_timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct Db {
    write: PgPool,
    read: PgPool,
}

impl Db {
    pub async fn connect(config: &Config) -> Result<Self, Error> {
        let options = PgPoolOptions::new()
            .max_connections(config.max_connections)
            .acquire_timeout(config.acquire_timeout);
        let write = options.clone().connect(&config.write_url).await?;
        let read = match &config.read_url {
            Some(url) => options.connect(url).await?,
            None => write.clone(),
        };
        Ok(Self { write, read })
    }

    #[must_use]
    pub fn from_pool(pool: PgPool) -> Self {
        Self {
            write: pool.clone(),
            read: pool,
        }
    }

    pub async fn migrate(&self) -> Result<(), Error> {
        MIGRATOR.run(&self.write).await?;
        Ok(())
    }

    pub async fn ping(&self) -> Result<(), Error> {
        sqlx::query("SELECT 1").execute(&self.write).await?;
        sqlx::query("SELECT 1").execute(&self.read).await?;
        Ok(())
    }

    #[must_use]
    pub fn write(&self) -> &PgPool {
        &self.write
    }

    #[must_use]
    pub fn read(&self) -> &PgPool {
        &self.read
    }
}
