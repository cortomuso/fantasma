use std::time::Duration;

use fantasma_store::{
    CodeGrant, Db, Redemption, RefreshGrant, RefreshLifetime, Rotation, TokenHash,
};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

const LIFETIME: RefreshLifetime = RefreshLifetime {
    idle: Duration::from_hours(30 * 24),
    absolute: Duration::from_hours(365 * 24),
};

fn hash(seed: u8) -> TokenHash {
    [seed; 32]
}

/// Issues the code `code` for `grant` and redeems it, as the token endpoint does before it starts a family.
async fn redeemed_code(db: &Db, code: u8, grant: &RefreshGrant) {
    let code_grant = CodeGrant {
        client_id: grant.client_id,
        account_id: grant.account_id,
        redirect_uri: "https://app.example/callback".into(),
        scope: grant.scope.clone(),
        code_challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".into(),
        nonce: None,
        auth_time: grant.auth_time,
    };
    db.create_authorization_code(&hash(code), &code_grant, Duration::from_mins(1))
        .await
        .expect("code")
        .expect("account and client exist");
    assert!(matches!(
        db.redeem_authorization_code(&hash(code))
            .await
            .expect("redeem"),
        Redemption::Redeemed(_)
    ));
}

async fn start_family(
    db: &Db,
    code: u8,
    family: Uuid,
    token: u8,
    grant: &RefreshGrant,
    lifetime: &RefreshLifetime,
) {
    redeemed_code(db, code, grant).await;
    assert!(
        db.create_refresh_family(&hash(code), family, &hash(token), grant, lifetime)
            .await
            .expect("family")
    );
}

struct Fixture {
    db: Db,
    grant: RefreshGrant,
    family: Uuid,
}

async fn fixture(pool: PgPool) -> Fixture {
    let db = Db::from_pool(pool);
    db.issue_magic_link(
        &hash(200),
        "mario@example.it",
        None,
        Duration::from_mins(15),
        Duration::from_mins(1),
    )
    .await
    .expect("issue");
    let account_id = db
        .sign_in_with_magic_link(&hash(200), &hash(201), Duration::from_hours(1))
        .await
        .expect("sign in")
        .expect("valid")
        .account
        .id;
    let client = db
        .create_client("web", "App", &["https://app.example/callback".into()], None)
        .await
        .expect("client");
    let grant = RefreshGrant {
        client_id: client.id,
        account_id,
        scope: "openid offline_access".into(),
        auth_time: OffsetDateTime::from_unix_timestamp(1_800_000_000).expect("time"),
    };
    let family = Uuid::from_bytes([1; 16]);
    start_family(&db, 100, family, 1, &grant, &LIFETIME).await;
    Fixture { db, grant, family }
}

impl Fixture {
    async fn rotate(&self, presented: u8, next: u8) -> Rotation {
        self.narrow(presented, next, None).await
    }

    async fn narrow(&self, presented: u8, next: u8, scope: Option<&str>) -> Rotation {
        self.db
            .rotate_refresh_token(
                self.family,
                &hash(presented),
                &hash(next),
                self.grant.client_id,
                scope,
                LIFETIME.idle,
            )
            .await
            .expect("rotate")
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn rotates_from_secret_to_secret(pool: PgPool) {
    let f = fixture(pool).await;
    let Rotation::Rotated { grant, email } = f.rotate(1, 2).await else {
        panic!("the current secret rotates");
    };
    assert_eq!(grant, f.grant);
    assert_eq!(email, "mario@example.it");
    assert!(matches!(f.rotate(2, 3).await, Rotation::Rotated { .. }));

    let active =
        f.db.active_refresh_token(f.family, &hash(3))
            .await
            .expect("active")
            .expect("live");
    assert_eq!(active.grant, f.grant);
    assert!(active.expires_at > OffsetDateTime::now_utc() + time::Duration::days(29));
    assert_eq!(
        f.db.active_refresh_token(f.family, &hash(2))
            .await
            .expect("active"),
        None
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn replaying_a_stale_secret_revokes_the_family(pool: PgPool) {
    let f = fixture(pool).await;
    assert!(matches!(f.rotate(1, 2).await, Rotation::Rotated { .. }));
    assert_eq!(f.rotate(1, 9).await, Rotation::Replayed);
    assert_eq!(
        f.rotate(2, 3).await,
        Rotation::Invalid,
        "the legitimate holder is cut off too"
    );
    assert_eq!(
        f.db.active_refresh_token(f.family, &hash(2))
            .await
            .expect("active"),
        None
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_token_works_only_for_its_client(pool: PgPool) {
    let f = fixture(pool).await;
    let other =
        f.db.create_client("web", "Other", &["https://other.example/cb".into()], None)
            .await
            .expect("client");
    let rotation =
        f.db.rotate_refresh_token(f.family, &hash(1), &hash(2), other.id, None, LIFETIME.idle)
            .await
            .expect("rotate");
    assert_eq!(rotation, Rotation::Invalid);
    assert!(
        matches!(f.rotate(1, 2).await, Rotation::Rotated { .. }),
        "and stays usable by it"
    );
    assert!(
        !f.db
            .revoke_refresh_family(f.family, other.id)
            .await
            .expect("revoke")
    );
    assert!(
        f.db.revoke_refresh_family(f.family, f.grant.client_id)
            .await
            .expect("revoke")
    );
    assert_eq!(f.rotate(2, 3).await, Rotation::Invalid);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn idle_and_absolute_lifetimes_both_end_a_family(pool: PgPool) {
    let f = fixture(pool).await;
    sqlx::query("UPDATE refresh_tokens SET expires_at = now() - interval '1 second'")
        .execute(f.db.write())
        .await
        .expect("idle out");
    assert_eq!(f.rotate(1, 2).await, Rotation::Invalid);
    assert_eq!(f.db.sweep_expired().await.expect("sweep"), 1);

    let family = Uuid::from_bytes([2; 16]);
    let short = RefreshLifetime {
        idle: Duration::from_hours(24),
        absolute: Duration::from_hours(1),
    };
    start_family(&f.db, 101, family, 5, &f.grant, &short).await;
    let rotation =
        f.db.rotate_refresh_token(
            family,
            &hash(5),
            &hash(6),
            f.grant.client_id,
            None,
            short.idle,
        )
        .await
        .expect("rotate");
    assert!(matches!(rotation, Rotation::Rotated { .. }));
    let active =
        f.db.active_refresh_token(family, &hash(6))
            .await
            .expect("active")
            .expect("live");
    assert!(
        active.expires_at <= OffsetDateTime::now_utc() + time::Duration::hours(1),
        "rotation never extends past the absolute lifetime"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn another_client_cannot_trigger_replay_detection(pool: PgPool) {
    let f = fixture(pool).await;
    let other =
        f.db.create_client("web", "Other", &["https://other.example/cb".into()], None)
            .await
            .expect("client");
    let rotation =
        f.db.rotate_refresh_token(f.family, &hash(9), &hash(2), other.id, None, LIFETIME.idle)
            .await
            .expect("rotate");
    assert_eq!(rotation, Rotation::Invalid);
    assert!(
        matches!(f.rotate(1, 2).await, Rotation::Rotated { .. }),
        "the family survives"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn narrowing_beyond_the_grant_keeps_the_secret(pool: PgPool) {
    let f = fixture(pool).await;
    assert_eq!(
        f.narrow(1, 2, Some("openid email")).await,
        Rotation::Widened
    );
    let Rotation::Rotated { grant, .. } = f.narrow(1, 3, Some("openid")).await else {
        panic!("a narrower scope rotates");
    };
    assert_eq!(grant.scope, f.grant.scope, "the family keeps its grant");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn unknown_families_are_invalid(pool: PgPool) {
    let f = fixture(pool).await;
    let rotation =
        f.db.rotate_refresh_token(
            Uuid::from_bytes([3; 16]),
            &hash(1),
            &hash(2),
            f.grant.client_id,
            None,
            LIFETIME.idle,
        )
        .await
        .expect("rotate");
    assert_eq!(rotation, Rotation::Invalid);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn racing_rotations_end_the_family(pool: PgPool) {
    let f = fixture(pool).await;
    let race = |next: u8| {
        let db = f.db.clone();
        let (family, client) = (f.family, f.grant.client_id);
        tokio::spawn(async move {
            db.rotate_refresh_token(family, &hash(1), &hash(next), client, None, LIFETIME.idle)
                .await
                .expect("rotate")
        })
    };
    let (a, b) = (race(2), race(3));
    let outcomes = [a.await.expect("task"), b.await.expect("task")];
    assert_eq!(
        outcomes
            .iter()
            .filter(|o| matches!(o, Rotation::Rotated { .. }))
            .count(),
        1
    );
    assert!(outcomes.contains(&Rotation::Replayed));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn deleting_the_account_ends_its_families(pool: PgPool) {
    let f = fixture(pool).await;
    sqlx::query("DELETE FROM accounts")
        .execute(f.db.write())
        .await
        .expect("delete");
    assert_eq!(f.rotate(1, 2).await, Rotation::Invalid);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn presenting_its_code_again_revokes_a_family(pool: PgPool) {
    let f = fixture(pool).await;
    assert_eq!(
        f.db.redeem_authorization_code(&hash(100))
            .await
            .expect("replay"),
        Redemption::Replayed
    );
    assert_eq!(f.rotate(1, 2).await, Rotation::Invalid);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn no_family_starts_from_a_code_presented_again(pool: PgPool) {
    let f = fixture(pool).await;
    redeemed_code(&f.db, 102, &f.grant).await;
    assert_eq!(
        f.db.redeem_authorization_code(&hash(102))
            .await
            .expect("replay"),
        Redemption::Replayed
    );

    let family = Uuid::from_bytes([2; 16]);
    assert!(
        !f.db
            .create_refresh_family(&hash(102), family, &hash(7), &f.grant, &LIFETIME)
            .await
            .expect("family")
    );
    assert_eq!(
        f.db.active_refresh_token(family, &hash(7))
            .await
            .expect("active"),
        None
    );
}

/// Waits until `count` connections to the test database are blocked on a lock.
async fn wait_for_lock_waiters(db: &Db, count: i64) {
    loop {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'",
        )
        .fetch_one(db.write())
        .await
        .expect("waiters");
        if waiting == count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_replay_queued_behind_the_family_being_created_still_revokes_it(pool: PgPool) {
    let f = fixture(pool).await;
    redeemed_code(&f.db, 102, &f.grant).await;
    let family = Uuid::from_bytes([2; 16]);
    let mut holder = f.db.write().begin().await.expect("begin");
    sqlx::query("SELECT 1 FROM authorization_codes WHERE code_hash = $1 FOR UPDATE")
        .bind(&hash(102)[..])
        .execute(&mut *holder)
        .await
        .expect("lock the code");

    let creating = {
        let (db, grant) = (f.db.clone(), f.grant.clone());
        tokio::spawn(async move {
            db.create_refresh_family(&hash(102), family, &hash(7), &grant, &LIFETIME)
                .await
                .expect("family")
        })
    };
    wait_for_lock_waiters(&f.db, 1).await;
    let replaying = {
        let db = f.db.clone();
        tokio::spawn(async move {
            db.redeem_authorization_code(&hash(102))
                .await
                .expect("replay")
        })
    };
    wait_for_lock_waiters(&f.db, 2).await;
    holder.commit().await.expect("release");

    assert!(creating.await.expect("task"), "first in line, so created");
    assert_eq!(replaying.await.expect("task"), Redemption::Replayed);
    assert_eq!(
        f.db.active_refresh_token(family, &hash(7))
            .await
            .expect("active"),
        None
    );
}
