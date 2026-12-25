use std::time::Duration;

use fantasma_store::{
    AddedSeason, Bought, CreatedTeam, Db, Joined, LeagueSeason, MyLeague, Position, Purchase,
    Refusal, Released, Role, RosterEntry, Team, Traded,
};
use serde_json::Value;
use sqlx::PgPool;
use time::OffsetDateTime;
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

/// Enters `player` in `club`'s squad for the season, as `role`, from the season's start.
async fn sign(pool: &PgPool, season_id: Uuid, club: &str, player: Uuid, role: Position) {
    sqlx::query(
        "WITH club AS (
             INSERT INTO clubs (name, source, source_id, licence)
             VALUES ($2, 'wikidata', $2, 'CC0-1.0')
             ON CONFLICT (source, source_id) DO UPDATE SET name = EXCLUDED.name
             RETURNING id
         ), entered AS (
             INSERT INTO season_clubs (season_id, club_id, source, licence)
             SELECT $1, id, 'wikidata', 'CC0-1.0' FROM club
             ON CONFLICT DO NOTHING
         )
         INSERT INTO squad_members (season_id, club_id, player_id, role, joined_on, revision_id,
                                    source, licence)
         SELECT $1, id, $3, $4, '2026-07-01', 1, 'wikidata', 'CC0-1.0' FROM club",
    )
    .bind(season_id)
    .bind(club)
    .bind(player)
    .bind(role)
    .execute(pool)
    .await
    .expect("sign");
}

/// A judge that admits every purchase.
const ADMITTED: fn(&str, Position, &[RosterEntry]) -> Result<(), ()> = |_, _, _| Ok(());
/// A judge that lets every team's roster stand.
const FITS: fn(&str, Uuid, &[RosterEntry]) -> Result<(), ()> = |_, _, _| Ok(());
/// Refunds half the price, rounded down.
const HALF: fn(&str, i32) -> Result<i32, ()> = |_, price| Ok(price / 2);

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
async fn wait_for_a_lock_waiter(pool: &PgPool) {
    while lock_waiters(pool).await == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Waits until `task` blocks on a lock behind one other connection, or ends.
async fn wait_until_blocked<T>(pool: &PgPool, task: &tokio::task::JoinHandle<T>) {
    while !task.is_finished() && lock_waiters(pool).await < 2 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Records `player` on `team` directly, skipping every check.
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
    /// A player in Inter's squad for the league season's registry season.
    async fn signed(&self, pool: &PgPool, name: &str, role: Position) -> Uuid {
        let player = player(pool, name).await;
        sign(pool, self.season.season_id, "Inter", player, role).await;
        player
    }

    /// `account_id` records `team` buying `player` for `price`, judged by `admit`.
    async fn buy<E>(
        &self,
        account_id: Uuid,
        team: &Team,
        player_id: Uuid,
        price: i32,
        admit: impl FnOnce(&str, Position, &[RosterEntry]) -> Result<(), E>,
    ) -> Result<Bought<E>, Refusal> {
        self.db
            .buy_player(
                account_id,
                self.league.id,
                self.season.id,
                team.id,
                Purchase { player_id, price },
                admit,
            )
            .await
            .expect("buy")
    }

    /// `account_id` releases `player_id` from `team`, refunded by `refund`.
    async fn release<E>(
        &self,
        account_id: Uuid,
        team: &Team,
        player_id: Uuid,
        refund: impl FnOnce(&str, i32) -> Result<i32, E>,
    ) -> Result<Released<E>, Refusal> {
        self.db
            .release_player(
                account_id,
                self.league.id,
                self.season.id,
                team.id,
                player_id,
                refund,
            )
            .await
            .expect("release")
    }

    /// `account_id` trades `players` between `teams`, judged by `fits`.
    async fn trade<E>(
        &self,
        account_id: Uuid,
        teams: [&Team; 2],
        players: &[Uuid],
        fits: impl Fn(&str, Uuid, &[RosterEntry]) -> Result<(), E>,
    ) -> Result<Traded<E>, Refusal> {
        self.db
            .trade(
                account_id,
                self.league.id,
                self.season.id,
                teams.map(|team| team.id),
                players,
                fits,
            )
            .await
            .expect("trade")
    }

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

fn bought<E: std::fmt::Debug>(outcome: Result<Bought<E>, Refusal>) -> RosterEntry {
    match outcome {
        Ok(Bought::Bought(entry)) => entry,
        other => panic!("not bought: {other:?}"),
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
    assert_eq!(f.db.roster_entries(luigis.id).await.expect("entries"), []);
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
async fn a_team_keeps_every_entry_with_the_refunds_of_its_releases(pool: PgPool) {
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
    let release = async |released: bool, refund: Option<i32>| {
        sqlx::query(
            "UPDATE roster_entries SET released_at = CASE WHEN $2 THEN now() END, refund = $3
             WHERE id = $1",
        )
        .bind(sold)
        .bind(released)
        .bind(refund)
        .execute(&pool)
        .await
    };
    for (released, refund) in [
        (true, None),
        (false, Some(0)),
        (true, Some(31)),
        (true, Some(-1)),
    ] {
        assert!(
            release(released, refund).await.is_err(),
            "released {released} with refund {refund:?}"
        );
    }
    release(true, Some(15)).await.expect("release");
    hold(&pool, &luigis, f.season.id, lautaro, 120)
        .await
        .expect("hold");
    hold(&pool, &luigis, f.season.id, thuram, 79)
        .await
        .expect("hold");

    let entries = f.db.roster_entries(luigis.id).await.expect("entries");
    let entries: Vec<_> = entries
        .iter()
        .map(|entry| (entry.player_id, entry.role, entry.price, entry.refund))
        .collect();
    assert_eq!(
        entries,
        [
            (leao, Position::Forward, 30, Some(15)),
            (lautaro, Position::Forward, 120, None),
            (thuram, Position::Forward, 79, None)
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

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_owner_and_admins_record_purchases_judged_under_the_newest_rules(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    let lautaro = f.signed(&pool, "Lautaro", Position::Forward).await;
    let barella = f.signed(&pool, "Barella", Position::Midfielder).await;
    sqlx::query(
        "INSERT INTO league_rules (league_season_id, version, effective_from_matchday,
                                   schema_version, document, created_by)
         VALUES ($1, 2, 1, 1, '{\"schema_version\": 1, \"newest\": true}', $2)",
    )
    .bind(f.season.id)
    .bind(f.league.member_id)
    .execute(&pool)
    .await
    .expect("second rules version");

    let first = bought(f.buy(f.mario, &luigis, lautaro, 120, ADMITTED).await);
    assert_eq!(
        (first.player_id, first.role, first.price),
        (lautaro, Position::Forward, 120)
    );
    assert_eq!(
        f.db.roster_entries(luigis.id).await.expect("entries"),
        std::slice::from_ref(&first)
    );

    let mut judged = None;
    let refused = f
        .buy(f.mario, &luigis, barella, 30, |rules, role, roster| {
            judged = Some((rules.to_owned(), role, roster.to_vec()));
            Err("over budget")
        })
        .await;
    assert_eq!(refused, Ok(Bought::Refused("over budget")));
    let (rules, role, roster) = judged.expect("judged");
    let rules: Value = serde_json::from_str(&rules).expect("json");
    assert_eq!(rules["newest"], true);
    assert_eq!(role, Position::Midfielder);
    assert_eq!(roster, std::slice::from_ref(&first));
    assert_eq!(
        f.db.roster_entries(luigis.id).await.expect("entries"),
        std::slice::from_ref(&first),
        "a refused purchase writes nothing"
    );

    assert_eq!(
        f.buy(f.luigi, &luigis, barella, 30, ADMITTED).await,
        Err(Refusal::NotAllowed)
    );
    f.db.set_role(f.mario, f.league.id, f.luigi_member, Role::Admin)
        .await
        .expect("promote")
        .expect("allowed");
    let second = bought(f.buy(f.luigi, &luigis, barella, 30, ADMITTED).await);
    assert_eq!(
        (second.player_id, second.role, second.price),
        (barella, Position::Midfielder, 30)
    );
    assert_eq!(
        f.db.roster_entries(luigis.id).await.expect("entries"),
        [first, second]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn purchases_reach_only_the_callers_league_teams(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    let lautaro = f.signed(&pool, "Lautaro", Position::Forward).await;
    let daisy = account(&pool, "daisy@example.it").await;
    assert_eq!(
        f.buy(daisy, &luigis, lautaro, 1, ADMITTED).await,
        Err(Refusal::NotMember)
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
    let daisys = match f
        .db
        .create_team(daisy, other.id, others.id, None, "Daisy FC")
        .await
        .expect("create team")
    {
        Ok(CreatedTeam::Created(team)) => team,
        other => panic!("not created: {other:?}"),
    };
    for (league_season_id, team_id) in [
        (f.season.id, daisys.id),
        (f.season.id, MISSING),
        (others.id, luigis.id),
        (others.id, daisys.id),
    ] {
        assert_eq!(
            f.db.buy_player(
                f.mario,
                f.league.id,
                league_season_id,
                team_id,
                Purchase {
                    player_id: lautaro,
                    price: 1
                },
                ADMITTED,
            )
            .await
            .expect("buy"),
            Err(Refusal::NotFound),
            "{league_season_id} {team_id}"
        );
    }
    assert_eq!(f.db.roster_entries(daisys.id).await.expect("entries"), []);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn only_players_in_the_season_squads_are_bought(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    let unsigned = player(&pool, "Nobody").await;
    let departed = f.signed(&pool, "Departed", Position::Defender).await;
    sqlx::query("UPDATE squad_members SET left_on = '2026-09-01' WHERE player_id = $1")
        .bind(departed)
        .execute(&pool)
        .await
        .expect("leave");
    let last_season: Uuid = sqlx::query_scalar(
        "INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
         SELECT competition_id, '2025-26', '2025-08-23', '2026-05-24', 'wikidata', 'Q0', 'CC0-1.0'
         FROM seasons WHERE id = $1
         RETURNING id",
    )
    .bind(f.season.season_id)
    .fetch_one(&pool)
    .await
    .expect("last season");
    let retired = player(&pool, "Retired").await;
    sign(&pool, last_season, "Inter", retired, Position::Forward).await;
    for player in [unsigned, departed, retired, MISSING] {
        assert_eq!(
            f.buy(f.mario, &luigis, player, 1, ADMITTED).await,
            Ok(Bought::NotInSquads),
            "{player}"
        );
    }

    let moved = f.signed(&pool, "Moved", Position::Midfielder).await;
    sign(&pool, f.season.season_id, "Milan", moved, Position::Forward).await;
    sqlx::query(
        "UPDATE squad_members SET joined_on = '2027-01-10'
         FROM clubs WHERE clubs.id = squad_members.club_id AND clubs.name = 'Milan'",
    )
    .execute(&pool)
    .await
    .expect("join Milan later");
    let entry = bought(f.buy(f.mario, &luigis, moved, 1, ADMITTED).await);
    assert_eq!(
        entry.role,
        Position::Forward,
        "the role at the club joined last"
    );
    assert_eq!(
        f.db.roster_entries(luigis.id).await.expect("entries"),
        [entry]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_player_is_bought_by_one_team_at_a_time(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    let marios = created(f.create(f.mario, None, "Real Mario").await);
    let lautaro = f.signed(&pool, "Lautaro", Position::Forward).await;
    let first = bought(f.buy(f.mario, &marios, lautaro, 120, ADMITTED).await);
    for team in [&luigis, &marios] {
        assert_eq!(
            f.buy(f.mario, team, lautaro, 1, |_, _, _| Err(())).await,
            Ok(Bought::Taken),
            "{}",
            team.name
        );
    }
    assert_eq!(f.db.roster_entries(luigis.id).await.expect("entries"), []);
    assert_eq!(
        f.db.roster_entries(marios.id).await.expect("entries"),
        [first]
    );

    assert!(matches!(
        f.release(f.mario, &marios, lautaro, HALF).await,
        Ok(Released::Released(_))
    ));
    let again = bought(f.buy(f.mario, &luigis, lautaro, 90, ADMITTED).await);
    assert_eq!(
        f.db.roster_entries(luigis.id).await.expect("entries"),
        [again]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_purchase_that_loses_the_race_for_a_player_is_taken(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    let marios = created(f.create(f.mario, None, "Real Mario").await);
    let lautaro = f.signed(&pool, "Lautaro", Position::Forward).await;

    // Mario's team takes Lautaro in a transaction still open when Luigi's purchase checks him.
    let mut rival = pool.begin().await.expect("begin");
    sqlx::query(
        "INSERT INTO roster_entries (team_id, league_season_id, player_id, role, price)
         VALUES ($1, $2, $3, 'forward', 120)",
    )
    .bind(marios.id)
    .bind(f.season.id)
    .bind(lautaro)
    .execute(&mut *rival)
    .await
    .expect("rival purchase");
    let buying = {
        let (db, league_id, season_id, team_id) =
            (f.db.clone(), f.league.id, f.season.id, luigis.id);
        let mario = f.mario;
        tokio::spawn(async move {
            db.buy_player(
                mario,
                league_id,
                season_id,
                team_id,
                Purchase {
                    player_id: lautaro,
                    price: 1,
                },
                ADMITTED,
            )
            .await
            .expect("buy")
        })
    };
    wait_for_a_lock_waiter(&pool).await;
    rival.commit().await.expect("commit");

    assert_eq!(buying.await.expect("task"), Ok(Bought::Taken));
    assert_eq!(f.db.roster_entries(luigis.id).await.expect("entries"), []);
    let held = f.db.roster_entries(marios.id).await.expect("entries");
    assert_eq!(
        held.iter().map(|entry| entry.player_id).collect::<Vec<_>>(),
        [lautaro]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_purchase_that_waits_holds_the_player_from_when_it_is_recorded(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    let lautaro = f.signed(&pool, "Lautaro", Position::Forward).await;

    let mut pause = pool.begin().await.expect("begin");
    sqlx::query("SELECT FROM teams WHERE id = $1 FOR UPDATE")
        .bind(luigis.id)
        .execute(&mut *pause)
        .await
        .expect("hold the team");
    let buying = {
        let (db, league_id, season_id, team_id, mario) =
            (f.db.clone(), f.league.id, f.season.id, luigis.id, f.mario);
        tokio::spawn(async move {
            db.buy_player(
                mario,
                league_id,
                season_id,
                team_id,
                Purchase {
                    player_id: lautaro,
                    price: 120,
                },
                ADMITTED,
            )
            .await
            .expect("buy")
        })
    };
    wait_for_a_lock_waiter(&pool).await;
    let waiting: OffsetDateTime = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&pool)
        .await
        .expect("clock");
    pause.commit().await.expect("commit");

    let entry = bought(buying.await.expect("task"));
    assert!(
        entry.acquired_at > waiting,
        "{} > {waiting}",
        entry.acquired_at
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_owner_and_admins_release_players_for_the_refund_the_newest_rules_set(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    let lautaro = f.signed(&pool, "Lautaro", Position::Forward).await;
    let barella = f.signed(&pool, "Barella", Position::Midfielder).await;
    let bought_lautaro = bought(f.buy(f.mario, &luigis, lautaro, 120, ADMITTED).await);
    let bought_barella = bought(f.buy(f.mario, &luigis, barella, 31, ADMITTED).await);
    sqlx::query(
        "INSERT INTO league_rules (league_season_id, version, effective_from_matchday,
                                   schema_version, document, created_by)
         VALUES ($1, 2, 1, 2, '{\"schema_version\": 2, \"newest\": true}', $2)",
    )
    .bind(f.season.id)
    .bind(f.league.member_id)
    .execute(&pool)
    .await
    .expect("second rules version");

    assert_eq!(
        f.release(f.mario, &luigis, lautaro, |_, _| Err("unreadable rules"))
            .await,
        Ok(Released::Refused("unreadable rules"))
    );
    assert_eq!(
        f.release(f.luigi, &luigis, lautaro, HALF).await,
        Err(Refusal::NotAllowed)
    );
    assert_eq!(
        f.db.roster_entries(luigis.id).await.expect("entries"),
        [bought_lautaro.clone(), bought_barella.clone()],
        "a refused release writes nothing"
    );

    let mut judged = None;
    let Ok(Released::Released(released)) = f
        .release(f.mario, &luigis, lautaro, |rules, price| {
            judged = Some((rules.to_owned(), price));
            Ok::<_, ()>(60)
        })
        .await
    else {
        panic!("not released");
    };
    let (rules, price) = judged.expect("judged");
    let rules: Value = serde_json::from_str(&rules).expect("json");
    assert_eq!(rules["newest"], true);
    assert_eq!(price, 120);
    let released_lautaro = RosterEntry {
        refund: Some(60),
        ..bought_lautaro
    };
    assert_eq!(released, released_lautaro);
    assert_eq!(
        f.release(f.mario, &luigis, lautaro, HALF).await,
        Ok(Released::NotHeld),
        "released already"
    );

    f.db.set_role(f.mario, f.league.id, f.luigi_member, Role::Admin)
        .await
        .expect("promote")
        .expect("allowed");
    let Ok(Released::Released(released)) = f.release(f.luigi, &luigis, barella, HALF).await else {
        panic!("not released");
    };
    assert_eq!(released.refund, Some(15));
    let back = bought(f.buy(f.mario, &luigis, lautaro, 90, ADMITTED).await);
    assert_eq!(
        f.db.roster_entries(luigis.id).await.expect("entries"),
        [
            released_lautaro,
            RosterEntry {
                refund: Some(15),
                ..bought_barella
            },
            back
        ],
        "a released player is back in the pool"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn releases_reach_only_players_the_callers_league_teams_hold(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    let marios = created(f.create(f.mario, None, "Real Mario").await);
    let lautaro = f.signed(&pool, "Lautaro", Position::Forward).await;
    let held = bought(f.buy(f.mario, &marios, lautaro, 120, ADMITTED).await);
    for player in [lautaro, MISSING] {
        assert_eq!(
            f.release(f.mario, &luigis, player, HALF).await,
            Ok(Released::NotHeld),
            "{player}"
        );
    }
    let daisy = account(&pool, "daisy@example.it").await;
    assert_eq!(
        f.release(daisy, &marios, lautaro, HALF).await,
        Err(Refusal::NotMember)
    );
    for (league_id, league_season_id, team_id, refusal) in [
        (f.league.id, f.season.id, MISSING, Refusal::NotFound),
        (f.league.id, MISSING, marios.id, Refusal::NotFound),
        (MISSING, f.season.id, marios.id, Refusal::NotMember),
    ] {
        assert_eq!(
            f.db.release_player(f.mario, league_id, league_season_id, team_id, lautaro, HALF)
                .await
                .expect("release"),
            Err(refusal),
            "{league_id} {league_season_id} {team_id}"
        );
    }
    assert_eq!(
        f.db.roster_entries(marios.id).await.expect("entries"),
        [held]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_trade_moves_players_at_their_price_once_both_rosters_fit(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    let marios = created(f.create(f.mario, None, "Real Mario").await);
    let lautaro = f.signed(&pool, "Lautaro", Position::Forward).await;
    let barella = f.signed(&pool, "Barella", Position::Midfielder).await;
    let leao = f.signed(&pool, "Leao", Position::Forward).await;
    let luigis_lautaro = bought(f.buy(f.mario, &luigis, lautaro, 120, ADMITTED).await);
    let marios_barella = bought(f.buy(f.mario, &marios, barella, 30, ADMITTED).await);
    let marios_leao = bought(f.buy(f.mario, &marios, leao, 50, ADMITTED).await);
    sqlx::query(
        "INSERT INTO league_rules (league_season_id, version, effective_from_matchday,
                                   schema_version, document, created_by)
         VALUES ($1, 2, 1, 2, '{\"schema_version\": 2, \"newest\": true}', $2)",
    )
    .bind(f.season.id)
    .bind(f.league.member_id)
    .execute(&pool)
    .await
    .expect("second rules version");

    assert_eq!(
        f.trade(
            f.mario,
            [&luigis, &marios],
            &[lautaro, barella],
            |_, team_id, _| {
                if team_id == marios.id {
                    Err("marios")
                } else {
                    Ok(())
                }
            }
        )
        .await,
        Ok(Traded::Refused("marios"))
    );
    assert_eq!(
        f.trade(f.luigi, [&luigis, &marios], &[lautaro, barella], FITS)
            .await,
        Err(Refusal::NotAllowed)
    );
    assert_eq!(
        f.db.roster_entries(luigis.id).await.expect("entries"),
        std::slice::from_ref(&luigis_lautaro),
        "a refused trade writes nothing"
    );
    assert_eq!(
        f.db.roster_entries(marios.id).await.expect("entries"),
        [marios_barella.clone(), marios_leao.clone()]
    );

    let judged = std::sync::Mutex::new(Vec::new());
    let Ok(Traded::Traded(mut moved)) = f
        .trade(
            f.mario,
            [&luigis, &marios],
            &[barella, lautaro, barella],
            |rules, team_id, entries| {
                let rules: Value = serde_json::from_str(rules).expect("json");
                judged.lock().expect("judged").push((
                    rules["newest"].clone(),
                    team_id,
                    entries.to_vec(),
                ));
                Ok::<_, ()>(())
            },
        )
        .await
    else {
        panic!("not traded");
    };
    moved.sort_by_key(|moved| moved.entry.player_id);
    let mut expected = vec![(marios.id, lautaro, 120), (luigis.id, barella, 30)];
    expected.sort_by_key(|&(_, player_id, _)| player_id);
    assert_eq!(
        moved
            .iter()
            .map(|moved| (moved.team_id, moved.entry.player_id, moved.entry.price))
            .collect::<Vec<_>>(),
        expected
    );
    assert!(moved.iter().all(|moved| moved.entry.refund.is_none()));

    let luigis_entries = f.db.roster_entries(luigis.id).await.expect("entries");
    let marios_entries = f.db.roster_entries(marios.id).await.expect("entries");
    let summary = |entries: &[RosterEntry]| -> Vec<_> {
        entries
            .iter()
            .map(|entry| (entry.player_id, entry.role, entry.price, entry.refund))
            .collect()
    };
    assert_eq!(
        summary(&luigis_entries),
        [
            (lautaro, Position::Forward, 120, Some(120)),
            (barella, Position::Midfielder, 30, None)
        ],
        "the old team gets the whole price back"
    );
    assert_eq!(
        summary(&marios_entries),
        [
            (barella, Position::Midfielder, 30, Some(30)),
            (leao, Position::Forward, 50, None),
            (lautaro, Position::Forward, 120, None)
        ]
    );
    assert_eq!(
        judged.into_inner().expect("judged"),
        [
            (Value::Bool(true), luigis.id, luigis_entries),
            (Value::Bool(true), marios.id, marios_entries)
        ],
        "each team judged on its entries after the trade, under the newest rules"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_trade_moves_only_players_the_two_teams_of_the_callers_league_hold(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    let marios = created(f.create(f.mario, None, "Real Mario").await);
    let peach = account(&pool, "peach@example.it").await;
    let peach_member = join(&f.db, f.mario, &f.league, peach, 2).await;
    let peachs = created(f.create(f.mario, Some(peach_member), "Peach FC").await);
    let lautaro = f.signed(&pool, "Lautaro", Position::Forward).await;
    let thuram = f.signed(&pool, "Thuram", Position::Forward).await;
    let held = bought(f.buy(f.mario, &luigis, lautaro, 120, ADMITTED).await);
    let peachs_thuram = bought(f.buy(f.mario, &peachs, thuram, 10, ADMITTED).await);
    for player in [thuram, MISSING] {
        assert_eq!(
            f.trade(f.mario, [&luigis, &marios], &[lautaro, player], FITS)
                .await,
            Ok(Traded::NotHeld(player)),
            "{player}"
        );
    }

    let daisy = account(&pool, "daisy@example.it").await;
    assert_eq!(
        f.trade(daisy, [&luigis, &marios], &[lautaro], FITS).await,
        Err(Refusal::NotMember)
    );
    for (league_id, league_season_id, teams, refusal) in [
        (
            f.league.id,
            f.season.id,
            [luigis.id, MISSING],
            Refusal::NotFound,
        ),
        (
            f.league.id,
            f.season.id,
            [luigis.id, luigis.id],
            Refusal::NotFound,
        ),
        (
            f.league.id,
            MISSING,
            [luigis.id, marios.id],
            Refusal::NotFound,
        ),
        (
            MISSING,
            f.season.id,
            [luigis.id, marios.id],
            Refusal::NotMember,
        ),
    ] {
        assert_eq!(
            f.db.trade(
                f.mario,
                league_id,
                league_season_id,
                teams,
                &[lautaro],
                FITS
            )
            .await
            .expect("trade"),
            Err(refusal),
            "{league_id} {league_season_id} {teams:?}"
        );
    }
    assert_eq!(
        f.db.roster_entries(luigis.id).await.expect("entries"),
        [held]
    );
    assert_eq!(f.db.roster_entries(marios.id).await.expect("entries"), []);
    assert_eq!(
        f.db.roster_entries(peachs.id).await.expect("entries"),
        [peachs_thuram]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn members_who_leave_or_are_removed_put_their_players_back_in_the_pool(pool: PgPool) {
    let f = fixture(&pool).await;
    let peach = account(&pool, "peach@example.it").await;
    let peach_member = join(&f.db, f.mario, &f.league, peach, 2).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    let peachs = created(f.create(peach, None, "Peach FC").await);
    let marios = created(f.create(f.mario, None, "Real Mario").await);
    let lautaro = f.signed(&pool, "Lautaro", Position::Forward).await;
    let barella = f.signed(&pool, "Barella", Position::Midfielder).await;
    let thuram = f.signed(&pool, "Thuram", Position::Forward).await;
    let luigis_lautaro = bought(f.buy(f.mario, &luigis, lautaro, 120, ADMITTED).await);
    bought(f.buy(f.mario, &luigis, barella, 30, ADMITTED).await);
    let Ok(Released::Released(sold)) = f.release(f.mario, &luigis, barella, HALF).await else {
        panic!("not released");
    };
    let peachs_thuram = bought(f.buy(f.mario, &peachs, thuram, 10, ADMITTED).await);

    f.db.remove_member(f.mario, f.league.id, f.luigi_member)
        .await
        .expect("remove")
        .expect("allowed");
    f.db.remove_member(peach, f.league.id, peach_member)
        .await
        .expect("leave")
        .expect("allowed");

    assert_eq!(
        f.db.roster_entries(luigis.id).await.expect("entries"),
        [
            RosterEntry {
                refund: Some(0),
                ..luigis_lautaro
            },
            sold
        ],
        "a removed member's players go back with no refund; an earlier release keeps its refund"
    );
    assert_eq!(
        f.db.roster_entries(peachs.id).await.expect("entries"),
        [RosterEntry {
            refund: Some(0),
            ..peachs_thuram
        }],
        "so do the players of a member who leaves"
    );
    assert_eq!(
        f.db.teams(f.season.id, None, 50).await.expect("teams"),
        [luigis, peachs, marios.clone()],
        "their teams stay"
    );
    for player in [lautaro, thuram] {
        bought(f.buy(f.mario, &marios, player, 1, ADMITTED).await);
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_deleted_owners_players_go_back_in_the_pool_of_the_league_they_hand_over(pool: PgPool) {
    let f = fixture(&pool).await;
    let marios = created(f.create(f.mario, None, "Real Mario").await);
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    let lautaro = f.signed(&pool, "Lautaro", Position::Forward).await;
    let marios_lautaro = bought(f.buy(f.mario, &marios, lautaro, 120, ADMITTED).await);

    assert!(
        f.db.delete_account(f.mario, &[0; 32])
            .await
            .expect("delete account")
    );

    assert_eq!(
        f.db.my_league(f.luigi, f.league.id)
            .await
            .expect("read")
            .map(|league| league.role),
        Some(Role::Owner),
        "the league passes to Luigi"
    );
    assert_eq!(
        f.db.team(f.season.id, marios.id).await.expect("team"),
        Some(marios.clone())
    );
    assert_eq!(
        f.db.roster_entries(marios.id).await.expect("entries"),
        [RosterEntry {
            refund: Some(0),
            ..marios_lautaro
        }]
    );
    bought(f.buy(f.luigi, &luigis, lautaro, 1, ADMITTED).await);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_team_whose_member_left_takes_no_purchase_release_or_trade(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    let marios = created(f.create(f.mario, None, "Real Mario").await);
    let lautaro = f.signed(&pool, "Lautaro", Position::Forward).await;
    let barella = f.signed(&pool, "Barella", Position::Midfielder).await;
    bought(f.buy(f.mario, &luigis, lautaro, 120, ADMITTED).await);
    let marios_barella = bought(f.buy(f.mario, &marios, barella, 30, ADMITTED).await);
    f.db.remove_member(f.mario, f.league.id, f.luigi_member)
        .await
        .expect("remove")
        .expect("allowed");
    let luigis_entries = f.db.roster_entries(luigis.id).await.expect("entries");

    assert_eq!(
        f.buy(f.mario, &luigis, lautaro, 1, ADMITTED).await,
        Err(Refusal::Frozen(luigis.id))
    );
    assert_eq!(
        f.release(f.mario, &luigis, lautaro, HALF).await,
        Err(Refusal::Frozen(luigis.id))
    );
    for teams in [[&marios, &luigis], [&luigis, &marios]] {
        assert_eq!(
            f.trade(f.mario, teams, &[barella], FITS).await,
            Err(Refusal::Frozen(luigis.id)),
            "{}",
            teams[0].name
        );
    }
    assert_eq!(
        f.db.roster_entries(luigis.id).await.expect("entries"),
        luigis_entries,
        "nothing written"
    );
    assert_eq!(
        f.db.roster_entries(marios.id).await.expect("entries"),
        [marios_barella]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_member_who_rejoins_plays_a_new_team_and_the_old_one_stays_frozen(pool: PgPool) {
    let f = fixture(&pool).await;
    let old = created(f.create(f.luigi, None, "Luigi United").await);
    f.db.remove_member(f.mario, f.league.id, f.luigi_member)
        .await
        .expect("remove")
        .expect("allowed");
    let rejoined = join(&f.db, f.mario, &f.league, f.luigi, 2).await;
    assert_ne!(rejoined, f.luigi_member);
    assert_eq!(
        f.create(f.mario, Some(f.luigi_member), "Luigi City").await,
        Err(Refusal::NotFound),
        "the old membership has ended"
    );

    let new = created(f.create(f.luigi, None, "Luigi City").await);
    assert_eq!(new.member_id, rejoined);
    assert_eq!(
        f.db.teams(f.season.id, None, 50).await.expect("teams"),
        [old.clone(), new.clone()]
    );
    let lautaro = f.signed(&pool, "Lautaro", Position::Forward).await;
    assert_eq!(
        f.buy(f.mario, &old, lautaro, 1, ADMITTED).await,
        Err(Refusal::Frozen(old.id))
    );
    bought(f.buy(f.mario, &new, lautaro, 1, ADMITTED).await);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_member_leaving_mid_purchase_sends_the_player_back_to_the_pool(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    let lautaro = f.signed(&pool, "Lautaro", Position::Forward).await;

    // Holding Luigi's team pauses Mario's purchase for it partway; Luigi leaves meanwhile.
    let mut pause = pool.begin().await.expect("begin");
    sqlx::query("SELECT FROM teams WHERE id = $1 FOR UPDATE")
        .bind(luigis.id)
        .execute(&mut *pause)
        .await
        .expect("hold the team");
    let buying = {
        let (db, league_id, season_id, team_id, mario) =
            (f.db.clone(), f.league.id, f.season.id, luigis.id, f.mario);
        tokio::spawn(async move {
            db.buy_player(
                mario,
                league_id,
                season_id,
                team_id,
                Purchase {
                    player_id: lautaro,
                    price: 120,
                },
                ADMITTED,
            )
            .await
            .expect("buy")
        })
    };
    wait_for_a_lock_waiter(&pool).await;
    let leaving = {
        let (db, league_id, luigi, member_id) =
            (f.db.clone(), f.league.id, f.luigi, f.luigi_member);
        tokio::spawn(async move {
            db.remove_member(luigi, league_id, member_id)
                .await
                .expect("leave")
        })
    };
    wait_until_blocked(&pool, &leaving).await;
    pause.commit().await.expect("commit");

    assert!(matches!(buying.await.expect("task"), Ok(Bought::Bought(_))));
    assert_eq!(leaving.await.expect("task"), Ok(()));
    let entries = f.db.roster_entries(luigis.id).await.expect("entries");
    assert_eq!(
        entries
            .iter()
            .map(|entry| (entry.player_id, entry.refund))
            .collect::<Vec<_>>(),
        [(lautaro, Some(0))],
        "the purchase lands first and goes back with Luigi"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_purchase_mid_departure_finds_the_team_frozen(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigis = created(f.create(f.luigi, None, "Luigi United").await);
    let lautaro = f.signed(&pool, "Lautaro", Position::Forward).await;
    let thuram = f.signed(&pool, "Thuram", Position::Forward).await;
    bought(f.buy(f.mario, &luigis, lautaro, 120, ADMITTED).await);

    // Holding Luigi's entry pauses his leaving after it ends his membership; Mario buys meanwhile.
    let mut pause = pool.begin().await.expect("begin");
    sqlx::query("SELECT FROM roster_entries WHERE team_id = $1 FOR UPDATE")
        .bind(luigis.id)
        .execute(&mut *pause)
        .await
        .expect("hold the entry");
    let leaving = {
        let (db, league_id, luigi, member_id) =
            (f.db.clone(), f.league.id, f.luigi, f.luigi_member);
        tokio::spawn(async move {
            db.remove_member(luigi, league_id, member_id)
                .await
                .expect("leave")
        })
    };
    wait_for_a_lock_waiter(&pool).await;
    let buying = {
        let (db, league_id, season_id, team_id, mario) =
            (f.db.clone(), f.league.id, f.season.id, luigis.id, f.mario);
        tokio::spawn(async move {
            db.buy_player(
                mario,
                league_id,
                season_id,
                team_id,
                Purchase {
                    player_id: thuram,
                    price: 10,
                },
                ADMITTED,
            )
            .await
            .expect("buy")
        })
    };
    wait_until_blocked(&pool, &buying).await;
    pause.commit().await.expect("commit");

    assert_eq!(leaving.await.expect("task"), Ok(()));
    assert_eq!(buying.await.expect("task"), Err(Refusal::Frozen(luigis.id)));
    let entries = f.db.roster_entries(luigis.id).await.expect("entries");
    assert_eq!(
        entries
            .iter()
            .map(|entry| (entry.player_id, entry.refund))
            .collect::<Vec<_>>(),
        [(lautaro, Some(0))]
    );
}
