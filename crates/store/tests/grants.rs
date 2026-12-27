use std::time::Duration;

use fantasma_store::{CodeGrant, Db, RefreshGrant, RefreshLifetime, TokenHash};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

fn hash(seed: u8) -> TokenHash {
    [seed; 32]
}

async fn account(db: &Db, email: &str, seed: u8) -> Uuid {
    db.issue_magic_link(
        &hash(seed),
        email,
        None,
        Duration::from_mins(15),
        Duration::from_mins(1),
    )
    .await
    .expect("issue");
    db.sign_in_with_magic_link(&hash(seed), &hash(seed + 1), Duration::from_hours(1))
        .await
        .expect("sign in")
        .expect("valid")
        .account
        .id
}

async fn client(db: &Db, name: &str) -> Uuid {
    db.create_client("web", name, &["https://app.example/callback".into()], None)
        .await
        .expect("client")
        .id
}

fn scopes(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn consent_only_widens_a_grant(pool: PgPool) {
    let db = Db::from_pool(pool);
    let mario = account(&db, "mario@example.it", 100).await;
    let app = client(&db, "App").await;
    assert_eq!(db.granted_scopes(mario, app).await.expect("scopes"), None);

    db.save_grant(mario, app, &scopes(&["openid", "leagues:read"]))
        .await
        .expect("save")
        .expect("account and client exist");
    db.save_grant(mario, app, &scopes(&["openid", "email"]))
        .await
        .expect("save")
        .expect("account and client exist");
    assert_eq!(
        db.granted_scopes(mario, app).await.expect("scopes"),
        Some(scopes(&["email", "leagues:read", "openid"]))
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn lists_an_accounts_grants_by_keyset(pool: PgPool) {
    let db = Db::from_pool(pool);
    let mario = account(&db, "mario@example.it", 100).await;
    let luigi = account(&db, "luigi@example.it", 110).await;
    let mut apps = Vec::new();
    for name in ["One", "Two", "Three"] {
        let app = client(&db, name).await;
        db.save_grant(mario, app, &scopes(&["openid"]))
            .await
            .expect("save")
            .expect("account and client exist");
        apps.push(app);
    }
    db.save_grant(luigi, apps[0], &scopes(&["email"]))
        .await
        .expect("save")
        .expect("account and client exist");
    apps.sort();

    let first = db.grants(mario, None, 2).await.expect("page");
    assert_eq!(
        first
            .iter()
            .map(|grant| grant.client_id)
            .collect::<Vec<_>>(),
        apps[..2]
    );
    let rest = db
        .grants(mario, Some(first[1].client_id), 2)
        .await
        .expect("page");
    assert_eq!(
        rest.iter().map(|grant| grant.client_id).collect::<Vec<_>>(),
        apps[2..]
    );
    assert_eq!(rest[0].scopes, scopes(&["openid"]));
    assert!(["One", "Two", "Three"].contains(&rest[0].client_name.as_str()));
    assert_eq!(db.grants(luigi, None, 10).await.expect("page").len(), 1);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn revoking_withdraws_the_grant_its_refresh_tokens_and_pending_codes(pool: PgPool) {
    let db = Db::from_pool(pool);
    let mario = account(&db, "mario@example.it", 100).await;
    let app = client(&db, "App").await;
    let other = client(&db, "Other").await;
    let auth_time = OffsetDateTime::from_unix_timestamp(1_800_000_000).expect("time");
    for (seed, client_id) in [(10u8, app), (20, other)] {
        db.save_grant(mario, client_id, &scopes(&["openid", "offline_access"]))
            .await
            .expect("save")
            .expect("account and client exist");
        let refresh = RefreshGrant {
            client_id,
            account_id: mario,
            scope: "openid offline_access".into(),
            auth_time,
        };
        let code = CodeGrant {
            client_id,
            account_id: mario,
            redirect_uri: "https://app.example/callback".into(),
            scope: "openid".into(),
            code_challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".into(),
            nonce: None,
            auth_time,
        };
        db.create_authorization_code(&hash(seed), &code, Duration::from_mins(1))
            .await
            .expect("code")
            .expect("account and client exist");
        let family = Uuid::from_bytes([seed; 16]);
        let created = db
            .create_refresh_family(
                &hash(seed),
                family,
                &hash(1),
                &refresh,
                &RefreshLifetime {
                    idle: Duration::from_hours(1),
                    absolute: Duration::from_hours(2),
                },
            )
            .await
            .expect("family");
        assert!(created);
    }

    assert!(db.revoke_grant(mario, app).await.expect("revoke"));
    assert!(!db.revoke_grant(mario, app).await.expect("revoke twice"));
    assert_eq!(db.granted_scopes(mario, app).await.expect("scopes"), None);
    let left: Vec<(Uuid, i64)> = sqlx::query_as(
        "SELECT client_id, count(*) FROM (
             SELECT client_id FROM refresh_tokens UNION ALL SELECT client_id FROM authorization_codes
         ) AS issued GROUP BY client_id",
    )
    .fetch_all(db.write())
    .await
    .expect("left");
    assert_eq!(
        left,
        [(other, 2)],
        "only the other client keeps its tokens and code"
    );
    assert!(
        db.granted_scopes(mario, other)
            .await
            .expect("scopes")
            .is_some()
    );
}
