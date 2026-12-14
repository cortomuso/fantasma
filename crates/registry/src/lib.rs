//! The football registry, imported only from openly licensed sources.

mod provenance;
mod sparql;
pub mod wikidata;

use std::fmt;
use std::str::FromStr;

pub use sparql::{Endpoint, Sparql};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0:?} is not a season: write it like 2026-27")]
    SeasonName(String),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error("the SPARQL endpoint answered {0}")]
    Status(reqwest::StatusCode),
    #[error("malformed SPARQL results: {0}")]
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
    #[error("{0} has neither an Italian nor an English label")]
    Unnamed(wikidata::Qid),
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
