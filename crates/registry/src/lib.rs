//! The football registry, imported only from openly licensed sources.

mod http;
pub mod itwiki;
mod mediawiki;
mod provenance;
mod sparql;
pub mod wikidata;
mod wikitext;

use std::fmt;
use std::str::FromStr;

pub use http::Endpoint;
pub use mediawiki::MediaWiki;
pub use sparql::Sparql;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0:?} is not a season: write it like 2026-27")]
    SeasonName(String),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error("the server answered {0}")]
    Status(reqwest::StatusCode),
    #[error("malformed response: {0}")]
    Malformed(String),
    #[error("Wikidata has no Serie A season {0}")]
    NoSeason(SeasonName),
    #[error("Wikidata has several Serie A seasons {0}")]
    SeveralSeasons(SeasonName),
    #[error("{item} has no single {property} that an open source supports")]
    Missing {
        item: wikidata::Qid,
        property: wikidata::Property,
    },
    #[error("Wikidata lists {listed} Serie A clubs in {season}, but the season has {participants}")]
    ClubCount {
        season: SeasonName,
        listed: usize,
        participants: usize,
    },
    #[error("{0} has no Italian, English or language-independent label")]
    Unnamed(wikidata::Qid),
    #[error(
        "the registry has no clubs in Serie A {0}: run `fantasma import wikidata --season {0}` first"
    )]
    NotImported(SeasonName),
    #[error("{0} has no Italian Wikipedia article")]
    NoArticle(wikidata::Qid),
    #[error("Italian Wikipedia has no page {0:?}")]
    NoPage(String),
    #[error("{page:?} has no revision that has stood unreverted for {hours} hours")]
    Unsettled { page: String, hours: i64 },
    #[error("{page:?} has a squad row with no name or an unknown role: {row}")]
    Row { page: String, row: String },
    #[error("{page:?} lists {listed} players with the club, outside the 18 to 45 a squad has")]
    SquadSize { page: String, listed: usize },
    #[error("{page:?} has a league match that does not name both clubs: {block}")]
    Match { page: String, block: String },
    #[error("{page:?} names no one club in every league match")]
    NoOwnName { page: String },
    #[error("{name:?} is how both {first:?} and {second:?} name their club")]
    SameName {
        name: String,
        first: String,
        second: String,
    },
    #[error("{page:?} lists matchdays {listed:?}, not each of 1 to {rounds} once")]
    Matchdays {
        page: String,
        listed: Vec<i16>,
        rounds: i16,
    },
    #[error("{home} v {away} on matchday {matchday} is on one club's page only")]
    Unpaired {
        matchday: i16,
        home: String,
        away: String,
    },
    #[error(transparent)]
    Store(#[from] fantasma_store::Error),
}

/// A season named by the years it spans, like `2026-27`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeasonName {
    start_year: u16,
}

impl SeasonName {
    #[must_use]
    pub fn start_year(self) -> u16 {
        self.start_year
    }
}

impl FromStr for SeasonName {
    type Err = Error;

    fn from_str(name: &str) -> Result<Self, Error> {
        let invalid = || Error::SeasonName(name.to_owned());
        let (start, end) = name.split_once('-').ok_or_else(invalid)?;
        let digits = |s: &str, len| s.len() == len && s.bytes().all(|b| b.is_ascii_digit());
        if !digits(start, 4) || !digits(end, 2) {
            return Err(invalid());
        }
        let start_year: u16 = start.parse().map_err(|_| invalid())?;
        let end: u16 = end.parse().map_err(|_| invalid())?;
        if (start_year + 1) % 100 != end {
            return Err(invalid());
        }
        Ok(Self { start_year })
    }
}

impl fmt::Display for SeasonName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:04}-{:02}",
            self.start_year,
            (self.start_year + 1) % 100
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_season_spans_two_consecutive_years() {
        for name in ["2026-27", "1999-00"] {
            let season: SeasonName = name.parse().expect("a season");
            assert_eq!(season.to_string(), name);
        }
        assert_eq!(
            "2026-27"
                .parse::<SeasonName>()
                .expect("a season")
                .start_year(),
            2026
        );
        for name in [
            "2026-28",
            "2026/27",
            "2026-2027",
            "26-27",
            "2026",
            "+026-27",
            "abcd-ef",
        ] {
            assert!(
                matches!(name.parse::<SeasonName>(), Err(Error::SeasonName(_))),
                "{name}"
            );
        }
    }
}
