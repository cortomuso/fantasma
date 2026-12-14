use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use fantasma_api::{Keys, Limits};
use fantasma_auth::redirect::{self, ApplicationType};
use fantasma_auth::{Kek, Mailer, SmtpMailer, Token, Unconfigured};
use fantasma_store::Db;
use telemetry::LogFormat;
use tokio::net::TcpListener;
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
    },
    Migrate,
    Openapi,
    /// Registers an application allowed to sign users in.
    CreateClient {
        #[arg(long)]
        name: String,
        /// Exact URIs the application may receive codes at; repeat for several.
        #[arg(long = "redirect-uri", required = true)]
        redirect_uris: Vec<String>,
        /// A server-side application that can keep a secret; browser and mobile apps are public.
        #[arg(long)]
        confidential: bool,
        /// Lets the client rewrite the external ID mappings every client reads, using a
        /// `client_credentials` token.
        #[arg(long, requires = "confidential")]
        registry_writer: bool,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    #[expect(deprecated, reason = "ring has no post-quantum key exchange, #67")]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cli = Cli::parse();
    match cli.command {
        Command::Openapi => println!("{}", fantasma_api::openapi().to_pretty_json()?),
        Command::Migrate => {
            let _telemetry = telemetry::init(cli.log_format)?;
            cli.database.connect().await?.migrate().await?;
        }
        Command::CreateClient {
            name,
            redirect_uris,
            confidential,
            registry_writer,
        } => {
            // Stored as typed: authorize compares the client's redirect_uri byte for byte, and
            // normalizing (a trailing slash, lowercased host) would make the client's own string miss.
            for uri in &redirect_uris {
                redirect::validate(uri, ApplicationType::Web)
                    .map_err(|reason| anyhow::anyhow!("{uri}: {reason}"))?;
            }
            let secret = confidential.then(Token::generate);
            let secret_hash = secret.as_ref().map(Token::hash);
            let db = cli.database.connect().await?;
            let client = match &secret_hash {
                Some(hash) if registry_writer => {
                    db.create_registry_writer(&name, &redirect_uris, hash)
                        .await?
                }
                _ => {
                    db.create_client(&name, &redirect_uris, secret_hash.as_ref())
                        .await?
                }
            };
            let mut created = serde_json::json!({
                "client_id": client.id,
                "token_endpoint_auth_method": client.token_endpoint_auth_method,
                "registry_writer": client.registry_writer,
            });
            if let Some(secret) = secret {
                created["client_secret"] = secret.encode().into();
            }
            println!("{created}");
        }
        Command::Serve {
            listen,
            request_timeout_ms,
            trusted_proxy_hops,
            migrate,
            public_url,
            mail,
            kek,
        } => {
            let _telemetry = telemetry::init(cli.log_format)?;
            let public_url = resolve_public_url(public_url)?;
            let db = cli.database.connect().await?;
            if migrate {
                db.migrate().await?;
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
            let app = fantasma_api::router(
                db,
                mail.mailer()?,
                keys,
                limits,
                &fantasma_api::Config {
                    request_timeout: Duration::from_millis(request_timeout_ms),
                    public_url,
                },
            );
            let listener = TcpListener::bind(listen).await?;
            tracing::info!(%listen, "serving");
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown())
            .await?;
        }
    }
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

async fn shutdown() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        }
    };
    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("shutting down");
}
