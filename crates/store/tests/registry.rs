use std::fmt::Debug;

use fantasma_store::{Licence, Position, Source};
use sqlx::PgPool;
use sqlx::error::DatabaseError;
use uuid::Uuid;

const NOT_NULL_VIOLATION: &str = "23502";
const FOREIGN_KEY_VIOLATION: &str = "23503";
const UNIQUE_VIOLATION: &str = "23505";
const INVALID_TEXT_REPRESENTATION: &str = "22P02";

fn sqlstate<T: Debug>(result: Result<T, sqlx::Error>) -> String {
    result
        .expect_err("the database rejects the row")
        .as_database_error()
        .and_then(DatabaseError::code)
        .expect("an SQLSTATE")
        .into_owned()
}

async fn club(pool: &PgPool, source: Source, source_id: &str) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO clubs (name, source, source_id, licence) VALUES ('Inter', $1, $2, $3) \
         RETURNING id",
    )
    .bind(source)
    .bind(source_id)
    .bind(source.licence())
    .fetch_one(pool)
    .await
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn registry_enums_round_trip_through_postgres(pool: PgPool) {
    let sources: Vec<Source> =
        sqlx::query_scalar("SELECT unnest(enum_range(NULL::registry_source))")
            .fetch_all(&pool)
            .await
            .expect("sources");
    assert_eq!(
        sources,
        [Source::Wikidata, Source::Openfootball, Source::Itwiki]
    );
    let licences: Vec<Licence> =
        sqlx::query_scalar("SELECT unnest(enum_range(NULL::open_licence))")
            .fetch_all(&pool)
            .await
            .expect("licences");
    assert_eq!(licences, [Licence::Cc0, Licence::CcBySa4]);
    let positions: Vec<Position> =
        sqlx::query_scalar("SELECT unnest(enum_range(NULL::player_position))")
            .fetch_all(&pool)
            .await
            .expect("positions");
    assert_eq!(
        positions,
        [
            Position::Goalkeeper,
            Position::Defender,
            Position::Midfielder,
            Position::Forward
        ]
    );

    for source in sources {
        for position in &positions {
            let stored: (Source, Licence, Position) = sqlx::query_as(
                "INSERT INTO players (name, position, source, source_id, licence) \
                 VALUES ('Lautaro Martínez', $1, $2, $3, $4) RETURNING source, licence, position",
            )
            .bind(position)
            .bind(source)
            .bind(format!("{position:?}"))
            .bind(source.licence())
            .fetch_one(&pool)
            .await
            .expect("insert");
            assert_eq!(stored, (source, source.licence(), *position));
        }
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_row_needs_a_registry_source_and_an_open_licence(pool: PgPool) {
    let insert = |source: Option<&'static str>, licence: Option<&'static str>| {
        sqlx::query(
            "INSERT INTO clubs (name, source, source_id, licence) \
             VALUES ('Inter', $1::registry_source, 'Q631', $2::open_licence)",
        )
        .bind(source)
        .bind(licence)
        .execute(&pool)
    };

    for (source, licence, rejection) in [
        (None, Some("CC0-1.0"), NOT_NULL_VIOLATION),
        (Some("wikidata"), None, NOT_NULL_VIOLATION),
        (
            Some("itwiki"),
            Some("CC-BY-NC-SA-4.0"),
            INVALID_TEXT_REPRESENTATION,
        ),
        (
            Some("sportmonks"),
            Some("CC0-1.0"),
            INVALID_TEXT_REPRESENTATION,
        ),
    ] {
        assert_eq!(
            sqlstate(insert(source, licence).await),
            rejection,
            "{source:?} under {licence:?}"
        );
    }
    insert(Some("wikidata"), Some("CC0-1.0"))
        .await
        .expect("an open source under an open licence");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_source_id_names_one_row_per_source(pool: PgPool) {
    club(&pool, Source::Wikidata, "Q631").await.expect("insert");
    assert_eq!(
        sqlstate(club(&pool, Source::Wikidata, "Q631").await),
        UNIQUE_VIOLATION
    );
    club(&pool, Source::Openfootball, "Q631")
        .await
        .expect("another source may use the same key");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_squad_member_plays_for_a_club_entered_in_that_season(pool: PgPool) {
    let source = Source::Wikidata;
    let licence = source.licence();
    let serie_a: Uuid = sqlx::query_scalar(
        "INSERT INTO competitions (name, source, source_id, licence) \
         VALUES ('Serie A', $1, 'Q15804', $2) RETURNING id",
    )
    .bind(source)
    .bind(licence)
    .fetch_one(&pool)
    .await
    .expect("competition");
    let season: Uuid = sqlx::query_scalar(
        "INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence) \
         VALUES ($1, '2026-27', '2026-08-23', '2027-05-30', $2, 'Q130000000', $3) RETURNING id",
    )
    .bind(serie_a)
    .bind(source)
    .bind(licence)
    .fetch_one(&pool)
    .await
    .expect("season");
    let inter = club(&pool, source, "Q631").await.expect("club");
    let juventus = club(&pool, source, "Q1422").await.expect("club");
    sqlx::query(
        "INSERT INTO season_clubs (season_id, club_id, source, licence) VALUES ($1, $2, $3, $4)",
    )
    .bind(season)
    .bind(inter)
    .bind(source)
    .bind(licence)
    .execute(&pool)
    .await
    .expect("season club");
    let player: Uuid = sqlx::query_scalar(
        "INSERT INTO players (name, source, source_id, licence) \
         VALUES ('Lautaro Martínez', $1, 'Q20010812', $2) RETURNING id",
    )
    .bind(source)
    .bind(licence)
    .fetch_one(&pool)
    .await
    .expect("player");

    let join = |club: Uuid| {
        sqlx::query(
            "INSERT INTO squad_members (season_id, club_id, player_id, role, shirt_number, \
                                        revision_id, source, licence) \
             VALUES ($1, $2, $3, 'forward', 10, 153816895, $4, $5)",
        )
        .bind(season)
        .bind(club)
        .bind(player)
        .bind(source)
        .bind(licence)
        .execute(&pool)
    };
    join(inter).await.expect("a club in the season");
    assert_eq!(sqlstate(join(juventus).await), FOREIGN_KEY_VIOLATION);
}
