#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "registry_source", rename_all = "lowercase")]
pub enum Source {
    Wikidata,
    Openfootball,
}

impl Source {
    #[must_use]
    pub fn licence(self) -> Licence {
        match self {
            Self::Wikidata | Self::Openfootball => Licence::Cc0,
        }
    }
}

/// Postgres holds the same allowlist, so a row under any other licence cannot be stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "open_licence")]
pub enum Licence {
    #[sqlx(rename = "CC0-1.0")]
    Cc0,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "player_position", rename_all = "lowercase")]
pub enum Position {
    Goalkeeper,
    Defender,
    Midfielder,
    Forward,
}
