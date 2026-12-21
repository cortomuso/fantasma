//! Fantacalcio rules and scoring, free of I/O, clocks and randomness.

pub mod formula;
pub mod rules;
pub mod templates;

pub use formula::{Counted, Formula, FormulaError, Hook, Performance};
pub use rules::{
    Checked, Formation, Invalid, Lineup, Points, Quota, Quotas, Roster, Rules, Substitutions,
};
pub use templates::{TEMPLATES, Template, classic, default_rules};

/// A player's role in Classic fantacalcio, as rules and formulas name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    Goalkeeper,
    Defender,
    Midfielder,
    Forward,
}

impl Role {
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
