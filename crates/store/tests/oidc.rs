use std::time::Duration;

use fantasma_store::{CodeGrant, Db, Redemption, RotationPolicy, TokenHash};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

const POLICY: RotationPolicy = RotationPolicy {
    rotate_after: Duration::from_hours(30 * 24),
    publish_ahead: Duration::from_hours(1),
    retire_after: Duration::from_hours(24),
};

fn hash(seed: u8) -> TokenHash {
    [seed; 32]
}

async fn account(db: &Db) -> Uuid {
    db.issue_magic_link(
        &hash(200),
        "mario@example.it",
        None,
        Duration::from_mins(15),
        Duration::from_mins(1),
    )
    .await
    .expect("issue");
    db.sign_in_with_magic_link(&hash(200), &hash(201), Duration::from_hours(1))
        .await
        .expect("sign in")
        .expect("valid")
        .account
        .id
}

fn grant(client_id: Uuid, account_id: Uuid) -> CodeGrant {
    CodeGrant {
        client_id,
        account_id,
        redirect_uri: "https://app.example/callback".into(),
        scope: "openid email".into(),
        code_challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".into(),
        nonce: Some("n-0S6_WzA2Mj".into()),
        auth_time: OffsetDateTime::from_unix_timestamp(1_800_000_000).expect("time"),
    }
}

async fn shift(db: &Db, table_update: &'static str, by: Duration) {
    sqlx::query(table_update)
        .bind(by.as_secs_f64())
        .execute(db.write())
        .await
        .expect("shift");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn creates_and_finds_clients(pool: PgPool) {
    let db = Db::from_pool(pool);
    let uris = vec!["https://app.example/callback".to_owned()];
    let public = db
        .create_client("web", "App", &uris, None)
        .await
        .expect("create");
    assert_eq!(public.name, "App");
    assert_eq!(public.redirect_uris, uris);
    assert_eq!(public.secret_hash, None);
    assert_eq!(db.client(public.id).await.expect("find"), Some(public));

    let confidential = db
        .create_client("web", "Server", &uris, Some(&hash(9)))
        .await
        .expect("create");
    assert_eq!(confidential.secret_hash, Some(hash(9).to_vec()));
    assert_eq!(db.client(Uuid::nil()).await.expect("find"), None);

    let error = db
        .create_client("web", "Nowhere", &[], None)
        .await
        .expect_err("a client needs a redirect URI");
    assert!(error.to_string().contains("check constraint"), "{error}");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_code_redeems_once_and_a_second_presentation_is_a_replay(pool: PgPool) {
    let db = Db::from_pool(pool);
    let account_id = account(&db).await;
    let client = db
        .create_client("web", "App", &["https://app.example/callback".into()], None)
        .await
        .expect("client");
    let grant = grant(client.id, account_id);
    db.create_authorization_code(&hash(1), &grant, Duration::from_mins(1))
        .await
        .expect("code")
        .expect("account and client exist");

    let Redemption::Redeemed(redeemed) = db
        .redeem_authorization_code(&hash(1))
        .await
        .expect("redeem")
    else {
        panic!("a live code redeems");
    };
    assert_eq!(redeemed.grant, grant);
    assert_eq!(redeemed.email, "mario@example.it");
    for (seed, expected) in [
        (1, Redemption::Replayed),
        (1, Redemption::Invalid),
        (2, Redemption::Invalid),
    ] {
        assert_eq!(
            db.redeem_authorization_code(&hash(seed))
                .await
                .expect("redeem"),
            expected
        );
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn expired_codes_do_not_redeem_and_are_swept(pool: PgPool) {
    let db = Db::from_pool(pool);
    let account_id = account(&db).await;
    let client = db
        .create_client("web", "App", &["https://app.example/callback".into()], None)
        .await
        .expect("client");
    for seed in [1, 2] {
        db.create_authorization_code(
            &hash(seed),
            &grant(client.id, account_id),
            Duration::from_mins(1),
        )
        .await
        .expect("code")
        .expect("account and client exist");
    }
    assert!(matches!(
        db.redeem_authorization_code(&hash(2))
            .await
            .expect("redeem"),
        Redemption::Redeemed(_)
    ));
    shift(
        &db,
        "UPDATE authorization_codes SET expires_at = expires_at - make_interval(secs => $1)",
        Duration::from_mins(1),
    )
    .await;
    assert_eq!(
        db.redeem_authorization_code(&hash(1))
            .await
            .expect("redeem"),
        Redemption::Invalid
    );
    assert_eq!(
        db.sweep_expired().await.expect("sweep"),
        1,
        "the spent code, kept only until it expired"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_first_key_signs_at_once_and_successors_wait(pool: PgPool) {
    let db = Db::from_pool(pool);
    assert_eq!(db.signing_keys().await.expect("keys"), []);
    assert!(db.rotation_due(POLICY).await.expect("due"));
    assert!(
        db.rotate_signing_key("k1", b"sealed-1", POLICY)
            .await
            .expect("rotate")
    );
    assert!(!db.rotation_due(POLICY).await.expect("due"));
    assert!(
        !db.rotate_signing_key("k2", b"sealed-2", POLICY)
            .await
            .expect("rotate"),
        "k1 is fresh"
    );
    let keys = db.signing_keys().await.expect("keys");
    assert_eq!(keys.len(), 1);
    assert_eq!(keys[0].kid, "k1");
    assert_eq!(keys[0].sealed_pkcs8, b"sealed-1");
    assert!(keys[0].activates_at <= OffsetDateTime::now_utc());
    assert!(keys[0].activates_in_ms <= 0, "active now");

    shift(
        &db,
        "UPDATE signing_keys SET created_at = created_at - make_interval(secs => $1)",
        POLICY.rotate_after,
    )
    .await;
    assert!(db.rotation_due(POLICY).await.expect("due"));
    assert!(
        db.rotate_signing_key("k2", b"sealed-2", POLICY)
            .await
            .expect("rotate")
    );
    assert!(!db.rotation_due(POLICY).await.expect("due"));
    let keys = db.signing_keys().await.expect("keys");
    assert_eq!(
        keys.iter().map(|key| key.kid.as_str()).collect::<Vec<_>>(),
        ["k1", "k2"]
    );
    let lead = keys[1].activates_at - OffsetDateTime::now_utc();
    assert!(
        lead > time::Duration::minutes(59),
        "published an hour ahead: {lead}"
    );
    assert!(
        (3_500_000..=3_600_000).contains(&keys[1].activates_in_ms),
        "{}",
        keys[1].activates_in_ms
    );

    let retires_at: Option<OffsetDateTime> =
        sqlx::query_scalar("SELECT retires_at FROM signing_keys WHERE kid = 'k1'")
            .fetch_one(db.write())
            .await
            .expect("retires_at");
    assert_eq!(
        retires_at,
        Some(keys[1].activates_at + time::Duration::hours(24))
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn retired_keys_disappear(pool: PgPool) {
    let db = Db::from_pool(pool);
    db.rotate_signing_key("k1", b"sealed-1", POLICY)
        .await
        .expect("rotate");
    shift(
        &db,
        "UPDATE signing_keys SET created_at = created_at - make_interval(secs => $1)",
        POLICY.rotate_after,
    )
    .await;
    db.rotate_signing_key("k2", b"sealed-2", POLICY)
        .await
        .expect("rotate");
    shift(
        &db,
        "UPDATE signing_keys SET retires_at = retires_at - make_interval(secs => $1)",
        POLICY.retire_after + POLICY.publish_ahead,
    )
    .await;
    let keys = db.signing_keys().await.expect("keys");
    assert_eq!(
        keys.iter().map(|key| key.kid.as_str()).collect::<Vec<_>>(),
        ["k2"]
    );
    assert_eq!(db.sweep_expired().await.expect("sweep"), 1);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_lapsed_keyring_restarts_at_once(pool: PgPool) {
    let db = Db::from_pool(pool);
    db.rotate_signing_key("k1", b"sealed-1", POLICY)
        .await
        .expect("rotate");
    sqlx::query("UPDATE signing_keys SET retires_at = now() - interval '1 second'")
        .execute(db.write())
        .await
        .expect("retire");
    assert!(
        db.rotation_due(POLICY).await.expect("due"),
        "a fresh key that no longer publishes"
    );
    assert!(
        db.rotate_signing_key("k2", b"sealed-2", POLICY)
            .await
            .expect("rotate")
    );
    let keys = db.signing_keys().await.expect("keys");
    assert_eq!(keys.len(), 1);
    assert!(
        keys[0].activates_at <= OffsetDateTime::now_utc(),
        "no wait when nothing signs"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn concurrent_rotations_mint_one_key(pool: PgPool) {
    let db = Db::from_pool(pool);
    let attempts = (0..8).map(|n| {
        let db = db.clone();
        async move {
            db.rotate_signing_key(&format!("k{n}"), b"sealed", POLICY)
                .await
                .expect("rotate")
        }
    });
    let stored = futures_join_all(attempts).await;
    assert_eq!(stored.iter().filter(|stored| **stored).count(), 1);
    assert_eq!(db.signing_keys().await.expect("keys").len(), 1);
}

async fn futures_join_all<F: Future<Output = bool> + Send + 'static>(
    futures: impl Iterator<Item = F>,
) -> Vec<bool> {
    let handles: Vec<_> = futures.map(tokio::spawn).collect();
    let mut results = Vec::new();
    for handle in handles {
        results.push(handle.await.expect("task"));
    }
    results
}
