mod common;
mod league;

use std::collections::BTreeSet;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use common::{ORIGIN, access_token, assert_problem, field, form, get, json, text};
use fantasma_api::LeagueFile;
use league::{MISSING, Setup, classic, setup, sub};
use serde_json::{Value, json};
use sqlx::PgPool;

impl Setup {
    async fn exported(&self, token: &str) -> Value {
        self.get(token, &format!("{}/export", self.league)).await
    }

    async fn delete_luigis_account(&self) {
        let cookie = self.app.signed_in("luigi@example.it").await;
        let mut request = get("/account", Some(&cookie));
        request
            .headers_mut()
            .insert(header::ACCEPT, "text/html".parse().expect("accept"));
        let page = text(self.app.send(request).await).await;
        let token = page
            .split("action=\"/account/delete\"")
            .nth(1)
            .map(|rest| field(rest, "token"))
            .expect("delete form");
        let mut request = form("/account/delete", &format!("confirm=yes&token={token}"));
        for (name, value) in [(header::COOKIE, cookie.as_str()), (header::ORIGIN, ORIGIN)] {
            request
                .headers_mut()
                .insert(name, value.parse().expect("header"));
        }
        assert_eq!(self.app.send(request).await.status(), StatusCode::OK);
    }
}

fn list(value: &Value) -> &Vec<Value> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {value}"))
}

/// The `field` of each entry.
fn each(entries: &Value, field: &str) -> Vec<Value> {
    list(entries)
        .iter()
        .map(|entry| entry[field].clone())
        .collect()
}

/// The matchday and version of each entry.
fn versions(entries: &Value) -> Vec<Value> {
    list(entries)
        .iter()
        .map(|entry| json!([entry["matchday"], entry["version"]]))
        .collect()
}

/// A league with every kind of competition, matchday 2 scored twice, matchday 3 still to start
/// and a player released by Mario.
async fn a_played_league(pool: PgPool) -> Setup {
    let s = setup(pool).await;
    let (marios, luigis) = (s.marios.id, s.luigis.id);
    for competition in [
        json!({
            "name": "Campionato",
            "format": {"kind": "championship"},
            "rounds": [{"matchday": 2, "matches": [
                {"home_team_id": marios, "away_team_id": luigis},
            ]}],
        }),
        json!({
            "name": "Coppa",
            "format": {"kind": "cup", "legs": 1},
            "team_ids": [luigis, marios],
            "matchdays": [2],
        }),
        json!({
            "name": "Formula 1",
            "format": {"kind": "formula_one", "points": [10, 6]},
            "matchdays": [2],
        }),
    ] {
        s.compete(competition).await;
    }
    s.submit_both(2).await;
    let changed = s
        .marios
        .lineup_with([0, 3, 4, 5, 6, 11, 12, 13, 14, 19, 21]);
    s.submit(&s.owner, &s.marios, 2, changed).await;
    s.publish_rules(3, classic()).await;
    s.starts_in(2, -2).await;
    s.publish(2, 600, &[(s.luigis.players[3], Some(613))], true)
        .await;
    s.settle().await;
    let corrected = s.publish(2, 650, &[], true).await;
    s.requested(&s.owner, 2, &corrected).await;
    s.submit_both(3).await;
    let released = s
        .call(
            Method::DELETE,
            &format!(
                "{}/teams/{marios}/players/{}",
                s.season, s.marios.players[24]
            ),
            &s.owner,
            None,
        )
        .await;
    assert_eq!(released.status(), StatusCode::NO_CONTENT);
    s
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn owner_and_admins_download_the_whole_history(pool: PgPool) {
    let s = a_played_league(pool).await;
    let uri = format!("{}/export", s.league);
    let response = s.call(Method::GET, &uri, &s.owner, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        response.headers()[header::CONTENT_DISPOSITION],
        "attachment; filename=\"fantasma-league.json\""
    );
    let file = json(response).await;

    assert_eq!(file["format"], "fantasma.league");
    assert_eq!(file["version"], 1);
    assert_eq!(file["exported_from"], ORIGIN);
    assert_eq!(file["league"]["name"], "Fantacalcio del bar");
    let members: Vec<_> = list(&file["members"])
        .iter()
        .map(|member| json!([member["id"], member["name"], member["role"]]))
        .collect();
    assert_eq!(
        members,
        [
            json!(["m1", "Mario", "owner"]),
            json!(["m2", "Luigi", "member"]),
            json!(["m3", "Daisy", "admin"]),
        ]
    );
    assert_eq!(list(&file["players"]).len(), 50);
    for player in list(&file["players"]) {
        assert_eq!(player["source"], "wikidata");
        assert_eq!(player["licence"], "CC0-1.0");
    }

    assert_eq!(list(&file["seasons"]).len(), 1);
    let season = &file["seasons"][0];
    assert_eq!(season["source_id"], "Q1");
    assert_eq!(each(&season["rules"], "version"), [1, 2]);
    assert_eq!(each(&season["rules"], "effective_from_matchday"), [1, 3]);
    assert_eq!(season["rules"][1]["document"], classic());

    let marios = &season["teams"][0];
    assert_eq!(marios["member"], "m1");
    assert_eq!(
        versions(&marios["lineups"]),
        [json!([2, 1]), json!([2, 2]), json!([3, 1])]
    );
    assert_eq!(list(&marios["roster"]).len(), 25);
    let released: Vec<_> = list(&marios["roster"])
        .iter()
        .filter(|entry| entry.get("released").is_some())
        .collect();
    assert_eq!(released.len(), 1);
    assert!(released[0]["released"]["refund"].is_i64());

    assert_eq!(versions(&season["runs"]), [json!([2, 1]), json!([2, 2])]);
    let total = |run: usize, team: usize| season["runs"][run]["scores"][team]["total"].clone();
    assert_eq!([total(0, 0), total(1, 0)], [6600, 7150]);
    let scored = &season["runs"][1]["scores"][0]["lineup"];
    assert_eq!([&scored["matchday"], &scored["version"]], [2, 2]);
    let places = list(&scored["places"]);
    assert_eq!(places.len(), 11);
    assert_eq!(places[0]["points"], 650);
    assert_eq!(
        each(&scored["places"], "player"),
        *list(&marios["lineups"][1]["starters"])
    );

    let competitions = &season["competitions"];
    assert_eq!(
        each(competitions, "name"),
        ["Campionato", "Coppa", "Formula 1"]
    );
    assert_eq!(competitions[2]["format"]["points"], json!([10, 6]));
    assert_eq!(competitions[1]["teams"], json!(["s1t2", "s1t1"]));
    let tie = &competitions[0]["rounds"][0]["matches"][0];
    assert_eq!([&tie["home"], &tie["away"]], ["s1t1", "s1t2"]);
    assert_eq!(each(&tie["results"], "run_version"), [1, 2]);
    assert_eq!(list(&competitions[1]["rounds"][0]["matches"]).len(), 1);
    assert_eq!(competitions[2]["rounds"][0]["matches"], json!([]));

    let read: LeagueFile = serde_json::from_value(file.clone()).expect("the format");
    assert_eq!(serde_json::to_value(&read).expect("file"), file);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn the_file_names_no_account_and_no_row(pool: PgPool) {
    let s = a_played_league(pool).await;
    let uri = format!("{}/export", s.league);
    let bytes = text(s.call(Method::GET, &uri, &s.owner, None).await).await;
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM accounts
         UNION ALL SELECT id::text FROM leagues
         UNION ALL SELECT id::text FROM league_members
         UNION ALL SELECT id::text FROM league_seasons
         UNION ALL SELECT id::text FROM players
         UNION ALL SELECT id::text FROM league_competitions
         UNION ALL SELECT id::text FROM fantavoti_sets
         UNION ALL SELECT id::text FROM publishers",
    )
    .fetch_all(&s.pool)
    .await
    .expect("ids");
    assert!(ids.contains(&sub(&s.owner).to_string()));
    for id in ids {
        assert!(!bytes.contains(&id), "{id}");
    }
    assert!(!bytes.contains('@'));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_hidden_lineup_is_withheld_from_owner_and_admins(pool: PgPool) {
    let s = a_played_league(pool).await;
    let hidden = |team: &str, matchday: i16| json!({"team": team, "matchday": matchday});

    let owners = s.exported(&s.owner).await["seasons"][0].clone();
    assert_eq!(owners["withheld_lineups"], json!([hidden("s1t2", 3)]));
    assert_eq!(versions(&owners["teams"][1]["lineups"]), [json!([2, 1])]);
    assert_eq!(versions(&owners["teams"][0]["lineups"]).len(), 3);

    let admins = s.exported(&s.admin).await["seasons"][0].clone();
    assert_eq!(
        admins["withheld_lineups"],
        json!([hidden("s1t1", 3), hidden("s1t2", 3)])
    );

    s.starts_in(2, 24).await;
    let postponed = s.exported(&s.owner).await["seasons"][0].clone();
    assert_eq!(
        postponed["withheld_lineups"],
        json!([hidden("s1t2", 2), hidden("s1t2", 3)])
    );
    assert_eq!(postponed["teams"][1]["lineups"], json!([]));
    for run in list(&postponed["runs"]) {
        assert!(run["scores"][0]["lineup"].is_object());
        assert_eq!(run["scores"][1].get("lineup"), None);
        assert!(run["scores"][1]["total"].is_i64());
    }

    s.starts_in(2, -2).await;
    s.starts_in(3, -1).await;
    let started = s.exported(&s.owner).await["seasons"][0].clone();
    assert_eq!(started["withheld_lineups"], json!([]));
    assert_eq!(versions(&started["teams"][1]["lineups"]).len(), 2);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn only_owner_and_admins_with_the_scope_export(pool: PgPool) {
    let s = setup(pool).await;
    let export = format!("{}/export", s.league);
    let client = s.app.public_client().await;
    let writes = access_token(&s.app, &client, "mario@example.it", "leagues:write").await;
    for (token, uri, status) in [
        (&s.manager, export.clone(), StatusCode::FORBIDDEN),
        (&writes, export.clone(), StatusCode::FORBIDDEN),
        (&s.outsider, export.clone(), StatusCode::NOT_FOUND),
        (
            &s.owner,
            format!("/v1/leagues/{MISSING}/export"),
            StatusCode::NOT_FOUND,
        ),
    ] {
        assert_problem(s.call(Method::GET, &uri, token, None).await, status).await;
    }
    let anonymous = s.app.get(&export, None).await;
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    let empty = s.exported(&s.admin).await;
    assert_eq!(empty["seasons"][0]["runs"], json!([]));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_member_who_deleted_their_account_has_no_name(pool: PgPool) {
    let s = a_played_league(pool).await;
    s.delete_luigis_account().await;
    let file = s.exported(&s.owner).await;
    let luigi = &file["members"][1];
    assert_eq!(luigi["name"], "Deleted user");
    assert!(luigi["left_at"].is_string());
    let season = &file["seasons"][0];
    assert_eq!(season["teams"][1]["member"], "m2");
    assert_eq!(list(&season["teams"][1]["roster"]).len(), 25);
    assert_eq!(list(&season["runs"][0]["scores"]).len(), 2);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn unknown_fields_formats_and_versions_are_refused(pool: PgPool) {
    let s = a_played_league(pool).await;
    let file = s.exported(&s.owner).await;
    for (parent, field, value) in [
        ("", "note", json!(1)),
        ("", "version", json!(2)),
        ("", "format", json!("fantasma.account")),
        ("/members/0", "email", json!("mario")),
        ("/seasons/0/runs/0/scores/0/lineup", "rating", json!(7)),
        ("/seasons/0/rules/0/document", "note", json!(1)),
        ("/seasons/0/competitions/1/format", "note", json!(1)),
    ] {
        let mut file = file.clone();
        file.pointer_mut(parent).expect("parent")[field] = value;
        let read = serde_json::from_value::<LeagueFile>(file);
        assert!(read.is_err(), "{parent}/{field}");
    }
}

/// The fields of `value` the schema does not name, or that it requires and are not there.
fn misfits(root: &Value, schema: &Value, value: &Value, at: &str, found: &mut BTreeSet<String>) {
    if let Some(name) = schema["$ref"].as_str() {
        let name = name.strip_prefix("#/$defs/").expect("a local $ref");
        let schema = root["$defs"].get(name).unwrap_or_else(|| panic!("{name}"));
        return misfits(root, schema, value, at, found);
    }
    if let Some(options) = schema["oneOf"].as_array() {
        let fits = options.iter().any(|option| {
            let mut inner = BTreeSet::new();
            misfits(root, option, value, at, &mut inner);
            inner.is_empty()
        });
        if !fits {
            found.insert(format!("{at}: no option fits"));
        }
        return;
    }
    let kind = match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "integer",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    let kinds = &schema["type"];
    if !(kinds == kind
        || kinds
            .as_array()
            .is_some_and(|kinds| kinds.contains(&json!(kind))))
    {
        found.insert(format!("{at}: {kind}, not {kinds}"));
    }
    if schema["enum"]
        .as_array()
        .is_some_and(|names| !names.contains(value))
    {
        found.insert(format!("{at}: {value} is not one of the names"));
    }
    if let Some(items) = value.as_array() {
        for item in items {
            misfits(root, &schema["items"], item, at, found);
        }
    }
    if let Some(fields) = value.as_object() {
        for (name, value) in fields {
            let at = format!("{at}/{name}");
            match schema["properties"].get(name) {
                Some(schema) => misfits(root, schema, value, &at, found),
                None => _ = found.insert(format!("{at}: unknown")),
            }
        }
        for name in schema["required"].as_array().into_iter().flatten() {
            if !fields.contains_key(name.as_str().expect("name")) {
                found.insert(format!("{at}/{name}: missing"));
            }
        }
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn anyone_reads_the_schema_and_an_export_fits_it(pool: PgPool) {
    let s = a_played_league(pool).await;
    let from_a_page = |etag: Option<&str>| {
        let mut request = Request::get("/schemas/league/v1.json")
            .header(header::ORIGIN, "https://app.example")
            .body(Body::empty())
            .expect("request");
        if let Some(etag) = etag {
            request
                .headers_mut()
                .insert(header::IF_NONE_MATCH, etag.parse().expect("etag"));
        }
        s.app.send(request)
    };
    let response = from_a_page(None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://app.example"
    );
    let etag = response.headers()[header::ETAG]
        .to_str()
        .expect("etag")
        .to_owned();
    let schema = json(response).await;
    assert_eq!(schema["$comment"], "SPDX-License-Identifier: CC0-1.0");
    assert_eq!(
        from_a_page(Some(&etag)).await.status(),
        StatusCode::NOT_MODIFIED
    );

    let mut found = BTreeSet::new();
    let file = s.exported(&s.admin).await;
    misfits(&schema, &schema, &file, "", &mut found);
    assert_eq!(found, BTreeSet::new());
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_run_that_came_without_its_fantavoti_is_marked_imported(pool: PgPool) {
    let s = a_played_league(pool).await;
    let of_this_server = s.results(&s.owner, 2).await;
    assert_eq!(of_this_server["run"]["imported"], false);
    sqlx::query("UPDATE scoring_runs SET set_id = NULL")
        .execute(&s.pool)
        .await
        .expect("imported runs");

    let results = s.results(&s.owner, 2).await;
    let run = &results["run"];
    assert_eq!(run["imported"], true);
    assert_eq!(run.get("fantavoti_set_id"), None);
    assert_eq!(results["scores"], of_this_server["scores"]);
    let first = s.get(&s.owner, &format!("{}/1", s.runs(2))).await;
    assert_eq!(first["imported"], true);
    assert_eq!(
        list(&s.exported(&s.owner).await["seasons"][0]["runs"]).len(),
        2
    );

    let cookie = s.app.signed_in("mario@example.it").await;
    let account = json(s.app.get("/account/export", Some(&cookie)).await).await;
    assert_eq!(each(&account["scoring_runs"], "imported"), [true]);
    for score in list(&account["team_scores"]) {
        assert_eq!(score.get("fantavoti_set_id"), None);
    }
}
