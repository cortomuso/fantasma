mod common;

use std::pin::pin;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use common::{App, ORIGIN, PATIENT, access_token, assert_problem, json, take_the_turn};
use fantasma_api::Limits;
use fantasma_store::Client;
use futures_util::future::join_all;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const SCOPE: &str = "fantavoti:write";
/// A well-formed id that names nothing.
const MISSING: &str = "01a276f3-0000-7000-8000-000000000000";
const FORMULA: &str = "vote + 300 * goals";
const OTHER_FORMULA: &str = "vote + 300 * goals + 100 * assists";

struct Setup {
    app: App,
    client: Client,
    mario: String,
    luigi: String,
    season_id: Uuid,
    /// Mario's, as a path.
    publisher: String,
    /// In a squad of the season, by id.
    players: Vec<Uuid>,
}

/// Mario publishes for a season with 801 players, whose matchday 1 started an hour ago, whose
/// matchday 2 starts in an hour and whose matchday 3 has no date. Luigi has a token and no
/// publisher.
async fn setup(pool: PgPool) -> Setup {
    sqlx::raw_sql(
        "INSERT INTO competitions (name, source, source_id, licence)
         VALUES ('Serie A', 'wikidata', 'Q15804', 'CC0-1.0');
         INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
         SELECT id, '2026-27', '2026-08-23', '2027-05-30', 'wikidata', 'Q1', 'CC0-1.0'
         FROM competitions;
         INSERT INTO matchdays (season_id, number, starts_at, source, licence)
         SELECT id, n, now() + hours * interval '1 hour', 'openfootball', 'CC0-1.0'
         FROM seasons, (VALUES (1, -1), (2, 1), (3, NULL)) AS m (n, hours);
         INSERT INTO clubs (name, source, source_id, licence)
         VALUES ('Inter', 'wikidata', 'Q631', 'CC0-1.0');
         INSERT INTO season_clubs (season_id, club_id, source, licence)
         SELECT seasons.id, clubs.id, 'wikidata', 'CC0-1.0' FROM seasons, clubs;
         INSERT INTO players (name, source, source_id, licence)
         SELECT 'Player ' || n, 'wikidata', 'P' || n, 'CC0-1.0' FROM generate_series(1, 801) n;
         INSERT INTO squad_members (season_id, club_id, player_id, role, revision_id, source,
                                    licence)
         SELECT seasons.id, clubs.id, players.id, 'forward', 1, 'wikidata', 'CC0-1.0'
         FROM seasons, clubs, players;",
    )
    .execute(&pool)
    .await
    .expect("season");
    let season_id = sqlx::query_scalar("SELECT id FROM seasons")
        .fetch_one(&pool)
        .await
        .expect("season id");
    let players = sqlx::query_scalar("SELECT id FROM players ORDER BY id")
        .fetch_all(&pool)
        .await
        .expect("players");
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let mario = access_token(&app, &client, "mario@example.it", SCOPE).await;
    let luigi = access_token(&app, &client, "luigi@example.it", SCOPE).await;
    let mut setup = Setup {
        app,
        client,
        mario,
        luigi,
        season_id,
        publisher: String::new(),
        players,
    };
    setup.publisher = setup.create_publisher(&setup.mario, "Voti del bar").await;
    setup
}

impl Setup {
    async fn call(&self, method: Method, uri: &str, token: &str, body: Option<&Value>) -> Response {
        self.app.send(request(method, uri, token, body)).await
    }

    /// Returns the publisher's path.
    async fn create_publisher(&self, token: &str, name: &str) -> String {
        let created = self
            .call(
                Method::POST,
                "/v1/publishers",
                token,
                Some(&json!({ "name": name })),
            )
            .await;
        assert_eq!(created.status(), StatusCode::CREATED);
        let created = json(created).await;
        format!("/v1/publishers/{}", created["id"].as_str().expect("id"))
    }

    fn matchday(&self, matchday: &str) -> String {
        format!(
            "{}/seasons/{}/matchdays/{matchday}/fantavoti",
            self.publisher, self.season_id
        )
    }

    /// Publishes for matchday 1 as Mario.
    async fn publish(&self, body: &Value) -> Response {
        self.app.send(self.publication(body)).await
    }

    fn publication(&self, body: &Value) -> Request<Body> {
        request(Method::PUT, &self.matchday("1"), &self.mario, Some(body))
    }

    async fn published(&self, body: &Value) -> Value {
        let response = self.publish(body).await;
        assert_eq!(response.status(), StatusCode::OK);
        json(response).await
    }

    /// The fantavoti of the first players, in this order.
    fn body(&self, formula: &str, fantavoti: &[i32]) -> Value {
        let entries: Vec<Value> = self
            .players
            .iter()
            .zip(fantavoti)
            .map(|(player_id, fantavoto)| json!({"player_id": player_id, "fantavoto": fantavoto}))
            .collect();
        json!({"formula": formula, "final": true, "fantavoti": entries})
    }
}

fn request(method: Method, uri: &str, token: &str, body: Option<&Value>) -> Request<Body> {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    match body {
        Some(body) => {
            let body = body.to_string();
            request
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, body.len())
                .body(Body::from(body))
        }
        None => request.body(Body::empty()),
    }
    .expect("request")
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_account_creates_publishers_and_lists_its_own(pool: PgPool) {
    let s = setup(pool).await;
    let created = s
        .call(
            Method::POST,
            "/v1/publishers",
            &s.mario,
            Some(&json!({"name": "  Voti della redazione  "})),
        )
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(created.headers()[header::CACHE_CONTROL], "no-store");
    let created = json(created).await;
    assert_eq!(created["name"], "Voti della redazione");
    assert!(created["created_at"].is_string());

    let listed = s.call(Method::GET, "/v1/publishers", &s.mario, None).await;
    assert_eq!(listed.status(), StatusCode::OK);
    assert_eq!(listed.headers()[header::CACHE_CONTROL], "no-store");
    let listed = json(listed).await;
    assert_eq!(listed["publishers"][0]["name"], "Voti del bar");
    assert_eq!(listed["publishers"][1], created);
    assert_eq!(listed["publishers"].as_array().map(Vec::len), Some(2));

    let nobody = json(s.call(Method::GET, "/v1/publishers", &s.luigi, None).await).await;
    assert_eq!(nobody, json!({"publishers": []}));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_publisher_needs_a_fitting_name(pool: PgPool) {
    let s = setup(pool).await;
    for body in [
        json!({"name": "   "}),
        json!({"name": "x".repeat(81)}),
        json!({"name": "Voti\0del bar"}),
        json!({}),
        json!({"name": "Voti del bar", "account_id": MISSING}),
    ] {
        assert_problem(
            s.call(Method::POST, "/v1/publishers", &s.mario, Some(&body))
                .await,
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    s.create_publisher(&s.mario, &"è".repeat(80)).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_account_has_at_most_ten_publishers(pool: PgPool) {
    let s = setup(pool).await;
    for n in 2..=10 {
        s.create_publisher(&s.mario, &format!("Voti {n}")).await;
    }
    let problem = assert_problem(
        s.call(
            Method::POST,
            "/v1/publishers",
            &s.mario,
            Some(&json!({"name": "Voti 11"})),
        )
        .await,
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(problem["detail"], "an account has at most 10 publishers");
    s.create_publisher(&s.luigi, "Voti di Luigi").await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_token_that_outlives_its_account_publishes_nothing(pool: PgPool) {
    let s = setup(pool).await;
    let body = s.body(FORMULA, &[650]);
    let set = s.published(&body).await;
    let read = format!(
        "{}/fantavoti/{}",
        s.publisher,
        set["id"].as_str().expect("id")
    );
    let cookie = s.app.signed_in("mario@example.it").await;
    let deleted = s
        .app
        .send(
            Request::delete("/account")
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, ORIGIN)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);

    let listed = s.call(Method::GET, "/v1/publishers", &s.mario, None).await;
    assert_eq!(json(listed).await, json!({"publishers": []}));
    let name = json!({"name": "Voti del bar"});
    for (method, uri, body, status) in [
        (
            Method::POST,
            "/v1/publishers",
            Some(&name),
            StatusCode::UNAUTHORIZED,
        ),
        (
            Method::PUT,
            &*s.matchday("1"),
            Some(&body),
            StatusCode::NOT_FOUND,
        ),
        (Method::GET, &*read, None, StatusCode::NOT_FOUND),
    ] {
        assert_problem(s.call(method, uri, &s.mario, body).await, status).await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn every_version_of_a_matchday_stays_readable(pool: PgPool) {
    let s = setup(pool).await;
    let response = s.publish(&s.body(FORMULA, &[650, -100, 1000])).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let first = json(response).await;
    assert_eq!(
        first,
        json!({
            "id": first["id"],
            "publisher_id": s.publisher.trim_start_matches("/v1/publishers/"),
            "season_id": s.season_id,
            "matchday": 1,
            "formula": FORMULA,
            "version": 1,
            "published_at": first["published_at"],
            "final": true,
            "fantavoti": [
                {"player_id": s.players[0], "fantavoto": 650},
                {"player_id": s.players[1], "fantavoto": -100},
                {"player_id": s.players[2], "fantavoto": 1000},
            ],
        })
    );

    let mut reordered = s.body(FORMULA, &[650, -100, 1000]);
    reordered["fantavoti"]
        .as_array_mut()
        .expect("entries")
        .reverse();
    assert_eq!(s.published(&reordered).await, first);

    let corrected = s.published(&s.body(FORMULA, &[600, -100])).await;
    assert_eq!(corrected["version"], 2);
    assert_eq!(corrected["fantavoti"].as_array().map(Vec::len), Some(2));
    let back = s.published(&s.body(FORMULA, &[650, -100, 1000])).await;
    assert_eq!(back["version"], 3);
    assert_eq!(back["fantavoti"], first["fantavoti"]);
    assert_ne!(back["id"], first["id"]);

    let mut partial = reordered.clone();
    partial["final"] = json!(false);
    let reopened = s.published(&partial).await;
    assert_eq!(reopened["version"], 4);
    assert_eq!(reopened["final"], false);
    assert_eq!(reopened["fantavoti"], first["fantavoti"]);

    let other = s.published(&s.body(OTHER_FORMULA, &[650])).await;
    assert_eq!(other["version"], 1);
    assert_eq!(s.published(&partial).await, reopened);

    for set in [first, corrected, back, reopened, other] {
        let uri = format!(
            "{}/fantavoti/{}",
            s.publisher,
            set["id"].as_str().expect("id")
        );
        let read = s.call(Method::GET, &uri, &s.mario, None).await;
        assert_eq!(read.status(), StatusCode::OK);
        assert_eq!(json(read).await, set);
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn requests_at_once_make_one_version_each_unless_identical(pool: PgPool) {
    let s = setup(pool).await;
    let body = s.body(FORMULA, &[650]);
    let (one, two) = tokio::join!(s.published(&body), s.published(&body));
    assert_eq!(one, two);
    assert_eq!(one["version"], 1);

    let (raised, lowered) = (s.body(FORMULA, &[700]), s.body(FORMULA, &[600]));
    let (one, two) = tokio::join!(s.published(&raised), s.published(&lowered));
    let mut versions = [one["version"].as_i64(), two["version"].as_i64()];
    versions.sort_unstable();
    assert_eq!(versions, [Some(2), Some(3)]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn only_new_formulas_wait_for_their_check_and_they_hold_up_nothing_else(pool: PgPool) {
    let s = setup(pool.clone()).await;
    s.published(&s.body(FORMULA, &[650])).await;
    let limits = Limits::default();
    let end = take_the_turn(&limits).await;
    let send = |timeout, request| s.app.send_within(&limits, timeout, request);

    assert_problem(
        send(
            Duration::from_millis(100),
            s.publication(&s.body(OTHER_FORMULA, &[650])),
        )
        .await,
        StatusCode::REQUEST_TIMEOUT,
    )
    .await;

    // More than there are database connections, all from one publisher.
    let new = (0..=pool.options().get_max_connections()).map(|n| {
        let body = s.body(&format!("vote + {n}"), &[650]);
        send(PATIENT, s.publication(&body))
    });
    let mut new = pin!(join_all(new));
    let known = async {
        // Time for the others to get as far as they can.
        tokio::time::sleep(Duration::from_millis(200)).await;
        send(PATIENT, s.publication(&s.body(FORMULA, &[700]))).await
    };
    tokio::select! {
        _ = &mut new => panic!("published without a check"),
        known = known => assert_eq!(known.status(), StatusCode::OK),
    }

    drop(end);
    for published in new.await {
        assert_eq!(published.status(), StatusCode::OK);
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_version_revalidates_by_etag(pool: PgPool) {
    let s = setup(pool).await;
    let set = s.published(&s.body(FORMULA, &[650])).await;
    let uri = format!(
        "{}/fantavoti/{}",
        s.publisher,
        set["id"].as_str().expect("id")
    );
    let read = s.call(Method::GET, &uri, &s.mario, None).await;
    assert_eq!(
        read.headers()[header::CACHE_CONTROL],
        "private, max-age=86400"
    );
    let etag = read.headers()[header::ETAG].clone();
    assert!(etag.as_bytes().starts_with(b"\""));
    let revalidated = s
        .app
        .send(
            Request::get(&uri)
                .header(header::AUTHORIZATION, format!("Bearer {}", s.mario))
                .header(header::IF_NONE_MATCH, etag)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_largest_set_fits_a_request(pool: PgPool) {
    let s = setup(pool).await;
    let longest = format!("{:<4096}", "vote");
    let set = s.published(&s.body(&longest, &[-10_000; 800])).await;
    assert_eq!(set["fantavoti"].as_array().map(Vec::len), Some(800));
    assert_eq!(set["formula"], longest);
    let highest = s.published(&s.body(&longest, &[10_000])).await;
    assert_eq!(highest["fantavoti"][0]["fantavoto"], 10_000);

    let too_large = s
        .publish(&json!({"formula": "x".repeat(64 * 1024), "final": true, "fantavoti": []}))
        .await;
    assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_malformed_set_writes_nothing(pool: PgPool) {
    let s = setup(pool.clone()).await;
    let player = s.players[0];
    let one = |fantavoto: Value| {
        json!({
            "formula": FORMULA,
            "final": true,
            "fantavoti": [{"player_id": player, "fantavoto": fantavoto}],
        })
    };
    let mut twice = s.body(FORMULA, &[650, 700]);
    twice["fantavoti"][1]["player_id"] = json!(player);
    let mut with_votes = s.body(FORMULA, &[650]);
    with_votes["fantavoti"][0]["vote"] = json!(600);
    let mut with_goals = s.body(FORMULA, &[650]);
    with_goals["goals"] = json!([player]);
    let mut stranger = s.body(FORMULA, &[650, 700]);
    stranger["fantavoti"][1]["player_id"] = json!(MISSING);
    for (body, detail) in [
        (s.body(FORMULA, &[]), "a set has 1 to 800 players, not 0"),
        (
            s.body(FORMULA, &[600; 801]),
            "a set has 1 to 800 players, not 801",
        ),
        (twice, "is in the set twice"),
        (one(json!(10_001)), "between -10000 and 10000 hundredths"),
        (one(json!(-10_001)), "between -10000 and 10000 hundredths"),
        (one(json!(6.5)), "invalid type"),
        (one(Value::Null), "invalid type"),
        (with_votes, "unknown field `vote`"),
        (with_goals, "unknown field `goals`"),
        (stranger, MISSING),
        (s.body("vote +", &[650]), "fantavoto: does not parse"),
        (s.body("", &[650]), "fantavoto: does not parse"),
        (s.body("home_total", &[650]), "fantavoto: uses `home_total`"),
        (
            s.body(&format!("{:<4097}", "vote"), &[650]),
            "fantavoto: longer than 4096 bytes",
        ),
        (s.body("vote\0", &[650]), "NUL"),
        (
            json!({"final": true, "fantavoti": []}),
            "missing field `formula`",
        ),
        (
            json!({"formula": FORMULA, "fantavoti": []}),
            "missing field `final`",
        ),
    ] {
        let problem = assert_problem(s.publish(&body).await, StatusCode::BAD_REQUEST).await;
        let found = problem["detail"].as_str().expect("detail");
        assert!(found.contains(detail), "{found}");
    }
    let sets: i64 = sqlx::query_scalar("SELECT count(*) FROM fantavoti_sets")
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(sets, 0);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn nothing_is_published_before_the_matchday_starts(pool: PgPool) {
    let s = setup(pool).await;
    for matchday in ["2", "3"] {
        assert_problem(
            s.call(
                Method::PUT,
                &s.matchday(matchday),
                &s.mario,
                Some(&s.body(FORMULA, &[650])),
            )
            .await,
            StatusCode::CONFLICT,
        )
        .await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn what_does_not_exist_or_is_not_the_callers_is_not_found(pool: PgPool) {
    let s = setup(pool).await;
    let body = s.body(FORMULA, &[650]);
    let set = s.published(&body).await;
    let set_id = set["id"].as_str().expect("id");
    let luigis = s.create_publisher(&s.luigi, "Voti di Luigi").await;
    let put = |publisher: &str, season: &str, matchday: &str| {
        format!("{publisher}/seasons/{season}/matchdays/{matchday}/fantavoti")
    };
    let season = s.season_id.to_string();
    for (token, uri) in [
        (&s.luigi, put(&s.publisher, &season, "1")),
        (
            &s.mario,
            put(&format!("/v1/publishers/{MISSING}"), &season, "1"),
        ),
        (&s.mario, put("/v1/publishers/abc", &season, "1")),
        (&s.mario, put(&s.publisher, MISSING, "1")),
        (&s.mario, put(&s.publisher, "abc", "1")),
        (&s.mario, put(&s.publisher, &season, "4")),
        (&s.mario, put(&s.publisher, &season, "0")),
        (&s.mario, put(&s.publisher, &season, "first")),
    ] {
        let response = s.call(Method::PUT, &uri, token, Some(&body)).await;
        assert_problem(response, StatusCode::NOT_FOUND).await;
    }
    for (token, uri) in [
        (&s.luigi, format!("{}/fantavoti/{set_id}", s.publisher)),
        (&s.luigi, format!("{luigis}/fantavoti/{set_id}")),
        (&s.mario, format!("{}/fantavoti/{MISSING}", s.publisher)),
        (&s.mario, format!("{}/fantavoti/abc", s.publisher)),
        (&s.mario, format!("/v1/publishers/abc/fantavoti/{set_id}")),
    ] {
        let response = s.call(Method::GET, &uri, token, None).await;
        assert_problem(response, StatusCode::NOT_FOUND).await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn publishing_needs_its_own_scope_and_no_access_to_leagues(pool: PgPool) {
    let s = setup(pool).await;
    let leagues = access_token(
        &s.app,
        &s.client,
        "mario@example.it",
        "leagues:read leagues:write",
    )
    .await;
    let body = s.body(FORMULA, &[650]);
    let set = s.published(&body).await;
    let read = format!(
        "{}/fantavoti/{}",
        s.publisher,
        set["id"].as_str().expect("id")
    );
    let name = json!({"name": "Voti"});
    for (method, uri, body) in [
        (Method::POST, "/v1/publishers", Some(&name)),
        (Method::GET, "/v1/publishers", None),
        (Method::PUT, &*s.matchday("1"), Some(&body)),
        (Method::GET, &*read, None),
    ] {
        for (token, status) in [
            (&*leagues, StatusCode::FORBIDDEN),
            ("not-a-token", StatusCode::UNAUTHORIZED),
        ] {
            assert_eq!(
                s.call(method.clone(), uri, token, body).await.status(),
                status,
                "{method} {uri}"
            );
        }
    }
    assert_eq!(
        s.call(Method::GET, "/v1/leagues", &s.mario, None)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn browser_apps_on_any_origin_publish(pool: PgPool) {
    let s = setup(pool).await;
    let preflight = s
        .app
        .send(
            Request::builder()
                .method(Method::OPTIONS)
                .uri(s.matchday("1"))
                .header(header::ORIGIN, "https://app.example")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "PUT")
                .header(
                    header::ACCESS_CONTROL_REQUEST_HEADERS,
                    "authorization,content-type",
                )
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(preflight.status(), StatusCode::OK);
    assert_eq!(
        preflight.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://app.example"
    );
}
