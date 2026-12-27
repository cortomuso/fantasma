use std::time::Duration;

use fantasma_store::{AddedSeason, Db, Invite, Joined, MyLeague, Refusal, Role, TokenHash};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

mod locks;

use locks::{delete_account, deletion_underway, hold, wait_for_a_lock_waiter, wait_until_blocked};

/// A well-formed id that names nothing.
const MISSING: Uuid = Uuid::from_u128(0x01a2_76f3_0000_7000_8000_0000_0000_0000);
const RULES: &str = r#"{"schema_version": 1}"#;
const WEEK: Duration = Duration::from_hours(24 * 7);
const MEMBERSHIP: &str = "SELECT FROM league_members WHERE id = $1 FOR UPDATE";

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

/// An invite by `by`, who must run the league.
async fn invite(
    db: &Db,
    by: Uuid,
    league_id: Uuid,
    seed: u8,
    ttl: Duration,
    max_uses: Option<i32>,
) -> Invite {
    db.create_invite(by, league_id, &hash(seed), ttl, max_uses)
        .await
        .expect("invite")
        .expect("allowed")
}

/// `account_id` joins `league` through an invite by `by`.
async fn join(db: &Db, by: Uuid, league: &MyLeague, account_id: Uuid, seed: u8) -> MyLeague {
    invite(db, by, league.id, seed, WEEK, None).await;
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
        std::slice::from_ref(&created)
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
    assert_eq!(
        db.my_leagues(luigi, None, 10).await.expect("list"),
        Vec::<MyLeague>::new()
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
    let joined = join(&db, mario, &owned, luigi, 1).await;
    assert_eq!(joined.role, Role::Member);

    let promoted = db
        .set_role(mario, owned.id, joined.member_id, Role::Admin)
        .await
        .expect("promote")
        .expect("allowed");
    assert_eq!(promoted.role, Role::Admin);
    assert_eq!(
        db.my_league(luigi, owned.id)
            .await
            .expect("read")
            .map(|league| league.role),
        Some(Role::Admin)
    );
    for (role, member_id) in [
        (Role::Member, owned.member_id),
        (Role::Owner, joined.member_id),
    ] {
        assert_eq!(
            db.set_role(mario, owned.id, member_id, role)
                .await
                .expect("set role"),
            Err(Refusal::Owner)
        );
    }
    assert_eq!(
        db.set_role(luigi, owned.id, owned.member_id, Role::Member)
            .await
            .expect("admin demotes owner"),
        Err(Refusal::NotAllowed)
    );
    for account_id in [mario, luigi] {
        assert_ne!(
            db.remove_member(account_id, owned.id, owned.member_id)
                .await
                .expect("remove owner"),
            Ok(())
        );
    }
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
    let joined = join(&db, mario, &owned, luigi, 1).await;

    assert_eq!(
        db.remove_member(mario, owned.id, joined.member_id)
            .await
            .expect("remove"),
        Ok(())
    );
    assert_eq!(
        db.remove_member(mario, owned.id, joined.member_id)
            .await
            .expect("again"),
        Err(Refusal::NotFound)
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

    let rejoined = join(&db, mario, &owned, luigi, 2).await;
    assert_ne!(rejoined.member_id, joined.member_id);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn ownership_passes_to_one_member(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    let joined = join(&db, mario, &owned, luigi, 1).await;

    assert_eq!(
        db.transfer_ownership(mario, owned.id, owned.member_id)
            .await
            .expect("to self"),
        Err(Refusal::NotFound)
    );
    assert_eq!(
        db.transfer_ownership(mario, owned.id, joined.member_id)
            .await
            .expect("transfer"),
        Ok(())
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
    assert_eq!(
        db.transfer_ownership(mario, owned.id, joined.member_id)
            .await
            .expect("no longer owner"),
        Err(Refusal::NotAllowed)
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_membership_outlives_its_account(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    let joined = join(&db, mario, &owned, luigi, 1).await;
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
    let joined = join(&db, mario, &owned, luigi, 1).await;
    invite(&db, mario, owned.id, 2, WEEK, None).await;
    db.add_season(mario, owned.id, season(&pool).await, 1, RULES)
        .await
        .expect("season")
        .expect("allowed");

    assert_eq!(
        db.delete_league(luigi, owned.id).await.expect("member"),
        Err(Refusal::NotAllowed)
    );
    db.set_role(mario, owned.id, joined.member_id, Role::Admin)
        .await
        .expect("promote")
        .expect("allowed");
    assert_eq!(
        db.delete_league(luigi, owned.id).await.expect("admin"),
        Err(Refusal::NotAllowed)
    );
    assert_eq!(
        db.delete_league(mario, owned.id).await.expect("delete"),
        Ok(())
    );
    assert_eq!(
        db.delete_league(mario, owned.id).await.expect("again"),
        Err(Refusal::NotMember)
    );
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
    let luigi = account(&pool, "luigi@example.it").await;
    let renamed = db
        .rename_league(mario, owned.id, "Lega dei campioni")
        .await
        .expect("rename")
        .expect("allowed");
    assert_eq!(renamed.name, "Lega dei campioni");
    assert_eq!(renamed.member_id, owned.member_id);
    assert_eq!(
        db.rename_league(mario, MISSING, "Nowhere")
            .await
            .expect("missing"),
        Err(Refusal::NotMember)
    );
    join(&db, mario, &owned, luigi, 1).await;
    assert_eq!(
        db.rename_league(luigi, owned.id, "Mine")
            .await
            .expect("member"),
        Err(Refusal::NotAllowed)
    );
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
    let created = invite(&db, mario, owned.id, 1, WEEK, Some(2)).await;
    assert_eq!(created.max_uses, Some(2));
    assert_eq!(created.uses, 0);
    assert_eq!(created.created_by, owned.member_id);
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
    assert_eq!(
        db.invites(owned.id, None, 10).await.expect("list"),
        Vec::<Invite>::new()
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn expired_and_revoked_invites_admit_nobody(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    invite(&db, mario, owned.id, 1, Duration::ZERO, None).await;
    let revoked = invite(&db, mario, owned.id, 2, WEEK, None).await;
    assert_eq!(
        db.invites(owned.id, None, 10).await.expect("list"),
        std::slice::from_ref(&revoked)
    );
    assert_eq!(
        db.revoke_invite(luigi, owned.id, revoked.id)
            .await
            .expect("outsider"),
        Err(Refusal::NotMember)
    );
    assert_eq!(
        db.revoke_invite(mario, owned.id, revoked.id)
            .await
            .expect("revoke"),
        Ok(())
    );
    assert_eq!(
        db.revoke_invite(mario, owned.id, revoked.id)
            .await
            .expect("again"),
        Err(Refusal::NotFound)
    );
    for seed in [1, 2, 3] {
        assert_eq!(
            db.accept_invite(&hash(seed), luigi, "Luigi")
                .await
                .expect("accept"),
            Joined::Invalid,
            "{seed}"
        );
    }
    assert_eq!(
        db.invites(owned.id, None, 10).await.expect("list"),
        Vec::<Invite>::new()
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_member_accepting_again_spends_no_use(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let owned = league(&db, mario).await;
    let created = invite(&db, mario, owned.id, 1, WEEK, Some(1)).await;
    assert_eq!(
        db.accept_invite(&hash(1), mario, "Mario")
            .await
            .expect("accept"),
        Joined::AlreadyMember
    );
    assert_eq!(
        db.invites(owned.id, None, 10).await.expect("list"),
        [created]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_single_use_invite_admits_one_of_two_at_once(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let peach = account(&pool, "peach@example.it").await;
    let owned = league(&db, mario).await;
    invite(&db, mario, owned.id, 1, WEEK, Some(1)).await;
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
    let Ok(AddedSeason::Added(added)) = db
        .add_season(mario, owned.id, season_id, 1, RULES)
        .await
        .expect("add")
    else {
        panic!("not added");
    };
    assert_eq!(added.season_id, season_id);
    assert_eq!(
        db.add_season(mario, owned.id, season_id, 1, RULES)
            .await
            .expect("again"),
        Ok(AddedSeason::AlreadyAdded)
    );
    assert_eq!(
        db.add_season(mario, owned.id, MISSING, 1, RULES)
            .await
            .expect("unknown"),
        Ok(AddedSeason::NoSuchSeason)
    );
    assert_eq!(
        db.league_seasons(owned.id, None, 10).await.expect("list"),
        [added]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_removal_waits_for_a_promotion_and_then_respects_it(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let peach = account(&pool, "peach@example.it").await;
    let owned = league(&db, mario).await;
    let admin = join(&db, mario, &owned, luigi, 1).await;
    db.set_role(mario, owned.id, admin.member_id, Role::Admin)
        .await
        .expect("promote")
        .expect("allowed");
    let target = join(&db, mario, &owned, peach, 2).await;

    // The owner promotes Peach in a transaction still open when Luigi, an admin, removes her.
    let mut promotion = pool.begin().await.expect("begin");
    sqlx::query("UPDATE league_members SET role = 'admin' WHERE id = $1")
        .bind(target.member_id)
        .execute(&mut *promotion)
        .await
        .expect("promote");
    let (removal, ()) = tokio::join!(db.remove_member(luigi, owned.id, target.member_id), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        promotion.commit().await.expect("commit");
    });
    assert_eq!(removal.expect("remove"), Err(Refusal::NotAllowed));
    assert!(db.my_league(peach, owned.id).await.expect("read").is_some());
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn invites_lapse_when_their_creator_stops_running_the_league(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let peach = account(&pool, "peach@example.it").await;
    let owned = league(&db, mario).await;
    let admin = join(&db, mario, &owned, luigi, 1).await;
    db.set_role(mario, owned.id, admin.member_id, Role::Admin)
        .await
        .expect("promote")
        .expect("allowed");
    invite(&db, luigi, owned.id, 2, WEEK, None).await;
    invite(&db, luigi, owned.id, 3, WEEK, None).await;
    let by_luigi = |invites: Vec<Invite>| {
        invites
            .into_iter()
            .filter(|invite| invite.created_by == admin.member_id)
            .count()
    };
    assert_eq!(
        by_luigi(db.invites(owned.id, None, 10).await.expect("list")),
        2
    );

    db.set_role(mario, owned.id, admin.member_id, Role::Member)
        .await
        .expect("demote")
        .expect("allowed");
    assert_eq!(
        by_luigi(db.invites(owned.id, None, 10).await.expect("list")),
        0
    );
    assert_eq!(
        db.accept_invite(&hash(2), peach, "Peach")
            .await
            .expect("accept"),
        Joined::Invalid
    );
    assert_eq!(
        db.create_invite(luigi, owned.id, &hash(4), WEEK, None)
            .await
            .expect("invite"),
        Err(Refusal::NotAllowed)
    );

    db.set_role(mario, owned.id, admin.member_id, Role::Admin)
        .await
        .expect("promote again")
        .expect("allowed");
    db.remove_member(mario, owned.id, admin.member_id)
        .await
        .expect("remove")
        .expect("allowed");
    assert_eq!(
        db.accept_invite(&hash(3), peach, "Peach")
            .await
            .expect("accept"),
        Joined::Invalid
    );
    let uses: Vec<i32> = sqlx::query_scalar("SELECT uses FROM league_invites ORDER BY id")
        .fetch_all(&pool)
        .await
        .expect("uses");
    assert_eq!(uses, [1, 0, 0], "refused accepts spend no use");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_league_never_passes_to_a_deleted_account(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    let joined = join(&db, mario, &owned, luigi, 1).await;
    sqlx::query("DELETE FROM accounts WHERE id = $1")
        .bind(luigi)
        .execute(&pool)
        .await
        .expect("delete");
    assert_eq!(
        db.transfer_ownership(mario, owned.id, joined.member_id)
            .await
            .expect("transfer"),
        Err(Refusal::NotFound)
    );
    assert_eq!(
        db.my_league(mario, owned.id)
            .await
            .expect("read")
            .map(|league| league.role),
        Some(Role::Owner)
    );
}

/// Stops every new membership as it commits, with its locks held, until the transaction ends.
async fn hold_new_memberships(pool: &PgPool) -> Transaction<'static, Postgres> {
    sqlx::raw_sql(
        "CREATE FUNCTION wait_to_commit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             PERFORM pg_advisory_xact_lock(1);
             RETURN NULL;
         END $$;
         CREATE CONSTRAINT TRIGGER wait_to_commit AFTER INSERT ON league_members
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION wait_to_commit()",
    )
    .execute(pool)
    .await
    .expect("trigger");
    let mut pause = pool.begin().await.expect("begin");
    sqlx::query("SELECT pg_advisory_xact_lock(1)")
        .execute(&mut *pause)
        .await
        .expect("hold the commits");
    pause
}

/// (display name, role, has an account) of every membership row in any league, oldest first.
async fn memberships(pool: &PgPool) -> Vec<(String, Role, bool)> {
    sqlx::query_as(
        "SELECT display_name, role, account_id IS NOT NULL FROM league_members ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .expect("memberships")
}

/// The id of every league there is.
async fn leagues(pool: &PgPool) -> Vec<Uuid> {
    sqlx::query_scalar("SELECT id FROM leagues")
        .fetch_all(pool)
        .await
        .expect("leagues")
}

/// How often each invite there is was used.
async fn invite_uses(pool: &PgPool) -> Vec<i32> {
    sqlx::query_scalar("SELECT uses FROM league_invites")
        .fetch_all(pool)
        .await
        .expect("uses")
}

/// `account_id` joins `league` through an invite by `by` and leaves it.
async fn join_and_leave(db: &Db, by: Uuid, league: &MyLeague, account_id: Uuid, seed: u8) {
    let joined = join(db, by, league, account_id, seed).await;
    db.remove_member(account_id, league.id, joined.member_id)
        .await
        .expect("leave")
        .expect("allowed");
}

/// (display name, role, still a member) of every membership row in the league, oldest first.
async fn roster(pool: &PgPool, league_id: Uuid) -> Vec<(String, Role, bool)> {
    sqlx::query_as(
        "SELECT display_name, role, left_at IS NULL FROM league_members
         WHERE league_id = $1 ORDER BY joined_at, id",
    )
    .bind(league_id)
    .fetch_all(pool)
    .await
    .expect("roster")
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deleted_owner_hands_the_league_to_the_longest_standing_admin(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let peach = account(&pool, "peach@example.it").await;
    let owned = league(&db, mario).await;
    join(&db, mario, &owned, luigi, 1).await;
    let admin = join(&db, mario, &owned, peach, 2).await;
    db.set_role(mario, owned.id, admin.member_id, Role::Admin)
        .await
        .expect("promote")
        .expect("allowed");

    delete_account(&db, mario).await;
    assert_eq!(
        roster(&pool, owned.id).await,
        [
            ("Deleted user".into(), Role::Owner, false),
            ("Luigi".into(), Role::Member, true),
            ("Luigi".into(), Role::Owner, true),
        ]
    );
    assert_eq!(
        db.my_league(peach, owned.id)
            .await
            .expect("read")
            .map(|league| league.role),
        Some(Role::Owner)
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn without_admins_the_longest_standing_member_takes_over(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let peach = account(&pool, "peach@example.it").await;
    let toad = account(&pool, "toad@example.it").await;
    let owned = league(&db, mario).await;
    let gone = join(&db, mario, &owned, toad, 1).await;
    join(&db, mario, &owned, luigi, 2).await;
    join(&db, mario, &owned, peach, 3).await;
    // Toad joined first but no longer has an account, so cannot take over.
    sqlx::query("DELETE FROM accounts WHERE id = $1")
        .bind(toad)
        .execute(&pool)
        .await
        .expect("delete toad");
    assert!(
        db.member(owned.id, gone.member_id)
            .await
            .expect("member")
            .is_some()
    );

    delete_account(&db, mario).await;
    assert_eq!(
        db.my_league(luigi, owned.id)
            .await
            .expect("read")
            .map(|league| league.role),
        Some(Role::Owner)
    );
    assert_eq!(
        db.my_league(peach, owned.id)
            .await
            .expect("read")
            .map(|league| league.role),
        Some(Role::Member)
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_league_with_nobody_left_goes_with_its_owner(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let alone = league(&db, mario).await;
    let shared = db
        .create_league(luigi, "Lega di Luigi", "Luigi")
        .await
        .expect("create")
        .expect("account");
    let departed = join(&db, mario, &alone, luigi, 1).await;
    db.remove_member(luigi, alone.id, departed.member_id)
        .await
        .expect("leave")
        .expect("allowed");
    join(&db, luigi, &shared, mario, 2).await;

    delete_account(&db, mario).await;
    let leagues: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM leagues")
        .fetch_all(&pool)
        .await
        .expect("leagues");
    assert_eq!(
        leagues,
        [shared.id],
        "only a league with members left stays"
    );
    assert_eq!(
        roster(&pool, shared.id).await,
        [
            ("Luigi".into(), Role::Owner, true),
            ("Deleted user".into(), Role::Member, false),
        ]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deleted_account_leaves_no_name_behind(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    let first = join(&db, mario, &owned, luigi, 1).await;
    db.remove_member(mario, owned.id, first.member_id)
        .await
        .expect("remove")
        .expect("allowed");
    join(&db, mario, &owned, luigi, 2).await;

    delete_account(&db, luigi).await;
    assert_eq!(
        roster(&pool, owned.id).await,
        [
            ("Mario".into(), Role::Owner, true),
            ("Deleted user".into(), Role::Member, false),
            ("Deleted user".into(), Role::Member, false),
        ]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deleted_admins_invites_lapse(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let peach = account(&pool, "peach@example.it").await;
    let owned = league(&db, mario).await;
    let admin = join(&db, mario, &owned, luigi, 1).await;
    db.set_role(mario, owned.id, admin.member_id, Role::Admin)
        .await
        .expect("promote")
        .expect("allowed");
    invite(&db, luigi, owned.id, 2, WEEK, None).await;

    delete_account(&db, luigi).await;
    assert_eq!(
        db.accept_invite(&hash(2), peach, "Peach")
            .await
            .expect("accept"),
        Joined::Invalid
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_successor_leaving_mid_deletion_hands_the_league_to_the_next(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let peach = account(&pool, "peach@example.it").await;
    let owned = league(&db, mario).await;
    let admin = join(&db, mario, &owned, luigi, 1).await;
    db.set_role(mario, owned.id, admin.member_id, Role::Admin)
        .await
        .expect("promote")
        .expect("allowed");
    join(&db, mario, &owned, peach, 2).await;

    // Luigi, first in line, is leaving in a transaction still open while Mario's account goes.
    let mut leaving = pool.begin().await.expect("begin");
    sqlx::query("UPDATE league_members SET left_at = now() WHERE id = $1")
        .bind(admin.member_id)
        .execute(&mut *leaving)
        .await
        .expect("leave");
    let session = hash(0);
    let (deleted, ()) = tokio::join!(db.delete_account(mario, &session), async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        leaving.commit().await.expect("commit");
    });
    assert!(deleted.expect("delete account"));
    assert_eq!(
        db.my_league(peach, owned.id)
            .await
            .expect("read")
            .map(|league| league.role),
        Some(Role::Owner)
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_account_being_deleted_creates_no_league(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let alone = league(&db, mario).await;

    let (pause, deleting) = deletion_underway(&db, &pool, mario, alone.id).await;
    let creating = {
        let db = db.clone();
        tokio::spawn(async move { db.create_league(mario, "Lega nuova", "Mario").await })
    };
    wait_until_blocked(&pool, &creating).await;
    pause.commit().await.expect("commit");

    deleting.await.expect("deletion");
    let created = creating.await.expect("task");
    assert_eq!(memberships(&pool).await, []);
    assert_eq!(created.expect("create"), None);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deletion_takes_the_league_its_account_was_creating(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;

    let pause = hold_new_memberships(&pool).await;
    let creating = {
        let db = db.clone();
        tokio::spawn(async move { league(&db, mario).await })
    };
    wait_for_a_lock_waiter(&pool).await;
    let deleting = {
        let db = db.clone();
        tokio::spawn(async move { delete_account(&db, mario).await })
    };
    wait_until_blocked(&pool, &deleting).await;
    pause.commit().await.expect("commit");

    creating.await.expect("creation");
    deleting.await.expect("deletion");
    assert_eq!(memberships(&pool).await, []);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_account_being_deleted_joins_no_league(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let joined = league(&db, mario).await;
    invite(&db, mario, joined.id, 1, WEEK, None).await;
    let alone = league(&db, luigi).await;

    let (pause, deleting) = deletion_underway(&db, &pool, luigi, alone.id).await;
    let joining = {
        let db = db.clone();
        tokio::spawn(async move { db.accept_invite(&hash(1), luigi, "Luigi").await })
    };
    wait_until_blocked(&pool, &joining).await;
    pause.commit().await.expect("commit");

    deleting.await.expect("deletion");
    let accepted = joining.await.expect("task");
    assert_eq!(
        memberships(&pool).await,
        [("Mario".into(), Role::Owner, true)]
    );
    assert_eq!(accepted.expect("accept"), Joined::Invalid);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deletion_renames_the_membership_its_account_was_taking(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let joined = league(&db, mario).await;

    let pause = hold_new_memberships(&pool).await;
    let joining = {
        let (db, joined) = (db.clone(), joined.clone());
        tokio::spawn(async move { join(&db, mario, &joined, luigi, 1).await })
    };
    wait_for_a_lock_waiter(&pool).await;
    let deleting = {
        let db = db.clone();
        tokio::spawn(async move { delete_account(&db, luigi).await })
    };
    wait_until_blocked(&pool, &deleting).await;
    pause.commit().await.expect("commit");

    joining.await.expect("join");
    deleting.await.expect("deletion");
    assert_eq!(
        roster(&pool, joined.id).await,
        [
            ("Mario".into(), Role::Owner, true),
            ("Deleted user".into(), Role::Member, false),
        ]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deletion_ends_the_memberships_its_account_took_while_it_waited(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let joined = league(&db, mario).await;

    let pause = hold(
        &pool,
        "SELECT FROM accounts WHERE id = $1 FOR KEY SHARE",
        luigi,
    )
    .await;
    let deleting = {
        let db = db.clone();
        tokio::spawn(async move { delete_account(&db, luigi).await })
    };
    wait_for_a_lock_waiter(&pool).await;
    join(&db, mario, &joined, luigi, 1).await;
    league(&db, luigi).await;
    pause.commit().await.expect("commit");

    deleting.await.expect("deletion");
    assert_eq!(
        roster(&pool, joined.id).await,
        [
            ("Mario".into(), Role::Owner, true),
            ("Deleted user".into(), Role::Member, false),
        ]
    );
    assert_eq!(leagues(&pool).await, [joined.id]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deletion_and_a_write_on_its_league_never_deadlock(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    // Mario owns a league that would pass to Luigi, whose membership comes before his.
    let owned = league(&db, luigi).await;
    let owner = join(&db, luigi, &owned, mario, 1).await;
    db.transfer_ownership(luigi, owned.id, owner.member_id)
        .await
        .expect("transfer")
        .expect("allowed");
    let other = league(&db, luigi).await;
    let last = join(&db, luigi, &other, mario, 2).await;

    // Holding Mario's last membership pauses the deletion partway; Luigi writes on both of theirs
    // in the league meanwhile.
    let pause = hold(&pool, MEMBERSHIP, last.member_id).await;
    let deleting = {
        let db = db.clone();
        tokio::spawn(async move { delete_account(&db, mario).await })
    };
    wait_for_a_lock_waiter(&pool).await;
    let removing = {
        let db = db.clone();
        tokio::spawn(async move { db.remove_member(luigi, owned.id, owner.member_id).await })
    };
    wait_until_blocked(&pool, &removing).await;
    pause.commit().await.expect("commit");

    deleting.await.expect("deletion");
    assert_eq!(
        removing.await.expect("task").expect("remove"),
        Err(Refusal::NotFound)
    );
    assert_eq!(
        db.my_league(luigi, owned.id)
            .await
            .expect("read")
            .map(|league| league.role),
        Some(Role::Owner)
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_invite_revoked_as_it_is_accepted_admits_nobody(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    let invite = invite(&db, mario, owned.id, 1, WEEK, None).await;

    let pause = hold(&pool, MEMBERSHIP, owned.member_id).await;
    let revoking = {
        let db = db.clone();
        tokio::spawn(async move { db.revoke_invite(mario, owned.id, invite.id).await })
    };
    wait_for_a_lock_waiter(&pool).await;
    let joining = {
        let db = db.clone();
        tokio::spawn(async move { db.accept_invite(&hash(1), luigi, "Luigi").await })
    };
    wait_until_blocked(&pool, &joining).await;
    pause.commit().await.expect("commit");

    assert_eq!(revoking.await.expect("task").expect("revoke"), Ok(()));
    assert_eq!(
        joining.await.expect("task").expect("accept"),
        Joined::Invalid
    );
    assert_eq!(
        memberships(&pool).await,
        [("Mario".into(), Role::Owner, true)]
    );
    assert_eq!(invite_uses(&pool).await, [0]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deletion_only_an_owner_may_ask_for_locks_nothing_for_anyone_else(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let peach = account(&pool, "peach@example.it").await;
    let owned = league(&db, mario).await;
    join(&db, mario, &owned, luigi, 1).await;

    let _pause = hold(&pool, MEMBERSHIP, owned.member_id).await;
    for (caller, refusal) in [(luigi, Refusal::NotAllowed), (peach, Refusal::NotMember)] {
        let refused =
            tokio::time::timeout(Duration::from_secs(5), db.delete_league(caller, owned.id))
                .await
                .expect("waits for no lock")
                .expect("delete");
        assert_eq!(refused, Err(refusal));
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_league_deleted_as_its_invite_is_accepted_admits_nobody(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    invite(&db, mario, owned.id, 1, WEEK, None).await;

    let pause = hold(&pool, MEMBERSHIP, owned.member_id).await;
    let deleting = {
        let db = db.clone();
        tokio::spawn(async move { db.delete_league(mario, owned.id).await })
    };
    wait_for_a_lock_waiter(&pool).await;
    let joining = {
        let db = db.clone();
        tokio::spawn(async move { db.accept_invite(&hash(1), luigi, "Luigi").await })
    };
    wait_until_blocked(&pool, &joining).await;
    pause.commit().await.expect("commit");

    assert_eq!(deleting.await.expect("task").expect("delete"), Ok(()));
    assert_eq!(
        joining.await.expect("task").expect("accept"),
        Joined::Invalid
    );
    assert_eq!(leagues(&pool).await, Vec::<Uuid>::new());
    assert_eq!(memberships(&pool).await, []);
    assert_eq!(invite_uses(&pool).await, Vec::<i32>::new());
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_former_member_and_their_old_league_are_deleted_at_once(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    join_and_leave(&db, mario, &owned, luigi, 1).await;
    let alone = league(&db, luigi).await;

    let (pause, deleting) = deletion_underway(&db, &pool, luigi, alone.id).await;
    let deleting_league = {
        let db = db.clone();
        tokio::spawn(async move { db.delete_league(mario, owned.id).await })
    };
    wait_until_blocked(&pool, &deleting_league).await;
    pause.commit().await.expect("commit");

    deleting.await.expect("deletion");
    assert_eq!(
        deleting_league.await.expect("task").expect("delete"),
        Ok(())
    );
    assert_eq!(leagues(&pool).await, Vec::<Uuid>::new());
    assert_eq!(memberships(&pool).await, []);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn two_owners_who_left_each_others_league_are_deleted_at_once(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let marios = league(&db, mario).await;
    let luigis = league(&db, luigi).await;
    join_and_leave(&db, mario, &marios, luigi, 1).await;
    join_and_leave(&db, luigi, &luigis, mario, 2).await;

    let (pause, first) = deletion_underway(&db, &pool, mario, marios.id).await;
    let second = {
        let db = db.clone();
        tokio::spawn(async move { delete_account(&db, luigi).await })
    };
    wait_until_blocked(&pool, &second).await;
    pause.commit().await.expect("commit");

    first.await.expect("first deletion");
    second.await.expect("second deletion");
    assert_eq!(leagues(&pool).await, Vec::<Uuid>::new());
    assert_eq!(memberships(&pool).await, []);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_league_is_deleted_as_a_write_that_waited_for_a_leaver_goes_on(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    let luigis = join(&db, mario, &owned, luigi, 1).await;
    db.transfer_ownership(mario, owned.id, luigis.member_id)
        .await
        .expect("transfer")
        .expect("allowed");
    db.remove_member(mario, owned.id, owned.member_id)
        .await
        .expect("leave")
        .expect("allowed");

    // A write that began before Mario left still locks his membership once he has, and then
    // Luigi's.
    let mut waited = hold(&pool, MEMBERSHIP, owned.member_id).await;
    let deleting = {
        let db = db.clone();
        tokio::spawn(async move { db.delete_league(luigi, owned.id).await })
    };
    wait_for_a_lock_waiter(&pool).await;
    sqlx::query(MEMBERSHIP)
        .bind(luigis.member_id)
        .execute(&mut *waited)
        .await
        .expect("go on");
    waited.commit().await.expect("commit");

    assert_eq!(deleting.await.expect("task").expect("delete"), Ok(()));
    assert_eq!(leagues(&pool).await, Vec::<Uuid>::new());
    assert_eq!(memberships(&pool).await, []);
}

/// A member of `league` without an account, as an import leaves everyone but its importer.
async fn free_seat(pool: &PgPool, league: &MyLeague, name: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO league_members (league_id, display_name, role)
         VALUES ($1, $2, 'member') RETURNING id",
    )
    .bind(league.id)
    .bind(name)
    .fetch_one(pool)
    .await
    .expect("seat")
}

async fn seat_invite(db: &Db, by: Uuid, league: &MyLeague, seat: Uuid, seed: u8) -> Invite {
    db.create_seat_invite(by, league.id, seat, &hash(seed), WEEK)
        .await
        .expect("invite")
        .expect("allowed")
}

/// Starts accepting the invite of `seed` and returns once it waits for a lock.
async fn accepting(
    db: &Db,
    pool: &PgPool,
    account_id: Uuid,
    seed: u8,
) -> tokio::task::JoinHandle<Result<Joined, fantasma_store::Error>> {
    let db = db.clone();
    let task = tokio::spawn(async move { db.accept_invite(&hash(seed), account_id, "X").await });
    wait_for_a_lock_waiter(pool).await;
    task
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn two_codes_for_one_seat_let_in_the_first_to_accept(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let peach = account(&pool, "peach@example.it").await;
    let owned = league(&db, mario).await;
    let seat = free_seat(&pool, &owned, "Luigi").await;
    seat_invite(&db, mario, &owned, seat, 1).await;
    seat_invite(&db, mario, &owned, seat, 2).await;

    let pause = hold(&pool, MEMBERSHIP, seat).await;
    let first = accepting(&db, &pool, luigi, 1).await;
    let second = {
        let db = db.clone();
        tokio::spawn(async move { db.accept_invite(&hash(2), peach, "X").await })
    };
    wait_until_blocked(&pool, &second).await;
    pause.commit().await.expect("commit");

    let first = first.await.expect("task").expect("accept");
    assert!(
        matches!(&first, Joined::Joined(joined) if joined.member_id == seat),
        "{first:?}"
    );
    assert_eq!(
        second.await.expect("task").expect("accept"),
        Joined::Invalid
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_person_accepting_two_seats_at_once_gets_the_first(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    let one = free_seat(&pool, &owned, "Luigi").await;
    let two = free_seat(&pool, &owned, "Daisy").await;
    seat_invite(&db, mario, &owned, one, 1).await;
    let left = seat_invite(&db, mario, &owned, two, 2).await;

    let pause = hold(&pool, MEMBERSHIP, one).await;
    let first = accepting(&db, &pool, luigi, 1).await;
    let second = {
        let db = db.clone();
        tokio::spawn(async move { db.accept_invite(&hash(2), luigi, "X").await })
    };
    wait_until_blocked(&pool, &second).await;
    pause.commit().await.expect("commit");

    let first = first.await.expect("task").expect("accept");
    assert!(
        matches!(&first, Joined::Joined(joined) if joined.member_id == one),
        "{first:?}"
    );
    assert_eq!(
        second.await.expect("task").expect("accept"),
        Joined::AlreadyMember
    );
    assert_eq!(
        db.invites(owned.id, None, 10).await.expect("read"),
        vec![left]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_seat_removed_as_its_code_is_accepted_stays_empty(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    let seat = free_seat(&pool, &owned, "Luigi").await;
    seat_invite(&db, mario, &owned, seat, 1).await;

    let pause = hold(&pool, MEMBERSHIP, seat).await;
    let removing = {
        let db = db.clone();
        tokio::spawn(async move { db.remove_member(mario, owned.id, seat).await })
    };
    wait_for_a_lock_waiter(&pool).await;
    let claiming = {
        let db = db.clone();
        tokio::spawn(async move { db.accept_invite(&hash(1), luigi, "X").await })
    };
    wait_until_blocked(&pool, &claiming).await;
    pause.commit().await.expect("commit");

    assert_eq!(removing.await.expect("task").expect("remove"), Ok(()));
    assert_eq!(
        claiming.await.expect("task").expect("accept"),
        Joined::Invalid
    );
    assert_eq!(
        memberships(&pool).await,
        [
            ("Mario".into(), Role::Owner, true),
            ("Luigi".into(), Role::Member, false)
        ]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_account_being_deleted_takes_no_seat(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    let seat = free_seat(&pool, &owned, "Luigi").await;
    let invite = seat_invite(&db, mario, &owned, seat, 1).await;
    let alone = league(&db, luigi).await;

    let (pause, deleting) = deletion_underway(&db, &pool, luigi, alone.id).await;
    let claiming = {
        let db = db.clone();
        tokio::spawn(async move { db.accept_invite(&hash(1), luigi, "X").await })
    };
    wait_until_blocked(&pool, &claiming).await;
    pause.commit().await.expect("commit");

    deleting.await.expect("deletion");
    assert_eq!(
        claiming.await.expect("task").expect("accept"),
        Joined::Invalid
    );
    assert_eq!(
        db.invites(owned.id, None, 10).await.expect("read"),
        vec![invite]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deletion_ends_the_membership_its_account_was_taking_a_seat_for(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let owned = league(&db, mario).await;
    let seat = free_seat(&pool, &owned, "Luigi").await;
    seat_invite(&db, mario, &owned, seat, 1).await;

    let pause = hold(&pool, MEMBERSHIP, seat).await;
    let claiming = accepting(&db, &pool, luigi, 1).await;
    let deleting = {
        let db = db.clone();
        tokio::spawn(async move { delete_account(&db, luigi).await })
    };
    wait_until_blocked(&pool, &deleting).await;
    pause.commit().await.expect("commit");

    let claimed = claiming.await.expect("task").expect("accept");
    assert!(matches!(claimed, Joined::Joined(_)), "{claimed:?}");
    deleting.await.expect("deletion");
    assert_eq!(
        memberships(&pool).await,
        [
            ("Mario".into(), Role::Owner, true),
            ("Deleted user".into(), Role::Member, false)
        ]
    );
    assert_eq!(db.invites(owned.id, None, 10).await.expect("read"), []);
}

/// v0.1.0 counts the uses of every invite it accepts, before it adds a member.
#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_seat_code_is_never_counted_as_used(pool: PgPool) {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let owned = league(&db, mario).await;
    let seat = free_seat(&pool, &owned, "Luigi").await;
    seat_invite(&db, mario, &owned, seat, 1).await;

    let counted = sqlx::query("UPDATE league_invites SET uses = uses + 1")
        .execute(&pool)
        .await
        .expect_err("a seat code has no uses");
    let constraint = counted
        .as_database_error()
        .and_then(sqlx::error::DatabaseError::constraint);
    assert_eq!(constraint, Some("league_invites_seat_uses"));
}
