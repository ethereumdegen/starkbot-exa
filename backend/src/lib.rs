//! Durable hosted control plane. `app_from_env` binds no sockets and starts the database-backed
//! scheduler. Missing external configuration is represented as HTTP 503, never in-memory state.
mod api;
pub mod auth;
mod bots;
mod collaboration;
pub mod config;
mod evals;
mod identity;
mod integrations;
mod model_catalog;
pub mod projects;
mod realtime;
mod prompts;
mod runtime;
mod scheduler;
mod settle;
mod skills;
mod store;
use axum::{
    Json, Router,
    http::{StatusCode, header},
    routing::get,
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
    pub realtime: Arc<realtime::Hub>,
    pub scheduler_done: CancellationToken,
    pub wake: Arc<Notify>,
    /// Live session todo lists (`session_id → (revision, phases)`). Process memory only:
    /// a restart clears them; the agent's own state stays derived from the transcript.
    pub todos: Arc<std::sync::Mutex<std::collections::HashMap<uuid::Uuid, (u64, Vec<starkbot_core::TodoPhase>)>>>,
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
        let realtime = Arc::new(realtime::Hub::new(config.redis_url.clone()));
        Self {
            config: Arc::new(config),
            db,
            buildr,
            executor,
            realtime,
            config_errors: Arc::new(errors),
            shutdown: CancellationToken::new(),
            scheduler_done: CancellationToken::new(),
            wake: Arc::new(Notify::new()),
            todos: Arc::default(),
        }
    }
    pub async fn validate_runtime_database(&self) -> anyhow::Result<()> {
        if let Some(pool) = &self.db {
            let unsafe_role: bool = sqlx::query_scalar(
                "SELECT r.rolsuper OR r.rolbypassrls OR r.rolcreaterole OR r.rolcreatedb OR has_schema_privilege(current_user,'public','CREATE') OR EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname='public' AND c.relkind IN ('r','p') AND c.relname IN ('projects','memberships','sessions','runs','channels','boards','notes') AND pg_has_role(r.oid,c.relowner,'MEMBER')) FROM pg_roles r WHERE r.rolname=current_user"
            ).fetch_one(pool).await?;
            anyhow::ensure!(
                !unsafe_role,
                "DATABASE_URL must use a restricted nonowner, non-BYPASSRLS runtime role; use MIGRATION_DATABASE_URL for migrations"
            );
        }
        Ok(())
    }
}
#[derive(OpenApi)]
#[openapi(paths(api::create_session,api::sessions,api::session,api::update_session,api::todo,api::update_todo,api::plans,api::session_runs,api::messages,api::send,api::inputs,api::queue_input,api::delete_input,api::read_state,api::read_session,api::mark_session_read,api::run,api::trace,api::events,api::steer,api::cancel,api::reconcile,api::resolve_operation,api::unresolved,api::approvals,api::resolve,api::diff,api::checkouts,api::bot_workspace,api::release_lease,api::release_workspace,api::live,api::ready),components(schemas(starkbot_core::Session,starkbot_core::Checkout,starkbot_core::LeaseHolder,api::BotWorkspace,api::BotWorkspaceCheckout,api::AttachedSession,api::UnresolvedOperation,api::ResolveOperation,api::OperationOutcome,api::ReleaseLease,api::LeaseRelease,api::AbandonedOperation,starkbot_core::SessionMode,starkbot_core::CreateSession,starkbot_core::Policy,starkbot_core::Input,starkbot_core::Accepted,starkbot_core::PendingInput,starkbot_core::SessionReadState,api::UpdateSession,api::SessionTodo,api::UpdateTodo,api::SessionPlan,api::MarkSessionRead,starkbot_core::Run,starkbot_core::RunStatus,starkbot_core::Usage,starkbot_core::Event,starkbot_core::Message,starkbot_core::ToolCall,starkbot_core::Approval,starkbot_core::ResolveApproval,starkbot_core::ErrorBody,starkbot_core::ErrorDetail)),modifiers(&Security))]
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
            components.add_security_scheme(
                "cookie",
                SecurityScheme::ApiKey(utoipa::openapi::security::ApiKey::Cookie(
                    utoipa::openapi::security::ApiKeyValue::new("starkbot_session"),
                )),
            );
        }
    }
}
pub fn app(state: AppState) -> Router {
    scheduler::start(state.clone());
    realtime::start(state.clone());
    routes(state)
}
fn routes(state: AppState) -> Router {
    use axum::{
        body::Bytes,
        http::Uri,
        response::{Html, IntoResponse},
    };
    use std::path::PathBuf;
    use tower_http::services::ServeDir;

    let assets =
        PathBuf::from(std::env::var("WEB_ASSETS_DIR").unwrap_or_else(|_| "web/dist".into()));
    let index = std::fs::read(assets.join("index.html"))
        .ok()
        .map(Bytes::from);
    let assets_service = Router::<()>::new()
        .fallback_service(ServeDir::new(assets.join("assets")).precompressed_gzip())
        .layer(axum::middleware::map_response(
            |mut response: axum::response::Response| async move {
                if response.status().is_success() {
                    response.headers_mut().insert(
                        header::CACHE_CONTROL,
                        header::HeaderValue::from_static("public, max-age=31536000, immutable"),
                    );
                }
                response
            },
        ));
    let socket_origin = reqwest::Url::parse(&state.config.public_url)
        .ok()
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
        .merge(identity::router())
        .merge(projects::router())
        .merge(bots::router())
        .merge(skills::router())
        .merge(collaboration::router())
        .merge(realtime::router())
        .nest("/api/v2/projects/{project_id}", api::router().merge(integrations::router()).merge(evals::router()))
        .route("/docs", get(|| async { Html("<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>Starkbot API</title><h1>Starkbot project API</h1><p><a href=\"/api/v2/openapi.json\">OpenAPI contract</a></p><p>Browser requests use revocable Google-backed sessions and CSRF protection. Native clients use project-bound Bearer keys. WebSockets: /api/v2/projects/{project_id}/realtime. Keys never belong in URL queries.</p></html>") }))
        .route("/health/live", get(api::live))
        .route("/health/ready", get(api::ready))
        .route("/api/v2/health/live", get(api::live))
        .route("/api/v2/health/ready", get(api::ready))
        .route("/api/v2/openapi.json", get(|| async {
            let mut doc = ApiDoc::openapi();
            doc.merge(collaboration::CollaborationDoc::openapi());
            doc.merge(identity::IdentityDoc::openapi());
            doc.merge(projects::ProjectDoc::openapi());
            doc.merge(integrations::IntegrationDoc::openapi());
            doc.merge(evals::EvalDoc::openapi());
            Json(doc)
        }))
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
        .layer(axum::middleware::map_response(api::normalize_error))
        .layer(tower_http::set_header::SetResponseHeaderLayer::if_not_present(
            header::X_CONTENT_TYPE_OPTIONS, header::HeaderValue::from_static("nosniff"),
        ))
        .layer(tower_http::set_header::SetResponseHeaderLayer::if_not_present(
            header::REFERRER_POLICY, header::HeaderValue::from_static("no-referrer"),
        ))
        .layer(tower_http::set_header::SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"),
        ))
        .with_state(state)
}
pub async fn app_from_env() -> anyhow::Result<Router> {
    let state = AppState::from_config(config::Config::from_env()?);
    state.validate_runtime_database().await?;
    Ok(app(state))
}

#[cfg(test)]
mod tests;
