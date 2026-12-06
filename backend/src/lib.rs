//! Single-tenant starkbot-exa control plane on SQLite. [`AppState::open`] opens and migrates
//! `${DATA_DIR}/starkbot.db` and prepares futureauth; [`app`] starts the run worker and the
//! realtime publisher and binds no sockets; [`routes`] is the router alone.
//! Port status: see SINGLE_TENANT_PLAN.md ("Port status").
pub mod api;
pub mod auth;
pub mod backup;
pub mod bots;
pub mod chatgpt;
pub mod collaboration;
pub mod config;
pub mod db;
pub mod evals;
pub mod health;
pub mod integrations;
pub mod keys;
pub mod model_catalog;
pub mod openapi;
pub mod outbox;
mod prompts;
pub mod ratelimit;
pub mod realtime;
pub mod runtime;
pub mod scheduler;
pub mod secret_use;
pub mod settle;
pub mod skills;
pub mod storage;
pub mod store;
pub mod stream_cursor;
pub mod team;
pub mod validate;
pub mod worker;
use axum::{
    Router,
    http::{StatusCode, header},
};
use futureauth::{FutureAuth, FutureAuthConfig, Sqlite};
use starkbot_buildr::{BuildrClient, ToolExecutor};
use std::sync::Arc;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct AppState {
    pub config: Arc<config::Config>,
    pub db: db::Db,
    /// Email verification (codes and magic links). Uses the writer pool: never call it
    /// while holding a write transaction.
    pub futureauth: Arc<FutureAuth<Sqlite>>,
    pub shutdown: CancellationToken,
    /// Live session todo lists (`session_id → (revision, phases)`). Process memory only:
    /// a restart clears them; the agent's own state stays derived from the transcript.
    pub todos: Arc<std::sync::Mutex<std::collections::HashMap<uuid::Uuid, (u64, Vec<starkbot_core::TodoPhase>)>>>,
    /// In-process realtime: outbox wake hints, socket capacity, presence leases.
    pub realtime: Arc<realtime::Hub>,
    /// In-memory rate limits for sign-in sends and device starts.
    pub limits: Arc<ratelimit::Limits>,
    /// The run's Buildr client and tool executor. `None` on the instance state: a run
    /// gets them from its pinned Buildr connection (`integrations::state_for_run`).
    pub buildr: Option<BuildrClient>,
    pub executor: Option<ToolExecutor>,
    /// Wakes the run worker (a run was queued or resumed).
    pub wake: Arc<Notify>,
    /// Cancelled when the run worker has stopped after shutdown.
    pub scheduler_done: CancellationToken,
}
impl AppState {
    /// Opens and migrates the database, verifies the encryption keys against the database's
    /// key checks, and creates futureauth's tables.
    pub async fn open(config: config::Config) -> anyhow::Result<Self> {
        let db = db::Db::open(&config.data_dir).await?;
        keys::verify_checks(&db, &config.encryption_key, &config.secrets_encryption_key).await?;
        let futureauth = FutureAuth::new(
            db.writer.clone(),
            FutureAuthConfig {
                api_url: config.futureauth_api_url.clone(),
                secret_key: config.futureauth_secret_key.clone().unwrap_or_default(),
                project_name: config.futureauth_project_name.clone(),
                ..FutureAuthConfig::default()
            },
        );
        futureauth
            .ensure_tables()
            .await
            .map_err(|error| anyhow::anyhow!("creating futureauth tables: {error}"))?;
        Ok(Self {
            config: Arc::new(config),
            db,
            futureauth,
            shutdown: CancellationToken::new(),
            todos: Arc::default(),
            realtime: Arc::new(realtime::Hub::new()),
            limits: Arc::default(),
            buildr: None,
            executor: None,
            wake: Arc::new(Notify::new()),
            scheduler_done: CancellationToken::new(),
        })
    }
}
/// The application: starts the background tasks (run worker, realtime publisher, hourly
/// retention) and returns the router.
pub fn app(state: AppState) -> Router {
    worker::start(state.clone());
    realtime::start(state.clone());
    storage::start(state.clone());
    routes(state)
}
/// The router alone, without background tasks (tests drive the worker explicitly).
pub fn routes(state: AppState) -> Router {
    use axum::{
        body::Bytes,
        http::Uri,
        response::{Html, IntoResponse},
        routing::get,
    };
    use std::path::PathBuf;
    use tower_http::services::ServeDir;

    let assets = PathBuf::from(std::env::var("WEB_ASSETS_DIR").unwrap_or_else(|_| "web/dist".into()));
    let index = std::fs::read(assets.join("index.html")).ok().map(Bytes::from);
    let assets_service = Router::<()>::new()
        .fallback_service(ServeDir::new(assets.join("assets")).precompressed_gzip())
        .layer(axum::middleware::map_response(|mut response: axum::response::Response| async move {
            if response.status().is_success() {
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    header::HeaderValue::from_static("public, max-age=31536000, immutable"),
                );
            }
            response
        }));
    let socket_origin = state
        .config
        .public_url
        .as_deref()
        .and_then(|url| reqwest::Url::parse(url).ok())
        .and_then(|mut url| {
            let scheme = match url.scheme() {
                "https" => "wss",
                "http" => "ws",
                _ => return None,
            };
            url.set_scheme(scheme).ok()?;
            Some(url.origin().ascii_serialization())
        })
        .unwrap_or_default();
    let csp = header::HeaderValue::from_str(&format!("default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self' {socket_origin}; object-src 'none'; base-uri 'self'; frame-ancestors 'none'"))
        .unwrap_or_else(|_| header::HeaderValue::from_static("default-src 'self'; object-src 'none'; frame-ancestors 'none'"));
    Router::new()
        .merge(auth::router())
        .merge(team::router())
        .merge(bots::router())
        .merge(skills::router())
        .merge(integrations::router())
        .merge(chatgpt::router())
        .merge(collaboration::router())
        .merge(realtime::router())
        .merge(backup::router())
        .merge(api::router())
        .merge(evals::router())
        .merge(openapi::router())
        .route("/health/live", get(health::live))
        .route("/health/ready", get(health::ready))
        .route("/api/v3/health/live", get(health::live))
        .route("/api/v3/health/ready", get(health::ready))
        .nest_service("/assets", assets_service)
        .fallback(move |uri: Uri| {
            let index = index.clone();
            let csp = csp.clone();
            async move {
                if uri.path().starts_with("/api/") || uri.path().starts_with("/auth/") {
                    return auth::ApiError::not_found().into_response();
                }
                match index {
                    Some(bytes) => {
                        let mut response = Html(bytes).into_response();
                        response.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-cache"));
                        response.headers_mut().insert(header::CONTENT_SECURITY_POLICY, csp);
                        response
                    }
                    None => (StatusCode::SERVICE_UNAVAILABLE, "Web assets unavailable; build web/ and configure WEB_ASSETS_DIR").into_response(),
                }
            }
        })
        .layer(axum::extract::DefaultBodyLimit::max(98_304))
        .layer(axum::middleware::from_fn_with_state(state.clone(), stream_cursor::layer))
        .layer(axum::middleware::map_response(health::normalize_error))
        .layer(tower_http::set_header::SetResponseHeaderLayer::if_not_present(
            header::X_CONTENT_TYPE_OPTIONS,
            header::HeaderValue::from_static("nosniff"),
        ))
        .layer(tower_http::set_header::SetResponseHeaderLayer::if_not_present(
            header::REFERRER_POLICY,
            header::HeaderValue::from_static("no-referrer"),
        ))
        .layer(tower_http::set_header::SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        ))
        .with_state(state)
}
pub async fn app_from_env() -> anyhow::Result<Router> {
    Ok(app(AppState::open(config::Config::from_env()?).await?))
}

#[cfg(test)]
mod auth_tests;
#[cfg(test)]
mod lease_tests;
#[cfg(test)]
mod checkout_lease_tests;
#[cfg(test)]
mod exec_tests;
#[cfg(test)]
mod secret_use_tests;
#[cfg(test)]
mod security_tests;
#[cfg(test)]
mod instance_tests;
#[cfg(test)]
mod api_tests;
#[cfg(test)]
mod workspace_port_tests;
#[cfg(test)]
mod run_port_tests;
#[cfg(test)]
mod agent_chat_port_tests;
#[cfg(test)]
mod instance_port_tests;
#[cfg(test)]
mod collaboration_port_tests;
#[cfg(test)]
mod realtime_port_tests;
#[cfg(test)]
mod identity_port_tests;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod chatgpt_tests;
#[cfg(test)]
mod web_contract_tests;
#[cfg(test)]
mod durability_tests;
