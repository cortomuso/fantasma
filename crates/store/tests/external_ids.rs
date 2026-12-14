use fantasma_store::{Db, ExternalId, Mapping, TokenHash};
use sqlx::PgPool;
use sqlx::error::DatabaseError;
use uuid::Uuid;

const CHECK_VIOLATION: &str = "23514";

fn uris() -> Vec<String> {
    vec!["https://app.example/callback".into()]
}

async fn player(pool: &PgPool, source_id: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO players (name, source, source_id, licence) \
         VALUES ('Lautaro Martínez', 'wikidata', $1, 'CC0-1.0') RETURNING id",
    )
    .bind(source_id)
    .fetch_one(pool)
    .await
    .expect("player")
}

async fn writer(db: &Db, seed: u8) -> Uuid {
    let hash: TokenHash = [seed; 32];
    let client = db
        .create_registry_writer("Registry Bot", &uris(), &hash)
        .await
        .expect("writer");
    assert!(client.registry_writer);
    client.id
}

fn id(input: &str) -> ExternalId {
    input.parse().expect("valid external id")
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn only_confidential_clients_can_write_the_registry(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let public = db
        .create_client("Fanta App", &uris(), None)
        .await
        .expect("public client");
    assert!(!public.registry_writer);

    let error = sqlx::query("UPDATE clients SET registry_writer = true WHERE id = $1")
        .bind(public.id)
        .execute(&pool)
        .await
        .expect_err("a public client cannot be a registry writer");
    assert_eq!(
        error.as_database_error().and_then(DatabaseError::code),
        Some(CHECK_VIOLATION.into())
    );
}

/// The parser at the API boundary and the table's constraints accept exactly the same ids.
#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_parser_and_the_schema_agree(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let player = player(&pool, "Q1").await;
    let client = writer(&db, 1).await;
    let longest_namespace = "a".repeat(32);
    let longest_id = "9".repeat(64);
    let candidates = [
        "sportmonks:123".to_owned(),
        "0:x".to_owned(),
        "a-b:x".to_owned(),
        "fb-ref:a:b/c?d=e".to_owned(),
        "x:!~".to_owned(),
        format!("{longest_namespace}:1"),
        format!("{longest_namespace}a:1"),
        format!("x:{longest_id}"),
        format!("x:{longest_id}9"),
        ":1".to_owned(),
        "-a:1".to_owned(),
        "Sportmonks:1".to_owned(),
        "sport_monks:1".to_owned(),
        "sportmönks:1".to_owned(),
        "x:".to_owned(),
        "x:1 2".to_owned(),
        "x:1\t".to_owned(),
        "x:1\n".to_owned(),
        "x:é".to_owned(),
    ];
    for candidate in candidates {
        let (namespace, external_id) = candidate.split_once(':').expect("a colon");
        let stored = sqlx::query(
            "INSERT INTO external_ids (namespace, external_id, player_id, client_id) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(namespace)
        .bind(external_id)
        .bind(player)
        .bind(client)
        .execute(&pool)
        .await;
        assert_eq!(
            candidate.parse::<ExternalId>().is_ok(),
            stored.is_ok(),
            "{candidate:?}: {stored:?}"
        );
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn writes_report_what_they_changed(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let lautaro = player(&pool, "Q1").await;
    let barella = player(&pool, "Q2").await;
    let first = writer(&db, 1).await;
    let second = writer(&db, 2).await;
    let sportmonks = id("sportmonks:123");
    let written_by = || async {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT client_id FROM external_ids WHERE namespace = 'sportmonks'",
        )
        .fetch_one(&pool)
        .await
        .expect("writer")
    };

    let map = |player, client| db.map_external_id(&sportmonks, player, client);
    assert_eq!(map(lautaro, first).await.expect("map"), Mapping::Created);
    assert_eq!(map(lautaro, second).await.expect("map"), Mapping::Unchanged);
    assert_eq!(written_by().await, first);
    assert_eq!(map(barella, second).await.expect("map"), Mapping::Replaced);
    assert_eq!(written_by().await, second);
    assert_eq!(
        map(Uuid::nil(), first).await.expect("map"),
        Mapping::UnknownPlayer
    );
    assert_eq!(
        db.external_id_player(&sportmonks).await.expect("read"),
        Some(barella)
    );

    db.unmap_external_id(&sportmonks).await.expect("unmap");
    db.unmap_external_id(&sportmonks)
        .await
        .expect("unmap again");
    assert_eq!(
        db.external_id_player(&sportmonks).await.expect("read"),
        None
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn mappings_outlive_the_writer_that_made_them(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let lautaro = player(&pool, "Q1").await;
    let client = writer(&db, 1).await;
    let sportmonks = id("sportmonks:123");
    db.map_external_id(&sportmonks, lautaro, client)
        .await
        .expect("map");

    sqlx::query("DELETE FROM clients WHERE id = $1")
        .bind(client)
        .execute(&pool)
        .await
        .expect("delete the writer");
    assert_eq!(
        db.external_id_player(&sportmonks).await.expect("read"),
        Some(lautaro)
    );
}
