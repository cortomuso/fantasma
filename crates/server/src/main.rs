use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Context;
use clap::{Parser, Subcommand, ValueEnum};
use fantasma_store::Db;
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
    #[arg(
        long,
        global = true,
        env = "FANTASMA_DATABASE_URL",
        hide_env_values = true
    )]
    database_url: Option<String>,
    #[arg(
        long,
        global = true,
        env = "FANTASMA_DATABASE_READ_URL",
        hide_env_values = true
    )]
    database_read_url: Option<String>,
    #[arg(
        long,
        global = true,
        env = "FANTASMA_DATABASE_MAX_CONNECTIONS",
        default_value_t = 20
    )]
    database_max_connections: u32,
    #[arg(long, global = true, env = "FANTASMA_LOG_FORMAT", value_enum, default_value_t = LogFormat::Text)]
    log_format: LogFormat,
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

#[derive(Debug, Clone, Copy, ValueEnum)]
enum LogFormat {
    Text,
    Json,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    if matches!(cli.command, Command::Openapi) {
        println!("{}", fantasma_api::openapi().to_pretty_json()?);
        return Ok(());
    }
    init_tracing(cli.log_format);
    let db = Db::connect(&fantasma_store::Config {
        write_url: cli
            .database_url
            .context("FANTASMA_DATABASE_URL is required")?,
        read_url: cli.database_read_url,
        max_connections: cli.database_max_connections,
        acquire_timeout: Duration::from_secs(3),
    })
    .await?;

    match cli.command {
        Command::Openapi => unreachable!(),
        Command::Migrate => db.migrate().await?,
        Command::Serve {
            listen,
            request_timeout_ms,
            migrate,
        } => {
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

fn init_tracing(format: LogFormat) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter);
    match format {
        LogFormat::Text => builder.init(),
        LogFormat::Json => builder.json().init(),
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
