use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use fantasma_store::Db;
use telemetry::LogFormat;
use tokio::net::TcpListener;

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

#[derive(Debug, Subcommand)]
enum Command {
    Serve {
        #[arg(long, env = "FANTASMA_LISTEN", default_value = "0.0.0.0:8080")]
        listen: SocketAddr,
        #[arg(long, env = "FANTASMA_REQUEST_TIMEOUT_MS", default_value_t = 10_000)]
        request_timeout_ms: u64,
        #[arg(long, env = "FANTASMA_MIGRATE")]
        migrate: bool,
    },
    Migrate,
    Openapi,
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
        Command::Serve {
            listen,
            request_timeout_ms,
            migrate,
        } => {
            let _telemetry = telemetry::init(cli.log_format)?;
            let db = cli.database.connect().await?;
            if migrate {
                db.migrate().await?;
            }
            let app = fantasma_api::router(
                db,
                &fantasma_api::Config {
                    request_timeout: Duration::from_millis(request_timeout_ms),
                },
            );
            let listener = TcpListener::bind(listen).await?;
            tracing::info!(%listen, "serving");
            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown())
                .await?;
        }
    }
    Ok(())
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
