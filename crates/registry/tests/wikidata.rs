use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use fantasma_registry::wikidata::{self, Imported, Property};
use fantasma_registry::{Endpoint, Error, SeasonName, Sparql};
use fantasma_store::{Db, Position, Written};
use serde_json::Value;
use sqlx::PgPool;
use time::{Date, Month, OffsetDateTime};
use tokio::net::TcpListener;
use url::Url;

const LABELS: &str = include_str!("fixtures/labels.json");
const SEASON: &str = include_str!("fixtures/season.json");
const CLUBS: &str = include_str!("fixtures/clubs.json");
const INTER: &str = include_str!("fixtures/squad-Q631.json");
const EMPTY: &str = r#"{"head":{"vars":[]},"results":{"bindings":[]}}"#;

// A fragment of each query that no other query contains.
const LABELS_QUERY: &str = "VALUES ?subject { wd:Q15804 }";
const SEASON_QUERY: &str = "wdt:P3450 wd:Q15804";
const CLUBS_QUERY: &str = "ps:P118 wd:Q15804";
const INTER_QUERY: &str = "ps:P54 wd:Q631 ";

#[derive(Debug, Clone)]
enum Reply {
    Json(String),
    Status(StatusCode, Option<&'static str>),
    Hang,
}

/// A query fragment and the replies to the queries containing it.
type Route = (&'static str, VecDeque<Reply>);

/// Whether an import failed the way a case expects.
type Refusal = fn(&Error) -> bool;

#[derive(Debug, Default)]
struct Requests {
    queries: Vec<String>,
    user_agents: Vec<String>,
    arrivals: Vec<Instant>,
}

/// A SPARQL endpoint answering from fixtures. A route's replies are served in order and its last
/// reply repeats; a query no route matches gets no rows, like a club with no squad listed.
#[derive(Debug, Clone, Default)]
struct Stub {
    routes: Arc<Mutex<Vec<Route>>>,
    requests: Arc<Mutex<Requests>>,
}

impl Stub {
    /// Answers queries containing `fragment`, ahead of every earlier route.
    fn route(&self, fragment: &'static str, replies: Vec<Reply>) {
        lock(&self.routes).insert(0, (fragment, replies.into()));
    }

    fn requests_containing(&self, fragment: &str) -> usize {
        self.arrivals(fragment).len()
    }

    /// When each query containing `fragment` reached the endpoint.
    fn arrivals(&self, fragment: &str) -> Vec<Instant> {
        let requests = lock(&self.requests);
        requests
            .queries
            .iter()
            .zip(&requests.arrivals)
            .filter(|(query, _)| query.contains(fragment))
            .map(|(_, &at)| at)
            .collect()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn answer(State(stub): State<Stub>, headers: HeaderMap, body: String) -> Response {
    let query = url::form_urlencoded::parse(body.as_bytes())
        .find(|(key, _)| key == "query")
        .map(|(_, query)| query.into_owned())
        .unwrap_or_default();
    {
        let mut requests = lock(&stub.requests);
        let user_agent = headers
            .get(header::USER_AGENT)
            .and_then(|agent| agent.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        requests.user_agents.push(user_agent);
        requests.queries.push(query.clone());
        requests.arrivals.push(Instant::now());
    }
    let reply = lock(&stub.routes)
        .iter_mut()
        .find(|(fragment, _)| query.contains(fragment))
        .map_or(Reply::Json(EMPTY.to_owned()), |(_, replies)| {
            if replies.len() > 1 {
                replies.pop_front().expect("a reply")
            } else {
                replies[0].clone()
            }
        });
    match reply {
        Reply::Json(body) => (
            [(header::CONTENT_TYPE, "application/sparql-results+json")],
            body,
        )
            .into_response(),
        Reply::Status(status, retry_after) => {
            let mut response = status.into_response();
            if let Some(seconds) = retry_after {
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static(seconds));
            }
            response
        }
        Reply::Hang => {
            tokio::time::sleep(Duration::from_secs(30)).await;
            StatusCode::OK.into_response()
        }
    }
}

struct Wikidata {
    stub: Stub,
    endpoint: Endpoint,
}

impl Wikidata {
    async fn start() -> Self {
        #[expect(deprecated, reason = "ring has no post-quantum key exchange, #67")]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let stub = Stub::default();
        stub.route(LABELS_QUERY, vec![Reply::Json(LABELS.to_owned())]);
        stub.route(SEASON_QUERY, vec![Reply::Json(SEASON.to_owned())]);
        stub.route(CLUBS_QUERY, vec![Reply::Json(CLUBS.to_owned())]);
        stub.route(INTER_QUERY, vec![Reply::Json(INTER.to_owned())]);
        let juventus = include_str!("fixtures/squad-Q1422.json");
        stub.route("ps:P54 wd:Q1422 ", vec![Reply::Json(juventus.to_owned())]);
        let napoli = include_str!("fixtures/squad-Q2641.json");
        stub.route("ps:P54 wd:Q2641 ", vec![Reply::Json(napoli.to_owned())]);

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let app = Router::new()
            .route("/sparql", post(answer))
            .with_state(stub.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let endpoint = Endpoint {
            url: Url::parse(&format!("http://{address}/sparql")).expect("url"),
            timeout: Duration::from_secs(2),
            attempts: 3,
            backoff: Duration::from_millis(1),
            max_wait: Duration::from_secs(60),
        };
        Self { stub, endpoint }
    }

    async fn import(&self, pool: &PgPool) -> Result<Imported, Error> {
        let sparql = Sparql::new(self.endpoint.clone()).expect("client");
        let today = date(2026, Month::December, 14);
        wikidata::import_season(&Db::from_pool(pool.clone()), &sparql, season(), today).await
    }
}

fn season() -> SeasonName {
    "2026-27".parse().expect("a season")
}

fn date(year: i32, month: Month, day: u8) -> Date {
    Date::from_calendar_date(year, month, day).expect("a date")
}

fn written(changed: u64, unchanged: u64) -> Written {
    Written { changed, unchanged }
}

/// The fixture `results` with its rows edited.
fn edit(results: &str, rows: impl FnOnce(&mut Vec<Value>)) -> String {
    let mut results: Value = serde_json::from_str(results).expect("JSON");
    rows(
        results["results"]["bindings"]
            .as_array_mut()
            .expect("bindings"),
    );
    results.to_string()
}

/// Every registry row as JSON, `updated_at` included.
async fn rows(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT row::text FROM (
             SELECT to_jsonb(t) AS row FROM competitions t
             UNION ALL SELECT to_jsonb(t) FROM seasons t
             UNION ALL SELECT to_jsonb(t) FROM clubs t
             UNION ALL SELECT to_jsonb(t) FROM season_clubs t
             UNION ALL SELECT to_jsonb(t) FROM players t
         ) registry ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .expect("rows")
}

type PlayerRow = (String, Option<Date>, Option<Position>);

async fn players(pool: &PgPool) -> BTreeMap<String, PlayerRow> {
    sqlx::query_as::<_, (String, String, Option<Date>, Option<Position>)>(
        "SELECT source_id, name, date_of_birth, position FROM players",
    )
    .fetch_all(pool)
    .await
    .expect("players")
    .into_iter()
    .map(|(qid, name, born, position)| (qid, (name, born, position)))
    .collect()
}

async fn player_updated_at(pool: &PgPool, qid: &str) -> OffsetDateTime {
    sqlx::query_scalar("SELECT updated_at FROM players WHERE source_id = $1")
        .bind(qid)
        .fetch_one(pool)
        .await
        .expect("updated_at")
}

async fn season_clubs(pool: &PgPool) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT c.source_id, c.name FROM season_clubs sc JOIN clubs c ON c.id = sc.club_id
         ORDER BY c.source_id",
    )
    .fetch_all(pool)
    .await
    .expect("season clubs")
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_second_import_of_the_same_data_changes_no_row(pool: PgPool) {
    let wikidata = Wikidata::start().await;
    let first = wikidata.import(&pool).await.expect("import");
    assert_eq!(first.saved.competition, written(1, 0));
    assert_eq!(first.saved.season, written(1, 0));
    assert_eq!(first.saved.clubs, written(20, 0));
    assert_eq!(first.saved.season_clubs, written(20, 0));
    assert_eq!(first.saved.players, written(12, 0));

    let season: (String, String, Date, Date) = sqlx::query_as(
        "SELECT s.source_id, s.name, s.starts_on, s.ends_on FROM seasons s
         JOIN competitions c ON c.id = s.competition_id
         WHERE c.source = 'wikidata' AND c.source_id = 'Q15804' AND c.name = 'Serie A'
           AND s.source = 'wikidata' AND s.licence = 'CC0-1.0'",
    )
    .fetch_one(&pool)
    .await
    .expect("season");
    assert_eq!(
        season,
        (
            "Q138806768".to_owned(),
            "2026-27".to_owned(),
            date(2026, Month::August, 22),
            date(2027, Month::May, 30)
        )
    );
    let clubs = season_clubs(&pool).await;
    assert_eq!(clubs.len(), 20);
    assert!(clubs.contains(&("Q631".to_owned(), "FC Inter".to_owned())));
    let before = rows(&pool).await;

    let second = wikidata.import(&pool).await.expect("import");
    assert_eq!(second.saved.competition, written(0, 1));
    assert_eq!(second.saved.season, written(0, 1));
    assert_eq!(second.saved.clubs, written(0, 20));
    assert_eq!(second.saved.season_clubs, written(0, 20));
    assert_eq!(second.saved.season_clubs_removed, 0);
    assert_eq!(second.saved.players, written(0, 12));
    assert_eq!(rows(&pool).await, before);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_player_keeps_only_what_open_sources_support(pool: PgPool) {
    let wikidata = Wikidata::start().await;
    let imported = wikidata.import(&pool).await.expect("import");

    let born = |year, month, day| Some(date(year, month, day));
    let (goalkeeper, defender, midfielder, forward) = (
        Some(Position::Goalkeeper),
        Some(Position::Defender),
        Some(Position::Midfielder),
        Some(Position::Forward),
    );
    #[rustfmt::skip]
    let expected: [(&str, &str, Option<Date>, Option<Position>); 12] = [
        // Every reference of the birth date cites a provider.
        ("Q21484126", "Lautaro Martínez", None, forward),
        ("Q14831282", "Giovanni Di Lorenzo", None, defender),
        // A birth date that providers and an independent source both cite stays; a defensive
        // midfielder who is also a centre-back has no single role.
        ("Q2025900", "John Stones", born(1994, Month::May, 28), None),
        ("Q357984", "Kevin De Bruyne", born(1991, Month::June, 28), midfielder),
        ("Q63384393", "Josep Martínez", born(1998, Month::May, 27), goalkeeper),
        ("Q98815671", "Pierre Kalulu", born(2000, Month::June, 5), defender),
        // The Italian label wins over the English one.
        ("Q196219", "Henrix Mxit'aryan", born(1989, Month::January, 21), None),
        // An unreferenced birth date is open; the ice hockey forward is a mislabel.
        ("Q105620383", "Lorenzo Lucca", born(2000, Month::September, 10), forward),
        // A birth year names no day.
        ("Q14155769", "Leslie Walter Minter", None, defender),
        // Two open birth dates that disagree.
        ("Q642934", "Rubinho", None, goalkeeper),
        // Of two birth dates, only the one that providers alone cite goes.
        ("Q7322918", "Riccardo Mattelli", born(1994, Month::January, 1), defender),
        // Only providers cite "forward", which leaves "attacking midfielder".
        ("Q84158344", "Nick Woltemade", None, midfielder),
    ];
    let expected: BTreeMap<String, PlayerRow> = expected
        .into_iter()
        .map(|(qid, name, born, position)| (qid.to_owned(), (name.to_owned(), born, position)))
        .collect();
    // Filip Stanković (Q98929151) is missing: only providers cite his Inter membership.
    assert_eq!(players(&pool).await, expected);
    assert_eq!(imported.players_dropped, 1);
    assert_eq!(imported.players_unnamed, 0);
    assert_eq!(
        imported.dropped,
        BTreeMap::from([
            (Property::MemberOfSportsTeam, 1),
            (Property::PositionPlayed, 2),
            (Property::DateOfBirth, 5),
        ])
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_renamed_player_rewrites_only_that_row(pool: PgPool) {
    let wikidata = Wikidata::start().await;
    wikidata.import(&pool).await.expect("import");
    let before = rows(&pool).await;
    let renamed_at = player_updated_at(&pool, "Q21484126").await;

    let renamed = INTER.replace("\"Lautaro Martínez\"", "\"Lautaro Javier Martínez\"");
    wikidata.stub.route(INTER_QUERY, vec![Reply::Json(renamed)]);
    let imported = wikidata.import(&pool).await.expect("import");
    assert_eq!(imported.saved.players, written(1, 11));

    let after = rows(&pool).await;
    let changed: Vec<&String> = after.iter().filter(|row| !before.contains(row)).collect();
    assert_eq!(changed.len(), 1, "{changed:?}");
    assert!(changed[0].contains("\"Lautaro Javier Martínez\""));
    assert!(player_updated_at(&pool, "Q21484126").await > renamed_at);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_club_count_other_than_the_seasons_participants_writes_nothing(pool: PgPool) {
    let wikidata = Wikidata::start().await;
    let nineteen = edit(CLUBS, |clubs| {
        clubs.pop();
    });
    wikidata
        .stub
        .route(CLUBS_QUERY, vec![Reply::Json(nineteen)]);

    let error = wikidata.import(&pool).await.expect_err("a refusal");
    assert!(
        matches!(
            error,
            Error::ClubCount {
                listed: 19,
                participants: 20,
                ..
            }
        ),
        "{error}"
    );
    assert_eq!(rows(&pool).await, Vec::<String>::new());
    assert_eq!(wikidata.stub.requests_containing("ps:P54"), 0);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_club_no_longer_listed_leaves_the_season(pool: PgPool) {
    let wikidata = Wikidata::start().await;
    wikidata.import(&pool).await.expect("import");

    let verona_for_inter = CLUBS
        .replace("entity/Q631\"", "entity/Q8639\"")
        .replace("\"FC Inter\"", "\"H. Verona\"");
    wikidata
        .stub
        .route(CLUBS_QUERY, vec![Reply::Json(verona_for_inter)]);
    let imported = wikidata.import(&pool).await.expect("import");
    assert_eq!(imported.saved.clubs, written(1, 19));
    assert_eq!(imported.saved.season_clubs, written(1, 19));
    assert_eq!(imported.saved.season_clubs_removed, 1);

    let clubs = season_clubs(&pool).await;
    assert_eq!(clubs.len(), 20);
    assert!(clubs.contains(&("Q8639".to_owned(), "H. Verona".to_owned())));
    assert!(!clubs.iter().any(|(qid, _)| qid == "Q631"));
    let inter: i64 = sqlx::query_scalar("SELECT count(*) FROM clubs WHERE source_id = 'Q631'")
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(inter, 1, "the club stays in the registry");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn retries_rate_limits_server_errors_and_timeouts(pool: PgPool) {
    let mut wikidata = Wikidata::start().await;
    wikidata.endpoint.attempts = 4;
    wikidata.stub.route(
        SEASON_QUERY,
        vec![
            Reply::Status(StatusCode::TOO_MANY_REQUESTS, Some("1")),
            Reply::Status(StatusCode::BAD_GATEWAY, None),
            Reply::Hang,
            Reply::Json(SEASON.to_owned()),
        ],
    );

    wikidata.import(&pool).await.expect("import");
    let season = wikidata.stub.arrivals(SEASON_QUERY);
    assert_eq!(season.len(), 4);
    assert!(
        season[1] - season[0] >= Duration::from_secs(1),
        "waits out the 429's Retry-After"
    );
    let requests = lock(&wikidata.stub.requests);
    // The labels, four tries at the season, the clubs and one squad per club.
    assert_eq!(requests.queries.len(), 1 + 4 + 1 + 20);
    assert!(
        requests.user_agents.iter().all(|agent| {
            agent.starts_with("fantasma/")
                && agent.contains("https://github.com/cortomuso/fantasma")
        }),
        "{:?}",
        requests.user_agents
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn waits_no_longer_than_max_wait_whatever_retry_after_asks(pool: PgPool) {
    let mut wikidata = Wikidata::start().await;
    wikidata.endpoint.max_wait = Duration::from_millis(200);
    wikidata.stub.route(
        SEASON_QUERY,
        vec![
            Reply::Status(StatusCode::TOO_MANY_REQUESTS, Some("86400")),
            // The HTTP-date form is not read, so the doubling backoff applies alone.
            Reply::Status(
                StatusCode::SERVICE_UNAVAILABLE,
                Some("Wed, 21 Oct 2099 07:28:00 GMT"),
            ),
            Reply::Json(SEASON.to_owned()),
        ],
    );

    wikidata.import(&pool).await.expect("import");
    let season = wikidata.stub.arrivals(SEASON_QUERY);
    assert_eq!(season.len(), 3);
    assert!(season[1] - season[0] >= Duration::from_millis(200));
    assert!(season[2] - season[0] < Duration::from_secs(5));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn gives_up_on_client_errors_and_after_the_last_attempt(pool: PgPool) {
    for (status, requests) in [
        (StatusCode::BAD_REQUEST, 1),
        (StatusCode::SERVICE_UNAVAILABLE, 3),
    ] {
        let wikidata = Wikidata::start().await;
        wikidata
            .stub
            .route(SEASON_QUERY, vec![Reply::Status(status, None)]);
        let error = wikidata.import(&pool).await.expect_err("a failure");
        assert!(matches!(error, Error::Status(s) if s == status), "{error}");
        assert_eq!(wikidata.stub.requests_containing(SEASON_QUERY), requests);
    }
    assert_eq!(rows(&pool).await, Vec::<String>::new());
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn refuses_a_season_it_cannot_read(pool: PgPool) {
    let two_seasons = edit(SEASON, |rows| {
        let other = rows.iter().map(|row| {
            let mut row = row.clone();
            row["subject"]["value"] = "http://www.wikidata.org/entity/Q1".into();
            row
        });
        *rows = rows.iter().cloned().chain(other).collect();
    });
    let no_participants = edit(SEASON, |rows| {
        rows.retain(|row| row["property"]["value"] != "P1132");
    });
    let unnamed_club = edit(CLUBS, |clubs| {
        let club = clubs[0].as_object_mut().expect("a row");
        club.remove("it");
        club.remove("en");
    });
    let cases: [(&str, String, Refusal); 5] = [
        (SEASON_QUERY, EMPTY.to_owned(), |e| {
            matches!(e, Error::NoSeason(_))
        }),
        (SEASON_QUERY, two_seasons, |e| {
            matches!(e, Error::SeveralSeasons(_))
        }),
        (SEASON_QUERY, no_participants, |e| {
            matches!(
                e,
                Error::Missing {
                    property: Property::NumberOfParticipants,
                    ..
                }
            )
        }),
        (SEASON_QUERY, "<html>busy</html>".to_owned(), |e| {
            matches!(e, Error::Malformed(_))
        }),
        (CLUBS_QUERY, unnamed_club, |e| {
            matches!(e, Error::Unnamed(_))
        }),
    ];
    for (fragment, body, refused) in cases {
        let wikidata = Wikidata::start().await;
        wikidata.stub.route(fragment, vec![Reply::Json(body)]);
        let error = wikidata.import(&pool).await.expect_err("a refusal");
        assert!(refused(&error), "{error}");
    }
    assert_eq!(rows(&pool).await, Vec::<String>::new());
}
