//! What a request finds, and leaves behind, when its account or its client goes at the same moment.

use std::time::Duration;

use fantasma_store::{
    Added, Change, ClientMetadata, CodeGrant, Db, Error, Gone, Joined, LeagueChanges, Redemption,
    RefreshGrant, RefreshLifetime, StoredChange, TokenHash,
};
use sqlx::{PgPool, Postgres, Transaction};
use time::OffsetDateTime;
use tokio::task::JoinHandle;
use uuid::Uuid;

mod locks;

use locks::{delete_account, deletion_underway, hold, wait_for_a_lock_waiter, wait_until_blocked};

const EMAIL: &str = "mario@example.it";
const MINUTE: Duration = Duration::from_mins(1);
const LIFETIME: RefreshLifetime = RefreshLifetime {
    idle: MINUTE,
    absolute: MINUTE,
};
const FAMILY: Uuid = Uuid::from_u128(1);
const LINK: TokenHash = [1; 32];
const SESSION: TokenHash = [2; 32];
const CODE: TokenHash = [3; 32];
const REFRESH: TokenHash = [4; 32];
const REGISTRATION: TokenHash = [5; 32];
const NEXT_CODE: TokenHash = [6; 32];
const CODES: &str = "SELECT FROM authorization_codes WHERE account_id = $1 FOR UPDATE";

async fn account(db: &Db) -> Uuid {
    sqlx::query_scalar("INSERT INTO accounts (email) VALUES ($1) RETURNING id")
        .bind(EMAIL)
        .fetch_one(db.write())
        .await
        .expect("account")
}

/// Deletes the account as [`deletion_underway`] does, through a league it owns alone.
async fn deletion_of(
    db: &Db,
    pool: &PgPool,
    account_id: Uuid,
) -> (Transaction<'static, Postgres>, JoinHandle<()>) {
    let alone = db
        .create_league(account_id, "Fantacalcio del bar", "Mario")
        .await
        .expect("create")
        .expect("account exists");
    deletion_underway(db, pool, account_id, alone.id).await
}

/// An account and an application that holds its code `CODE`, with no grant kept.
async fn code_given(db: &Db) -> CodeGrant {
    let account_id = account(db).await;
    let metadata = ClientMetadata {
        name: "App".into(),
        redirect_uris: vec!["https://app.example/callback".into()],
        application_type: "native".into(),
        token_endpoint_auth_method: "none".into(),
        grant_types: vec!["authorization_code".into(), "refresh_token".into()],
    };
    let client = db
        .register_client(&metadata, None, &REGISTRATION)
        .await
        .expect("client");
    let code = CodeGrant {
        client_id: client.id,
        account_id,
        redirect_uri: "https://app.example/callback".into(),
        scope: "openid offline_access".into(),
        code_challenge: "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM".into(),
        nonce: None,
        auth_time: OffsetDateTime::from_unix_timestamp(1_800_000_000).expect("time"),
    };
    db.create_authorization_code(&CODE, &code, MINUTE)
        .await
        .expect("code")
        .expect("account and client exist");
    code
}

/// An account that allowed an application, whose code `CODE` is redeemed but not exchanged yet.
async fn redeemed(db: &Db) -> RefreshGrant {
    let code = code_given(db).await;
    db.save_grant(code.account_id, code.client_id, &["openid".into()])
        .await
        .expect("grant")
        .expect("account and client exist");
    assert!(matches!(
        db.redeem_authorization_code(&CODE).await.expect("redeem"),
        Redemption::Redeemed(_)
    ));
    RefreshGrant {
        client_id: code.client_id,
        account_id: code.account_id,
        scope: code.scope,
        auth_time: code.auth_time,
    }
}

/// Which of the two parties to a code goes.
#[derive(Debug, Clone, Copy)]
enum Party {
    Account,
    Client,
}

/// What `request` gives when it starts as one party to a code is being deleted, and has to wait to
/// know whether it goes.
async fn as_it_goes<T: Send + 'static, F>(
    db: &Db,
    party: Party,
    request: impl FnOnce(Db, CodeGrant) -> F,
) -> T
where
    F: Future<Output = Result<T, Error>> + Send + 'static,
{
    let pool = db.write();
    let code = code_given(db).await;
    let (account_id, client_id) = (code.account_id, code.client_id);
    let pause = hold(pool, CODES, account_id).await;
    let deleting = {
        let db = db.clone();
        tokio::spawn(async move {
            match party {
                Party::Account => delete_account(&db, account_id).await,
                Party::Client => assert!(
                    db.delete_client(client_id, &REGISTRATION)
                        .await
                        .expect("delete client")
                ),
            }
        })
    };
    wait_for_a_lock_waiter(pool).await;
    let requesting = tokio::spawn(request(db.clone(), code));
    wait_until_blocked(pool, &requesting).await;
    pause.commit().await.expect("commit");

    deleting.await.expect("deletion");
    requesting.await.expect("task").expect("request")
}

/// What there is of an account and of the applications it allowed, one entry per row.
async fn rows(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT 'account' AS row FROM accounts
         UNION ALL SELECT 'client' FROM clients
         UNION ALL SELECT 'code' FROM authorization_codes
         UNION ALL SELECT 'grant' FROM grants
         UNION ALL SELECT 'link' FROM magic_links
         UNION ALL SELECT 'passkey' FROM passkeys
         UNION ALL SELECT 'refresh token' FROM refresh_tokens
         UNION ALL SELECT 'session' FROM sessions
         ORDER BY row",
    )
    .fetch_all(pool)
    .await
    .expect("rows")
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_link_does_not_sign_in_to_an_account_about_to_be_deleted(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&db).await;
    db.issue_magic_link(&LINK, EMAIL, None, MINUTE, MINUTE)
        .await
        .expect("issue");

    let (pause, deleting) = deletion_of(&db, &pool, mario).await;
    let signing_in = {
        let db = db.clone();
        tokio::spawn(async move { db.sign_in_with_magic_link(&LINK, &SESSION, MINUTE).await })
    };
    wait_until_blocked(&pool, &signing_in).await;
    pause.commit().await.expect("commit");

    deleting.await.expect("deletion");
    assert_eq!(signing_in.await.expect("task").expect("sign in"), None);
    assert_eq!(rows(&pool).await, Vec::<String>::new());
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_link_does_not_bring_back_the_account_it_was_sent_to(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&db).await;
    db.issue_magic_link(&LINK, EMAIL, None, MINUTE, MINUTE)
        .await
        .expect("issue");
    sqlx::query(
        "INSERT INTO sessions (token_hash, account_id, expires_at)
         VALUES ($1, $2, now() + interval '1 minute')",
    )
    .bind(&[0_u8; 32][..])
    .bind(mario)
    .execute(&pool)
    .await
    .expect("session");

    // The session goes after its account and before the links, so the account's row is gone by the
    // time the deletion stops.
    let pause = hold(
        &pool,
        "SELECT FROM sessions WHERE account_id = $1 FOR UPDATE",
        mario,
    )
    .await;
    let deleting = {
        let db = db.clone();
        tokio::spawn(async move { delete_account(&db, mario).await })
    };
    wait_for_a_lock_waiter(&pool).await;
    let signing_in = {
        let db = db.clone();
        tokio::spawn(async move { db.sign_in_with_magic_link(&LINK, &SESSION, MINUTE).await })
    };
    wait_until_blocked(&pool, &signing_in).await;
    pause.commit().await.expect("commit");

    deleting.await.expect("deletion");
    assert_eq!(signing_in.await.expect("task").expect("sign in"), None);
    assert_eq!(rows(&pool).await, Vec::<String>::new());
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_passkey_does_not_sign_in_to_an_account_being_deleted(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&db).await;
    let Added::Added(passkey) = db
        .add_passkey(mario, b"phone", "Phone", r#"{"cred": {"counter": 0}}"#)
        .await
        .expect("add")
    else {
        panic!("not added");
    };

    let (pause, deleting) = deletion_of(&db, &pool, mario).await;
    let signing_in = {
        let db = db.clone();
        tokio::spawn(async move {
            db.sign_in_with_passkey(passkey.id, None, &SESSION, MINUTE)
                .await
        })
    };
    wait_until_blocked(&pool, &signing_in).await;
    pause.commit().await.expect("commit");

    deleting.await.expect("deletion");
    assert_eq!(signing_in.await.expect("task").expect("sign in"), None);
    assert_eq!(rows(&pool).await, Vec::<String>::new());
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_code_starts_no_family_for_an_account_being_deleted(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let grant = redeemed(&db).await;

    let (pause, deleting) = deletion_of(&db, &pool, grant.account_id).await;
    let exchanging = {
        let db = db.clone();
        tokio::spawn(async move {
            db.create_refresh_family(&CODE, FAMILY, &REFRESH, &grant, &LIFETIME)
                .await
        })
    };
    wait_until_blocked(&pool, &exchanging).await;
    pause.commit().await.expect("commit");

    deleting.await.expect("deletion");
    assert!(!exchanging.await.expect("task").expect("exchange"));
    assert_eq!(rows(&pool).await, ["client"]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_client_is_deleted_as_it_exchanges_a_code(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let grant = redeemed(&db).await;

    let pause = hold(&pool, CODES, grant.account_id).await;
    let client_id = grant.client_id;
    let exchanging = {
        let db = db.clone();
        tokio::spawn(async move {
            db.create_refresh_family(&CODE, FAMILY, &REFRESH, &grant, &LIFETIME)
                .await
        })
    };
    wait_for_a_lock_waiter(&pool).await;
    let deleting = {
        let db = db.clone();
        tokio::spawn(async move { db.delete_client(client_id, &REGISTRATION).await })
    };
    wait_until_blocked(&pool, &deleting).await;
    pause.commit().await.expect("commit");

    assert!(exchanging.await.expect("task").expect("exchange"));
    assert!(deleting.await.expect("task").expect("delete"));
    assert_eq!(rows(&pool).await, ["account"]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deleted_account_has_no_grant_left_to_revoke(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let grant = redeemed(&db).await;

    let pause = hold(&pool, CODES, grant.account_id).await;
    let deleting = {
        let db = db.clone();
        tokio::spawn(async move { delete_account(&db, grant.account_id).await })
    };
    wait_for_a_lock_waiter(&pool).await;
    let revoking = {
        let db = db.clone();
        tokio::spawn(async move { db.revoke_grant(grant.account_id, grant.client_id).await })
    };
    wait_until_blocked(&pool, &revoking).await;
    pause.commit().await.expect("commit");

    deleting.await.expect("deletion");
    assert!(!revoking.await.expect("task").expect("revoke"));
    assert_eq!(rows(&pool).await, ["client"]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deleted_client_has_no_grant_left_to_revoke(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let grant = redeemed(&db).await;

    let pause = hold(&pool, CODES, grant.account_id).await;
    let deleting = {
        let db = db.clone();
        tokio::spawn(async move { db.delete_client(grant.client_id, &REGISTRATION).await })
    };
    wait_for_a_lock_waiter(&pool).await;
    let revoking = {
        let db = db.clone();
        tokio::spawn(async move { db.revoke_grant(grant.account_id, grant.client_id).await })
    };
    wait_until_blocked(&pool, &revoking).await;
    pause.commit().await.expect("commit");

    assert!(deleting.await.expect("task").expect("delete"));
    assert!(!revoking.await.expect("task").expect("revoke"));
    assert_eq!(rows(&pool).await, ["account"]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_code_is_replayed_as_its_grant_is_revoked(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let grant = redeemed(&db).await;
    assert!(
        db.create_refresh_family(&CODE, FAMILY, &REFRESH, &grant, &LIFETIME)
            .await
            .expect("family")
    );

    let pause = hold(&pool, CODES, grant.account_id).await;
    let replaying = {
        let db = db.clone();
        tokio::spawn(async move { db.redeem_authorization_code(&CODE).await })
    };
    wait_for_a_lock_waiter(&pool).await;
    let revoking = {
        let db = db.clone();
        tokio::spawn(async move { db.revoke_grant(grant.account_id, grant.client_id).await })
    };
    wait_until_blocked(&pool, &revoking).await;
    pause.commit().await.expect("commit");

    assert!(matches!(
        replaying.await.expect("task").expect("replay"),
        Redemption::Replayed
    ));
    assert!(revoking.await.expect("task").expect("revoke"));
    assert_eq!(rows(&pool).await, ["account", "client"]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_revoked_grant_leaves_no_family_to_a_code_being_exchanged(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let grant = redeemed(&db).await;
    let (account_id, client_id) = (grant.account_id, grant.client_id);

    let pause = hold(&pool, CODES, account_id).await;
    let exchanging = {
        let db = db.clone();
        tokio::spawn(async move {
            db.create_refresh_family(&CODE, FAMILY, &REFRESH, &grant, &LIFETIME)
                .await
        })
    };
    wait_for_a_lock_waiter(&pool).await;
    let revoking = {
        let db = db.clone();
        tokio::spawn(async move { db.revoke_grant(account_id, client_id).await })
    };
    wait_until_blocked(&pool, &revoking).await;
    pause.commit().await.expect("commit");

    assert!(exchanging.await.expect("task").expect("exchange"));
    assert!(revoking.await.expect("task").expect("revoke"));
    assert_eq!(rows(&pool).await, ["account", "client"]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deleted_account_gives_no_code(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let answer = as_it_goes(&db, Party::Account, |db, code| async move {
        db.create_authorization_code(&NEXT_CODE, &code, MINUTE)
            .await
    })
    .await;
    assert_eq!(answer, Err(Gone::Account));
    assert_eq!(rows(&pool).await, ["client"]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deleted_client_is_given_no_code(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let answer = as_it_goes(&db, Party::Client, |db, code| async move {
        db.create_authorization_code(&NEXT_CODE, &code, MINUTE)
            .await
    })
    .await;
    assert_eq!(answer, Err(Gone::Client));
    assert_eq!(rows(&pool).await, ["account"]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deleted_account_allows_no_client(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let answer = as_it_goes(&db, Party::Account, |db, code| async move {
        db.save_grant(code.account_id, code.client_id, &["openid".into()])
            .await
    })
    .await;
    assert_eq!(answer, Err(Gone::Account));
    assert_eq!(rows(&pool).await, ["client"]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deleted_client_is_allowed_nothing(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let answer = as_it_goes(&db, Party::Client, |db, code| async move {
        db.save_grant(code.account_id, code.client_id, &["openid".into()])
            .await
    })
    .await;
    assert_eq!(answer, Err(Gone::Client));
    assert_eq!(rows(&pool).await, ["account"]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deleted_account_gets_no_passkey(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let answer = as_it_goes(&db, Party::Account, |db, code| async move {
        db.add_passkey(code.account_id, b"phone", "Phone", "{}")
            .await
    })
    .await;
    assert_eq!(answer, Added::NoSuchAccount);
    assert_eq!(rows(&pool).await, ["client"]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deleted_account_starts_no_registration(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let answer = as_it_goes(&db, Party::Account, |db, code| async move {
        db.start_registration_ceremony(code.account_id, "{}", MINUTE)
            .await
    })
    .await;
    assert_eq!(answer, None);
}

/// Mario and Luigi own every other of three leagues they are both in.
#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn two_members_of_the_same_leagues_are_deleted_at_once(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mut accounts = Vec::new();
    for email in [EMAIL, "luigi@example.it", "peach@example.it"] {
        let account: Uuid =
            sqlx::query_scalar("INSERT INTO accounts (email) VALUES ($1) RETURNING id")
                .bind(email)
                .fetch_one(&pool)
                .await
                .expect("account");
        accounts.push(account);
    }
    let [mario, luigi, peach] = accounts[..] else {
        unreachable!("three accounts")
    };
    let mut leagues = Vec::new();
    for (code, owner, other) in [(1, mario, luigi), (2, luigi, mario), (3, mario, luigi)] {
        let league = db
            .create_league(owner, "Fantacalcio del bar", "Owner")
            .await
            .expect("create")
            .expect("account exists");
        db.create_invite(owner, league.id, &[code; 32], MINUTE, None)
            .await
            .expect("invite")
            .expect("allowed");
        for account in [other, peach] {
            assert!(matches!(
                db.accept_invite(&[code; 32], account, "Member")
                    .await
                    .expect("join"),
                Joined::Joined(_)
            ));
        }
        leagues.push(league.id);
    }

    // Mario's deletion has recorded what it did to the first league when it stops at the second.
    let pause = hold(
        &pool,
        "SELECT FROM leagues WHERE id = $1 FOR UPDATE",
        leagues[1],
    )
    .await;
    let marios = {
        let db = db.clone();
        tokio::spawn(async move { delete_account(&db, mario).await })
    };
    wait_for_a_lock_waiter(&pool).await;
    let luigis = {
        let db = db.clone();
        tokio::spawn(async move { delete_account(&db, luigi).await })
    };
    wait_until_blocked(&pool, &luigis).await;
    pause.commit().await.expect("commit");
    marios.await.expect("Mario's deletion");
    luigis.await.expect("Luigi's deletion");

    for (league_id, promotions) in leagues.into_iter().zip([2, 1, 2]) {
        let LeagueChanges::Page { changes, .. } = db
            .league_changes(league_id, Some(2), 50)
            .await
            .expect("changes")
        else {
            panic!("changes gone");
        };
        let left = changes
            .iter()
            .filter(|change| {
                matches!(
                    change.change,
                    StoredChange::Known(Change::MemberLeft { .. })
                )
            })
            .count();
        assert_eq!((left, changes.len() - left), (2, promotions));
    }
}
