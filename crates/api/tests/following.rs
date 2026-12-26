mod common;

use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use common::{App, ORIGIN, access_token, assert_problem, claims, json};
use fantasma_store::{AddedSeason, Client, Joined, Role};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const LEAGUES: &str = "leagues:read leagues:write";
const FANTAVOTI: &str = "fantavoti:write";
/// A well-formed id that names nothing.
const MISSING: &str = "01a276f3-0000-7000-8000-000000000000";
const FORMULA: &str = "vote + goals * 300";
const OTHER_FORMULA: &str = "vote + goals * 300 + assists * 100";

struct Setup {
    app: App,
    client: Client,
    pool: PgPool,
    owner: String,
    admin: String,
    member: String,
    outsider: String,
    /// Bowser's, who publishes and plays in no league.
    bowser: String,
    season_id: Uuid,
    /// The path of the league season of Mario's league, which plays with [`FORMULA`].
    bar: String,
    /// The path of the league season of Peach's league, which plays with [`OTHER_FORMULA`].
    castle: String,
    player_id: Uuid,
}

fn sub(token: &str) -> Uuid {
    Uuid::parse_str(claims(token)["sub"].as_str().expect("sub")).expect("uuid")
}

fn rules(formula: &str) -> Value {
    let mut rules = serde_json::to_value(fantasma_domain::classic()).expect("rules");
    rules["fantavoto"] = formula.into();
    rules
}

/// A registry season with one player, whose matchday 1 has started and whose matchdays 2 and 3
/// have not.
async fn registry(pool: &PgPool) -> (Uuid, Uuid) {
    sqlx::raw_sql(
        "INSERT INTO competitions (name, source, source_id, licence)
         VALUES ('Serie A', 'wikidata', 'Q15804', 'CC0-1.0');
         INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id, licence)
         SELECT id, '2026-27', '2026-08-23', '2027-05-30', 'wikidata', 'Q1', 'CC0-1.0'
         FROM competitions;
         INSERT INTO matchdays (season_id, number, starts_at, source, licence)
         SELECT id, n, now() + hours * interval '1 hour', 'openfootball', 'CC0-1.0'
         FROM seasons, (VALUES (1, -1), (2, 1), (3, 200)) AS m (n, hours);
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
    sqlx::query_as("SELECT seasons.id, players.id FROM seasons, players")
        .fetch_one(pool)
        .await
        .expect("ids")
}

/// Mario runs a league with Daisy as an admin and Toad as a plain member. Peach is not in it and
/// runs her own.
async fn setup(pool: PgPool) -> Setup {
    let (season_id, player_id) = registry(&pool).await;
    let app = App::new(pool.clone()).await;
    let client = app.public_client().await;
    let owner = access_token(&app, &client, "mario@example.it", LEAGUES).await;
    let admin = access_token(&app, &client, "daisy@example.it", LEAGUES).await;
    let member = access_token(&app, &client, "toad@example.it", LEAGUES).await;
    let outsider = access_token(&app, &client, "peach@example.it", LEAGUES).await;
    let bowser = access_token(&app, &client, "bowser@example.it", FANTAVOTI).await;
    let mut s = Setup {
        app,
        client,
        pool,
        owner,
        admin,
        member,
        outsider,
        bowser,
        season_id,
        bar: String::new(),
        castle: String::new(),
        player_id,
    };
    let (bar, season) = s
        .create_league(&s.owner, "Fantacalcio del bar", FORMULA)
        .await;
    s.bar = season;
    (_, s.castle) = s
        .create_league(&s.outsider, "Fantacalcio del castello", OTHER_FORMULA)
        .await;
    let db = &s.app.db;
    db.create_invite(sub(&s.owner), bar, &[1; 32], Duration::from_hours(1), None)
        .await
        .expect("invite")
        .expect("allowed");
    for (token, name, role) in [
        (&s.admin, "Daisy", Role::Admin),
        (&s.member, "Toad", Role::Member),
    ] {
        let Joined::Joined(joined) = db
            .accept_invite(&[1; 32], sub(token), name)
            .await
            .expect("join")
        else {
            panic!("not joined");
        };
        db.set_role(sub(&s.owner), bar, joined.member_id, role)
            .await
            .expect("role")
            .expect("allowed");
    }
    s
}

impl Setup {
    /// Returns its id and the path of its season.
    async fn create_league(&self, owner: &str, name: &str, formula: &str) -> (Uuid, String) {
        let db = &self.app.db;
        let owner = sub(owner);
        let league = db
            .create_league(owner, name, "Owner")
            .await
            .expect("league")
            .expect("account");
        let Ok(AddedSeason::Added(season)) = db
            .add_season(
                owner,
                league.id,
                self.season_id,
                1,
                &rules(formula).to_string(),
            )
            .await
            .expect("season")
        else {
            panic!("season not added");
        };
        let path = format!("/v1/leagues/{}/seasons/{}", league.id, season.id);
        (league.id, path)
    }

    async fn call(&self, method: Method, uri: &str, token: &str, body: Option<Value>) -> Response {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        };
        self.app.send(request.expect("request")).await
    }

    /// Creates a publisher of Bowser's and returns its id.
    async fn publisher(&self, name: &str) -> String {
        let created = self
            .call(
                Method::POST,
                "/v1/publishers",
                &self.bowser,
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(created.status(), StatusCode::CREATED);
        json(created).await["id"].as_str().expect("id").to_owned()
    }

    async fn put_publisher(&self, token: &str, season: &str, publisher_id: &str) -> Response {
        self.call(
            Method::PUT,
            &format!("{season}/publisher"),
            token,
            Some(json!({ "publisher_id": publisher_id })),
        )
        .await
    }

    /// The followed publisher as the response to following it returns it.
    async fn follow(&self, token: &str, season: &str, publisher_id: &str) -> Value {
        let response = self.put_publisher(token, season, publisher_id).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        json(response).await
    }

    async fn unfollow(&self, token: &str, season: &str) -> Response {
        self.call(Method::DELETE, &format!("{season}/publisher"), token, None)
            .await
    }

    async fn followed(&self, token: &str, season: &str) -> Response {
        self.call(Method::GET, &format!("{season}/publisher"), token, None)
            .await
    }

    /// Publishes one fantavoto as Bowser and returns the version.
    async fn publish(
        &self,
        publisher_id: &str,
        matchday: i16,
        formula: &str,
        hundredths: i32,
    ) -> Value {
        let response = self
            .call(
                Method::PUT,
                &format!(
                    "/v1/publishers/{publisher_id}/seasons/{}/matchdays/{matchday}/fantavoti",
                    self.season_id
                ),
                &self.bowser,
                Some(json!({
                    "formula": formula,
                    "final": true,
                    "fantavoti": [{"player_id": self.player_id, "fantavoto": hundredths}],
                })),
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        json(response).await
    }

    async fn fantavoti(&self, token: &str, season: &str, matchday: &str) -> Response {
        self.call(
            Method::GET,
            &format!("{season}/matchdays/{matchday}/fantavoti"),
            token,
            None,
        )
        .await
    }

    /// The set the league plays the matchday with.
    async fn played(&self, token: &str, season: &str, matchday: &str) -> Value {
        let response = self.fantavoti(token, season, matchday).await;
        assert_eq!(response.status(), StatusCode::OK);
        json(response).await
    }

    /// Why the league has no fantavoti for the matchday.
    async fn missing(&self, token: &str, season: &str, matchday: &str) -> Value {
        let response = self.fantavoti(token, season, matchday).await;
        assert_problem(response, StatusCode::NOT_FOUND).await["detail"].clone()
    }

    async fn formulas(&self, token: &str, publisher_id: &str, query: &str) -> Response {
        self.call(
            Method::GET,
            &format!("/v1/publishers/{publisher_id}/formulas?{query}"),
            token,
            None,
        )
        .await
    }

    /// The first page of the formulas the publisher's leagues need for the matchday, by formula.
    async fn needed(&self, publisher_id: &str, matchday: i16) -> BTreeMap<String, i64> {
        let query = format!("season_id={}&matchday={matchday}", self.season_id);
        let response = self.formulas(&self.bowser, publisher_id, &query).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        by_formula(&json(response).await)
    }

    async fn delete_bowser(&self) {
        let cookie = self.app.signed_in("bowser@example.it").await;
        let deleted = self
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
    }

    async fn start(&self, matchday: i16) {
        sqlx::query("UPDATE matchdays SET starts_at = now() WHERE number = $1")
            .bind(matchday)
            .execute(&self.pool)
            .await
            .expect("start");
    }
}

/// The page's formulas and counts, when it says nothing else of the leagues.
fn by_formula(page: &Value) -> BTreeMap<String, i64> {
    let entries = page["formulas"].as_array().expect("formulas");
    let formulas: BTreeMap<_, _> = entries
        .iter()
        .map(|entry| {
            assert_eq!(entry.as_object().map(serde_json::Map::len), Some(2));
            (
                entry["formula"].as_str().expect("formula").to_owned(),
                entry["leagues"].as_i64().expect("leagues"),
            )
        })
        .collect();
    assert_eq!(formulas.len(), entries.len(), "a formula is listed twice");
    formulas
}

fn counts<const N: usize>(counts: [(&str, i64); N]) -> BTreeMap<String, i64> {
    counts
        .into_iter()
        .map(|(formula, leagues)| (formula.to_owned(), leagues))
        .collect()
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_league_follows_switches_and_unfollows(pool: PgPool) {
    let s = setup(pool).await;
    let red = s.publisher("Voti rossi").await;
    let green = s.publisher("Voti verdi").await;
    let red_set = s.publish(&red, 1, FORMULA, 600).await;
    let green_set = s.publish(&green, 1, FORMULA, 700).await;
    let nobody = "the league season follows no publisher";

    let response = s.followed(&s.member, &s.bar).await;
    let problem = assert_problem(response, StatusCode::NOT_FOUND).await;
    assert_eq!(problem["detail"], nobody);
    assert_eq!(s.missing(&s.member, &s.bar, "1").await, nobody);

    for (token, publisher_id, name, set) in [
        (&s.owner, &red, "Voti rossi", &red_set),
        (&s.owner, &red, "Voti rossi", &red_set),
        (&s.admin, &green, "Voti verdi", &green_set),
    ] {
        let followed = s.follow(token, &s.bar, publisher_id).await;
        assert_eq!(
            followed,
            json!({"id": publisher_id, "name": name, "deleted": false})
        );
        for reader in [&s.owner, &s.admin, &s.member] {
            let response = s.followed(reader, &s.bar).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            assert_eq!(json(response).await, followed);
            assert_eq!(s.played(reader, &s.bar, "1").await, *set);
        }
    }

    for token in [&s.admin, &s.owner] {
        let response = s.unfollow(token, &s.bar).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_problem(s.followed(&s.member, &s.bar).await, StatusCode::NOT_FOUND).await;
        assert_eq!(s.missing(&s.member, &s.bar, "1").await, nobody);
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn only_the_owner_and_admins_choose_whom_to_follow(pool: PgPool) {
    let s = setup(pool).await;
    let red = s.publisher("Voti rossi").await;
    let green = s.publisher("Voti verdi").await;
    let followed = s.follow(&s.owner, &s.bar, &red).await;
    for (token, status) in [
        (&s.member, StatusCode::FORBIDDEN),
        (&s.outsider, StatusCode::NOT_FOUND),
    ] {
        assert_problem(s.put_publisher(token, &s.bar, &green).await, status).await;
        assert_problem(s.unfollow(token, &s.bar).await, status).await;
    }
    assert_eq!(
        json(s.followed(&s.member, &s.bar).await).await,
        followed,
        "nothing changed"
    );

    let read_only = access_token(&s.app, &s.client, "mario@example.it", "leagues:read").await;
    let refused = s.put_publisher(&read_only, &s.bar, &green).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let refused = s.unfollow(&read_only, &s.bar).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn what_a_league_plays_with_is_for_its_members(pool: PgPool) {
    let s = setup(pool).await;
    let red = s.publisher("Voti rossi").await;
    s.follow(&s.owner, &s.bar, &red).await;
    s.follow(&s.outsider, &s.castle, &red).await;
    let set = s.publish(&red, 1, FORMULA, 600).await;
    s.publish(&red, 1, OTHER_FORMULA, 700).await;

    let publisher = access_token(&s.app, &s.client, "bowser@example.it", LEAGUES).await;
    for token in [&s.outsider, &publisher] {
        for response in [
            s.followed(token, &s.bar).await,
            s.fantavoti(token, &s.bar, "1").await,
        ] {
            let problem = assert_problem(response, StatusCode::NOT_FOUND).await;
            assert!(problem.get("detail").is_none(), "{problem}");
        }
    }

    let (league, season) = s.bar.split_once("/seasons/").expect("path");
    let (_, others_season) = s.castle.split_once("/seasons/").expect("path");
    for season in [
        format!("{league}/seasons/{others_season}"),
        format!("{league}/seasons/{MISSING}"),
        format!("/v1/leagues/{MISSING}/seasons/{season}"),
    ] {
        for response in [
            s.followed(&s.owner, &season).await,
            s.fantavoti(&s.owner, &season, "1").await,
            s.put_publisher(&s.owner, &season, &red).await,
            s.unfollow(&s.owner, &season).await,
        ] {
            assert_problem(response, StatusCode::NOT_FOUND).await;
        }
    }
    for matchday in ["0", "4", "first"] {
        let response = s.fantavoti(&s.owner, &s.bar, matchday).await;
        assert_problem(response, StatusCode::NOT_FOUND).await;
    }

    // The publisher's own routes stay its own, whoever follows it.
    let read = format!(
        "/v1/publishers/{red}/fantavoti/{}",
        set["id"].as_str().expect("id")
    );
    let refused = s.call(Method::GET, &read, &s.member, None).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let member = access_token(&s.app, &s.client, "toad@example.it", FANTAVOTI).await;
    let refused = s.call(Method::GET, &read, &member, None).await;
    assert_problem(refused, StatusCode::NOT_FOUND).await;
    let refused = s.fantavoti(&member, &s.bar, "1").await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_unknown_publisher_is_not_followed(pool: PgPool) {
    let s = setup(pool).await;
    for publisher_id in [MISSING, "Voti rossi"] {
        let response = s.put_publisher(&s.owner, &s.bar, publisher_id).await;
        assert_problem(response, StatusCode::BAD_REQUEST).await;
    }
    assert_problem(s.followed(&s.owner, &s.bar).await, StatusCode::NOT_FOUND).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_league_learns_that_its_publisher_is_gone(pool: PgPool) {
    let s = setup(pool).await;
    let red = s.publisher("Voti rossi").await;
    s.follow(&s.owner, &s.bar, &red).await;
    let set = s.publish(&red, 1, FORMULA, 600).await;
    s.start(2).await;
    assert_eq!(
        s.missing(&s.member, &s.bar, "2").await,
        "the publisher has sent nothing for the matchday and the league's formula yet"
    );

    s.delete_bowser().await;
    let followed = json(s.followed(&s.member, &s.bar).await).await;
    assert_eq!(
        followed,
        json!({"id": red, "name": "Deleted publisher", "deleted": true})
    );
    assert_eq!(
        s.played(&s.member, &s.bar, "1").await,
        set,
        "what it published stays"
    );
    assert_eq!(
        s.missing(&s.member, &s.bar, "2").await,
        "the publisher deleted its account without sending anything for the matchday and the \
         league's formula"
    );

    let refused = s.put_publisher(&s.outsider, &s.castle, &red).await;
    assert_problem(refused, StatusCode::CONFLICT).await;
    assert_problem(
        s.followed(&s.outsider, &s.castle).await,
        StatusCode::NOT_FOUND,
    )
    .await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_set_serves_only_the_leagues_that_play_with_its_formula(pool: PgPool) {
    let s = setup(pool).await;
    let red = s.publisher("Voti rossi").await;
    s.follow(&s.owner, &s.bar, &red).await;
    s.follow(&s.outsider, &s.castle, &red).await;

    let none = "the publisher has sent nothing for the matchday and the league's formula yet";
    assert_eq!(s.missing(&s.member, &s.bar, "1").await, none);
    let bars = s.publish(&red, 1, FORMULA, 600).await;
    s.publish(&red, 1, "vote + goals*300 + assists*100", 650)
        .await;
    assert_eq!(s.played(&s.member, &s.bar, "1").await, bars);
    assert_eq!(
        s.missing(&s.outsider, &s.castle, "1").await,
        none,
        "another spacing is another formula"
    );

    let castles = s.publish(&red, 1, OTHER_FORMULA, 700).await;
    assert_eq!(s.played(&s.member, &s.bar, "1").await, bars);
    assert_eq!(s.played(&s.outsider, &s.castle, "1").await, castles);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_new_formula_counts_from_the_matchday_its_rules_take_effect(pool: PgPool) {
    let s = setup(pool).await;
    let red = s.publisher("Voti rossi").await;
    s.follow(&s.owner, &s.bar, &red).await;
    let published = s
        .call(
            Method::POST,
            &format!("{}/rules", s.bar),
            &s.owner,
            Some(json!({"effective_from_matchday": 2, "rules": rules(OTHER_FORMULA)})),
        )
        .await;
    assert_eq!(published.status(), StatusCode::CREATED);
    assert_eq!(s.needed(&red, 1).await, counts([(FORMULA, 1)]));
    assert_eq!(s.needed(&red, 2).await, counts([(OTHER_FORMULA, 1)]));
    assert_eq!(s.needed(&red, 3).await, counts([(OTHER_FORMULA, 1)]));

    s.start(2).await;
    let first = s.publish(&red, 1, FORMULA, 600).await;
    s.publish(&red, 1, OTHER_FORMULA, 610).await;
    s.publish(&red, 2, FORMULA, 620).await;
    let second = s.publish(&red, 2, OTHER_FORMULA, 630).await;
    assert_eq!(s.played(&s.member, &s.bar, "1").await, first);
    assert_eq!(s.played(&s.member, &s.bar, "2").await, second);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_correction_replaces_the_set_a_client_has_cached(pool: PgPool) {
    let s = setup(pool).await;
    let red = s.publisher("Voti rossi").await;
    s.follow(&s.owner, &s.bar, &red).await;
    s.publish(&red, 1, FORMULA, 600).await;
    let response = s.fantavoti(&s.member, &s.bar, "1").await;
    assert_eq!(
        response.headers()[header::CACHE_CONTROL],
        "private, no-cache"
    );
    let etag = response.headers()[header::ETAG].clone();
    let revalidate = || {
        Request::get(format!("{}/matchdays/1/fantavoti", s.bar))
            .header(header::AUTHORIZATION, format!("Bearer {}", s.member))
            .header(header::IF_NONE_MATCH, &etag)
            .body(Body::empty())
            .expect("request")
    };
    let current = s.app.send(revalidate()).await;
    assert_eq!(current.status(), StatusCode::NOT_MODIFIED);

    let correction = s.publish(&red, 1, FORMULA, 650).await;
    assert_eq!(correction["version"], 2);
    let replaced = s.app.send(revalidate()).await;
    assert_eq!(replaced.status(), StatusCode::OK);
    assert_ne!(replaced.headers()[header::ETAG], etag);
    assert_eq!(json(replaced).await, correction);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_publisher_counts_the_leagues_that_need_each_formula(pool: PgPool) {
    let s = setup(pool).await;
    let red = s.publisher("Voti rossi").await;
    let green = s.publisher("Voti verdi").await;
    assert_eq!(s.needed(&red, 1).await, counts([]));

    let (_, second) = s
        .create_league(&s.owner, "Fantacalcio dell'ufficio", FORMULA)
        .await;
    s.follow(&s.owner, &s.bar, &red).await;
    s.follow(&s.owner, &second, &red).await;
    s.follow(&s.outsider, &s.castle, &red).await;
    assert_eq!(
        s.needed(&red, 1).await,
        counts([(FORMULA, 2), (OTHER_FORMULA, 1)])
    );
    assert_eq!(s.needed(&green, 1).await, counts([]));

    s.follow(&s.owner, &second, &green).await;
    s.unfollow(&s.outsider, &s.castle).await;
    assert_eq!(s.needed(&red, 1).await, counts([(FORMULA, 1)]));
    assert_eq!(s.needed(&green, 1).await, counts([(FORMULA, 1)]));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_long_list_of_formulas_comes_in_pages(pool: PgPool) {
    let s = setup(pool).await;
    let red = s.publisher("Voti rossi").await;
    // Two leagues for each of 60 formulas, and one that plays another season with a 61st.
    sqlx::query(
        "WITH other AS (
             INSERT INTO seasons (competition_id, name, starts_on, ends_on, source, source_id,
                                  licence)
             SELECT id, '2027-28', '2027-08-22', '2028-05-28', 'wikidata', 'Q2', 'CC0-1.0'
             FROM competitions
             RETURNING id
         ), created AS (
             INSERT INTO leagues (name) SELECT 'League ' || n FROM generate_series(1, 121) n
             RETURNING id, substr(name, 8)::int AS n
         ), owned AS (
             INSERT INTO league_members (league_id, display_name, role)
             SELECT id, 'Owner', 'owner' FROM created
             RETURNING id, league_id
         ), playing AS (
             INSERT INTO league_seasons (league_id, season_id, publisher_id)
             SELECT created.id, CASE WHEN n = 121 THEN other.id ELSE $1 END, $2
             FROM created, other
             RETURNING id, league_id
         )
         INSERT INTO league_rules (league_season_id, version, effective_from_matchday,
                                   schema_version, document, created_by)
         SELECT playing.id, 1, 1, 1, jsonb_build_object('fantavoto', 'vote + ' || (n + 1) / 2),
                owned.id
         FROM created JOIN owned ON owned.league_id = created.id
                      JOIN playing ON playing.league_id = created.id",
    )
    .bind(s.season_id)
    .bind(Uuid::parse_str(&red).expect("uuid"))
    .execute(&s.pool)
    .await
    .expect("leagues");

    let query = format!("season_id={}&matchday=1", s.season_id);
    let first = json(s.formulas(&s.bowser, &red, &query).await).await;
    assert_eq!(first["formulas"].as_array().map(Vec::len), Some(50));
    let query = format!("{query}&after={}", first["next"].as_str().expect("next"));
    let last = json(s.formulas(&s.bowser, &red, &query).await).await;
    assert_eq!(last["formulas"].as_array().map(Vec::len), Some(10));
    assert!(last.get("next").is_none());

    let mut listed = by_formula(&first);
    listed.append(&mut by_formula(&last));
    let expected = (1..=60).map(|n| (format!("vote + {n}"), 2)).collect();
    assert_eq!(listed, expected);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn only_the_publisher_lists_the_formulas_it_is_needed_for(pool: PgPool) {
    let s = setup(pool).await;
    let red = s.publisher("Voti rossi").await;
    s.follow(&s.owner, &s.bar, &red).await;
    let query = format!("season_id={}&matchday=1", s.season_id);

    let refused = s.formulas(&s.owner, &red, &query).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let owner = access_token(&s.app, &s.client, "mario@example.it", FANTAVOTI).await;
    for (token, publisher_id) in [
        (&owner, red.as_str()),
        (&s.bowser, MISSING),
        (&s.bowser, "x"),
    ] {
        let refused = s.formulas(token, publisher_id, &query).await;
        assert_problem(refused, StatusCode::NOT_FOUND).await;
    }
    for query in [
        String::new(),
        "matchday=1".to_owned(),
        format!("season_id={}", s.season_id),
        format!("season_id={}&matchday=4", s.season_id),
        format!("season_id={MISSING}&matchday=1"),
        format!("{query}&after=not%20a%20cursor"),
    ] {
        let refused = s.formulas(&s.bowser, &red, &query).await;
        assert_problem(refused, StatusCode::BAD_REQUEST).await;
    }
}
