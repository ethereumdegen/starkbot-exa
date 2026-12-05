//! Realtime on SQLite (ported from the Postgres/Redis `realtime_tests`): a rolled-back
//! event leaves no position gap or outbox row; socket admission (exact Origin, credentials
//! only in headers), key revocation and viewer commands close the socket; a command
//! acknowledgement lost on the wire is recovered from its receipt, also after reconnecting.
use crate::{
    auth_tests::{Auth, Browser, Fixture, PUBLIC_URL},
    db, outbox, realtime,
};
use axum::http::StatusCode;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};
use uuid::Uuid;

const GENERAL: Uuid = Uuid::from_u128(1);
type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn serve(f: &Fixture) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = f.app.clone();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("ws://{address}/api/v3/realtime")
}
async fn open(url: &str, headers: &[(&'static str, String)]) -> Result<Socket, tungstenite::Error> {
    let mut request = url.into_client_request().unwrap();
    for (name, value) in headers {
        request.headers_mut().insert(*name, value.parse().unwrap());
    }
    tokio_tungstenite::connect_async(request).await.map(|(socket, _)| socket)
}
fn refused_with(result: Result<Socket, tungstenite::Error>) -> StatusCode {
    match result {
        Err(tungstenite::Error::Http(response)) => response.status(),
        other => panic!("expected an HTTP refusal, got {:?}", other.map(|_| "a socket")),
    }
}
async fn browser_socket(url: &str, browser: &Browser) -> Socket {
    let mut socket = open(url, &[("cookie", format!("starkbot_session={}", browser.token)), ("origin", PUBLIC_URL.into())]).await.unwrap();
    next(&mut socket, "hello").await;
    socket
}
/// The next text frame of `kind` within 5 s (other frames are skipped).
async fn next(socket: &mut Socket, kind: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match socket.next().await {
                Some(Ok(tungstenite::Message::Text(text))) => {
                    let frame: Value = serde_json::from_str(&text).unwrap();
                    if frame["type"] == kind {
                        return frame;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("socket ended waiting for {kind}: {other:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {kind} frame within the deadline"))
}
/// The close code the server ends the socket with, within 5 s.
async fn close_code(socket: &mut Socket) -> Option<u16> {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match socket.next().await {
                Some(Ok(tungstenite::Message::Close(frame))) => return frame.map(|f| u16::from(f.code)),
                Some(Ok(_)) => {}
                _ => return None,
            }
        }
    })
    .await
    .expect("socket closed within the deadline")
}
async fn send(socket: &mut Socket, frame: Value) {
    socket.send(tungstenite::Message::Text(frame.to_string().into())).await.unwrap();
}

#[tokio::test]
async fn a_rolled_back_event_leaves_no_position_gap_and_no_outbox_row() {
    let f = Fixture::new(&[]).await;
    let mut tx = f.state.db.write().await.unwrap();
    let first = outbox::emit(&mut tx, "channel", GENERAL, "test.first", json!({})).await.unwrap();
    tx.commit().await.unwrap();
    let mut tx = f.state.db.write().await.unwrap();
    let abandoned = outbox::emit(&mut tx, "channel", GENERAL, "test.rolled_back", json!({})).await.unwrap();
    tx.rollback().await.unwrap();
    let mut tx = f.state.db.write().await.unwrap();
    let committed = outbox::emit(&mut tx, "channel", GENERAL, "test.third", json!({})).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!((&first["position"], &abandoned["position"], &committed["position"]), (&json!("1"), &json!("2"), &json!("2")));
    let mut tx = f.state.db.read().await.unwrap();
    let replay = realtime::read_events(&mut tx, "channel", GENERAL, 0, 16).await.unwrap();
    tx.commit().await.unwrap();
    assert!(!replay.resync_required);
    assert_eq!(replay.head, 2);
    let kinds: Vec<&str> = replay.events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["test.first", "test.third"]);
    let outbox = format!("SELECT count(*) FROM realtime_outbox WHERE event_id='{}'", abandoned["id"].as_str().unwrap());
    assert_eq!(f.count(&outbox).await, 0);
    assert_eq!(f.count("SELECT count(*) FROM realtime_outbox o LEFT JOIN realtime_events e ON e.id=o.event_id WHERE e.id IS NULL").await, 0);
    assert_eq!(f.count("SELECT count(*) FROM realtime_outbox").await, 2);
}

#[tokio::test]
async fn sockets_need_the_exact_origin_and_a_header_credential_and_close_when_the_key_is_revoked() {
    let f = Fixture::new(&[]).await;
    let admin = f.admin().await;
    let url = serve(&f).await;
    let cookie = format!("starkbot_session={}", admin.token);
    assert_eq!(refused_with(open(&url, &[("cookie", cookie.clone())]).await), StatusCode::FORBIDDEN, "a browser socket without Origin");
    assert_eq!(refused_with(open(&url, &[("cookie", cookie), ("origin", "https://attacker.example".into())]).await), StatusCode::FORBIDDEN);
    let (status, _, created) = f.call("POST", "/api/v3/keys", Auth::Browser(&admin), Some(json!({"name":"cli","scope":"read"}))).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let key = created["key"].as_str().unwrap();
    assert_eq!(refused_with(open(&format!("{url}?key={key}"), &[]).await), StatusCode::UNAUTHORIZED, "credentials in URLs are never accepted");
    assert_eq!(
        refused_with(open(&url, &[("authorization", format!("Bearer {key}")), ("origin", "https://attacker.example".into())]).await),
        StatusCode::FORBIDDEN,
        "a supplied Origin must match even for keys"
    );
    // A native client: bearer header, no Origin.
    let mut socket = open(&url, &[("authorization", format!("Bearer {key}"))]).await.unwrap();
    next(&mut socket, "hello").await;
    send(&mut socket, json!({"type":"subscribe","stream":"instance","resource_id":db::INSTANCE,"after":"0"})).await;
    assert_eq!(next(&mut socket, "subscribed").await["stream"], "instance");
    send(&mut socket, json!({"type":"subscribe","stream":"channel","resource_id":Uuid::new_v4(),"after":"0"})).await;
    assert_eq!(next(&mut socket, "error").await["error"]["code"], "not_found");
    let (status, _, _) = f.call("DELETE", &format!("/api/v3/keys/{}", created["id"].as_str().unwrap()), Auth::Browser(&admin), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(close_code(&mut socket).await, Some(1008), "a revoked key's socket closes without another client frame");
}

#[tokio::test]
async fn a_lost_socket_acknowledgement_is_recovered_from_the_receipt_after_reconnecting() {
    let f = Fixture::new(&[]).await;
    let admin = f.admin().await;
    let command = |operation: &str, resource: Uuid, payload: Value| json!({"id":Uuid::new_v4(),"operation":operation,"resource_id":resource,"payload":payload});
    let (_, _, created) = f.call("POST", "/api/v3/commands", Auth::Browser(&admin), Some(command("board.create", db::INSTANCE, json!({"name":"Large note"})))).await;
    let board: Uuid = created["board"]["id"].as_str().unwrap().parse().unwrap();
    let body = "é".repeat(45_000);
    let (status, _, created) = f
        .call("POST", "/api/v3/commands", Auth::Browser(&admin), Some(command("note.create", board, json!({"title":"Large unicode note","body":body}))))
        .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let note = created["note"]["id"].clone();
    let url = serve(&f).await;
    let mut socket = browser_socket(&url, &admin).await;
    let frame = json!({"type":"command","id":Uuid::new_v4(),"operation":"note.move","resource_id":board,
        "payload":{"note_id":note,"expected_placement_version":1,"x":120,"y":240}});
    send(&mut socket, frame.clone()).await;
    let first = next(&mut socket, "ack").await;
    assert_eq!((&first["id"], &first["result"]["note"]["placement_version"]), (&frame["id"], &json!(2)));
    send(&mut socket, frame.clone()).await;
    assert_eq!(next(&mut socket, "ack").await, first, "an identical retry returns the stored result");
    socket.close(None).await.unwrap();
    let mut socket = browser_socket(&url, &admin).await;
    send(&mut socket, frame).await;
    assert_eq!(next(&mut socket, "ack").await, first, "a reconnect recovers the receipt instead of moving again");
    let stored: (String, f64, f64, i64) = sqlx::query_as("SELECT body,x,y,placement_version FROM notes WHERE id=$1")
        .bind(note.as_str().unwrap())
        .fetch_one(&f.state.db.reader)
        .await
        .unwrap();
    assert_eq!(stored, (body, 120.0, 240.0, 2));
    assert_eq!(f.count("SELECT count(*) FROM realtime_events WHERE kind='board.note_moved'").await, 1, "one durable move event");
}

#[tokio::test]
async fn a_viewer_socket_reads_events_but_a_write_command_closes_it() {
    let f = Fixture::new(&[]).await;
    let admin = f.admin().await;
    let (status, _, _) = f.call("POST", "/api/v3/invitations", Auth::Browser(&admin), Some(json!({"email":"viewer@example.org","role":"viewer"}))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body, viewer) = f.sign_in("viewer@example.org").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let url = serve(&f).await;
    let mut socket = browser_socket(&url, &viewer.unwrap()).await;
    send(&mut socket, json!({"type":"subscribe","stream":"channel","resource_id":GENERAL,"after":"0"})).await;
    next(&mut socket, "subscribed").await;
    let send_command = json!({"id":Uuid::new_v4(),"operation":"chat.send","resource_id":GENERAL,"payload":{"body":"from the admin"}});
    let (status, _, _) = f.call("POST", "/api/v3/commands", Auth::Browser(&admin), Some(send_command)).await;
    assert_eq!(status, StatusCode::OK);
    let event = next(&mut socket, "event").await;
    assert_eq!(event["event"]["data"]["message"]["body"], "from the admin");
    let id = Uuid::new_v4();
    send(&mut socket, json!({"type":"command","id":id,"operation":"chat.send","resource_id":GENERAL,"payload":{"body":"denied"}})).await;
    let error = next(&mut socket, "error").await;
    assert_eq!((&error["id"], &error["error"]["code"]), (&json!(id), &json!("forbidden")));
    assert_eq!(close_code(&mut socket).await, Some(1008));
    assert_eq!(f.count("SELECT count(*) FROM chat_messages").await, 1);
}
