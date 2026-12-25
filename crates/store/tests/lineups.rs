use std::time::Duration;

use fantasma_store::{
    AddedSeason, CreatedTeam, Db, Joined, JudgedLineup, LeagueSeason, LineupVersion,
    LineupVersions, MatchdayLineup, MyLeague, Position, Published, Purchase, Refusal, Released,
    Role, Selection, Submitted, Team,
};
use sqlx::PgPool;
use time::OffsetDateTime;
use uuid::Uuid;

/// A well-formed id that names nothing.
const MISSING: Uuid = Uuid::from_u128(0x01a2_76f3_0000_7000_8000_0000_0000_0000);
const RULES: &str = r#"{"schema_version": 1}"#;
const NEW_RULES: &str = r#"{"schema_version": 3}"#;

async fn account(pool: &PgPool, email: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO accounts (email) VALUES ($1) RETURNING id")
        .bind(email)
        .fetch_one(pool)
        .await
        .expect("account")
}

/// A season with matchdays 1 to 5, none dated, and two clubs.
async fn season(pool: &PgPool) -> Uuid {
    sqlx::raw_sql(
        "INSERT INTO competitions (name, source, source_id, licence)
         VALUES ('Serie A', 'wikidata', 'Q15804', 'CC0-1.0');
         INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
         SELECT id, '2026-27', '2026-08-23', '2027-05-30', 'wikidata', 'Q1', 'CC0-1.0'
         FROM competitions;
         INSERT INTO matchdays (season_id, number, source, licence)
         SELECT id, n, 'openfootball', 'CC0-1.0' FROM seasons, generate_series(1, 5) n;
         INSERT INTO clubs (name, source, source_id, licence)
         VALUES ('Inter', 'wikidata', 'Q631', 'CC0-1.0'), ('Milan', 'wikidata', 'Q1543', 'CC0-1.0');
         INSERT INTO season_clubs (season_id, club_id, source, licence)
         SELECT seasons.id, clubs.id, 'wikidata', 'CC0-1.0' FROM seasons, clubs;",
    )
    .execute(pool)
    .await
    .expect("season");
    sqlx::query_scalar("SELECT id FROM seasons")
        .fetch_one(pool)
        .await
        .expect("season id")
}

/// Sets when `matchday` itself starts, from now.
async fn starts_in(pool: &PgPool, matchday: i16, seconds: i32) {
    sqlx::query(
        "UPDATE matchdays SET starts_at = clock_timestamp() + make_interval(secs => $2)
         WHERE number = $1",
    )
    .bind(matchday)
    .bind(f64::from(seconds))
    .execute(pool)
    .await
    .expect("start");
}

/// Inter and Milan kick off `matchday` now.
async fn kick_off(pool: &PgPool, matchday: i16) {
    sqlx::query(
        "INSERT INTO fixtures (season_id, matchday, home_club_id, away_club_id, kicks_off_at,
                               home_revision_id, away_revision_id, source, licence)
         SELECT seasons.id, $1, home.id, away.id, clock_timestamp(), 1, 1, 'itwiki', 'CC-BY-SA-4.0'
         FROM seasons, clubs home, clubs away
         WHERE home.name = 'Inter' AND away.name = 'Milan'",
    )
    .bind(matchday)
    .execute(pool)
    .await
    .expect("kick off");
}

/// A judge that lets every lineup stand.
#[expect(clippy::unnecessary_wraps, reason = "a judge returns a result")]
fn fits(_: &str, _: &[(Uuid, Position)]) -> Result<(), ()> {
    Ok(())
}

/// A judge that must not be asked.
fn unasked(_: &str, _: &[(Uuid, Position)]) -> Result<(), ()> {
    panic!("nothing to judge")
}

/// Waits until a connection to the test database is blocked on a lock.
async fn wait_for_a_lock_waiter(pool: &PgPool) {
    while sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM pg_stat_activity
         WHERE datname = current_database() AND wait_event_type = 'Lock'",
    )
    .fetch_one(pool)
    .await
    .expect("waiters")
        == 0
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

struct Fixture {
    pool: PgPool,
    db: Db,
    mario: Uuid,
    luigi: Uuid,
    peach: Uuid,
    luigi_member: Uuid,
    peach_member: Uuid,
    league: MyLeague,
    season: LeagueSeason,
    marios: Team,
    luigis: Team,
    /// Four players Luigi's team holds, ordered by id.
    players: Vec<Uuid>,
}

/// Mario owns a league that plays a season, Peach is an admin and Luigi a plain member. Mario and
/// Luigi have teams.
async fn fixture(pool: PgPool) -> Fixture {
    let db = Db::from_pool(pool.clone());
    let mario = account(&pool, "mario@example.it").await;
    let luigi = account(&pool, "luigi@example.it").await;
    let peach = account(&pool, "peach@example.it").await;
    let league = db
        .create_league(mario, "Fantacalcio del bar", "Mario")
        .await
        .expect("league")
        .expect("account");
    let luigi_member = join(&db, mario, &league, luigi, 1).await;
    let peach_member = join(&db, mario, &league, peach, 2).await;
    db.set_role(mario, league.id, peach_member, Role::Admin)
        .await
        .expect("role")
        .expect("allowed");
    let Ok(AddedSeason::Added(season)) = db
        .add_season(mario, league.id, season(&pool).await, 1, RULES)
        .await
        .expect("add season")
    else {
        panic!("season not added");
    };
    let marios = team(&db, mario, &league, &season, "Real Mario").await;
    let luigis = team(&db, luigi, &league, &season, "Luigi United").await;
    let mut f = Fixture {
        pool,
        db,
        mario,
        luigi,
        peach,
        luigi_member,
        peach_member,
        league,
        season,
        marios,
        luigis,
        players: Vec::new(),
    };
    for name in ["Sommer", "Bastoni", "Barella", "Lautaro"] {
        let player = f.player(name).await;
        f.players.push(player);
    }
    f.players.sort_unstable();
    f
}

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

async fn team(
    db: &Db,
    account_id: Uuid,
    league: &MyLeague,
    season: &LeagueSeason,
    name: &str,
) -> Team {
    match db
        .create_team(account_id, league.id, season.id, None, name)
        .await
        .expect("create team")
    {
        Ok(CreatedTeam::Created(team)) => team,
        other => panic!("not created: {other:?}"),
    }
}

impl Fixture {
    /// A forward in Inter's squad, bought by Luigi's team.
    async fn player(&self, name: &str) -> Uuid {
        let player_id: Uuid = sqlx::query_scalar(
            "WITH player AS (
                 INSERT INTO players (name, source, source_id, licence)
                 VALUES ($1, 'wikidata', $1, 'CC0-1.0') RETURNING id
             )
             INSERT INTO squad_members (season_id, club_id, player_id, role, joined_on,
                                        revision_id, source, licence)
             SELECT $2, clubs.id, player.id, 'forward', '2026-07-01', 1, 'wikidata', 'CC0-1.0'
             FROM player, clubs WHERE clubs.name = 'Inter'
             RETURNING player_id",
        )
        .bind(name)
        .bind(self.season.season_id)
        .fetch_one(&self.pool)
        .await
        .expect("player");
        self.db
            .buy_player(
                self.mario,
                self.league.id,
                self.season.id,
                self.luigis.id,
                Purchase {
                    player_id,
                    price: 1,
                },
                |_, _, _| Ok::<_, ()>(()),
            )
            .await
            .expect("buy")
            .expect("allowed");
        player_id
    }

    /// `account_id` submits a lineup for `team` and `matchday`, judged by `check`.
    async fn submit<E>(
        &self,
        account_id: Uuid,
        team: &Team,
        matchday: i16,
        (starters, bench): (&[Uuid], &[Uuid]),
        check: impl FnOnce(&str, &[(Uuid, Position)]) -> Result<(), E>,
    ) -> Result<Submitted<E>, Refusal> {
        self.db
            .submit_lineup(
                account_id,
                self.league.id,
                self.season.id,
                team.id,
                Selection {
                    matchday,
                    starters: starters.to_vec(),
                    bench: bench.to_vec(),
                },
                check,
            )
            .await
            .expect("submit")
    }

    async fn publish(&self, matchday: i16) {
        let published = self
            .db
            .publish_rules(
                self.mario,
                self.league.id,
                self.season.id,
                matchday,
                3,
                NEW_RULES,
            )
            .await
            .expect("publish");
        assert!(
            matches!(published, Ok(Published::Published(_))),
            "{published:?}"
        );
    }

    /// What Luigi's team has for `matchday`, on its own and among the league's.
    async fn luigis_for(&self, matchday: i16) -> MatchdayLineup {
        let found = self
            .db
            .matchday_lineup(self.season.id, self.luigis.id, matchday)
            .await
            .expect("read")
            .expect("team and matchday");
        let listed = page(&self.db, self.season.id, matchday, None, 50).await;
        assert_eq!(
            listed.iter().find(|entry| entry.team_id == found.team_id),
            Some(&found)
        );
        found
    }

    /// The (matchday, version) of the lineup Luigi's team has for `matchday`.
    async fn in_play(&self, matchday: i16) -> Option<(i16, i32)> {
        self.luigis_for(matchday)
            .await
            .lineup
            .map(|JudgedLineup { lineup, .. }| (lineup.matchday, lineup.version))
    }

    async fn versions(&self) -> Vec<(i16, i32)> {
        sqlx::query_as("SELECT matchday, version FROM lineups ORDER BY matchday, version")
            .fetch_all(&self.pool)
            .await
            .expect("versions")
    }
}

async fn page(
    db: &Db,
    league_season_id: Uuid,
    matchday: i16,
    after: Option<Uuid>,
    limit: i64,
) -> Vec<MatchdayLineup> {
    db.matchday_lineups(league_season_id, matchday, after, limit)
        .await
        .expect("list")
        .expect("matchday")
}

/// A replica that has everything `pool` has now and hears of nothing later: the same database,
/// but its tables are copies.
async fn stalled_replica(pool: &PgPool) -> PgPool {
    sqlx::raw_sql(
        "CREATE SCHEMA stalled;
         CREATE TABLE stalled.league_seasons AS TABLE public.league_seasons;
         CREATE TABLE stalled.league_rules AS TABLE public.league_rules;
         CREATE TABLE stalled.matchday_starts AS TABLE public.matchday_starts;
         CREATE TABLE stalled.teams AS TABLE public.teams;
         CREATE TABLE stalled.lineups AS TABLE public.lineups;",
    )
    .execute(pool)
    .await
    .expect("schema");
    let options = (*pool.connect_options())
        .clone()
        .options([("search_path", "stalled")]);
    sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("replica")
}

fn submitted<E: std::fmt::Debug>(outcome: Result<Submitted<E>, Refusal>) -> LineupVersion {
    match outcome {
        Ok(Submitted::Submitted(lineup)) => lineup,
        other => panic!("not submitted: {other:?}"),
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_lineup_gets_a_version_unless_it_is_the_current_one(pool: PgPool) {
    let f = fixture(pool).await;
    let [a, b, c, d] = f.players[..] else {
        panic!("four players");
    };
    let first = submitted(
        f.submit(f.luigi, &f.luigis, 1, (&[b, a], &[d, c]), fits)
            .await,
    );
    assert_eq!(
        first,
        LineupVersion {
            matchday: 1,
            version: 1,
            starters: vec![a, b],
            bench: vec![d, c],
            rules_version: 1,
            late: false,
            submitted_by: f.luigi_member,
            submitted_at: first.submitted_at,
        }
    );

    // The starters have no order. New rules do not make it another lineup.
    f.publish(1).await;
    for (account_id, starters) in [(f.luigi, [a, b]), (f.peach, [b, a])] {
        assert_eq!(
            submitted(
                f.submit(account_id, &f.luigis, 1, (&starters, &[d, c]), unasked)
                    .await
            ),
            first
        );
    }
    assert_eq!(f.versions().await, [(1, 1)]);

    // The bench has one, and an older lineup sent again is a new version.
    let second = submitted(
        f.submit(f.luigi, &f.luigis, 1, (&[a, b], &[c, d]), fits)
            .await,
    );
    assert_eq!((second.version, second.rules_version), (2, 2));
    let third = submitted(
        f.submit(f.luigi, &f.luigis, 1, (&[a, b], &[d, c]), fits)
            .await,
    );
    assert_eq!((third.version, third.rules_version), (3, 2));
    // Another matchday's lineup is its own, even when it is the one that would carry over.
    let next = submitted(
        f.submit(f.luigi, &f.luigis, 2, (&[a, b], &[d, c]), fits)
            .await,
    );
    assert_eq!((next.matchday, next.version), (2, 1));
    assert_eq!(f.versions().await, [(1, 1), (1, 2), (1, 3), (2, 1)]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_lineup_is_judged_under_its_matchdays_rules_on_the_players_held(pool: PgPool) {
    let f = fixture(pool).await;
    f.publish(3).await;
    let [a, b, c, d] = f.players[..] else {
        panic!("four players");
    };
    f.db.release_player(f.mario, f.league.id, f.season.id, f.luigis.id, d, |_, _| {
        Ok::<_, ()>(0)
    })
    .await
    .expect("release")
    .expect("allowed");
    for (matchday, version, document) in [(2, 1, RULES), (3, 2, NEW_RULES)] {
        let refused = f
            .submit(f.luigi, &f.luigis, matchday, (&[a], &[b]), |rules, held| {
                let mut held = held.to_vec();
                held.sort_unstable_by_key(|(player_id, _)| *player_id);
                Err((rules.to_owned(), held))
            })
            .await;
        assert_eq!(
            refused,
            Ok(Submitted::Refused((
                document.to_owned(),
                [a, b, c]
                    .map(|player_id| (player_id, Position::Forward))
                    .to_vec()
            )))
        );
        assert_eq!(f.in_play(matchday).await, None, "a refusal writes nothing");
        assert_eq!(&*f.luigis_for(matchday).await.rules, document);
        let lineup = submitted(
            f.submit(f.luigi, &f.luigis, matchday, (&[a], &[b]), fits)
                .await,
        );
        assert_eq!(lineup.rules_version, version);
        // The next matchday starts from none again.
        sqlx::query("DELETE FROM lineups")
            .execute(&f.pool)
            .await
            .expect("clear");
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_manager_submits_for_their_team_and_the_owner_and_admins_for_any(pool: PgPool) {
    let f = fixture(pool).await;
    let outsider = account(&f.pool, "wario@example.it").await;
    let (first, last) = (f.players[0], f.players[3]);
    for (account_id, team, refusal) in [
        (f.luigi, &f.marios, Refusal::NotAllowed),
        (outsider, &f.luigis, Refusal::NotMember),
        (
            f.mario,
            &Team {
                id: MISSING,
                ..f.luigis.clone()
            },
            Refusal::NotFound,
        ),
    ] {
        assert_eq!(
            f.submit(account_id, team, 1, (&[first], &[]), unasked)
                .await,
            Err(refusal)
        );
    }
    // Wario runs a league, which gives him nothing in this one.
    let warios =
        f.db.create_league(outsider, "Lega di Wario", "Wario")
            .await
            .expect("league")
            .expect("account");
    let elsewhere =
        f.db.submit_lineup(
            outsider,
            warios.id,
            f.season.id,
            f.luigis.id,
            Selection {
                matchday: 1,
                starters: vec![first],
                bench: Vec::new(),
            },
            unasked,
        )
        .await
        .expect("submit");
    assert_eq!(elsewhere, Err(Refusal::NotFound));
    assert_eq!(
        f.submit(f.luigi, &f.luigis, 39, (&[first], &[]), unasked)
            .await,
        Ok(Submitted::NoSuchMatchday)
    );
    assert_eq!(f.versions().await, []);

    for (account_id, member_id, starter) in [
        (f.luigi, f.luigi_member, first),
        (f.mario, f.league.member_id, last),
        (f.peach, f.peach_member, first),
    ] {
        let lineup = submitted(
            f.submit(account_id, &f.luigis, 1, (&[starter], &[]), fits)
                .await,
        );
        assert_eq!((lineup.submitted_by, lineup.late), (member_id, false));
    }
    assert_eq!(f.versions().await, [(1, 1), (1, 2), (1, 3)]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn once_the_matchday_starts_only_the_owner_and_admins_submit_and_late(pool: PgPool) {
    let f = fixture(pool).await;
    let (first, last) = (f.players[0], f.players[3]);
    starts_in(&f.pool, 1, 3600).await;
    let on_time = submitted(f.submit(f.luigi, &f.luigis, 1, (&[first], &[]), fits).await);
    assert!(!on_time.late);
    // The first kick-off comes before the matchday's own start.
    kick_off(&f.pool, 1).await;
    for starter in [first, last] {
        assert_eq!(
            f.submit(f.luigi, &f.luigis, 1, (&[starter], &[]), unasked)
                .await,
            Ok(Submitted::Started)
        );
    }
    assert_eq!(
        submitted(
            f.submit(f.peach, &f.luigis, 1, (&[first], &[]), unasked)
                .await
        ),
        on_time
    );
    let late = submitted(f.submit(f.peach, &f.luigis, 1, (&[last], &[]), fits).await);
    assert_eq!(
        (late.version, late.late, late.submitted_by),
        (2, true, f.peach_member)
    );
    let own = submitted(f.submit(f.mario, &f.marios, 1, (&[last], &[]), fits).await);
    assert!(own.late, "the owner's own team gets no exemption");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_late_lineup_is_judged_on_the_players_held_at_the_start(pool: PgPool) {
    let f = fixture(pool).await;
    starts_in(&f.pool, 1, 0).await;
    let gone = f.players[0];
    let released =
        f.db.release_player(
            f.mario,
            f.league.id,
            f.season.id,
            f.luigis.id,
            gone,
            |_, _| Ok::<_, ()>(0),
        )
        .await
        .expect("release");
    assert!(matches!(released, Ok(Released::Released(_))));
    let since = f.player("Thuram").await;

    for (matchday, expected) in [
        (1, f.players.clone()),
        (2, {
            let mut now = f.players[1..].to_vec();
            now.push(since);
            now.sort_unstable();
            now
        }),
    ] {
        let mut judged = Vec::new();
        submitted(
            f.submit(f.mario, &f.luigis, matchday, (&[gone], &[]), |_, held| {
                judged = held.iter().map(|(player_id, _)| *player_id).collect();
                Ok::<_, ()>(())
            })
            .await,
        );
        judged.sort_unstable();
        assert_eq!(judged, expected, "matchday {matchday}");
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_lineup_that_waits_past_the_start_is_refused_or_late(pool: PgPool) {
    let f = fixture(pool).await;
    for (account_id, matchday) in [(f.luigi, 1), (f.mario, 2)] {
        starts_in(&f.pool, matchday, 3600).await;
        let mut pause = f.pool.begin().await.expect("begin");
        sqlx::query("SELECT FROM teams WHERE id = $1 FOR UPDATE")
            .bind(f.luigis.id)
            .execute(&mut *pause)
            .await
            .expect("hold the team");
        let submitting = {
            let (db, league_id, season_id, team_id) =
                (f.db.clone(), f.league.id, f.season.id, f.luigis.id);
            let selection = Selection {
                matchday,
                starters: vec![f.players[0]],
                bench: Vec::new(),
            };
            tokio::spawn(async move {
                db.submit_lineup(account_id, league_id, season_id, team_id, selection, fits)
                    .await
                    .expect("submit")
            })
        };
        wait_for_a_lock_waiter(&f.pool).await;
        starts_in(&f.pool, matchday, 0).await;
        let started: OffsetDateTime =
            sqlx::query_scalar("SELECT starts_at FROM matchdays WHERE number = $1")
                .bind(matchday)
                .fetch_one(&f.pool)
                .await
                .expect("start");
        pause.commit().await.expect("commit");

        let outcome = submitting.await.expect("task");
        if account_id == f.luigi {
            assert_eq!(outcome, Ok(Submitted::Started));
        } else {
            let lineup = submitted(outcome);
            assert!(lineup.late);
            assert!(lineup.submitted_at >= started);
        }
    }
    assert_eq!(f.versions().await, [(2, 1)]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn concurrent_lineups_take_consecutive_versions(pool: PgPool) {
    let f = fixture(pool).await;
    let submissions: Vec<_> = (0..8)
        .map(|n| {
            let (db, league_id, season_id, team_id) =
                (f.db.clone(), f.league.id, f.season.id, f.luigis.id);
            let account_id = [f.luigi, f.mario, f.peach][n % 3];
            // Each benches one more player than the last, so all are different.
            let selection = Selection {
                matchday: 1,
                starters: vec![f.players[0]],
                bench: vec![f.players[1]; n],
            };
            tokio::spawn(async move {
                db.submit_lineup(account_id, league_id, season_id, team_id, selection, fits)
                    .await
                    .expect("submit")
            })
        })
        .collect();
    let mut versions = Vec::new();
    for submission in submissions {
        versions.push(submitted(submission.await.expect("task")).version);
    }
    versions.sort_unstable();
    assert_eq!(versions, (1..=8).collect::<Vec<_>>());
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_frozen_team_takes_no_lineup_and_keeps_its_own(pool: PgPool) {
    let f = fixture(pool).await;
    let (first, last) = (f.players[0], f.players[3]);
    submitted(f.submit(f.luigi, &f.luigis, 1, (&[first], &[]), fits).await);
    f.db.remove_member(f.luigi, f.league.id, f.luigi_member)
        .await
        .expect("leave")
        .expect("allowed");
    for starter in [first, last] {
        assert_eq!(
            f.submit(f.mario, &f.luigis, 1, (&[starter], &[]), unasked)
                .await,
            Err(Refusal::Frozen(f.luigis.id))
        );
    }
    assert_eq!(
        f.submit(f.luigi, &f.luigis, 1, (&[last], &[]), unasked)
            .await,
        Err(Refusal::NotMember)
    );
    assert_eq!(f.in_play(1).await, Some((1, 1)));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_matchday_without_a_lineup_has_the_last_one_as_it_stood_when_it_started(pool: PgPool) {
    let f = fixture(pool).await;
    let (first, last) = (f.players[0], f.players[3]);
    assert_eq!(f.in_play(3).await, None);
    submitted(f.submit(f.luigi, &f.luigis, 1, (&[first], &[]), fits).await);
    submitted(f.submit(f.luigi, &f.luigis, 1, (&[last], &[]), fits).await);
    submitted(f.submit(f.luigi, &f.luigis, 4, (&[first], &[]), fits).await);
    assert_eq!(f.in_play(1).await, Some((1, 2)));
    assert_eq!(f.in_play(2).await, Some((1, 2)));
    assert_eq!(f.in_play(3).await, Some((1, 2)), "never a later matchday's");
    assert_eq!(f.in_play(4).await, Some((4, 1)));

    // Matchday 2 settles what it carries over; matchday 3 has not.
    for matchday in [1, 2] {
        starts_in(&f.pool, matchday, 0).await;
    }
    submitted(f.submit(f.mario, &f.luigis, 1, (&[first], &[]), fits).await);
    assert_eq!(f.in_play(1).await, Some((1, 3)));
    assert_eq!(f.in_play(2).await, Some((1, 2)));
    assert_eq!(f.in_play(3).await, Some((1, 3)));

    // One entered late for the matchday itself takes over.
    submitted(f.submit(f.mario, &f.luigis, 2, (&[first], &[]), fits).await);
    assert_eq!(f.in_play(2).await, Some((2, 1)));
    assert_eq!(f.in_play(3).await, Some((2, 1)));

    // One entered late for the matchday before counts only when it came before this one started.
    starts_in(&f.pool, 3, 0).await;
    submitted(f.submit(f.mario, &f.luigis, 2, (&[last], &[]), fits).await);
    assert_eq!(f.in_play(3).await, Some((2, 1)));

    for (league_season_id, team_id, matchday) in [
        (MISSING, f.luigis.id, 1),
        (f.season.id, MISSING, 1),
        (f.season.id, f.luigis.id, 39),
    ] {
        assert_eq!(
            f.db.matchday_lineup(league_season_id, team_id, matchday)
                .await
                .expect("read"),
            None
        );
    }
    let marios =
        f.db.matchday_lineup(f.season.id, f.marios.id, 1)
            .await
            .expect("read");
    assert_eq!(
        marios,
        Some(MatchdayLineup {
            team_id: f.marios.id,
            member_id: f.league.member_id,
            rules_version: 1,
            rules: RULES.into(),
            lineup: None,
        })
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_lineup_keeps_the_rules_it_was_judged_under_and_says_when_it_starts(pool: PgPool) {
    let f = fixture(pool).await;
    submitted(
        f.submit(f.luigi, &f.luigis, 2, (&[f.players[0]], &[]), fits)
            .await,
    );
    f.publish(1).await;
    for matchday in [2, 3] {
        let current = f.luigis_for(matchday).await;
        assert_eq!(current.member_id, f.luigi_member);
        assert_eq!((current.rules_version, &*current.rules), (2, NEW_RULES));
        let lineup = current.lineup.expect("lineup");
        assert_eq!(lineup.rules, RULES);
        assert!(!lineup.started);
    }
    // Matchday 3 starts first, with matchday 2 postponed: there it plays, on 2 it does not yet.
    starts_in(&f.pool, 2, 3600).await;
    kick_off(&f.pool, 3).await;
    for (matchday, started) in [(2, false), (3, true), (4, false)] {
        let lineup = f.luigis_for(matchday).await.lineup.expect("lineup");
        assert_eq!(lineup.started, started, "matchday {matchday}");
    }
    kick_off(&f.pool, 2).await;
    for matchday in [2, 3, 4] {
        let lineup = f.luigis_for(matchday).await.lineup.expect("lineup");
        assert!(lineup.started, "matchday {matchday}");
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_matchdays_lineups_are_paged_by_team(pool: PgPool) {
    let f = fixture(pool).await;
    let peachs = team(&f.db, f.peach, &f.league, &f.season, "Peach Park").await;
    submitted(
        f.submit(f.luigi, &f.luigis, 1, (&[f.players[0]], &[]), fits)
            .await,
    );
    submitted(f.submit(f.peach, &peachs, 2, (&[], &[]), fits).await);
    let mut teams = [
        (f.marios.id, f.league.member_id, None),
        (f.luigis.id, f.luigi_member, Some((1, 1))),
        (peachs.id, f.peach_member, Some((2, 1))),
    ];
    teams.sort_unstable();

    let mut listed = Vec::new();
    let mut after = None;
    for full in [true, true, true, false] {
        let found = page(&f.db, f.season.id, 2, after, 1).await;
        assert_eq!(found.len(), usize::from(full));
        after = found.last().map(|team| team.team_id);
        listed.extend(found);
    }
    let listed: Vec<_> = listed
        .iter()
        .map(|team| {
            let lineup = team.lineup.as_ref().map(|judged| &judged.lineup);
            (
                team.team_id,
                team.member_id,
                lineup.map(|lineup| (lineup.matchday, lineup.version)),
            )
        })
        .collect();
    assert_eq!(listed, teams);

    for (league_season_id, matchday) in [(MISSING, 1), (f.season.id, 39)] {
        assert_eq!(
            f.db.matchday_lineups(league_season_id, matchday, None, 50)
                .await
                .expect("list"),
            None
        );
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_lagging_replica_does_not_start_a_matchday_that_was_put_back(pool: PgPool) {
    let f = fixture(pool).await;
    for matchday in [1, 2] {
        submitted(
            f.submit(f.luigi, &f.luigis, matchday, (&[f.players[0]], &[]), fits)
                .await,
        );
        starts_in(&f.pool, matchday, 0).await;
    }
    let db = Db::with_replica(f.pool.clone(), stalled_replica(&f.pool).await);
    let started = async |matchday| {
        let teams = page(&db, f.season.id, matchday, None, 50).await;
        teams
            .into_iter()
            .find(|team| team.team_id == f.luigis.id)
            .and_then(|team| team.lineup)
            .map(|judged| (judged.lineup.version, judged.started))
    };
    assert_eq!(started(2).await, Some((1, true)));
    assert_eq!(started(3).await, Some((1, true)), "carried over");

    starts_in(&f.pool, 2, 3600).await;
    submitted(
        f.submit(f.luigi, &f.luigis, 2, (&[f.players[1]], &[]), fits)
            .await,
    );
    assert_eq!(f.in_play(2).await, Some((2, 2)));
    assert_eq!(
        started(2).await,
        Some((1, false)),
        "the replica's lineup, by the primary's deadline"
    );
    assert_eq!(started(3).await, Some((1, false)));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn every_version_of_a_lineup_stays_readable(pool: PgPool) {
    let f = fixture(pool).await;
    let [a, b, c, _] = f.players[..] else {
        panic!("four players");
    };
    let first = submitted(f.submit(f.luigi, &f.luigis, 2, (&[a], &[]), fits).await);
    f.publish(2).await;
    let second = submitted(f.submit(f.luigi, &f.luigis, 2, (&[b], &[]), fits).await);
    let versions = async |matchday, after, limit| {
        f.db.lineup_versions(f.season.id, f.luigis.id, matchday, after, limit)
            .await
            .expect("versions")
            .expect("team and matchday")
    };
    let judged = |lineup: &LineupVersion, rules: &str, started| JudgedLineup {
        lineup: lineup.clone(),
        rules: rules.to_owned(),
        started,
    };
    assert_eq!(
        versions(2, None, 50).await,
        LineupVersions {
            member_id: f.luigi_member,
            versions: vec![
                judged(&first, RULES, false),
                judged(&second, NEW_RULES, false)
            ],
        }
    );

    // Matchday 3 starting does not start matchday 2, whose lineup it carries over.
    kick_off(&f.pool, 3).await;
    assert!(!versions(2, None, 1).await.versions[0].started);
    assert_eq!(versions(3, None, 50).await.versions, []);

    kick_off(&f.pool, 2).await;
    let third = submitted(f.submit(f.peach, &f.luigis, 2, (&[c], &[]), fits).await);
    assert!(third.late);
    assert_eq!(
        versions(2, None, 2).await.versions,
        [
            judged(&first, RULES, true),
            judged(&second, NEW_RULES, true)
        ]
    );
    assert_eq!(
        versions(2, Some(2), 2).await.versions,
        [judged(&third, NEW_RULES, true)]
    );

    for (league_season_id, team_id, matchday) in [
        (MISSING, f.luigis.id, 2),
        (f.season.id, MISSING, 2),
        (f.season.id, f.luigis.id, 39),
    ] {
        assert_eq!(
            f.db.lineup_versions(league_season_id, team_id, matchday, None, 50)
                .await
                .expect("versions"),
            None
        );
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn lineups_outlive_the_account_that_submitted_them_and_go_with_the_league(pool: PgPool) {
    let f = fixture(pool).await;
    submitted(
        f.submit(f.luigi, &f.luigis, 1, (&[f.players[0]], &[]), fits)
            .await,
    );
    submitted(
        f.submit(f.peach, &f.luigis, 1, (&[f.players[1]], &[]), fits)
            .await,
    );
    for account_id in [f.peach, f.luigi] {
        assert!(
            f.db.delete_account(account_id, &[0; 32])
                .await
                .expect("delete account")
        );
    }
    let kept = f.luigis_for(1).await.lineup.expect("lineup").lineup;
    assert_eq!((kept.version, kept.submitted_by), (2, f.peach_member));

    assert_eq!(
        f.db.delete_league(f.mario, f.league.id)
            .await
            .expect("delete league"),
        Ok(())
    );
    assert_eq!(f.versions().await, []);
}
