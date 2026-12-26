//! Stops one transaction partway, so a test decides which of two takes a row first.

use std::time::Duration;

use fantasma_store::Db;
use sqlx::{PgPool, Postgres, Transaction};
use tokio::task::JoinHandle;
use uuid::Uuid;

pub async fn delete_account(db: &Db, account_id: Uuid) {
    assert!(
        db.delete_account(account_id, &[0; 32])
            .await
            .expect("delete account")
    );
}

/// How many connections to the test database are blocked on a lock.
async fn lock_waiters(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity
         WHERE datname = current_database() AND wait_event_type = 'Lock'",
    )
    .fetch_one(pool)
    .await
    .expect("waiters")
}

/// Waits until a connection to the test database is blocked on a lock.
pub async fn wait_for_a_lock_waiter(pool: &PgPool) {
    while lock_waiters(pool).await == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Waits until `task` blocks on a lock behind one other connection, or ends.
pub async fn wait_until_blocked<T>(pool: &PgPool, task: &JoinHandle<T>) {
    while !task.is_finished() && lock_waiters(pool).await < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Takes the row locks of `select`, which names the rows by `id`, until the transaction ends.
pub async fn hold(pool: &PgPool, select: &'static str, id: Uuid) -> Transaction<'static, Postgres> {
    let mut pause = pool.begin().await.expect("begin");
    let held = sqlx::query(select)
        .bind(id)
        .execute(&mut *pause)
        .await
        .expect("hold");
    assert_ne!(held.rows_affected(), 0, "{select}");
    pause
}

/// Starts deleting the account and stops the deletion once it has ended the memberships, as it
/// deletes `alone`, a league with nobody else in it. Ending the transaction lets it go on.
pub async fn deletion_underway(
    db: &Db,
    pool: &PgPool,
    account_id: Uuid,
    alone: Uuid,
) -> (Transaction<'static, Postgres>, JoinHandle<()>) {
    let pause = hold(
        pool,
        "SELECT FROM leagues WHERE id = $1 FOR KEY SHARE",
        alone,
    )
    .await;
    let db = db.clone();
    let deleting = tokio::spawn(async move { delete_account(&db, account_id).await });
    wait_for_a_lock_waiter(pool).await;
    (pause, deleting)
}
