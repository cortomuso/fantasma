use std::time::Duration;

use fantasma_store::{
    Ceremony, CodeGrant, Db, Joined, RefreshGrant, RefreshLifetime, Role, TokenHash,
};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

const SESSION_TTL: Duration = Duration::from_hours(1);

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
    db.sign_in_with_magic_link(&hash(seed), &hash(seed + 1), SESSION_TTL)
        .await
        .expect("sign in")
        .expect("valid")
        .account
        .id
}

/// Gives `account_id` a passkey, a grant, a refresh token family and a ceremony.
async fn populate(db: &Db, account_id: Uuid, seed: u8) {
    let client = db
        .create_client(
            &format!("App {seed}"),
            &["https://app.example/callback".into()],
            None,
        )
        .await
        .expect("client");
    db.add_passkey(account_id, &[seed], "Phone", "{}")
        .await
        .expect("passkey");
    db.save_grant(account_id, client.id, &["openid".into()])
        .await
        .expect("grant");
    let auth_time = OffsetDateTime::now_utc();
    let code = CodeGrant {
        client_id: client.id,
        account_id,
        redirect_uri: "https://app.example/callback".into(),
        scope: "openid offline_access".into(),
        code_challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".into(),
        nonce: None,
        auth_time,
    };
    db.create_authorization_code(&hash(seed), &code, Duration::from_mins(1))
        .await
        .expect("code");
    let created = db
        .create_refresh_family(
            &hash(seed),
            Uuid::from_bytes([seed; 16]),
            &hash(seed),
            &RefreshGrant {
                client_id: client.id,
                account_id,
                scope: "openid offline_access".into(),
                auth_time,
            },
            &RefreshLifetime {
                idle: Duration::from_hours(1),
                absolute: Duration::from_hours(2),
            },
        )
        .await
        .expect("refresh");
    assert!(created);
    db.start_ceremony(
        Ceremony::Register,
        Some(account_id),
        "{}",
        Duration::from_mins(5),
    )
    .await
    .expect("ceremony");
}

/// `table` is always one of [`OWNED`].
async fn count(db: &Db, table: &'static str, account_id: Uuid) -> i64 {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM {table} WHERE account_id = $1"
    )))
    .bind(account_id)
    .fetch_one(db.write())
    .await
    .expect("count")
}

const OWNED: [&str; 5] = [
    "sessions",
    "passkeys",
    "grants",
    "refresh_tokens",
    "webauthn_ceremonies",
];

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn exports_live_data_only(pool: PgPool) {
    let db = Db::from_pool(pool);
    assert_eq!(db.account_data(Uuid::nil()).await.expect("export"), None);
    let mario = account(&db, "mario@example.it", 1).await;
    populate(&db, mario, 10).await;
    let luigi = account(&db, "luigi@example.it", 3).await;
    populate(&db, luigi, 20).await;
    sqlx::query("UPDATE sessions SET expires_at = now() WHERE account_id = $1")
        .bind(mario)
        .execute(db.write())
        .await
        .expect("expire");
    account(&db, "mario@example.it", 5).await;
    let owned = db
        .create_league(mario, "Fantacalcio del bar", "Mario")
        .await
        .expect("league")
        .expect("account");
    let other = db
        .create_league(luigi, "Lega di Luigi", "Luigi")
        .await
        .expect("league")
        .expect("account");
    db.create_invite(luigi, other.id, &hash(40), Duration::from_hours(1), None)
        .await
        .expect("invite")
        .expect("allowed");
    let Joined::Joined(joined) = db
        .accept_invite(&hash(40), mario, "Supermario")
        .await
        .expect("join")
    else {
        panic!("not joined");
    };
    db.remove_member(mario, other.id, joined.member_id)
        .await
        .expect("leave")
        .expect("allowed");

    let data = db
        .account_data(mario)
        .await
        .expect("export")
        .expect("account");
    assert_eq!(data.account.email, "mario@example.it");
    assert_eq!(data.sessions.len(), 1, "the expired session is gone");
    assert_eq!(data.passkeys.len(), 1);
    assert_eq!(data.passkeys[0].credential_id, [10]);
    assert_eq!(data.grants.len(), 1);
    assert_eq!(data.grants[0].client_name, "App 10");
    assert_eq!(data.refresh_tokens.len(), 1);
    assert_eq!(data.refresh_tokens[0].scope, "openid offline_access");
    let memberships: Vec<_> = data
        .memberships
        .iter()
        .map(|membership| {
            (
                membership.league_id,
                membership.league_name.as_str(),
                membership.member_id,
                membership.display_name.as_str(),
                membership.role,
                membership.left_at.is_some(),
            )
        })
        .collect();
    assert_eq!(
        memberships,
        [
            (
                owned.id,
                "Fantacalcio del bar",
                owned.member_id,
                "Mario",
                Role::Owner,
                false
            ),
            (
                other.id,
                "Lega di Luigi",
                joined.member_id,
                "Supermario",
                Role::Member,
                true
            ),
        ],
        "every membership, past ones too, oldest first"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn deleting_an_account_takes_everything_it_owns(pool: PgPool) {
    let db = Db::from_pool(pool);
    let mario = account(&db, "mario@example.it", 1).await;
    populate(&db, mario, 10).await;
    let luigi = account(&db, "luigi@example.it", 3).await;
    populate(&db, luigi, 20).await;
    for (seed, email) in [(30, "mario@example.it"), (31, "luigi@example.it")] {
        db.issue_magic_link(
            &hash(seed),
            email,
            None,
            Duration::from_mins(15),
            Duration::ZERO,
        )
        .await
        .expect("issue");
    }
    let league = db
        .create_league(luigi, "Fantacalcio del bar", "Luigi")
        .await
        .expect("league")
        .expect("account");
    db.create_invite(luigi, league.id, &hash(32), Duration::from_hours(1), None)
        .await
        .expect("invite")
        .expect("allowed");
    db.accept_invite(&hash(32), mario, "Mario")
        .await
        .expect("join");

    assert!(db.delete_account(mario, &hash(2)).await.expect("delete"));
    assert_eq!(db.account(mario).await.expect("read"), None);
    for table in OWNED {
        assert_eq!(count(&db, table, mario).await, 0, "{table}");
        assert_eq!(count(&db, table, luigi).await, 1, "{table}");
    }
    let links: Vec<String> = sqlx::query_scalar("SELECT email FROM magic_links ORDER BY email")
        .fetch_all(db.write())
        .await
        .expect("links");
    assert_eq!(links, ["luigi@example.it"]);
    let members: Vec<(Option<Uuid>, String)> =
        sqlx::query_as("SELECT account_id, display_name FROM league_members ORDER BY display_name")
            .fetch_all(db.write())
            .await
            .expect("members");
    assert_eq!(
        members,
        [(None, "Deleted user".into()), (Some(luigi), "Luigi".into())],
        "other members' leagues keep the departed member"
    );
    assert!(!db.delete_account(mario, &hash(2)).await.expect("delete"));
}
