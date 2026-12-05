//! Identity, sign-in and restart on SQLite (ported from the Postgres
//! `project_identity_tests`, `project_schema_tests` and `migration_tests`): browser CSRF and
//! Origin, explicit bearers, key revocation, the last-admin race, member management only by
//! current browser admins, device approval pinned to the approver's authority, invitations
//! settled at admission, and a restart on the same `DATA_DIR`.
use crate::{
    auth_tests::{Auth, Browser, Fixture},
    collaboration::{self, Command},
    db::{self, RowExt},
    exec_tests::principal_of,
    integrations, store,
};
use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const GENERAL: Uuid = Uuid::from_u128(1);

async fn raw(f: &Fixture, method: &str, path: &str, headers: &[(&str, &str)], body: Option<Value>) -> StatusCode {
    let mut request = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let body = match body {
        Some(body) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    f.app.clone().oneshot(request.body(body).unwrap()).await.unwrap().status()
}
/// Signs `email` in; returns the browser and the user id.
async fn signed_in(f: &Fixture, email: &str) -> (Browser, String) {
    let (status, body, browser) = f.sign_in(email).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (browser.unwrap(), body["user"]["id"].as_str().unwrap().to_owned())
}
async fn ok(f: &Fixture, method: &str, path: &str, auth: Auth<'_>, body: Option<Value>) -> Value {
    let (status, _, body) = f.call(method, path, auth, body).await;
    assert_eq!(status, StatusCode::OK, "{method} {path}: {body}");
    body
}
async fn status(f: &Fixture, method: &str, path: &str, auth: Auth<'_>, body: Option<Value>) -> StatusCode {
    f.call(method, path, auth, body).await.0
}

#[tokio::test]
async fn browser_writes_need_csrf_and_origin_and_an_explicit_bearer_never_falls_back_to_the_cookie() {
    let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
    let admin = f.admin().await;
    let cookie = format!("starkbot_session={}", admin.token);
    let key_body = json!({"name":"revocable","scope":"read"});
    assert_eq!(raw(&f, "POST", "/api/v3/keys", &[("cookie", &cookie)], Some(key_body.clone())).await, StatusCode::FORBIDDEN, "no CSRF token");
    let foreign = [("cookie", cookie.as_str()), ("x-csrf-token", admin.csrf.as_str()), ("origin", "https://attacker.example")];
    assert_eq!(raw(&f, "POST", "/api/v3/keys", &foreign, Some(key_body.clone())).await, StatusCode::FORBIDDEN, "foreign Origin");
    for bearer in ["Bearer sbe_invalid", "Basic YWRtaW4="] {
        let headers = [("cookie", cookie.as_str()), ("authorization", bearer)];
        assert_eq!(raw(&f, "GET", "/api/v3/me", &headers, None).await, StatusCode::UNAUTHORIZED, "an invalid explicit credential wins over the cookie");
    }
    let created = ok(&f, "POST", "/api/v3/keys", Auth::Browser(&admin), Some(key_body)).await;
    let key = created["key"].as_str().unwrap().to_owned();
    assert_eq!(status(&f, "GET", "/api/v3/channels", Auth::Key(&key), None).await, StatusCode::OK);
    let listed = ok(&f, "GET", "/api/v3/keys", Auth::Browser(&admin), None).await;
    assert_eq!(listed[0]["id"], created["id"]);
    assert!(!listed.to_string().contains(&key), "the key list never returns key material");
    // Only the owner (or an admin) revokes, only from a browser.
    let (member, _) = signed_in(&f, "member@example.com").await;
    let path = format!("/api/v3/keys/{}", created["id"].as_str().unwrap());
    assert_eq!(status(&f, "DELETE", &path, Auth::Browser(&member), None).await, StatusCode::NOT_FOUND);
    assert_eq!(status(&f, "DELETE", &path, Auth::Key(&key), None).await, StatusCode::FORBIDDEN);
    assert_eq!(status(&f, "GET", "/api/v3/channels", Auth::Key(&key), None).await, StatusCode::OK);
    ok(&f, "DELETE", &path, Auth::Browser(&admin), None).await;
    assert_eq!(status(&f, "GET", "/api/v3/channels", Auth::Key(&key), None).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn simultaneous_admin_departures_keep_one_enabled_admin() {
    let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
    let admin = f.admin().await;
    let (b, b_id) = signed_in(&f, "b@example.com").await;
    let (c, c_id) = signed_in(&f, "c@example.com").await;
    for id in [&b_id, &c_id] {
        ok(&f, "PATCH", &format!("/api/v3/members/{id}"), Auth::Browser(&admin), Some(json!({"role":"admin"}))).await;
    }
    // The listed admin no longer counts (as if delisted and demoted): B and C are the only
    // enabled admins, and both leave at once.
    sqlx::query("UPDATE users SET role='member',version=version+1 WHERE email='admin@example.com'")
        .execute(&f.state.db.writer)
        .await
        .unwrap();
    let (b_path, c_path) = (format!("/api/v3/members/{b_id}"), format!("/api/v3/members/{c_id}"));
    let (first, second) = tokio::join!(
        f.call("PATCH", &b_path, Auth::Browser(&b), Some(json!({"disabled":true}))),
        f.call("PATCH", &c_path, Auth::Browser(&c), Some(json!({"role":"member"}))),
    );
    let mut statuses = [first.0, second.0];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT], "{} {}", first.2, second.2);
    assert_eq!(f.count("SELECT count(*) FROM users WHERE role='admin' AND disabled_at IS NULL").await, 1);
}

#[tokio::test]
async fn members_are_managed_only_by_current_browser_admins() {
    let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
    let admin = f.admin().await;
    let (b, b_id) = signed_in(&f, "b@example.com").await;
    let member_path = format!("/api/v3/members/{b_id}");
    let admin_key = ok(&f, "POST", "/api/v3/keys", Auth::Browser(&admin), Some(json!({"name":"ops","scope":"admin"}))).await["key"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(status(&f, "PATCH", &member_path, Auth::Key(&admin_key), Some(json!({"role":"admin"}))).await, StatusCode::FORBIDDEN, "keys never manage members");
    assert_eq!(status(&f, "POST", "/api/v3/keys", Auth::Key(&admin_key), Some(json!({"name":"x","scope":"admin"}))).await, StatusCode::FORBIDDEN, "keys never mint keys");
    assert_eq!(status(&f, "PATCH", &member_path, Auth::Browser(&admin), Some(json!({"role":"owner"}))).await, StatusCode::BAD_REQUEST, "admin/member/viewer only");
    ok(&f, "PATCH", &member_path, Auth::Browser(&admin), Some(json!({"role":"admin"}))).await;
    ok(&f, "POST", "/api/v3/invitations", Auth::Browser(&b), Some(json!({"email":"guest@other.example","role":"viewer"}))).await;
    // A second invitation for the same email replaces the outstanding one.
    ok(&f, "POST", "/api/v3/invitations", Auth::Browser(&b), Some(json!({"email":"guest@other.example","role":"member"}))).await;
    assert_eq!(f.count("SELECT count(*) FROM invitations WHERE accepted_at IS NULL AND revoked_at IS NULL").await, 1);
    // Authority resolved while B was an admin (an in-flight request) dies with the demotion.
    let in_flight = principal_of(&f, &b).await;
    ok(&f, "PATCH", &member_path, Auth::Browser(&admin), Some(json!({"role":"member"}))).await;
    let command = Command { id: Uuid::new_v4(), operation: "channel.create".into(), resource_id: db::INSTANCE, payload: json!({"name":"stale"}) };
    let refused = collaboration::execute(&f.state, &in_flight, command).await.unwrap_err();
    assert!(matches!(refused.0, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN), "{:?}", refused.0);
    assert_eq!(f.count("SELECT count(*) FROM channels WHERE name='stale'").await, 0);
    assert_eq!(status(&f, "POST", "/api/v3/invitations", Auth::Browser(&b), Some(json!({"email":"late@other.example","role":"viewer"}))).await, StatusCode::FORBIDDEN);
    assert_eq!(status(&f, "GET", "/api/v3/invitations", Auth::Browser(&b), None).await, StatusCode::FORBIDDEN);
    assert_eq!(status(&f, "GET", "/api/v3/channels", Auth::Browser(&b), None).await, StatusCode::OK, "a demoted admin still reads");
    ok(&f, "PATCH", &member_path, Auth::Browser(&admin), Some(json!({"disabled":true}))).await;
    assert_eq!(status(&f, "GET", "/api/v3/channels", Auth::Browser(&b), None).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn device_approval_is_browser_only_role_capped_and_dies_with_the_approvers_authority() {
    let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
    let admin = f.admin().await;
    let (member, member_id) = signed_in(&f, "member@example.com").await;
    let admin_key = ok(&f, "POST", "/api/v3/keys", Auth::Browser(&admin), Some(json!({"name":"ops","scope":"admin"}))).await["key"]
        .as_str()
        .unwrap()
        .to_owned();
    let device = ok(&f, "POST", "/api/v3/device/start", Auth::None, None).await;
    let approve = |scope: &str| json!({"user_code":device["user_code"],"scope":scope});
    assert_eq!(status(&f, "POST", "/api/v3/device/approve", Auth::Key(&admin_key), Some(approve("read"))).await, StatusCode::FORBIDDEN, "keys never approve devices");
    assert_eq!(status(&f, "POST", "/api/v3/device/approve", Auth::Browser(&member), Some(approve("admin"))).await, StatusCode::FORBIDDEN, "scope capped by role");
    ok(&f, "POST", "/api/v3/device/approve", Auth::Browser(&member), Some(approve("control"))).await;
    // The approver is downgraded before the device polls: no key is issued.
    ok(&f, "PATCH", &format!("/api/v3/members/{member_id}"), Auth::Browser(&admin), Some(json!({"role":"viewer"}))).await;
    let poll = json!({"device_code":device["device_code"]});
    assert_eq!(status(&f, "POST", "/api/v3/device/poll", Auth::None, Some(poll)).await, StatusCode::FORBIDDEN);
    let member_keys = format!("SELECT count(*) FROM api_keys WHERE user_id='{member_id}'");
    assert_eq!(f.count(&member_keys).await, 0);
    // As a viewer they approve read access only.
    let device = ok(&f, "POST", "/api/v3/device/start", Auth::None, None).await;
    let approve = |scope: &str| json!({"user_code":device["user_code"],"scope":scope});
    assert_eq!(status(&f, "POST", "/api/v3/device/approve", Auth::Browser(&member), Some(approve("control"))).await, StatusCode::FORBIDDEN);
    ok(&f, "POST", "/api/v3/device/approve", Auth::Browser(&member), Some(approve("read"))).await;
    let approved = ok(&f, "POST", "/api/v3/device/poll", Auth::None, Some(json!({"device_code":device["device_code"]}))).await;
    assert_eq!((&approved["status"], &approved["scope"]), (&json!("approved"), &json!("read")));
    let key = approved["key"].as_str().unwrap();
    assert_eq!(status(&f, "GET", "/api/v3/channels", Auth::Key(key), None).await, StatusCode::OK);
    let command = json!({"id":Uuid::new_v4(),"operation":"chat.send","resource_id":GENERAL,"payload":{"body":"x"}});
    assert_eq!(status(&f, "POST", "/api/v3/commands", Auth::Key(key), Some(command)).await, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn an_invitation_settled_at_admission_cannot_restore_a_user_disabled_later() {
    let f = Fixture::new(&[("ADMIN_EMAILS", "admin@example.com,root@example.com")]).await;
    let admin = f.admin().await;
    // Invited before their first sign-in; they are admitted as a listed admin instead.
    ok(&f, "POST", "/api/v3/invitations", Auth::Browser(&admin), Some(json!({"email":"root@example.com","role":"member"}))).await;
    let (status_code, body, _) = f.sign_in("root@example.com").await;
    assert_eq!((status_code, &body["user"]["role"]), (StatusCode::OK, &json!("admin")), "{body}");
    assert_eq!(f.count("SELECT count(*) FROM invitations WHERE accepted_at IS NULL AND revoked_at IS NULL").await, 0, "admission settles every outstanding invitation");
    // Restarted without root listed; an admin disables them; the old invitation is dead.
    let f = f.restart(&[]).await;
    let admin = f.admin().await;
    let root: String = sqlx::query_scalar("SELECT id FROM users WHERE email='root@example.com'").fetch_one(&f.state.db.reader).await.unwrap();
    ok(&f, "PATCH", &format!("/api/v3/members/{root}"), Auth::Browser(&admin), Some(json!({"disabled":true}))).await;
    let (status_code, body, browser) = f.sign_in("root@example.com").await;
    assert_eq!(status_code, StatusCode::FORBIDDEN, "{body}");
    assert!(browser.is_none());
}

#[tokio::test]
async fn restarting_on_the_same_data_dir_keeps_data_credentials_and_keys() {
    let f = Fixture::new(&[]).await;
    let admin = f.admin().await;
    let key = ok(&f, "POST", "/api/v3/keys", Auth::Browser(&admin), Some(json!({"name":"cli","scope":"control"}))).await["key"]
        .as_str()
        .unwrap()
        .to_owned();
    let send = |body: &str| json!({"id":Uuid::new_v4(),"operation":"chat.send","resource_id":GENERAL,"payload":{"body":body}});
    ok(&f, "POST", "/api/v3/commands", Auth::Browser(&admin), Some(send("before restart"))).await;
    // An encrypted provider connection and a session that uses it.
    let (bot, session, provider, now) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4(), db::ts(db::now()));
    let mut tx = f.state.db.write().await.unwrap();
    sqlx::query("INSERT INTO bots(id,name,color,created_at,updated_at) VALUES($1,'b','#000000',$2,$2)").bind(db::id(bot)).bind(&now).execute(&mut *tx).await.unwrap();
    sqlx::query("INSERT INTO integrations(id,kind,name,secret_ciphertext,metadata,created_at) VALUES($1,'openai','OpenAI',$2,'{}',$3)")
        .bind(db::id(provider))
        .bind(integrations::encrypt_secret(&f.state, provider, "openai", "sk-test_survives_restart_1234567890").unwrap())
        .bind(&now)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("INSERT INTO sessions(id,bot_id,provider,model,policy,updated_at,created_at) VALUES($1,$2,'openai','test-model','{}',$3,$3)")
        .bind(db::id(session)).bind(db::id(bot)).bind(&now).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let keys = (f.state.config.encryption_key.clone(), f.state.config.secrets_encryption_key.clone());

    let f = f.restart(&[]).await;
    assert_eq!((f.state.config.encryption_key.clone(), f.state.config.secrets_encryption_key.clone()), keys, "keys.json is reused");
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1").bind(db::id(session)).fetch_one(&f.state.db.reader).await.unwrap();
    let scoped = integrations::state_for_session(&f.state, &store::session(&row).unwrap()).await.unwrap();
    assert_eq!(scoped.config.openai_key.as_deref(), Some("sk-test_survives_restart_1234567890"), "stored secrets still decrypt");
    assert_eq!(ok(&f, "GET", "/api/v3/me", Auth::Browser(&admin), None).await["user"]["role"], "admin", "the browser session survives");
    assert_eq!(ok(&f, "GET", "/api/v3/me", Auth::Key(&key), None).await["credential"]["scope"], "control", "the API key survives");
    let channel = ok(&f, "GET", &format!("/api/v3/channels/{GENERAL}"), Auth::Browser(&admin), None).await;
    assert_eq!(channel["messages"][0]["body"], "before restart");
    assert_eq!(f.count("SELECT count(*) FROM _sqlx_migrations").await, crate::db::MIGRATOR.iter().count() as i64, "nothing is re-applied");
    assert_eq!(f.count("SELECT count(*) FROM channels WHERE is_default").await, 1, "the seed is not repeated");
    assert_eq!(f.count("SELECT count(*) FROM scheduler_lease").await, 1);
    // Sign-in works against futureauth's existing tables; the user is the same.
    let again = f.admin().await;
    assert_eq!(f.count("SELECT count(*) FROM users").await, 1);
    let sent = ok(&f, "POST", "/api/v3/commands", Auth::Browser(&again), Some(send("after restart"))).await;
    assert_eq!(sent["message"]["position"], "2", "channel positions continue");
    let users = sqlx::query("SELECT id FROM users").fetch_one(&f.state.db.reader).await.unwrap();
    assert_eq!(users.uuid("id").unwrap().to_string(), sent["actor_id"].as_str().unwrap());
}
