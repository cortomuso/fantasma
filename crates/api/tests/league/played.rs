use axum::http::{Method, StatusCode, header};
use axum::response::Response;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Setup, classic, setup};
use crate::common::{ORIGIN, field, form, get, text};

pub const IMPORT: &str = "/v1/leagues/import";

/// Where the league and its first season are.
pub struct Moved {
    pub league: String,
    pub season: String,
}

impl Setup {
    pub async fn import(&self, token: &str, query: &str, file: &Value) -> Response {
        self.call(
            Method::POST,
            &format!("{IMPORT}{query}"),
            token,
            Some(file.clone()),
        )
        .await
    }

    /// Imports the file as Mario's seat.
    pub async fn moved(&self, token: &str, file: &Value) -> Moved {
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

    pub async fn export_of(&self, token: &str, league: &str) -> Value {
        self.get(token, &format!("{league}/export")).await
    }

    pub async fn exported(&self, token: &str) -> Value {
        self.get(token, &format!("{}/export", self.league)).await
    }

    pub async fn delete_luigis_account(&self) {
        self.delete_account("luigi@example.it").await;
    }

    pub async fn delete_account(&self, email: &str) {
        let cookie = self.app.signed_in(email).await;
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

pub fn list(value: &Value) -> &Vec<Value> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {value}"))
}

/// The `field` of each entry.
pub fn each(entries: &Value, field: &str) -> Vec<Value> {
    list(entries)
        .iter()
        .map(|entry| entry[field].clone())
        .collect()
}

/// The matchday and version of each entry.
pub fn versions(entries: &Value) -> Vec<Value> {
    list(entries)
        .iter()
        .map(|entry| json!([entry["matchday"], entry["version"]]))
        .collect()
}

/// A league with every kind of competition, matchday 2 scored twice, matchday 3 still to start
/// and a player released by Mario.
pub async fn a_played_league(pool: PgPool) -> Setup {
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
