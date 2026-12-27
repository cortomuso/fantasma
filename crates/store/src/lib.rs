mod accounts;
mod changes;
mod clients;
mod competitions;
mod export;
mod fantavoti;
mod following;
mod grants;
mod league_data;
mod league_import;
mod leagues;
mod lineups;
mod oidc;
mod passkeys;
mod refresh;
mod registry;
mod rules;
mod scoring;
mod teams;

use std::time::Duration;

use sqlx::migrate::{MigrateError, Migrator};
use sqlx::postgres::{PgPool, PgPoolOptions};
use uuid::Uuid;

pub use accounts::{Account, REPLICA_WAIT, SWEEP_BATCH, Session, SignIn, TokenHash};
pub use changes::{Change, LeagueChanges, NumberedChange, StoredChange};
pub use clients::{Client, ClientMetadata};
pub use competitions::{
    ChangedRound, Changing, CompetitionMatch, CompetitionResults, CompetitionRound,
    CompetitionRounds, CreatedCompetition, Draw, LeagueCompetition, MAX_COMPETITIONS,
    NewCompetition, NewRound, Pairing, RoundChange, RoundRun, ScoredMatch, ScoredSide, Totals,
    Unavailable,
};
pub use export::{
    AccountData, DELETED_MEMBER, DELETED_PUBLISHER, FantavotiSetRecord, FormulaOnePlacingRecord,
    LineupRecord, MatchResultRecord, MembershipRecord, RefreshRecord, ScoringRunRecord,
    SessionRecord, TeamRecord, TeamScoreRecord,
};
pub use fantavoti::{
    CreatedPublisher, Fantavoti, FantavotiSet, MAX_PUBLISHERS, PublishedFantavoti, Publisher,
};
pub use following::{Followed, FollowedPublisher, LeagueFantavoti, NeededFormula, NeededFormulas};
pub use grants::{Gone, Grant};
pub use league_data::{
    LeagueData, LeagueMemberRecord, LeagueSeasonRecord, MatchRecord, PlayerRecord, ResultRecord,
    RosterRecord, RoundRecord, RulesRecord, SeasonCompetition, SeasonLineup, SeasonRun, SeasonTeam,
    TeamRunScore,
};
pub use league_import::{Imported, KnownSeason, LeagueToImport, SeasonToImport};
pub use leagues::{
    AddedSeason, Invite, Joined, LeagueMember, LeagueSeason, MyLeague, Refusal, Role,
};
pub use lineups::{
    JudgedLineup, LineupVersion, LineupVersions, MatchdayLineup, Selection, Submitted,
};
pub use oidc::{CodeGrant, RedeemedCode, Redemption, RotationPolicy, StoredKey};
pub use passkeys::{Added, Ceremony, MAX_PASSKEYS, Passkey, PasskeyCredential};
pub use refresh::{ActiveRefresh, RefreshGrant, RefreshLifetime, Rotation};
pub use registry::{
    CalendarImport, Club, Competition, Fixture, Licence, Matchday, Member, Player, PlayerKey,
    Position, SavedCalendar, SavedSeason, SavedSquads, Season, SeasonImport, SeasonPlayer, Source,
    Squad, SquadImport, Stored, Written,
};

pub use rules::{Published, RulesVersion};
pub use scoring::{
    Advanced, Candidate, CupToAdvance, LeagueMatchday, LineupToScore, MAX_ATTEMPTS, MAX_GOALS,
    MAX_TOTAL, MatchResult, MatchToScore, MatchdayState, Outdated, Processed, QueuedMatchday,
    Requested, Results, RoundToWrite, Run, Scored, ScoredLineup, ScoredMatchday, ScoringInputs,
    Standing, TeamResult, TeamScore, TeamToScore,
};
pub use teams::{Bought, CreatedTeam, Moved, Purchase, Released, RosterEntry, Team, Traded};

pub static MIGRATOR: Migrator = sqlx::migrate!();

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    #[error(transparent)]
    Migrate(#[from] MigrateError),
    #[error(
        "the database is empty or older than this version: run `fantasma migrate`, or `serve` with FANTASMA_MIGRATE=true"
    )]
    NotMigrated,
    /// A write committed on the primary but the replica did not show it within `REPLICA_WAIT`.
    #[error("the replica did not catch up")]
    ReplicaBehind,
    /// A squad or a fixture names a club the season does not have, so nothing was written.
    #[error("club {club_id} is not entered in season {season_id}")]
    NotInSeason { club_id: Uuid, season_id: Uuid },
    /// Scoring stopped for a reason that has nothing to do with the league, so nothing was written.
    #[error("scoring was interrupted: {0}")]
    Interrupted(String),
}

#[derive(Debug, Clone)]
pub struct Config {
    pub write_url: String,
    pub read_url: Option<String>,
    pub max_connections: u32,
    pub acquire_timeout: Duration,
}

/// Every transaction takes its locks in one order, so that no two deadlock: the account and the
/// client, league memberships in id order, then everything else, codes before refresh tokens, and
/// last the leagues whose changes it records, in id order.
#[derive(Debug, Clone)]
pub struct Db {
    write: PgPool,
    /// A replica, which may lag the primary; without one, reads go to the primary.
    replica: Option<PgPool>,
}

impl Db {
    pub async fn connect(config: &Config) -> Result<Self, Error> {
        let options = PgPoolOptions::new()
            .max_connections(config.max_connections)
            .acquire_timeout(config.acquire_timeout);
        let write = options.clone().connect(&config.write_url).await?;
        let replica = match &config.read_url {
            Some(url) => Some(options.connect(url).await?),
            None => None,
        };
        Ok(Self { write, replica })
    }

    #[must_use]
    pub fn from_pool(pool: PgPool) -> Self {
        Self {
            write: pool,
            replica: None,
        }
    }

    #[must_use]
    pub fn with_replica(write: PgPool, replica: PgPool) -> Self {
        Self {
            write,
            replica: Some(replica),
        }
    }

    pub async fn migrate(&self) -> Result<(), Error> {
        MIGRATOR.run(&self.write).await?;
        Ok(())
    }

    /// Fails with `NotMigrated` unless every migration of this version has run. The database may
    /// have newer ones: that is a rollback.
    pub async fn check_migrated(&self) -> Result<(), Error> {
        let recorded =
            sqlx::query_scalar::<_, bool>("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
                .fetch_one(&self.write)
                .await?;
        if !recorded {
            return Err(Error::NotMigrated);
        }
        let applied =
            sqlx::query_scalar::<_, i64>("SELECT version FROM _sqlx_migrations WHERE success")
                .fetch_all(&self.write)
                .await?;
        if MIGRATOR
            .iter()
            .all(|migration| applied.contains(&migration.version))
        {
            Ok(())
        } else {
            Err(Error::NotMigrated)
        }
    }

    pub async fn ping(&self) -> Result<(), Error> {
        sqlx::query("SELECT 1").execute(&self.write).await?;
        sqlx::query("SELECT 1").execute(self.read()).await?;
        Ok(())
    }

    #[must_use]
    pub fn write(&self) -> &PgPool {
        &self.write
    }

    #[must_use]
    pub fn read(&self) -> &PgPool {
        self.replica.as_ref().unwrap_or(&self.write)
    }
}
