use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use fantasma_api::{Keys, Limits};
use fantasma_auth::redirect::{self, ApplicationType};
use fantasma_auth::{Kek, Mailer, SmtpMailer, Token, Unconfigured};
use fantasma_registry::{Endpoint, MediaWiki, SeasonName, Sparql, itwiki, wikidata};
use fantasma_store::Db;
use telemetry::LogFormat;
use time::OffsetDateTime;
use tokio::net::TcpListener;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::watch;
use url::Url;

mod telemetry;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
    #[command(flatten)]
    database: Database,
    #[arg(long, global = true, env = "FANTASMA_LOG_FORMAT", value_enum, default_value_t = LogFormat::Text)]
    log_format: LogFormat,
}

#[derive(Debug, Args)]
struct Database {
    #[arg(
        long = "database-url",
        global = true,
        env = "FANTASMA_DATABASE_URL",
        hide_env_values = true
    )]
    url: Option<String>,
    #[arg(
        long = "database-read-url",
        global = true,
        env = "FANTASMA_DATABASE_READ_URL",
        hide_env_values = true
    )]
    read_url: Option<String>,
    #[arg(
        long = "database-max-connections",
        global = true,
        env = "FANTASMA_DATABASE_MAX_CONNECTIONS",
        default_value_t = 20
    )]
    max_connections: u32,
}

impl Database {
    async fn connect(self) -> anyhow::Result<Db> {
        Ok(Db::connect(&fantasma_store::Config {
            write_url: self.url.context("FANTASMA_DATABASE_URL is required")?,
            read_url: self.read_url,
            max_connections: self.max_connections,
            acquire_timeout: Duration::from_secs(3),
        })
        .await?)
    }

    async fn connect_migrated(self) -> anyhow::Result<Db> {
        let db = self.connect().await?;
        db.check_migrated().await?;
        Ok(db)
    }
}

#[derive(Debug, Args)]
struct Mail {
    /// `smtps://user:pass@host`, `smtp://host?tls=required` or plain `smtp://localhost:1025`; without it sign-in is unavailable.
    #[arg(long = "smtp-url", env = "FANTASMA_SMTP_URL", hide_env_values = true)]
    smtp_url: Option<String>,
    #[arg(
        long = "mail-from",
        env = "FANTASMA_MAIL_FROM",
        default_value = "Fantasma <noreply@localhost>"
    )]
    from: String,
}

impl Mail {
    fn mailer(self) -> anyhow::Result<Arc<dyn Mailer>> {
        if let Some(url) = self.smtp_url {
            return Ok(Arc::new(SmtpMailer::new(&url, &self.from)?));
        }
        tracing::warn!("FANTASMA_SMTP_URL is unset: sign-in links cannot be sent");
        Ok(Arc::new(Unconfigured))
    }
}

#[derive(Debug, Subcommand)]
enum Command {
    Serve {
        #[arg(long, env = "FANTASMA_LISTEN", default_value = "0.0.0.0:8080")]
        listen: SocketAddr,
        #[arg(long, env = "FANTASMA_REQUEST_TIMEOUT_MS", default_value_t = 10_000)]
        request_timeout_ms: u64,
        /// Proxies in front of this server that append to `X-Forwarded-For`; rate limits key on
        /// the address the outermost one saw. Leave at 0 when clients connect directly.
        #[arg(long, env = "FANTASMA_TRUSTED_PROXY_HOPS", default_value_t = 0)]
        trusted_proxy_hops: usize,
        #[arg(long, env = "FANTASMA_MIGRATE")]
        migrate: bool,
        /// The origin browsers reach this server at, like `https://fantasma.example`; defaults to `http://localhost:8080`.
        #[arg(long, env = "FANTASMA_PUBLIC_URL")]
        public_url: Option<Url>,
        #[command(flatten)]
        mail: Mail,
        /// 32 random bytes in base64 (`openssl rand -base64 32`) sealing the token-signing keys at rest.
        #[arg(
            long = "key-encryption-key",
            env = "FANTASMA_KEY_ENCRYPTION_KEY",
            hide_env_values = true
        )]
        kek: Option<String>,
        /// How many leagues this instance scores at once when final fantavoti arrive; at 0 it
        /// leaves them to the other instances. Each holds a database connection of the pool while
        /// it scores, and queueing the leagues holds one more.
        #[arg(long, env = "FANTASMA_SCORING_WORKERS", default_value_t = 4)]
        scoring_workers: u32,
        /// How long to keep serving after a stop signal, with `/readyz` answering 503 so that load
        /// balancers send traffic elsewhere first. A second signal ends the wait.
        #[arg(long, env = "FANTASMA_DRAIN_SECONDS", default_value_t = 0)]
        drain_seconds: u64,
    },
    Migrate,
    Openapi,
    /// Imports the football registry from an openly licensed source.
    Import {
        #[command(subcommand)]
        source: ImportSource,
    },
    /// Registers an application allowed to sign users in.
    CreateClient(NewClient),
}

#[derive(Debug, Args)]
struct NewClient {
    #[arg(long)]
    name: String,
    /// Exact URIs the application may receive codes at; repeat for several.
    #[arg(long = "redirect-uri", required = true)]
    redirect_uris: Vec<String>,
    /// A server-side application that can keep a secret; browser and mobile apps are public.
    #[arg(long)]
    confidential: bool,
    /// An app installed on a device, which may also receive codes at its own scheme, like
    /// `com.example.app:/signed-in`.
    #[arg(long, conflicts_with = "confidential")]
    native: bool,
}

#[derive(Debug, Subcommand)]
enum ImportSource {
    /// Serie A competition, season, clubs and players from Wikidata (CC0).
    Wikidata {
        /// The season, like `2026-27`.
        #[arg(long)]
        season: SeasonName,
    },
    /// Serie A squads from Italian Wikipedia's club-season pages (CC BY-SA 4.0), after the
    /// Wikidata import of the same season.
    Itwiki {
        /// The season, like `2026-27`.
        #[arg(long)]
        season: SeasonName,
    },
    /// The Serie A calendar from Italian Wikipedia's club-season pages (CC BY-SA 4.0), after the
    /// Wikidata import of the same season. Rerun it until every kickoff is announced.
    ItwikiCalendar {
        /// The season, like `2026-27`.
        #[arg(long)]
        season: SeasonName,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let cli = Cli::parse();
    match cli.command {
        Command::Openapi => println!("{}", fantasma_api::openapi().to_pretty_json()?),
        Command::Migrate => {
            let _telemetry = telemetry::init(cli.log_format)?;
            cli.database.connect().await?.migrate().await?;
        }
        Command::Import { source } => {
            let _telemetry = telemetry::init(cli.log_format)?;
            let db = cli.database.connect_migrated().await?;
            match source {
                ImportSource::Wikidata { season } => import_wikidata(&db, season).await?,
                ImportSource::Itwiki { season } => import_itwiki(&db, season).await?,
                ImportSource::ItwikiCalendar { season } => {
                    import_itwiki_calendar(&db, season).await?;
                }
            }
        }
        Command::CreateClient(client) => create_client(cli.database, client).await?,
        Command::Serve {
            listen,
            request_timeout_ms,
            trusted_proxy_hops,
            migrate,
            public_url,
            mail,
            kek,
            scoring_workers,
            drain_seconds,
        } => {
            let _telemetry = telemetry::init(cli.log_format)?;
            let connections = cli.database.max_connections;
            anyhow::ensure!(
                scoring_workers == 0 || scoring_workers.saturating_add(1) < connections,
                "FANTASMA_SCORING_WORKERS {scoring_workers} would leave requests none of the \
                 {connections} database connections"
            );
            let public_url = resolve_public_url(public_url)?;
            let db = cli.database.connect().await?;
            if migrate {
                db.migrate().await?;
            } else {
                db.check_migrated().await?;
            }
            let kek = Kek::parse(
                &kek.context("FANTASMA_KEY_ENCRYPTION_KEY is required: 32 random bytes in base64")?,
            )?;
            let keys = Keys::default();
            keys.refresh(&db, &kek).await?;
            tokio::spawn(refresh_keys(keys.clone(), db.clone(), kek));
            tokio::spawn(sweep_expired(db.clone()));
            let limits = Limits::new(trusted_proxy_hops);
            tokio::spawn(prune_limits(limits.clone()));
            let (stop, stopping) = watch::channel(false);
            let scoring = fantasma_api::start_scoring(&db, scoring_workers as usize, &stopping);
            let app = fantasma_api::router(
                db,
                mail.mailer()?,
                keys,
                limits,
                &fantasma_api::Config {
                    request_timeout: Duration::from_millis(request_timeout_ms),
                    public_url,
                    stopping,
                },
            );
            let mut stop_signals = StopSignals::listen()?;
            let listener = TcpListener::bind(listen).await?;
            tracing::info!(%listen, "serving");
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                stop_signals.next().await;
                tracing::info!(drain_seconds, "shutting down");
                stop.send_replace(true);
                let drain = Duration::from_secs(drain_seconds);
                let _ = tokio::time::timeout(drain, stop_signals.next()).await;
            })
            .await?;
            scoring.join_all().await;
        }
    }
    Ok(())
}

async fn create_client(database: Database, new: NewClient) -> anyhow::Result<()> {
    let application_type = if new.native {
        ApplicationType::Native
    } else {
        ApplicationType::Web
    };
    // Stored as typed: authorize compares the client's redirect_uri byte for byte, and
    // normalizing (a trailing slash, lowercased host) would make the client's own string miss.
    for uri in &new.redirect_uris {
        redirect::validate(uri, application_type)
            .map_err(|reason| anyhow::anyhow!("{uri}: {reason}"))?;
    }
    let secret = new.confidential.then(Token::generate);
    let client = database
        .connect_migrated()
        .await?
        .create_client(
            application_type.as_str(),
            &new.name,
            &new.redirect_uris,
            secret.as_ref().map(Token::hash).as_ref(),
        )
        .await?;
    let mut created = serde_json::json!({
        "client_id": client.id,
        "token_endpoint_auth_method": client.token_endpoint_auth_method,
    });
    if let Some(secret) = secret {
        created["client_secret"] = secret.encode().into();
    }
    println!("{created}");
    Ok(())
}

async fn import_wikidata(db: &Db, season: SeasonName) -> anyhow::Result<()> {
    let sparql = Sparql::new(Endpoint::wikidata())?;
    let today = OffsetDateTime::now_utc().date();
    let imported = wikidata::import_season(db, &sparql, season, today).await?;
    let saved = imported.saved;
    tracing::info!(
        %season,
        competition.changed = saved.competition.changed,
        season.changed = saved.season.changed,
        clubs.changed = saved.clubs.changed,
        clubs.unchanged = saved.clubs.unchanged,
        season_clubs.changed = saved.season_clubs.changed,
        season_clubs.unchanged = saved.season_clubs.unchanged,
        season_clubs.removed = saved.season_clubs_removed,
        players.changed = saved.players.changed,
        players.unchanged = saved.players.unchanged,
        players.dropped_by_provenance = imported.players_dropped,
        players.unnamed = imported.players_unnamed,
        statements.dropped_by_provenance = ?imported.dropped,
        "imported Serie A from Wikidata"
    );
    if !saved.season_clubs_kept.is_empty() {
        tracing::warn!(
            %season,
            clubs = ?saved.season_clubs_kept,
            "Wikidata no longer lists clubs that have squads or fixtures this season; kept them in the season"
        );
    }
    Ok(())
}

async fn import_itwiki(db: &Db, season: SeasonName) -> anyhow::Result<()> {
    let sparql = Sparql::new(Endpoint::wikidata())?;
    let wiki = MediaWiki::new(Endpoint::itwiki())?;
    let imported =
        itwiki::import_squads(db, &sparql, &wiki, season, OffsetDateTime::now_utc()).await?;
    let saved = imported.saved;
    tracing::info!(
        %season,
        memberships.added = saved.added,
        memberships.changed = saved.changed,
        memberships.closed = saved.closed,
        memberships.unchanged = saved.unchanged,
        players.created = imported.players_created,
        players.unnamed = imported.players_unnamed,
        statements.dropped_by_provenance = ?imported.dropped,
        "imported Serie A squads from Italian Wikipedia"
    );
    Ok(())
}

async fn import_itwiki_calendar(db: &Db, season: SeasonName) -> anyhow::Result<()> {
    let sparql = Sparql::new(Endpoint::wikidata())?;
    let wiki = MediaWiki::new(Endpoint::itwiki())?;
    let imported =
        itwiki::import_calendar(db, &sparql, &wiki, season, OffsetDateTime::now_utc()).await?;
    let saved = imported.saved;
    tracing::info!(
        %season,
        matchdays.changed = saved.matchdays.changed,
        matchdays.unchanged = saved.matchdays.unchanged,
        fixtures.changed = saved.fixtures.changed,
        fixtures.unchanged = saved.fixtures.unchanged,
        fixtures.removed = saved.fixtures_removed,
        kickoffs.disputed = imported.kickoffs_disputed,
        "imported the Serie A calendar from Italian Wikipedia"
    );
    Ok(())
}

/// Picks up keys minted by any instance, and mints the next one when rotation is due.
async fn refresh_keys(keys: Keys, db: Db, kek: Kek) {
    let mut interval = tokio::time::interval(Duration::from_mins(1));
    interval.tick().await;
    loop {
        interval.tick().await;
        if let Err(error) = keys.refresh(&db, &kek).await {
            tracing::warn!(%error, "refreshing signing keys failed");
        }
    }
}

fn resolve_public_url(url: Option<Url>) -> anyhow::Result<Url> {
    let url = if let Some(url) = url {
        url
    } else {
        tracing::warn!(
            "FANTASMA_PUBLIC_URL is unset: sign-in links point to http://localhost:8080"
        );
        Url::parse("http://localhost:8080")?
    };
    fantasma_api::Config::check_public_url(&url)
        .with_context(|| format!("FANTASMA_PUBLIC_URL {url}"))?;
    Ok(url)
}

/// Forgets rate-limit buckets that have refilled, so memory follows recent traffic.
async fn prune_limits(limits: Limits) {
    let mut interval = tokio::time::interval(Duration::from_mins(1));
    loop {
        interval.tick().await;
        limits.prune();
    }
}

/// Every instance sweeps; the deletes are idempotent, so overlapping sweeps are harmless.
async fn sweep_expired(db: Db) {
    let mut interval = tokio::time::interval(Duration::from_mins(10));
    loop {
        interval.tick().await;
        match db.sweep_expired().await {
            Ok(swept) => tracing::debug!(swept, "swept expired sign-in links and sessions"),
            Err(error) => {
                tracing::warn!(%error, "sweeping expired sign-in links and sessions failed");
            }
        }
    }
}

/// Registered once, so a signal that arrives between two waits is not lost.
struct StopSignals {
    interrupt: Signal,
    terminate: Signal,
}

impl StopSignals {
    fn listen() -> std::io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    async fn next(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {},
            _ = self.terminate.recv() => {},
        }
    }
}

#[cfg(test)]
mod tests {
    use rustls::NamedGroup;
    use rustls::crypto::aws_lc_rs;

    #[test]
    fn outbound_tls_offers_post_quantum_key_exchange_first() {
        let groups = aws_lc_rs::default_provider().kx_groups;
        assert_eq!(groups[0].name(), NamedGroup::X25519MLKEM768);
    }
}
