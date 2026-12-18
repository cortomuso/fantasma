use std::time::Duration;

use fantasma_store::{AddedSeason, Db, Joined, MyLeague, Role, TokenHash};
use sqlx::PgPool;
use uuid::Uuid;

/// A well-formed id that names nothing.
const MISSING: Uuid = Uuid::from_u128(0x01a2_76f3_0000_7000_8000_0000_0000_0000);
const WEEK: Duration = Duration::from_hours(24 * 7);

async fn account(pool: &PgPool, email: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO accounts (email) VALUES ($1) RETURNING id")
        .bind(email)
        .fetch_one(pool)
        .await
        .expect("account")
}

async fn season(pool: &PgPool) -> Uuid {
    sqlx::query_scalar(
        "WITH serie_a AS (
             INSERT INTO competitions (name, source, source_id, licence)
             VALUES ('Serie A', 'wikidata', 'Q15804', 'CC0-1.0') RETURNING id
         )
         INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
         SELECT id, '2026-27', '2026-08-23', '2027-05-30', 'wikidata', 'Q1', 'CC0-1.0' FROM serie_a
         RETURNING id",
    )
    .fetch_one(pool)
    .await
    .expect("season")
}

async fn league(db: &Db, owner: Uuid) -> MyLeague {
    db.create_league(owner, "Fantacalcio del bar", "Mario")
        .await
        .expect("create")
        .expect("account exists")
}

fn hash(seed: u8) -> TokenHash {
    [seed; 32]
}

async fn join(db: &Db, league: &MyLeague, account_id: Uuid, seed: u8) -> MyLeague {
    db.create_invite(league.id, league.member_id, &hash(seed), WEEK, None)
        .await
        .expect("invite");
    match db
        .accept_invite(&hash(seed), account_id, "Luigi")
        .await
        .expect("accept")
    {
        Joined::Joined(joined) => joined,
        other => panic!("not joined: {other:?}"),
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_creator_owns_the_league(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let created = league(&db, mario).await;
    assert_eq!(created.name, "Fantacalcio del bar");
    assert_eq!(created.role, Role::Owner);
    assert_eq!(
        db.my_league(mario, created.id).await.expect("read"),
        Some(created.clone())
    );
    assert_eq!(
        db.my_leagues(mario, None, 10).await.expect("list"),
        [created.clone()]
    );
    let members = db.members(created.id, None, 10).await.expect("members");
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].id, created.member_id);
    assert_eq!(members[0].account_id, Some(mario));
    assert_eq!(members[0].display_name, "Mario");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deleted_account_creates_nothing(pool: PgPool) {
    let db = Db::from_pool(pool);
    let created = db
        .create_league(MISSING, "Ghosts", "Nobody")
        .await
        .expect("create");
    assert_eq!(created, None);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn outsiders_do_not_see_a_league(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let created = league(&db, mario).await;
    assert_eq!(db.my_league(luigi, created.id).await.expect("read"), None);
    assert!(
        db.my_leagues(luigi, None, 10)
            .await
            .expect("list")
            .is_empty()
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn my_leagues_page_by_league(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(league(&db, mario).await.id);
    }
    ids.sort();
    let first = db.my_leagues(mario, None, 2).await.expect("first");
    assert_eq!(
        first.iter().map(|league| league.id).collect::<Vec<_>>(),
        ids[..2]
    );
    let rest = db.my_leagues(mario, Some(ids[1]), 2).await.expect("rest");
    assert_eq!(
        rest.iter().map(|league| league.id).collect::<Vec<_>>(),
        ids[2..]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn roles_change_but_never_the_owners(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    let joined = join(&db, &owned, luigi, 1).await;
    assert_eq!(joined.role, Role::Member);

    assert!(
        db.set_role(owned.id, joined.member_id, Role::Admin)
            .await
            .expect("promote")
    );
    assert_eq!(
        db.my_league(luigi, owned.id)
            .await
            .expect("read")
            .map(|league| league.role),
        Some(Role::Admin)
    );
    assert!(
        !db.set_role(owned.id, owned.member_id, Role::Member)
            .await
            .expect("demote owner")
    );
    assert!(
        !db.remove_member(owned.id, owned.member_id)
            .await
            .expect("remove owner")
    );
    assert_eq!(
        db.my_league(mario, owned.id)
            .await
            .expect("read")
            .map(|league| league.role),
        Some(Role::Owner)
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn removed_members_leave_and_may_rejoin(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    let joined = join(&db, &owned, luigi, 1).await;

    assert!(
        db.remove_member(owned.id, joined.member_id)
            .await
            .expect("remove")
    );
    assert!(
        !db.remove_member(owned.id, joined.member_id)
            .await
            .expect("again")
    );
    assert_eq!(db.my_league(luigi, owned.id).await.expect("read"), None);
    assert_eq!(
        db.member(owned.id, joined.member_id).await.expect("member"),
        None
    );
    assert_eq!(
        db.members(owned.id, None, 10).await.expect("members").len(),
        1
    );

    let rejoined = join(&db, &owned, luigi, 2).await;
    assert_ne!(rejoined.member_id, joined.member_id);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn ownership_passes_to_one_member(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    let joined = join(&db, &owned, luigi, 1).await;

    assert!(
        !db.transfer_ownership(owned.id, owned.member_id, owned.member_id)
            .await
            .expect("to self")
    );
    assert!(
        db.transfer_ownership(owned.id, owned.member_id, joined.member_id)
            .await
            .expect("transfer")
    );
    let role = |account_id| {
        let db = db.clone();
        async move {
            db.my_league(account_id, owned.id)
                .await
                .expect("read")
                .map(|league| league.role)
        }
    };
    assert_eq!(role(mario).await, Some(Role::Admin));
    assert_eq!(role(luigi).await, Some(Role::Owner));
    assert!(
        !db.transfer_ownership(owned.id, owned.member_id, joined.member_id)
            .await
            .expect("no longer owner")
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_membership_outlives_its_account(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    let joined = join(&db, &owned, luigi, 1).await;
    sqlx::query("DELETE FROM accounts WHERE id = $1")
        .bind(luigi)
        .execute(&pool)
        .await
        .expect("delete");
    let kept = db
        .member(owned.id, joined.member_id)
        .await
        .expect("member")
        .expect("still there");
    assert_eq!(kept.account_id, None);
    assert_eq!(kept.display_name, "Luigi");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn deleting_a_league_takes_everything_in_it(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    join(&db, &owned, luigi, 1).await;
    db.create_invite(owned.id, owned.member_id, &hash(2), WEEK, None)
        .await
        .expect("invite");
    db.add_season(owned.id, season(&pool).await)
        .await
        .expect("season");

    assert!(db.delete_league(owned.id).await.expect("delete"));
    assert!(!db.delete_league(owned.id).await.expect("again"));
    let rows: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM league_members), (SELECT count(*) FROM league_invites),
                (SELECT count(*) FROM league_seasons)",
    )
    .fetch_one(&pool)
    .await
    .expect("count");
    assert_eq!(rows, (0, 0, 0));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn renames_a_league(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let owned = league(&db, mario).await;
    assert!(
        db.rename_league(owned.id, "Lega dei campioni")
            .await
            .expect("rename")
    );
    assert!(!db.rename_league(MISSING, "Nowhere").await.expect("missing"));
    assert_eq!(
        db.my_league(mario, owned.id)
            .await
            .expect("read")
            .map(|league| league.name),
        Some("Lega dei campioni".into())
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_invite_admits_until_its_uses_run_out(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let owned = league(&db, mario).await;
    let invite = db
        .create_invite(owned.id, owned.member_id, &hash(1), WEEK, Some(2))
        .await
        .expect("invite");
    assert_eq!(invite.max_uses, Some(2));
    assert_eq!(invite.uses, 0);
    for (n, email) in ["a@example.it", "b@example.it"].into_iter().enumerate() {
        let joined = db
            .accept_invite(&hash(1), account(&pool, email).await, "Player")
            .await
            .expect("accept");
        assert!(matches!(joined, Joined::Joined(_)), "{n}: {joined:?}");
    }
    let third = account(&pool, "c@example.it").await;
    assert_eq!(
        db.accept_invite(&hash(1), third, "Player")
            .await
            .expect("accept"),
        Joined::Invalid
    );
    assert!(
        db.invites(owned.id, None, 10)
            .await
            .expect("list")
            .is_empty()
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn expired_and_revoked_invites_admit_nobody(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    db.create_invite(owned.id, owned.member_id, &hash(1), Duration::ZERO, None)
        .await
        .expect("expired");
    let revoked = db
        .create_invite(owned.id, owned.member_id, &hash(2), WEEK, None)
        .await
        .expect("revoked");
    assert_eq!(
        db.invites(owned.id, None, 10).await.expect("list"),
        [revoked.clone()]
    );
    assert!(
        db.revoke_invite(owned.id, revoked.id)
            .await
            .expect("revoke")
    );
    assert!(!db.revoke_invite(owned.id, revoked.id).await.expect("again"));
    for seed in [1, 2, 3] {
        assert_eq!(
            db.accept_invite(&hash(seed), luigi, "Luigi")
                .await
                .expect("accept"),
            Joined::Invalid,
            "{seed}"
        );
    }
    assert!(
        db.invites(owned.id, None, 10)
            .await
            .expect("list")
            .is_empty()
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_member_accepting_again_spends_no_use(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let owned = league(&db, mario).await;
    let invite = db
        .create_invite(owned.id, owned.member_id, &hash(1), WEEK, Some(1))
        .await
        .expect("invite");
    assert_eq!(
        db.accept_invite(&hash(1), mario, "Mario")
            .await
            .expect("accept"),
        Joined::AlreadyMember
    );
    assert_eq!(
        db.invites(owned.id, None, 10).await.expect("list"),
        [invite]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_single_use_invite_admits_one_of_two_at_once(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let peach = account(&pool, "peach@example.it").await;
    let owned = league(&db, mario).await;
    db.create_invite(owned.id, owned.member_id, &hash(1), WEEK, Some(1))
        .await
        .expect("invite");
    let code = hash(1);
    let (first, second) = tokio::join!(
        db.accept_invite(&code, luigi, "Luigi"),
        db.accept_invite(&code, peach, "Peach"),
    );
    let joined = [first.expect("first"), second.expect("second")]
        .iter()
        .filter(|outcome| matches!(outcome, Joined::Joined(_)))
        .count();
    assert_eq!(joined, 1);
    assert_eq!(
        db.members(owned.id, None, 10).await.expect("members").len(),
        2
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_league_plays_each_registry_season_once(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let owned = league(&db, mario).await;
    let season_id = season(&pool).await;
    let AddedSeason::Added(added) = db.add_season(owned.id, season_id).await.expect("add") else {
        panic!("not added");
    };
    assert_eq!(added.season_id, season_id);
    assert_eq!(
        db.add_season(owned.id, season_id).await.expect("again"),
        AddedSeason::AlreadyAdded
    );
    assert_eq!(
        db.add_season(owned.id, MISSING).await.expect("unknown"),
        AddedSeason::NoSuchSeason
    );
    assert_eq!(
        db.league_seasons(owned.id, None, 10).await.expect("list"),
        [added]
    );
}
