use clap::{Parser, Subcommand};
use starkbot_backend::{AppState, app, backup, config::Config};
use std::path::PathBuf;

/// The starkbot-exa server (the default) and its operator commands.
#[derive(Parser)]
#[command(name = "web", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}
#[derive(Subcommand)]
enum Command {
    /// Serve the web app and API (the default).
    Serve,
    /// Write a consistent snapshot of `${DATA_DIR}/starkbot.db` while the server runs
    /// (SQLite `VACUUM INTO` over a read-only connection) and print the written paths.
    Backup {
        /// Output directory (created with mode 0700). Default `${DATA_DIR}/backups`.
        #[arg(long, short)]
        output: Option<PathBuf>,
        /// Also copy `${DATA_DIR}/keys.json`, the generated encryption keys. Without
        /// them, restored connection secrets and Secrets Store values cannot be decrypted.
        #[arg(long)]
        include_keys: bool,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    match Cli::parse().command.unwrap_or(Command::Serve) {
        Command::Serve => serve().await,
        Command::Backup { output, include_keys } => {
            // Only DATA_DIR and the key variables matter here: the rest of the server
            // configuration is not validated, and nothing in DATA_DIR is created.
            let env = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
            let data_dir = PathBuf::from(env("DATA_DIR").unwrap_or_else(|| starkbot_backend::config::DEFAULT_DATA_DIR.into()));
            let output = output.unwrap_or_else(|| data_dir.join(backup::BACKUPS_DIR));
            let written = backup::to_dir(
                &data_dir,
                &output,
                include_keys,
                env("INTEGRATION_ENCRYPTION_KEY").as_deref(),
                env("SECRET_STORE_ENCRYPTION_KEY").as_deref(),
            )
            .await?;
            println!("{}", written.database.display());
            if let Some(keys) = &written.keys {
                println!("{}", keys.display());
            }
            if let Some(notice) = backup::notice(&written.keys_not_saved) {
                eprint!("warning: {notice}");
            }
            Ok(())
        }
    }
}

async fn serve() -> anyhow::Result<()> {
    let config = Config::from_env()?;
    let missing = config.missing();
    if !missing.is_empty() {
        tracing::warn!(missing=?missing,"required configuration missing; /health/ready reports it");
    }
    let state = AppState::open(config).await?;
    tracing::info!(data_dir=%state.config.data_dir.display(),"database ready");
    let shutdown = state.shutdown.clone();
    let host = std::env::var("HOST").unwrap_or_else(|_| "0.0.0.0".into());
    let port = std::env::var("PORT")
        .unwrap_or_else(|_| "8080".into())
        .parse::<u16>()?;
    let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await?;
    tracing::info!(address=%listener.local_addr()?,"starkbot-exa listening");
    // The peer address is the client IP for rate limits unless TRUST_PROXY_HEADERS=1.
    let serving = state.clone();
    axum::serve(listener, app(serving).into_make_service_with_connect_info::<std::net::SocketAddr>())
        .with_graceful_shutdown(async move {
            #[cfg(unix)]
            {
                let mut terminate =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .expect("install SIGTERM handler");
                tokio::select! {_=tokio::signal::ctrl_c()=>{},_=terminate.recv()=>{}}
            }
            #[cfg(not(unix))]
            {
                let _ = tokio::signal::ctrl_c().await;
            }
            shutdown.cancel();
        })
        .await?;
    // HTTP has drained: let the run worker release its lease, then close the database so
    // the WAL is checkpointed and removed.
    starkbot_backend::worker::drain(&state, starkbot_backend::worker::DRAIN_WAIT).await;
    tracing::info!("database closed; shut down cleanly");
    Ok(())
}
