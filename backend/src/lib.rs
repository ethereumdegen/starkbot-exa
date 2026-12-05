//! Single-tenant starkbot-exa control plane on SQLite. [`AppState::open`] opens and migrates
//! `${DATA_DIR}/starkbot.db` and prepares futureauth; [`app`] binds no sockets.
//!
//! Port status (SINGLE_TENANT_PLAN.md): phase A ships the database, configuration, auth,
//! team administration, the store core and the scheduler lease. The remaining modules are
//! outside the module tree until phase B ports them.
pub mod auth;
pub mod config;
pub mod db;
pub mod health;
pub mod keys;
pub mod model_catalog;
pub mod outbox;
pub mod scheduler;
pub mod store;
pub mod team;
pub mod validate;
use axum::{
    Router,
    http::{StatusCode, header},
};
use futureauth::{FutureAuth, FutureAuthConfig, Sqlite};
use std::sync::Arc;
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
}
impl AppState {
    /// Opens and migrates the database and creates futureauth's tables.
    pub async fn open(config: config::Config) -> anyhow::Result<Self> {
        let db = db::Db::open(&config.data_dir).await?;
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
        })
    }
}
pub fn app(state: AppState) -> Router {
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
