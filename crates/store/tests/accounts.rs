use std::time::Duration;

use fantasma_store::{Db, Error, REPLICA_WAIT, SWEEP_BATCH, TokenHash};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

const TTL: Duration = Duration::from_mins(15);
const COOLDOWN: Duration = Duration::from_mins(1);
const SESSION_TTL: Duration = Duration::from_hours(24);
/// How much longer than `REPLICA_WAIT` a replica wait may take before the test calls it hung.
const SLACK: Duration = Duration::from_secs(5);

fn hash(seed: u8) -> TokenHash {
    [seed; 32]
}

/// Moves every link and session `by` into the past, as if that much time had gone by.
async fn age(db: &Db, by: Duration) {
    for update in [
        "UPDATE magic_links SET created_at = created_at - make_interval(secs => $1),
                                expires_at = expires_at - make_interval(secs => $1)",
        "UPDATE sessions SET created_at = created_at - make_interval(secs => $1),
                             expires_at = expires_at - make_interval(secs => $1)",
    ] {
        sqlx::query(update)
            .bind(by.as_secs_f64())
            .execute(db.write())
            .await
            .expect("age");
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_link_signs_in_once(pool: PgPool) {
    let db = Db::from_pool(pool);
    assert!(
        db.issue_magic_link(&hash(1), "mario@example.it", None, TTL, COOLDOWN)
            .await
            .expect("issue")
    );

    let sign_in = db
        .sign_in_with_magic_link(&hash(1), &hash(10), SESSION_TTL)
        .await
        .expect("sign in")
        .expect("valid link");
    assert_eq!(sign_in.account.email, "mario@example.it");
    assert_eq!(sign_in.return_to, None);
    let session = db.session(&hash(10)).await.expect("session").expect("open");
    assert_eq!(session.account, sign_in.account);
    assert!(session.authenticated_at >= sign_in.account.created_at);
    assert!(session.age < Duration::from_secs(5), "{:?}", session.age);
    assert_eq!(
        db.account(sign_in.account.id).await.expect("account"),
        Some(sign_in.account)
    );

    let reused = db
        .sign_in_with_magic_link(&hash(1), &hash(11), SESSION_TTL)
        .await
        .expect("sign in");
    assert_eq!(reused, None);
    assert_eq!(db.session(&hash(11)).await.expect("session"), None);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn later_sign_ins_reuse_the_account(pool: PgPool) {
    let db = Db::from_pool(pool);
    db.issue_magic_link(&hash(1), "mario@example.it", None, TTL, COOLDOWN)
        .await
        .expect("issue");
    let first = db
        .sign_in_with_magic_link(&hash(1), &hash(10), SESSION_TTL)
        .await
        .expect("sign in");
    let tuple =
        || sqlx::query_scalar::<_, String>("SELECT xmin::text FROM accounts").fetch_one(db.write());
    let written = tuple().await.expect("xmin");
    age(&db, COOLDOWN).await;
    db.issue_magic_link(&hash(2), "mario@example.it", None, TTL, COOLDOWN)
        .await
        .expect("issue");
    let second = db
        .sign_in_with_magic_link(&hash(2), &hash(11), SESSION_TTL)
        .await
        .expect("sign in");
    assert_eq!(
        first.expect("first").account,
        second.expect("second").account
    );
    assert_eq!(
        tuple().await.expect("xmin"),
        written,
        "signing in again leaves the account row alone"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_link_remembers_where_to_return(pool: PgPool) {
    let db = Db::from_pool(pool);
    let return_to = "/oauth/authorize?client_id=x";
    db.issue_magic_link(&hash(1), "mario@example.it", Some(return_to), TTL, COOLDOWN)
        .await
        .expect("issue");
    let sign_in = db
        .sign_in_with_magic_link(&hash(1), &hash(10), SESSION_TTL)
        .await
        .expect("sign in")
        .expect("valid");
    assert_eq!(sign_in.return_to.as_deref(), Some(return_to));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn links_to_one_address_are_throttled(pool: PgPool) {
    let db = Db::from_pool(pool);
    assert!(
        db.issue_magic_link(&hash(1), "mario@example.it", None, TTL, COOLDOWN)
            .await
            .expect("issue")
    );
    assert!(
        !db.issue_magic_link(&hash(2), "mario@example.it", None, TTL, COOLDOWN)
            .await
            .expect("issue")
    );
    assert!(
        db.issue_magic_link(&hash(3), "luigi@example.it", None, TTL, COOLDOWN)
            .await
            .expect("issue")
    );
    assert_eq!(
        db.sign_in_with_magic_link(&hash(2), &hash(10), SESSION_TTL)
            .await
            .expect("sign in"),
        None
    );

    age(&db, COOLDOWN).await;
    assert!(
        db.issue_magic_link(&hash(4), "mario@example.it", None, TTL, COOLDOWN)
            .await
            .expect("issue")
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn concurrent_requests_for_one_address_issue_one_link(pool: PgPool) {
    let db = Db::from_pool(pool);
    let mut requests = tokio::task::JoinSet::new();
    for seed in 1..=20 {
        let db = db.clone();
        requests.spawn(async move {
            db.issue_magic_link(&hash(seed), "mario@example.it", None, TTL, COOLDOWN)
                .await
                .expect("issue")
        });
    }
    let issued = requests
        .join_all()
        .await
        .into_iter()
        .filter(|&issued| issued);
    assert_eq!(issued.count(), 1);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn revoking_a_link_lifts_the_cooldown(pool: PgPool) {
    let db = Db::from_pool(pool);
    db.issue_magic_link(&hash(1), "mario@example.it", None, TTL, COOLDOWN)
        .await
        .expect("issue");
    db.revoke_magic_link(&hash(1)).await.expect("revoke");
    assert_eq!(
        db.sign_in_with_magic_link(&hash(1), &hash(10), SESSION_TTL)
            .await
            .expect("sign in"),
        None
    );
    assert!(
        db.issue_magic_link(&hash(2), "mario@example.it", None, TTL, COOLDOWN)
            .await
            .expect("issue")
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn expired_links_and_sessions_stop_working(pool: PgPool) {
    let db = Db::from_pool(pool);
    db.issue_magic_link(&hash(1), "mario@example.it", None, TTL, COOLDOWN)
        .await
        .expect("issue");
    db.issue_magic_link(&hash(2), "luigi@example.it", None, TTL, COOLDOWN)
        .await
        .expect("issue");
    db.sign_in_with_magic_link(&hash(2), &hash(10), TTL)
        .await
        .expect("sign in")
        .expect("valid");

    age(&db, TTL).await;
    assert_eq!(
        db.sign_in_with_magic_link(&hash(1), &hash(11), SESSION_TTL)
            .await
            .expect("sign in"),
        None
    );
    assert_eq!(db.session(&hash(10)).await.expect("session"), None);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn ended_sessions_stop_working(pool: PgPool) {
    let db = Db::from_pool(pool);
    db.issue_magic_link(&hash(1), "mario@example.it", None, TTL, COOLDOWN)
        .await
        .expect("issue");
    db.sign_in_with_magic_link(&hash(1), &hash(10), SESSION_TTL)
        .await
        .expect("sign in")
        .expect("valid");
    db.end_session(&hash(10)).await.expect("end");
    assert_eq!(db.session(&hash(10)).await.expect("session"), None);
    db.end_session(&hash(10))
        .await
        .expect("ending twice is fine");
}

/// A replica that has not caught up: the same database, but its tables are empty copies.
async fn lagging_replica(pool: &PgPool) -> PgPool {
    sqlx::raw_sql(
        "CREATE SCHEMA lagging;
         CREATE TABLE lagging.accounts (LIKE public.accounts);
         CREATE TABLE lagging.sessions (LIKE public.sessions);",
    )
    .execute(pool)
    .await
    .expect("schema");
    let options = (*pool.connect_options())
        .clone()
        .options([("search_path", "lagging")]);
    PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("replica")
}

/// Copies the primary's accounts and sessions to the lagging replica.
async fn replicate(pool: &PgPool) {
    sqlx::raw_sql(
        "DELETE FROM lagging.sessions;
         DELETE FROM lagging.accounts;
         INSERT INTO lagging.accounts SELECT * FROM public.accounts;
         INSERT INTO lagging.sessions SELECT * FROM public.sessions;",
    )
    .execute(pool)
    .await
    .expect("replicate");
}

/// Replicates every 20 ms until aborted, like a replica that trails the primary by that much.
fn replicate_continuously(pool: &PgPool) -> tokio::task::JoinHandle<()> {
    let pool = pool.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(20)).await;
            replicate(&pool).await;
        }
    })
}

/// Runs a write that waits for the replica, failing the test if the wait outlives its cap.
async fn timed<T>(write: impl Future<Output = T>) -> (T, Duration) {
    let start = tokio::time::Instant::now();
    let output = tokio::time::timeout(REPLICA_WAIT + SLACK, write)
        .await
        .expect("the replica wait ends at its cap");
    (output, start.elapsed())
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn sign_in_and_sign_out_wait_for_the_replica(pool: PgPool) {
    let replica = lagging_replica(&pool).await;
    let db = Db::with_replica(pool.clone(), replica);
    db.ping().await.expect("both pools answer");
    db.issue_magic_link(&hash(1), "mario@example.it", None, TTL, COOLDOWN)
        .await
        .expect("issue");
    let replication = replicate_continuously(&pool);
    let (signed_in, _) = timed(db.sign_in_with_magic_link(&hash(1), &hash(10), SESSION_TTL)).await;
    let signed_in = signed_in.expect("sign in").expect("valid");
    assert_eq!(
        db.session(&hash(10))
            .await
            .expect("session")
            .expect("on the replica right after sign-in")
            .account,
        signed_in.account
    );

    let (ended, _) = timed(db.end_session(&hash(10))).await;
    ended.expect("end");
    assert_eq!(
        db.session(&hash(10)).await.expect("session"),
        None,
        "gone from the replica right after sign-out"
    );
    replication.abort();

    pool.close().await;
    assert_eq!(
        db.session(&hash(11))
            .await
            .expect("never reaches the primary"),
        None
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_failing_replica_fails_sign_out_but_not_sign_in(pool: PgPool) {
    let replica = lagging_replica(&pool).await;
    replica.close().await;
    let db = Db::with_replica(pool.clone(), replica);
    db.issue_magic_link(&hash(1), "mario@example.it", None, TTL, COOLDOWN)
        .await
        .expect("issue");
    db.sign_in_with_magic_link(&hash(1), &hash(10), SESSION_TTL)
        .await
        .expect("signed in on the primary")
        .expect("valid");
    db.end_session(&hash(10))
        .await
        .expect_err("the replica cannot confirm the sign-out");
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM sessions")
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(left, 0);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn sign_in_and_sign_out_stop_waiting_at_the_cap(pool: PgPool) {
    let replica = lagging_replica(&pool).await;
    let db = Db::with_replica(pool.clone(), replica);
    db.issue_magic_link(&hash(1), "mario@example.it", None, TTL, COOLDOWN)
        .await
        .expect("issue");
    let (signed_in, waited) =
        timed(db.sign_in_with_magic_link(&hash(1), &hash(10), SESSION_TTL)).await;
    signed_in.expect("sign in").expect("valid");
    assert!(waited >= REPLICA_WAIT, "sign-in waited {waited:?}");
    assert_eq!(db.session(&hash(10)).await.expect("session"), None);
    assert!(
        db.fresh_session(&hash(10))
            .await
            .expect("session")
            .is_some(),
        "a fresh session falls back to the primary"
    );

    replicate(&pool).await;
    let (ended, waited) = timed(db.end_session(&hash(10))).await;
    assert!(
        matches!(ended, Err(Error::ReplicaBehind)),
        "sign-out fails rather than report a revocation the replica ignores"
    );
    assert!(waited >= REPLICA_WAIT, "sign-out waited {waited:?}");
    assert!(
        db.session(&hash(10)).await.expect("session").is_some(),
        "the replica never applied the sign-out"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn sweeps_only_what_expired(pool: PgPool) {
    let db = Db::from_pool(pool);
    db.issue_magic_link(&hash(1), "mario@example.it", None, TTL, COOLDOWN)
        .await
        .expect("issue");
    db.issue_magic_link(&hash(2), "luigi@example.it", None, TTL, COOLDOWN)
        .await
        .expect("issue");
    db.sign_in_with_magic_link(&hash(2), &hash(10), TTL)
        .await
        .expect("sign in")
        .expect("valid");
    assert_eq!(db.sweep_expired().await.expect("sweep"), 0);

    age(&db, TTL).await;
    db.issue_magic_link(&hash(3), "anna@example.it", None, TTL, COOLDOWN)
        .await
        .expect("issue");
    assert_eq!(
        db.sweep_expired().await.expect("sweep"),
        2,
        "one link, one session"
    );
    assert!(
        db.sign_in_with_magic_link(&hash(3), &hash(11), SESSION_TTL)
            .await
            .expect("sign in")
            .is_some()
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn sweeps_a_backlog_in_batches(pool: PgPool) {
    let db = Db::from_pool(pool);
    db.issue_magic_link(&hash(1), "mario@example.it", None, TTL, COOLDOWN)
        .await
        .expect("issue");
    db.sign_in_with_magic_link(&hash(1), &hash(10), SESSION_TTL)
        .await
        .expect("sign in")
        .expect("valid");
    let backlog = SWEEP_BATCH * 2 + 1;
    sqlx::query(
        "INSERT INTO sessions (token_hash, account_id, expires_at)
         SELECT sha256(n::text::bytea), account_id, now() - interval '1 second'
         FROM generate_series(1, $1) AS n, (SELECT account_id FROM sessions) AS signed_in",
    )
    .bind(backlog)
    .execute(db.write())
    .await
    .expect("backlog");

    assert_eq!(
        db.sweep_expired().await.expect("sweep"),
        backlog.unsigned_abs()
    );
    assert!(db.session(&hash(10)).await.expect("session").is_some());
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn stores_only_normalized_addresses(pool: PgPool) {
    let db = Db::from_pool(pool);
    let error = db
        .issue_magic_link(&hash(1), "Mario@example.it", None, TTL, COOLDOWN)
        .await
        .expect_err("the schema rejects mixed case");
    assert!(error.to_string().contains("check constraint"), "{error}");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_link_names_its_address_until_used(pool: PgPool) {
    let db = Db::from_pool(pool);
    db.issue_magic_link(&hash(1), "mario@example.it", None, TTL, COOLDOWN)
        .await
        .expect("issue");
    assert_eq!(
        db.magic_link_email(&hash(1))
            .await
            .expect("read")
            .as_deref(),
        Some("mario@example.it")
    );
    db.sign_in_with_magic_link(&hash(1), &hash(10), SESSION_TTL)
        .await
        .expect("sign in")
        .expect("valid");
    assert_eq!(db.magic_link_email(&hash(1)).await.expect("read"), None);
    db.issue_magic_link(&hash(2), "luigi@example.it", None, TTL, COOLDOWN)
        .await
        .expect("issue");
    age(&db, TTL).await;
    assert_eq!(db.magic_link_email(&hash(2)).await.expect("read"), None);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn ending_all_sessions_spares_other_accounts(pool: PgPool) {
    let db = Db::from_pool(pool);
    let mut accounts = Vec::new();
    for (seed, email) in [
        (1, "mario@example.it"),
        (2, "mario@example.it"),
        (3, "luigi@example.it"),
    ] {
        db.issue_magic_link(&hash(seed), email, None, TTL, Duration::ZERO)
            .await
            .expect("issue");
        accounts.push(
            db.sign_in_with_magic_link(&hash(seed), &hash(seed + 10), SESSION_TTL)
                .await
                .expect("sign in")
                .expect("valid")
                .account
                .id,
        );
    }
    db.end_all_sessions(accounts[0], &hash(11))
        .await
        .expect("end");
    assert_eq!(db.session(&hash(11)).await.expect("session"), None);
    assert_eq!(db.session(&hash(12)).await.expect("session"), None);
    assert!(db.session(&hash(13)).await.expect("session").is_some());
}
