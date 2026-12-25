use std::time::Duration;

use fantasma_store::{AddedSeason, Db, Joined, LeagueSeason, MyLeague, Published, Refusal};
use sqlx::PgPool;
use uuid::Uuid;

const RULES: &str = r#"{"schema_version": 1, "points": {"win": 3}}"#;
/// `RULES` as Postgres gives jsonb back: keys sorted by length, then bytes.
const RULES_STORED: &str = r#"{"points": {"win": 3}, "schema_version": 1}"#;

async fn account(pool: &PgPool, email: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO accounts (email) VALUES ($1) RETURNING id")
        .bind(email)
        .fetch_one(pool)
        .await
        .expect("account")
}

/// A season with matchday 1 long started, 2 starting in a day, 3 with no date yet, and 4 dated
/// next week but with a fixture that kicked off an hour ago.
async fn season(pool: &PgPool) -> Uuid {
    sqlx::raw_sql(
        "INSERT INTO competitions (name, source, source_id, licence)
         VALUES ('Serie A', 'wikidata', 'Q15804', 'CC0-1.0');
         INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
         SELECT id, '2026-27', '2026-08-23', '2027-05-30', 'wikidata', 'Q1', 'CC0-1.0'
         FROM competitions;
         INSERT INTO matchdays (season_id, number, starts_at, source, licence)
         SELECT id, n, starts_at, 'openfootball', 'CC0-1.0'
         FROM seasons, (VALUES (1, now() - interval '30 days'), (2, now() + interval '1 day'),
                               (3, NULL::timestamptz), (4, now() + interval '7 days'))
                       AS m (n, starts_at);
         INSERT INTO clubs (name, source, source_id, licence)
         VALUES ('Inter', 'wikidata', 'Q631', 'CC0-1.0'), ('Milan', 'wikidata', 'Q1543', 'CC0-1.0');
         INSERT INTO season_clubs (season_id, club_id, source, licence)
         SELECT seasons.id, clubs.id, 'wikidata', 'CC0-1.0' FROM seasons, clubs;
         INSERT INTO fixtures (season_id, matchday, home_club_id, away_club_id, kicks_off_at,
                               home_revision_id, away_revision_id, source, licence)
         SELECT seasons.id, 4, home.id, away.id, now() - interval '1 hour', 1, 1, 'itwiki',
                'CC-BY-SA-4.0'
         FROM seasons, clubs home, clubs away
         WHERE home.name = 'Inter' AND away.name = 'Milan';",
    )
    .execute(pool)
    .await
    .expect("season");
    sqlx::query_scalar("SELECT id FROM seasons")
        .fetch_one(pool)
        .await
        .expect("season id")
}

struct Fixture {
    db: Db,
    mario: Uuid,
    league: MyLeague,
    season: LeagueSeason,
}

async fn fixture(pool: &PgPool) -> Fixture {
    let db = Db::from_pool(pool.clone());
    let mario = account(pool, "mario@example.it").await;
    let league = db
        .create_league(mario, "Fantacalcio del bar", "Mario")
        .await
        .expect("league")
        .expect("account");
    let season_id = season(pool).await;
    let Ok(AddedSeason::Added(season)) = db
        .add_season(mario, league.id, season_id, 1, RULES)
        .await
        .expect("add season")
    else {
        panic!("season not added");
    };
    Fixture {
        db,
        mario,
        league,
        season,
    }
}

impl Fixture {
    async fn publish(&self, account_id: Uuid, matchday: i16) -> Result<Published, Refusal> {
        self.db
            .publish_rules(
                account_id,
                self.league.id,
                self.season.id,
                matchday,
                1,
                RULES,
            )
            .await
            .expect("publish")
    }

    async fn version_for(&self, matchday: i16) -> Option<i32> {
        self.db
            .rules_for_matchday(self.season.id, matchday)
            .await
            .expect("rules")
            .map(|rules| rules.version)
    }
}

fn published(outcome: Result<Published, Refusal>) -> i32 {
    match outcome {
        Ok(Published::Published(rules)) => rules.version,
        other => panic!("not published: {other:?}"),
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn versions_apply_from_their_matchday_on(pool: PgPool) {
    let f = fixture(&pool).await;
    sqlx::query("DELETE FROM fixtures")
        .execute(&pool)
        .await
        .expect("no early kick-off");
    let first = f.publish(f.mario, 2).await.expect("allowed");
    let Published::Published(first) = first else {
        panic!("not published");
    };
    assert_eq!(first.version, 2);
    assert_eq!(first.effective_from_matchday, 2);
    assert_eq!(first.created_by, f.league.member_id);
    let document: serde_json::Value = serde_json::from_str(&first.document).expect("json");
    assert_eq!(document["points"]["win"], 3);

    assert_eq!(published(f.publish(f.mario, 3).await), 3);
    assert_eq!(f.version_for(1).await, Some(1));
    assert_eq!(f.version_for(2).await, Some(2));
    assert_eq!(f.version_for(3).await, Some(3));
    assert_eq!(f.version_for(38).await, Some(3));

    // A newer version for an earlier matchday takes over from there, for later matchdays too.
    assert_eq!(published(f.publish(f.mario, 2).await), 4);
    assert_eq!(f.version_for(2).await, Some(4));
    assert_eq!(f.version_for(3).await, Some(4));
    let newest = f.db.newest_rules(f.season.id).await.expect("newest");
    assert_eq!(newest.map(|rules| rules.version), Some(4));

    let versions =
        f.db.rules_versions(f.season.id, None, 2)
            .await
            .expect("versions");
    assert_eq!(
        versions
            .iter()
            .map(|rules| rules.version)
            .collect::<Vec<_>>(),
        [1, 2]
    );
    let rest =
        f.db.rules_versions(f.season.id, Some(2), 3)
            .await
            .expect("rest");
    assert_eq!(
        rest.iter().map(|rules| rules.version).collect::<Vec<_>>(),
        [3, 4]
    );
    assert_eq!(
        f.db.rules_version(f.season.id, 2).await.expect("read"),
        Some(first)
    );
    assert_eq!(
        f.db.rules_version(f.season.id, 9).await.expect("read"),
        None
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn rules_never_change_a_started_matchday(pool: PgPool) {
    let f = fixture(&pool).await;
    assert_eq!(f.publish(f.mario, 1).await, Ok(Published::Started));
    assert_eq!(
        f.publish(f.mario, 4).await,
        Ok(Published::Started),
        "a fixture kicked off before the matchday's own date"
    );
    assert_eq!(f.publish(f.mario, 39).await, Ok(Published::NoSuchMatchday));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn only_the_owner_and_admins_publish(pool: PgPool) {
    let f = fixture(&pool).await;
    let luigi = account(&pool, "luigi@example.it").await;
    let peach = account(&pool, "peach@example.it").await;
    f.db.create_invite(
        f.mario,
        f.league.id,
        &[1; 32],
        Duration::from_hours(1),
        None,
    )
    .await
    .expect("invite")
    .expect("allowed");
    let Joined::Joined(_) =
        f.db.accept_invite(&[1; 32], luigi, "Luigi")
            .await
            .expect("join")
    else {
        panic!("not joined");
    };
    assert_eq!(f.publish(luigi, 2).await, Err(Refusal::NotAllowed));
    assert_eq!(f.publish(peach, 2).await, Err(Refusal::NotMember));

    let other =
        f.db.create_league(peach, "Lega di Peach", "Peach")
            .await
            .expect("league")
            .expect("account");
    assert_eq!(
        f.db.publish_rules(peach, other.id, f.season.id, 2, 1, RULES)
            .await
            .expect("publish"),
        Err(Refusal::NotFound),
        "a league season of another league"
    );
    assert_eq!(
        f.db.league_season(other.id, f.season.id)
            .await
            .expect("read"),
        None
    );
    assert_eq!(
        f.db.league_season(f.league.id, f.season.id)
            .await
            .expect("read"),
        Some(f.season.clone())
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_version_never_reaches_a_later_matchday_that_started(pool: PgPool) {
    let f = fixture(&pool).await;
    // Matchday 3 is undated (a postponed round), and matchday 4 has kicked off: rules from 3 on
    // would reach 4 too.
    assert_eq!(f.publish(f.mario, 3).await, Ok(Published::Started));
    assert_eq!(f.publish(f.mario, 2).await, Ok(Published::Started));
    sqlx::query("DELETE FROM fixtures")
        .execute(&pool)
        .await
        .expect("reschedule");
    assert_eq!(published(f.publish(f.mario, 3).await), 2);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn rules_that_wait_past_the_start_are_refused(pool: PgPool) {
    let f = fixture(&pool).await;
    sqlx::query("DELETE FROM fixtures")
        .execute(&pool)
        .await
        .expect("no early kick-off");
    let mut pause = pool.begin().await.expect("begin");
    sqlx::query("SELECT FROM league_seasons WHERE id = $1 FOR UPDATE")
        .bind(f.season.id)
        .execute(&mut *pause)
        .await
        .expect("hold the league season");
    let publishing = {
        let (db, mario, league_id, season_id) = (f.db.clone(), f.mario, f.league.id, f.season.id);
        tokio::spawn(async move {
            db.publish_rules(mario, league_id, season_id, 2, 1, RULES)
                .await
                .expect("publish")
        })
    };
    while sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM pg_stat_activity
         WHERE datname = current_database() AND wait_event_type = 'Lock'",
    )
    .fetch_one(&pool)
    .await
    .expect("waiters")
        == 0
    {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    sqlx::query("UPDATE matchdays SET starts_at = clock_timestamp() WHERE number = 2")
        .execute(&pool)
        .await
        .expect("start");
    pause.commit().await.expect("commit");
    assert_eq!(publishing.await.expect("task"), Ok(Published::Started));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_league_season_starts_with_its_rules_from_the_first_matchday(pool: PgPool) {
    let f = fixture(&pool).await;
    let first =
        f.db.rules_for_matchday(f.season.id, 1)
            .await
            .expect("rules")
            .expect("initial rules");
    assert_eq!(first.version, 1);
    assert_eq!(
        first.effective_from_matchday, 1,
        "even though matchday 1 has started"
    );
    assert_eq!(first.created_by, f.league.member_id);
    assert_eq!(first.document, RULES_STORED);
    assert_eq!(f.version_for(38).await, Some(1));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn newest_rules_read_the_replica_and_the_primary_only_when_it_lags(pool: PgPool) {
    let f = fixture(&pool).await;
    sqlx::raw_sql(
        "CREATE SCHEMA stalled;
         CREATE TABLE stalled.league_rules (LIKE public.league_rules);",
    )
    .execute(&pool)
    .await
    .expect("schema");
    let options = (*pool.connect_options())
        .clone()
        .options([("search_path", "stalled")]);
    let replica = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("replica");
    let db = Db::with_replica(pool.clone(), replica.clone());

    let lagging = db
        .newest_rules(f.season.id)
        .await
        .expect("rules")
        .expect("the primary's rules");
    assert_eq!(lagging.version, 1);

    sqlx::query(
        "INSERT INTO league_rules
             (league_season_id, version, effective_from_matchday, schema_version, document, created_by,
              created_at)
         VALUES ($1, 7, 1, 1, '{}', $2, now())",
    )
    .bind(f.season.id)
    .bind(f.league.member_id)
    .execute(&replica)
    .await
    .expect("replica row");
    let caught_up = db
        .newest_rules(f.season.id)
        .await
        .expect("rules")
        .expect("the replica's rules");
    assert_eq!(
        caught_up.version, 7,
        "read from the replica once it has rules"
    );
}
