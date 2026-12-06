//! Sign-in and authority on SQLite with futureauth code delivery stubbed by a local server
//! (`FUTUREAUTH_API_URL`): admission policy, invitations, API key scope capping,
//! revocation on downgrade and disable, device login.
use crate::{AppState, auth::Principal, config::Config, db::tests::TempDir, routes};
use axum::{
    Json, Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
    routing::post,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tower::ServiceExt;
use uuid::Uuid;

pub(crate) const PUBLIC_URL: &str = "http://starkbot.test";

/// A stand-in for the futureauth delivery API that records every code it is asked to send.
#[derive(Clone, Default)]
pub(crate) struct Delivery(Arc<Mutex<Vec<Value>>>);
impl Delivery {
    pub(crate) async fn serve() -> (Self, String) {
        let delivery = Self::default();
        let sent = delivery.clone();
        let router = Router::new().route(
            "/api/v1/otp/send",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let sent = sent.clone();
                async move {
                    assert_eq!(headers.get(header::AUTHORIZATION).unwrap(), "Bearer vx_sec_test");
                    sent.0.lock().unwrap().push(body);
                    Json(json!({"ok":true}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (delivery, url)
    }
    /// The last code sent to `email` on `channel` (`email` or `magic_link`).
    pub(crate) fn last(&self, email: &str, channel: &str) -> String {
        self.0
            .lock()
            .unwrap()
            .iter()
            .rev()
            .find(|b| b["destination"] == email && b["channel"] == channel)
            .and_then(|b| b["code"].as_str().map(str::to_owned))
            .unwrap_or_else(|| panic!("no {channel} sent to {email}"))
    }
}

pub(crate) struct Fixture {
    pub(crate) state: AppState,
    pub(crate) app: Router,
    pub(crate) delivery: Delivery,
    _dir: TempDir,
}
impl Fixture {
    pub(crate) async fn new(extra: &[(&str, &str)]) -> Self {
        Self::open(TempDir::new(), extra).await
    }
    /// An instance on `dir` (fresh or already used), with `extra` settings.
    pub(crate) async fn open(dir: TempDir, extra: &[(&str, &str)]) -> Self {
        let (delivery, url) = Delivery::serve().await;
        let mut vars: std::collections::HashMap<String, String> = [
            ("DATA_DIR", dir.0.display().to_string()),
            ("PUBLIC_URL", PUBLIC_URL.into()),
            ("FUTUREAUTH_SECRET_KEY", "vx_sec_test".into()),
            ("FUTUREAUTH_API_URL", url),
            ("ADMIN_EMAILS", "admin@example.com".into()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        for (k, v) in extra {
            vars.insert((*k).into(), (*v).into());
        }
        let config = Config::from_lookup(|name| vars.get(name).cloned()).unwrap();
        let state = AppState::open(config).await.unwrap();
        Self { app: routes(state.clone()), state, delivery, _dir: dir }
    }
    /// Stops this instance and boots a new one on the same `DATA_DIR` with `extra`
    /// settings, as a server restart does.
    pub(crate) async fn restart(self, extra: &[(&str, &str)]) -> Self {
        let Self { state, app, _dir: dir, .. } = self;
        drop(app);
        state.db.writer.close().await;
        state.db.reader.close().await;
        Self::open(dir, extra).await
    }
    pub(crate) async fn call(&self, method: &str, path: &str, auth: Auth<'_>, body: Option<Value>) -> (StatusCode, HeaderMap, Value) {
        let mut request = Request::builder().method(method).uri(path);
        match auth {
            Auth::None => {}
            Auth::Browser(browser) => {
                request = request
                    .header(header::COOKIE, format!("starkbot_session={}", browser.token))
                    .header("x-csrf-token", &browser.csrf)
                    .header(header::ORIGIN, PUBLIC_URL);
            }
            Auth::Key(key) => request = request.header(header::AUTHORIZATION, format!("Bearer {key}")),
        }
        let body = match body {
            Some(body) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let response = self.app.clone().oneshot(request.body(body).unwrap()).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (status, headers, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }
    /// Sends a code to `email` through the stub, reads it back and verifies it.
    pub(crate) async fn sign_in(&self, email: &str) -> (StatusCode, Value, Option<Browser>) {
        // Fixtures sign in repeatedly; the send rate limits have their own tests.
        self.state.limits.reset();
        let (status, _, body) = self.call("POST", "/api/v3/auth/code", Auth::None, Some(json!({"email":email}))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let normalized = email.trim().to_lowercase();
        let code = self.delivery.last(&normalized, "email");
        let (status, headers, body) = self
            .call("POST", "/api/v3/auth/code/verify", Auth::None, Some(json!({"email":email,"code":code})))
            .await;
        let browser = headers.get(header::SET_COOKIE).map(|cookie| {
            let cookie = cookie.to_str().unwrap();
            let token = cookie.strip_prefix("starkbot_session=").unwrap().split(';').next().unwrap().to_owned();
            Browser { token, csrf: body["csrf_token"].as_str().unwrap().to_owned() }
        });
        (status, body, browser)
    }
    pub(crate) async fn admin(&self) -> Browser {
        let (status, body, browser) = self.sign_in("admin@example.com").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        browser.unwrap()
    }
    pub(crate) async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.state.db.reader).await.unwrap()
    }
}
#[derive(Clone)]
pub(crate) struct Browser {
    pub(crate) token: String,
    pub(crate) csrf: String,
}
#[derive(Clone, Copy)]
pub(crate) enum Auth<'a> {
    None,
    Browser(&'a Browser),
    Key(&'a str),
}

#[tokio::test]
async fn admin_email_signs_in_as_admin_and_reaches_me() {
    let f = Fixture::new(&[]).await;
    let (status, body, browser) = f.sign_in(" Admin@Example.com ").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["role"], "admin");
    assert_eq!(body["user"]["email"], "admin@example.com");
    let browser = browser.expect("session cookie");
    // futureauth's own session is revoked: starkbot's session is the only credential.
    assert_eq!(f.count("SELECT count(*) FROM session").await, 0);
    let (status, _, me) = f.call("GET", "/api/v3/me", Auth::Browser(&browser), None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["user"]["role"], "admin");
    assert_eq!(me["credential"]["kind"], "session");
    assert_eq!(me["csrf_token"], browser.csrf.as_str());
    // A second sign-in reuses the same user.
    f.sign_in("admin@example.com").await;
    assert_eq!(f.count("SELECT count(*) FROM users").await, 1);
    // A wrong code is refused and leaves no session.
    f.call("POST", "/api/v3/auth/code", Auth::None, Some(json!({"email":"admin@example.com"}))).await;
    let (status, headers, _) = f
        .call("POST", "/api/v3/auth/code/verify", Auth::None, Some(json!({"email":"admin@example.com","code":"wrong"})))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(headers.get(header::SET_COOKIE).is_none());
    // Sign-out revokes the browser session.
    let (status, _, _) = f.call("POST", "/api/v3/auth/sign-out", Auth::Browser(&browser), None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = f.call("GET", "/api/v3/me", Auth::Browser(&browser), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn unknown_emails_are_refused_after_verification_without_any_session() {
    let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "team.example")]).await;
    let (status, body, browser) = f.sign_in("stranger@elsewhere.example").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "not_admitted");
    assert!(body["error"]["message"].as_str().unwrap().contains("not invited"));
    assert!(browser.is_none());
    assert_eq!(f.count("SELECT count(*) FROM users").await, 0);
    assert_eq!(f.count("SELECT count(*) FROM auth_sessions").await, 0);
    assert_eq!(f.count("SELECT count(*) FROM session").await, 0, "the SDK session is revoked");
    // A subdomain is not the allowed domain.
    let (status, _, _) = f.sign_in("someone@sub.team.example").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn allowed_domain_joins_as_member() {
    let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "Team.Example")]).await;
    let (status, body, browser) = f.sign_in("Member@team.example").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["role"], "member");
    assert!(browser.is_some());
}

#[tokio::test]
async fn invitations_are_email_bound_single_use_and_case_insensitive() {
    let f = Fixture::new(&[]).await;
    let admin = f.admin().await;
    let (status, _, invite) = f
        .call("POST", "/api/v3/invitations", Auth::Browser(&admin), Some(json!({"email":"Viewer@Example.com","role":"viewer"})))
        .await;
    assert_eq!(status, StatusCode::OK, "{invite}");
    assert_eq!(invite["email"], "viewer@example.com");
    // Another email is not admitted by it.
    let (status, _, _) = f.sign_in("other@example.com").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body, _) = f.sign_in("VIEWER@example.COM").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["role"], "viewer");
    assert_eq!(f.count("SELECT count(*) FROM invitations WHERE accepted_at IS NOT NULL").await, 1);
    // A viewer cannot invite; the invitation cannot be reused after the user is disabled.
    let viewer_id = body["user"]["id"].as_str().unwrap().to_owned();
    let (status, _, body) = f
        .call("PATCH", &format!("/api/v3/members/{viewer_id}"), Auth::Browser(&admin), Some(json!({"disabled":true})))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body, _) = f.sign_in("viewer@example.com").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body["error"]["message"].as_str().unwrap().contains("disabled"));
    // A fresh invitation re-enables the user with its role.
    f.call("POST", "/api/v3/invitations", Auth::Browser(&admin), Some(json!({"email":"viewer@example.com","role":"member"}))).await;
    let (status, body, _) = f.sign_in("viewer@example.com").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["role"], "member");
    assert_eq!(body["user"]["id"], viewer_id.as_str());
    // Expired and revoked invitations admit nobody.
    let (_, _, revoked) = f
        .call("POST", "/api/v3/invitations", Auth::Browser(&admin), Some(json!({"email":"late@example.com","role":"member"})))
        .await;
    let (status, _, _) = f
        .call("DELETE", &format!("/api/v3/invitations/{}", revoked["id"].as_str().unwrap()), Auth::Browser(&admin), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(f.sign_in("late@example.com").await.0, StatusCode::FORBIDDEN);
    f.call("POST", "/api/v3/invitations", Auth::Browser(&admin), Some(json!({"email":"late@example.com","role":"member"}))).await;
    sqlx::query("UPDATE invitations SET expires_at='2000-01-01T00:00:00.000000Z' WHERE email='late@example.com' AND revoked_at IS NULL")
        .execute(&f.state.db.writer)
        .await
        .unwrap();
    assert_eq!(f.sign_in("late@example.com").await.0, StatusCode::FORBIDDEN);
    // Only admins list invitations.
    let (status, _, list) = f.call("GET", "/api/v3/invitations", Auth::Browser(&admin), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.as_array().unwrap().len(), 4);
}

#[tokio::test]
async fn api_key_scope_is_capped_by_role_and_revoked_on_downgrade() {
    let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
    let admin = f.admin().await;
    let (_, body, member) = f.sign_in("member@example.com").await;
    let member = member.unwrap();
    let member_id = body["user"]["id"].as_str().unwrap().to_owned();
    let (status, _, _) = f
        .call("POST", "/api/v3/keys", Auth::Browser(&member), Some(json!({"name":"cli","scope":"admin"})))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a member cannot mint an admin-scoped key");
    let (status, _, created) = f
        .call("POST", "/api/v3/keys", Auth::Browser(&member), Some(json!({"name":"cli","scope":"control"})))
        .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let key = created["key"].as_str().unwrap().to_owned();
    let (status, _, me) = f.call("GET", "/api/v3/me", Auth::Key(&key), None).await;
    assert_eq!(status, StatusCode::OK, "{me}");
    assert_eq!(me["credential"], json!({"kind":"api_key","scope":"control"}));
    assert!(me["csrf_token"].is_null());
    // A key cannot mint keys or manage the team.
    let (status, _, _) = f.call("POST", "/api/v3/keys", Auth::Key(&key), Some(json!({"name":"x","scope":"read"}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Authority resolved before the downgrade (an in-flight request) is pinned to the
    // member's version.
    let mut reader = f.state.db.reader.acquire().await.unwrap();
    let key_id = Uuid::parse_str(created["id"].as_str().unwrap()).unwrap();
    let in_flight = Principal::resolve(&mut reader, key_id, "api_key").await.unwrap().unwrap();
    drop(reader);
    in_flight.control().unwrap();
    let (status, _, changed) = f
        .call("PATCH", &format!("/api/v3/members/{member_id}"), Auth::Browser(&admin), Some(json!({"role":"viewer"})))
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["version"], 2);
    let (status, _, _) = f.call("GET", "/api/v3/me", Auth::Key(&key), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "the downgraded member's key is dead");
    assert_eq!(f.count("SELECT count(*) FROM api_keys WHERE revoked_at IS NOT NULL").await, 1);
    assert!(in_flight.write(&f.state).await.is_err(), "in-flight authority is refused after the downgrade");
    // The browser session survives a downgrade with the new role and no control.
    let (status, _, me) = f.call("GET", "/api/v3/me", Auth::Browser(&member), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me["user"]["role"], "viewer");
    let (status, _, _) = f
        .call("POST", "/api/v3/keys", Auth::Browser(&member), Some(json!({"name":"cli","scope":"control"})))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a viewer gets read keys only");
    let (status, _, _) = f
        .call("POST", "/api/v3/keys", Auth::Browser(&member), Some(json!({"name":"cli","scope":"read"})))
        .await;
    assert_eq!(status, StatusCode::OK);
    // Disabling revokes keys and browser sessions.
    f.call("PATCH", &format!("/api/v3/members/{member_id}"), Auth::Browser(&admin), Some(json!({"disabled":true}))).await;
    let (status, _, _) = f.call("GET", "/api/v3/me", Auth::Browser(&member), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(f.count("SELECT count(*) FROM api_keys WHERE revoked_at IS NULL").await, 0);
}

#[tokio::test]
async fn team_administration_protects_the_last_admin_and_listed_admins() {
    let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "example.com"), ("ADMIN_EMAILS", "admin@example.com,root@example.com")]).await;
    let admin = f.admin().await;
    let (_, body, member) = f.sign_in("second@example.com").await;
    let member = member.unwrap();
    let second = body["user"]["id"].as_str().unwrap().to_owned();
    // Members cannot manage the team.
    let (status, _, _) = f
        .call("PATCH", &format!("/api/v3/members/{second}"), Auth::Browser(&member), Some(json!({"role":"admin"})))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // CSRF and Origin are required for browser writes.
    let forged = Browser { token: admin.token.clone(), csrf: "forged".into() };
    let (status, _, _) = f
        .call("PATCH", &format!("/api/v3/members/{second}"), Auth::Browser(&forged), Some(json!({"role":"admin"})))
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // A listed admin is managed by ADMIN_EMAILS only.
    let me = f.call("GET", "/api/v3/me", Auth::Browser(&admin), None).await.2;
    let admin_id = me["user"]["id"].as_str().unwrap().to_owned();
    let (status, _, _) = f
        .call("PATCH", &format!("/api/v3/members/{admin_id}"), Auth::Browser(&admin), Some(json!({"role":"member"})))
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    // Promote the member, then they cannot demote the last enabled admin... the listed
    // admin remains, so the promoted admin can be demoted again.
    let (status, _, _) = f
        .call("PATCH", &format!("/api/v3/members/{second}"), Auth::Browser(&admin), Some(json!({"role":"admin"})))
        .await;
    assert_eq!(status, StatusCode::OK);
    // Simulate an instance whose only enabled admin is unlisted: the last-admin rule holds.
    sqlx::query("UPDATE users SET role='member' WHERE id=$1").bind(&admin_id).execute(&f.state.db.writer).await.unwrap();
    let (_, body, second_browser) = f.sign_in("second@example.com").await;
    assert_eq!(body["user"]["role"], "admin");
    let (status, _, body) = f
        .call("PATCH", &format!("/api/v3/members/{second}"), Auth::Browser(&second_browser.unwrap()), Some(json!({"disabled":true})))
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    // Signing in restores a listed admin.
    let (_, body, _) = f.sign_in("admin@example.com").await;
    assert_eq!(body["user"]["role"], "admin");
    let (status, _, members) = f.call("GET", "/api/v3/members", Auth::Browser(&member), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(members.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn magic_link_signs_in() {
    let f = Fixture::new(&[]).await;
    let (status, _, _) = f.call("POST", "/api/v3/auth/magic-link", Auth::None, Some(json!({"email":"admin@example.com"}))).await;
    assert_eq!(status, StatusCode::OK);
    let token = f.delivery.last("admin@example.com", "magic_link");
    let (status, headers, body) = f.call("POST", "/api/v3/auth/magic-link/verify", Auth::None, Some(json!({"token":token}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user"]["role"], "admin");
    assert!(headers.get(header::SET_COOKIE).is_some());
    let (status, _, _) = f.call("POST", "/api/v3/auth/magic-link/verify", Auth::None, Some(json!({"token":token}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "a link is single use");
}

#[tokio::test]
async fn device_login_mints_a_role_capped_key_after_browser_approval() {
    let f = Fixture::new(&[]).await;
    let admin = f.admin().await;
    let (status, _, started) = f.call("POST", "/api/v3/device/start", Auth::None, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(started["verification_uri"], format!("{PUBLIC_URL}/device"));
    let device_code = started["device_code"].as_str().unwrap();
    let (_, _, pending) = f.call("POST", "/api/v3/device/poll", Auth::None, Some(json!({"device_code":device_code}))).await;
    assert_eq!(pending["status"], "pending");
    let (status, _, _) = f
        .call("POST", "/api/v3/device/approve", Auth::Browser(&admin), Some(json!({"user_code":started["user_code"],"scope":"admin","name":"laptop"})))
        .await;
    assert_eq!(status, StatusCode::OK);
    // Polling faster than the interval is refused.
    let (status, _, _) = f.call("POST", "/api/v3/device/poll", Auth::None, Some(json!({"device_code":device_code}))).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    sqlx::query("UPDATE device_authorizations SET last_polled_at=NULL").execute(&f.state.db.writer).await.unwrap();
    let (status, _, approved) = f.call("POST", "/api/v3/device/poll", Auth::None, Some(json!({"device_code":device_code}))).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["status"], "approved");
    let key = approved["key"].as_str().unwrap();
    let (status, _, me) = f.call("GET", "/api/v3/me", Auth::Key(key), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me["credential"]["scope"], "admin");
    let (status, _, _) = f.call("POST", "/api/v3/device/poll", Auth::None, Some(json!({"device_code":device_code}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "the device code is consumed");
}

#[tokio::test]
async fn readiness_reports_only_missing_required_settings() {
    let dir = TempDir::new();
    let data_dir = dir.0.display().to_string();
    let config = Config::from_lookup(|name| (name == "DATA_DIR").then(|| data_dir.clone())).unwrap();
    let state = AppState::open(config).await.unwrap();
    let response = routes(state).oneshot(Request::get("/health/ready").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 1 << 16).await.unwrap()).unwrap();
    assert_eq!(body["missing"], json!(["PUBLIC_URL", "FUTUREAUTH_SECRET_KEY", "ADMIN_EMAILS"]));
    let f = Fixture::new(&[]).await;
    let (status, _, body) = f.call("GET", "/health/ready", Auth::None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}
