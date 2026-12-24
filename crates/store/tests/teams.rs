use std::time::Duration;

use fantasma_store::{
    AddedSeason, CreatedTeam, Db, Joined, LeagueSeason, MyLeague, Position, Refusal, Role, Team,
};
use sqlx::PgPool;
use uuid::Uuid;

/// A well-formed id that names nothing.
const MISSING: Uuid = Uuid::from_u128(0x01a2_76f3_0000_7000_8000_0000_0000_0000);
const RULES: &str = r#"{"schema_version": 1}"#;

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

async fn player(pool: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO players (name, source, source_id, licence)
         VALUES ($1, 'wikidata', $1, 'CC0-1.0') RETURNING id",
    )
    .bind(name)
    .fetch_one(pool)
    .await
    .expect("player")
}

/// Records `player` on `team` as #32 will, skipping its checks.
async fn hold(
    pool: &PgPool,
    team: &Team,
    league_season_id: Uuid,
    player: Uuid,
    price: i32,
) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO roster_entries (team_id, league_season_id, player_id, role, price)
         VALUES ($1, $2, $3, 'forward', $4) RETURNING id",
    )
    .bind(team.id)
    .bind(league_season_id)
    .bind(player)
    .bind(price)
    .fetch_one(pool)
    .await
}

struct Fixture {
    db: Db,
    mario: Uuid,
    luigi: Uuid,
    luigi_member: Uuid,
    league: MyLeague,
    season: LeagueSeason,
}

/// Mario owns a league that plays a season; Luigi is a plain member.
async fn fixture(pool: &PgPool) -> Fixture {
    let db = Db::from_pool(pool.clone());
    let mario = account(pool, "mario@example.it").await;
    let luigi = account(pool, "luigi@example.it").await;
    let league = db
        .create_league(mario, "Fantacalcio del bar", "Mario")
        .await
        .expect("league")
        .expect("account");
    let luigi_member = join(&db, mario, &league, luigi, 1).await;
    let Ok(AddedSeason::Added(season)) = db
        .add_season(mario, league.id, season(pool).await, 1, RULES)
        .await
        .expect("add season")
    else {
        panic!("season not added");
    };
    Fixture {
        db,
        mario,
        luigi,
        luigi_member,
        league,
        season,
    }
}

/// `account_id` joins `league` through an invite by `by`; returns their membership.
async fn join(db: &Db, by: Uuid, league: &MyLeague, account_id: Uuid, seed: u8) -> Uuid {
    db.create_invite(by, league.id, &[seed; 32], Duration::from_hours(1), None)
        .await
        .expect("invite")
        .expect("allowed");
    match db
        .accept_invite(&[seed; 32], account_id, "Member")
        .await
        .expect("accept")
    {
        Joined::Joined(joined) => joined.member_id,
        other => panic!("not joined: {other:?}"),
    }
}

impl Fixture {
    async fn create(
        &self,
        account_id: Uuid,
        member_id: Option<Uuid>,
        name: &str,
    ) -> Result<CreatedTeam, Refusal> {
        self.db
            .create_team(account_id, self.league.id, self.season.id, member_id, name)
            .await
            .expect("create team")
    }
}

fn created(outcome: Result<CreatedTeam, Refusal>) -> Team {
    match outcome {
        Ok(CreatedTeam::Created(team)) => team,
        other => panic!("not created: {other:?}"),
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_member_plays_a_league_season_with_one_team(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    assert_eq!(luigis.member_id, f.luigi_member);
    assert_eq!(luigis.league_season_id, f.season.id);
    assert_eq!(luigis.name, "Luigi United");
    assert_eq!(
        f.create(f.luigi, None, "Luigi City").await,
        Ok(CreatedTeam::AlreadyHasTeam)
    );
    assert_eq!(
        f.create(f.mario, Some(f.luigi_member), "Luigi City").await,
        Ok(CreatedTeam::AlreadyHasTeam)
    );
    let marios = created(f.create(f.mario, None, "Real Mario").await);
    assert_eq!(marios.member_id, f.league.member_id);

    let teams = f.db.teams(f.season.id, None, 50).await.expect("teams");
    assert_eq!(teams, [luigis.clone(), marios.clone()]);
    let first = f.db.teams(f.season.id, None, 1).await.expect("page");
    assert_eq!(first, std::slice::from_ref(&luigis));
    let rest =
        f.db.teams(f.season.id, Some(luigis.id), 1)
            .await
            .expect("page");
    assert_eq!(rest, [marios]);
    assert_eq!(
        f.db.team(f.season.id, luigis.id).await.expect("team"),
        Some(luigis.clone())
    );
    assert_eq!(f.db.team(MISSING, luigis.id).await.expect("team"), None);
    assert_eq!(f.db.roster(luigis.id).await.expect("roster"), []);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_owner_and_admins_create_teams_for_any_member(pool: PgPool) {
    let f = fixture(&pool).await;
    let peach = account(&pool, "peach@example.it").await;
    let toad = account(&pool, "toad@example.it").await;
    let daisy = account(&pool, "daisy@example.it").await;
    let peach_member = join(&f.db, f.mario, &f.league, peach, 2).await;
    let toad_member = join(&f.db, f.mario, &f.league, toad, 3).await;

    assert_eq!(
        f.create(f.luigi, Some(peach_member), "Peach FC").await,
        Err(Refusal::NotAllowed)
    );
    assert_eq!(
        f.create(f.luigi, Some(MISSING), "Nobody FC").await,
        Err(Refusal::NotAllowed)
    );
    let luigis = created(
        f.create(f.luigi, Some(f.luigi_member), "Luigi United")
            .await,
    );
    assert_eq!(luigis.member_id, f.luigi_member);
    let peachs = created(f.create(f.mario, Some(peach_member), "Peach FC").await);
    assert_eq!(peachs.member_id, peach_member);
    f.db.set_role(f.mario, f.league.id, f.luigi_member, Role::Admin)
        .await
        .expect("promote")
        .expect("allowed");
    let toads = created(f.create(f.luigi, Some(toad_member), "Toad Town").await);
    assert_eq!(toads.member_id, toad_member);

    assert_eq!(
        f.create(daisy, None, "Daisy FC").await,
        Err(Refusal::NotMember)
    );
    assert_eq!(
        f.create(f.mario, Some(MISSING), "Nobody FC").await,
        Err(Refusal::NotFound)
    );
    f.db.remove_member(peach, f.league.id, peach_member)
        .await
        .expect("leave")
        .expect("allowed");
    assert_eq!(
        f.create(peach, None, "Peach FC").await,
        Err(Refusal::NotMember)
    );
    assert_eq!(
        f.create(f.mario, Some(peach_member), "Peach FC").await,
        Err(Refusal::NotFound),
        "a member who left"
    );

    let other =
        f.db.create_league(daisy, "Lega di Daisy", "Daisy")
            .await
            .expect("league")
            .expect("account");
    let Ok(AddedSeason::Added(others)) =
        f.db.add_season(daisy, other.id, f.season.season_id, 1, RULES)
            .await
            .expect("add season")
    else {
        panic!("season not added");
    };
    for league_season_id in [others.id, MISSING] {
        assert_eq!(
            f.db.create_team(f.mario, f.league.id, league_season_id, None, "Real Mario")
                .await
                .expect("create team"),
            Err(Refusal::NotFound),
            "{league_season_id}"
        );
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_roster_lists_the_players_held_now(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    let marios = created(f.create(f.mario, None, "Real Mario").await);
    let [lautaro, thuram, leao] = [
        player(&pool, "Lautaro").await,
        player(&pool, "Thuram").await,
        player(&pool, "Leao").await,
    ];
    let sold = hold(&pool, &luigis, f.season.id, leao, 30)
        .await
        .expect("hold");
    sqlx::query("UPDATE roster_entries SET released_at = now() WHERE id = $1")
        .bind(sold)
        .execute(&pool)
        .await
        .expect("release");
    hold(&pool, &luigis, f.season.id, lautaro, 120)
        .await
        .expect("hold");
    hold(&pool, &luigis, f.season.id, thuram, 79)
        .await
        .expect("hold");

    let roster = f.db.roster(luigis.id).await.expect("roster");
    let held: Vec<_> = roster
        .iter()
        .map(|entry| (entry.player_id, entry.role, entry.price))
        .collect();
    assert_eq!(
        held,
        [
            (lautaro, Position::Forward, 120),
            (thuram, Position::Forward, 79)
        ]
    );

    assert!(
        hold(&pool, &marios, f.season.id, lautaro, 1).await.is_err(),
        "a player is on one team at a time"
    );
    assert!(hold(&pool, &marios, f.season.id, leao, 1).await.is_ok());
    assert!(
        hold(&pool, &marios, MISSING, thuram, 1).await.is_err(),
        "an entry belongs to its team's league season"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn deleting_a_league_takes_its_teams(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    hold(
        &pool,
        &luigis,
        f.season.id,
        player(&pool, "Lautaro").await,
        120,
    )
    .await
    .expect("hold");
    assert_eq!(
        f.db.delete_league(f.mario, f.league.id)
            .await
            .expect("delete"),
        Ok(())
    );
    let rows: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM teams), (SELECT count(*) FROM roster_entries)",
    )
    .fetch_one(&pool)
    .await
    .expect("count");
    assert_eq!(rows, (0, 0));
}
