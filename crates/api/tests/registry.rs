mod common;

use std::collections::BTreeSet;

use axum::body::Body;
use axum::http::{HeaderValue, Request, StatusCode, header};
use axum::response::Response;
use common::{App, Outbox, assert_problem, json, text};
use fantasma_api::Keys;
use fantasma_store::{
    Club, Competition, Db, Member, Player, PlayerKey, Position, Season, SeasonImport, Source,
    Squad, SquadImport,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use time::{Date, Month};
use uuid::Uuid;

const CACHE_CONTROL: &str = "public, max-age=60, stale-while-revalidate=300";
/// A well-formed id that names nothing.
const MISSING: &str = "01a276f3-0000-7000-8000-000000000000";

fn inter() -> Club {
    Club {
        source_id: "Q631".into(),
        name: "Inter".into(),
    }
}

fn milan() -> Club {
    Club {
        source_id: "Q1543".into(),
        name: "Milan".into(),
    }
}

fn juventus() -> Club {
    Club {
        source_id: "Q1422".into(),
        name: "Juventus".into(),
    }
}

fn lautaro(name: &str) -> Player {
    Player {
        source_id: "Q28034977".into(),
        name: name.into(),
        date_of_birth: Some(Date::from_calendar_date(1997, Month::August, 22).expect("date")),
        position: Some(Position::Forward),
    }
}

fn unknown(n: usize) -> Player {
    Player {
        source_id: format!("Q9{n:04}"),
        name: format!("Player {n}"),
        date_of_birth: None,
        position: None,
    }
}

/// The Serie A season starting in August of `year`.
fn serie_a(year: i32, clubs: Vec<Club>, players: Vec<Player>) -> SeasonImport {
    SeasonImport {
        source: Source::Wikidata,
        competition: Competition {
            source_id: "Q15804".into(),
            name: "Serie A".into(),
        },
        season: Season {
            source_id: format!("Q{year}"),
            name: format!("{year}-{:02}", (year + 1) % 100),
            starts_on: Date::from_calendar_date(year, Month::August, 23).expect("date"),
            ends_on: Date::from_calendar_date(year + 1, Month::May, 24).expect("date"),
        },
        clubs,
        players,
    }
}

async fn import(db: &Db, season: &SeasonImport) {
    db.save_season(season).await.expect("import");
}

fn wikidata(source_id: &str) -> Value {
    json!({ "source": "wikidata", "source_id": source_id, "licence": "CC0-1.0" })
}

async fn ok(response: Response) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], CACHE_CONTROL);
    json(response).await
}

async fn get(app: &App, uri: &str) -> Value {
    ok(app.get(uri, None).await).await
}

fn etag(response: &Response) -> HeaderValue {
    response.headers()[header::ETAG].clone()
}

async fn revalidate(app: &App, uri: &str, etag: &HeaderValue) -> Response {
    app.send(
        Request::get(uri)
            .header(header::IF_NONE_MATCH, etag)
            .body(Body::empty())
            .expect("request"),
    )
    .await
}

/// The id of the season named `name`, as `/v1/seasons` lists it.
async fn season_id(app: &App, name: &str) -> String {
    get(app, "/v1/seasons").await["seasons"]
        .as_array()
        .expect("seasons")
        .iter()
        .find(|season| season["name"] == name)
        .and_then(|season| season["id"].as_str())
        .expect("the season is listed")
        .to_owned()
}

/// Every player, walking `next` from `uri`, and the size of each page.
async fn walk(app: &App, uri: &str) -> (Vec<Value>, Vec<usize>) {
    let (mut players, mut sizes) = (Vec::new(), Vec::new());
    let mut next = Some(uri.to_owned());
    while let Some(uri) = next {
        let page = get(app, &uri).await;
        let items = page["players"].as_array().expect("players").clone();
        sizes.push(items.len());
        players.extend(items);
        next = page["next"].as_str().map(str::to_owned);
    }
    (players, sizes)
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn seasons_come_latest_first_with_their_competition(pool: PgPool) {
    let app = App::new(pool).await;
    import(&app.db, &serie_a(2025, vec![inter(), milan()], vec![])).await;
    import(&app.db, &serie_a(2026, vec![inter(), juventus()], vec![])).await;

    let body = get(&app, "/v1/seasons").await;
    let seasons = body["seasons"].as_array().expect("seasons");
    assert_eq!(seasons.len(), 2);
    let competition = &seasons[0]["competition"];
    assert_eq!(
        seasons[0],
        json!({
            "id": seasons[0]["id"],
            "name": "2026-27",
            "starts_on": "2026-08-23",
            "ends_on": "2027-05-24",
            "competition": {
                "id": competition["id"],
                "name": "Serie A",
                "attribution": wikidata("Q15804"),
            },
            "attribution": wikidata("Q2026"),
        })
    );
    assert_eq!(seasons[1]["name"], "2025-26");
    assert_eq!(seasons[1]["attribution"], wikidata("Q2025"));
    assert_eq!(seasons[1]["competition"], *competition);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_season_lists_the_clubs_entered_in_it_by_name(pool: PgPool) {
    let app = App::new(pool).await;
    import(&app.db, &serie_a(2025, vec![milan(), inter()], vec![])).await;
    import(&app.db, &serie_a(2026, vec![juventus(), inter()], vec![])).await;

    for (season, expected) in [
        ("2025-26", [inter(), milan()]),
        ("2026-27", [inter(), juventus()]),
    ] {
        let id = season_id(&app, season).await;
        let body = get(&app, &format!("/v1/seasons/{id}/clubs")).await;
        let clubs = body["clubs"].as_array().expect("clubs");
        assert_eq!(clubs.len(), expected.len(), "{season}");
        for (club, expected) in clubs.iter().zip(&expected) {
            assert_eq!(
                *club,
                json!({
                    "id": club["id"],
                    "name": expected.name,
                    "attribution": wikidata(&expected.source_id),
                })
            );
            let id = club["id"].as_str().expect("id");
            assert_eq!(get(&app, &format!("/v1/clubs/{id}")).await, *club);
        }
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn matchdays_are_listed_in_order_once_a_calendar_has_them(pool: PgPool) {
    let app = App::new(pool.clone()).await;
    import(&app.db, &serie_a(2025, vec![inter()], vec![])).await;
    import(&app.db, &serie_a(2026, vec![inter()], vec![])).await;
    let (earlier, later) = (
        season_id(&app, "2025-26").await,
        season_id(&app, "2026-27").await,
    );
    sqlx::query(
        "INSERT INTO matchdays (season_id, number, starts_at, ends_at, source, licence)
         VALUES ($1::uuid, 2, '2026-08-29 16:30Z', '2026-08-31 18:45Z', 'openfootball', 'CC0-1.0'),
                ($1::uuid, 1, NULL, NULL, 'openfootball', 'CC0-1.0')",
    )
    .bind(&later)
    .execute(&pool)
    .await
    .expect("matchdays");

    let body = get(&app, &format!("/v1/seasons/{later}/matchdays")).await;
    let matchdays = body["matchdays"].as_array().expect("matchdays");
    let attribution = json!({ "source": "openfootball", "licence": "CC0-1.0" });
    assert_eq!(
        *matchdays,
        [
            json!({
                "id": matchdays[0]["id"],
                "number": 1,
                "starts_at": null,
                "ends_at": null,
                "attribution": attribution,
            }),
            json!({
                "id": matchdays[1]["id"],
                "number": 2,
                "starts_at": "2026-08-29T16:30:00Z",
                "ends_at": "2026-08-31T18:45:00Z",
                "attribution": attribution,
            }),
        ]
    );
    assert_eq!(
        get(&app, &format!("/v1/seasons/{earlier}/matchdays")).await,
        json!({ "matchdays": [] })
    );
}

/// `player` in a squad, as `role` with `shirt_number`.
fn member(player: &Player, role: Position, shirt_number: Option<i16>) -> Member {
    Member {
        player: PlayerKey {
            source: Source::Wikidata,
            source_id: player.source_id.clone(),
        },
        role,
        shirt_number,
    }
}

/// Imports the squads the clubs' pages list on `day` of September 2026, by club id.
async fn import_squads(db: &Db, season: &str, day: u8, squads: Vec<(&str, i64, Vec<Member>)>) {
    let on = Date::from_calendar_date(2026, Month::September, day).expect("date");
    db.save_squads(&SquadImport {
        source: Source::Itwiki,
        season_id: Uuid::parse_str(season).expect("season"),
        seen_on: on,
        players: vec![],
        squads: squads
            .into_iter()
            .map(|(club_id, revision_id, members)| Squad {
                club_id: Uuid::parse_str(club_id).expect("club"),
                revision_id,
                revised_on: on,
                members,
            })
            .collect(),
    })
    .await
    .expect("squads");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_season_lists_its_players_by_name_with_club_role_and_both_sources(pool: PgPool) {
    let app = App::new(pool).await;
    let (lautaro, bastoni) = (lautaro("Lautaro Martínez"), unknown(1));
    let bastoni = Player {
        name: "Alessandro Bastoni".into(),
        position: Some(Position::Midfielder),
        ..bastoni
    };
    let players = vec![lautaro.clone(), bastoni.clone(), unknown(2)];
    import(&app.db, &serie_a(2025, vec![inter()], vec![])).await;
    import(&app.db, &serie_a(2026, vec![inter()], players)).await;
    let season = season_id(&app, "2026-27").await;
    let uri = format!("/v1/seasons/{season}/players");
    assert_eq!(get(&app, &uri).await, json!({ "players": [] }));

    let clubs = get(&app, &format!("/v1/seasons/{season}/clubs")).await;
    let inter = clubs["clubs"][0]["id"].as_str().expect("id");
    let squad = vec![
        member(&lautaro, Position::Forward, Some(10)),
        member(&bastoni, Position::Defender, None),
    ];
    import_squads(&app.db, &season, 1, vec![(inter, 146_000_001, squad)]).await;

    let body = get(&app, &uri).await;
    let players = body["players"].as_array().expect("players");
    let squad_attribution =
        json!({ "source": "itwiki", "revision_id": 146_000_001, "licence": "CC-BY-SA-4.0" });
    assert_eq!(
        *players,
        [
            json!({
                "id": players[0]["id"],
                "name": "Alessandro Bastoni",
                "date_of_birth": null,
                "club_id": inter,
                "role": "defender",
                "shirt_number": null,
                "left_on": null,
                "attribution": wikidata("Q90001"),
                "squad_attribution": squad_attribution,
            }),
            json!({
                "id": players[1]["id"],
                "name": "Lautaro Martínez",
                "date_of_birth": "1997-08-22",
                "club_id": inter,
                "role": "forward",
                "shirt_number": 10,
                "left_on": null,
                "attribution": wikidata("Q28034977"),
                "squad_attribution": squad_attribution,
            }),
        ]
    );
    for player in players {
        let id = player["id"].as_str().expect("id");
        let alone = get(&app, &format!("/v1/players/{id}")).await;
        assert_eq!(alone["name"], player["name"]);
    }
    let earlier = season_id(&app, "2025-26").await;
    assert_eq!(
        get(&app, &format!("/v1/seasons/{earlier}/players")).await,
        json!({ "players": [] })
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_player_who_moves_is_listed_once_at_the_current_club(pool: PgPool) {
    let app = App::new(pool).await;
    let moved = unknown(1);
    import(
        &app.db,
        &serie_a(2026, vec![inter(), milan()], vec![moved.clone()]),
    )
    .await;
    let season = season_id(&app, "2026-27").await;
    let clubs = get(&app, &format!("/v1/seasons/{season}/clubs")).await;
    let [inter, milan] = [0, 1].map(|n| clubs["clubs"][n]["id"].as_str().expect("id"));
    let as_defender = || vec![member(&moved, Position::Defender, Some(5))];
    let as_midfielder = || vec![member(&moved, Position::Midfielder, Some(8))];

    for (day, squads, expected, step) in [
        (
            1,
            vec![(inter, 1, as_defender())],
            json!([inter, "defender", 5, null, 1]),
            "at Inter",
        ),
        (
            2,
            vec![(milan, 2, as_midfielder())],
            json!([milan, "midfielder", 8, null, 2]),
            "Milan lists him before Inter's page drops him",
        ),
        (
            3,
            vec![(inter, 3, vec![])],
            json!([milan, "midfielder", 8, null, 2]),
            "Inter dropped him",
        ),
        (
            4,
            vec![(milan, 4, vec![])],
            json!([milan, "midfielder", 8, "2026-09-04", 2]),
            "he left the league from Milan",
        ),
        (
            5,
            vec![(inter, 5, as_defender())],
            json!([inter, "defender", 5, null, 5]),
            "back at Inter",
        ),
        (
            6,
            vec![(inter, 6, vec![])],
            json!([inter, "defender", 5, "2026-09-06", 5]),
            "he left the league from Inter, which he had joined first",
        ),
    ] {
        import_squads(&app.db, &season, day, squads).await;
        let body = get(&app, &format!("/v1/seasons/{season}/players")).await;
        let players = body["players"].as_array().expect("players");
        assert_eq!(players.len(), 1, "{step}");
        let player = &players[0];
        assert_eq!(
            json!([
                player["club_id"],
                player["role"],
                player["shirt_number"],
                player["left_on"],
                player["squad_attribution"]["revision_id"],
            ]),
            expected,
            "{step}"
        );
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_player_carries_what_the_source_says_and_its_attribution(pool: PgPool) {
    let app = App::new(pool).await;
    import(
        &app.db,
        &serie_a(
            2026,
            vec![inter()],
            vec![lautaro("Lautaro Martínez"), unknown(1)],
        ),
    )
    .await;

    let page = get(&app, "/v1/players").await;
    assert_eq!(page["next"], Value::Null);
    let players = page["players"].as_array().expect("players");
    assert_eq!(players.len(), 2);
    for player in players {
        let id = player["id"].as_str().expect("id");
        assert_eq!(get(&app, &format!("/v1/players/{id}")).await, *player);
    }
    let lautaro = players
        .iter()
        .find(|player| player["attribution"]["source_id"] == "Q28034977")
        .expect("Lautaro is listed");
    assert_eq!(
        *lautaro,
        json!({
            "id": lautaro["id"],
            "name": "Lautaro Martínez",
            "date_of_birth": "1997-08-22",
            "position": "forward",
            "attribution": wikidata("Q28034977"),
        })
    );
    let unknown = players
        .iter()
        .find(|player| player["attribution"]["source_id"] == "Q90001")
        .expect("the other player is listed");
    assert_eq!(unknown["date_of_birth"], Value::Null);
    assert_eq!(unknown["position"], Value::Null);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn walking_next_visits_every_player_once_in_id_order(pool: PgPool) {
    let app = App::new(pool).await;
    let seeded: Vec<Player> = (0..6).map(unknown).collect();
    import(&app.db, &serie_a(2026, vec![inter()], seeded.clone())).await;
    let seeded: BTreeSet<&str> = seeded
        .iter()
        .map(|player| player.source_id.as_str())
        .collect();

    for (limit, sizes) in [
        (1, vec![1; 6]),
        (3, vec![3, 3]),
        (4, vec![4, 2]),
        (6, vec![6]),
        (7, vec![6]),
    ] {
        let (players, pages) = walk(&app, &format!("/v1/players?limit={limit}")).await;
        assert_eq!(pages, sizes, "limit {limit}");
        let ids: Vec<&str> = players
            .iter()
            .map(|player| player["id"].as_str().expect("id"))
            .collect();
        assert!(ids.is_sorted_by(|a, b| a < b), "limit {limit}: {ids:?}");
        let visited: BTreeSet<&str> = players
            .iter()
            .map(|player| {
                player["attribution"]["source_id"]
                    .as_str()
                    .expect("source id")
            })
            .collect();
        assert_eq!(visited, seeded, "limit {limit}");
        assert_eq!(ids.len(), seeded.len(), "limit {limit}: each player once");
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_page_holds_100_players_unless_asked_for_1_to_500(pool: PgPool) {
    let app = App::new(pool).await;
    import(
        &app.db,
        &serie_a(2026, vec![inter()], (0..501).map(unknown).collect()),
    )
    .await;

    let page = get(&app, "/v1/players").await;
    assert_eq!(page["players"].as_array().expect("players").len(), 100);
    let next = page["next"].as_str().expect("next");
    assert!(next.starts_with("/v1/players?after="), "{next}");
    assert!(next.ends_with("&limit=100"), "{next}");
    let (_, sizes) = walk(&app, "/v1/players?limit=500").await;
    assert_eq!(sizes, [500, 1]);

    for query in [
        "limit=0",
        "limit=501",
        "limit=-1",
        "limit=ten",
        "limit=",
        "after=Q631",
    ] {
        let response = app.get(&format!("/v1/players?{query}"), None).await;
        assert_problem(response, StatusCode::BAD_REQUEST).await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn every_read_revalidates_with_its_etag(pool: PgPool) {
    let app = App::new(pool).await;
    import(
        &app.db,
        &serie_a(2026, vec![inter()], vec![lautaro("Lautaro Martínez")]),
    )
    .await;
    let season = season_id(&app, "2026-27").await;
    let club = get(&app, &format!("/v1/seasons/{season}/clubs")).await["clubs"][0]["id"].clone();
    let player = get(&app, "/v1/players").await["players"][0]["id"].clone();

    for uri in [
        "/v1/seasons".to_owned(),
        format!("/v1/seasons/{season}/clubs"),
        format!("/v1/seasons/{season}/matchdays"),
        format!("/v1/seasons/{season}/players"),
        format!("/v1/clubs/{}", club.as_str().expect("id")),
        "/v1/players?limit=1".to_owned(),
        format!("/v1/players/{}", player.as_str().expect("id")),
    ] {
        let response = app.get(&uri, None).await;
        let tag = etag(&response);
        assert!(
            tag.to_str().expect("ascii").starts_with('"'),
            "{uri}: a strong tag"
        );
        ok(response).await;

        let revalidated = revalidate(&app, &uri, &tag).await;
        assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED, "{uri}");
        assert_eq!(etag(&revalidated), tag, "{uri}");
        assert_eq!(revalidated.headers()[header::CACHE_CONTROL], CACHE_CONTROL);
        assert_eq!(text(revalidated).await, "", "{uri}");
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn browser_apps_on_any_origin_read_the_registry_and_nothing_else(pool: PgPool) {
    let app = App::new(pool).await;
    import(
        &app.db,
        &serie_a(2026, vec![inter()], vec![lautaro("Lautaro Martínez")]),
    )
    .await;

    let preflight = app
        .send(
            Request::options("/v1/players")
                .header(header::ORIGIN, "https://app.example")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "if-none-match")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert!(preflight.status().is_success(), "{}", preflight.status());
    assert_eq!(
        preflight.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://app.example"
    );
    assert!(
        !preflight
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS)
    );

    let response = app
        .send(
            Request::get("/v1/players")
                .header(header::ORIGIN, "https://app.example")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://app.example"
    );
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_EXPOSE_HEADERS],
        "etag,retry-after"
    );

    for (method, uri, wanted) in [
        ("POST", "/v1/players", "POST"),
        ("OPTIONS", "/v1/players", "POST"),
        ("GET", "/account", "GET"),
        ("OPTIONS", "/account", "GET"),
        ("GET", "/v1/playersearch", "GET"),
    ] {
        let response = app
            .send(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::ORIGIN, "https://app.example")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, wanted)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await;
        assert!(
            !response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN),
            "{method} {uri} stays same-origin"
        );
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_import_that_renames_a_player_changes_its_etag(pool: PgPool) {
    let app = App::new(pool).await;
    import(
        &app.db,
        &serie_a(2026, vec![inter()], vec![lautaro("Lautaro Martinez")]),
    )
    .await;
    let id = get(&app, "/v1/players").await["players"][0]["id"].clone();
    let uri = format!("/v1/players/{}", id.as_str().expect("id"));
    let before = etag(&app.get(&uri, None).await);

    import(
        &app.db,
        &serie_a(2026, vec![inter()], vec![lautaro("Lautaro Martinez")]),
    )
    .await;
    let unchanged = app.get(&uri, None).await;
    assert_eq!(
        etag(&unchanged),
        before,
        "an import that changes nothing keeps the tag"
    );

    import(
        &app.db,
        &serie_a(2026, vec![inter()], vec![lautaro("Lautaro Martínez")]),
    )
    .await;
    let response = revalidate(&app, &uri, &before).await;
    assert_ne!(etag(&response), before);
    assert_eq!(ok(response).await["name"], "Lautaro Martínez");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_client_finds_a_player_by_wikidata_id(pool: PgPool) {
    let app = App::new(pool).await;
    import(
        &app.db,
        &serie_a(
            2026,
            vec![inter()],
            vec![lautaro("Lautaro Martínez"), unknown(1)],
        ),
    )
    .await;

    let page = get(&app, "/v1/players?wikidata=Q28034977").await;
    let players = page["players"].as_array().expect("players");
    assert_eq!(players.len(), 1);
    assert_eq!(players[0]["attribution"], wikidata("Q28034977"));
    assert_eq!(page["next"], Value::Null);
    assert_eq!(
        get(&app, "/v1/players?wikidata=Q1").await,
        json!({ "players": [], "next": null })
    );

    for uri in [
        "/v1/players?wikidata=28034977",
        "/v1/players?wikidata=Q",
        "/v1/players?wikidata=Q028034977",
        "/v1/players?wikidata=Q1x",
        &format!("/v1/players?wikidata=Q28034977&after={MISSING}"),
    ] {
        assert_problem(app.get(uri, None).await, StatusCode::BAD_REQUEST).await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn unknown_ids_are_not_found_and_malformed_ones_are_bad_requests(pool: PgPool) {
    let app = App::new(pool).await;
    import(&app.db, &serie_a(2026, vec![inter()], vec![unknown(1)])).await;
    let club = get(
        &app,
        &format!("/v1/seasons/{}/clubs", season_id(&app, "2026-27").await),
    )
    .await["clubs"][0]["id"]
        .clone();

    for path in [
        "/v1/players/{}",
        "/v1/clubs/{}",
        "/v1/seasons/{}/clubs",
        "/v1/seasons/{}/matchdays",
        "/v1/seasons/{}/players",
    ] {
        for (id, status) in [
            (MISSING, StatusCode::NOT_FOUND),
            ("Q631", StatusCode::BAD_REQUEST),
            ("01a276f3", StatusCode::BAD_REQUEST),
        ] {
            let response = app.get(&path.replace("{}", id), None).await;
            assert_problem(response, status).await;
        }
    }
    let club = club.as_str().expect("id");
    let response = app.get(&format!("/v1/players/{club}"), None).await;
    assert_problem(response, StatusCode::NOT_FOUND).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn reads_come_from_the_replica(pool: PgPool) {
    sqlx::raw_sql(
        "CREATE SCHEMA stalled;
         CREATE TABLE stalled.competitions (LIKE public.competitions);
         CREATE TABLE stalled.seasons (LIKE public.seasons);
         CREATE TABLE stalled.clubs (LIKE public.clubs);
         CREATE TABLE stalled.season_clubs (LIKE public.season_clubs);
         CREATE TABLE stalled.matchdays (LIKE public.matchdays);
         CREATE TABLE stalled.squad_members (LIKE public.squad_members);
         CREATE TABLE stalled.players (LIKE public.players);",
    )
    .execute(&pool)
    .await
    .expect("schema");
    let options = (*pool.connect_options())
        .clone()
        .options([("search_path", "stalled")]);
    let replica = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("replica");
    let app = App {
        db: Db::with_replica(pool.clone(), replica),
        outbox: Outbox::default(),
        keys: Keys::default(),
    };
    import(&app.db, &serie_a(2026, vec![inter()], vec![unknown(1)])).await;
    let (season, club, player): (String, String, String) = sqlx::query_as(
        "SELECT seasons.id::text, clubs.id::text, players.id::text FROM seasons, clubs, players",
    )
    .fetch_one(&pool)
    .await
    .expect("the primary has the import");

    assert_eq!(get(&app, "/v1/seasons").await, json!({ "seasons": [] }));
    assert_eq!(
        get(&app, "/v1/players").await,
        json!({ "players": [], "next": null })
    );
    for uri in [
        format!("/v1/seasons/{season}/clubs"),
        format!("/v1/seasons/{season}/matchdays"),
        format!("/v1/seasons/{season}/players"),
        format!("/v1/clubs/{club}"),
        format!("/v1/players/{player}"),
    ] {
        assert_problem(app.get(&uri, None).await, StatusCode::NOT_FOUND).await;
    }
}

#[tokio::test]
async fn every_read_is_unavailable_without_its_database() {
    let app = App::unreachable();
    for uri in [
        "/v1/seasons".to_owned(),
        format!("/v1/seasons/{MISSING}/clubs"),
        format!("/v1/seasons/{MISSING}/matchdays"),
        format!("/v1/seasons/{MISSING}/players"),
        format!("/v1/clubs/{MISSING}"),
        "/v1/players".to_owned(),
        format!("/v1/players/{MISSING}"),
    ] {
        let response = app.get(&uri, None).await;
        assert_problem(response, StatusCode::SERVICE_UNAVAILABLE).await;
    }
}
