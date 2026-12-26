use std::convert::Infallible;

use fantasma_store::{
    AddedSeason, CreatedPublisher, Db, Fantavoti, FantavotiSet, Followed, LeagueFantavoti,
    PublishedFantavoti, Publisher,
};
use sqlx::PgPool;
use uuid::Uuid;

const FORMULA: &str = "vote + 3 * goals";

struct Fixture {
    db: Db,
    mario: Uuid,
    league_id: Uuid,
    league_season_id: Uuid,
    season_id: Uuid,
    player_id: Uuid,
}

/// Mario runs a league whose season plays with [`FORMULA`] and whose matchday 1 has started.
async fn fixture(pool: &PgPool) -> Fixture {
    let db = Db::from_pool(pool.clone());
    let mario =
        sqlx::query_scalar("INSERT INTO accounts (email) VALUES ('mario@example.it') RETURNING id")
            .fetch_one(pool)
            .await
            .expect("account");
    sqlx::raw_sql(
        "INSERT INTO competitions (name, source, source_id, licence)
         VALUES ('Serie A', 'wikidata', 'Q15804', 'CC0-1.0');
         INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
         SELECT id, '2026-27', '2026-08-23', '2027-05-30', 'wikidata', 'Q1', 'CC0-1.0'
         FROM competitions;
         INSERT INTO matchdays (season_id, number, starts_at, source, licence)
         SELECT id, 1, now(), 'openfootball', 'CC0-1.0' FROM seasons;
         INSERT INTO clubs (name, source, source_id, licence)
         VALUES ('Inter', 'wikidata', 'Q631', 'CC0-1.0');
         INSERT INTO season_clubs (season_id, club_id, source, licence)
         SELECT seasons.id, clubs.id, 'wikidata', 'CC0-1.0' FROM seasons, clubs;
         INSERT INTO players (name, source, source_id, licence)
         VALUES ('Lautaro', 'wikidata', 'P1', 'CC0-1.0');
         INSERT INTO squad_members (season_id, club_id, player_id, role, revision_id, source,
                                    licence)
         SELECT seasons.id, clubs.id, players.id, 'forward', 1, 'wikidata', 'CC0-1.0'
         FROM seasons, clubs, players;",
    )
    .execute(pool)
    .await
    .expect("season");
    let (season_id, player_id) =
        sqlx::query_as("SELECT seasons.id, players.id FROM seasons, players")
            .fetch_one(pool)
            .await
            .expect("ids");
    let league = db
        .create_league(mario, "Fantacalcio del bar", "Mario")
        .await
        .expect("league")
        .expect("account");
    let rules = format!(r#"{{"fantavoto": "{FORMULA}"}}"#);
    let Ok(AddedSeason::Added(season)) = db
        .add_season(mario, league.id, season_id, 1, &rules)
        .await
        .expect("add season")
    else {
        panic!("season not added");
    };
    Fixture {
        db,
        mario,
        league_id: league.id,
        league_season_id: season.id,
        season_id,
        player_id,
    }
}

impl Fixture {
    async fn publisher(&self, name: &str) -> Publisher {
        match self
            .db
            .create_publisher(self.mario, name)
            .await
            .expect("publisher")
        {
            CreatedPublisher::Created(publisher) => publisher,
            other => panic!("not created: {other:?}"),
        }
    }

    async fn follow(&self, publisher: &Publisher) {
        let followed = self
            .db
            .follow_publisher(
                self.mario,
                self.league_id,
                self.league_season_id,
                publisher.id,
            )
            .await
            .expect("follow");
        assert!(
            matches!(followed, Ok(Followed::Following(_))),
            "{followed:?}"
        );
    }

    async fn publish(&self, publisher: &Publisher, hundredths: i32) -> FantavotiSet {
        let fantavoti = Fantavoti {
            season_id: self.season_id,
            matchday: 1,
            formula: FORMULA.into(),
            r#final: true,
            by_player: [(self.player_id, hundredths)].into(),
        };
        match self
            .db
            .publish_fantavoti(self.mario, publisher.id, fantavoti, |_| {
                Ok::<_, Infallible>(())
            })
            .await
            .expect("publish")
        {
            PublishedFantavoti::Published(set) => set,
            other => panic!("not published: {other:?}"),
        }
    }
}

/// A database whose replica has the sets there are now and hears of nothing later. Any other table
/// is missing there, so asking the replica for one fails.
async fn with_stalled_replica(pool: &PgPool) -> Db {
    sqlx::raw_sql(
        "CREATE SCHEMA stalled;
         CREATE TABLE stalled.fantavoto_formulas AS TABLE public.fantavoto_formulas;
         CREATE TABLE stalled.fantavoti_sets AS TABLE public.fantavoti_sets;",
    )
    .execute(pool)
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
    Db::with_replica(pool.clone(), replica)
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_correction_and_a_switch_reach_the_league_before_the_replica(pool: PgPool) {
    let f = fixture(&pool).await;
    let bar = f.publisher("Voti del bar").await;
    let other = f.publisher("Voti di riserva").await;
    f.follow(&bar).await;
    let first = f.publish(&bar, 600).await;
    let others = f.publish(&other, 700).await;
    let db = with_stalled_replica(&pool).await;
    let played = async || {
        db.league_fantavoti(f.league_id, f.league_season_id, 1)
            .await
            .expect("fantavoti")
    };
    assert_eq!(played().await, LeagueFantavoti::Set(first));

    let correction = f.publish(&bar, 650).await;
    assert_eq!(played().await, LeagueFantavoti::Set(correction));

    f.follow(&other).await;
    assert_eq!(played().await, LeagueFantavoti::Set(others));
}
