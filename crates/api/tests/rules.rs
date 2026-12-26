mod common;

use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use common::{App, PATIENT, access_token, assert_problem, claims, json, take_the_turn};
use fantasma_api::Limits;
use fantasma_store::{AddedSeason, Joined, LeagueSeason, MyLeague};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const READ_WRITE: &str = "leagues:read leagues:write";

fn classic() -> Value {
    json!({
        "schema_version": 1,
        "roster": {
            "budget": 500,
            "size": 25,
            "roles": {"goalkeeper": [3, 3], "defender": [8, 8], "midfielder": [8, 8], "forward": [6, 6]}
        },
        "lineup": {
            "formations": ["3-4-3", "3-5-2", "4-3-3", "4-4-2", "4-5-1", "5-3-2", "5-4-1"],
            "bench": 7
        },
        "substitutions": {"strategy": "bench_order", "max": 3, "same_role": true},
        "fantavoto": "vote + goals * 300 + assists * 100 - yellow_cards * 50 - red_cards * 100",
        "team_score": "players.map(p, p.fantavoto).sum() + (home ? 100 : 0)",
        "match_result": "{'home': goals(home_total, 6600, 600), 'away': goals(away_total, 6600, 600)}",
        "points": {"win": 3, "draw": 1, "loss": 0}
    })
}

/// Valid rules that take over half as long to check as the slowest known.
fn slow() -> Value {
    let mut rules = classic();
    let zeros = ["0"; 30].join(",");
    let maps = ["{0:0}"; 660].join(",");
    rules["team_score"] = json!(format!("[{zeros}].map(x, [{maps}]).size()"));
    rules
}

struct Setup {
    app: App,
    owner: String,
    member: String,
    outsider: String,
    rules: String,
}

/// Mario's league plays a season whose matchday 1 has started and 2 has not; Luigi is a plain
/// member and Peach an outsider.
async fn setup(pool: PgPool) -> Setup {
    sqlx::raw_sql(
        "INSERT INTO competitions (name, source, source_id, licence)
         VALUES ('Serie A', 'wikidata', 'Q15804', 'CC0-1.0');
         INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
         SELECT id, '2026-27', '2026-08-23', '2027-05-30', 'wikidata', 'Q1', 'CC0-1.0'
         FROM competitions;
         INSERT INTO matchdays (season_id, number, starts_at, source, licence)
         SELECT id, n, starts_at, 'openfootball', 'CC0-1.0'
         FROM seasons, (VALUES (1, now() - interval '30 days'), (2, now() + interval '1 day'))
                       AS m (n, starts_at);",
    )
    .execute(&pool)
    .await
    .expect("season");
    let season_id: Uuid = sqlx::query_scalar("SELECT id FROM seasons")
        .fetch_one(&pool)
        .await
        .expect("season id");
    let app = App::new(pool).await;
    let client = app.public_client().await;
    let owner = access_token(&app, &client, "mario@example.it", READ_WRITE).await;
    let member = access_token(&app, &client, "luigi@example.it", READ_WRITE).await;
    let outsider = access_token(&app, &client, "peach@example.it", READ_WRITE).await;
    let sub =
        |token: &str| Uuid::parse_str(claims(token)["sub"].as_str().expect("sub")).expect("uuid");
    let league: MyLeague = app
        .db
        .create_league(sub(&owner), "Fantacalcio del bar", "Mario")
        .await
        .expect("league")
        .expect("account");
    app.db
        .create_invite(
            sub(&owner),
            league.id,
            &[1; 32],
            Duration::from_hours(1),
            None,
        )
        .await
        .expect("invite")
        .expect("allowed");
    let Joined::Joined(_) = app
        .db
        .accept_invite(&[1; 32], sub(&member), "Luigi")
        .await
        .expect("join")
    else {
        panic!("not joined");
    };
    let Ok(AddedSeason::Added(season)): Result<AddedSeason, _> = app
        .db
        .add_season(sub(&owner), league.id, season_id, 1, &classic().to_string())
        .await
        .expect("season")
    else {
        panic!("season not added");
    };
    let LeagueSeason { id, .. } = season;
    Setup {
        app,
        owner,
        member,
        outsider,
        rules: format!("/v1/leagues/{}/seasons/{id}/rules", league.id),
    }
}

impl Setup {
    async fn call(&self, method: Method, uri: &str, token: &str, body: Option<Value>) -> Response {
        self.app.send(request(method, uri, token, body)).await
    }

    async fn publish(&self, token: &str, matchday: Value, rules: Value) -> Response {
        self.app
            .send(self.publication(token, &matchday, &rules))
            .await
    }

    fn publication(&self, token: &str, matchday: &Value, rules: &Value) -> Request<Body> {
        request(
            Method::POST,
            &self.rules,
            token,
            Some(json!({"effective_from_matchday": matchday, "rules": rules})),
        )
    }
}

fn request(method: Method, uri: &str, token: &str, body: Option<Value>) -> Request<Body> {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    match body {
        Some(body) => request
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        None => request.body(Body::empty()),
    }
    .expect("request")
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_owner_publishes_versions_members_read(pool: PgPool) {
    let s = setup(pool).await;
    let response = s.publish(&s.owner, json!(2), classic()).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let published = json(response).await;
    assert_eq!(published["version"], 2, "after the initial version");
    assert_eq!(published["effective_from_matchday"], 2);
    assert_eq!(published["rules"], classic());

    let page = json(s.call(Method::GET, &s.rules, &s.member, None).await).await;
    assert_eq!(page["versions"][0]["version"], 1);
    assert_eq!(page["versions"][1], published);

    let uri = format!("{}/2", s.rules);
    let response = s.call(Method::GET, &uri, &s.member, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, max-age=86400"
    );
    let etag = response.headers()[header::ETAG].clone();
    assert_eq!(json(response).await, published);
    let revalidated = s
        .app
        .send(
            Request::get(&uri)
                .header(header::AUTHORIZATION, format!("Bearer {}", s.member))
                .header(header::IF_NONE_MATCH, etag)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);

    let in_effect = s
        .call(
            Method::GET,
            &format!("{}/matchdays/5", s.rules),
            &s.member,
            None,
        )
        .await;
    assert_eq!(json(in_effect).await, published);
    let initial = s
        .call(
            Method::GET,
            &format!("{}/matchdays/1", s.rules),
            &s.member,
            None,
        )
        .await;
    assert_eq!(json(initial).await["version"], 1);
    for missing in ["matchdays/0", "matchdays/x", "3", "x"] {
        assert_problem(
            s.call(
                Method::GET,
                &format!("{}/{missing}", s.rules),
                &s.member,
                None,
            )
            .await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn invalid_rules_are_refused_with_the_reason(pool: PgPool) {
    let s = setup(pool).await;
    let mut unknown_variable = classic();
    unknown_variable["team_score"] = json!("players.size() + vote");
    let refused = assert_problem(
        s.publish(&s.owner, json!(2), unknown_variable).await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        refused["detail"],
        "team_score: uses `vote`, which this formula cannot see"
    );
    let mut average = classic();
    average["team_score"] = json!("players.map(p, p.fantavoto).sum() / players.size()");
    let refused = assert_problem(
        s.publish(&s.owner, json!(2), average).await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    let detail = refused["detail"].as_str().expect("detail");
    assert!(
        detail.starts_with("team_score: with 0 players and `home` = true: Division by zero"),
        "{detail}"
    );
    for hook in ["fantavoto", "team_score", "match_result"] {
        let mut nul = classic();
        let formula = nul[hook].as_str().expect("formula");
        nul[hook] = json!(format!("{formula} // \0"));
        let refused = assert_problem(
            s.publish(&s.owner, json!(2), nul).await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(
            refused["detail"],
            format!("{hook}: must not contain NUL characters")
        );
    }

    let mut over_refunding = classic();
    over_refunding["schema_version"] = json!(2);
    over_refunding["releases"] = json!({"refund_percent": 101});
    let refused = assert_problem(
        s.publish(&s.owner, json!(2), over_refunding).await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(refused["detail"], "releases: refund_percent is above 100");

    let mut no_tie_breakers = json!(fantasma_domain::classic());
    no_tie_breakers
        .as_object_mut()
        .expect("rules")
        .remove("tie_breakers");
    let refused = assert_problem(
        s.publish(&s.owner, json!(2), no_tie_breakers).await,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        refused["detail"],
        "tie_breakers: required from schema_version 4"
    );

    let mut unknown_field = classic();
    unknown_field["salary_cap"] = json!(1);
    let mut bad_formation = classic();
    bad_formation["lineup"]["formations"] = json!(["4-4-3"]);
    for (matchday, rules) in [
        (json!(2), unknown_field),
        (json!(2), bad_formation),
        (json!(0), classic()),
        (json!(9), classic()),
    ] {
        assert_problem(
            s.publish(&s.owner, matchday.clone(), rules).await,
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    let started = assert_problem(
        s.publish(&s.owner, json!(1), classic()).await,
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(
        started["detail"],
        "the matchday has started; its rules are settled"
    );
    let page = json(s.call(Method::GET, &s.rules, &s.owner, None).await).await;
    assert_eq!(
        page["versions"].as_array().expect("versions").len(),
        1,
        "only the initial version"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn other_requests_are_answered_while_slow_rules_are_checked(pool: PgPool) {
    let s = setup(pool).await;
    let published = s
        .app
        .send_among_others(s.publication(&s.owner, &json!(2), &slow()))
        .await;
    assert_eq!(published.status(), StatusCode::CREATED);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn rules_wait_for_the_check_before_them_until_their_request_times_out(pool: PgPool) {
    let s = setup(pool).await;
    let limits = Limits::default();
    let end = take_the_turn(&limits).await;
    let send = |timeout, publication| s.app.send_within(&limits, timeout, publication);
    let publication = || s.publication(&s.owner, &json!(2), &classic());

    assert_problem(
        send(Duration::from_millis(100), publication()).await,
        StatusCode::REQUEST_TIMEOUT,
    )
    .await;
    // They are refused at once, whatever their rules.
    for (token, status) in [
        (&s.member, StatusCode::FORBIDDEN),
        (&s.outsider, StatusCode::NOT_FOUND),
    ] {
        assert_problem(
            send(PATIENT, s.publication(token, &json!(2), &classic())).await,
            status,
        )
        .await;
    }

    drop(end);
    assert_eq!(
        send(PATIENT, publication()).await.status(),
        StatusCode::CREATED
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn only_the_league_runs_its_rules(pool: PgPool) {
    let s = setup(pool).await;
    assert_problem(
        s.publish(&s.member, json!(2), classic()).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_problem(
        s.publish(&s.outsider, json!(2), classic()).await,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(
        s.publish(&s.owner, json!(2), classic()).await.status(),
        StatusCode::CREATED
    );
    for uri in [
        s.rules.clone(),
        format!("{}/1", s.rules),
        format!("{}/matchdays/2", s.rules),
    ] {
        assert_problem(
            s.call(Method::GET, &uri, &s.outsider, None).await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn templates_are_public_and_new_seasons_start_with_classic(pool: PgPool) {
    let s = setup(pool).await;
    let response = s
        .app
        .send(
            Request::get("/v1/rules/templates")
                .header(header::ORIGIN, "https://app.example")
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://app.example"
    );
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "public, max-age=300"
    );
    let etag = response.headers()[header::ETAG].clone();
    let templates = json(response).await;
    assert_eq!(templates["templates"][0]["name"], "classic");
    let classic = templates["templates"][0]["rules"].clone();
    assert_eq!(classic["roster"]["size"], 25);
    assert_eq!(classic["lineup"]["bench"], 7);
    let revalidated = s
        .app
        .send(
            Request::get("/v1/rules/templates")
                .header(header::IF_NONE_MATCH, etag)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
    assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED);

    // A league that enters a season through the API plays it under Classic from matchday 1.
    let league = json(
        s.call(
            Method::POST,
            "/v1/leagues",
            &s.member,
            Some(json!({"name": "Lega di Luigi", "display_name": "Luigi"})),
        )
        .await,
    )
    .await;
    let season_id: Uuid = sqlx::query_scalar("SELECT id FROM seasons")
        .fetch_one(s.app.db.write())
        .await
        .expect("season");
    let seasons = format!("/v1/leagues/{}/seasons", league["id"].as_str().expect("id"));
    let added = json(
        s.call(
            Method::POST,
            &seasons,
            &s.member,
            Some(json!({"season_id": season_id})),
        )
        .await,
    )
    .await;
    let first = json(
        s.call(
            Method::GET,
            &format!(
                "{seasons}/{}/rules/matchdays/1",
                added["id"].as_str().expect("league season")
            ),
            &s.member,
            None,
        )
        .await,
    )
    .await;
    assert_eq!(first["version"], 1);
    assert_eq!(first["effective_from_matchday"], 1);
    assert_eq!(first["rules"], classic);
}
