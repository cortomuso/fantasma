//! Serie A seasons, clubs and players from Wikidata, which publishes everything under CC0.

use std::collections::BTreeMap;
use std::fmt;

use fantasma_store::{
    Club, Competition, Db, Player, Position, SavedSeason, Season, SeasonImport, Source,
};
use serde::Deserialize;
use time::format_description::well_known::Rfc3339;
use time::{Date, OffsetDateTime};

use crate::provenance::{is_provider_item, is_provider_url};
use crate::{Error, SeasonName, Sparql};

const ENTITY: &str = "http://www.wikidata.org/entity/";
pub(crate) const SERIE_A: &str = "Q15804";
/// Wikidata's precision for a time given to the day; a coarser time names no date to store.
const DAY_PRECISION: &str = "11";

/// A Wikidata item id like `Q631`. Only digits follow the `Q`, so it can go into a query as is.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Qid(String);

impl Qid {
    pub(crate) fn new(id: &str) -> Result<Self, Error> {
        id.strip_prefix('Q')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .then(|| Self(id.to_owned()))
            .ok_or_else(|| Error::Malformed(format!("{id} is not a Wikidata item")))
    }

    fn from_uri(uri: &str) -> Result<Self, Error> {
        uri.strip_prefix(ENTITY).map_or_else(
            || Err(Error::Malformed(format!("{uri} is not a Wikidata item"))),
            Self::new,
        )
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Qid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The Wikidata properties the import reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Property {
    MemberOfSportsTeam,
    League,
    PositionPlayed,
    DateOfBirth,
    StartTime,
    EndTime,
    NumberOfParticipants,
}

impl Property {
    const ALL: [Self; 7] = [
        Self::MemberOfSportsTeam,
        Self::League,
        Self::PositionPlayed,
        Self::DateOfBirth,
        Self::StartTime,
        Self::EndTime,
        Self::NumberOfParticipants,
    ];

    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::MemberOfSportsTeam => "P54",
            Self::League => "P118",
            Self::PositionPlayed => "P413",
            Self::DateOfBirth => "P569",
            Self::StartTime => "P580",
            Self::EndTime => "P582",
            Self::NumberOfParticipants => "P1132",
        }
    }
}

impl fmt::Display for Property {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// The values of "position played" (P413) on Serie A players, and the role each one plays.
/// A position missing here leaves the player's role unknown.
#[rustfmt::skip]
const POSITIONS: &[(&str, Position)] = &[
    ("Q201330", Position::Goalkeeper),    // goalkeeper
    ("Q336286", Position::Defender),      // defender
    ("Q268258", Position::Defender),      // centre-back
    ("Q90173132", Position::Defender),    // full-back
    ("Q124355618", Position::Defender),   // right-back
    ("Q124650007", Position::Defender),   // left-back
    ("Q107213256", Position::Defender),   // wing-back
    ("Q904289", Position::Defender),      // stopper
    ("Q1489923", Position::Defender),     // sweeper
    ("Q193592", Position::Midfielder),    // midfielder
    ("Q18691898", Position::Midfielder),  // defensive midfielder
    ("Q6008848", Position::Midfielder),   // central midfielder
    ("Q90326494", Position::Midfielder),  // attacking midfielder
    ("Q16501245", Position::Midfielder),  // wide midfielder
    ("Q114358123", Position::Midfielder), // right midfielder
    ("Q114358125", Position::Midfielder), // left midfielder
    ("Q8025128", Position::Midfielder),   // wing half
    ("Q1201458", Position::Midfielder),   // playmaker
    ("Q280658", Position::Forward),       // forward
    ("Q9731197", Position::Forward),      // centre-forward
    ("Q1642283", Position::Forward),      // second striker
    ("Q11681748", Position::Forward),     // winger
    ("Q114358150", Position::Forward),    // right winger
    ("Q114358158", Position::Forward),    // left winger
    ("Q6037916", Position::Forward),      // inside forward
    ("Q3446915", Position::Forward),      // attacker
    ("Q543457", Position::Forward),       // the ice hockey forward, set on some footballers by mistake
];

const LABELS: &str = r#"SELECT ?subject ?it ?en ?mul WHERE {
  VALUES ?subject { {{items}} }
  OPTIONAL { ?subject rdfs:label ?it FILTER(LANG(?it) = "it") }
  OPTIONAL { ?subject rdfs:label ?en FILTER(LANG(?en) = "en") }
  OPTIONAL { ?subject rdfs:label ?mul FILTER(LANG(?mul) = "mul") }
}"#;

// A statement query names its subjects and their statements in %statements; the shared head and
// tail add labels and one row per reference. Named subqueries make the Query Service run the
// selection first, which keeps every query well under its 60 second limit.
const STATEMENTS_SELECT: &str = "SELECT DISTINCT ?subject ?it ?en ?mul ?property ?statement ?value \
                                 ?precision ?reference ?statedIn ?url\n";

const STATEMENTS_WHERE: &str = r#"
WHERE {
  INCLUDE %statements
  OPTIONAL { ?subject rdfs:label ?it FILTER(LANG(?it) = "it") }
  OPTIONAL { ?subject rdfs:label ?en FILTER(LANG(?en) = "en") }
  OPTIONAL { ?subject rdfs:label ?mul FILTER(LANG(?mul) = "mul") }
  OPTIONAL {
    ?statement prov:wasDerivedFrom ?reference .
    OPTIONAL { ?reference pr:P248 ?statedIn }
    OPTIONAL { ?reference pr:P854 ?url }
  }
}"#;

/// The Serie A season starting in `{{start_year}}`: its dates and number of participants.
const SEASON: &str = r#"WITH {
  SELECT ?subject WHERE {
    ?subject wdt:P3450 wd:Q15804 ; wdt:P580 ?opening .
    FILTER(YEAR(?opening) = {{start_year}})
  }
} AS %season
WITH {
  SELECT ?subject ?property ?statement ?value ?precision WHERE {
    {
      INCLUDE %season
      ?subject p:P580 ?statement .
      ?statement a wikibase:BestRank ; psv:P580 ?time .
      ?time wikibase:timeValue ?value ; wikibase:timePrecision ?precision .
      BIND("P580" AS ?property)
    } UNION {
      INCLUDE %season
      ?subject p:P582 ?statement .
      ?statement a wikibase:BestRank ; psv:P582 ?time .
      ?time wikibase:timeValue ?value ; wikibase:timePrecision ?precision .
      BIND("P582" AS ?property)
    } UNION {
      INCLUDE %season
      ?subject p:P1132 ?statement .
      ?statement a wikibase:BestRank ; ps:P1132 ?value .
      BIND("P1132" AS ?property)
    }
  }
} AS %statements"#;

/// Clubs whose league (P118) is Serie A over the whole season. The qualifiers carry year
/// precision, so the season's years are compared, not its dates.
const CLUBS: &str = r#"WITH {
  SELECT ?subject ?property ?statement WHERE {
    ?subject p:P118 ?statement .
    ?statement ps:P118 wd:Q15804 ; pq:P580 ?start ; wikibase:rank ?rank .
    FILTER(?rank != wikibase:DeprecatedRank && YEAR(?start) <= {{start_year}})
    OPTIONAL { ?statement pq:P582 ?end }
    FILTER(!BOUND(?end) || YEAR(?end) >= {{end_year}})
    FILTER EXISTS { ?subject wdt:P31/wdt:P279* wd:Q476028 }
    BIND("P118" AS ?property)
  }
} AS %statements"#;

/// A club's squad on `{{on}}` with each player's birth date and positions. A membership (P54)
/// counts when it is not deprecated, started by then and has not ended, and the player has not
/// since joined another club that is not a national team (a transfer or a loan out).
const SQUAD: &str = r#"WITH {
  SELECT DISTINCT ?subject ?membership WHERE {
    ?subject p:P54 ?membership .
    ?membership ps:P54 wd:{{club}} ; pq:P580 ?start ; wikibase:rank ?rank .
    FILTER(?rank != wikibase:DeprecatedRank && ?start <= "{{on}}T00:00:00Z"^^xsd:dateTime)
    ?subject wdt:P31 wd:Q5 .
    OPTIONAL { ?membership pq:P582 ?end }
    FILTER(!BOUND(?end) || ?end > "{{on}}T00:00:00Z"^^xsd:dateTime)
    FILTER NOT EXISTS {
      ?subject p:P54 ?later . ?later ps:P54 ?other ; pq:P580 ?laterStart .
      FILTER(?other != wd:{{club}} && ?laterStart > ?start
             && ?laterStart <= "{{on}}T00:00:00Z"^^xsd:dateTime)
      OPTIONAL { ?later pq:P582 ?laterEnd }
      FILTER(!BOUND(?laterEnd) || ?laterEnd > "{{on}}T00:00:00Z"^^xsd:dateTime)
      FILTER NOT EXISTS { ?other wdt:P31/wdt:P279* wd:Q6979593 }
    }
  }
} AS %squad
WITH {
  SELECT ?subject ?property ?statement ?value ?precision WHERE {
    {
      INCLUDE %squad
      BIND(?membership AS ?statement)
      BIND("P54" AS ?property)
    } UNION {
      INCLUDE %squad
      ?subject p:P569 ?statement .
      ?statement a wikibase:BestRank ; psv:P569 ?time .
      ?time wikibase:timeValue ?value ; wikibase:timePrecision ?precision .
      BIND("P569" AS ?property)
    } UNION {
      INCLUDE %squad
      ?subject p:P413 ?statement .
      ?statement a wikibase:BestRank ; ps:P413 ?value .
      BIND("P413" AS ?property)
    }
  }
} AS %statements"#;

/// The Italian Wikipedia article about each of `{{items}}`.
const ITWIKI_ARTICLES: &str = r"SELECT ?subject ?title WHERE {
  VALUES ?subject { {{items}} }
  ?article schema:about ?subject ; schema:isPartOf <https://it.wikipedia.org/> ;
           schema:name ?title .
}";

/// The birth dates and positions of `{{items}}`. Their labels come from `LABELS`: a branch that
/// binds no statement here would join every reference in Wikidata.
const PLAYERS: &str = r#"WITH {
  SELECT ?subject WHERE { VALUES ?subject { {{items}} } }
} AS %players
WITH {
  SELECT ?subject ?property ?statement ?value ?precision WHERE {
    {
      INCLUDE %players
      ?subject p:P569 ?statement .
      ?statement a wikibase:BestRank ; psv:P569 ?time .
      ?time wikibase:timeValue ?value ; wikibase:timePrecision ?precision .
      BIND("P569" AS ?property)
    } UNION {
      INCLUDE %players
      ?subject p:P413 ?statement .
      ?statement a wikibase:BestRank ; ps:P413 ?value .
      BIND("P413" AS ?property)
    }
  }
} AS %statements"#;

/// The SPARQL `VALUES` for `items`.
fn values(items: &[Qid]) -> String {
    items
        .iter()
        .map(|item| format!("wd:{item}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn season_query(name: SeasonName) -> String {
    [STATEMENTS_SELECT, SEASON, STATEMENTS_WHERE]
        .concat()
        .replace("{{start_year}}", &name.start_year().to_string())
}

fn clubs_query(name: SeasonName) -> String {
    [STATEMENTS_SELECT, CLUBS, STATEMENTS_WHERE]
        .concat()
        .replace("{{start_year}}", &name.start_year().to_string())
        .replace("{{end_year}}", &(name.start_year() + 1).to_string())
}

fn squad_query(club: &Qid, on: Date) -> String {
    [STATEMENTS_SELECT, SQUAD, STATEMENTS_WHERE]
        .concat()
        .replace("{{club}}", &club.0)
        .replace("{{on}}", &on.to_string())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    subject: Term,
    it: Option<Term>,
    en: Option<Term>,
    mul: Option<Term>,
    property: Option<Term>,
    statement: Option<Term>,
    value: Option<Term>,
    precision: Option<Term>,
    reference: Option<Term>,
    stated_in: Option<Term>,
    url: Option<Term>,
}

#[derive(Deserialize)]
struct Term {
    value: String,
}

#[derive(Default)]
struct Item {
    it: Option<String>,
    en: Option<String>,
    /// The label for every language, which many people's items carry instead of `it` or `en`.
    mul: Option<String>,
    statements: BTreeMap<String, Statement>,
}

struct Statement {
    property: Property,
    value: Value,
    /// Each reference, and whether it cites a provider.
    references: BTreeMap<String, bool>,
}

enum Value {
    None,
    Item(Qid),
    /// A time, with no date when it is coarser than a day.
    Time(Option<Date>),
    Count(usize),
}

impl Item {
    fn name(&self) -> Option<&str> {
        self.it
            .as_deref()
            .or(self.en.as_deref())
            .or(self.mul.as_deref())
    }

    fn has(&self, property: Property) -> bool {
        self.statements.values().any(|s| s.property == property)
    }

    /// The value every `property` statement agrees on, skipping those `read` finds none in.
    fn agreed<T: PartialEq>(&self, property: Property, read: fn(&Value) -> Option<T>) -> Option<T> {
        let mut values = self
            .statements
            .values()
            .filter(|s| s.property == property)
            .filter_map(|s| read(&s.value));
        let first = values.next()?;
        values.all(|value| value == first).then_some(first)
    }
}

impl Statement {
    fn cited_only_by_providers(&self) -> bool {
        !self.references.is_empty() && self.references.values().all(|&provider| provider)
    }
}

impl Value {
    fn parse(
        property: Property,
        value: Option<&str>,
        precision: Option<&str>,
    ) -> Result<Self, Error> {
        let required = || {
            value.ok_or_else(|| Error::Malformed(format!("a {property} statement has no value")))
        };
        Ok(match property {
            Property::MemberOfSportsTeam | Property::League => Self::None,
            Property::PositionPlayed => Self::Item(Qid::from_uri(required()?)?),
            Property::DateOfBirth | Property::StartTime | Property::EndTime => {
                let time = required()?;
                Self::Time(
                    (precision == Some(DAY_PRECISION))
                        .then(|| OffsetDateTime::parse(time, &Rfc3339).ok())
                        .flatten()
                        .map(OffsetDateTime::date),
                )
            }
            Property::NumberOfParticipants => {
                let count = required()?;
                Self::Count(count.parse().map_err(|_| {
                    Error::Malformed(format!("{count} is not a number of participants"))
                })?)
            }
        })
    }

    fn date(&self) -> Option<Date> {
        match self {
            Self::Time(date) => *date,
            _ => None,
        }
    }

    fn count(&self) -> Option<usize> {
        match self {
            Self::Count(count) => Some(*count),
            _ => None,
        }
    }

    fn position(&self) -> Option<Position> {
        match self {
            Self::Item(qid) => POSITIONS
                .iter()
                .find(|(id, _)| *id == qid.0)
                .map(|&(_, position)| position),
            _ => None,
        }
    }
}

/// Groups result rows by item, statement and reference.
fn group(rows: Vec<Row>) -> Result<BTreeMap<Qid, Item>, Error> {
    let mut items: BTreeMap<Qid, Item> = BTreeMap::new();
    for row in rows {
        let item = items.entry(Qid::from_uri(&row.subject.value)?).or_default();
        if item.it.is_none() {
            item.it = row.it.map(|label| label.value);
        }
        if item.en.is_none() {
            item.en = row.en.map(|label| label.value);
        }
        if item.mul.is_none() {
            item.mul = row.mul.map(|label| label.value);
        }
        let Some(statement) = row.statement else {
            continue;
        };
        let property = row
            .property
            .and_then(|property| Property::ALL.into_iter().find(|p| p.id() == property.value))
            .ok_or_else(|| {
                Error::Malformed(format!("{} has no known property", statement.value))
            })?;
        let value = Value::parse(
            property,
            row.value.as_ref().map(|value| value.value.as_str()),
            row.precision
                .as_ref()
                .map(|precision| precision.value.as_str()),
        )?;
        let statement = item
            .statements
            .entry(statement.value)
            .or_insert_with(|| Statement {
                property,
                value,
                references: BTreeMap::new(),
            });
        if let Some(reference) = row.reference {
            let cites_provider = row.stated_in.is_some_and(|item| {
                item.value
                    .strip_prefix(ENTITY)
                    .is_some_and(is_provider_item)
            }) || row.url.is_some_and(|url| is_provider_url(&url.value));
            *statement.references.entry(reference.value).or_default() |= cites_provider;
        }
    }
    Ok(items)
}

#[derive(Debug, Default)]
pub struct Imported {
    pub saved: SavedSeason,
    /// Statements dropped because every reference cites a provider, by property.
    pub dropped: BTreeMap<Property, usize>,
    /// Players left out because only providers support their memberships.
    pub players_dropped: usize,
    /// Players left out for having no Italian, English or language-independent label.
    pub players_unnamed: usize,
}

/// Drops every statement that only providers support, counting them by property in `dropped`.
fn keep_open(
    mut items: BTreeMap<Qid, Item>,
    dropped: &mut BTreeMap<Property, usize>,
) -> BTreeMap<Qid, Item> {
    for item in items.values_mut() {
        item.statements.retain(|_, statement| {
            let provider_only = statement.cited_only_by_providers();
            if provider_only {
                *dropped.entry(statement.property).or_default() += 1;
            }
            !provider_only
        });
    }
    items
}

/// The player `item` describes, or `None` when it has no label to name them by.
fn player(qid: Qid, item: &Item) -> Option<Player> {
    Some(Player {
        name: item.name()?.to_owned(),
        date_of_birth: item.agreed(Property::DateOfBirth, Value::date),
        position: item.agreed(Property::PositionPlayed, Value::position),
        source_id: qid.0,
    })
}

impl Imported {
    fn keep_open(&mut self, items: BTreeMap<Qid, Item>) -> BTreeMap<Qid, Item> {
        keep_open(items, &mut self.dropped)
    }

    fn players(&mut self, items: BTreeMap<Qid, Item>) -> Vec<Player> {
        let mut players = Vec::with_capacity(items.len());
        for (qid, item) in items {
            if !item.has(Property::MemberOfSportsTeam) {
                self.players_dropped += 1;
                continue;
            }
            match player(qid, &item) {
                Some(player) => players.push(player),
                None => self.players_unnamed += 1,
            }
        }
        players
    }
}

/// The season and its number of participants, from the season query's items.
fn read_season(name: SeasonName, items: BTreeMap<Qid, Item>) -> Result<(Season, usize), Error> {
    let mut items = items.into_iter();
    let (qid, item) = items.next().ok_or(Error::NoSeason(name))?;
    if items.next().is_some() {
        return Err(Error::SeveralSeasons(name));
    }
    let missing = |property| Error::Missing {
        item: qid.clone(),
        property,
    };
    let starts_on = item
        .agreed(Property::StartTime, Value::date)
        .ok_or_else(|| missing(Property::StartTime))?;
    let ends_on = item
        .agreed(Property::EndTime, Value::date)
        .ok_or_else(|| missing(Property::EndTime))?;
    let participants = item
        .agreed(Property::NumberOfParticipants, Value::count)
        .ok_or_else(|| missing(Property::NumberOfParticipants))?;
    if starts_on >= ends_on {
        return Err(Error::Malformed(format!(
            "{qid} ends on {ends_on}, before it starts on {starts_on}"
        )));
    }
    let season = Season {
        source_id: qid.0,
        name: name.to_string(),
        starts_on,
        ends_on,
    };
    Ok((season, participants))
}

/// Imports Serie A `name` from Wikidata: the competition, the season, its clubs and the players in
/// their squads on `today`, or on the season's nearest day when `today` falls outside it.
/// Everything is fetched before anything is written, so a failed run writes nothing.
pub async fn import_season(
    db: &Db,
    sparql: &Sparql,
    name: SeasonName,
    today: Date,
) -> Result<Imported, Error> {
    let mut imported = Imported::default();
    let serie_a = Qid(SERIE_A.to_owned());
    let labels = group(
        sparql
            .select(&LABELS.replace("{{items}}", &values(std::slice::from_ref(&serie_a))))
            .await?,
    )?;
    let competition = Competition {
        name: labels
            .get(&serie_a)
            .and_then(Item::name)
            .ok_or_else(|| Error::Unnamed(serie_a.clone()))?
            .to_owned(),
        source_id: serie_a.0,
    };

    let items = group(sparql.select(&season_query(name)).await?)?;
    let (season, participants) = read_season(name, imported.keep_open(items))?;

    let items = group(sparql.select(&clubs_query(name)).await?)?;
    let clubs = imported
        .keep_open(items)
        .into_iter()
        .filter(|(_, item)| item.has(Property::League))
        .map(|(qid, item)| match item.name() {
            Some(name) => Ok((qid, name.to_owned())),
            None => Err(Error::Unnamed(qid)),
        })
        .collect::<Result<Vec<_>, Error>>()?;
    if clubs.len() != participants {
        return Err(Error::ClubCount {
            season: name,
            listed: clubs.len(),
            participants,
        });
    }

    let on = today.clamp(season.starts_on, season.ends_on);
    let mut rows = Vec::new();
    for (club, _) in &clubs {
        rows.extend(sparql.select(&squad_query(club, on)).await?);
    }
    let squads = imported.keep_open(group(rows)?);
    let players = imported.players(squads);

    imported.saved = db
        .save_season(&SeasonImport {
            source: Source::Wikidata,
            competition,
            season,
            clubs: clubs
                .into_iter()
                .map(|(qid, name)| Club {
                    source_id: qid.0,
                    name,
                })
                .collect(),
            players,
        })
        .await?;
    Ok(imported)
}

#[derive(Deserialize)]
struct Article {
    subject: Term,
    title: Term,
}

/// The title of the Italian Wikipedia article about each of `items` that has one.
pub(crate) async fn itwiki_articles(
    sparql: &Sparql,
    items: &[Qid],
) -> Result<BTreeMap<Qid, String>, Error> {
    let query = ITWIKI_ARTICLES.replace("{{items}}", &values(items));
    sparql
        .select::<Article>(&query)
        .await?
        .into_iter()
        .map(|article| Ok((Qid::from_uri(&article.subject.value)?, article.title.value)))
        .collect()
}

/// The players `items` describe, under the same provenance rule as a season import, 50 items at a
/// time. An item with no Italian, English or language-independent label is left out. Statements
/// dropped because only providers support them are counted in `dropped`.
pub(crate) async fn players(
    sparql: &Sparql,
    items: &[Qid],
    dropped: &mut BTreeMap<Property, usize>,
) -> Result<Vec<Player>, Error> {
    let mut players = Vec::with_capacity(items.len());
    for batch in items.chunks(50) {
        let items = values(batch);
        let mut rows = sparql.select(&LABELS.replace("{{items}}", &items)).await?;
        let statements = [STATEMENTS_SELECT, PLAYERS, STATEMENTS_WHERE]
            .concat()
            .replace("{{items}}", &items);
        rows.extend(sparql.select(&statements).await?);
        let described = keep_open(group(rows)?, dropped);
        players.extend(
            described
                .into_iter()
                .filter_map(|(qid, item)| player(qid, &item)),
        );
    }
    Ok(players)
}
