//! Durable hosted control plane. `app_from_env` binds no sockets and starts the database-backed
//! scheduler. Missing external configuration is represented as HTTP 503, never in-memory state.
mod api;
pub mod auth;
pub mod config;
mod runtime;
mod scheduler;
mod store;
use axum::{
    Json, Router,
    http::{StatusCode, header},
    routing::{get, post},
};
use sqlx::{PgPool, postgres::PgPoolOptions};
use starkbot_buildr::{BuildrClient, ToolExecutor};
use std::{sync::Arc, time::Duration};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use utoipa::{
    Modify, OpenApi,
    openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme},
};

pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<config::Config>,
    pub db: Option<PgPool>,
    pub buildr: Option<BuildrClient>,
    pub executor: Option<ToolExecutor>,
    pub config_errors: Arc<Vec<String>>,
    pub shutdown: CancellationToken,
    pub scheduler_done: CancellationToken,
    pub wake: Arc<Notify>,
}
impl AppState {
    pub fn pool(&self) -> auth::ApiResult<&PgPool> {
        self.db
            .as_ref()
            .ok_or_else(|| auth::ApiError::unavailable("DATABASE_URL is not configured or invalid"))
    }
    pub fn from_config(config: config::Config) -> Self {
        let mut errors = vec![];
        let db = config.database_url.as_ref().and_then(|url| {
            match PgPoolOptions::new()
                .max_connections(6)
                .min_connections(0)
                .acquire_timeout(Duration::from_secs(5))
                .idle_timeout(Duration::from_secs(60))
                .connect_lazy(url)
            {
                Ok(pool) => Some(pool),
                Err(_) => {
                    errors.push("DATABASE_URL is invalid".into());
                    None
                }
            }
        });
        let buildr = config.buildr_api_key.as_ref().and_then(|key| {
            match BuildrClient::new(&config.buildr_base_url, key) {
                Ok(client) => Some(client),
                Err(_) => {
                    errors.push("BUILDR_BASE_URL/client configuration is invalid".into());
                    None
                }
            }
        });
        let executor = buildr.clone().map(ToolExecutor::new);
        Self {
            config: Arc::new(config),
            db,
            buildr,
            executor,
            config_errors: Arc::new(errors),
            shutdown: CancellationToken::new(),
            scheduler_done: CancellationToken::new(),
            wake: Arc::new(Notify::new()),
        }
    }
}
#[derive(OpenApi)]
#[openapi(paths(api::create_session,api::sessions,api::session,api::session_runs,api::messages,api::send,api::run,api::trace,api::events,api::steer,api::cancel,api::reconcile,api::approvals,api::resolve,api::diff,api::release_workspace,api::live,api::ready),components(schemas(starkbot_core::Session,starkbot_core::CreateSession,starkbot_core::Policy,starkbot_core::Input,starkbot_core::Accepted,starkbot_core::Run,starkbot_core::RunStatus,starkbot_core::Usage,starkbot_core::Event,starkbot_core::Message,starkbot_core::ToolCall,starkbot_core::Approval,starkbot_core::ResolveApproval,starkbot_core::ErrorBody,starkbot_core::ErrorDetail)),modifiers(&Security))]
pub struct ApiDoc;
struct Security;
impl Modify for Security {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        if let Some(components) = openapi.components.as_mut() {
            components.add_security_scheme(
                "bearer",
                SecurityScheme::Http(
                    HttpBuilder::new()
                        .scheme(HttpAuthScheme::Bearer)
                        .bearer_format("sbe_ high-entropy API key")
                        .build(),
                ),
            );
        }
    }
}
pub fn app(state: AppState) -> Router {
    scheduler::start(state.clone());
    routes(state)
}
fn routes(state: AppState) -> Router {
    Router::new()
        .route("/", get(api::index))
        .route("/docs", get(api::docs))
        .route("/health/live", get(api::live))
        .route("/health/ready", get(api::ready))
        .route("/api/v1/health/live", get(api::live))
        .route("/api/v1/health/ready", get(api::ready))
        .route(
            "/api/v1/openapi.json",
            get(|| async { Json(ApiDoc::openapi()) }),
        )
        .route(
            "/api/v1/sessions",
            get(api::sessions).post(api::create_session),
        )
        .route("/api/v1/sessions/{id}", get(api::session))
        .route("/api/v1/sessions/{id}/runs", get(api::session_runs))
        .route(
            "/api/v1/sessions/{id}/messages",
            get(api::messages).post(api::send),
        )
        .route("/api/v1/sessions/{id}/diff", get(api::diff))
        .route(
            "/api/v1/sessions/{id}/release-workspace",
            post(api::release_workspace),
        )
        .route("/api/v1/runs/{id}", get(api::run))
        .route("/api/v1/runs/{id}/trace", get(api::trace))
        .route("/api/v1/runs/{id}/events", get(api::events))
        .route("/api/v1/runs/{id}/steer", post(api::steer))
        .route("/api/v1/runs/{id}/cancel", post(api::cancel))
        .route("/api/v1/runs/{id}/reconcile", post(api::reconcile))
        .route("/api/v1/runs/{id}/approvals", get(api::approvals))
        .route("/api/v1/approvals/{id}/resolve", post(api::resolve))
        .fallback(|| async {
            (
                StatusCode::NOT_FOUND,
                Json(starkbot_core::ErrorBody {
                    error: starkbot_core::ErrorDetail {
                        code: "not_found".into(),
                        message: "route not found".into(),
                    },
                }),
            )
        })
        .layer(axum::extract::DefaultBodyLimit::max(98_304))
        .layer(axum::middleware::map_response(api::normalize_error))
        .layer(
            tower_http::set_header::SetResponseHeaderLayer::if_not_present(
                header::X_CONTENT_TYPE_OPTIONS,
                header::HeaderValue::from_static("nosniff"),
            ),
        )
        .with_state(state)
}
pub async fn app_from_env() -> anyhow::Result<Router> {
    Ok(app(AppState::from_config(config::Config::from_env())))
}

#[cfg(test)]
mod tests;
