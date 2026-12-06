//! The OpenAPI contract of every mounted route (`GET /api/v3/openapi.json`) and a short
//! human entry page (`GET /docs`). Each module documents its own routes (`*Doc`); this
//! merges them and adds the two credential schemes.
use crate::AppState;
use axum::{Json, Router, response::Html, routing::get};
use utoipa::{
    OpenApi,
    openapi::security::{ApiKey, ApiKeyValue, HttpAuthScheme, HttpBuilder, SecurityScheme},
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v3/openapi.json", get(openapi_json))
        .route("/docs", get(docs))
}

#[derive(OpenApi)]
#[openapi(
    info(title = "starkbot-exa API", version = "3", description = "Single-tenant starkbot-exa. Browser clients use the `starkbot_session` cookie plus `x-csrf-token` and an exact `Origin` on unsafe methods; native clients use `Authorization: Bearer sbe_…` API keys (scope read/control/admin, capped by the user's role)."),
    paths(openapi_json, docs)
)]
struct Root;

/// The `/health/*` probes are also mounted under `/api/v3/health/*`.
const HEALTH_ALIASES: [(&str, &str); 2] = [("/health/live", "/api/v3/health/live"), ("/health/ready", "/api/v3/health/ready")];

/// The merged document of every mounted route.
pub fn document() -> utoipa::openapi::OpenApi {
    let mut doc = Root::openapi();
    for part in [
        crate::auth::AuthDoc::openapi(),
        crate::team::TeamDoc::openapi(),
        crate::bots::BotDoc::openapi(),
        crate::skills::SkillDoc::openapi(),
        crate::integrations::IntegrationDoc::openapi(),
        crate::chatgpt::ChatgptDoc::openapi(),
        crate::collaboration::CollaborationDoc::openapi(),
        crate::realtime::RealtimeDoc::openapi(),
        crate::api::AgentChatDoc::openapi(),
        crate::evals::EvalDoc::openapi(),
        crate::backup::BackupDoc::openapi(),
        crate::health::HealthDoc::openapi(),
    ] {
        doc.merge(part);
    }
    for (path, alias) in HEALTH_ALIASES {
        if let Some(item) = doc.paths.paths.get(path).cloned() {
            doc.paths.paths.insert(alias.into(), item);
        }
    }
    let components = doc.components.get_or_insert_with(Default::default);
    components.add_security_scheme(
        "bearer",
        SecurityScheme::Http(HttpBuilder::new().scheme(HttpAuthScheme::Bearer).bearer_format("sbe_ API key").build()),
    );
    components.add_security_scheme("cookie", SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::new(crate::auth::SESSION_COOKIE))));
    doc
}

/// This document.
#[utoipa::path(get, path = "/api/v3/openapi.json", responses((status = 200, description = "OpenAPI 3.1 document of every mounted route", body = Object)), tag = "Meta")]
async fn openapi_json() -> Json<utoipa::openapi::OpenApi> {
    Json(document())
}

/// A short HTML page pointing at the OpenAPI document.
#[utoipa::path(get, path = "/docs", responses((status = 200, description = "HTML page", content_type = "text/html")), tag = "Meta")]
async fn docs() -> Html<&'static str> {
    Html(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>starkbot-exa API</title><h1>starkbot-exa API</h1>\
         <p><a href=\"/api/v3/openapi.json\">OpenAPI contract</a> (every route under <code>/api/v3</code>).</p>\
         <p>Browser requests use the <code>starkbot_session</code> cookie from email sign-in, with <code>x-csrf-token</code> and an exact <code>Origin</code> on unsafe methods. \
         Native clients use <code>Authorization: Bearer sbe_…</code> API keys (device login: <code>/api/v3/device/start</code>). \
         Realtime: one WebSocket at <code>/api/v3/realtime</code>. Keys never belong in URL queries.</p></html>",
    )
}

#[cfg(test)]
mod tests {
    use crate::auth_tests::{Auth, Fixture};
    use axum::http::StatusCode;
    use std::collections::BTreeSet;

    /// Paths mounted on the router, read from its `Debug` rendering (axum exposes no
    /// route listing). Static assets and the SPA fallback are not API routes.
    fn mounted(app: &axum::Router) -> BTreeSet<String> {
        let rendered = format!("{app:?}");
        rendered
            .split('"')
            .filter(|s| s.starts_with("/api/") || s.starts_with("/health/") || *s == "/docs")
            .map(str::to_owned)
            .collect()
    }

    #[tokio::test]
    async fn the_openapi_document_lists_exactly_the_mounted_routes_and_methods() {
        let f = Fixture::new(&[]).await;
        let doc = super::document();
        let documented: BTreeSet<String> = doc.paths.paths.keys().cloned().collect();
        let mounted = mounted(&f.app);
        assert!(mounted.contains("/api/v3/bots/{bot_id}/sessions/{session_id}/messages"), "{mounted:?}");
        assert_eq!(
            mounted.difference(&documented).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "mounted but undocumented"
        );
        assert_eq!(
            documented.difference(&mounted).collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "documented but not mounted"
        );
        // Methods: a documented method reaches its handler (anything but 405); every other
        // method on the path is refused by the router with 405.
        for (path, item) in &doc.paths.paths {
            let concrete: String = path
                .split('/')
                .map(|segment| if segment.starts_with('{') { uuid::Uuid::new_v4().to_string() } else { segment.to_owned() })
                .collect::<Vec<_>>()
                .join("/");
            for (method, operation) in [
                ("GET", item.get.is_some()),
                ("POST", item.post.is_some()),
                ("PUT", item.put.is_some()),
                ("PATCH", item.patch.is_some()),
                ("DELETE", item.delete.is_some()),
            ] {
                let (status, _, body) = f.call(method, &concrete, Auth::None, None).await;
                if operation {
                    assert_ne!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path} is documented but not routed: {body}");
                } else {
                    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path} is routed but not documented: {body}");
                }
            }
        }
        // The endpoint serves the same document, with both credential schemes.
        let (status, _, body) = f.call("GET", "/api/v3/openapi.json", Auth::None, None).await;
        assert_eq!(status, StatusCode::OK);
        let served: BTreeSet<String> = body["paths"].as_object().unwrap().keys().cloned().collect();
        assert_eq!(served, documented);
        assert!(body["components"]["securitySchemes"]["bearer"].is_object() && body["components"]["securitySchemes"]["cookie"].is_object());
        let (status, _, _) = f.call("GET", "/docs", Auth::None, None).await;
        assert_eq!(status, StatusCode::OK);
    }
}
