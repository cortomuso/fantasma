//! Fantacalcio rules and scoring, free of I/O, clocks and randomness.

pub mod calendar;
pub mod cup;
pub mod formula;
pub mod formula_one;
pub mod lineup;
pub mod roster;
pub mod rules;
pub mod scoring;
pub mod table;
pub mod templates;

pub use calendar::{Format, Match, Round, Unplayable, check_rounds, round_robin};
pub use cup::{Cup, DecidedBy, Groups, Infeasible, Stage, Tie};
pub use formula::{Counted, Formula, FormulaError, Hook, Performance};
pub use lineup::{Unfielded, check_lineup};
pub use roster::{Entry, Held, MIN_PRICE, Refused, RoleCounts, Unfit, admit, fits};
pub use rules::{
    Checked, Formation, Invalid, Lineup, LineupVisibility, MissingLineup, Points, Quota, Quotas,
    Releases, Roster, Rules, Substitutions, TieBreaker,
};
pub use scoring::{Fielded, Pick, Place, TeamScore, score_team};
pub use table::{Side, Standing, table};
pub use templates::{TEMPLATES, Template, classic, default_rules};

/// A player's role in Classic fantacalcio, as rules and formulas name it. Ordered from the goal
/// forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    Goalkeeper,
    Defender,
    Midfielder,
    Forward,
}

impl Role {
    pub const ALL: [Self; 4] = [
        Self::Goalkeeper,
        Self::Defender,
        Self::Midfielder,
        Self::Forward,
    ];

    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Goalkeeper => "goalkeeper",
            Self::Defender => "defender",
            Self::Midfielder => "midfielder",
            Self::Forward => "forward",
        }
    }
}
