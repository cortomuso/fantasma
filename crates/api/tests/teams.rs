mod common;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use common::{App, access_token, assert_problem, claims, json};
use fantasma_store::{AddedSeason, Joined, MyLeague, Role};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

const READ_WRITE: &str = "leagues:read leagues:write";
/// A well-formed id that names nothing.
const MISSING: &str = "01a276f3-0000-7000-8000-000000000000";

fn classic() -> Value {
    serde_json::to_value(fantasma_domain::classic()).expect("rules")
}

struct Setup {
    app: App,
    owner: String,
    member: String,
    outsider: String,
    league: MyLeague,
    luigi_member: Uuid,
    league_season_id: Uuid,
    teams: String,
}

/// Mario's league plays a season under Classic, whose matchday 2 has not started; Luigi is a
/// plain member and Peach an outsider. Inter is in the season.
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
                       AS m (n, starts_at);
         INSERT INTO clubs (name, source, source_id, licence)
         VALUES ('Inter', 'wikidata', 'Q631', 'CC0-1.0');
         INSERT INTO season_clubs (season_id, club_id, source, licence)
         SELECT seasons.id, clubs.id, 'wikidata', 'CC0-1.0' FROM seasons, clubs;",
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
    let league = app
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
            std::time::Duration::from_hours(1),
            None,
        )
        .await
        .expect("invite")
        .expect("allowed");
    let Joined::Joined(joined) = app
        .db
        .accept_invite(&[1; 32], sub(&member), "Luigi")
        .await
        .expect("join")
    else {
        panic!("not joined");
    };
    let Ok(AddedSeason::Added(season)) = app
        .db
        .add_season(sub(&owner), league.id, season_id, 1, &classic().to_string())
        .await
        .expect("season")
    else {
        panic!("season not added");
    };
    let teams = format!("/v1/leagues/{}/seasons/{}/teams", league.id, season.id);
    Setup {
        app,
        owner,
        member,
        outsider,
        league,
        luigi_member: joined.member_id,
        league_season_id: season.id,
        teams,
    }
}

impl Setup {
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

    async fn create(&self, token: &str, body: Value) -> Response {
        self.call(Method::POST, &self.teams, token, Some(body))
            .await
    }

    async fn buy(&self, token: &str, team_id: &str, body: Value) -> Response {
        self.call(
            Method::POST,
            &format!("{}/{team_id}/players", self.teams),
            token,
            Some(body),
        )
        .await
    }

    async fn release(&self, token: &str, team_id: &str, player_id: &str) -> Response {
        self.call(
            Method::DELETE,
            &format!("{}/{team_id}/players/{player_id}", self.teams),
            token,
            None,
        )
        .await
    }

    async fn trade(&self, token: &str, body: Value) -> Response {
        self.call(
            Method::POST,
            &format!(
                "/v1/leagues/{}/seasons/{}/trades",
                self.league.id, self.league_season_id
            ),
            token,
            Some(body),
        )
        .await
    }

    /// Publishes `rules` as the league season's newest version, from matchday 2.
    async fn publish(&self, rules: Value) {
        let published = self
            .call(
                Method::POST,
                &format!(
                    "/v1/leagues/{}/seasons/{}/rules",
                    self.league.id, self.league_season_id
                ),
                &self.owner,
                Some(json!({"effective_from_matchday": 2, "rules": rules})),
            )
            .await;
        assert_eq!(published.status(), StatusCode::CREATED);
    }

    /// A player in Inter's squad for the season, as `role`.
    async fn sign(&self, name: &str, role: &str) -> Uuid {
        sqlx::query_scalar(
            "WITH player AS (
                 INSERT INTO players (name, source, source_id, licence)
                 VALUES ($1, 'wikidata', $1, 'CC0-1.0') RETURNING id
             )
             INSERT INTO squad_members (season_id, club_id, player_id, role, revision_id, source,
                                        licence)
             SELECT season_id, club_id, player.id, $2::player_position, 1, 'wikidata', 'CC0-1.0'
             FROM season_clubs, player
             RETURNING player_id",
        )
        .bind(name)
        .bind(role)
        .fetch_one(self.app.db.write())
        .await
        .expect("sign")
    }

    async fn team(&self, token: &str, team_id: &str) -> Value {
        let response = self
            .call(
                Method::GET,
                &format!("{}/{team_id}", self.teams),
                token,
                None,
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        json(response).await
    }

    /// Gives the team a full Classic roster, bought at 20 credits a player.
    async fn fill(&self, team_id: &str) {
        sqlx::raw_sql(
            "INSERT INTO players (name, position, source, source_id, licence)
             SELECT 'Player ' || n,
                    CASE WHEN n <= 3 THEN 'goalkeeper' WHEN n <= 11 THEN 'defender'
                         WHEN n <= 19 THEN 'midfielder' ELSE 'forward' END::player_position,
                    'wikidata', 'P' || n, 'CC0-1.0'
             FROM generate_series(1, 25) n",
        )
        .execute(self.app.db.write())
        .await
        .expect("players");
        sqlx::query(
            "INSERT INTO roster_entries (team_id, league_season_id, player_id, role, price)
             SELECT $1, $2, id, position, 20 FROM players",
        )
        .bind(Uuid::parse_str(team_id).expect("team id"))
        .bind(self.league_season_id)
        .execute(self.app.db.write())
        .await
        .expect("roster");
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_member_creates_one_team_and_reads_where_it_stands(pool: PgPool) {
    let s = setup(pool).await;
    let response = s.create(&s.member, json!({"name": " Luigi United "})).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let created = json(response).await;
    assert_eq!(created["member_id"], s.luigi_member.to_string());
    assert_eq!(created["name"], "Luigi United");
    let team_id = created["id"].as_str().expect("id");
    let again = assert_problem(
        s.create(&s.member, json!({"name": "Luigi City"})).await,
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(
        again["detail"],
        "the member already has a team for this league season"
    );

    let empty = s.team(&s.owner, team_id).await;
    assert_eq!(empty["id"], created["id"]);
    assert_eq!(empty["name"], "Luigi United");
    assert_eq!(empty["roster"], json!([]));
    assert_eq!(empty["rules_version"], 1);
    assert_eq!(empty["credits"], 500);
    assert_eq!(
        empty["roles"],
        json!({"goalkeeper": 0, "defender": 0, "midfielder": 0, "forward": 0})
    );
    assert_eq!(empty["complete"], false);

    s.fill(team_id).await;
    let full = s.team(&s.member, team_id).await;
    let roster = full["roster"].as_array().expect("roster");
    assert_eq!(roster.len(), 25);
    assert_eq!(
        roster
            .iter()
            .filter(|entry| entry["role"] == "forward" && entry["price"] == 20)
            .count(),
        6
    );
    assert_eq!(full["credits"], 0);
    assert_eq!(
        full["roles"],
        json!({"goalkeeper": 3, "defender": 8, "midfielder": 8, "forward": 6})
    );
    assert_eq!(full["complete"], true);

    let sold = roster
        .iter()
        .find(|entry| entry["role"] == "forward")
        .and_then(|entry| entry["player_id"].as_str())
        .expect("a forward");
    let released = s.release(&s.owner, team_id, sold).await;
    assert_eq!(released.status(), StatusCode::NO_CONTENT);
    let mut richer = classic();
    richer["roster"]["budget"] = json!(600);
    s.publish(richer).await;
    let after = s.team(&s.member, team_id).await;
    assert_eq!(after["roster"].as_array().expect("roster").len(), 24);
    assert_eq!(after["roles"]["forward"], 5);
    assert_eq!(after["complete"], false);
    assert_eq!(after["rules_version"], 2, "the newest version");
    assert_eq!(
        after["credits"],
        600 - 25 * 20 + 10,
        "a released player costs their price less the refund, half under Classic"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_owner_creates_teams_for_members_and_lists_them(pool: PgPool) {
    let s = setup(pool).await;
    let refused = assert_problem(
        s.create(
            &s.member,
            json!({"name": "Real Mario", "member_id": s.league.member_id}),
        )
        .await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(
        refused["detail"],
        "the caller's role in the league does not allow this"
    );
    let response = s
        .create(
            &s.owner,
            json!({"name": "Luigi United", "member_id": s.luigi_member}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let luigis = json(response).await;
    assert_eq!(luigis["member_id"], s.luigi_member.to_string());
    let response = s.create(&s.owner, json!({"name": "Real Mario"})).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let marios = json(response).await;
    assert_eq!(marios["member_id"], s.league.member_id.to_string());

    let response = s.call(Method::GET, &s.teams, &s.member, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(json(response).await, json!({"teams": [luigis, marios]}));
    let rest = s
        .call(
            Method::GET,
            &format!("{}?after={}", s.teams, luigis["id"].as_str().expect("id")),
            &s.member,
            None,
        )
        .await;
    assert_eq!(json(rest).await, json!({"teams": [marios]}));
    assert_problem(
        s.call(
            Method::GET,
            &format!("{}?after=x", s.teams),
            &s.member,
            None,
        )
        .await,
        StatusCode::BAD_REQUEST,
    )
    .await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn only_the_league_sees_its_teams(pool: PgPool) {
    let s = setup(pool).await;
    let created = json(s.create(&s.member, json!({"name": "Luigi United"})).await).await;
    let team = format!("{}/{}", s.teams, created["id"].as_str().expect("id"));
    assert_problem(
        s.create(&s.outsider, json!({"name": "Peach FC"})).await,
        StatusCode::NOT_FOUND,
    )
    .await;
    for uri in [&s.teams, &team] {
        assert_problem(
            s.call(Method::GET, uri, &s.outsider, None).await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
    let elsewhere = format!("/v1/leagues/{}/seasons/{MISSING}/teams", s.league.id);
    for uri in [
        elsewhere.clone(),
        format!("{}/{MISSING}", s.teams),
        format!("{}/x", s.teams),
    ] {
        assert_problem(
            s.call(Method::GET, &uri, &s.owner, None).await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
    assert_problem(
        s.call(
            Method::POST,
            &elsewhere,
            &s.owner,
            Some(json!({"name": "Real Mario"})),
        )
        .await,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_problem(
        s.create(&s.owner, json!({"name": "Nobody FC", "member_id": MISSING}))
            .await,
        StatusCode::NOT_FOUND,
    )
    .await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn names_and_scopes_are_checked(pool: PgPool) {
    let s = setup(pool).await;
    for name in ["", "   ", &"x".repeat(41)] {
        assert_problem(
            s.create(&s.member, json!({"name": name})).await,
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    let client = s.app.public_client().await;
    let reader = access_token(&s.app, &client, "luigi@example.it", "leagues:read").await;
    assert_eq!(
        s.create(&reader, json!({"name": "Luigi United"}))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        s.call(Method::GET, &s.teams, &reader, None).await.status(),
        StatusCode::OK
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_owner_records_a_purchase_and_the_team_counts_it(pool: PgPool) {
    let s = setup(pool).await;
    let team = json(s.create(&s.member, json!({"name": "Luigi United"})).await).await;
    let team_id = team["id"].as_str().expect("id");
    let lautaro = s.sign("Lautaro", "forward").await;
    let response = s
        .buy(
            &s.owner,
            team_id,
            json!({"player_id": lautaro, "price": 120}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let entry = json(response).await;
    assert_eq!(entry["player_id"], lautaro.to_string());
    assert_eq!(entry["role"], "forward");
    assert_eq!(entry["price"], 120);
    assert!(entry["acquired_at"].is_string());

    let read = s.team(&s.member, team_id).await;
    assert_eq!(read["roster"], json!([entry]));
    assert_eq!(read["credits"], 500 - 120);
    assert_eq!(
        read["roles"],
        json!({"goalkeeper": 0, "defender": 0, "midfielder": 0, "forward": 1})
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_purchase_takes_the_role_the_season_lists(pool: PgPool) {
    let s = setup(pool).await;
    let created = json(s.create(&s.owner, json!({"name": "Real Mario"})).await).await;
    let team = created["id"].as_str().expect("id");
    for name in [
        "later", "earlier", "same day", "undated", "one club", "gone",
    ] {
        s.sign(name, "defender").await;
    }
    sqlx::raw_sql(
        "INSERT INTO clubs (name, source, source_id, licence)
         VALUES ('Milan', 'wikidata', 'Q1543', 'CC0-1.0');
         INSERT INTO season_clubs (season_id, club_id, source, licence)
         SELECT seasons.id, clubs.id, 'wikidata', 'CC0-1.0' FROM seasons, clubs
         WHERE clubs.name = 'Milan';
         UPDATE squad_members SET joined_on = '2026-09-02' FROM players
         WHERE players.id = player_id AND players.name IN ('later', 'earlier', 'same day');
         INSERT INTO squad_members (season_id, club_id, player_id, role, joined_on, revision_id,
                                    source, licence)
         SELECT seasons.id, clubs.id, players.id, 'forward', joined.day::date, 2, 'wikidata',
                'CC0-1.0'
         FROM seasons, clubs, players
              JOIN (VALUES ('later', '2026-09-03'), ('earlier', '2026-09-01'),
                           ('same day', '2026-09-02'), ('undated', NULL)) AS joined (name, day)
                   ON joined.name = players.name
         WHERE clubs.name = 'Milan';
         UPDATE squad_members SET left_on = '2026-09-04' FROM players
         WHERE players.id = player_id AND players.name = 'gone';",
    )
    .execute(s.app.db.write())
    .await
    .expect("Milan's squad");
    let season = s.app.get("/v1/seasons", None).await;
    let season = json(season).await["seasons"][0]["id"].clone();
    let uri = format!("/v1/seasons/{}/players", season.as_str().expect("id"));
    let listed = json(s.app.get(&uri, None).await).await;
    let listed = listed["players"].as_array().expect("players");
    assert_eq!(listed.len(), 6);

    for player in listed {
        let name = player["name"].as_str().expect("name");
        match name {
            "later" => assert_eq!(player["role"], "forward"),
            "earlier" => assert_eq!(player["role"], "defender"),
            _ => {}
        }
        let body = json!({"player_id": player["id"], "price": 1});
        let response = s.buy(&s.owner, team, body).await;
        if name == "gone" {
            assert_eq!(player["left_on"], "2026-09-04");
            assert_problem(response, StatusCode::BAD_REQUEST).await;
        } else {
            assert_eq!(response.status(), StatusCode::CREATED, "{name}");
            assert_eq!(json(response).await["role"], player["role"], "{name}");
        }
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_refused_purchase_says_which_rule_it_breaks(pool: PgPool) {
    let s = setup(pool).await;
    let luigis = json(s.create(&s.member, json!({"name": "Luigi United"})).await).await;
    let luigis = luigis["id"].as_str().expect("id");
    let marios = json(s.create(&s.owner, json!({"name": "Real Mario"})).await).await;
    let marios = marios["id"].as_str().expect("id");
    let lautaro = s.sign("Lautaro", "forward").await;
    let refused = async |team_id: &str, body: Value, status: StatusCode| {
        assert_problem(s.buy(&s.owner, team_id, body).await, status).await["detail"].clone()
    };

    for price in [0, -5] {
        assert_eq!(
            refused(
                luigis,
                json!({"player_id": lautaro, "price": price}),
                StatusCode::BAD_REQUEST
            )
            .await,
            "a player costs at least 1 credit"
        );
    }
    for price in [json!(1.5), json!("1"), json!(2_147_483_648_i64)] {
        refused(
            luigis,
            json!({"player_id": lautaro, "price": price}),
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    assert_eq!(
        refused(
            luigis,
            json!({"player_id": MISSING, "price": 1}),
            StatusCode::BAD_REQUEST
        )
        .await,
        "the player is not in the season's squads"
    );
    // Classic gives 500 credits for 25 places, so the first player costs at most 476.
    assert_eq!(
        refused(
            luigis,
            json!({"player_id": lautaro, "price": 477}),
            StatusCode::CONFLICT
        )
        .await,
        "the team cannot pay that and keep 1 credit for each place still empty"
    );

    for name in ["Sommer", "Martinez", "Di Gennaro"] {
        let keeper = s.sign(name, "goalkeeper").await;
        let response = s
            .buy(&s.owner, luigis, json!({"player_id": keeper, "price": 1}))
            .await;
        assert_eq!(response.status(), StatusCode::CREATED);
    }
    let fourth = s.sign("Calligaris", "goalkeeper").await;
    assert_eq!(
        refused(
            luigis,
            json!({"player_id": fourth, "price": 1}),
            StatusCode::CONFLICT
        )
        .await,
        "the roster holds as many goalkeepers as the rules allow"
    );

    let mut richer = classic();
    richer["roster"]["budget"] = json!(600);
    s.publish(richer).await;
    let response = s
        .buy(
            &s.owner,
            luigis,
            json!({"player_id": lautaro, "price": 477}),
        )
        .await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "judged under the newest rules"
    );
    assert_eq!(
        refused(
            marios,
            json!({"player_id": lautaro, "price": 1}),
            StatusCode::CONFLICT
        )
        .await,
        "a team of the league season already holds the player"
    );
    let read = s.team(&s.owner, luigis).await;
    assert_eq!(read["credits"], 600 - 3 - 477);
    assert_eq!(read["roster"].as_array().expect("roster").len(), 4);
    assert_eq!(s.team(&s.owner, marios).await["roster"], json!([]));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_full_roster_takes_no_one(pool: PgPool) {
    let s = setup(pool).await;
    let team = json(s.create(&s.member, json!({"name": "Luigi United"})).await).await;
    let team_id = team["id"].as_str().expect("id");
    s.fill(team_id).await;
    let extra = s.sign("Lautaro", "forward").await;
    let refused = assert_problem(
        s.buy(&s.owner, team_id, json!({"player_id": extra, "price": 1}))
            .await,
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(refused["detail"], "the roster is full");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn only_the_owner_and_admins_record_purchases(pool: PgPool) {
    let s = setup(pool).await;
    let team = json(s.create(&s.member, json!({"name": "Luigi United"})).await).await;
    let team_id = team["id"].as_str().expect("id");
    let lautaro = s.sign("Lautaro", "forward").await;
    let purchase = json!({"player_id": lautaro, "price": 1});

    let refused = assert_problem(
        s.buy(&s.member, team_id, purchase.clone()).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(
        refused["detail"],
        "the caller's role in the league does not allow this"
    );
    assert_problem(
        s.buy(&s.outsider, team_id, purchase.clone()).await,
        StatusCode::NOT_FOUND,
    )
    .await;
    let elsewhere = format!("/v1/leagues/{}/seasons/{MISSING}/teams", s.league.id);
    for uri in [
        format!("{elsewhere}/{team_id}/players"),
        format!("{}/{MISSING}/players", s.teams),
        format!("{}/x/players", s.teams),
        format!(
            "/v1/leagues/{MISSING}/seasons/{}/teams/{team_id}/players",
            s.league_season_id
        ),
    ] {
        assert_problem(
            s.call(Method::POST, &uri, &s.owner, Some(purchase.clone()))
                .await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
    let client = s.app.public_client().await;
    let reader = access_token(&s.app, &client, "mario@example.it", "leagues:read").await;
    assert_eq!(
        s.buy(&reader, team_id, purchase).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(s.team(&s.owner, team_id).await["roster"], json!([]));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn two_purchases_of_one_player_at_once_leave_one_holder(pool: PgPool) {
    let s = setup(pool).await;
    let mario = Uuid::parse_str(claims(&s.owner)["sub"].as_str().expect("sub")).expect("uuid");
    s.app
        .db
        .set_role(mario, s.league.id, s.luigi_member, Role::Admin)
        .await
        .expect("promote")
        .expect("allowed");
    let luigis = json(s.create(&s.member, json!({"name": "Luigi United"})).await).await;
    let luigis = luigis["id"].as_str().expect("id");
    let marios = json(s.create(&s.owner, json!({"name": "Real Mario"})).await).await;
    let marios = marios["id"].as_str().expect("id");
    let lautaro = s.sign("Lautaro", "forward").await;

    let (by_mario, by_luigi) = tokio::join!(
        s.buy(
            &s.owner,
            marios,
            json!({"player_id": lautaro, "price": 120})
        ),
        s.buy(
            &s.member,
            luigis,
            json!({"player_id": lautaro, "price": 121})
        ),
    );
    let mut statuses = [by_mario.status(), by_luigi.status()];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::CREATED, StatusCode::CONFLICT]);
    let loser = if by_mario.status() == StatusCode::CONFLICT {
        by_mario
    } else {
        by_luigi
    };
    assert_eq!(
        assert_problem(loser, StatusCode::CONFLICT).await["detail"],
        "a team of the league season already holds the player"
    );
    let holders: Vec<Value> = [
        s.team(&s.owner, marios).await,
        s.team(&s.owner, luigis).await,
    ]
    .into_iter()
    .flat_map(|team| team["roster"].as_array().expect("roster").clone())
    .collect();
    assert_eq!(holders.len(), 1);
    assert_eq!(holders[0]["player_id"], lautaro.to_string());
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_released_player_refunds_half_the_price_under_classic(pool: PgPool) {
    let s = setup(pool).await;
    let luigis = json(s.create(&s.member, json!({"name": "Luigi United"})).await).await;
    let luigis = luigis["id"].as_str().expect("id");
    let marios = json(s.create(&s.owner, json!({"name": "Real Mario"})).await).await;
    let marios = marios["id"].as_str().expect("id");
    let lautaro = s.sign("Lautaro", "forward").await.to_string();
    let thuram = s.sign("Thuram", "forward").await.to_string();
    let buy = async |team_id: &str, player_id: &str, price: i32| {
        s.buy(
            &s.owner,
            team_id,
            json!({"player_id": player_id, "price": price}),
        )
        .await
    };
    assert_eq!(
        buy(luigis, &lautaro, 475).await.status(),
        StatusCode::CREATED
    );

    let released = s.release(&s.owner, luigis, &lautaro).await;
    assert_eq!(released.status(), StatusCode::NO_CONTENT);
    let read = s.team(&s.member, luigis).await;
    assert_eq!(read["roster"], json!([]));
    assert_eq!(read["roles"]["forward"], 0);
    // 475 paid, 237 back: half of it rounded down.
    assert_eq!(read["credits"], 500 - 475 + 237);

    // 262 credits for 25 empty places: the next player costs at most 262 - 24.
    let refused = assert_problem(buy(luigis, &thuram, 239).await, StatusCode::CONFLICT).await;
    assert_eq!(
        refused["detail"],
        "the team cannot pay that and keep 1 credit for each place still empty"
    );
    assert_eq!(
        buy(luigis, &thuram, 238).await.status(),
        StatusCode::CREATED
    );
    assert_eq!(s.team(&s.member, luigis).await["credits"], 24);

    assert_eq!(
        buy(marios, &lautaro, 30).await.status(),
        StatusCode::CREATED,
        "back in the pool"
    );
    let not_held = assert_problem(
        s.release(&s.owner, luigis, &lautaro).await,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(not_held["detail"], "the team does not hold the player");
    assert_eq!(s.team(&s.owner, marios).await["credits"], 500 - 30);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn refunds_follow_the_newest_rules(pool: PgPool) {
    let s = setup(pool).await;
    let luigis = json(s.create(&s.member, json!({"name": "Luigi United"})).await).await;
    let luigis = luigis["id"].as_str().expect("id");
    let refunding = |percent: u8| {
        let mut rules = classic();
        rules["releases"] = json!({"refund_percent": percent});
        rules
    };
    let mut version_1 = classic();
    version_1["schema_version"] = json!(1);
    let document = version_1.as_object_mut().expect("object");
    document.remove("releases");
    document.remove("tie_breakers");
    let lineup = version_1["lineup"].as_object_mut().expect("object");
    lineup.remove("visibility");
    lineup.remove("missing");
    let mut credits = 500;
    for (n, (rules, refunded)) in [
        (refunding(0), 0),
        (refunding(100), 120),
        (version_1, 0),
        (refunding(33), 39),
    ]
    .into_iter()
    .enumerate()
    {
        s.publish(rules.clone()).await;
        let player = s.sign(&format!("Player {n}"), "midfielder").await;
        let bought = s
            .buy(&s.owner, luigis, json!({"player_id": player, "price": 120}))
            .await;
        assert_eq!(bought.status(), StatusCode::CREATED);
        let released = s.release(&s.owner, luigis, &player.to_string()).await;
        assert_eq!(released.status(), StatusCode::NO_CONTENT);
        credits += refunded - 120;
        assert_eq!(
            s.team(&s.owner, luigis).await["credits"],
            credits,
            "{rules}"
        );
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn only_the_owner_and_admins_release_players(pool: PgPool) {
    let s = setup(pool).await;
    let team = json(s.create(&s.member, json!({"name": "Luigi United"})).await).await;
    let team_id = team["id"].as_str().expect("id");
    let lautaro = s.sign("Lautaro", "forward").await;
    let bought = s
        .buy(
            &s.owner,
            team_id,
            json!({"player_id": lautaro, "price": 10}),
        )
        .await;
    assert_eq!(bought.status(), StatusCode::CREATED);
    let lautaro = lautaro.to_string();

    let refused = assert_problem(
        s.release(&s.member, team_id, &lautaro).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(
        refused["detail"],
        "the caller's role in the league does not allow this"
    );
    assert_problem(
        s.release(&s.outsider, team_id, &lautaro).await,
        StatusCode::NOT_FOUND,
    )
    .await;
    let elsewhere = format!("/v1/leagues/{}/seasons/{MISSING}/teams", s.league.id);
    for uri in [
        format!("{elsewhere}/{team_id}/players/{lautaro}"),
        format!("{}/{MISSING}/players/{lautaro}", s.teams),
        format!("{}/x/players/{lautaro}", s.teams),
        format!("{}/{team_id}/players/x", s.teams),
        format!("{}/{team_id}/players/{MISSING}", s.teams),
        format!(
            "/v1/leagues/{MISSING}/seasons/{}/teams/{team_id}/players/{lautaro}",
            s.league_season_id
        ),
    ] {
        assert_problem(
            s.call(Method::DELETE, &uri, &s.owner, None).await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
    let client = s.app.public_client().await;
    let reader = access_token(&s.app, &client, "mario@example.it", "leagues:read").await;
    assert_eq!(
        s.release(&reader, team_id, &lautaro).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        s.team(&s.owner, team_id).await["roster"]
            .as_array()
            .expect("roster")
            .len(),
        1
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_trade_swaps_players_and_each_keeps_its_price(pool: PgPool) {
    let s = setup(pool).await;
    let luigis = json(s.create(&s.member, json!({"name": "Luigi United"})).await).await;
    let luigis = luigis["id"].as_str().expect("id");
    let marios = json(s.create(&s.owner, json!({"name": "Real Mario"})).await).await;
    let marios = marios["id"].as_str().expect("id");
    let lautaro = s.sign("Lautaro", "forward").await.to_string();
    let barella = s.sign("Barella", "midfielder").await.to_string();
    for (team_id, player_id) in [(luigis, &lautaro), (marios, &barella)] {
        let bought = s
            .buy(
                &s.owner,
                team_id,
                json!({"player_id": player_id, "price": 40}),
            )
            .await;
        assert_eq!(bought.status(), StatusCode::CREATED);
    }

    let response = s
        .trade(
            &s.owner,
            json!({"teams": [luigis, marios], "players": [lautaro, barella]}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let mut moved = json(response).await["players"]
        .as_array()
        .expect("players")
        .clone();
    moved.sort_by_key(|entry| entry["team_id"] == luigis);
    for entry in &mut moved {
        assert!(entry["acquired_at"].is_string());
        entry.as_object_mut().expect("entry").remove("acquired_at");
    }
    assert_eq!(
        moved,
        [
            json!({"team_id": marios, "player_id": lautaro, "role": "forward", "price": 40}),
            json!({"team_id": luigis, "player_id": barella, "role": "midfielder", "price": 40}),
        ]
    );
    let luigis_read = s.team(&s.member, luigis).await;
    let marios_read = s.team(&s.member, marios).await;
    assert_eq!(luigis_read["roster"][0]["player_id"], barella);
    assert_eq!(marios_read["roster"][0]["player_id"], lautaro);
    for (read, roles) in [
        (
            &luigis_read,
            json!({"goalkeeper": 0, "defender": 0, "midfielder": 1, "forward": 0}),
        ),
        (
            &marios_read,
            json!({"goalkeeper": 0, "defender": 0, "midfielder": 0, "forward": 1}),
        ),
    ] {
        assert_eq!(read["roster"].as_array().expect("roster").len(), 1);
        assert_eq!(read["roles"], roles);
        assert_eq!(read["credits"], 460, "the same price both ways");
    }

    let thuram = s.sign("Thuram", "forward").await.to_string();
    let bought = s
        .buy(&s.owner, luigis, json!({"player_id": thuram, "price": 100}))
        .await;
    assert_eq!(bought.status(), StatusCode::CREATED);
    let response = s
        .trade(
            &s.owner,
            json!({"teams": [marios, luigis], "players": [thuram]}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(
        s.team(&s.member, luigis).await["credits"],
        460,
        "the old team gets the whole price back"
    );
    assert_eq!(
        s.team(&s.member, marios).await["credits"],
        360,
        "the new team pays it"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_trade_that_breaks_a_roster_rule_names_the_team_and_writes_nothing(pool: PgPool) {
    let s = setup(pool).await;
    let luigis = json(s.create(&s.member, json!({"name": "Luigi United"})).await).await;
    let luigis = luigis["id"].as_str().expect("id");
    s.fill(luigis).await;
    let marios = json(s.create(&s.owner, json!({"name": "Real Mario"})).await).await;
    let marios = marios["id"].as_str().expect("id");
    let lautaro = s.sign("Lautaro", "forward").await.to_string();
    let bought = s
        .buy(
            &s.owner,
            marios,
            json!({"player_id": lautaro, "price": 470}),
        )
        .await;
    assert_eq!(bought.status(), StatusCode::CREATED);
    let luigis_before = s.team(&s.owner, luigis).await;
    let marios_before = s.team(&s.owner, marios).await;
    let held = |role: &str| -> String {
        luigis_before["roster"]
            .as_array()
            .expect("roster")
            .iter()
            .find(|entry| entry["role"] == role)
            .and_then(|entry| entry["player_id"].as_str())
            .expect("held")
            .to_owned()
    };
    let (midfielder, forward) = (held("midfielder"), held("forward"));

    for (teams, players, detail) in [
        (
            [luigis, marios],
            vec![&lautaro, &midfielder],
            format!("the trade leaves team {luigis} with more forwards than the rules allow"),
        ),
        (
            [luigis, marios],
            vec![&lautaro],
            format!("the trade leaves team {luigis} with more players than a roster holds"),
        ),
        // 30 credits less a forward's 20 leave 10 for 23 empty places.
        (
            [marios, luigis],
            vec![&forward],
            format!(
                "the trade leaves team {marios} with less than 1 credit for each place still empty"
            ),
        ),
    ] {
        let refused = assert_problem(
            s.trade(&s.owner, json!({"teams": teams, "players": players}))
                .await,
            StatusCode::CONFLICT,
        )
        .await;
        assert_eq!(refused["detail"], detail);
    }
    assert_eq!(s.team(&s.owner, luigis).await, luigis_before);
    assert_eq!(s.team(&s.owner, marios).await, marios_before);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_trade_needs_two_teams_of_the_league_and_players_they_hold(pool: PgPool) {
    let s = setup(pool).await;
    let luigis = json(s.create(&s.member, json!({"name": "Luigi United"})).await).await;
    let luigis = luigis["id"].as_str().expect("id");
    let marios = json(s.create(&s.owner, json!({"name": "Real Mario"})).await).await;
    let marios = marios["id"].as_str().expect("id");
    let lautaro = s.sign("Lautaro", "forward").await.to_string();
    let bought = s
        .buy(&s.owner, luigis, json!({"player_id": lautaro, "price": 10}))
        .await;
    assert_eq!(bought.status(), StatusCode::CREATED);

    for (body, detail) in [
        (
            json!({"teams": [luigis, luigis], "players": [lautaro]}),
            Some("a trade is between two different teams".to_owned()),
        ),
        (
            json!({"teams": [luigis, marios], "players": []}),
            Some("a trade moves at least one player".to_owned()),
        ),
        (
            json!({"teams": [luigis, marios], "players": [lautaro, MISSING]}),
            Some(format!("neither team holds player {MISSING}")),
        ),
        (json!({"teams": [luigis], "players": [lautaro]}), None),
        (
            json!({"teams": [luigis, marios, luigis], "players": [lautaro]}),
            None,
        ),
        (json!({"teams": [luigis, "x"], "players": [lautaro]}), None),
    ] {
        let refused = assert_problem(
            s.trade(&s.owner, body.clone()).await,
            StatusCode::BAD_REQUEST,
        )
        .await;
        if let Some(detail) = detail {
            assert_eq!(refused["detail"], detail, "{body}");
        }
    }

    let trade = json!({"teams": [luigis, marios], "players": [lautaro]});
    let refused = assert_problem(
        s.trade(&s.member, trade.clone()).await,
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(
        refused["detail"],
        "the caller's role in the league does not allow this"
    );
    assert_problem(
        s.trade(&s.outsider, trade.clone()).await,
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_problem(
        s.trade(
            &s.owner,
            json!({"teams": [luigis, MISSING], "players": [lautaro]}),
        )
        .await,
        StatusCode::NOT_FOUND,
    )
    .await;
    for uri in [
        format!("/v1/leagues/{}/seasons/{MISSING}/trades", s.league.id),
        format!(
            "/v1/leagues/{MISSING}/seasons/{}/trades",
            s.league_season_id
        ),
        format!("/v1/leagues/{}/seasons/x/trades", s.league.id),
    ] {
        assert_problem(
            s.call(Method::POST, &uri, &s.owner, Some(trade.clone()))
                .await,
            StatusCode::NOT_FOUND,
        )
        .await;
    }
    let client = s.app.public_client().await;
    let reader = access_token(&s.app, &client, "mario@example.it", "leagues:read").await;
    assert_eq!(
        s.trade(&reader, trade).await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        s.team(&s.owner, luigis).await["roster"][0]["player_id"],
        lautaro
    );
    assert_eq!(s.team(&s.owner, marios).await["roster"], json!([]));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_member_who_leaves_puts_their_players_back_and_their_team_stays_readable(pool: PgPool) {
    let s = setup(pool).await;
    let luigis = json(s.create(&s.member, json!({"name": "Luigi United"})).await).await;
    let luigis = luigis["id"].as_str().expect("id");
    let marios = json(s.create(&s.owner, json!({"name": "Real Mario"})).await).await;
    let marios = marios["id"].as_str().expect("id");
    let lautaro = s.sign("Lautaro", "forward").await;
    let barella = s.sign("Barella", "midfielder").await;
    for (player_id, price) in [(lautaro, 120), (barella, 30)] {
        let bought = s
            .buy(
                &s.owner,
                luigis,
                json!({"player_id": player_id, "price": price}),
            )
            .await;
        assert_eq!(bought.status(), StatusCode::CREATED);
    }

    let left = s
        .call(
            Method::DELETE,
            &format!("/v1/leagues/{}/members/{}", s.league.id, s.luigi_member),
            &s.member,
            None,
        )
        .await;
    assert_eq!(left.status(), StatusCode::NO_CONTENT);

    let read = s.team(&s.owner, luigis).await;
    assert_eq!(read["member_id"], s.luigi_member.to_string());
    assert_eq!(read["roster"], json!([]));
    assert_eq!(
        read["roles"],
        json!({"goalkeeper": 0, "defender": 0, "midfielder": 0, "forward": 0})
    );
    assert_eq!(
        read["credits"],
        500 - 120 - 30,
        "players who go back with their member refund nothing"
    );
    let listed = json(s.call(Method::GET, &s.teams, &s.owner, None).await).await;
    let listed: Vec<&str> = listed["teams"]
        .as_array()
        .expect("teams")
        .iter()
        .map(|team| team["id"].as_str().expect("id"))
        .collect();
    assert!(listed.contains(&luigis), "{listed:?}");
    for player_id in [lautaro, barella] {
        let bought = s
            .buy(
                &s.owner,
                marios,
                json!({"player_id": player_id, "price": 1}),
            )
            .await;
        assert_eq!(bought.status(), StatusCode::CREATED, "back in the pool");
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_team_whose_member_left_takes_no_purchase_release_or_trade(pool: PgPool) {
    let s = setup(pool).await;
    let luigis = json(s.create(&s.member, json!({"name": "Luigi United"})).await).await;
    let luigis = luigis["id"].as_str().expect("id");
    let marios = json(s.create(&s.owner, json!({"name": "Real Mario"})).await).await;
    let marios = marios["id"].as_str().expect("id");
    let lautaro = s.sign("Lautaro", "forward").await;
    let barella = s.sign("Barella", "midfielder").await;
    for (team_id, player_id, price) in [(luigis, lautaro, 120), (marios, barella, 30)] {
        let bought = s
            .buy(
                &s.owner,
                team_id,
                json!({"player_id": player_id, "price": price}),
            )
            .await;
        assert_eq!(bought.status(), StatusCode::CREATED);
    }
    let removed = s
        .call(
            Method::DELETE,
            &format!("/v1/leagues/{}/members/{}", s.league.id, s.luigi_member),
            &s.owner,
            None,
        )
        .await;
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);

    let frozen = format!("the member who plays team {luigis} has left the league");
    for response in [
        s.buy(&s.owner, luigis, json!({"player_id": lautaro, "price": 1}))
            .await,
        s.release(&s.owner, luigis, &lautaro.to_string()).await,
        s.trade(
            &s.owner,
            json!({"teams": [marios, luigis], "players": [barella]}),
        )
        .await,
    ] {
        let refused = assert_problem(response, StatusCode::CONFLICT).await;
        assert_eq!(refused["detail"], frozen);
    }
    let luigis_team = s.team(&s.owner, luigis).await;
    assert_eq!(luigis_team["roster"], json!([]));
    assert_eq!(luigis_team["credits"], 500 - 120);
    let marios_team = s.team(&s.owner, marios).await;
    assert_eq!(marios_team["roster"][0]["player_id"], barella.to_string());
    assert_eq!(marios_team["credits"], 500 - 30, "nothing written");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_member_who_rejoins_starts_a_new_team_and_the_old_one_stays(pool: PgPool) {
    let s = setup(pool).await;
    let sub =
        |token: &str| Uuid::parse_str(claims(token)["sub"].as_str().expect("sub")).expect("uuid");
    let old = json(s.create(&s.member, json!({"name": "Luigi United"})).await).await;
    let old = old["id"].as_str().expect("id");
    let removed = s
        .call(
            Method::DELETE,
            &format!("/v1/leagues/{}/members/{}", s.league.id, s.luigi_member),
            &s.owner,
            None,
        )
        .await;
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    s.app
        .db
        .create_invite(
            sub(&s.owner),
            s.league.id,
            &[2; 32],
            std::time::Duration::from_hours(1),
            None,
        )
        .await
        .expect("invite")
        .expect("allowed");
    let Joined::Joined(rejoined) = s
        .app
        .db
        .accept_invite(&[2; 32], sub(&s.member), "Luigi")
        .await
        .expect("rejoin")
    else {
        panic!("not rejoined");
    };

    assert_problem(
        s.create(
            &s.owner,
            json!({"name": "Luigi City", "member_id": s.luigi_member}),
        )
        .await,
        StatusCode::NOT_FOUND,
    )
    .await;
    let response = s.create(&s.member, json!({"name": "Luigi City"})).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let new = json(response).await;
    assert_eq!(new["member_id"], rejoined.member_id.to_string());

    let kept = s.team(&s.member, old).await;
    assert_eq!(kept["name"], "Luigi United");
    assert_eq!(kept["member_id"], s.luigi_member.to_string());
    let listed = json(s.call(Method::GET, &s.teams, &s.member, None).await).await;
    let listed: Vec<&str> = listed["teams"]
        .as_array()
        .expect("teams")
        .iter()
        .map(|team| team["id"].as_str().expect("id"))
        .collect();
    assert_eq!(listed, [old, new["id"].as_str().expect("id")]);
}
