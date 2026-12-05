//! Chat and task boards on SQLite (ported from the Postgres `collaboration_tests`): lost
//! acknowledgements, private read cursors, concurrent compare-and-set on notes, typed links,
//! directories, rollback of a command with its events, role and key-scope limits, sessions
//! linked to a task, and run funding that stays pinned when connections change.
use crate::{
    auth_tests::{Auth, Browser, Fixture},
    db, integrations,
    exec_tests::Exec,
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use starkbot_core::Policy;
use uuid::Uuid;

const GENERAL: Uuid = Uuid::from_u128(1);

async fn command(f: &Fixture, auth: Auth<'_>, id: Uuid, operation: &str, resource: Uuid, payload: Value) -> (StatusCode, Value) {
    let (status, _, body) = f
        .call("POST", "/api/v3/commands", auth, Some(json!({"id":id,"operation":operation,"resource_id":resource,"payload":payload})))
        .await;
    (status, body)
}
async fn ok(f: &Fixture, browser: &Browser, operation: &str, resource: Uuid, payload: Value) -> Value {
    let (status, body) = command(f, Auth::Browser(browser), Uuid::new_v4(), operation, resource, payload).await;
    assert_eq!(status, StatusCode::OK, "{operation}: {body}");
    body
}
async fn get(f: &Fixture, browser: &Browser, path: &str) -> Value {
    let (status, _, body) = f.call("GET", path, Auth::Browser(browser), None).await;
    assert_eq!(status, StatusCode::OK, "{path}: {body}");
    body
}
fn id(value: &Value) -> Uuid {
    value.as_str().unwrap_or_else(|| panic!("not an id: {value}")).parse().unwrap()
}
async fn signed_in(f: &Fixture, email: &str) -> Browser {
    let (status, body, browser) = f.sign_in(email).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    browser.unwrap()
}
async fn head(f: &Fixture, stream: &str, resource: Uuid) -> i64 {
    sqlx::query_scalar("SELECT position FROM realtime_heads WHERE stream=$1 AND resource_id=$2")
        .bind(stream)
        .bind(db::id(resource))
        .fetch_one(&f.state.db.reader)
        .await
        .unwrap()
}
fn sorted(mut statuses: [StatusCode; 2]) -> [StatusCode; 2] {
    statuses.sort();
    statuses
}

#[tokio::test]
async fn a_lost_acknowledgement_retry_returns_the_receipt_without_repeating_the_write() {
    let f = Fixture::new(&[]).await;
    let admin = f.admin().await;
    let board = id(&ok(&f, &admin, "board.create", db::INSTANCE, json!({"name":"Durable board"})).await["board"]["id"]);
    let note = id(&ok(&f, &admin, "note.create", board, json!({"title":"Original"})).await["note"]["id"]);
    let command_id = Uuid::new_v4();
    let payload = json!({"note_id":note,"expected_version":1,"title":"Only once"});
    let (status, first) = command(&f, Auth::Browser(&admin), command_id, "note.update", board, payload.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["note"]["version"], 2);
    // The client never saw the acknowledgement and retries with the same id and old version.
    let (status, retry) = command(&f, Auth::Browser(&admin), command_id, "note.update", board, payload).await;
    assert_eq!((status, &retry), (StatusCode::OK, &first));
    let tampered = json!({"note_id":note,"expected_version":1,"title":"Tampered retry"});
    assert_eq!(command(&f, Auth::Browser(&admin), command_id, "note.update", board, tampered).await.0, StatusCode::CONFLICT);
    let stored: (String, i64) = sqlx::query_as("SELECT title,version FROM notes WHERE id=$1").bind(db::id(note)).fetch_one(&f.state.db.reader).await.unwrap();
    assert_eq!(stored, ("Only once".into(), 2));
    assert_eq!(f.count(&format!("SELECT count(*) FROM command_receipts WHERE command_id='{command_id}'")).await, 1);
    assert_eq!(f.count(&format!("SELECT count(*) FROM note_revisions WHERE note_id='{note}' AND version=1")).await, 1, "one revision snapshot");
    assert_eq!(f.count(&format!("SELECT count(*) FROM realtime_events WHERE stream='board' AND resource_id='{board}' AND kind='board.note_updated'")).await, 1);
}

#[tokio::test]
async fn read_cursors_are_private_and_replies_stay_in_their_channel() {
    let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
    let admin = f.admin().await;
    let (alice, bob) = (signed_in(&f, "alice@example.com").await, signed_in(&f, "bob@example.com").await);
    let channel = id(&ok(&f, &admin, "channel.create", db::INSTANCE, json!({"name":"Chat"})).await["channel"]["id"]);
    let message = id(&ok(&f, &alice, "chat.send", channel, json!({"body":"first searchable sentence"})).await["message"]["id"]);
    ok(&f, &alice, "chat.edit", channel, json!({"message_id":message,"expected_version":1,"body":"edited searchable sentence"})).await;
    let reply = ok(&f, &admin, "chat.send", channel, json!({"body":"reply","reply_to":message})).await;
    let position = reply["message"]["position"].as_str().unwrap().to_owned();
    // A reply must be in the replied-to message's channel.
    let other = id(&ok(&f, &admin, "channel.create", db::INSTANCE, json!({"name":"Other"})).await["channel"]["id"]);
    let (status, _) = command(&f, Auth::Browser(&alice), Uuid::new_v4(), "chat.send", other, json!({"body":"cross","reply_to":message})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Concurrent read markers: the furthest wins; neither publishes anything.
    let (channel_head, instance_head) = (head(&f, "channel", channel).await, head(&f, "instance", db::INSTANCE).await);
    let (first, second) = tokio::join!(
        command(&f, Auth::Browser(&bob), Uuid::new_v4(), "chat.read", channel, json!({"position":position})),
        command(&f, Auth::Browser(&bob), Uuid::new_v4(), "chat.read", channel, json!({"position":"0"})),
    );
    for (status, body) in [&first, &second] {
        assert_eq!(*status, StatusCode::OK, "{body}");
        assert_eq!(body["events"], json!([]));
    }
    assert_eq!(head(&f, "channel", channel).await, channel_head, "marking read never advances the channel stream");
    assert_eq!(head(&f, "instance", db::INSTANCE).await, instance_head, "nor shared instance activity");
    assert_eq!(f.count("SELECT count(*) FROM realtime_events WHERE kind LIKE 'chat.read%' OR json_extract(data,'$.read_position') IS NOT NULL").await, 0);
    assert_eq!(get(&f, &bob, &format!("/api/v3/channels/{channel}")).await["channel"]["read_position"], position.as_str());
    assert_eq!(get(&f, &alice, &format!("/api/v3/channels/{channel}")).await["channel"]["read_position"], "0", "cursors are per user");
    let found = get(&f, &alice, "/api/v3/chat/search?q=searchable").await;
    assert_eq!(found[0]["body"], "edited searchable sentence");
    // Deleting the parent keeps its thread: the reply still points at the tombstone.
    ok(&f, &alice, "chat.delete", channel, json!({"message_id":message,"expected_version":2})).await;
    let view = get(&f, &bob, &format!("/api/v3/channels/{channel}")).await;
    let messages = view["messages"].as_array().unwrap();
    assert!(messages.iter().any(|m| m["reply_to"] == json!(message)));
    let tombstone = messages.iter().find(|m| m["id"] == json!(message)).unwrap();
    assert_eq!((&tombstone["body"], tombstone["deleted_at"].is_string()), (&json!(""), true));
    let original: String = sqlx::query_scalar("SELECT body FROM chat_message_revisions WHERE message_id=$1 AND version=1")
        .bind(db::id(message))
        .fetch_one(&f.state.db.reader)
        .await
        .unwrap();
    assert_eq!(original, "first searchable sentence");
}

#[tokio::test]
async fn concurrent_note_edits_and_moves_keep_independent_versions_and_typed_links() {
    let f = Fixture::new(&[]).await;
    let admin = f.admin().await;
    let created = ok(&f, &admin, "board.create", db::INSTANCE, json!({"name":"Canvas and kanban"})).await;
    let board = id(&created["board"]["id"]);
    let columns: Vec<Uuid> = created["columns"].as_array().unwrap().iter().map(|c| id(&c["id"])).collect();
    let note = id(&ok(&f, &admin, "note.create", board, json!({"title":"Shared note","body":"draft"})).await["note"]["id"]);
    let as_admin = |operation: &'static str, payload: Value| command(&f, Auth::Browser(&admin), Uuid::new_v4(), operation, board, payload);
    // A null column is a client error, never a success that keeps the old column.
    let (status, _) = as_admin("note.move", json!({"note_id":note,"expected_placement_version":1,"column_id":null})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (a, b) = tokio::join!(
        as_admin("note.update", json!({"note_id":note,"expected_version":1,"title":"A"})),
        as_admin("note.update", json!({"note_id":note,"expected_version":1,"title":"B"})),
    );
    assert_eq!(sorted([a.0, b.0]), [StatusCode::OK, StatusCode::CONFLICT], "{} {}", a.1, b.1);
    let (a, b) = tokio::join!(
        as_admin("note.move", json!({"note_id":note,"expected_placement_version":1,"x":10,"y":20})),
        as_admin("note.move", json!({"note_id":note,"expected_placement_version":1,"x":30,"y":40})),
    );
    assert_eq!(sorted([a.0, b.0]), [StatusCode::OK, StatusCode::CONFLICT], "{} {}", a.1, b.1);
    // Content and placement commands at once do not overwrite each other.
    let (a, b) = tokio::join!(
        as_admin("note.update", json!({"note_id":note,"expected_version":2,"body":"preserved content"})),
        as_admin("note.move", json!({"note_id":note,"expected_placement_version":2,"x":90,"y":100})),
    );
    assert_eq!((a.0, b.0), (StatusCode::OK, StatusCode::OK), "{} {}", a.1, b.1);
    let doing = id(&ok(&f, &admin, "column.create", board, json!({"name":"Doing"})).await["column"]["id"]);
    let moved = ok(&f, &admin, "note.move", board, json!({"note_id":note,"expected_placement_version":3,"column_id":doing})).await;
    assert_eq!(moved["note"]["column_id"], json!(doing));
    assert_eq!((&moved["note"]["version"], &moved["note"]["body"]), (&json!(3), &json!("preserved content")), "placement never touches content");
    // Links name one concrete, existing target of the right type.
    let chat = id(&ok(&f, &admin, "chat.send", GENERAL, json!({"body":"source for task"})).await["message"]["id"]);
    ok(&f, &admin, "link.create", board, json!({"note_id":note,"chat_message_id":chat})).await;
    for (payload, expected) in [
        (json!({"note_id":note,"session_id":chat}), StatusCode::NOT_FOUND),
        (json!({"note_id":note,"chat_message_id":Uuid::new_v4()}), StatusCode::NOT_FOUND),
        (json!({"note_id":note}), StatusCode::BAD_REQUEST),
    ] {
        assert_eq!(as_admin("link.create", payload).await.0, expected);
    }
    // A note is addressed only through its own board.
    let other = id(&ok(&f, &admin, "board.create", db::INSTANCE, json!({"name":"Other"})).await["board"]["id"]);
    let (status, _) = command(&f, Auth::Browser(&admin), Uuid::new_v4(), "note.update", other, json!({"note_id":note,"expected_version":3,"title":"x"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let detail = get(&f, &admin, &format!("/api/v3/notes/{note}")).await;
    assert_eq!((&detail["note"]["body"], detail["note"]["x"].as_f64()), (&json!("preserved content"), Some(90.0)));
    assert_eq!(detail["links"]["messages"][0]["id"], json!(chat));
    // Deleting a column never discards its tasks.
    ok(&f, &admin, "column.delete", board, json!({"column_id":doing,"expected_version":1,"move_to_column_id":columns[1]})).await;
    assert_eq!(get(&f, &admin, &format!("/api/v3/notes/{note}")).await["note"]["column_id"], json!(columns[1]));
}

#[tokio::test]
async fn directories_page_every_channel_and_board_once_and_names_stay_unique() {
    let f = Fixture::new(&[]).await;
    let admin = f.admin().await;
    // An ordinary channel may reuse the default channel's name, but not another ordinary one.
    let general = ok(&f, &admin, "channel.create", db::INSTANCE, json!({"name":"General"})).await;
    assert_eq!(general["channel"]["is_default"], false);
    let (status, _) = command(&f, Auth::Browser(&admin), Uuid::new_v4(), "channel.create", db::INSTANCE, json!({"name":"General"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let mut channels = vec![GENERAL, id(&general["channel"]["id"])];
    let mut boards = Vec::new();
    for name in ["alpha", "beta", "gamma"] {
        channels.push(id(&ok(&f, &admin, "channel.create", db::INSTANCE, json!({"name":name})).await["channel"]["id"]));
        boards.push(id(&ok(&f, &admin, "board.create", db::INSTANCE, json!({"name":name})).await["board"]["id"]));
    }
    for (path, key, expected) in [("/api/v3/channels", "channels", &channels), ("/api/v3/boards", "boards", &boards)] {
        let mut listed = Vec::new();
        let mut page = get(&f, &admin, &format!("{path}?limit=2")).await;
        loop {
            let rows = page[key].as_array().unwrap();
            assert!(rows.len() <= 2);
            listed.extend(rows.iter().map(|row| id(&row["id"])));
            if page["has_more"] != true {
                break;
            }
            page = get(&f, &admin, &format!("{path}?limit=2&after={}", page["next_after"].as_str().unwrap())).await;
        }
        listed.sort();
        let mut expected = expected.clone();
        expected.sort();
        assert_eq!(listed, expected, "{path}: every row exactly once");
    }
    let default = get(&f, &admin, &format!("/api/v3/channels/{GENERAL}")).await;
    assert_eq!((&default["channel"]["name"], &default["channel"]["is_default"]), (&json!("General"), &json!(true)));
    let unknown = Uuid::new_v4();
    for path in [format!("/api/v3/channels/{unknown}"), format!("/api/v3/boards/{unknown}"), format!("/api/v3/notes/{unknown}")] {
        assert_eq!(f.call("GET", &path, Auth::Browser(&admin), None).await.0, StatusCode::NOT_FOUND, "{path}");
    }
    let (status, _) = command(&f, Auth::Browser(&admin), Uuid::new_v4(), "chat.send", unknown, json!({"body":"x"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_command_and_its_events_roll_back_together() {
    let f = Fixture::new(&[]).await;
    let admin = f.admin().await;
    sqlx::query("CREATE TRIGGER reject_channel_event BEFORE INSERT ON realtime_events WHEN NEW.kind='instance.channel_created' BEGIN SELECT RAISE(ABORT,'injected directory event failure'); END")
        .execute(&f.state.db.writer)
        .await
        .unwrap();
    let totals = "SELECT (SELECT count(*) FROM channels)*1000000+(SELECT count(*) FROM realtime_events)*10000+(SELECT count(*) FROM command_receipts)*100+(SELECT count(*) FROM collaboration_audit)";
    let before = f.count(totals).await;
    let command_id = Uuid::new_v4();
    let (status, body) = command(&f, Auth::Browser(&admin), command_id, "channel.create", db::INSTANCE, json!({"name":"Must roll back"})).await;
    assert!(status.is_server_error(), "{status}: {body}");
    assert_eq!(f.count(totals).await, before, "no channel, event, receipt or audit row survives");
    sqlx::query("DROP TRIGGER reject_channel_event").execute(&f.state.db.writer).await.unwrap();
    // No receipt was stored, so the same command id now runs.
    let (status, created) = command(&f, Auth::Browser(&admin), command_id, "channel.create", db::INSTANCE, json!({"name":"Must roll back"})).await;
    assert_eq!(status, StatusCode::OK, "{created}");
}

#[tokio::test]
async fn viewers_and_read_keys_read_and_mark_read_but_never_write() {
    let f = Fixture::new(&[]).await;
    let admin = f.admin().await;
    let (status, _, invite) = f.call("POST", "/api/v3/invitations", Auth::Browser(&admin), Some(json!({"email":"viewer@example.org","role":"viewer"}))).await;
    assert_eq!(status, StatusCode::OK, "{invite}");
    let viewer = signed_in(&f, "viewer@example.org").await;
    let key = |scope: &'static str| {
        let admin = &admin;
        let f = &f;
        async move {
            let (_, _, created) = f.call("POST", "/api/v3/keys", Auth::Browser(admin), Some(json!({"name":scope,"scope":scope}))).await;
            created["key"].as_str().unwrap().to_owned()
        }
    };
    let (read, control) = (key("read").await, key("control").await);
    let board = id(&ok(&f, &admin, "board.create", db::INSTANCE, json!({"name":"Plan"})).await["board"]["id"]);
    ok(&f, &admin, "chat.send", GENERAL, json!({"body":"hello"})).await;
    let writes = [
        ("channel.create", db::INSTANCE, json!({"name":"denied"})),
        ("board.create", db::INSTANCE, json!({"name":"denied"})),
        ("note.create", board, json!({"title":"denied"})),
        ("chat.send", GENERAL, json!({"body":"denied"})),
    ];
    for auth in [Auth::Browser(&viewer), Auth::Key(&read)] {
        for (operation, resource, payload) in &writes {
            let (status, body) = command(&f, auth, Uuid::new_v4(), operation, *resource, payload.clone()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{operation}: {body}");
        }
        let (status, body) = command(&f, auth, Uuid::new_v4(), "chat.read", GENERAL, json!({"position":"1"})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(f.call("GET", &format!("/api/v3/boards/{board}"), auth, None).await.0, StatusCode::OK);
    }
    assert_eq!(f.count("SELECT count(*) FROM notes").await + f.count("SELECT count(*) FROM channels WHERE name='denied'").await, 0);
    let (status, body) = command(&f, Auth::Key(&control), Uuid::new_v4(), "channel.create", db::INSTANCE, json!({"name":"permitted"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_session_started_from_a_task_is_linked_to_it() {
    let f = Fixture::new(&[]).await;
    let admin = f.admin().await;
    let (status, _, bot) = f.call("POST", "/api/v3/bots", Auth::Browser(&admin), Some(json!({"name":"Bot","color":"#7c9cff"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{bot}");
    let bot = id(&bot["id"]);
    let board = id(&ok(&f, &admin, "board.create", db::INSTANCE, json!({"name":"Tasks"})).await["board"]["id"]);
    let note = id(&ok(&f, &admin, "note.create", board, json!({"title":"Fix login"})).await["note"]["id"]);
    let sessions = format!("/api/v3/bots/{bot}/sessions");
    let (status, _, _) = f.call("POST", &sessions, Auth::Browser(&admin), Some(json!({"task_id":Uuid::new_v4()}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "an unknown task");
    assert_eq!(f.count("SELECT count(*) FROM sessions").await, 0);
    let (status, _, session) = f.call("POST", &sessions, Auth::Browser(&admin), Some(json!({"task_id":note,"title":"Login"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    assert_eq!(session["task_id"], json!(note));
    let linked = &get(&f, &admin, &format!("/api/v3/notes/{note}")).await["links"]["sessions"];
    assert_eq!((&linked[0]["id"], &linked[0]["bot_id"], &linked[0]["title"]), (&session["id"], &json!(bot), &json!("Login")));
    let events = format!(
        "SELECT count(*) FROM realtime_events WHERE stream='board' AND resource_id='{board}' AND kind='board.link_created' AND json_extract(data,'$.link.session_id')='{}'",
        session["id"].as_str().unwrap()
    );
    assert_eq!(f.count(&events).await, 1, "board subscribers learn about the link");
}

#[tokio::test]
async fn a_provider_only_run_keeps_its_funding_when_compute_is_connected_later() {
    let x = Exec::new().await;
    let state = &x.f.state;
    let bound_session = x.session(Policy::default()).await;
    let bound_run = x.queue(bound_session, &x.principal).await;
    let exec = &x;
    let revoke = |id: Uuid| async move {
        let (status, _, body) = exec.f.call("DELETE", &format!("/api/v3/integrations/{id}"), Auth::Browser(&exec.admin), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    };
    revoke(x.buildr).await;
    // Without compute, a new session gets the provider only, and its run pins no Buildr.
    let session = x.load_session(x.session(Policy::default()).await).await;
    let scoped = integrations::state_for_session(state, &session).await.unwrap();
    assert!(scoped.buildr.is_none() && scoped.executor.is_none() && scoped.config.buildr_api_key.is_none());
    assert!(scoped.config.openai_key.is_some());
    let run = x.queue(session.id, &x.principal).await;
    let replacement = Uuid::new_v4();
    sqlx::query("INSERT INTO integrations(id,kind,name,secret_ciphertext,metadata,created_at) VALUES($1,'buildr','New compute',$2,$3,$4)")
        .bind(db::id(replacement))
        .bind(integrations::encrypt_secret(state, replacement, "buildr", "bsk_test_replacement_secret_1234567890").unwrap())
        .bind(json!({"origin":x.fake.url,"owner_subject":"fixture"}))
        .bind(db::ts(db::now()))
        .execute(&state.db.writer)
        .await
        .unwrap();
    // New turns use the new compute; the earlier run stays provider-only.
    assert!(integrations::state_for_session(state, &session).await.unwrap().buildr.is_some());
    let pinned = integrations::state_for_run(state, &session, run).await.unwrap();
    assert!(pinned.buildr.is_none() && pinned.executor.is_none() && pinned.config.openai_key.is_some());
    // A run pinned to the revoked compute never switches to the replacement.
    let bound = x.load_session(bound_session).await;
    assert!(integrations::state_for_run(state, &bound, bound_run).await.is_err());
    revoke(x.provider).await;
    assert!(integrations::state_for_run(state, &session, run).await.is_err(), "revoked provider funding stops the run");
}
