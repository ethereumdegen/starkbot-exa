//! What the web client relies on: snapshot `x-stream-cursor` headers (it subscribes from
//! them instead of replaying a stream's history) and the distinct `csrf_mismatch` refusal
//! (it refetches the token and retries once).
use crate::{
    auth_tests::{Auth, Browser, Fixture},
    db, stream_cursor,
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

async fn head(f: &Fixture, stream: &str, resource: Uuid) -> i64 {
    let mut c = f.state.db.reader.acquire().await.unwrap();
    crate::outbox::head(&mut c, stream, resource).await.unwrap()
}
async fn cursor(f: &Fixture, browser: &Browser, path: &str) -> Option<i64> {
    let (status, headers, body) = f.call("GET", path, Auth::Browser(browser), None).await;
    assert_eq!(status, StatusCode::OK, "{path}: {body}");
    headers.get(stream_cursor::HEADER).map(|value| value.to_str().unwrap().parse().unwrap())
}
async fn command(f: &Fixture, browser: &Browser, operation: &str, resource: Uuid, payload: Value) -> Value {
    let (status, _, body) = f
        .call("POST", "/api/v3/commands", Auth::Browser(browser), Some(json!({"id":Uuid::new_v4(),"operation":operation,"resource_id":resource,"payload":payload})))
        .await;
    assert_eq!(status, StatusCode::OK, "{operation}: {body}");
    body
}

#[tokio::test]
async fn snapshots_carry_the_head_of_the_stream_they_subscribe_to() {
    let f = Fixture::new(&[]).await;
    let admin = f.admin().await;
    let (status, _, bot) = f.call("POST", "/api/v3/bots", Auth::Browser(&admin), Some(json!({"name":"Bot","color":"#7c9cff"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{bot}");
    let bot: Uuid = bot["id"].as_str().unwrap().parse().unwrap();
    command(&f, &admin, "board.create", db::INSTANCE, json!({"name":"Tasks"})).await;
    command(&f, &admin, "chat.send", Uuid::from_u128(1), json!({"body":"hello"})).await;
    let instance = head(&f, "instance", db::INSTANCE).await;
    assert!(instance >= 3, "bot, board and chat activity advanced the instance stream");
    for path in ["/api/v3/bots", "/api/v3/channels?limit=100", "/api/v3/boards?limit=100", "/api/v3/members", "/api/v3/integrations"] {
        assert_eq!(cursor(&f, &admin, path).await, Some(instance), "{path}");
    }
    let (status, _, session) = f
        .call("POST", &format!("/api/v3/bots/{bot}/sessions"), Auth::Browser(&admin), Some(json!({"provider":"openai","model":"test-model"})))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    let session: Uuid = session["id"].as_str().unwrap().parse().unwrap();
    // Put events on the bot and session streams so the cursors are not just 0.
    let (status, _, body) = f
        .call("PATCH", &format!("/api/v3/bots/{bot}/sessions/{session}"), Auth::Browser(&admin), Some(json!({"title":"Renamed"})))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (bot_head, session_head) = (head(&f, "bot", bot).await, head(&f, "session", session).await);
    for path in [format!("/api/v3/bots/{bot}/sessions?limit=100"), format!("/api/v3/bots/{bot}/sessions/read-state?limit=100"), format!("/api/v3/bots/{bot}/workspace")] {
        assert_eq!(cursor(&f, &admin, &path).await, Some(bot_head), "{path}");
    }
    let base = format!("/api/v3/bots/{bot}/sessions/{session}");
    for suffix in ["", "/runs?limit=100", "/messages?tail=true&limit=100", "/inputs", "/todo", "/plans", "/unresolved"] {
        assert_eq!(cursor(&f, &admin, &format!("{base}{suffix}")).await, Some(session_head), "{suffix}");
    }
    // A refused snapshot reveals no position.
    let (status, headers, _) = f.call("GET", &format!("/api/v3/bots/{bot}/sessions/{}", Uuid::new_v4()), Auth::Browser(&admin), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(headers.get(stream_cursor::HEADER).is_none());
    let (status, headers, _) = f.call("GET", "/api/v3/bots", Auth::None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(headers.get(stream_cursor::HEADER).is_none());
}

#[tokio::test]
async fn a_stale_csrf_token_is_refused_as_csrf_mismatch_not_forbidden() {
    let f = Fixture::new(&[]).await;
    let admin = f.admin().await;
    let stale = Browser { token: admin.token.clone(), csrf: "a-token-from-another-session".into() };
    let (status, _, body) = f.call("POST", "/api/v3/auth/sign-out", Auth::Browser(&stale), Some(json!({}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "csrf_mismatch", "{body}");
    // The token from /me is the cure, and a real authority refusal stays `forbidden`.
    let (_, _, me) = f.call("GET", "/api/v3/me", Auth::Browser(&stale), None).await;
    assert_eq!(me["csrf_token"], admin.csrf.as_str());
    let (status, _, body) = f.call("POST", "/api/v3/invitations", Auth::Browser(&admin), Some(json!({"email":"member@example.com","role":"member"}))).await;
    assert!(status.is_success(), "{body}");
    let (status, body, member) = f.sign_in("member@example.com").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let member = member.unwrap();
    let (status, _, body) = f.call("POST", "/api/v3/invitations", Auth::Browser(&member), Some(json!({"email":"x@example.com","role":"member"}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["code"], "forbidden", "{body}");
}
