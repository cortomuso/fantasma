use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use fantasma_registry::itwiki::{self, Imported, ImportedCalendar};
use fantasma_registry::wikidata::Property;
use fantasma_registry::{Endpoint, Error, MediaWiki, SeasonName, Sparql};
use fantasma_store::{
    CalendarImport, Club, Competition, Db, Matchday, Member, Player, PlayerKey, Position,
    SavedSquads, Season, SeasonImport, Source, Squad, SquadImport, Written,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::format_description::well_known::Rfc3339;
use time::{Date, Month, OffsetDateTime};
use tokio::net::TcpListener;
use url::Url;

const INTER: &str = "Football Club Internazionale Milano 2026-2027";
const UDINESE: &str = "Udinese Calcio 2026-2027";
const BOLOGNA: &str = "Bologna Football Club 1909 2026-2027";
const PAGES: [(&str, &str); 3] = [
    (
        INTER,
        include_str!("fixtures/itwiki/Football_Club_Internazionale_Milano_2026-2027.wiki"),
    ),
    (
        UDINESE,
        include_str!("fixtures/itwiki/Udinese_Calcio_2026-2027.wiki"),
    ),
    (
        BOLOGNA,
        include_str!("fixtures/itwiki/Bologna_Football_Club_1909_2026-2027.wiki"),
    ),
];
const REVISIONS: &str = include_str!("fixtures/itwiki/revisions.json");
const PAGEPROPS: &str = include_str!("fixtures/itwiki/pageprops.json");
const ARTICLES: &str = include_str!("fixtures/itwiki/articles.json");
const LABELS: &str = include_str!("fixtures/itwiki/labels.json");
const PLAYERS: &str = include_str!("fixtures/itwiki/players.json");
const EMPTY: &str = r#"{"head":{"vars":[]},"results":{"bindings":[]}}"#;

/// The clubs the Wikidata import entered in the season.
const CLUBS: [(&str, &str); 3] = [
    ("Q631", "FC Inter"),
    ("Q2798", "Udinese"),
    ("Q1893", "Bologna FC 1909"),
];
/// Lautaro Martínez, John Stones and Pio Esposito, the players the registry holds no row for yet.
/// Pio Esposito has labels and no statement.
const NEW: [&str; 3] = ["Q21484126", "Q2025900", "Q119237165"];
/// When every page's newest fixture revision has stood for 48 hours.
const NOW: &str = "2026-12-16T00:00:00Z";
/// Players the three pages list as with the club: 25 at Inter, 28 at Udinese and 28 at Bologna.
const LISTED: u64 = 81;

#[derive(Debug, Clone)]
enum Reply {
    Json(Value),
    Status(StatusCode, Option<&'static str>),
}

#[derive(Debug, Default)]
struct Wiki {
    /// Each season page's revisions, oldest first.
    histories: BTreeMap<String, Vec<Value>>,
    texts: BTreeMap<i64, String>,
    props: Value,
    /// Answers to the next API requests, ahead of the pages.
    replies: VecDeque<Reply>,
    /// SPARQL query fragments and the results of the queries containing them.
    sparql: Vec<(&'static str, String)>,
    /// Each API request's parameters, when it arrived and its User-Agent.
    requests: Vec<(BTreeMap<String, String>, Instant, String)>,
}

/// Italian Wikipedia's API and the Wikidata Query Service, answering from the fixtures.
#[derive(Debug, Clone, Default)]
struct Stub(Arc<Mutex<Wiki>>);

impl Stub {
    fn wiki(&self) -> MutexGuard<'_, Wiki> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds a newer revision of `page` with `text`.
    fn revise(&self, page: &str, revid: i64, timestamp: &str, text: String) {
        let mut wiki = self.wiki();
        let history = wiki.histories.get_mut(page).expect("a page");
        let parentid = history
            .last()
            .map_or(Value::from(0), |revision| revision["revid"].clone());
        history.push(json!({
            "revid": revid, "parentid": parentid, "timestamp": timestamp, "tags": [],
        }));
        wiki.texts.insert(revid, text);
    }

    fn tag(&self, page: &str, revid: i64, tag: &str) {
        let mut wiki = self.wiki();
        let history = wiki.histories.get_mut(page).expect("a page");
        let revision = history
            .iter_mut()
            .find(|revision| revision["revid"] == revid)
            .expect("a revision");
        revision["tags"]
            .as_array_mut()
            .expect("tags")
            .push(tag.into());
    }

    fn requests(&self, parameter: &str) -> Vec<BTreeMap<String, String>> {
        self.wiki()
            .requests
            .iter()
            .filter(|(params, _, _)| params.contains_key(parameter))
            .map(|(params, _, _)| params.clone())
            .collect()
    }
}

async fn api(State(stub): State<Stub>, headers: HeaderMap, uri: Uri) -> Response {
    let params: BTreeMap<String, String> =
        url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
            .into_owned()
            .collect();
    let mut wiki = stub.wiki();
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|agent| agent.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    wiki.requests
        .push((params.clone(), Instant::now(), user_agent));
    let reply = wiki.replies.pop_front().unwrap_or_else(|| {
        let query = if params.contains_key("rvstart") || params.contains_key("rvstartid") {
            history(&wiki, &params)
        } else if let Some(ids) = params.get("revids") {
            contents(&wiki, ids)
        } else {
            pageprops(&wiki, &params["titles"])
        };
        Reply::Json(json!({"batchcomplete": true, "query": query}))
    });
    match reply {
        Reply::Json(body) => axum::Json(body).into_response(),
        Reply::Status(status, retry_after) => {
            let mut response = status.into_response();
            if let Some(seconds) = retry_after {
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from_static(seconds));
            }
            response
        }
    }
}

/// The page's revisions from `rvstart` or `rvstartid` back, newest first, as `rvlimit` allows.
fn history(wiki: &Wiki, params: &BTreeMap<String, String>) -> Value {
    let title = &params["titles"];
    let Some(revisions) = wiki.histories.get(title) else {
        return json!({"pages": [{"ns": 0, "title": title, "missing": true}]});
    };
    let limit: usize = params["rvlimit"].parse().expect("rvlimit");
    let listed: Vec<&Value> = revisions
        .iter()
        .rev()
        .filter(
            |revision| match (params.get("rvstart"), params.get("rvstartid")) {
                (Some(start), _) => revision["timestamp"].as_str() <= Some(start.as_str()),
                (None, Some(id)) => revision["revid"].as_i64() <= id.parse().ok(),
                (None, None) => true,
            },
        )
        .take(limit)
        .collect();
    json!({"pages": [{"pageid": 1, "ns": 0, "title": title, "revisions": listed}]})
}

fn contents(wiki: &Wiki, ids: &str) -> Value {
    let pages: Vec<Value> = ids
        .split('|')
        .map(|id| id.parse::<i64>().expect("a revision id"))
        .filter_map(|id| {
            let text = wiki.texts.get(&id)?;
            let (title, _) = wiki
                .histories
                .iter()
                .find(|(_, history)| history.iter().any(|revision| revision["revid"] == id))?;
            Some(json!({"ns": 0, "title": title, "revisions": [{
                "revid": id,
                "slots": {"main": {
                    "contentmodel": "wikitext", "contentformat": "text/x-wiki",
                    "content": text,
                }},
            }]}))
        })
        .collect();
    json!({"pages": pages})
}

fn pageprops(wiki: &Wiki, titles: &str) -> Value {
    let (mut redirects, mut pages) = (Vec::new(), Vec::new());
    for title in titles.split('|') {
        let redirect = wiki.props["redirects"]
            .as_array()
            .expect("redirects")
            .iter()
            .find(|redirect| redirect["from"] == title);
        let target = redirect.map_or(title, |redirect| {
            redirects.push(redirect.clone());
            redirect["to"].as_str().expect("a title")
        });
        let page = wiki.props["pages"]
            .as_array()
            .expect("pages")
            .iter()
            .find(|page| page["title"] == target)
            .cloned()
            .unwrap_or_else(|| json!({"ns": 0, "title": target, "missing": true}));
        if !pages.contains(&page) {
            pages.push(page);
        }
    }
    json!({"redirects": redirects, "pages": pages})
}

async fn sparql(State(stub): State<Stub>, body: String) -> Response {
    let query = url::form_urlencoded::parse(body.as_bytes())
        .find(|(key, _)| key == "query")
        .map(|(_, query)| query.into_owned())
        .unwrap_or_default();
    let results = stub
        .wiki()
        .sparql
        .iter()
        .find(|(fragment, _)| query.contains(fragment))
        .map_or_else(|| EMPTY.to_owned(), |(_, results)| results.clone());
    (
        [(header::CONTENT_TYPE, "application/sparql-results+json")],
        results,
    )
        .into_response()
}

struct Itwiki {
    stub: Stub,
    sparql: Endpoint,
    wiki: Endpoint,
}

impl Itwiki {
    async fn start() -> Self {
        #[expect(deprecated, reason = "ring has no post-quantum key exchange, #67")]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let stub = Stub::default();
        {
            let mut wiki = stub.wiki();
            let histories: Value = serde_json::from_str(REVISIONS).expect("JSON");
            for (title, text) in PAGES {
                let history = histories[title].as_array().expect("revisions").clone();
                for revision in &history {
                    let revid = revision["revid"].as_i64().expect("a revision id");
                    wiki.texts.insert(revid, text.to_owned());
                }
                wiki.histories.insert(title.to_owned(), history);
            }
            wiki.props = serde_json::from_str(PAGEPROPS).expect("JSON");
            wiki.sparql = vec![
                ("schema:isPartOf", ARTICLES.to_owned()),
                ("AS %players", PLAYERS.to_owned()),
                ("SELECT ?subject ?it ?en ?mul WHERE", LABELS.to_owned()),
            ];
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        let app = Router::new()
            .route("/sparql", post(sparql))
            .route("/w/api.php", get(api))
            .with_state(stub.clone());
        tokio::spawn(async move { axum::serve(listener, app).await });
        let endpoint = |path| Endpoint {
            url: Url::parse(&format!("http://{address}{path}")).expect("url"),
            timeout: Duration::from_secs(2),
            attempts: 3,
            backoff: Duration::from_millis(1),
        };
        Self {
            stub,
            sparql: endpoint("/sparql"),
            wiki: endpoint("/w/api.php"),
        }
    }

    async fn import(&self, pool: &PgPool, now: &str) -> Result<Imported, Error> {
        itwiki::import_squads(
            &Db::from_pool(pool.clone()),
            &Sparql::new(self.sparql.clone()).expect("client"),
            &MediaWiki::new(self.wiki.clone()).expect("client"),
            season(),
            OffsetDateTime::parse(now, &Rfc3339).expect("a time"),
        )
        .await
    }
}

fn season() -> SeasonName {
    "2026-27".parse().expect("a season")
}

fn date(year: i32, month: Month, day: u8) -> Date {
    Date::from_calendar_date(year, month, day).expect("a date")
}

fn season_import(clubs: &[(&str, &str)], players: Vec<Player>) -> SeasonImport {
    SeasonImport {
        source: Source::Wikidata,
        competition: Competition {
            source_id: "Q15804".to_owned(),
            name: "Serie A".to_owned(),
        },
        season: Season {
            source_id: "Q138806768".to_owned(),
            name: "2026-27".to_owned(),
            starts_on: date(2026, Month::August, 22),
            ends_on: date(2027, Month::May, 30),
        },
        clubs: clubs
            .iter()
            .map(|&(qid, name)| Club {
                source_id: qid.to_owned(),
                name: name.to_owned(),
            })
            .collect(),
        players,
    }
}

/// What the Wikidata import of the season leaves: its clubs, and every linked player but the two
/// in `NEW`, named after their articles.
async fn seed(pool: &PgPool) -> Db {
    let db = Db::from_pool(pool.clone());
    let props: Value = serde_json::from_str(PAGEPROPS).expect("JSON");
    let players = props["pages"]
        .as_array()
        .expect("pages")
        .iter()
        .filter_map(|page| {
            let qid = page["pageprops"]["wikibase_item"].as_str()?;
            (!NEW.contains(&qid)).then(|| Player {
                source_id: qid.to_owned(),
                name: page["title"].as_str().expect("a title").to_owned(),
                date_of_birth: None,
                position: None,
            })
        })
        .collect();
    db.save_season(&season_import(&CLUBS, players))
        .await
        .expect("seed");
    db
}

fn page(title: &str) -> &'static str {
    PAGES
        .iter()
        .find(|(page, _)| *page == title)
        .expect("a page")
        .1
}

/// The page's rows with `edit` applied to the one naming `player`.
fn edit_row(title: &str, player: &str, edit: impl Fn(&str) -> String) -> String {
    page(title)
        .lines()
        .map(|line| {
            if line.contains(player) {
                edit(line)
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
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
             UNION ALL SELECT to_jsonb(t) FROM squad_members t
         ) registry ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .expect("rows")
}

#[derive(Debug, PartialEq, Eq)]
struct Membership {
    club: String,
    role: Position,
    shirt_number: Option<i16>,
    revision_id: i64,
    joined_on: Option<Date>,
    left_on: Option<Date>,
}

type MembershipRow = (
    String,
    String,
    Position,
    Option<i16>,
    i64,
    Option<Date>,
    Option<Date>,
);

/// Every membership by its player's name, each written by the itwiki import under BY-SA.
async fn memberships(pool: &PgPool) -> BTreeMap<String, Membership> {
    let others: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM squad_members WHERE (source, licence) <> ('itwiki', 'CC-BY-SA-4.0')",
    )
    .fetch_one(pool)
    .await
    .expect("count");
    assert_eq!(others, 0);
    sqlx::query_as::<_, MembershipRow>(
        "SELECT p.name, c.source_id, m.role, m.shirt_number, m.revision_id, m.joined_on, m.left_on
         FROM squad_members m JOIN players p ON p.id = m.player_id JOIN clubs c ON c.id = m.club_id",
    )
    .fetch_all(pool)
    .await
    .expect("memberships")
    .into_iter()
    .map(|(name, club, role, shirt_number, revision_id, joined_on, left_on)| {
        let membership = Membership {
            club,
            role,
            shirt_number,
            revision_id,
            joined_on,
            left_on,
        };
        (name, membership)
    })
    .collect()
}

/// A player's key, name, birth date, position and licence.
type PlayerRow = (String, String, Option<Date>, Option<Position>, String);

fn saved(added: u64, changed: u64, closed: u64, unchanged: u64) -> SavedSquads {
    SavedSquads {
        added,
        changed,
        closed,
        unchanged,
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_rerun_changes_nothing(pool: PgPool) {
    seed(&pool).await;
    let itwiki = Itwiki::start().await;
    let first = itwiki.import(&pool, NOW).await.expect("import");
    assert_eq!(first.saved, saved(LISTED, 0, 0, 0));
    // Three players from Wikidata, and four with no item.
    assert_eq!(first.players_created, 7);
    let memberships = memberships(&pool).await;
    assert_eq!(memberships.len(), 81);
    assert_eq!(
        memberships["Lautaro Martínez"],
        Membership {
            club: "Q631".to_owned(),
            role: Position::Forward,
            shirt_number: Some(10),
            revision_id: 153_816_895,
            joined_on: Some(date(2026, Month::December, 16)),
            left_on: None,
        }
    );
    let before = rows(&pool).await;

    let second = itwiki.import(&pool, NOW).await.expect("import");
    assert_eq!(second.saved, saved(0, 0, 0, LISTED));
    assert_eq!(second.players_created, 0);
    assert_eq!(rows(&pool).await, before);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn reads_the_newest_revision_that_stood_48_hours_and_links_in_batches(pool: PgPool) {
    seed(&pool).await;
    let itwiki = Itwiki::start().await;
    // A day old by `NOW`, so not yet settled.
    itwiki.stub.revise(
        INTER,
        153_840_000,
        "2026-12-15T00:00:00Z",
        page(INTER).to_owned(),
    );
    itwiki.import(&pool, NOW).await.expect("import");

    let histories = itwiki.stub.requests("rvstart");
    assert_eq!(histories.len(), 3);
    assert!(
        histories
            .iter()
            .all(|params| params["rvstart"] == "2026-12-14T00:00:00Z")
    );
    let contents = itwiki.stub.requests("revids");
    assert_eq!(contents.len(), 1);
    let mut revids: Vec<&str> = contents[0]["revids"].split('|').collect();
    revids.sort_unstable();
    assert_eq!(revids, ["153791815", "153801886", "153816895"]);
    let links = itwiki.stub.requests("ppprop");
    let batches: Vec<usize> = links
        .iter()
        .map(|params| params["titles"].split('|').count())
        .collect();
    assert_eq!(batches, [50, 28]);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn english_role_codes_map_like_the_italian_ones(pool: PgPool) {
    seed(&pool).await;
    Itwiki::start()
        .await
        .import(&pool, NOW)
        .await
        .expect("import");
    let memberships = memberships(&pool).await;
    for (player, role) in [
        // Udinese writes GK, DF, MF and FW.
        ("Maduka Okoye", Position::Goalkeeper),
        ("David Alaba", Position::Defender),
        ("Sandi Lovrić", Position::Midfielder),
        ("Nicolò Zaniolo", Position::Forward),
        // Inter writes P, D, C and A.
        ("Josep Martínez", Position::Goalkeeper),
        ("John Stones", Position::Defender),
        ("Nicolò Barella", Position::Midfielder),
        ("Marcus Thuram", Position::Forward),
    ] {
        assert_eq!(memberships[player].role, role, "{player}");
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_redlink_and_an_unlinked_name_become_itwiki_players(pool: PgPool) {
    seed(&pool).await;
    Itwiki::start()
        .await
        .import(&pool, NOW)
        .await
        .expect("import");
    let players: Vec<PlayerRow> = sqlx::query_as(
        "SELECT source_id, name, date_of_birth, position, licence::text FROM players
         WHERE source = 'itwiki' ORDER BY source_id",
    )
    .fetch_all(&pool)
    .await
    .expect("players");
    let itwiki = |source_id: &str, name: &str| {
        (
            source_id.to_owned(),
            name.to_owned(),
            None,
            None,
            "CC-BY-SA-4.0".to_owned(),
        )
    };
    assert_eq!(
        players,
        [
            itwiki("Bologna Football Club 1909#Ukko Happonen", "Ukko Happonen"),
            itwiki(
                "Football Club Internazionale Milano#Matteo Lavelli",
                "Matteo Lavelli"
            ),
            // A link to an article not yet written.
            itwiki("Massimo Pessina", "Massimo Pessina"),
            itwiki("Udinese Calcio#Giulio Vinciati", "Giulio Vinciati"),
        ]
    );
    let memberships = memberships(&pool).await;
    assert_eq!(memberships["Matteo Lavelli"].club, "Q631");
    assert_eq!(memberships["Massimo Pessina"].club, "Q1893");
    assert_eq!(memberships["Massimo Pessina"].role, Position::Goalkeeper);
    // [[Vakoun Bayo]] redirects to the article that carries his item.
    assert_eq!(memberships["Vakoun Issouf Bayo"].club, "Q2798");
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_new_wikidata_player_keeps_only_what_open_sources_support(pool: PgPool) {
    seed(&pool).await;
    let imported = Itwiki::start()
        .await
        .import(&pool, NOW)
        .await
        .expect("import");
    let players: Vec<PlayerRow> = sqlx::query_as(
        "SELECT source_id, name, date_of_birth, position, licence::text FROM players
         WHERE source = 'wikidata' AND source_id = ANY($1) ORDER BY source_id",
    )
    .bind(&NEW[..])
    .fetch_all(&pool)
    .await
    .expect("players");
    assert_eq!(
        players,
        [
            // Labels and nothing else.
            (
                "Q119237165".to_owned(),
                "Pio Esposito".to_owned(),
                None,
                None,
                "CC0-1.0".to_owned()
            ),
            // A birth date that an independent source also cites; two positions that disagree.
            (
                "Q2025900".to_owned(),
                "John Stones".to_owned(),
                Some(date(1994, Month::May, 28)),
                None,
                "CC0-1.0".to_owned()
            ),
            // Only providers cite the birth date.
            (
                "Q21484126".to_owned(),
                "Lautaro Martínez".to_owned(),
                None,
                Some(Position::Forward),
                "CC0-1.0".to_owned()
            ),
        ]
    );
    assert_eq!(
        imported.dropped,
        BTreeMap::from([(Property::DateOfBirth, 1)])
    );
    assert_eq!(imported.players_unnamed, 0);
}

/// The labels fixture with Pio Esposito's row changed by `edit`.
fn pio_labels(edit: fn(&mut serde_json::Map<String, Value>)) -> String {
    let mut labels: Value = serde_json::from_str(LABELS).expect("JSON");
    for row in labels["results"]["bindings"]
        .as_array_mut()
        .expect("bindings")
    {
        if row["subject"]["value"] == "http://www.wikidata.org/entity/Q119237165" {
            edit(row.as_object_mut().expect("a row"));
        }
    }
    labels.to_string()
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_player_named_only_for_every_language_keeps_that_name(pool: PgPool) {
    seed(&pool).await;
    let itwiki = Itwiki::start().await;
    itwiki.stub.wiki().sparql[2].1 = pio_labels(|row| {
        row.remove("it");
        row.remove("en");
        row.insert(
            "mul".to_owned(),
            json!({"type": "literal", "value": "Francesco Pio Esposito", "xml:lang": "mul"}),
        );
    });
    let imported = itwiki.import(&pool, NOW).await.expect("import");
    assert_eq!(imported.players_unnamed, 0);
    assert_eq!(
        memberships(&pool).await["Francesco Pio Esposito"].club,
        "Q631"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_player_without_a_label_is_left_out(pool: PgPool) {
    seed(&pool).await;
    let itwiki = Itwiki::start().await;
    itwiki.stub.wiki().sparql[2].1 = pio_labels(|row| {
        row.remove("it");
        row.remove("en");
    });
    let imported = itwiki.import(&pool, NOW).await.expect("import");
    assert_eq!(imported.players_unnamed, 1);
    assert_eq!(imported.saved, saved(LISTED - 1, 0, 0, 0));
    let unnamed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM players WHERE source_id = 'Q119237165'")
            .fetch_one(&pool)
            .await
            .expect("count");
    assert_eq!(unnamed, 0);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn an_italic_row_closes_its_membership_on_the_revision_day(pool: PgPool) {
    seed(&pool).await;
    let itwiki = Itwiki::start().await;
    let sold = edit_row(INTER, "[[Lautaro Martínez]]", |row| {
        row.replace("[[Lautaro Martínez]]", "''[[Lautaro Martínez]]''")
    });
    itwiki
        .stub
        .revise(INTER, 153_900_000, "2026-12-17T10:00:00Z", sold);
    let first = itwiki.import(&pool, NOW).await.expect("import");
    assert_eq!(
        first.saved,
        saved(LISTED, 0, 0, 0),
        "the edit has not settled"
    );

    let second = itwiki
        .import(&pool, "2026-12-20T00:00:00Z")
        .await
        .expect("import");
    // Inter's other 24 rows now name the new revision.
    assert_eq!(second.saved, saved(0, 24, 1, LISTED - 25));
    let memberships = memberships(&pool).await;
    let lautaro = &memberships["Lautaro Martínez"];
    assert_eq!(lautaro.joined_on, Some(date(2026, Month::December, 16)));
    assert_eq!(lautaro.left_on, Some(date(2026, Month::December, 17)));
    assert_eq!(memberships["John Stones"].revision_id, 153_900_000);
    assert_eq!(memberships["John Stones"].left_on, None);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_player_no_longer_listed_leaves_no_earlier_than_first_seen(pool: PgPool) {
    seed(&pool).await;
    let itwiki = Itwiki::start().await;
    let without_zaniolo = edit_row(UDINESE, "[[Nicolò Zaniolo]]", |_| String::new());
    itwiki.stub.revise(
        UDINESE,
        153_850_000,
        "2026-12-14T12:00:00Z",
        without_zaniolo,
    );
    itwiki.import(&pool, NOW).await.expect("import");
    assert_eq!(memberships(&pool).await["Nicolò Zaniolo"].left_on, None);

    let imported = itwiki
        .import(&pool, "2026-12-16T12:00:00Z")
        .await
        .expect("import");
    assert_eq!(imported.saved, saved(0, 27, 1, LISTED - 28));
    let memberships = memberships(&pool).await;
    assert_eq!(memberships.len(), 81, "a membership is never deleted");
    // The revision is from the 14th, but the membership was first seen on the 16th.
    let zaniolo = &memberships["Nicolò Zaniolo"];
    assert_eq!(zaniolo.joined_on, Some(date(2026, Month::December, 16)));
    assert_eq!(zaniolo.left_on, Some(date(2026, Month::December, 16)));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_reverted_revision_is_skipped_for_the_one_before(pool: PgPool) {
    seed(&pool).await;
    let itwiki = Itwiki::start().await;
    let vandalised = edit_row(BOLOGNA, "Ukko Happonen", |_| String::new());
    itwiki.stub.wiki().texts.insert(153_801_886, vandalised);
    itwiki.stub.tag(BOLOGNA, 153_801_886, "mw-reverted");

    itwiki.import(&pool, NOW).await.expect("import");
    let memberships = memberships(&pool).await;
    assert_eq!(memberships["Ukko Happonen"].revision_id, 153_801_863);
    assert!(
        memberships
            .values()
            .filter(|membership| membership.club == "Q1893")
            .all(|membership| membership.revision_id == 153_801_863)
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_page_under_18_players_writes_nothing(pool: PgPool) {
    seed(&pool).await;
    let itwiki = Itwiki::start().await;
    itwiki.import(&pool, NOW).await.expect("import");
    let before = rows(&pool).await;

    let mut kept = 0;
    let seventeen = page(INTER)
        .lines()
        .filter(|line| {
            let row = line.starts_with("{{Calciatore in rosa|");
            kept += usize::from(row);
            !row || kept <= 17
        })
        .collect::<Vec<_>>()
        .join("\n");
    itwiki
        .stub
        .revise(INTER, 153_900_000, "2026-12-17T10:00:00Z", seventeen);
    let error = itwiki
        .import(&pool, "2026-12-20T00:00:00Z")
        .await
        .expect_err("a refusal");
    assert!(
        matches!(&error, Error::SquadSize { page, listed: 17 } if page == INTER),
        "{error}"
    );
    assert_eq!(rows(&pool).await, before);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn refuses_before_the_wikidata_import(pool: PgPool) {
    let itwiki = Itwiki::start().await;
    let error = itwiki.import(&pool, NOW).await.expect_err("a refusal");
    assert!(matches!(error, Error::NotImported(_)), "{error}");
    assert_eq!(
        itwiki.stub.wiki().requests.len(),
        0,
        "no page was requested"
    );
    assert_eq!(rows(&pool).await, Vec::<String>::new());
}

/// A change to the stub, and whether the import failed the way it should.
type Case = (fn(&Stub), fn(&Error) -> bool);

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn refuses_a_squad_it_cannot_read_and_writes_nothing(pool: PgPool) {
    seed(&pool).await;
    let before = rows(&pool).await;
    let cases: [Case; 7] = [
        (
            |stub| {
                let articles = ARTICLES.replace("entity/Q1893", "entity/Q1");
                stub.wiki().sparql[0].1 = articles;
            },
            |error| matches!(error, Error::NoArticle(qid) if qid.to_string() == "Q1893"),
        ),
        (
            |stub| {
                stub.wiki().histories.remove(BOLOGNA);
            },
            |error| matches!(error, Error::NoPage(page) if page == BOLOGNA),
        ),
        (
            |stub| {
                let revids: Vec<i64> = stub.wiki().histories[INTER]
                    .iter()
                    .map(|revision| revision["revid"].as_i64().expect("an id"))
                    .collect();
                for revid in revids {
                    stub.tag(INTER, revid, "mw-reverted");
                }
            },
            |error| matches!(error, Error::Unsettled { page, hours: 48 } if page == INTER),
        ),
        (
            |stub| {
                let unknown = page(UDINESE).replacen("ruolo=MF", "ruolo=XX", 1);
                stub.wiki().texts.insert(153_791_815, unknown);
            },
            |error| matches!(error, Error::Row { page, row } if page == UDINESE && row.contains("[[Sandi Lovrić]]")),
        ),
        (
            |stub| {
                stub.wiki().texts.remove(&153_816_895);
            },
            |error| matches!(error, Error::Malformed(_)),
        ),
        (
            |stub| {
                let error = json!({"error": {"code": "badvalue", "info": "Unrecognized value"}});
                stub.wiki().replies.push_back(Reply::Json(error));
            },
            |error| matches!(error, Error::Malformed(message) if message.starts_with("badvalue")),
        ),
        (
            |stub| {
                let reply = Reply::Status(StatusCode::FORBIDDEN, None);
                stub.wiki().replies.push_back(reply);
            },
            |error| matches!(error, Error::Status(StatusCode::FORBIDDEN)),
        ),
    ];
    for (change, refused) in cases {
        let itwiki = Itwiki::start().await;
        change(&itwiki.stub);
        let error = itwiki.import(&pool, NOW).await.expect_err("a refusal");
        assert!(refused(&error), "{error}");
        assert_eq!(rows(&pool).await, before);
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn retries_the_api_after_a_rate_limit(pool: PgPool) {
    seed(&pool).await;
    let itwiki = Itwiki::start().await;
    itwiki.stub.wiki().replies.extend([
        Reply::Status(StatusCode::TOO_MANY_REQUESTS, Some("1")),
        Reply::Status(StatusCode::BAD_GATEWAY, None),
    ]);
    itwiki.import(&pool, NOW).await.expect("import");

    let wiki = itwiki.stub.wiki();
    let arrivals: Vec<Instant> = wiki.requests.iter().map(|(_, at, _)| *at).collect();
    assert!(
        arrivals[1] - arrivals[0] >= Duration::from_secs(1),
        "waits out the 429's Retry-After"
    );
    assert_eq!(wiki.requests[0].0, wiki.requests[2].0);
    assert!(wiki.requests.iter().all(|(_, _, agent)| {
        agent.starts_with("fantasma/") && agent.contains("https://github.com/cortomuso/fantasma")
    }));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_season_keeps_a_club_wikidata_drops_while_it_has_a_squad(pool: PgPool) {
    let db = seed(&pool).await;
    Itwiki::start()
        .await
        .import(&pool, NOW)
        .await
        .expect("import");
    let before = memberships(&pool).await;

    let fiorentina = [CLUBS[0], CLUBS[1], ("Q2052", "ACF Fiorentina")];
    let saved = db
        .save_season(&season_import(&fiorentina, Vec::new()))
        .await
        .expect("save");
    assert_eq!(saved.season_clubs_removed, 0);
    assert_eq!(saved.season_clubs_kept, ["Q1893"]);

    let (season, _) = db
        .seasons()
        .await
        .expect("read")
        .into_iter()
        .next()
        .expect("a season");
    let mut clubs: Vec<String> = db
        .season_clubs(season.id)
        .await
        .expect("read")
        .expect("a season")
        .into_iter()
        .map(|club| club.value.source_id)
        .collect();
    clubs.sort_unstable();
    assert_eq!(clubs, ["Q1893", "Q2052", "Q2798", "Q631"]);
    assert_eq!(memberships(&pool).await, before);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_club_that_left_the_season_fails_before_writing(pool: PgPool) {
    let db = seed(&pool).await;
    let (season, _) = db
        .seasons()
        .await
        .expect("read")
        .into_iter()
        .next()
        .expect("a season");
    let season_id = season.id;
    let bologna = db
        .season_clubs(season_id)
        .await
        .expect("read")
        .expect("a season")
        .into_iter()
        .find(|club| club.value.source_id == "Q1893")
        .expect("Bologna")
        .id;
    // Between the squad import's read and its write, the Wikidata import swaps Bologna out.
    let fiorentina = [CLUBS[0], CLUBS[1], ("Q2052", "ACF Fiorentina")];
    db.save_season(&season_import(&fiorentina, Vec::new()))
        .await
        .expect("save");
    let before = rows(&pool).await;

    let happonen = Player {
        source_id: "Bologna Football Club 1909#Ukko Happonen".to_owned(),
        name: "Ukko Happonen".to_owned(),
        date_of_birth: None,
        position: None,
    };
    let error = db
        .save_squads(&SquadImport {
            source: Source::Itwiki,
            season_id,
            seen_on: date(2026, Month::December, 16),
            players: vec![(Source::Itwiki, vec![happonen.clone()])],
            squads: vec![Squad {
                club_id: bologna,
                revision_id: 153_801_886,
                revised_on: date(2026, Month::December, 13),
                members: vec![Member {
                    player: PlayerKey {
                        source: Source::Itwiki,
                        source_id: happonen.source_id,
                    },
                    role: Position::Goalkeeper,
                    shirt_number: Some(72),
                }],
            }],
        })
        .await
        .expect_err("a refusal");
    assert!(
        matches!(error, fantasma_store::Error::NotInSeason { club_id, .. } if club_id == bologna),
        "{error}"
    );
    assert_eq!(rows(&pool).await, before);
}

const FIORENTINA: &str = "ACF Fiorentina 2026-2027";
/// The four clubs of the calendar tests, by the name each page gives its own club.
const TEAMS: [(&str, &str); 4] = [
    (INTER, "Inter"),
    (UDINESE, "Udinese"),
    (BOLOGNA, "Bologna"),
    (FIORENTINA, "Fiorentina"),
];
/// A double round robin of the four: matchday, home, away, day and time. Inter and Bologna's pages
/// disagree on matchday 2's kickoff, and Fiorentina's page has not heard of matchday 6's.
#[rustfmt::skip]
const SCHEDULE: [(i16, &str, &str, &str, &str); 12] = [
    (1, "Inter", "Udinese", "22 agosto", "18:30 [[CEST]]"),
    (1, "Bologna", "Fiorentina", "24 agosto", "20:45 [[Central European Summer Time|CEST]]"),
    (2, "Inter", "Bologna", "30 agosto", "20:45 [[CEST]]"),
    (2, "Udinese", "Fiorentina", "29 agosto", "18:00 [[CEST]]"),
    (3, "Inter", "Fiorentina", "24 ottobre", "18:00 [[CEST]]"),
    (3, "Udinese", "Bologna", "1º novembre", "15:00 [[CET]]"),
    (4, "Udinese", "Inter", "8 novembre", "--:-- [[CET]]"),
    (4, "Fiorentina", "Bologna", "novembre", ""),
    (5, "Bologna", "Inter", "29 novembre", "20:45 [[CET]]"),
    (5, "Fiorentina", "Udinese", "29 novembre", "15:00 [[CET]]"),
    (6, "Fiorentina", "Inter", "6 dicembre", "20:45 [[CET]]"),
    (6, "Bologna", "Udinese", "6 dicembre", "18:00 [[CET]]"),
];
/// Revised after every fixture revision, and settled by `NOW`.
const CALENDAR_REVISED: &str = "2026-12-13T23:59:00Z";

fn incontro(turno: &str, home: &str, away: &str, giornomese: &str, ora: &str) -> String {
    format!(
        "{{{{Incontro di club\n|Sport = calcio\n|Giornomese = {giornomese}\n|Anno = 2026\n\
         |Ora = {ora}\n|Turno = {turno}\n|Squadra 1 = {home}\n|Squadra 2 = {away}\n\
         |Punteggio 1 = 1\n|Punteggio 2 = 0\n}}}}\n"
    )
}

/// The results section of `team`'s page: its league matches as `SCHEDULE` lists them, through
/// `edit`, between a cup tie and a European league-phase match the import leaves out.
fn calendar(team: &str, edit: impl Fn(&mut (i16, String, String, String, String))) -> String {
    let mut text = String::from("== Risultati ==\n=== Serie A ===\n");
    for &(matchday, home, away, day, time) in &SCHEDULE {
        if team != home && team != away {
            continue;
        }
        let mut row = (
            matchday,
            home.to_owned(),
            away.to_owned(),
            day.to_owned(),
            time.to_owned(),
        );
        if team == "Bologna" && matchday == 2 && home == "Inter" {
            "21:00 [[CEST]]".clone_into(&mut row.4);
        }
        if team == "Fiorentina" && matchday == 6 {
            "--:-- [[CET]]".clone_into(&mut row.4);
        }
        edit(&mut row);
        let (matchday, home, away, day, time) = row;
        text.push_str(&incontro(
            &format!("{matchday}ª giornata"),
            &home,
            &away,
            &day,
            &time,
        ));
    }
    text.push_str("=== Coppa Italia ===\n");
    text.push_str(&incontro(
        "Ottavi di finale",
        team,
        "Pisa",
        "3 dicembre",
        "21:00 [[CET]]",
    ));
    text.push_str("=== UEFA Champions League ===\n");
    text.push_str(&incontro(
        "2ª giornata",
        team,
        "Bayern",
        "1º ottobre",
        "21:00 [[CEST]]",
    ));
    text
}

/// The itwiki API with a fourth club, Fiorentina, and every page revised to list its calendar
/// through `edit`, after the squad import's fixtures.
async fn with_calendars(
    pool: &PgPool,
    edit: impl Fn(&str, &mut (i16, String, String, String, String)),
) -> (Itwiki, Db) {
    let db = seed(pool).await;
    let four = [CLUBS[0], CLUBS[1], CLUBS[2], ("Q2052", "ACF Fiorentina")];
    db.save_season(&season_import(&four, Vec::new()))
        .await
        .expect("seed");
    let itwiki = Itwiki::start().await;
    {
        let mut wiki = itwiki.stub.wiki();
        let mut articles: Value = serde_json::from_str(ARTICLES).expect("JSON");
        articles["results"]["bindings"]
            .as_array_mut()
            .expect("bindings")
            .push(json!({
                "subject": {"type": "uri", "value": "http://www.wikidata.org/entity/Q2052"},
                "title": {"type": "literal", "value": "ACF Fiorentina", "xml:lang": "it"},
            }));
        wiki.sparql[0] = ("schema:isPartOf", articles.to_string());
        wiki.histories.insert(FIORENTINA.to_owned(), Vec::new());
    }
    for (revid, (page, team)) in (153_900_000..).zip(TEAMS) {
        let text = calendar(team, |row| edit(team, row));
        itwiki.stub.revise(page, revid, CALENDAR_REVISED, text);
    }
    (itwiki, db)
}

impl Itwiki {
    async fn import_calendar(&self, pool: &PgPool) -> Result<ImportedCalendar, Error> {
        itwiki::import_calendar(
            &Db::from_pool(pool.clone()),
            &Sparql::new(self.sparql.clone()).expect("client"),
            &MediaWiki::new(self.wiki.clone()).expect("client"),
            season(),
            OffsetDateTime::parse(NOW, &Rfc3339).expect("a time"),
        )
        .await
    }
}

/// Every fixture as matchday, home and away club, and kickoff, in matchday order.
async fn fixtures(pool: &PgPool) -> Vec<(i16, String, String, Option<OffsetDateTime>)> {
    let others: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM fixtures WHERE (source, licence) <> ('itwiki', 'CC-BY-SA-4.0')",
    )
    .fetch_one(pool)
    .await
    .expect("count");
    assert_eq!(others, 0);
    sqlx::query_as(
        "SELECT f.matchday, h.source_id, a.source_id, f.kicks_off_at
         FROM fixtures f JOIN clubs h ON h.id = f.home_club_id JOIN clubs a ON a.id = f.away_club_id
         ORDER BY f.matchday, h.source_id",
    )
    .fetch_all(pool)
    .await
    .expect("fixtures")
}

async fn matchdays(pool: &PgPool) -> Vec<(i16, Option<OffsetDateTime>, Option<OffsetDateTime>)> {
    sqlx::query_as("SELECT number, starts_at, ends_at FROM matchdays ORDER BY number")
        .fetch_all(pool)
        .await
        .expect("matchdays")
}

fn at(rfc3339: &str) -> OffsetDateTime {
    OffsetDateTime::parse(rfc3339, &Rfc3339).expect("a time")
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_calendar_takes_the_kickoffs_both_clubs_pages_agree_on(pool: PgPool) {
    let (itwiki, _) = with_calendars(&pool, |_, _| {}).await;
    let imported = itwiki.import_calendar(&pool).await.expect("import");
    assert_eq!(imported.saved.matchdays, written(6, 0));
    assert_eq!(imported.saved.fixtures, written(12, 0));
    assert_eq!(imported.kickoffs_disputed, 1);

    let fixtures = fixtures(&pool).await;
    assert_eq!(fixtures.len(), 12);
    assert_eq!(
        fixtures[..4],
        [
            (
                1,
                "Q1893".to_owned(),
                "Q2052".to_owned(),
                Some(at("2026-08-24T18:45:00Z"))
            ),
            (
                1,
                "Q631".to_owned(),
                "Q2798".to_owned(),
                Some(at("2026-08-22T16:30:00Z"))
            ),
            (
                2,
                "Q2798".to_owned(),
                "Q2052".to_owned(),
                Some(at("2026-08-29T16:00:00Z"))
            ),
            (2, "Q631".to_owned(), "Q1893".to_owned(), None),
        ]
    );
    // Italy leaves summer time on 25 October 2026, whatever a page labels the zone.
    assert_eq!(fixtures[4].3, Some(at("2026-11-01T14:00:00Z")));
    assert_eq!(fixtures[5].3, Some(at("2026-10-24T16:00:00Z")));
    assert_eq!(
        fixtures[6].3, None,
        "a month, a weekend or --:-- is no kickoff"
    );
    assert_eq!(fixtures[7].3, None);

    assert_eq!(
        matchdays(&pool).await,
        [
            (
                1,
                Some(at("2026-08-22T16:30:00Z")),
                Some(at("2026-08-24T18:45:00Z"))
            ),
            (2, None, None),
            (
                3,
                Some(at("2026-10-24T16:00:00Z")),
                Some(at("2026-11-01T14:00:00Z"))
            ),
            (4, None, None),
            (
                5,
                Some(at("2026-11-29T14:00:00Z")),
                Some(at("2026-11-29T19:45:00Z"))
            ),
            (6, None, None),
        ]
    );

    let before = rows(&pool).await;
    let again = itwiki.import_calendar(&pool).await.expect("import");
    assert_eq!(again.saved.matchdays, written(0, 6));
    assert_eq!(again.saved.fixtures, written(0, 12));
    assert_eq!(rows(&pool).await, before);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_reshuffled_round_replaces_its_old_pairings(pool: PgPool) {
    let (itwiki, _) = with_calendars(&pool, |_, _| {}).await;
    itwiki.import_calendar(&pool).await.expect("import");

    // Matchdays 3 and 5 swap their pairings.
    let swap = |team: &str, row: &mut (i16, String, String, String, String)| {
        let _ = team;
        row.0 = match row.0 {
            3 => 5,
            5 => 3,
            other => other,
        };
    };
    for (revid, (page, team)) in (153_910_000..).zip(TEAMS) {
        let text = calendar(team, |row| swap(team, row));
        itwiki
            .stub
            .revise(page, revid, "2026-12-13T23:59:30Z", text);
    }
    let imported = itwiki.import_calendar(&pool).await.expect("import");
    assert_eq!(imported.saved.fixtures_removed, 4);
    let fixtures = fixtures(&pool).await;
    assert_eq!(fixtures.len(), 12);
    assert_eq!(
        fixtures
            .iter()
            .filter(|(matchday, ..)| *matchday == 3)
            .map(|(_, home, away, _)| (home.as_str(), away.as_str()))
            .collect::<Vec<_>>(),
        [("Q1893", "Q631"), ("Q2052", "Q2798")]
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_match_on_one_clubs_page_only_writes_nothing(pool: PgPool) {
    let (itwiki, _) = with_calendars(&pool, |team, row| {
        if team == "Udinese" && row.0 == 1 {
            std::mem::swap(&mut row.1, &mut row.2);
        }
    })
    .await;
    let before = rows(&pool).await;
    let error = itwiki.import_calendar(&pool).await.expect_err("a refusal");
    assert!(
        matches!(&error, Error::Unpaired { matchday: 1, .. }),
        "{error}"
    );
    assert_eq!(rows(&pool).await, before);
    assert_eq!(fixtures(&pool).await, []);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_page_missing_a_matchday_writes_nothing(pool: PgPool) {
    let (itwiki, _) = with_calendars(&pool, |team, row| {
        if team == "Bologna" && row.0 == 4 {
            row.0 = 3;
        }
    })
    .await;
    let error = itwiki.import_calendar(&pool).await.expect_err("a refusal");
    assert!(
        matches!(
            &error,
            Error::Matchdays { page, listed, rounds: 6 }
                if page == BOLOGNA && listed[..] == [1, 2, 3, 3, 5, 6]
        ),
        "{error}"
    );
    assert_eq!(fixtures(&pool).await, []);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn two_pages_naming_their_club_alike_write_nothing(pool: PgPool) {
    let (itwiki, _) = with_calendars(&pool, |_, _| {}).await;
    let renamed = calendar("Fiorentina", |_| {}).replace("Fiorentina", "Udinese");
    itwiki
        .stub
        .revise(FIORENTINA, 153_920_000, "2026-12-13T23:59:30Z", renamed);
    let error = itwiki.import_calendar(&pool).await.expect_err("a refusal");
    assert!(
        matches!(&error, Error::SameName { name, .. } if name == "Udinese"),
        "{error}"
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_season_keeps_a_club_wikidata_drops_while_it_has_fixtures(pool: PgPool) {
    let (itwiki, db) = with_calendars(&pool, |_, _| {}).await;
    itwiki.import_calendar(&pool).await.expect("import");
    let saved = db
        .save_season(&season_import(&CLUBS, Vec::new()))
        .await
        .expect("save");
    assert_eq!(saved.season_clubs_kept, ["Q2052"]);
    assert_eq!(fixtures(&pool).await.len(), 12);
}

fn written(changed: u64, unchanged: u64) -> Written {
    Written { changed, unchanged }
}

/// The registry after Inter's page gains a revision at `revised_at` giving Lautaro Martínez shirt
/// 9, and a matchday starting at `starts_at`.
async fn revised_before_a_matchday(pool: &PgPool, starts_at: &str, revised_at: &str) -> Itwiki {
    let db = seed(pool).await;
    let (season, _) = db
        .seasons()
        .await
        .expect("read")
        .into_iter()
        .next()
        .expect("a season");
    db.save_calendar(&CalendarImport {
        source: Source::Itwiki,
        season_id: season.id,
        matchdays: vec![Matchday {
            number: 16,
            starts_at: Some(at(starts_at)),
            ends_at: Some(at(starts_at)),
        }],
        fixtures: Vec::new(),
    })
    .await
    .expect("save");
    let itwiki = Itwiki::start().await;
    let nine = edit_row(INTER, "Lautaro Martínez", |row| row.replace("n=10", "n=9"));
    assert_ne!(nine, page(INTER), "the row names shirt 10");
    itwiki.stub.revise(INTER, 153_830_000, revised_at, nine);
    itwiki
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn on_a_day_a_matchday_starts_in_italy_a_day_old_revision_is_settled(pool: PgPool) {
    // 00:30 on 16 December in Italy, the day `NOW` falls on there.
    let itwiki =
        revised_before_a_matchday(&pool, "2026-12-15T23:30:00Z", "2026-12-14T12:00:00Z").await;
    itwiki.import(&pool, NOW).await.expect("import");
    let lautaro = &memberships(&pool).await["Lautaro Martínez"];
    assert_eq!(
        (lautaro.shirt_number, lautaro.revision_id),
        (Some(9), 153_830_000)
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn on_other_days_a_revision_stands_48_hours(pool: PgPool) {
    // 00:30 on 17 December in Italy.
    let itwiki =
        revised_before_a_matchday(&pool, "2026-12-16T23:30:00Z", "2026-12-14T12:00:00Z").await;
    itwiki.import(&pool, NOW).await.expect("import");
    let lautaro = &memberships(&pool).await["Lautaro Martínez"];
    assert_eq!(
        (lautaro.shirt_number, lautaro.revision_id),
        (Some(10), 153_816_895)
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_squad_read_on_a_matchday_stays_when_the_window_widens_again(pool: PgPool) {
    let itwiki =
        revised_before_a_matchday(&pool, "2026-12-16T19:45:00Z", "2026-12-15T12:00:00Z").await;
    // 22:00 on the matchday in Italy: the revision has stood 33 hours.
    itwiki
        .import(&pool, "2026-12-16T21:00:00Z")
        .await
        .expect("import");
    let read = memberships(&pool).await;
    assert_eq!(read["Lautaro Martínez"].shirt_number, Some(9));

    // 00:30 the next day in Italy, when 48 hours apply again and the revision has stood 35.
    let again = itwiki
        .import(&pool, "2026-12-16T23:30:00Z")
        .await
        .expect("import");
    assert_eq!(again.saved, saved(0, 0, 0, LISTED));
    assert_eq!(memberships(&pool).await, read);
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_revision_read_and_later_reverted_gives_way_to_the_one_before(pool: PgPool) {
    let itwiki =
        revised_before_a_matchday(&pool, "2026-12-16T19:45:00Z", "2026-12-15T12:00:00Z").await;
    itwiki
        .import(&pool, "2026-12-16T21:00:00Z")
        .await
        .expect("import");
    itwiki.stub.tag(INTER, 153_830_000, "mw-reverted");
    itwiki
        .import(&pool, "2026-12-16T23:30:00Z")
        .await
        .expect("import");
    let lautaro = &memberships(&pool).await["Lautaro Martínez"];
    assert_eq!(
        (lautaro.shirt_number, lautaro.revision_id),
        (Some(10), 153_816_895)
    );
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn a_busy_page_still_finds_its_settled_and_its_last_read_revision(pool: PgPool) {
    let itwiki =
        revised_before_a_matchday(&pool, "2026-12-16T19:45:00Z", "2026-12-15T12:00:00Z").await;
    itwiki
        .import(&pool, "2026-12-16T21:00:00Z")
        .await
        .expect("import");
    // Sixty unsettled edits after the one read, more than one history request returns.
    for (revid, minute) in (153_850_000..).zip(0..60) {
        let at = format!("2026-12-16T22:{minute:02}:00Z");
        itwiki
            .stub
            .revise(INTER, revid, &at, page(INTER).to_owned());
    }
    itwiki
        .import(&pool, "2026-12-16T23:30:00Z")
        .await
        .expect("import");
    let lautaro = &memberships(&pool).await["Lautaro Martínez"];
    assert_eq!(
        (lautaro.shirt_number, lautaro.revision_id),
        (Some(9), 153_830_000)
    );
}
