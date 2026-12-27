mod common;
mod league;

use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use common::{access_token, assert_problem, json, text};
use fantasma_api::Limits;
use league::many::league;
use league::played::{a_played_league, each, list, versions};
use league::{Setup, classic, setup};
use serde_json::{Value, json};
use sqlx::PgPool;

const IMPORT: &str = "/v1/leagues/import";
const REFUSED: StatusCode = StatusCode::UNPROCESSABLE_ENTITY;
const PATIENT: Duration = Duration::from_secs(60);

fn posted(uri: &str, token: &str, body: impl Into<Body>) -> Request<Body> {
    Request::post(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(body.into())
        .expect("request")
}

/// The file without what only its server can say.
fn portable(file: &Value) -> Value {
    let mut file = file.clone();
    for field in ["exported_at", "exported_from"] {
        assert!(file[field].take().is_string(), "{field}");
    }
    for member in file["members"].as_array_mut().expect("members") {
        member["role"] = Value::Null;
    }
    file
}

/// Only what `edit` changes.
fn edited(file: &Value, edit: impl FnOnce(&mut Value)) -> Value {
    let mut file = file.clone();
    edit(&mut file);
    file
}

/// Where the league and its first season are.
struct Moved {
    league: String,
    season: String,
}

impl Setup {
    async fn import(&self, token: &str, query: &str, file: &Value) -> Response {
        self.call(
            Method::POST,
            &format!("{IMPORT}{query}"),
            token,
            Some(file.clone()),
        )
        .await
    }

    /// Imports the file as Mario's seat.
    async fn moved(&self, token: &str, file: &Value) -> Moved {
        let response = self.import(token, "?seat=m1", file).await;
        let status = response.status();
        let body = text(response).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let league: Value = serde_json::from_str(&body).expect("league");
        let league = format!("/v1/leagues/{}", league["id"].as_str().expect("id"));
        let seasons = self.get(token, &format!("{league}/seasons")).await;
        let season = seasons["seasons"][0]["id"].as_str().expect("season");
        Moved {
            season: format!("{league}/seasons/{season}"),
            league,
        }
    }

    async fn export_of(&self, token: &str, league: &str) -> Value {
        self.get(token, &format!("{league}/export")).await
    }

    /// What the season has at `path`, with the names of the teams for their ids.
    async fn by_name(&self, token: &str, season: &str, path: &str) -> Value {
        let teams = self.get(token, &format!("{season}/teams")).await;
        let mut body = self
            .get(token, &format!("{season}/{path}"))
            .await
            .to_string();
        for team in list(&teams["teams"]) {
            let [id, name] = ["id", "name"].map(|field| team[field].as_str().expect(field));
            body = body.replace(id, name);
        }
        serde_json::from_str(&body).expect("json")
    }

    /// Why the import was refused.
    async fn unfit(&self, query: &str, file: &Value) -> String {
        let response = self.import(&self.outsider, query, file).await;
        let detail = assert_problem(response, REFUSED).await["detail"].clone();
        detail.as_str().expect("detail").to_owned()
    }

    async fn count(&self, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(&self.pool)
            .await
            .expect("count")
    }

    /// The rows of the football registry and of everything a league has.
    async fn rows(&self) -> Vec<i64> {
        let mut rows = Vec::new();
        for table in [
            "competitions",
            "seasons",
            "matchdays",
            "players",
            "leagues",
            "league_imports",
            "league_members",
            "league_seasons",
            "league_rules",
            "teams",
            "roster_entries",
            "lineups",
            "scoring_runs",
            "team_scores",
            "league_competitions",
            "league_competition_rounds",
            "league_competition_matches",
            "league_competition_results",
        ] {
            rows.push(self.count(table).await);
        }
        rows
    }
}

/// Groups, byes, ties over two legs, a team at rest, a corrected matchday that gives a tie another
/// winner after the next round was drawn, a member who left, one who deleted their account and
/// players released by a team that stays.
#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_league_moves_with_its_whole_history(pool: PgPool) {
    let l = league(pool, 5).await;
    let s = &l.s;
    let groups = json!({"count": 2, "legs": 1, "qualifiers": 1});
    s.compete(l.cup(1, &groups, &[2, 3, 4, 5])).await;
    let mut with_byes = l.cup(2, &Value::Null, &[2, 3, 4, 5, 6, 7]);
    with_byes["name"] = json!("Coppa con bye");
    s.compete(with_byes).await;
    let seeds = l.seeds(5);
    let championship = json!({
        "name": "Campionato",
        "format": {"kind": "championship"},
        "rounds": [
            {"matchday": 2, "matches": [
                {"home_team_id": seeds[0], "away_team_id": seeds[1]},
                {"home_team_id": seeds[2], "away_team_id": seeds[3]},
            ]},
            {"matchday": 9, "matches": [
                {"home_team_id": seeds[1], "away_team_id": seeds[0]},
            ]},
        ],
    });
    s.compete(championship).await;
    s.compete(json!({
        "name": "Formula 1",
        "format": {"kind": "formula_one", "points": [10, 6]},
        "matchdays": [2, 3],
    }))
    .await;
    s.publish_rules(4, classic()).await;
    let totals = [7200, 6600, 6000, 6700, 7800];
    for matchday in 2..=5 {
        l.score(matchday, &totals).await;
    }
    l.correct(3, &[6000, 7900, 7800, 6100, 6000]).await;
    let release = format!(
        "{}/teams/{}/players/{}",
        s.season, s.marios.id, s.marios.players[24]
    );
    let released = s.call(Method::DELETE, &release, &s.owner, None).await;
    assert_eq!(released.status(), StatusCode::NO_CONTENT);
    s.delete_luigis_account().await;
    let toad: String =
        sqlx::query_scalar("SELECT id::text FROM league_members WHERE display_name = 'Toad 2'")
            .fetch_one(&s.pool)
            .await
            .expect("toad");
    let toad = format!("{}/members/{toad}", s.league);
    let removed = s.call(Method::DELETE, &toad, &s.owner, None).await;
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);

    let file = s.exported(&s.owner).await;
    let bracket = &file["seasons"][0]["competitions"][1]["rounds"];
    assert_eq!(bracket[0]["matches"][0].get("away"), None, "a bye");
    let left: Vec<_> = list(&file["members"])
        .iter()
        .filter(|member| member.get("left_at").is_some())
        .collect();
    assert_eq!(left.len(), 2);
    let before = s.rows().await;

    let response = s.import(&s.outsider, "?seat=m1", &file).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let league = json(response).await;
    assert_eq!(league["name"], "Fantacalcio del bar");
    assert_eq!(league["role"], "owner");
    assert_eq!(league["created_at"], file["league"]["created_at"]);
    assert!(league["imported_at"].is_string());
    let original = s.get(&s.owner, &s.league).await;
    assert_eq!(original.get("imported_at"), None);

    let id = league["id"].as_str().expect("id");
    let league = format!("/v1/leagues/{id}");
    let copy = s.export_of(&s.outsider, &league).await;
    assert_eq!(portable(&copy), portable(&file));
    assert_eq!(
        each(&copy["members"], "role"),
        ["owner", "member", "member", "member", "member", "member"]
    );
    let after = s.rows().await;
    assert_eq!(after[..4], before[..4], "the registry");
    let twice: Vec<i64> = before.iter().map(|rows| rows * 2).collect();
    assert_eq!(after[6..], twice[6..], "the league");

    let seasons = s.get(&s.outsider, &format!("{league}/seasons")).await;
    let season = seasons["seasons"][0]["id"].as_str().expect("id");
    let season = format!("{league}/seasons/{season}");
    let copies = s.get(&s.outsider, &format!("{season}/competitions")).await;
    let copies = each(&copies["competitions"], "id");
    let originals = s.get(&s.owner, &s.competitions()).await;
    let originals = each(&originals["competitions"], "id");
    assert_eq!(copies.len(), 4);
    let mut derived = vec![("standings".to_owned(), "standings".to_owned())];
    for (path, competitions) in [("table", &[0, 2, 3][..]), ("rounds", &[0, 1, 2, 3])] {
        for n in competitions {
            let of =
                |ids: &[Value]| format!("competitions/{}/{path}", ids[*n].as_str().expect("id"));
            derived.push((of(&originals), of(&copies)));
        }
    }
    for (original, copy) in derived {
        assert_eq!(
            s.by_name(&s.outsider, &season, &copy).await,
            s.by_name(&s.owner, &s.season, &original).await,
            "{original}"
        );
    }
    let results = format!("{season}/matchdays/3/results");
    let results = s.get(&s.outsider, &results).await;
    assert_eq!(results["run"]["version"], 2);
    assert_eq!(results["run"]["imported"], true);
    let changes = s
        .get(&s.outsider, &format!("{league}/changes?after=0"))
        .await;
    assert_eq!(changes["changes"], json!([]));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_matchday_corrected_a_thousand_times_moves(pool: PgPool) {
    const CORRECTIONS: usize = 1000;
    let s = a_played_league(pool).await;
    let file = edited(&s.exported(&s.owner).await, |file| {
        file["seasons"][0]["withheld_lineups"] = json!([]);
        let runs = file["seasons"][0]["runs"].as_array_mut().expect("runs");
        let newest = runs.pop().expect("a run");
        let first = newest["version"].as_u64().expect("version");
        runs.extend((first..).take(CORRECTIONS).map(|version| {
            edited(&newest, |run| {
                run["version"] = json!(version);
                run["scores"][0]["lineup"]["places"][0] = Value::Null;
            })
        }));
    });

    let moved = s.moved(&s.outsider, &file).await;
    let copy = s.export_of(&s.outsider, &moved.league).await;
    assert!(portable(&copy) == portable(&file), "the copy differs");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn what_the_file_withholds_is_all_the_league_loses(pool: PgPool) {
    let s = a_played_league(pool).await;
    s.starts_in(2, 24).await;
    let file = s.exported(&s.owner).await;
    s.starts_in(2, -2).await;
    let season = &file["seasons"][0];
    assert_eq!(list(&season["withheld_lineups"]).len(), 2);
    assert_eq!(season["runs"][0]["scores"][1].get("lineup"), None);

    let moved = s.moved(&s.outsider, &file).await;
    let copy = s.export_of(&s.outsider, &moved.league).await;
    let nothing_withheld = edited(&file, |file| {
        file["seasons"][0]["withheld_lineups"] = json!([]);
    });
    assert_eq!(portable(&copy), portable(&nothing_withheld));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_same_file_makes_one_league_for_each_account(pool: PgPool) {
    let s = a_played_league(pool).await;
    let file = s.exported(&s.owner).await;
    let (one, two) = tokio::join!(
        s.import(&s.outsider, "?seat=m1", &file),
        s.import(&s.outsider, "?seat=m1", &file)
    );
    let mut statuses = [one.status(), two.status()];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CREATED]);
    let (one, two) = (json(one).await, json(two).await);
    assert_eq!(one, two);
    assert_eq!(s.count("leagues").await, 2);

    // The seat was chosen the first time.
    let again = s.import(&s.outsider, "?seat=m2", &file).await;
    assert_eq!(again.status(), StatusCode::OK);
    assert_eq!(json(again).await, one);

    let theirs = s.import(&s.manager, "?seat=m2", &file).await;
    assert_eq!(theirs.status(), StatusCode::CREATED);
    let theirs = json(theirs).await;
    let members = format!("/v1/leagues/{}/members", theirs["id"].as_str().expect("id"));
    let members = s.get(&s.manager, &members).await;
    let luigi = &members["members"][1];
    assert_eq!([&luigi["display_name"], &luigi["role"]], ["Luigi", "owner"]);
    assert_eq!(luigi["id"], theirs["member_id"]);
    assert_ne!(theirs["id"], one["id"]);
    assert_eq!(theirs["role"], "owner");

    let league = format!("/v1/leagues/{}", one["id"].as_str().expect("id"));
    let deleted = s.call(Method::DELETE, &league, &s.outsider, None).await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    let anew = s.moved(&s.outsider, &file).await;
    assert_ne!(anew.league, league);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn who_handed_over_the_league_and_left_can_import_the_file_again(pool: PgPool) {
    let s = a_played_league(pool).await;
    let file = s.exported(&s.owner).await;
    let first = s.moved(&s.outsider, &file).await;
    let invite = s
        .done(
            Method::POST,
            &format!("{}/invites", first.league),
            &s.outsider,
            json!({}),
        )
        .await;
    let accept = json!({"code": invite["code"], "display_name": "Luigi"});
    let joined = s
        .done(Method::POST, "/v1/invites/accept", &s.manager, accept)
        .await;
    let heir = json!({"member_id": joined["member_id"]});
    let owner = format!("{}/owner", first.league);
    let handed = s.call(Method::POST, &owner, &s.outsider, Some(heir)).await;
    assert!(handed.status().is_success(), "{}", text(handed).await);
    let league = s.get(&s.outsider, &first.league).await;
    let seat = league["member_id"].as_str().expect("member");
    let seat = format!("{}/members/{seat}", first.league);
    let left = s.call(Method::DELETE, &seat, &s.outsider, None).await;
    assert_eq!(left.status(), StatusCode::NO_CONTENT);

    let second = s.moved(&s.outsider, &file).await;
    assert_ne!(second.league, first.league);
    let handed_over = s.get(&s.manager, &first.league).await;
    assert!(handed_over["imported_at"].is_string());
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_import_that_fails_at_the_last_row_leaves_none(pool: PgPool) {
    let s = a_played_league(pool).await;
    let file = s.exported(&s.owner).await;
    let before = s.rows().await;
    sqlx::raw_sql(
        "CREATE FUNCTION full_disk() RETURNS trigger LANGUAGE plpgsql
         AS 'BEGIN RAISE EXCEPTION ''the disk is full''; END';
         CREATE TRIGGER full_disk BEFORE INSERT ON league_competition_results
         FOR EACH ROW EXECUTE FUNCTION full_disk();",
    )
    .execute(&s.pool)
    .await
    .expect("trigger");
    let failed = s.import(&s.outsider, "?seat=m1", &file).await;
    assert_eq!(failed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(s.rows().await, before);
    sqlx::raw_sql("DROP TRIGGER full_disk ON league_competition_results")
        .execute(&s.pool)
        .await
        .expect("trigger");
    s.moved(&s.outsider, &file).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn every_missing_season_and_player_is_listed(pool: PgPool) {
    let s = a_played_league(pool).await;
    let file = s.exported(&s.owner).await;
    let before = s.rows().await;
    let nul = "P1\0";
    let file = edited(&file, |file| {
        file["seasons"][0]["source_id"] = json!("Q404");
        file["players"][3]["source_id"] = json!("P404");
        file["players"][7]["source"] = json!("sportmonks");
        file["players"][9]["source_id"] = json!(nul);
    });
    let response = s.import(&s.outsider, "?seat=m1", &file).await;
    let problem = assert_problem(response, REFUSED).await;
    assert_eq!(
        problem["missing_seasons"],
        json!([{"source": "wikidata", "source_id": "Q404", "name": file["seasons"][0]["name"]}])
    );
    assert_eq!(
        each(&problem["missing_players"], "source_id"),
        [
            json!("P404"),
            file["players"][7]["source_id"].clone(),
            json!(nul)
        ]
    );
    assert_eq!(
        each(&problem["missing_players"], "name"),
        [3, 7, 9].map(|n| file["players"][n]["name"].clone())
    );
    let detail = problem["detail"].as_str().expect("detail");
    assert!(detail.contains("1 of the league's seasons and 3 of its players"));
    assert_eq!(s.rows().await, before);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_imported_matchday_is_scored_again_only_on_request(pool: PgPool) {
    let s = a_played_league(pool).await;
    let file = s.exported(&s.owner).await;
    let moved = s.moved(&s.outsider, &file).await;
    s.follow(&s.outsider, &moved.season).await;
    s.settle().await;
    let results = format!("{}/matchdays/2/results", moved.season);
    let imported = s.get(&s.outsider, &results).await;
    assert_eq!(imported["run"]["version"], 2);
    assert_eq!(imported["run"]["imported"], true);
    assert_eq!(imported["run"].get("fantavoti_set_id"), None);

    let set_id = s.publish(2, 700, &[], true).await;
    s.settle().await;
    let unchanged = s.get(&s.outsider, &results).await;
    assert_eq!(unchanged["run"], imported["run"]);
    assert_eq!(unchanged["final_fantavoti_set_id"], json!(set_id));
    let run = s
        .done(
            Method::POST,
            &format!("{}/matchdays/2/runs", moved.season),
            &s.outsider,
            json!({"fantavoti_set_id": set_id}),
        )
        .await;
    assert_eq!(run["version"], 3, "{run}");
    let scored = s.get(&s.outsider, &results).await;
    assert_eq!(scored["run"]["imported"], false);
    assert_eq!(scored["run"]["fantavoti_set_id"], json!(set_id));
    assert_ne!(scored["scores"], imported["scores"]);
    let copy = s.export_of(&s.outsider, &moved.league).await;
    let season = &copy["seasons"][0];
    assert_eq!(
        versions(&season["runs"]),
        [json!([2, 1]), json!([2, 2]), json!([2, 3])]
    );
    let tie = &season["competitions"][0]["rounds"][0]["matches"][0];
    assert_eq!(each(&tie["results"], "run_version"), [1, 2, 3]);
}

/// Scoring takes a lineup as it finds it, so one no formation allows gets a score or a reason
/// and not an error of the server.
#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_lineup_no_formation_allows_can_be_scored(pool: PgPool) {
    let s = a_played_league(pool).await;
    let file = edited(&s.exported(&s.owner).await, |file| {
        let team = &mut file["seasons"][0]["teams"][0];
        for entry in team["roster"].as_array_mut().expect("roster") {
            entry["role"] = json!("forward");
        }
    });
    let moved = s.moved(&s.outsider, &file).await;
    s.follow(&s.outsider, &moved.season).await;
    let absent = (s.marios.players[0], None);
    let set_id = s.publish(2, 700, &[absent], true).await;
    let run = s
        .done(
            Method::POST,
            &format!("{}/matchdays/2/runs", moved.season),
            &s.outsider,
            json!({"fantavoti_set_id": set_id}),
        )
        .await;
    assert_eq!(run["version"], 3, "{run}");
    s.export_of(&s.outsider, &moved.league).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_importer_is_who_they_say_or_someone_new(pool: PgPool) {
    let s = a_played_league(pool).await;
    let file = edited(&s.exported(&s.owner).await, |file| {
        file["members"][2]["left_at"] = file["members"][2]["joined_at"].clone();
        // Being the owner of the file after leaving it is no help.
        file["members"][2]["role"] = json!("owner");
    });
    for (query, reason) in [
        ("", "seat is missing"),
        ("?seat=m9", "seat: no member has the id \"m9\""),
        ("?seat=m3", "seat: this member has left the league"),
        ("?seat=none", "needs a display_name"),
        (
            "?seat=none&display_name=%20",
            "display_name must have 1 to 40",
        ),
        ("?seat=m1&display_name=Peach", "only for seat=none"),
    ] {
        let detail = s.unfit(query, &file).await;
        assert!(detail.contains(reason), "{query}: {detail}");
    }
    let response = s
        .import(&s.outsider, "?seat=none&display_name=%20Peach", &file)
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let league = json(response).await;
    let members = format!("/v1/leagues/{}/members", league["id"].as_str().expect("id"));
    let members = s.get(&s.outsider, &members).await;
    let members: Vec<_> = list(&members["members"])
        .iter()
        .map(|member| json!([member["display_name"], member["role"]]))
        .collect();
    assert_eq!(
        members,
        [
            json!(["Mario", "member"]),
            json!(["Luigi", "member"]),
            json!(["Peach", "owner"]),
        ]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_seat_without_an_account_never_owns_the_league(pool: PgPool) {
    let s = a_played_league(pool).await;
    let file = s.exported(&s.owner).await;
    let moved = s.moved(&s.outsider, &file).await;
    let members = format!("{}/members", moved.league);
    let ids = each(&s.get(&s.outsider, &members).await["members"], "id");
    let seat = |n: usize| format!("{members}/{}", ids[n].as_str().expect("id"));

    let owner = format!("{}/owner", moved.league);
    let heir = Some(json!({"member_id": ids[1]}));
    let refused = s.call(Method::POST, &owner, &s.outsider, heir).await;
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
    let promote = json!({"role": "admin"});
    s.done(Method::PATCH, &seat(1), &s.outsider, promote).await;

    let mine = s.get(&s.outsider, &format!("{}/teams", moved.season)).await;
    let mine = list(&mine["teams"])
        .iter()
        .find(|team| team["member_id"] == ids[0])
        .expect("team")["id"]
        .clone();
    s.done(
        Method::PUT,
        &format!(
            "{}/teams/{}/lineups/3",
            moved.season,
            mine.as_str().expect("id")
        ),
        &s.outsider,
        s.marios.lineup(),
    )
    .await;

    let removed = s.call(Method::DELETE, &seat(2), &s.outsider, None).await;
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);

    let cookie = s.app.signed_in("peach@example.it").await;
    let account = json(s.app.get("/account/export", Some(&cookie)).await).await;
    assert!(account["memberships"][0]["imported_at"].is_string());
    s.delete_account("peach@example.it").await;
    assert_eq!(s.count("leagues").await, 1, "nobody could ever own it");
    assert_eq!(s.count("league_imports").await, 0);
}

/// Puts `value` at `pointer`, or takes what is there away.
fn put(file: &mut Value, pointer: &str, value: Option<Value>) {
    let (parent, field) = pointer.rsplit_once('/').expect("pointer");
    let parent = file.pointer_mut(parent).expect(pointer);
    match (parent, value) {
        (Value::Array(list), Some(value)) if field == "-" => list.push(value),
        (Value::Array(list), Some(value)) => list[field.parse::<usize>().expect("n")] = value,
        (Value::Array(list), None) => _ = list.remove(field.parse().expect("n")),
        (parent, Some(value)) => parent[field] = value,
        (parent, None) => {
            let gone = parent.as_object_mut().expect("object").remove(field);
            assert!(gone.is_some(), "{pointer}");
        }
    }
}

impl Setup {
    /// Imports the file once for each edit, which is to be refused with its reason.
    async fn refuse_each(&self, file: &Value, forged: Vec<(&str, Option<Value>, &str)>) {
        let before = self.rows().await;
        for (pointer, value, reason) in forged {
            let forged = edited(file, |file| put(file, pointer, value));
            let detail = self.unfit("?seat=m1", &forged).await;
            assert!(detail.contains(reason), "{pointer}: {detail}");
        }
        assert_eq!(self.rows().await, before);
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn forged_members_rosters_and_rules_are_refused_with_their_place(pool: PgPool) {
    let s = a_played_league(pool).await;
    let file = s.exported(&s.owner).await;
    let season = &file["seasons"][0];
    let future = Some(json!("2999-01-01T00:00:00Z"));
    let marios = season["teams"][0]["roster"][0]["player"].clone();
    let twin = file["players"][0]["source_id"].clone();
    let cubic = "players.map(a, players.map(b, players.map(c, 1).sum()).sum()).sum()";
    let set = Some;
    s.refuse_each(
        &file,
        vec![
            ("/version", set(json!(2)), "version 2 of the format"),
            ("/note", set(json!(1)), "unknown field `note`"),
            (
                "/league/name",
                set(json!(" ")),
                "league.name: must have 1 to 80 characters",
            ),
            (
                "/league/name",
                set(json!("a\0b")),
                "league.name: must not contain NUL",
            ),
            (
                "/league/created_at",
                future.clone(),
                "league.created_at: is in the future",
            ),
            (
                "/league/created_at",
                set(json!("0001-01-01T00:00:00Z")),
                "league.created_at: is before 1970",
            ),
            (
                "/members/1/id",
                set(json!("m1")),
                "members[1].id: another member has the id \"m1\"",
            ),
            (
                "/members/1/name",
                set(json!("x".repeat(41))),
                "members[1].name: must have 1 to 40",
            ),
            (
                "/members/1/left_at",
                set(json!("2001-01-01T00:00:00Z")),
                "members[1].left_at: is before joined_at",
            ),
            (
                "/members/1/left_at",
                future.clone(),
                "members[1].left_at: is in the future",
            ),
            (
                "/members/1/left_at",
                set(season["runs"][1]["scored_at"].clone()),
                "seasons[0].teams[1].roster[0].released: the team of a member who left",
            ),
            (
                "/players/1/source_id",
                set(twin),
                "players[1].source_id: this player is listed twice",
            ),
            (
                "/seasons/-",
                set(season.clone()),
                "seasons[1].source_id: this season is listed twice",
            ),
            (
                "/seasons/0/rules",
                set(json!([])),
                "seasons[0].rules: a season has rules",
            ),
            (
                "/seasons/0/rules/1/version",
                set(json!(3)),
                "seasons[0].rules[1].version",
            ),
            (
                "/seasons/0/rules/0/effective_from_matchday",
                set(json!(2)),
                "seasons[0].rules[0].effective_from_matchday",
            ),
            (
                "/seasons/0/rules/1/effective_from_matchday",
                set(json!(4)),
                "seasons[0].rules[1].effective_from_matchday: the season has no matchday 4",
            ),
            (
                "/seasons/0/rules/1/created_by",
                set(json!("m9")),
                "seasons[0].rules[1].created_by: no member",
            ),
            (
                "/seasons/0/rules/1/document/team_score",
                set(json!("nonsense(")),
                "seasons[0].rules[1].document: ",
            ),
            (
                "/seasons/0/rules/1/document/team_score",
                set(json!(cubic)),
                "seasons[0].rules[1].document: ",
            ),
            (
                "/seasons/0/rules/1/document/team_score",
                set(json!("1\0")),
                "seasons[0].rules[1].document: must not contain NUL",
            ),
            (
                "/seasons/0/teams/1/member",
                set(json!("m9")),
                "seasons[0].teams[1].member: no member has the id \"m9\"",
            ),
            (
                "/seasons/0/teams/1/member",
                set(json!("m1")),
                "seasons[0].teams[1].member: this member has another team",
            ),
            (
                "/seasons/0/teams/1/id",
                set(json!("s1t1")),
                "seasons[0].teams[1].id: another team",
            ),
            (
                "/seasons/0/teams/1/name",
                set(json!("")),
                "seasons[0].teams[1].name: must have 1 to 40",
            ),
            (
                "/seasons/0/teams/1/roster/0/player",
                set(marios),
                "seasons[0].teams[1].roster[0].player: a team holds this player already",
            ),
            (
                "/seasons/0/teams/1/roster/0/player",
                set(json!("p999")),
                "seasons[0].teams[1].roster[0].player: no player",
            ),
            (
                "/seasons/0/teams/1/roster/0/price",
                set(json!(0)),
                "seasons[0].teams[1].roster[0].price",
            ),
            (
                "/seasons/0/teams/1/roster/0/price",
                set(json!(1_i64 << 40)),
                "invalid value",
            ),
            (
                "/seasons/0/teams/1/roster/0/released",
                set(json!({"at": season["runs"][1]["scored_at"], "refund": 21})),
                "roster[0].released.refund: is from 0 to the price",
            ),
            (
                "/seasons/0/teams/1/roster/0/released",
                set(json!({"at": "2001-01-01T00:00:00Z", "refund": 1})),
                "roster[0].released.at: is before acquired_at",
            ),
        ],
    )
    .await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn forged_lineups_and_runs_are_refused_with_their_place(pool: PgPool) {
    let s = a_played_league(pool).await;
    let file = s.exported(&s.owner).await;
    let season = &file["seasons"][0];
    let lineup = &season["teams"][0]["lineups"][0];
    let luigis = season["teams"][1]["roster"][0]["player"].clone();
    let run = season["runs"][0].clone();
    let started_later = edited(&run, |run| run["matchday"] = json!(3));
    let unknown_matchday = edited(&run, |run| run["matchday"] = json!(9));
    let places = "/seasons/0/runs/1/scores/0/lineup/places";
    let place = &season["runs"][1]["scores"][0]["lineup"]["places"][1];
    let set = Some;
    let billion = 1_000_000_001;
    s.refuse_each(
        &file,
        vec![
            (
                "/seasons/0/teams/0/lineups/0/starters/10",
                None,
                "seasons[0].teams[0].lineups[0].starters: a lineup has 11 starters",
            ),
            (
                "/seasons/0/teams/0/lineups/0/starters/0",
                set(lineup["starters"][1].clone()),
                "seasons[0].teams[0].lineups[0]: a player is in the lineup twice",
            ),
            (
                "/seasons/0/teams/0/lineups/0/starters/0",
                set(luigis),
                "seasons[0].teams[0].lineups[0].starters[0]: the team never held this player",
            ),
            (
                "/seasons/0/teams/0/lineups/0/bench",
                set(each_repeated(&lineup["bench"], 30)),
                "seasons[0].teams[0].lineups[0].bench: the rules allow",
            ),
            (
                "/seasons/0/teams/0/lineups/0/rules_version",
                set(json!(3)),
                "seasons[0].teams[0].lineups[0].rules_version",
            ),
            (
                "/seasons/0/teams/0/lineups/0/rules_version",
                set(json!(0)),
                "seasons[0].teams[0].lineups[0].rules_version",
            ),
            (
                "/seasons/0/teams/0/lineups/1/version",
                set(json!(1)),
                "seasons[0].teams[0].lineups[1].version: the matchday has this version already",
            ),
            (
                "/seasons/0/teams/0/lineups/1/version",
                set(json!(i32::MAX)),
                "seasons[0].teams[0].lineups[1].version",
            ),
            (
                "/seasons/0/teams/0/lineups/0/matchday",
                set(json!(9)),
                "seasons[0].teams[0].lineups[0].matchday",
            ),
            (
                "/seasons/0/teams/0/lineups/0/submitted_by",
                set(json!("m9")),
                "seasons[0].teams[0].lineups[0].submitted_by",
            ),
            (
                "/seasons/0/runs/-",
                set(started_later),
                "seasons[0].runs[2].matchday: has not started on this server",
            ),
            (
                "/seasons/0/runs/-",
                set(unknown_matchday),
                "seasons[0].runs[2].matchday: the season has no matchday 9",
            ),
            (
                "/seasons/0/runs/-",
                set(run),
                "seasons[0].runs[2].version: the matchday has this version already",
            ),
            (
                "/seasons/0/runs/0",
                None,
                "seasons[0].runs[0].version: the versions of a matchday count from 1",
            ),
            (
                "/seasons/0/runs/1/version",
                set(json!(i32::MIN)),
                "seasons[0].runs[1].version",
            ),
            (
                "/seasons/0/runs/1/scored_at",
                set(json!("2999-01-01T00:00:00Z")),
                "seasons[0].runs[1].scored_at: is in the future",
            ),
            (
                "/seasons/0/runs/1/rules_version",
                set(json!(3)),
                "seasons[0].runs[1].rules_version",
            ),
            (
                "/seasons/0/runs/1/scores/1",
                set(season["runs"][1]["scores"][0].clone()),
                "seasons[0].runs[1].scores[1].team: the run has a score",
            ),
            (
                "/seasons/0/runs/1/scores/1/team",
                set(json!("s2t1")),
                "seasons[0].runs[1].scores[1].team: no team",
            ),
            (
                "/seasons/0/runs/1/scores/0/total",
                set(json!(billion)),
                "seasons[0].runs[1].scores[0].total: is from -1000000000 to 1000000000",
            ),
            (
                "/seasons/0/runs/1/scores/0/home_total",
                set(json!(-billion)),
                "seasons[0].runs[1].scores[0].home_total",
            ),
            (
                "/seasons/0/runs/1/scores/0/total",
                set(json!(1.5)),
                "invalid type",
            ),
            (
                "/seasons/0/runs/1/scores/0/lineup/version",
                set(json!(7)),
                "seasons[0].runs[1].scores[0].lineup: the team has no such lineup",
            ),
            (
                "/seasons/0/runs/1/scores/0/lineup/matchday",
                set(json!(3)),
                "seasons[0].runs[1].scores[0].lineup: the team has no such lineup",
            ),
            (
                &format!("{places}/0"),
                None,
                "seasons[0].runs[1].scores[0].lineup.places: there is one for each starter",
            ),
            (
                &format!("{places}/0"),
                set(place.clone()),
                "seasons[0].runs[1].scores[0].lineup.places: a place is the starter's",
            ),
            (
                &format!("{places}/0/points"),
                set(json!(1_i64 << 40)),
                "invalid value",
            ),
            (
                "/seasons/0/withheld_lineups/-",
                set(json!({"team": "s1t9", "matchday": 3})),
                "seasons[0].withheld_lineups: no team",
            ),
        ],
    )
    .await;
}

fn each_repeated(entries: &Value, times: usize) -> Value {
    list(entries).iter().cycle().take(times).cloned().collect()
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn forged_competitions_are_refused_with_their_place(pool: PgPool) {
    let s = a_played_league(pool).await;
    let file = s.exported(&s.owner).await;
    let competitions = &file["seasons"][0]["competitions"];
    let many = competitions[2].clone();
    let many: Value = (0..11)
        .map(|n| edited(&many, |one| one["name"] = json!(format!("Formula {n}"))))
        .collect();
    let swapped = edited(&competitions[1]["rounds"][0]["matches"][0], |game| {
        let home = game["home"].take();
        game["home"] = game["away"].take();
        game["away"] = home;
    });
    let twice = json!([{"slot": 1, "home": "s1t1", "away": "s1t1", "results": []}]);
    let bye = json!([{"slot": 1, "home": "s1t1", "results": []}]);
    let empty_round = json!({"round": 2, "matchday": 2, "matches": []});
    let set = Some;
    s.refuse_each(
        &file,
        vec![
            (
                "/seasons/0/competitions",
                set(many),
                "seasons[0].competitions: a season has at most 10",
            ),
            (
                "/seasons/0/competitions/1/name",
                set(json!("Campionato")),
                "seasons[0].competitions[1].name: another competition",
            ),
            (
                "/seasons/0/competitions/0/teams",
                set(json!(["s1t1"])),
                "seasons[0].competitions[0].teams: a competition has 2 to 50 teams",
            ),
            (
                "/seasons/0/competitions/0/teams",
                set(json!(["s1t1", "s1t1"])),
                "seasons[0].competitions[0].teams: a team is listed twice",
            ),
            (
                "/seasons/0/competitions/0/teams/1",
                set(json!("s1t9")),
                "seasons[0].competitions[0].teams[1]: no team",
            ),
            (
                "/seasons/0/competitions/0/rounds",
                set(json!([])),
                "seasons[0].competitions[0].rounds: ",
            ),
            (
                "/seasons/0/competitions/0/rounds/0/round",
                set(json!(2)),
                "seasons[0].competitions[0].rounds[0].round",
            ),
            (
                "/seasons/0/competitions/0/rounds/-",
                set(empty_round),
                "seasons[0].competitions[0].rounds: ",
            ),
            (
                "/seasons/0/competitions/0/rounds/0/matchday",
                set(json!(9)),
                "seasons[0].competitions[0].rounds[0].matchday",
            ),
            (
                "/seasons/0/competitions/0/rounds/0/matchday",
                set(json!(3)),
                "results[0].run_version: the matchday has no such run",
            ),
            (
                "/seasons/0/competitions/0/rounds/0/matches",
                set(twice),
                "seasons[0].competitions[0].rounds: ",
            ),
            (
                "/seasons/0/competitions/0/rounds/0/matches",
                set(bye),
                "seasons[0].competitions[0].rounds: a championship has no byes",
            ),
            (
                "/seasons/0/competitions/0/rounds/0/matches/0/slot",
                set(json!(2)),
                "matches[0].slot",
            ),
            (
                "/seasons/0/competitions/0/rounds/0/matches/0/home",
                set(json!("s1t9")),
                "seasons[0].competitions[0].rounds: ",
            ),
            (
                "/seasons/0/competitions/0/rounds/0/matches/0/results/0/run_version",
                set(json!(2)),
                "results[1].run_version: the match has a result of this run",
            ),
            (
                "/seasons/0/competitions/0/rounds/0/matches/0/results/0/run_version",
                set(json!(9)),
                "results[0].run_version: the matchday has no such run",
            ),
            (
                "/seasons/0/competitions/0/rounds/0/matches/0/results/0/home_goals",
                set(json!(1001)),
                "results[0].home_goals: is from 0 to 1000",
            ),
            (
                "/seasons/0/competitions/0/rounds/0/matches/0/results/0/away_points",
                set(json!(-1)),
                "results[0].away_points",
            ),
            (
                "/seasons/0/runs/0/scores/0/home_total",
                None,
                "results[0].run_version: the run has no home total",
            ),
            (
                "/seasons/0/competitions/1/format/legs",
                set(json!(3)),
                "seasons[0].competitions[1].format",
            ),
            (
                "/seasons/0/competitions/1/format/groups",
                set(json!({"count": 255, "legs": 1, "qualifiers": 255})),
                "seasons[0].competitions[1].format",
            ),
            (
                "/seasons/0/competitions/1/format/legs",
                set(json!(2)),
                "seasons[0].competitions[1].rounds: this cup has 2 rounds",
            ),
            (
                "/seasons/0/competitions/1/rounds/0/matches",
                set(json!([])),
                "seasons[0].competitions[1].rounds[0].matches: these are not the matches",
            ),
            (
                "/seasons/0/competitions/1/rounds/0/matches/0",
                set(swapped),
                "seasons[0].competitions[1].rounds[0].matches: these are not the matches",
            ),
            (
                "/seasons/0/competitions/2/format/points",
                set(json!([])),
                "seasons[0].competitions[2].format",
            ),
            (
                "/seasons/0/competitions/2/format/points",
                set(json!(vec![1; 8 * 1024])),
                "the format of a competition has at most 8192 bytes",
            ),
            (
                "/seasons/0/competitions/2/rounds/0/matches",
                set(json!([{"slot": 1, "home": "s1t1", "away": "s1t2", "results": []}])),
                "seasons[0].competitions[2].rounds: a Formula 1 has no matches",
            ),
        ],
    )
    .await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_cup_goes_on_only_with_the_teams_its_draw_leads_to(pool: PgPool) {
    let l = league(pool, 8).await;
    let s = &l.s;
    let groups = json!({"count": 2, "legs": 1, "qualifiers": 2});
    s.compete(l.cup(1, &groups, &[2, 3, 4, 5, 6])).await;
    let mut knockout = l.cup(1, &Value::Null, &[2, 3, 4]);
    knockout["name"] = json!("Eliminazione");
    s.compete(knockout).await;
    let totals = [7200, 6600, 6000, 6600, 6000, 6000, 6000, 7800];
    for matchday in 2..=5 {
        l.score(matchday, &totals).await;
    }
    let file = s.exported(&s.owner).await;
    let semis = "/seasons/0/competitions/0/rounds/3/matches";
    let finals = "/seasons/0/competitions/0/rounds/4/matches";
    let quarters = "/seasons/0/competitions/1/rounds/0/matches";
    let next = "/seasons/0/competitions/1/rounds/1/matches";
    let at = |pointer: &str| file.pointer(pointer).expect("matches").clone();
    let plain = |home: &Value, away: &Value, slot: i16| json!({"slot": slot, "home": home, "away": away, "results": []});
    let semi = at(semis);
    assert_eq!(list(&semi).len(), 2, "{semi}");
    assert_eq!(list(&at(finals)).len(), 1);
    // The two of a group swap opponents, a team that never got here comes in, and both semi-finals
    // have the same teams.
    let same_group = json!([
        plain(&semi[0]["home"], &semi[1]["away"], 1),
        plain(&semi[1]["home"], &semi[0]["away"], 2),
    ]);
    let same_teams = json!([
        plain(&semi[0]["home"], &semi[0]["away"], 1),
        plain(&semi[0]["home"], &semi[0]["away"], 2),
    ]);
    let no_opponent = json!([
        {"slot": 1, "home": semi[0]["home"], "results": []},
        plain(&semi[1]["home"], &semi[1]["away"], 2),
    ]);
    let unplayed: Value = list(&at(quarters))
        .iter()
        .map(|game| edited(game, |game| game["results"] = json!([])))
        .collect();
    let quarter = at(quarters);
    // The winners of the first two quarter-finals should meet.
    let crossed = json!([
        plain(&quarter[0]["home"], &quarter[2]["home"], 1),
        plain(&quarter[1]["home"], &quarter[3]["home"], 2),
    ]);
    let not_drawn = "matches: these are not the matches the draw of this cup leads to";
    let set = Some;
    s.refuse_each(
        &file,
        vec![
            (semis, set(same_group), not_drawn),
            (
                semis,
                set(same_teams),
                "seasons[0].competitions[0].rounds: ",
            ),
            (semis, set(no_opponent), not_drawn),
            (
                semis,
                set(json!([])),
                "rounds[4].matches: the matches of an earlier round have no results",
            ),
            (
                &format!("{finals}/0/home"),
                set(at(finals)[0]["away"].clone()),
                "seasons[0].competitions[0].rounds: ",
            ),
            (
                finals,
                set(json!([{"slot": 1, "home": semi[0]["home"], "results": []}])),
                not_drawn,
            ),
            (
                quarters,
                set(unplayed),
                "seasons[0].competitions[1].rounds[1].matches: the matches of an earlier round",
            ),
            (
                next,
                set(crossed),
                "seasons[0].competitions[1].rounds[1].matches: these are not",
            ),
        ],
    )
    .await;
    s.moved(&s.outsider, &file).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_file_that_is_no_league_is_refused(pool: PgPool) {
    let s = setup(pool).await;
    let file = s.exported(&s.owner).await.to_string();
    let half = file[..file.len() / 2].to_owned();
    let deep = "[".repeat(100_000);
    for body in [
        String::new(),
        half,
        deep,
        "null".to_owned(),
        "{}".to_owned(),
    ] {
        let request = posted(&format!("{IMPORT}?seat=m1"), &s.outsider, body);
        assert_problem(s.app.send(request).await, REFUSED).await;
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn only_an_import_may_be_large(pool: PgPool) {
    let s = setup(pool).await;
    let file = s.exported(&s.owner).await.to_string();
    let padded = |bytes: usize| format!("{file}{}", " ".repeat(bytes - file.len()));
    let import = format!("{IMPORT}?seat=m1");
    let largest = posted(&import, &s.outsider, padded(16 * 1024 * 1024));
    let response = s
        .app
        .send_within(&Limits::default(), PATIENT, largest)
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);

    let large = padded(17 * 1024 * 1024);
    let sized = declared(posted(&import, &s.outsider, large.clone()), large.len());
    let chunks = Body::from_stream(in_pieces(large));
    let streamed = posted(&import, &s.outsider, chunks);
    for request in [sized, streamed] {
        let response = s.app.send(request).await;
        assert_problem(response, StatusCode::PAYLOAD_TOO_LARGE).await;
    }
    let bytes = 65 * 1024;
    let elsewhere = posted("/v1/leagues", &s.outsider, " ".repeat(bytes));
    let elsewhere = declared(elsewhere, bytes);
    let response = s.app.send(elsewhere).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

fn declared(mut request: Request<Body>, bytes: usize) -> Request<Body> {
    request
        .headers_mut()
        .insert(header::CONTENT_LENGTH, bytes.into());
    request
}

/// The text in pieces, so that nothing says how long it is.
fn in_pieces(
    text: String,
) -> impl futures_util::Stream<Item = Result<Bytes, std::convert::Infallible>> {
    let bytes = Bytes::from(text);
    let pieces: Vec<_> = bytes
        .chunks(64 * 1024)
        .map(Bytes::copy_from_slice)
        .collect();
    futures_util::stream::iter(pieces.into_iter().map(Ok))
}

/// A body that never comes.
fn endless() -> Body {
    Body::from_stream(futures_util::stream::pending::<
        Result<Bytes, std::convert::Infallible>,
    >())
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn nobody_makes_the_server_read_a_file_beyond_their_budget(pool: PgPool) {
    let s = setup(pool).await;
    let import = format!("{IMPORT}?seat=m1");
    let limits = Limits::default();
    let send = |request| s.app.send_within(&limits, PATIENT, request);
    let client = s.app.public_client().await;
    let reads = access_token(&s.app, &client, "peach@example.it", "leagues:read").await;
    let stranger = send(posted(&import, "nonsense", endless())).await;
    assert_eq!(stranger.status(), StatusCode::UNAUTHORIZED);
    let reader = send(posted(&import, &reads, endless())).await;
    assert_eq!(reader.status(), StatusCode::FORBIDDEN);

    for _ in 0..3 {
        let response = send(posted(&import, &s.outsider, "{}")).await;
        assert_eq!(response.status(), REFUSED);
    }
    let fourth = send(posted(&import, &s.outsider, endless())).await;
    assert_eq!(fourth.status(), StatusCode::TOO_MANY_REQUESTS);
    let wait: u64 = fourth.headers()[header::RETRY_AFTER]
        .to_str()
        .expect("retry-after")
        .parse()
        .expect("seconds");
    assert!((590..=600).contains(&wait), "{wait}");
    let other = send(posted(&import, &s.manager, "{}")).await;
    assert_eq!(other.status(), REFUSED);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn four_files_at_once_are_in_memory(pool: PgPool) {
    let s = setup(pool).await;
    let import = format!("{IMPORT}?seat=m1");
    let limits = Limits::default();
    let stalled = |token| {
        let request = posted(&import, token, endless());
        s.app.send_within(&limits, PATIENT, request)
    };
    let fifth = tokio::select! {
        biased;
        _ = async {
            tokio::join!(
                stalled(&s.owner),
                stalled(&s.owner),
                stalled(&s.manager),
                stalled(&s.manager),
            )
        } => panic!("a body that never came was read"),
        fifth = async {
            for _ in 0..3 {
                stalled(&s.outsider).await;
            }
            stalled(&s.outsider).await
        } => fifth,
    };
    assert_eq!(fifth.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(fifth.headers()[header::RETRY_AFTER], "10");

    // The four gave up and so left their places. Those turned away have spent no import.
    let request = posted(&import, &s.outsider, "{}");
    let response = s.app.send_within(&limits, PATIENT, request).await;
    assert_eq!(response.status(), REFUSED);
}
