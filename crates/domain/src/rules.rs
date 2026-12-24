//! A league's rules: the parameters and formulas its members agreed on, as one versioned JSON
//! document. Fantasma runs the fixed scoring skeleton with them; the fantavoto formula is only
//! stored and served, for clients to apply.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use utoipa::ToSchema;

use crate::Role;
use crate::formula::{Formula, FormulaError, Hook};

/// The document version this build reads and writes.
pub const SCHEMA_VERSION: u16 = 1;
/// Outfield players in a lineup; the goalkeeper makes eleven.
pub const OUTFIELD: u8 = 10;
pub const LINEUP: u8 = OUTFIELD + 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    /// Always 1 for now.
    pub schema_version: u16,
    pub roster: Roster,
    pub lineup: Lineup,
    pub substitutions: Substitutions,
    /// CEL over one player's match: `vote`, `goals`, `assists`, `penalties_scored`,
    /// `penalties_missed`, `penalties_saved`, `own_goals`, `yellow_cards`, `red_cards`,
    /// `goals_conceded`, `clean_sheet`, `role`. `goals` counts every goal, penalties included;
    /// `penalties_scored` counts the ones from the spot. Returns hundredths. Clients evaluate it
    /// with their own data; Fantasma never does.
    pub fantavoto: String,
    /// CEL over `players` (the eleven who count, each `{role, vote, fantavoto}`) and `home`.
    /// Returns the team's total in hundredths.
    pub team_score: String,
    /// CEL over `home_total` and `away_total`. Returns `{'home': goals, 'away': goals}`.
    pub match_result: String,
    pub points: Points,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Roster {
    /// Credits each team has at the auction.
    pub budget: u32,
    /// Players in a full roster.
    pub size: u8,
    pub roles: Quotas,
}

/// How many players of each role a roster holds, as `[min, max]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Quotas {
    #[schema(value_type = [u8; 2])]
    pub goalkeeper: Quota,
    #[schema(value_type = [u8; 2])]
    pub defender: Quota,
    #[schema(value_type = [u8; 2])]
    pub midfielder: Quota,
    #[schema(value_type = [u8; 2])]
    pub forward: Quota,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "[u8; 2]", into = "[u8; 2]")]
pub struct Quota {
    pub min: u8,
    pub max: u8,
}

impl From<[u8; 2]> for Quota {
    fn from([min, max]: [u8; 2]) -> Self {
        Self { min, max }
    }
}

impl From<Quota> for [u8; 2] {
    fn from(quota: Quota) -> Self {
        [quota.min, quota.max]
    }
}

impl Quotas {
    #[must_use]
    pub fn of(self, role: Role) -> Quota {
        match role {
            Role::Goalkeeper => self.goalkeeper,
            Role::Defender => self.defender,
            Role::Midfielder => self.midfielder,
            Role::Forward => self.forward,
        }
    }

    fn all(self) -> [Quota; 4] {
        [
            self.goalkeeper,
            self.defender,
            self.midfielder,
            self.forward,
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Lineup {
    /// Allowed formations, defenders-midfielders-forwards, such as `3-4-3`.
    #[schema(value_type = Vec<String>, example = json!(["3-4-3", "4-4-2"]))]
    pub formations: Vec<Formation>,
    /// Players on the bench, in the order they come on.
    pub bench: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Formation {
    pub defenders: u8,
    pub midfielders: u8,
    pub forwards: u8,
}

impl fmt::Display for Formation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}-{}-{}",
            self.defenders, self.midfielders, self.forwards
        )
    }
}

impl FromStr for Formation {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let invalid = || format!("{text:?} is not a formation like 3-4-3");
        let mut lines = text.split('-').map(|line| {
            (line.len() == 1)
                .then(|| line.parse::<u8>().ok())
                .flatten()
                .ok_or_else(invalid)
        });
        let formation = Self {
            defenders: lines.next().ok_or_else(invalid)??,
            midfielders: lines.next().ok_or_else(invalid)??,
            forwards: lines.next().ok_or_else(invalid)??,
        };
        if lines.next().is_some() {
            return Err(invalid());
        }
        Ok(formation)
    }
}

impl Serialize for Formation {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Formation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// How the bench covers starters who did not play.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "strategy", rename_all = "snake_case", deny_unknown_fields)]
pub enum Substitutions {
    /// Bench players come on in their bench order, up to `max`; with `same_role`, only for a
    /// starter of their own role.
    BenchOrder { max: u8, same_role: bool },
}

/// League table points for a head-to-head result. Whole points: scores are in hundredths,
/// table points are not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Points {
    pub win: u8,
    pub draw: u8,
    pub loss: u8,
}

/// Why a rules document was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invalid {
    /// Not JSON, or not this document's shape.
    Shape(String),
    SchemaVersion(u16),
    Roster(&'static str),
    Lineup(String),
    Substitutions(&'static str),
    Points(&'static str),
    Formula {
        hook: Hook,
        error: FormulaError,
    },
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Shape(error) => write!(f, "{error}"),
            Self::SchemaVersion(version) => write!(
                f,
                "schema_version {version} is not supported; this server reads {SCHEMA_VERSION}"
            ),
            Self::Roster(error) => write!(f, "roster: {error}"),
            Self::Lineup(error) => write!(f, "lineup: {error}"),
            Self::Substitutions(error) => write!(f, "substitutions: {error}"),
            Self::Points(error) => write!(f, "points: {error}"),
            Self::Formula { hook, error } => write!(f, "{}: {error}", hook.name()),
        }
    }
}

impl std::error::Error for Invalid {}

/// Rules that passed every check, with their formulas compiled.
#[derive(Debug)]
pub struct Checked {
    pub rules: Rules,
    pub fantavoto: Formula,
    pub team_score: Formula,
    pub match_result: Formula,
}

impl Rules {
    /// Parses and checks a rules document.
    pub fn from_json(json: &[u8]) -> Result<Checked, Invalid> {
        let rules: Self =
            serde_json::from_slice(json).map_err(|error| Invalid::Shape(error.to_string()))?;
        rules.check()
    }

    pub fn check(self) -> Result<Checked, Invalid> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(Invalid::SchemaVersion(self.schema_version));
        }
        self.check_roster()?;
        self.check_lineup()?;
        let Substitutions::BenchOrder { max, .. } = self.substitutions;
        if max > self.lineup.bench {
            return Err(Invalid::Substitutions("max is larger than the bench"));
        }
        let Points { win, draw, loss } = self.points;
        if !(win >= draw && draw >= loss) {
            return Err(Invalid::Points(
                "a win must be worth at least a draw, and a draw a loss",
            ));
        }
        let compile = |hook, source: &str| {
            Formula::compile(hook, source).map_err(|error| Invalid::Formula { hook, error })
        };
        let fantavoto = compile(Hook::Fantavoto, &self.fantavoto)?;
        let team_score = compile(Hook::TeamScore, &self.team_score)?;
        let match_result = compile(Hook::MatchResult, &self.match_result)?;
        Ok(Checked {
            rules: self,
            fantavoto,
            team_score,
            match_result,
        })
    }

    fn check_roster(&self) -> Result<(), Invalid> {
        let roster = &self.roster;
        let quotas = roster.roles.all();
        if quotas.iter().any(|quota| quota.min > quota.max) {
            return Err(Invalid::Roster("a role's min is above its max"));
        }
        let fewest: u32 = quotas.iter().map(|quota| u32::from(quota.min)).sum();
        let most: u32 = quotas.iter().map(|quota| u32::from(quota.max)).sum();
        if !(fewest..=most).contains(&u32::from(roster.size)) {
            return Err(Invalid::Roster("size does not fit the role quotas"));
        }
        if roster.roles.goalkeeper.max == 0 {
            return Err(Invalid::Roster("a roster needs a goalkeeper"));
        }
        if roster.budget == 0 {
            return Err(Invalid::Roster("budget must be positive"));
        }
        Ok(())
    }

    fn check_lineup(&self) -> Result<(), Invalid> {
        let lineup = &self.lineup;
        let roles = self.roster.roles;
        if lineup.formations.is_empty() {
            return Err(Invalid::Lineup("at least one formation".into()));
        }
        for (n, formation) in lineup.formations.iter().enumerate() {
            let Formation {
                defenders,
                midfielders,
                forwards,
            } = *formation;
            if defenders + midfielders + forwards != OUTFIELD {
                return Err(Invalid::Lineup(format!(
                    "{formation} does not field {OUTFIELD} outfield players"
                )));
            }
            if [defenders, midfielders, forwards].contains(&0) {
                return Err(Invalid::Lineup(format!("{formation} leaves a line empty")));
            }
            if defenders > roles.defender.max
                || midfielders > roles.midfielder.max
                || forwards > roles.forward.max
            {
                return Err(Invalid::Lineup(format!(
                    "{formation} needs more players of a role than a roster holds"
                )));
            }
            if lineup.formations[..n].contains(formation) {
                return Err(Invalid::Lineup(format!("{formation} is listed twice")));
            }
        }
        if u16::from(LINEUP) + u16::from(lineup.bench) > u16::from(self.roster.size) {
            return Err(Invalid::Lineup(
                "the eleven and the bench do not fit in a roster".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn classic() -> Value {
        json!({
            "schema_version": 1,
            "roster": {
                "budget": 500,
                "size": 25,
                "roles": {"goalkeeper": [3, 3], "defender": [8, 8], "midfielder": [8, 8], "forward": [6, 6]}
            },
            "lineup": {
                "formations": ["3-4-3", "3-5-2", "4-3-3", "4-4-2", "4-5-1", "5-3-2", "5-4-1"],
                "bench": 7
            },
            "substitutions": {"strategy": "bench_order", "max": 3, "same_role": true},
            "fantavoto": "vote + goals * 300 + assists * 100 - yellow_cards * 50 - red_cards * 100",
            "team_score": "players.map(p, p.fantavoto).sum() + (home ? 100 : 0)",
            "match_result": "{'home': goals(home_total, 6600, 600), 'away': goals(away_total, 6600, 600)}",
            "points": {"win": 3, "draw": 1, "loss": 0}
        })
    }

    fn check(document: &Value) -> Result<Checked, Invalid> {
        Rules::from_json(document.to_string().as_bytes())
    }

    fn with(path: &[&str], value: Value) -> Value {
        let mut document = classic();
        let mut target = &mut document;
        for key in &path[..path.len() - 1] {
            target = &mut target[*key];
        }
        target[path[path.len() - 1]] = value;
        document
    }

    #[test]
    fn classic_round_trips() {
        let checked = check(&classic()).expect("valid");
        assert_eq!(checked.rules.lineup.formations[0].to_string(), "3-4-3");
        assert_eq!(
            serde_json::to_value(&checked.rules).expect("json"),
            classic()
        );
    }

    #[test]
    fn refuses_unknown_fields_and_versions() {
        assert!(matches!(
            check(&with(&["roster", "salary_cap"], json!(1))),
            Err(Invalid::Shape(_))
        ));
        assert!(matches!(
            check(&with(&["substitutions", "strategy"], json!("coin_toss"))),
            Err(Invalid::Shape(_))
        ));
        assert_eq!(
            check(&with(&["schema_version"], json!(2))).err(),
            Some(Invalid::SchemaVersion(2))
        );
    }

    #[test]
    fn formations_field_ten_from_the_roster() {
        for formation in [
            "3-4-4", "0-5-5", "4-4", "4-4-2-0", "10-0-0", "a-b-c", "4-4-02",
        ] {
            let document = with(&["lineup", "formations"], json!([formation]));
            assert!(
                matches!(
                    check(&document),
                    Err(Invalid::Lineup(_) | Invalid::Shape(_))
                ),
                "{formation}"
            );
        }
        assert!(matches!(
            check(&with(&["lineup", "formations"], json!(["4-4-2", "4-4-2"]))),
            Err(Invalid::Lineup(_))
        ));
        assert!(matches!(
            check(&with(&["lineup", "formations"], json!([]))),
            Err(Invalid::Lineup(_))
        ));
        let short = with(&["roster", "roles", "forward"], json!([2, 2]));
        let short = {
            let mut short = short;
            short["roster"]["size"] = json!(21);
            short["lineup"]["bench"] = json!(7);
            short
        };
        assert!(matches!(check(&short), Err(Invalid::Lineup(_))));
    }

    #[test]
    fn rosters_hold_their_quotas() {
        for (path, value) in [
            (&["roster", "size"][..], json!(30)),
            (&["roster", "size"][..], json!(20)),
            (&["roster", "roles", "goalkeeper"][..], json!([4, 3])),
            (&["roster", "roles", "goalkeeper"][..], json!([0, 0])),
            (&["roster", "budget"][..], json!(0)),
        ] {
            assert!(
                matches!(check(&with(path, value.clone())), Err(Invalid::Roster(_))),
                "{path:?} = {value}"
            );
        }
    }

    #[test]
    fn substitutions_and_points_make_sense() {
        assert!(matches!(
            check(&with(&["substitutions", "max"], json!(8))),
            Err(Invalid::Substitutions(_))
        ));
        assert!(matches!(
            check(&with(&["points", "draw"], json!(4))),
            Err(Invalid::Points(_))
        ));
        assert!(matches!(
            check(&with(&["lineup", "bench"], json!(15))),
            Err(Invalid::Lineup(_))
        ));
    }

    #[test]
    fn formulas_are_checked_on_save() {
        let invalid = check(&with(&["team_score"], json!("players.size() + vote")))
            .expect_err("vote is not a team_score variable");
        assert_eq!(
            invalid.to_string(),
            "team_score: uses `vote`, which this formula cannot see"
        );
        assert!(matches!(
            check(&with(&["fantavoto"], json!("players"))),
            Err(Invalid::Formula {
                hook: Hook::Fantavoto,
                ..
            })
        ));
    }
}
