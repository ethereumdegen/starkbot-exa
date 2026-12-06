//! The ChatGPT plan connection against local stubs of OpenAI's discovery, authorize
//! (simulated by the test), token, JWKS, revocation, models and Responses endpoints
//! (`OPENAI_AUTH_BASE_URL`, loopback `OPENAI_BASE_URL`).
use crate::{
    auth_tests::{Auth, Browser, Fixture},
    chatgpt, db,
    db::RowExt,
    integrations, scheduler, worker,
};
use axum::{
    Form, Json, Router,
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::Row;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

/// A test-only RSA key (PKCS#1 DER) that signs the stub's ID tokens; never deployed.
const TEST_ONLY_SIGNER_DER: &[u8] = include_bytes!("../testdata/chatgpt_test_signer.der");
const CLIENT: &str = "oaiapp_test_client";
const SUBJECT: &str = "user-sub-0001";
const EMAIL: &str = "owner@example.com";
const FULL_SCOPE: &str = "chatgpt.tokens.use.direct email offline_access openid profile resource.invoke";

#[derive(Clone, Copy, PartialEq)]
enum IdToken {
    Valid,
    BadSignature,
    WrongAudience,
    WrongNonce,
}
#[derive(Clone, Copy, PartialEq)]
enum Respond {
    Complete,
    UsageLimit,
}

struct StubState {
    origin: String,
    pool: Option<sqlx::SqlitePool>,
    challenge: String,
    nonce: String,
    scope: String,
    id_token: IdToken,
    expires_in: i64,
    refresh_refused: Option<&'static str>,
    /// The account the stub signs ID tokens for (sign-ins and refreshes).
    subject: String,
    email: String,
    /// How long a refresh takes.
    refresh_delay_ms: u64,
    /// The `scope` a refresh returns (omitted when `None`: the grant is retained).
    refresh_scope: Option<String>,
    /// The code exchange returns no ID token (incomplete credentials).
    omit_id_token: bool,
    /// The account's models endpoint lists nothing.
    no_models: bool,
    respond: Respond,
    counter: u32,
    exchanges: Vec<HashMap<String, String>>,
    registered_before_exchange: Vec<bool>,
    refreshes: Vec<HashMap<String, String>>,
    revocations: Vec<HashMap<String, String>>,
    /// Every access, refresh and ID token issued.
    issued: Vec<String>,
    access: String,
    model_auth: Vec<String>,
    responses: Vec<(HeaderMap, Value)>,
}

#[derive(Clone)]
struct Stub(Arc<Mutex<StubState>>);
impl Stub {
    async fn serve() -> (Self, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let stub = Self(Arc::new(Mutex::new(StubState {
            origin: origin.clone(),
            pool: None,
            challenge: String::new(),
            nonce: String::new(),
            scope: FULL_SCOPE.into(),
            id_token: IdToken::Valid,
            expires_in: 3600,
            refresh_refused: None,
            subject: SUBJECT.into(),
            email: EMAIL.into(),
            refresh_delay_ms: 150,
            refresh_scope: None,
            omit_id_token: false,
            no_models: false,
            respond: Respond::Complete,
            counter: 0,
            exchanges: Vec::new(),
            registered_before_exchange: Vec::new(),
            refreshes: Vec::new(),
            revocations: Vec::new(),
            issued: Vec::new(),
            access: String::new(),
            model_auth: Vec::new(),
            responses: Vec::new(),
        })));
        let (a, b, c, d, e) = (stub.clone(), stub.clone(), stub.clone(), stub.clone(), stub.clone());
        let router = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(move || {
                    let origin = a.0.lock().unwrap().origin.clone();
                    async move {
                        Json(json!({
                            "issuer": origin,
                            "authorization_endpoint": format!("{origin}/api/accounts/authorize"),
                            "token_endpoint": format!("{origin}/api/accounts/oauth/token"),
                            "jwks_uri": format!("{origin}/.well-known/jwks.json"),
                            "revocation_endpoint": format!("{origin}/oauth/revoke"),
                        }))
                    }
                }),
            )
            .route("/.well-known/jwks.json", get(|| async { Json(jwks()) }))
            .route("/api/accounts/oauth/token", post(move |Form(form): Form<HashMap<String, String>>| token(b.clone(), form)))
            .route(
                "/oauth/revoke",
                post(move |Form(form): Form<HashMap<String, String>>| {
                    c.0.lock().unwrap().revocations.push(form);
                    async { StatusCode::OK }
                }),
            )
            .route(
                "/v1/models",
                get(move |headers: HeaderMap| {
                    let auth = headers.get(header::AUTHORIZATION).map(|v| v.to_str().unwrap().to_owned()).unwrap_or_default();
                    let no_models = {
                        let mut state = d.0.lock().unwrap();
                        state.model_auth.push(auth);
                        state.no_models
                    };
                    async move {
                        if no_models {
                            return Json(json!({"models":[{"slug":"internal-preview","display_name":"Hidden","visibility":"hide"}]}));
                        }
                        Json(json!({"models":[
                            {"slug":"gpt-6.2-sol","display_name":"GPT-6.2 Sol","visibility":"list"},
                            {"slug":"internal-preview","display_name":"Hidden","visibility":"hide"},
                            {"slug":"gpt-6-luna","display_name":"GPT-6 Luna","visibility":"list"}
                        ]}))
                    }
                }),
            )
            .route(
                "/v1/responses",
                post(move |headers: HeaderMap, Json(body): Json<Value>| {
                    let respond = {
                        let mut state = e.0.lock().unwrap();
                        state.responses.push((headers, body));
                        state.respond
                    };
                    async move { responses(respond) }
                }),
            );
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        (stub, origin)
    }
    fn with<T>(&self, f: impl FnOnce(&mut StubState) -> T) -> T {
        f(&mut self.0.lock().unwrap())
    }
    /// The user approves in the browser: the authorization server keeps the PKCE
    /// challenge and nonce of the authorize URL and redirects with a code.
    fn approve(&self, authorize_url: &str) -> HashMap<String, String> {
        let url = reqwest::Url::parse(authorize_url).unwrap();
        let params: HashMap<String, String> = url.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
        self.with(|state| {
            state.challenge = params["code_challenge"].clone();
            state.nonce = params["nonce"].clone();
        });
        params
    }
}

fn signer() -> ring::rsa::KeyPair {
    ring::rsa::KeyPair::from_der(TEST_ONLY_SIGNER_DER).unwrap()
}
fn jwks() -> Value {
    let public = ring::rsa::PublicKeyComponents::<Vec<u8>>::from(signer().public());
    json!({"keys":[{"kty":"RSA","kid":"test-key","alg":"RS256","use":"sig","n":URL_SAFE_NO_PAD.encode(public.n),"e":URL_SAFE_NO_PAD.encode(public.e)}]})
}
fn jwt(claims: &Value) -> String {
    let header = URL_SAFE_NO_PAD.encode(json!({"alg":"RS256","kid":"test-key","typ":"JWT"}).to_string());
    let input = format!("{header}.{}", URL_SAFE_NO_PAD.encode(claims.to_string()));
    let key = signer();
    let mut signature = vec![0; key.public().modulus_len()];
    key.sign(&ring::signature::RSA_PKCS1_SHA256, &ring::rand::SystemRandom::new(), input.as_bytes(), &mut signature).unwrap();
    format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature))
}

async fn token(stub: Stub, form: HashMap<String, String>) -> axum::response::Response {
    let pool = stub.with(|state| state.pool.clone());
    if form["grant_type"] == "authorization_code" {
        // The issued client id must already be saved when the code is exchanged.
        let saved: i64 = sqlx::query_scalar("SELECT count(*) FROM chatgpt_registrations WHERE client_id=$1")
            .bind(&form["client_id"])
            .fetch_one(pool.as_ref().unwrap())
            .await
            .unwrap();
        let mut state = stub.0.lock().unwrap();
        state.registered_before_exchange.push(saved == 1);
        state.exchanges.push(form.clone());
        let verifier_ok = URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes())) == state.challenge;
        if !verifier_ok || form["code"] != "code-1" {
            return (StatusCode::BAD_REQUEST, Json(json!({"error":"invalid_grant"}))).into_response();
        }
        let now = chrono::Utc::now().timestamp();
        let (audience, nonce) = match state.id_token {
            IdToken::WrongAudience => ("oaiapp_someone_else".to_owned(), state.nonce.clone()),
            IdToken::WrongNonce => (form["client_id"].clone(), "another-nonce".to_owned()),
            _ => (form["client_id"].clone(), state.nonce.clone()),
        };
        let claims = json!({"iss":state.origin,"sub":state.subject,"aud":[audience],"nonce":nonce,"email":state.email,"email_verified":true,"name":"Plan Owner","iat":now,"exp":now+3600,"https://api.openai.com/auth":{"per_user_salt":"salt"}});
        let mut id_token = jwt(&claims);
        if state.id_token == IdToken::BadSignature {
            let forged = URL_SAFE_NO_PAD.encode(json!({"iss":state.origin,"sub":"attacker","aud":[CLIENT],"nonce":state.nonce,"iat":now,"exp":now+3600}).to_string());
            let parts: Vec<&str> = id_token.split('.').collect();
            id_token = format!("{}.{forged}.{}", parts[0], parts[2]);
        }
        let omit = state.omit_id_token;
        let response = issue(&mut state, (!omit).then_some(id_token), true);
        return Json(response).into_response();
    }
    assert_eq!(form["grant_type"], "refresh_token");
    let (refused, delay) = {
        let mut state = stub.0.lock().unwrap();
        state.refreshes.push(form.clone());
        (state.refresh_refused, state.refresh_delay_ms)
    };
    // Slow enough that concurrent callers would race without single-flight.
    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
    if let Some(code) = refused {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":code}))).into_response();
    }
    let mut state = stub.0.lock().unwrap();
    let now = chrono::Utc::now().timestamp();
    let id_token = jwt(&json!({"iss":state.origin,"sub":state.subject,"aud":form["client_id"],"iat":now,"exp":now+3600}));
    let mut response = issue(&mut state, Some(id_token), false);
    if let Some(scope) = &state.refresh_scope {
        response["scope"] = json!(scope);
    }
    Json(response).into_response()
}

fn issue(state: &mut StubState, id_token: Option<String>, scope: bool) -> Value {
    state.counter += 1;
    let access = format!("at-{}-{}", state.counter, Uuid::new_v4().simple());
    let refresh = format!("rt-{}-{}", state.counter, Uuid::new_v4().simple());
    state.access = access.clone();
    state.issued.extend([access.clone(), refresh.clone()]);
    state.issued.extend(id_token.clone());
    let mut response = json!({"access_token":access,"refresh_token":refresh,"token_type":"Bearer","expires_in":state.expires_in,"id_token":id_token});
    if scope {
        response["scope"] = json!(state.scope);
    }
    response
}

fn responses(respond: Respond) -> axum::response::Response {
    match respond {
        Respond::Complete => {
            let delta = json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"Hello from the plan"});
            let completed = json!({"type":"response.completed","response":{"status":"completed","output":[
                {"type":"message","id":"msg_1","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Hello from the plan"}]}
            ],"usage":{"input_tokens":3,"output_tokens":4}}});
            ([(header::CONTENT_TYPE, "text/event-stream")], format!("data: {delta}\n\ndata: {completed}\n\n")).into_response()
        }
        Respond::UsageLimit => (
            StatusCode::TOO_MANY_REQUESTS,
            [("x-request-id", "req_limit_1")],
            Json(json!({"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"limit for this user","type":"usage_limit","param":null}})),
        )
            .into_response(),
    }
}

struct Plan {
    f: Fixture,
    stub: Stub,
    admin: Browser,
}
impl Plan {
    async fn new() -> Self {
        let (stub, origin) = Stub::serve().await;
        let api = format!("{origin}/v1");
        let f = Fixture::new(&[
            ("OPENAI_AUTH_BASE_URL", &origin),
            ("OPENAI_BASE_URL", &api),
            ("ADMIN_EMAILS", "admin@example.com,second@example.com"),
            ("ALLOWED_EMAIL_DOMAINS", "example.com"),
        ])
        .await;
        stub.with(|state| state.pool = Some(f.state.db.reader.clone()));
        let admin = f.admin().await;
        Self { f, stub, admin }
    }
    async fn start(&self, browser: &Browser, body: Value) -> (StatusCode, Value) {
        let (status, _, body) = self.f.call("POST", "/api/v3/integrations/chatgpt/start", Auth::Browser(browser), Some(body)).await;
        (status, body)
    }
    async fn complete(&self, browser: &Browser, callback: &str) -> (StatusCode, Value) {
        let (status, _, body) = self
            .f
            .call("POST", "/api/v3/integrations/chatgpt/complete", Auth::Browser(browser), Some(json!({"callback_url":callback})))
            .await;
        (status, body)
    }
    /// Start, approve and return the callback address the browser could not open.
    async fn approved(&self, browser: &Browser) -> (HashMap<String, String>, String) {
        let (status, started) = self.start(browser, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{started}");
        let params = self.stub.approve(started["authorize_url"].as_str().unwrap());
        let client = if params["client_id"] == "dynamic_agent_client" { format!("&client_id={CLIENT}") } else { String::new() };
        let callback = format!(
            "{}?code=code-1&scope={}&state={}{client}",
            chatgpt::REDIRECT_URI,
            FULL_SCOPE.replace(' ', "+"),
            url_escape(&params["state"])
        );
        (params, callback)
    }
    async fn connect(&self) -> Value {
        let (_, callback) = self.approved(&self.admin).await;
        let (status, body) = self.complete(&self.admin, &callback).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body
    }
    async fn row(&self) -> sqlx::sqlite::SqliteRow {
        sqlx::query("SELECT * FROM integrations WHERE kind='chatgpt' ORDER BY created_at DESC LIMIT 1")
            .fetch_one(&self.f.state.db.reader)
            .await
            .unwrap()
    }
    async fn metadata(&self) -> Value {
        self.row().await.try_get("metadata").unwrap()
    }
    /// The live connection's stored refresh token.
    async fn stored_refresh(&self) -> String {
        let row = self.row().await;
        let tokens: Value = serde_json::from_str(&integrations::decrypt_secret(&self.f.state, &row).unwrap()).unwrap();
        tokens["refresh_token"].as_str().unwrap().to_owned()
    }
    /// The latest refresh token the stub issued.
    fn issued_refresh(&self) -> String {
        self.stub.with(|state| state.issued.iter().rev().find(|token| token.starts_with("rt-")).cloned().unwrap())
    }
    /// The tokens revoked at the stub, in order.
    fn revoked(&self) -> Vec<String> {
        self.stub.with(|state| state.revocations.iter().map(|form| form["token"].clone()).collect())
    }
    /// The live connection's access token is due for renewal.
    async fn expire(&self) {
        sqlx::query("UPDATE integrations SET metadata=json_set(metadata,'$.expires_at',$1) WHERE kind='chatgpt' AND revoked_at IS NULL")
            .bind(json!(db::now()).as_str().unwrap().to_owned())
            .execute(&self.f.state.db.writer)
            .await
            .unwrap();
    }
    /// Waits until the stub has received `count` refresh requests.
    async fn refreshes_reach(&self, count: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while self.stub.with(|state| state.refreshes.len()) < count {
            assert!(std::time::Instant::now() < deadline, "the refresh never reached the token endpoint");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }
    /// Every issued token is absent from `text`.
    fn assert_no_tokens(&self, text: &str, what: &str) {
        for token in self.stub.with(|state| state.issued.clone()) {
            assert!(!text.contains(&token), "{what} contains an issued token");
        }
    }
    async fn assert_database_has_no_plaintext_tokens(&self) {
        // The WAL holds the latest pages; checkpoint so the main file is complete as well.
        sqlx::query("PRAGMA wal_checkpoint(FULL)").execute(&self.f.state.db.writer).await.unwrap();
        let dir = &self.f.state.config.data_dir;
        for file in [db::DATABASE_FILE.to_owned(), format!("{}-wal", db::DATABASE_FILE)] {
            if let Ok(bytes) = std::fs::read(dir.join(&file)) {
                self.assert_no_tokens(&String::from_utf8_lossy(&bytes), &file);
            }
        }
    }
}

fn url_escape(value: &str) -> String {
    value
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

#[tokio::test]
async fn connecting_saves_the_issued_client_first_verifies_the_identity_and_stores_tokens_encrypted() {
    let p = Plan::new().await;
    let (status, started) = p.start(&p.admin, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    assert_eq!(started["registration"], "new");
    let params = p.stub.approve(started["authorize_url"].as_str().unwrap());
    let origin = p.stub.with(|state| state.origin.clone());
    assert!(started["authorize_url"].as_str().unwrap().starts_with(&format!("{origin}/api/accounts/authorize?")));
    for (name, value) in [
        ("client_id", "dynamic_agent_client"),
        ("response_type", "code"),
        ("redirect_uri", "http://127.0.0.1:1455/auth/callback"),
        ("scope", "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"),
        ("resource", "https://api.openai.com/v1"),
        ("code_challenge_method", "S256"),
        ("agent_name_hint", "starkbot"),
    ] {
        assert_eq!(params.get(name).map(String::as_str), Some(value), "{name}");
    }
    let host = params["ext_agent_host_id"].clone();
    assert!(host.starts_with("urn:uuid:") && Uuid::parse_str(&host["urn:uuid:".len()..]).is_ok(), "{host}");
    assert!(!params.contains_key("login_hint") && !params.contains_key("prompt"));
    let stored: String = sqlx::query_scalar("SELECT value FROM instance_meta WHERE name=$1")
        .bind(chatgpt::HOST_ID_META)
        .fetch_one(&p.f.state.db.reader)
        .await
        .unwrap();
    assert_eq!(stored, host, "the host id is persisted");
    // The attempt stores hashes and an encrypted verifier, never the raw values.
    let attempt = sqlx::query("SELECT * FROM chatgpt_attempts").fetch_one(&p.f.state.db.reader).await.unwrap();
    let raw = format!("{:?}", [attempt.try_get::<String, _>("state_hash").unwrap(), attempt.try_get("nonce_hash").unwrap(), attempt.try_get("verifier_ciphertext").unwrap()]);
    assert!(!raw.contains(&params["state"]) && !raw.contains(&params["nonce"]));

    let callback = format!("{}?code=code-1&scope={}&state={}&client_id={CLIENT}", chatgpt::REDIRECT_URI, FULL_SCOPE.replace(' ', "+"), url_escape(&params["state"]));
    let (status, connection) = p.complete(&p.admin, &callback).await;
    assert_eq!(status, StatusCode::CREATED, "{connection}");
    assert_eq!(p.stub.with(|state| state.registered_before_exchange.clone()), [true], "the issued client id was saved before the exchange");
    let exchange = p.stub.with(|state| state.exchanges[0].clone());
    assert_eq!(
        (exchange["client_id"].as_str(), exchange["redirect_uri"].as_str(), exchange["resource"].as_str(), exchange["grant_type"].as_str()),
        (CLIENT, "http://127.0.0.1:1455/auth/callback", "https://api.openai.com/v1", "authorization_code")
    );
    assert!(!exchange.contains_key("client_secret"));
    assert_eq!((&connection["kind"], &connection["version"]), (&json!("chatgpt"), &json!(1)));
    let metadata = &connection["metadata"];
    assert_eq!((&metadata["email"], &metadata["name"], &metadata["client_id"], &metadata["subject"]), (&json!(EMAIL), &json!("Plan Owner"), &json!(CLIENT), &json!(SUBJECT)));
    assert_eq!((&metadata["status"], &metadata["funding"]), (&json!("connected"), &json!("chatgpt_plan")));
    assert_eq!(metadata["models"], json!([{"id":"gpt-6.2-sol","name":"GPT-6.2 Sol"},{"id":"gpt-6-luna","name":"GPT-6 Luna"}]), "visibility:list only, in order");
    let access = p.stub.with(|state| state.access.clone());
    assert_eq!(p.stub.with(|state| state.model_auth.clone()), [format!("Bearer {access}")]);

    // Tokens are encrypted at rest and never part of an API response.
    let row = p.row().await;
    let ciphertext: String = row.try_get("secret_ciphertext").unwrap();
    assert!(ciphertext.starts_with("v1:"));
    let decrypted: Value = serde_json::from_str(&integrations::decrypt_secret(&p.f.state, &row).unwrap()).unwrap();
    assert_eq!(decrypted["access_token"], access);
    p.assert_no_tokens(&connection.to_string(), "the complete response");
    let (_, _, listed) = p.f.call("GET", "/api/v3/integrations", Auth::Browser(&p.admin), None).await;
    p.assert_no_tokens(&listed.to_string(), "GET /integrations");
    let (_, _, catalog) = p.f.call("GET", "/api/v3/models", Auth::Browser(&p.admin), None).await;
    p.assert_no_tokens(&catalog.to_string(), "GET /models");
    assert_eq!((&catalog["default_provider"], &catalog["default_model"]), (&json!("chatgpt"), &json!("gpt-6.2-sol")));
    assert_eq!((&catalog["providers"][0]["id"], &catalog["providers"][0]["configured"]), (&json!("chatgpt"), &json!(true)));
    p.assert_database_has_no_plaintext_tokens().await;

    // A later sign-in reuses the registration and the host id, without the name hint;
    // it replaces the connection as a new row and revokes the previous one.
    let (params, callback) = p.approved(&p.admin).await;
    assert_eq!((params["client_id"].as_str(), params["ext_agent_host_id"].as_str()), (CLIENT, host.as_str()));
    assert_eq!(params.get("login_hint").map(String::as_str), Some(EMAIL));
    assert!(!params.contains_key("agent_name_hint") && !params.contains_key("prompt"));
    let (status, replaced) = p.complete(&p.admin, &callback).await;
    assert_eq!(status, StatusCode::CREATED, "{replaced}");
    let previous = sqlx::query("SELECT version,revoked_at,secret_ciphertext FROM integrations WHERE id=$1")
        .bind(connection["id"].as_str().unwrap())
        .fetch_one(&p.f.state.db.reader)
        .await
        .unwrap();
    assert_eq!(previous.try_get::<i64, _>("version").unwrap(), 2);
    assert!(previous.opt_time("revoked_at").unwrap().is_some());
    assert_eq!(previous.try_get::<String, _>("secret_ciphertext").unwrap(), "", "replaced tokens are cleared");
    assert_eq!(p.f.count("SELECT count(*) FROM integrations WHERE kind='chatgpt' AND revoked_at IS NULL").await, 1);
    // A pasted address is single use.
    let (status, used) = p.complete(&p.admin, &callback).await;
    assert_eq!((status, &used["error"]["code"]), (StatusCode::CONFLICT, &json!("chatgpt_attempt_used")));
    p.assert_database_has_no_plaintext_tokens().await;
}

#[tokio::test]
async fn sign_ins_that_do_not_check_out_are_refused_without_a_connection() {
    let p = Plan::new().await;
    let refused = |expected: StatusCode, code: &'static str| {
        move |(status, body): (StatusCode, Value)| {
            assert_eq!((status, body["error"]["code"].as_str()), (expected, Some(code)), "{body}");
        }
    };
    // Not the loopback callback, or a state that was never issued.
    refused(StatusCode::BAD_REQUEST, "chatgpt_callback_invalid")(p.complete(&p.admin, "https://evil.example/auth/callback?code=c&state=s").await);
    refused(StatusCode::BAD_REQUEST, "chatgpt_callback_invalid")(p.complete(&p.admin, "http://127.0.0.1:1455/callback?code=c&state=s").await);
    refused(StatusCode::BAD_REQUEST, "chatgpt_attempt_unknown")(
        p.complete(&p.admin, &format!("{}?code=code-1&state=forged&client_id={CLIENT}", chatgpt::REDIRECT_URI)).await,
    );

    // Another admin (or another browser session) cannot complete this admin's attempt.
    let (_, callback) = p.approved(&p.admin).await;
    let (status, _, second) = p.f.sign_in("second@example.com").await;
    assert_eq!(status, StatusCode::OK);
    let second = second.unwrap();
    refused(StatusCode::FORBIDDEN, "chatgpt_attempt_forbidden")(p.complete(&second, &callback).await);
    let (_, _, other_browser) = p.f.sign_in("admin@example.com").await;
    refused(StatusCode::FORBIDDEN, "chatgpt_attempt_forbidden")(p.complete(&other_browser.unwrap(), &callback).await);

    // An expired attempt.
    sqlx::query("UPDATE chatgpt_attempts SET expires_at=$1").bind(db::ts(db::now() - chrono::Duration::seconds(1))).execute(&p.f.state.db.writer).await.unwrap();
    refused(StatusCode::BAD_REQUEST, "chatgpt_attempt_expired")(p.complete(&p.admin, &callback).await);

    // Declined consent: the state is checked, the attempt ends, no code is exchanged.
    let (params, _) = p.approved(&p.admin).await;
    let denied = format!("{}?error=access_denied&state={}", chatgpt::REDIRECT_URI, url_escape(&params["state"]));
    refused(StatusCode::BAD_REQUEST, "chatgpt_access_denied")(p.complete(&p.admin, &denied).await);
    assert!(p.stub.with(|state| state.exchanges.is_empty()));

    // A new registration's callback without the issued client id is incomplete.
    let (params, _) = p.approved(&p.admin).await;
    let incomplete = format!("{}?code=code-1&state={}", chatgpt::REDIRECT_URI, url_escape(&params["state"]));
    refused(StatusCode::BAD_REQUEST, "chatgpt_registration_incomplete")(p.complete(&p.admin, &incomplete).await);

    // ID tokens with a bad signature, another audience or another nonce.
    for (mode, case) in [(IdToken::BadSignature, "signature"), (IdToken::WrongAudience, "audience"), (IdToken::WrongNonce, "nonce")] {
        p.stub.with(|state| state.id_token = mode);
        let (_, callback) = p.approved(&p.admin).await;
        let (status, body) = p.complete(&p.admin, &callback).await;
        assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("chatgpt_identity_invalid")), "{case}: {body}");
    }
    assert!(p.stub.with(|state| state.revocations.len()) >= 3, "tokens that are not kept are revoked");
    p.stub.with(|state| state.id_token = IdToken::Valid);

    // A valid sign-in without plan usage: nothing is connected, the next sign-in asks
    // for consent again with the saved registration.
    p.stub.with(|state| state.scope = "email offline_access openid profile resource.invoke".into());
    let (_, callback) = p.approved(&p.admin).await;
    let (status, body) = p.complete(&p.admin, &callback).await;
    assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("chatgpt_plan_not_allowed")), "{body}");
    assert!(body["error"]["message"].as_str().unwrap().contains("plan usage wasn't allowed"));
    assert_eq!(p.f.count("SELECT count(*) FROM integrations WHERE kind='chatgpt'").await, 0);
    let (params, _) = p.approved(&p.admin).await;
    assert_eq!((params["client_id"].as_str(), params.get("prompt").map(String::as_str)), (CLIENT, Some("consent")));
    p.assert_database_has_no_plaintext_tokens().await;
}

#[tokio::test]
async fn only_admin_browser_sessions_connect_the_plan() {
    let p = Plan::new().await;
    let (status, _, member) = p.f.sign_in("member@example.com").await;
    assert_eq!(status, StatusCode::OK);
    let member = member.unwrap();
    assert_eq!(p.start(&member, json!({})).await.0, StatusCode::FORBIDDEN);
    let (_, callback) = p.approved(&p.admin).await;
    assert_eq!(p.complete(&member, &callback).await.0, StatusCode::FORBIDDEN);
    // Admin API keys cannot either (the attempt is bound to a browser session).
    let (_, _, key) = p
        .f
        .call("POST", "/api/v3/keys", Auth::Browser(&p.admin), Some(json!({"name":"admin key","scope":"admin"})))
        .await;
    let key = key["key"].as_str().unwrap();
    let (status, _, _) = p.f.call("POST", "/api/v3/integrations/chatgpt/start", Auth::Key(key), Some(json!({}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // A pasted secret cannot create a plan connection.
    let (status, _, _) = p
        .f
        .call("POST", "/api/v3/integrations", Auth::Browser(&p.admin), Some(json!({"kind":"chatgpt","secret":"anything-at-all"})))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Members cannot disconnect it.
    let connection = p.connect().await;
    let path = format!("/api/v3/integrations/{}", connection["id"].as_str().unwrap());
    assert_eq!(p.f.call("DELETE", &path, Auth::Browser(&member), None).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn tokens_refresh_before_expiry_one_at_a_time_and_disconnect_revokes_the_session() {
    let p = Plan::new().await;
    // The sign-in's access token expires within the refresh margin; renewed ones do not.
    p.stub.with(|state| state.expires_in = 60);
    let connection = p.connect().await;
    p.stub.with(|state| state.expires_in = 3600);
    let id = Uuid::parse_str(connection["id"].as_str().unwrap()).unwrap();
    let first_refresh = p.stub.with(|state| state.issued[1].clone());
    let (a, b) = tokio::join!(chatgpt::access_token(&p.f.state, id, 1), chatgpt::access_token(&p.f.state, id, 1));
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(p.stub.with(|state| state.refreshes.len()), 1, "concurrent callers share one refresh");
    let refresh = p.stub.with(|state| state.refreshes[0].clone());
    assert_eq!(
        (refresh["client_id"].as_str(), refresh["refresh_token"].as_str(), refresh["resource"].as_str()),
        (CLIENT, first_refresh.as_str(), "https://api.openai.com/v1")
    );
    assert!(!refresh.contains_key("scope"), "the grant is retained");
    let renewed = p.stub.with(|state| state.access.clone());
    assert_eq!((a.as_str(), b.as_str()), (renewed.as_str(), renewed.as_str()));
    // Rotated in place: same version, so pinned runs keep their funding.
    let row = p.row().await;
    assert_eq!(row.try_get::<i64, _>("version").unwrap(), 1);
    let stored: Value = serde_json::from_str(&integrations::decrypt_secret(&p.f.state, &row).unwrap()).unwrap();
    assert_eq!(stored["access_token"], renewed);
    assert!(stored.get("pending_id_token").is_none(), "the refreshed ID token verified");
    let metadata = p.metadata().await;
    assert_eq!(metadata["scopes"].as_array().unwrap().len(), 6, "scopes kept when the refresh omits them");
    assert!(metadata["refreshed_at"].is_string());
    p.assert_database_has_no_plaintext_tokens().await;

    // A fresh token is returned without another refresh.
    assert_eq!(chatgpt::access_token(&p.f.state, id, 1).await.unwrap(), renewed);
    assert_eq!(p.stub.with(|state| state.refreshes.len()), 1);

    // Disconnect revokes the renewable session, clears the tokens, keeps the registration.
    let current_refresh = p.stub.with(|state| state.issued[state.issued.len() - 2].clone());
    let (status, _, _) = p.f.call("DELETE", &format!("/api/v3/integrations/{id}"), Auth::Browser(&p.admin), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let revocation = p.stub.with(|state| state.revocations.last().cloned().unwrap());
    assert_eq!(
        (revocation["token"].as_str(), revocation["token_type_hint"].as_str(), revocation["client_id"].as_str()),
        (current_refresh.as_str(), "refresh_token", CLIENT)
    );
    let row = p.row().await;
    assert!(row.opt_time("revoked_at").unwrap().is_some());
    assert_eq!(row.try_get::<String, _>("secret_ciphertext").unwrap(), "");
    assert_eq!(p.f.count("SELECT count(*) FROM chatgpt_registrations WHERE subject IS NOT NULL").await, 1);
    assert!(chatgpt::access_token(&p.f.state, id, 1).await.is_err());
}

#[tokio::test]
async fn a_refused_refresh_marks_the_connection_for_re_connection_without_deleting_it() {
    let p = Plan::new().await;
    p.stub.with(|state| {
        state.expires_in = 60;
        state.refresh_refused = Some("invalid_grant");
    });
    let connection = p.connect().await;
    let id = Uuid::parse_str(connection["id"].as_str().unwrap()).unwrap();
    let error = chatgpt::access_token(&p.f.state, id, 1).await.unwrap_err();
    assert!(error.2.contains("needs re-connection"), "{}", error.2);
    let row = p.row().await;
    assert!(row.opt_time("revoked_at").unwrap().is_none(), "the connection is kept");
    let metadata = p.metadata().await;
    assert_eq!(metadata["status"], "needs_reconnect");
    assert!(metadata["status_reason"].as_str().unwrap().contains("invalid_grant"));
    let stored: Value = serde_json::from_str(&integrations::decrypt_secret(&p.f.state, &row).unwrap()).unwrap();
    assert_eq!((&stored["access_token"], &stored["refresh_token"]), (&json!(""), &json!("")), "unusable tokens are cleared");
    // Admins see it; new work does not use it.
    let (_, _, listed) = p.f.call("GET", "/api/v3/integrations", Auth::Browser(&p.admin), None).await;
    assert_eq!(listed[0]["metadata"]["status"], "needs_reconnect");
    let (_, _, catalog) = p.f.call("GET", "/api/v3/models", Auth::Browser(&p.admin), None).await;
    assert_eq!((&catalog["providers"][0]["configured"], &catalog["default_provider"]), (&json!(false), &json!("openai")));
    assert_eq!(p.stub.with(|state| state.refreshes.len()), 1, "a refused refresh is not retried");
    // Reconnecting replaces it.
    p.stub.with(|state| state.refresh_refused = None);
    let replaced = p.connect().await;
    assert_eq!(replaced["metadata"]["status"], "connected");
}

/// Queues a turn in a new session of a new bot and drives it through the worker.
async fn run_turn(p: &Plan, body: Value) -> (Value, Value, String) {
    let admin = Auth::Browser(&p.admin);
    let (_, _, bot) = p.f.call("POST", "/api/v3/bots", admin, Some(json!({"name":"Planner","color":"#336699"}))).await;
    let sessions = format!("/api/v3/bots/{}/sessions", bot["id"].as_str().unwrap());
    let (status, _, session) = p.f.call("POST", &sessions, admin, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    let path = format!("{sessions}/{}", session["id"].as_str().unwrap());
    let (status, _, accepted) = p.f.call("POST", &format!("{path}/messages"), admin, Some(json!({"message":"Say hello"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let (claimed, fence) = scheduler::claim(&p.f.state).await.unwrap().unwrap();
    worker::drive(p.f.state.clone(), claimed, fence).await.unwrap();
    let path = format!("/api/v3/bots/{}/runs/{}", bot["id"].as_str().unwrap(), accepted["run_id"].as_str().unwrap());
    let (_, _, run) = p.f.call("GET", &path, admin, None).await;
    (session, run, path)
}

#[tokio::test]
async fn a_run_streams_through_the_plan_with_the_documented_request_shape() {
    let p = Plan::new().await;
    let connection = p.connect().await;
    // No provider chosen: the connected plan and its first model are the default.
    let (session, run, path) = run_turn(&p, json!({})).await;
    assert_eq!((&session["provider"], &session["model"]), (&json!("chatgpt"), &json!("gpt-6.2-sol")));
    assert_eq!((&run["status"], &run["final_text"]), (&json!("succeeded"), &json!("Hello from the plan")), "{run}");
    let pinned = sqlx::query("SELECT provider_integration_id,provider_integration_version FROM runs").fetch_one(&p.f.state.db.reader).await.unwrap();
    assert_eq!(pinned.try_get::<String, _>(0).unwrap(), connection["id"].as_str().unwrap());
    assert_eq!(pinned.try_get::<i64, _>(1).unwrap(), 1);
    let (headers, body) = p.stub.with(|state| state.responses[0].clone());
    let access = p.stub.with(|state| state.access.clone());
    assert_eq!(headers[header::AUTHORIZATION], format!("Bearer {access}").as_str());
    assert_eq!(headers[header::ACCEPT], "text/event-stream");
    assert!(headers.get("openai-organization").is_none() && headers.get("openai-project").is_none());
    assert_eq!((&body["model"], &body["store"], &body["stream"]), (&json!("gpt-6.2-sol"), &json!(false), &json!(true)));
    for field in [
        "background", "conversation", "max_output_tokens", "max_tool_calls", "metadata", "moderation", "prompt",
        "prompt_cache_retention", "safety_identifier", "temperature", "top_logprobs", "top_p", "truncation", "user",
        "previous_response_id",
    ] {
        assert!(body.get(field).is_none(), "unsupported field {field} sent");
    }
    assert!(body["input"].is_array() && body["instructions"].is_string());
    assert!(body["input"].as_array().unwrap().iter().all(|item| item["role"] != "system"));
    assert_eq!(body["tools"].as_array().unwrap().len(), 1);
    assert_eq!(body["tools"][0]["type"], "namespace", "function tools are grouped in a namespace");
    let (_, _, trace) = p.f.call("GET", &format!("{path}/trace"), Auth::Browser(&p.admin), None).await;
    p.assert_no_tokens(&format!("{run}{trace}"), "the run and its trace");
}

#[tokio::test]
async fn a_usage_limit_fails_the_run_with_a_manage_usage_hint() {
    let p = Plan::new().await;
    p.connect().await;
    p.stub.with(|state| state.respond = Respond::UsageLimit);
    let (_, run, _) = run_turn(&p, json!({"provider":"chatgpt","model":"gpt-6-luna"})).await;
    assert_eq!(run["status"], "failed", "{run}");
    let error = run["error"].as_str().unwrap();
    assert!(error.contains("ChatGPT plan usage limit reached"), "{error}");
    assert!(error.contains("Manage usage: https://chatgpt.com/settings/usage"), "{error}");
    assert!(error.contains("subscription_sharing_usage_limit_exceeded") && error.contains("req_limit_1"), "{error}");
    assert!(!error.contains("limit for this user"), "server text is not echoed");
    assert_eq!(p.stub.with(|state| state.responses.len()), 1, "usage-limit errors are not retried");
}

#[tokio::test]
async fn a_refresh_whose_caller_is_cancelled_still_stores_the_rotated_tokens() {
    let p = Plan::new().await;
    p.stub.with(|state| {
        state.expires_in = 60;
        state.refresh_delay_ms = 300;
    });
    let connection = p.connect().await;
    p.stub.with(|state| state.expires_in = 3600);
    let id = Uuid::parse_str(connection["id"].as_str().unwrap()).unwrap();
    let signed_in = p.stored_refresh().await;
    // The single writer is busy as well while the refresh is in flight.
    let writer = p.f.state.db.write().await.unwrap();
    let mut caller = Box::pin(chatgpt::access_token(&p.f.state, id, 1));
    tokio::select! {
        _ = &mut caller => panic!("the refresh finished before the caller was cancelled"),
        () = p.refreshes_reach(1) => {}
    }
    // The run is stopped mid-refresh: OpenAI has already spent the signed-in token.
    drop(caller);
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    drop(writer);
    // The next caller gets the rotated tokens without refreshing again.
    let renewed = chatgpt::access_token(&p.f.state, id, 1).await.unwrap();
    assert_eq!(renewed, p.stub.with(|state| state.access.clone()));
    assert_eq!(p.stub.with(|state| state.refreshes.len()), 1, "the cancelled refresh was completed, not repeated");
    let rotated = p.stored_refresh().await;
    assert_eq!(rotated, p.issued_refresh());
    assert_ne!(rotated, signed_in);
    // And the following refresh presents the rotated refresh token.
    p.expire().await;
    chatgpt::access_token(&p.f.state, id, 1).await.unwrap();
    let second = p.stub.with(|state| state.refreshes[1].clone());
    assert_eq!(second["refresh_token"], rotated);
    assert_eq!(p.metadata().await["status"], "connected");
}

#[tokio::test]
async fn discarded_plan_sessions_are_revoked_at_openai() {
    let p = Plan::new().await;
    // Replacing a connection ends the previous renewable session.
    let first = p.connect().await;
    let replaced = p.stored_refresh().await;
    p.connect().await;
    assert_eq!(p.revoked(), std::slice::from_ref(&replaced), "the replaced connection's refresh token is revoked");
    assert_eq!(p.stub.with(|state| state.revocations[0]["client_id"].clone()), CLIENT);
    assert!(chatgpt::access_token(&p.f.state, Uuid::parse_str(first["id"].as_str().unwrap()).unwrap(), 1).await.is_err());

    // A refresh that no longer grants plan usage: the renewed session is ended.
    p.stub.with(|state| state.refresh_scope = Some("email offline_access openid profile resource.invoke".into()));
    p.expire().await;
    let id = Uuid::parse_str(p.row().await.try_get::<String, _>("id").unwrap().as_str()).unwrap();
    let error = chatgpt::access_token(&p.f.state, id, 1).await.unwrap_err();
    assert!(error.2.contains("needs re-connection"), "{}", error.2);
    assert_eq!(p.revoked().last(), Some(&p.issued_refresh()), "the still-valid renewed session is revoked");
    p.stub.with(|state| state.refresh_scope = None);

    // A renewed identity of another account: the session is ended.
    let connection = p.connect().await;
    let id = Uuid::parse_str(connection["id"].as_str().unwrap()).unwrap();
    p.stub.with(|state| state.subject = "user-sub-intruder".into());
    p.expire().await;
    assert!(chatgpt::access_token(&p.f.state, id, 1).await.unwrap_err().2.contains("needs re-connection"));
    assert_eq!(p.revoked().last(), Some(&p.issued_refresh()));
    assert_eq!(p.metadata().await["status"], "needs_reconnect");
    p.stub.with(|state| state.subject = SUBJECT.into());

    // A refresh that races a replacement: its new tokens are revoked, never handed out.
    let connection = p.connect().await;
    let id = Uuid::parse_str(connection["id"].as_str().unwrap()).unwrap();
    p.stub.with(|state| state.refresh_delay_ms = 300);
    p.expire().await;
    let before = p.stub.with(|state| state.refreshes.len());
    let racing = tokio::spawn({
        let state = p.f.state.clone();
        async move { chatgpt::access_token(&state, id, 1).await }
    });
    p.refreshes_reach(before + 1).await;
    sqlx::query("UPDATE integrations SET revoked_at=$2,version=version+1,secret_ciphertext='' WHERE id=$1")
        .bind(db::id(id))
        .bind(db::ts(db::now()))
        .execute(&p.f.state.db.writer)
        .await
        .unwrap();
    let error = racing.await.unwrap().unwrap_err();
    assert!(error.2.contains("disconnected or replaced"), "{}", error.2);
    assert_eq!(p.revoked().last(), Some(&p.issued_refresh()), "the just-obtained refresh token is revoked");
    p.stub.with(|state| state.refresh_delay_ms = 150);

    // A sign-in that returns incomplete credentials keeps nothing and ends the session.
    p.stub.with(|state| state.omit_id_token = true);
    let (_, callback) = p.approved(&p.admin).await;
    let (status, body) = p.complete(&p.admin, &callback).await;
    assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::BAD_GATEWAY, Some("chatgpt_unavailable")), "{body}");
    assert_eq!(p.revoked().last(), Some(&p.issued_refresh()));
    assert_eq!(p.f.count("SELECT count(*) FROM integrations WHERE kind='chatgpt' AND revoked_at IS NULL").await, 0);
}

#[tokio::test]
async fn re_connection_signs_in_with_the_live_connections_registration() {
    let p = Plan::new().await;
    p.connect().await;
    // "Use a different ChatGPT account": another account registers and declines plan
    // usage. Its registration is now the newest one.
    let (status, started) = p.start(&p.admin, json!({"new_account":true})).await;
    assert_eq!(status, StatusCode::OK, "{started}");
    let params = p.stub.approve(started["authorize_url"].as_str().unwrap());
    assert_eq!(params["client_id"], "dynamic_agent_client");
    p.stub.with(|state| {
        state.subject = "user-sub-0002".into();
        state.email = "other@example.com".into();
        state.scope = "email offline_access openid profile resource.invoke".into();
    });
    let callback = format!("{}?code=code-1&state={}&client_id=oaiapp_other_client", chatgpt::REDIRECT_URI, url_escape(&params["state"]));
    let (status, body) = p.complete(&p.admin, &callback).await;
    assert_eq!((status, body["error"]["code"].as_str()), (StatusCode::BAD_REQUEST, Some("chatgpt_plan_not_allowed")), "{body}");
    p.stub.with(|state| {
        state.subject = SUBJECT.into();
        state.email = EMAIL.into();
        state.scope = FULL_SCOPE.into();
    });
    assert_eq!(p.f.count("SELECT count(*) FROM chatgpt_registrations WHERE client_id='oaiapp_other_client' AND plan_declined").await, 1);

    // Signing in again (connected, or after it needs re-connection) uses the live
    // connection's registration and account.
    for status in ["connected", "needs_reconnect"] {
        sqlx::query("UPDATE integrations SET metadata=json_set(metadata,'$.status',$1) WHERE kind='chatgpt' AND revoked_at IS NULL")
            .bind(status)
            .execute(&p.f.state.db.writer)
            .await
            .unwrap();
        let (params, _) = p.approved(&p.admin).await;
        assert_eq!((params["client_id"].as_str(), params.get("login_hint").map(String::as_str)), (CLIENT, Some(EMAIL)), "{status}");
        assert!(!params.contains_key("prompt"), "{status}: the live registration did not decline");
    }
    let reconnected = p.connect().await;
    assert_eq!((&reconnected["metadata"]["client_id"], &reconnected["metadata"]["status"]), (&json!(CLIENT), &json!("connected")));
}

#[tokio::test]
async fn the_catalog_always_lists_the_plan_and_says_why_it_cannot_be_used() {
    let p = Plan::new().await;
    let plan = |catalog: &Value| catalog["providers"].as_array().unwrap().iter().find(|entry| entry["id"] == "chatgpt").cloned().unwrap();
    let (_, _, catalog) = p.f.call("GET", "/api/v3/models", Auth::Browser(&p.admin), None).await;
    assert_eq!(
        plan(&catalog),
        json!({"id":"chatgpt","name":"ChatGPT plan","configured":false,"models":[],
            "notice":"Not connected: an admin can use Continue with ChatGPT in Admin → Connections."})
    );
    assert_eq!(catalog["default_provider"], "openai");

    // A session pinned to the plan explains how to connect it.
    let (_, _, bot) = p.f.call("POST", "/api/v3/bots", Auth::Browser(&p.admin), Some(json!({"name":"Planner","color":"#336699"}))).await;
    let sessions = format!("/api/v3/bots/{}/sessions", bot["id"].as_str().unwrap());
    let (status, _, session) = p.f.call("POST", &sessions, Auth::Browser(&p.admin), Some(json!({"provider":"chatgpt","model":"gpt-6-luna"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    let messages = format!("{sessions}/{}/messages", session["id"].as_str().unwrap());
    let (status, _, body) = p.f.call("POST", &messages, Auth::Browser(&p.admin), Some(json!({"message":"hello"}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["message"], "The ChatGPT plan isn't connected; an admin can connect it in Admin → Connections");

    // A connected plan that offers no models cannot be chosen either.
    p.stub.with(|state| state.no_models = true);
    let connection = p.connect().await;
    assert_eq!(connection["metadata"]["models"], json!([]));
    let (_, _, catalog) = p.f.call("GET", "/api/v3/models", Auth::Browser(&p.admin), None).await;
    assert_eq!(
        plan(&catalog),
        json!({"id":"chatgpt","name":"ChatGPT plan","configured":false,"models":[],"notice":"Your ChatGPT plan offers no models to this app."})
    );
    assert_eq!(catalog["default_provider"], "openai");

    // Waiting for re-connection.
    sqlx::query("UPDATE integrations SET metadata=json_set(metadata,'$.status','needs_reconnect') WHERE kind='chatgpt' AND revoked_at IS NULL")
        .execute(&p.f.state.db.writer)
        .await
        .unwrap();
    let (_, _, catalog) = p.f.call("GET", "/api/v3/models", Auth::Browser(&p.admin), None).await;
    let entry = plan(&catalog);
    assert_eq!(entry["configured"], false);
    assert!(entry["notice"].as_str().unwrap().contains("needs re-connection"), "{entry}");
}
