use std::io::ErrorKind;
use std::time::Duration;

use fantasma_store::{Config, Db, Error};
use sqlx::PgPool;

fn env(key: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| panic!("{key} is unset: run the tests with `just test`"))
}

fn database_url(params: &str) -> String {
    let url = env("DATABASE_URL");
    if params.is_empty() {
        url
    } else if url.contains('?') {
        format!("{url}&{params}")
    } else {
        format!("{url}?{params}")
    }
}

fn config(write_url: String, read_url: Option<String>) -> Config {
    Config {
        write_url,
        read_url,
        max_connections: 2,
        acquire_timeout: Duration::from_secs(3),
    }
}

#[tokio::test]
async fn connects_migrates_and_pings_with_a_shared_pool() {
    let db = Db::connect(&config(database_url(""), None))
        .await
        .expect("connect");
    db.migrate().await.expect("migrate");
    db.ping().await.expect("ping");
}

#[tokio::test]
async fn connects_a_separate_read_pool() {
    let db = Db::connect(&config(database_url(""), Some(database_url(""))))
        .await
        .expect("connect");
    db.ping().await.expect("ping");
    assert_eq!(db.write().size(), 1);
    assert_eq!(db.read().size(), 1);
}

#[tokio::test]
async fn reports_an_unreachable_database() {
    let mut config = config("postgres://nobody@127.0.0.1:1/nothing".into(), None);
    config.acquire_timeout = Duration::from_millis(200);
    assert!(Db::connect(&config).await.is_err());
}

#[tokio::test]
async fn verifies_the_server_certificate() {
    let verified = database_url(&format!(
        "sslmode=verify-full&sslrootcert={}",
        env("DATABASE_CERT")
    ));
    let db = Db::connect(&config(verified, None))
        .await
        .expect("connect over verified TLS");
    let encrypted: bool =
        sqlx::query_scalar("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()")
            .fetch_one(db.read())
            .await
            .expect("ssl status");
    assert!(encrypted);
}

#[tokio::test]
async fn rejects_an_untrusted_server_certificate() {
    Db::connect(&config(database_url("sslmode=require"), None))
        .await
        .expect("the same server accepts TLS without verification");

    let error = Db::connect(&config(database_url("sslmode=verify-full"), None))
        .await
        .expect_err("an untrusted certificate is rejected");
    assert!(
        matches!(&error, Error::Database(sqlx::Error::Io(io)) if io.kind() == ErrorKind::InvalidData),
        "{error:?}"
    );
    assert!(error.to_string().contains("certificate"), "{error}");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn deleting_an_account_a_league_or_a_client_finds_what_references_it_by_index(pool: PgPool) {
    let unindexed: Vec<String> = sqlx::query_scalar(
        "WITH RECURSIVE deleted (relation) AS (
             SELECT unnest('{accounts,leagues,clients}'::regclass[])::oid
             UNION
             SELECT conrelid FROM pg_constraint JOIN deleted ON confrelid = relation
             WHERE contype = 'f' AND confdeltype = 'c'
         )
         SELECT conname::text FROM pg_constraint JOIN deleted ON confrelid = relation
         WHERE contype = 'f' AND NOT EXISTS (
             SELECT FROM pg_index
                  JOIN pg_attribute ON attrelid = indrelid AND attnum = indkey[0]
             WHERE indrelid = conrelid AND attnum = ANY (conkey)
               AND (indpred IS NULL
                    OR pg_get_expr(indpred, indrelid) = format('(%I IS NOT NULL)', attname)))
         ORDER BY conname",
    )
    .fetch_all(&pool)
    .await
    .expect("foreign keys");
    assert_eq!(unindexed, Vec::<String>::new());
}
