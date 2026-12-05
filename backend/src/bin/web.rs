use starkbot_backend::{AppState, app, config::Config};
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let state = AppState::from_config(Config::from_env()?);
    state.validate_runtime_database().await?;
    let shutdown = state.shutdown.clone();
    let drained = state.scheduler_done.clone();
    let host = std::env::var("HOST").unwrap_or_else(|_| "0.0.0.0".into());
    let port = std::env::var("PORT")
        .unwrap_or_else(|_| "8080".into())
        .parse::<u16>()?;
    let listener = tokio::net::TcpListener::bind((host.as_str(), port)).await?;
    tracing::info!(address=%listener.local_addr()?,"starkbot-exa listening");
    axum::serve(listener, app(state))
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
    // Wait for the actual scheduler drain, bounded below Render's usual shutdown grace.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(22), drained.cancelled()).await;
    Ok(())
}
