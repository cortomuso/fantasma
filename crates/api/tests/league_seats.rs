mod common;
mod league;

use axum::http::{Method, StatusCode, header};
use axum::response::Response;
use common::{access_token, json, text};
use league::played::{Moved, a_played_league, each, list};
use league::{MISSING, Setup};
use serde_json::{Value, json};
use sqlx::PgPool;

const ACCEPT: &str = "/v1/invites/accept";
const DEAD: &str =
    "this invite is unknown, expired, revoked or used up, or its seat is no longer free";
const SEATED: &str = "this member has an account, so their seat is taken";

/// The league Mario exported, as Peach imported it to his seat.
struct Copy {
    s: Setup,
    moved: Moved,
    /// Of Mario, Luigi and Daisy.
    members: Vec<Value>,
}

async fn copy(pool: PgPool) -> Copy {
    let s = a_played_league(pool).await;
    let file = s.exported(&s.owner).await;
    let moved = s.moved(&s.outsider, &file).await;
    let members = s
        .get(&s.outsider, &format!("{}/members", moved.league))
        .await;
    let members = list(&members["members"]).clone();
    assert_eq!(members[1]["display_name"], "Luigi");
    Copy { s, moved, members }
}

impl Copy {
    fn member(&self, n: usize) -> String {
        let id = self.members[n]["id"].as_str().expect("id");
        format!("{}/members/{id}", self.moved.league)
    }

    fn invites(&self) -> String {
        format!("{}/invites", self.moved.league)
    }

    /// A code for the seat of the `n`th member, by Peach.
    async fn code(&self, n: usize) -> Value {
        let uri = format!("{}/invites", self.member(n));
        self.s
            .done(Method::POST, &uri, &self.s.outsider, json!({}))
            .await
    }

    async fn accept(&self, token: &str, invite: &Value) -> Response {
        let body = json!({"code": invite["code"], "display_name": "Someone"});
        self.s.call(Method::POST, ACCEPT, token, Some(body)).await
    }

    async fn dead(&self, token: &str, invite: &Value) {
        let body = json!({"code": invite["code"], "display_name": "Someone"});
        let why = self
            .s
            .denied(
                Method::POST,
                ACCEPT,
                token,
                Some(body),
                StatusCode::NOT_FOUND,
            )
            .await;
        assert_eq!(why, DEAD);
    }

    async fn listed(&self) -> Vec<Value> {
        let page = self.s.get(&self.s.outsider, &self.invites()).await;
        list(&page["invites"]).clone()
    }

    async fn members(&self) -> Value {
        let uri = format!("{}/members", self.moved.league);
        self.s.get(&self.s.outsider, &uri).await["members"].clone()
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_member_takes_back_their_team_in_the_imported_league(pool: PgPool) {
    let c = copy(pool).await;
    let s = &c.s;
    assert_eq!(
        each(&c.members().await, "has_account"),
        [true, false, false]
    );
    let teams = format!("{}/teams", c.moved.season);
    let teams_before = s.get(&s.outsider, &teams).await;
    let team = list(&teams_before["teams"])
        .iter()
        .find(|team| team["member_id"] == c.members[1]["id"])
        .expect("Luigi's team");
    let team = format!("{teams}/{}", team["id"].as_str().expect("id"));
    let roster = s.get(&s.outsider, &team).await;
    let results = format!("{}/matchdays/2/results", c.moved.season);
    let results_before = s.get(&s.outsider, &results).await;

    let uri = format!("{}/invites", c.member(1));
    let created = s
        .call(Method::POST, &uri, &s.outsider, Some(json!({})))
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    assert_eq!(created.headers()[header::CACHE_CONTROL], "no-store");
    let invite = json(created).await;
    assert_eq!(invite["member_id"], c.members[1]["id"]);
    assert_eq!(invite["max_uses"], 1);
    s.done(Method::POST, &c.invites(), &s.outsider, json!({}))
        .await;
    let listed = c.listed().await;
    let seats: Vec<_> = listed
        .iter()
        .map(|invite| invite.get("member_id"))
        .collect();
    assert_eq!(seats.len(), 2);
    assert!(seats.contains(&None), "{listed:?}");
    assert!(seats.contains(&Some(&c.members[1]["id"])), "{listed:?}");

    let accepted = c.accept(&s.manager, &invite).await;
    let status = accepted.status();
    let league = text(accepted).await;
    assert_eq!(status, StatusCode::CREATED, "{league}");
    let league: Value = serde_json::from_str(&league).expect("league");
    assert_eq!(league["member_id"], c.members[1]["id"]);
    assert_eq!(league["role"], "member");
    assert_eq!(league["name"], "Fantacalcio del bar");

    let mut claimed = c.members.clone();
    claimed[1]["has_account"] = json!(true);
    assert_eq!(c.members().await, json!(claimed));
    assert_eq!(s.get(&s.manager, &teams).await, teams_before);
    assert_eq!(s.get(&s.manager, &team).await, roster);
    assert_eq!(s.get(&s.manager, &results).await, results_before);
    assert_eq!(c.listed().await.len(), 1, "only the ordinary invite");
    let changes = format!("{}/changes?after=0", c.moved.league);
    let changes = s.get(&s.manager, &changes).await;
    let changes = list(&changes["changes"]);
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0]["type"], "member.changed");
    assert_eq!(changes[0]["member_ids"], json!([c.members[1]["id"]]));

    let lineup = format!("{team}/lineups/3");
    s.done(Method::PUT, &lineup, &s.manager, s.luigis.lineup())
        .await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn only_who_runs_the_league_gives_codes_and_only_for_free_seats(pool: PgPool) {
    let c = copy(pool).await;
    let s = &c.s;
    let seat = |n: usize| format!("{}/invites", c.member(n));
    let refused = async |uri: &str, token: &str, body: Value, status| {
        s.denied(Method::POST, uri, token, Some(body), status).await
    };
    let none = || json!({});

    let taken = refused(&seat(0), &s.outsider, none(), StatusCode::CONFLICT).await;
    assert_eq!(taken, SEATED);
    refused(&seat(1), &s.manager, none(), StatusCode::NOT_FOUND).await;
    for hours in [0, 721] {
        let body = json!({"expires_in_hours": hours});
        refused(&seat(1), &s.outsider, body, StatusCode::BAD_REQUEST).await;
    }
    let elsewhere = format!("{}/members/{}/invites", c.moved.league, s.luigi_member);
    let missing = format!("{}/members/{MISSING}/invites", c.moved.league);
    for uri in [elsewhere, missing] {
        refused(&uri, &s.outsider, none(), StatusCode::NOT_FOUND).await;
    }
    let client = s.app.public_client().await;
    let reader = access_token(&s.app, &client, "peach@example.it", "leagues:read").await;
    refused(&seat(1), &reader, none(), StatusCode::FORBIDDEN).await;

    let luigi = c.code(1).await;
    assert_eq!(
        c.accept(&s.manager, &luigi).await.status(),
        StatusCode::CREATED
    );
    refused(&seat(2), &s.manager, none(), StatusCode::FORBIDDEN).await;
    let promote = json!({"role": "admin"});
    s.done(Method::PATCH, &c.member(1), &s.outsider, promote)
        .await;
    s.done(Method::POST, &seat(2), &s.manager, none()).await;

    let removed = s
        .call(Method::DELETE, &c.member(2), &s.outsider, None)
        .await;
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    refused(&seat(2), &s.outsider, none(), StatusCode::NOT_FOUND).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_code_opens_a_seat_only_while_it_is_valid_and_the_seat_free(pool: PgPool) {
    let c = copy(pool).await;
    let s = &c.s;

    let expired = c.code(1).await;
    sqlx::query("UPDATE league_invites SET expires_at = now() WHERE member_id IS NOT NULL")
        .execute(&s.pool)
        .await
        .expect("expire");
    c.dead(&s.manager, &expired).await;

    let revoked = c.code(1).await;
    let uri = format!("{}/{}", c.invites(), revoked["id"].as_str().expect("id"));
    let done = s.call(Method::DELETE, &uri, &s.outsider, None).await;
    assert_eq!(done.status(), StatusCode::NO_CONTENT);
    c.dead(&s.manager, &revoked).await;

    let (one, other) = (c.code(1).await, c.code(1).await);
    assert_eq!(
        c.accept(&s.manager, &one).await.status(),
        StatusCode::CREATED
    );
    c.dead(&s.admin, &one).await;
    c.dead(&s.admin, &other).await;

    let gone = c.code(2).await;
    let removed = s
        .call(Method::DELETE, &c.member(2), &s.outsider, None)
        .await;
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    c.dead(&s.admin, &gone).await;
    assert_eq!(c.listed().await, Vec::<Value>::new());

    // The one who took the seat leaves it, and it is not free again.
    let left = s.call(Method::DELETE, &c.member(1), &s.manager, None).await;
    assert_eq!(left.status(), StatusCode::NO_CONTENT);
    c.dead(&s.manager, &one).await;
    c.dead(&s.admin, &other).await;
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_member_has_to_leave_before_they_take_another_seat(pool: PgPool) {
    let c = copy(pool).await;
    let s = &c.s;
    let open = s
        .done(Method::POST, &c.invites(), &s.outsider, json!({}))
        .await;
    let joined = json(c.accept(&s.manager, &open).await).await;
    let own = joined["member_id"].as_str().expect("id");
    assert_ne!(joined["member_id"], c.members[1]["id"]);

    let seat = c.code(1).await;
    let refused = c.accept(&s.manager, &seat).await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let listed = c.listed().await;
    assert!(
        listed.iter().any(|invite| invite["id"] == seat["id"]),
        "the code still works: {listed:?}"
    );

    let own = format!("{}/members/{own}", c.moved.league);
    let left = s.call(Method::DELETE, &own, &s.manager, None).await;
    assert_eq!(left.status(), StatusCode::NO_CONTENT);
    let taken = c.accept(&s.manager, &seat).await;
    assert_eq!(taken.status(), StatusCode::CREATED);
    assert_eq!(json(taken).await["member_id"], c.members[1]["id"]);
    let again = c.accept(&s.manager, &seat).await;
    assert_eq!(again.status(), StatusCode::CONFLICT);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_seat_goes_to_one_of_two_people_at_once(pool: PgPool) {
    let c = copy(pool).await;
    let (one, other) = (c.code(1).await, c.code(1).await);
    let (luigi, daisy) = tokio::join!(c.accept(&c.s.manager, &one), c.accept(&c.s.admin, &other));
    let mut statuses = [luigi.status(), daisy.status()];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::CREATED, StatusCode::NOT_FOUND]);
    assert_eq!(each(&c.members().await, "has_account"), [true, true, false]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_person_takes_one_of_two_seats_at_once(pool: PgPool) {
    let c = copy(pool).await;
    let (first, second) = (c.code(1).await, c.code(2).await);
    let (one, two) = tokio::join!(
        c.accept(&c.s.manager, &first),
        c.accept(&c.s.manager, &second)
    );
    let mut statuses = [one.status(), two.status()];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::CREATED, StatusCode::CONFLICT]);
    assert_eq!(c.listed().await.len(), 1, "the other code still works");
}
