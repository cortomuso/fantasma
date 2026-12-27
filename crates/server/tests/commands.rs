use std::process::{Command, Output};

use sqlx::PgPool;
use url::Url;

/// Runs the real binary against the test's database. Nothing listens on the port it would serve.
fn fantasma(pool: &PgPool, arguments: &[&str]) -> Output {
    let mut database =
        Url::parse(&std::env::var("DATABASE_URL").expect("DATABASE_URL")).expect("database url");
    database.set_path(pool.connect_options().get_database().expect("database"));
    Command::new(env!("CARGO_BIN_EXE_fantasma"))
        .args(arguments)
        .env("FANTASMA_DATABASE_URL", database.as_str())
        .env("FANTASMA_LISTEN", "127.0.0.1:0")
        .env(
            "FANTASMA_KEY_ENCRYPTION_KEY",
            "KioqKioqKioqKioqKioqKioqKioqKioqKioqKioqKio=",
        )
        .output()
        .expect("run")
}

const CREATE_WEB: &[&str] = &[
    "create-client",
    "--name",
    "App",
    "--redirect-uri",
    "https://app.example/cb",
];

fn asks_to_migrate(pool: &PgPool) {
    for arguments in [
        &["serve"] as &[&str],
        &["import", "wikidata", "--season", "2026-27"],
        CREATE_WEB,
    ] {
        let output = fantasma(pool, arguments);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{arguments:?}");
        assert!(error.contains("run `fantasma migrate`"), "{error}");
    }
}

#[sqlx::test(migrations = false)]
async fn an_unmigrated_database_is_named_as_the_problem(pool: PgPool) {
    asks_to_migrate(&pool);
    assert!(fantasma(&pool, &["migrate"]).status.success());
    assert!(fantasma(&pool, CREATE_WEB).status.success());

    sqlx::query(
        "DELETE FROM _sqlx_migrations WHERE version = (SELECT max(version) FROM _sqlx_migrations)",
    )
    .execute(&pool)
    .await
    .expect("an older database");
    asks_to_migrate(&pool);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_database_of_a_newer_version_is_accepted(pool: PgPool) {
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
         VALUES (99991231000000, 'future', true, '', 0)",
    )
    .execute(&pool)
    .await
    .expect("a newer database");
    assert!(fantasma(&pool, CREATE_WEB).status.success());
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_operator_registers_a_phone_app(pool: PgPool) {
    let app = [
        "create-client",
        "--name",
        "App",
        "--redirect-uri",
        "com.example.app:/signed-in",
    ];
    assert!(!fantasma(&pool, &app).status.success(), "not a web address");

    let native = [&app[..], &["--native"]].concat();
    assert!(fantasma(&pool, &native).status.success());
    let stored: (String, String) =
        sqlx::query_as("SELECT application_type, token_endpoint_auth_method FROM clients")
            .fetch_one(&pool)
            .await
            .expect("client");
    assert_eq!(stored, ("native".to_owned(), "none".to_owned()));

    let secret = [&native[..], &["--confidential"]].concat();
    assert!(!fantasma(&pool, &secret).status.success());
}
