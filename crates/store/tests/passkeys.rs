use std::time::Duration;

use fantasma_store::{Added, Ceremony, Db, MAX_PASSKEYS, TokenHash};
use sqlx::PgPool;
use uuid::Uuid;

const TTL: Duration = Duration::from_mins(5);
const SESSION_TTL: Duration = Duration::from_hours(1);
/// Written as Postgres prints `jsonb`, so it reads back byte for byte.
const CREDENTIAL: &str = r#"{"cred": {"counter": 0}}"#;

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

async fn add(db: &Db, account_id: Uuid, credential_id: &[u8]) -> Added {
    db.add_passkey(account_id, credential_id, "Phone", CREDENTIAL)
        .await
        .expect("add")
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_ceremony_is_taken_once_by_its_kind_and_account(pool: PgPool) {
    let db = Db::from_pool(pool);
    let mario = account(&db, "mario@example.it", 1).await;
    let luigi = account(&db, "luigi@example.it", 3).await;
    let state = r#"{"challenge": "abc"}"#;

    let register = db
        .start_ceremony(Ceremony::Register, Some(mario), state, TTL)
        .await
        .expect("start");
    for (kind, account_id) in [
        (Ceremony::Authenticate, None),
        (Ceremony::Register, Some(luigi)),
        (Ceremony::Register, None),
    ] {
        assert_eq!(
            db.take_ceremony(register, kind, account_id)
                .await
                .expect("take"),
            None
        );
    }
    let taken = db
        .take_ceremony(register, Ceremony::Register, Some(mario))
        .await
        .expect("take")
        .expect("state");
    assert_eq!(taken, state);
    assert_eq!(
        db.take_ceremony(register, Ceremony::Register, Some(mario))
            .await
            .expect("take"),
        None
    );

    let sign_in = db
        .start_ceremony(Ceremony::Authenticate, None, state, TTL)
        .await
        .expect("start");
    assert_eq!(
        db.take_ceremony(sign_in, Ceremony::Authenticate, Some(mario))
            .await
            .expect("take"),
        None
    );
    assert!(
        db.take_ceremony(sign_in, Ceremony::Authenticate, None)
            .await
            .expect("take")
            .is_some()
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn expired_ceremonies_are_refused_and_swept(pool: PgPool) {
    let db = Db::from_pool(pool);
    let id = db
        .start_ceremony(Ceremony::Authenticate, None, "{}", TTL)
        .await
        .expect("start");
    db.start_ceremony(Ceremony::Authenticate, None, "{}", TTL)
        .await
        .expect("start");
    sqlx::query("UPDATE webauthn_ceremonies SET expires_at = now() WHERE id = $1")
        .bind(id)
        .execute(db.write())
        .await
        .expect("expire");
    assert_eq!(
        db.take_ceremony(id, Ceremony::Authenticate, None)
            .await
            .expect("take"),
        None
    );
    assert_eq!(db.sweep_expired().await.expect("sweep"), 1);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_credential_belongs_to_one_account(pool: PgPool) {
    let db = Db::from_pool(pool);
    let mario = account(&db, "mario@example.it", 1).await;
    let luigi = account(&db, "luigi@example.it", 3).await;
    let Added::Added(passkey) = add(&db, mario, b"phone").await else {
        panic!("not added");
    };
    assert_eq!(passkey.name, "Phone");
    assert_eq!(passkey.credential_id, b"phone");
    assert_eq!(passkey.last_used_at, None);
    assert_eq!(add(&db, mario, b"phone").await, Added::Duplicate);
    assert_eq!(add(&db, luigi, b"phone").await, Added::Duplicate);

    let stored = db
        .passkey_credential(b"phone")
        .await
        .expect("read")
        .expect("stored");
    assert_eq!(stored.id, passkey.id);
    assert_eq!(stored.account_id, mario);
    assert_eq!(db.passkey_credential(b"laptop").await.expect("read"), None);

    assert!(!db.remove_passkey(luigi, passkey.id).await.expect("remove"));
    assert!(db.remove_passkey(mario, passkey.id).await.expect("remove"));
    assert_eq!(db.passkeys(mario).await.expect("list"), []);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_account_holds_a_bounded_number(pool: PgPool) {
    let db = Db::from_pool(pool);
    let mario = account(&db, "mario@example.it", 1).await;
    for n in 0..MAX_PASSKEYS {
        assert!(matches!(
            add(&db, mario, &n.to_be_bytes()).await,
            Added::Added(_)
        ));
    }
    assert_eq!(add(&db, mario, b"one more").await, Added::Full);
    let held = db.passkeys(mario).await.expect("list");
    assert_eq!(held.len(), usize::try_from(MAX_PASSKEYS).expect("usize"));
    assert!(held.windows(2).all(|pair| pair[0].id < pair[1].id));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn signing_in_records_the_use_and_opens_a_session(pool: PgPool) {
    let db = Db::from_pool(pool);
    let mario = account(&db, "mario@example.it", 1).await;
    let Added::Added(passkey) = add(&db, mario, b"phone").await else {
        panic!("not added");
    };

    let account = db
        .sign_in_with_passkey(passkey.id, None, &hash(20), SESSION_TTL)
        .await
        .expect("sign in")
        .expect("passkey");
    assert_eq!(account.id, mario);
    let session = db.session(&hash(20)).await.expect("session").expect("open");
    assert_eq!(session.account.id, mario);
    let used = db.passkeys(mario).await.expect("list");
    assert!(used[0].last_used_at.is_some());
    assert_eq!(
        db.passkey_credential(b"phone")
            .await
            .expect("read")
            .expect("stored")
            .credential,
        CREDENTIAL
    );

    let counted = r#"{"cred": {"counter": 7}}"#;
    db.sign_in_with_passkey(passkey.id, Some(counted), &hash(21), SESSION_TTL)
        .await
        .expect("sign in")
        .expect("passkey");
    assert_eq!(
        db.passkey_credential(b"phone")
            .await
            .expect("read")
            .expect("stored")
            .credential,
        counted
    );

    db.remove_passkey(mario, passkey.id).await.expect("remove");
    assert_eq!(
        db.sign_in_with_passkey(passkey.id, None, &hash(22), SESSION_TTL)
            .await
            .expect("sign in"),
        None
    );
    assert_eq!(db.session(&hash(22)).await.expect("session"), None);
}
