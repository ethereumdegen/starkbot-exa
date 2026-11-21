use super::test_support::Fixture;
use axum::http::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

fn id(value: &Value) -> Uuid {
    serde_json::from_value(value.clone()).unwrap()
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn commands_replay_lost_ack_before_cas_and_reject_changed_payload() {
    let f = Fixture::new().await;
    let created = f
        .command("board.create", f.org_id, json!({"name":"Durable board"}))
        .await;
    let board = id(&created["board"]["id"]);
    let note = f
        .command("note.create", board, json!({"title":"Original"}))
        .await;
    let note_id = id(&note["note"]["id"]);
    let command_id = Uuid::new_v4();
    let payload = json!({"note_id":note_id,"expected_version":1,"title":"Only once"});
    let (status, first) = f
        .command_as(&f.actor, command_id, "note.update", board, payload.clone())
        .await;
    assert!(status.is_success(), "{first}");
    assert_eq!(first["note"]["version"], 2);
    // Discarding the acknowledgement and reconnecting is represented by a new
    // router request carrying the exact durable command ID and old CAS version.
    let (status, retry) = f
        .command_as(&f.actor, command_id, "note.update", board, payload)
        .await;
    assert!(status.is_success(), "{retry}");
    assert_eq!(retry, first);
    let (status, _) = f
        .command_as(
            &f.actor,
            command_id,
            "note.update",
            board,
            json!({"note_id":note_id,"expected_version":1,"title":"Tampered retry"}),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let stored: (String, i64) = sqlx::query_as("SELECT title,version FROM notes WHERE id=$1")
        .bind(note_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(stored, ("Only once".into(), 2));
    let receipts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM command_receipts WHERE org_id=$1 AND actor_id=$2 AND command_id=$3",
    )
    .bind(f.org_id)
    .bind(f.actor.user_id)
    .bind(command_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(receipts, 1);
    let revisions: i64 =
        sqlx::query_scalar("SELECT count(*) FROM note_revisions WHERE note_id=$1 AND version=1")
            .bind(note_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(revisions, 1);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn chat_authorship_reply_scope_tombstones_and_read_markers_are_durable() {
    let f = Fixture::new().await;
    let alice = f.actor(f.org_id, "member", "control").await;
    let bob = f.actor(f.org_id, "member", "control").await;
    let created = f
        .command("channel.create", f.org_id, json!({"name":"Chat"}))
        .await;
    let channel = id(&created["channel"]["id"]);
    let (status, sent) = f
        .command_as(
            &alice,
            Uuid::new_v4(),
            "chat.send",
            channel,
            json!({"body":"first searchable sentence"}),
        )
        .await;
    assert!(status.is_success(), "{sent}");
    let message = id(&sent["message"]["id"]);
    assert_eq!(sent["message"]["author_id"], json!(alice.user_id));
    let (status, _) = f
        .command_as(
            &bob,
            Uuid::new_v4(),
            "chat.edit",
            channel,
            json!({"message_id":message,"expected_version":1,"body":"not mine"}),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, edited) = f
        .command_as(
            &alice,
            Uuid::new_v4(),
            "chat.edit",
            channel,
            json!({"message_id":message,"expected_version":1,"body":"edited searchable sentence"}),
        )
        .await;
    assert!(status.is_success(), "{edited}");
    assert_eq!(edited["message"]["version"], 2);
    let (status, conflict) = f
        .command_as(
            &alice,
            Uuid::new_v4(),
            "chat.edit",
            channel,
            json!({"message_id":message,"expected_version":1,"body":"stale draft survives"}),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        conflict["error"]["current"]["body"],
        "edited searchable sentence"
    );
    assert_eq!(conflict["error"]["draft"]["body"], "stale draft survives");
    let reply = f
        .command(
            "chat.send",
            channel,
            json!({"body":"reply","reply_to":message}),
        )
        .await;
    assert_eq!(reply["message"]["reply_to"], json!(message));
    let position = reply["message"]["position"].as_str().unwrap();
    let (first, second) = tokio::join!(
        f.command_as(
            &bob,
            Uuid::new_v4(),
            "chat.read",
            channel,
            json!({"position":position})
        ),
        f.command_as(
            &bob,
            Uuid::new_v4(),
            "chat.read",
            channel,
            json!({"position":"0"})
        )
    );
    assert!(first.0.is_success(), "{}", first.1);
    assert!(second.0.is_success(), "{}", second.1);
    let stored: i64 = sqlx::query_scalar(
        "SELECT position FROM chat_read_positions WHERE org_id=$1 AND channel_id=$2 AND user_id=$3",
    )
    .bind(f.org_id)
    .bind(channel)
    .bind(bob.user_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(stored, position.parse::<i64>().unwrap());
    let channel_head:i64=sqlx::query_scalar("SELECT position FROM realtime_heads WHERE org_id=$1 AND stream='channel' AND resource_id=$2").bind(f.org_id).bind(channel).fetch_one(&f.pool).await.unwrap();
    assert_eq!(
        channel_head, stored,
        "marking read cannot advance the channel stream and create self-unread activity"
    );
    let (status, search) = f
        .request("GET", "/chat/search?q=searchable", Some(&alice.key), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(search.to_string().contains("edited searchable sentence"));
    let other = f
        .command("channel.create", f.org_id, json!({"name":"Other channel"}))
        .await;
    let other_channel = id(&other["channel"]["id"]);
    let (status, _) = f
        .command_as(
            &alice,
            Uuid::new_v4(),
            "chat.send",
            other_channel,
            json!({"body":"invalid cross-channel reply","reply_to":message}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, deleted) = f
        .command_as(
            &alice,
            Uuid::new_v4(),
            "chat.delete",
            channel,
            json!({"message_id":message,"expected_version":2}),
        )
        .await;
    assert!(status.is_success(), "{deleted}");
    assert!(!deleted["message"]["deleted_at"].is_null());
    let (status, view) = f
        .request("GET", &format!("/channels/{channel}"), Some(&bob.key), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        view["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["reply_to"] == json!(message))
    );
    let original: String = sqlx::query_scalar(
        "SELECT body FROM chat_message_revisions WHERE message_id=$1 AND version=1",
    )
    .bind(message)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(original, "first searchable sentence");
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn board_edit_and_move_cas_races_preserve_independent_versions_and_typed_links() {
    let f = Fixture::new().await;
    let created_board = f
        .command(
            "board.create",
            f.org_id,
            json!({"name":"Shared canvas and kanban"}),
        )
        .await;
    let board = id(&created_board["board"]["id"]);
    let created = f
        .command(
            "note.create",
            board,
            json!({"title":"Shared note","body":"draft"}),
        )
        .await;
    let note = id(&created["note"]["id"]);
    let (a, b) = tokio::join!(
        f.command_as(
            &f.actor,
            Uuid::new_v4(),
            "note.update",
            board,
            json!({"note_id":note,"expected_version":1,"title":"A"})
        ),
        f.command_as(
            &f.actor,
            Uuid::new_v4(),
            "note.update",
            board,
            json!({"note_id":note,"expected_version":1,"title":"B"})
        )
    );
    assert_eq!(
        usize::from(a.0.is_success()) + usize::from(b.0.is_success()),
        1,
        "{a:?} {b:?}"
    );
    assert_eq!(
        if a.0.is_success() { b.0 } else { a.0 },
        StatusCode::CONFLICT
    );
    let (a, b) = tokio::join!(
        f.command_as(
            &f.actor,
            Uuid::new_v4(),
            "note.move",
            board,
            json!({"note_id":note,"expected_placement_version":1,"x":10,"y":20})
        ),
        f.command_as(
            &f.actor,
            Uuid::new_v4(),
            "note.move",
            board,
            json!({"note_id":note,"expected_placement_version":1,"x":30,"y":40})
        )
    );
    assert_eq!(
        usize::from(a.0.is_success()) + usize::from(b.0.is_success()),
        1,
        "{a:?} {b:?}"
    );
    assert_eq!(
        if a.0.is_success() { b.0 } else { a.0 },
        StatusCode::CONFLICT
    );
    let (version, placement): (i64, i64) =
        sqlx::query_as("SELECT version,placement_version FROM notes WHERE id=$1")
            .bind(note)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!((version, placement), (2, 2));
    // Concurrent content and placement commands do not overwrite each other.
    let (a, b) = tokio::join!(
        f.command_as(
            &f.actor,
            Uuid::new_v4(),
            "note.update",
            board,
            json!({"note_id":note,"expected_version":2,"body":"preserved content"})
        ),
        f.command_as(
            &f.actor,
            Uuid::new_v4(),
            "note.move",
            board,
            json!({"note_id":note,"expected_placement_version":2,"x":90,"y":100})
        )
    );
    assert!(a.0.is_success(), "{}", a.1);
    assert!(b.0.is_success(), "{}", b.1);
    let column = f
        .command("column.create", board, json!({"name":"Doing"}))
        .await;
    let column_id = id(&column["column"]["id"]);
    let moved = f
        .command(
            "note.move",
            board,
            json!({"note_id":note,"expected_placement_version":3,"column_id":column_id}),
        )
        .await;
    assert_eq!(moved["note"]["column_id"], json!(column_id));
    assert_eq!(
        moved["note"]["version"], 3,
        "Kanban placement must not overwrite content revisions"
    );
    assert_eq!(moved["note"]["body"], "preserved content");
    let linked_channel = f
        .command("channel.create", f.org_id, json!({"name":"Linked chat"}))
        .await;
    let channel = id(&linked_channel["channel"]["id"]);
    let message = f
        .command("chat.send", channel, json!({"body":"source for task"}))
        .await;
    let chat = id(&message["message"]["id"]);
    f.command(
        "link.create",
        board,
        json!({"note_id":note,"chat_message_id":chat}),
    )
    .await;
    let session = f.session().await;
    f.command(
        "link.create",
        board,
        json!({"note_id":note,"session_id":session}),
    )
    .await;
    let (status, _) = f
        .command_as(
            &f.actor,
            Uuid::new_v4(),
            "link.create",
            board,
            json!({"note_id":note,"session_id":session,"chat_message_id":chat}),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "links require one concrete target type"
    );
    let (status, _) = f
        .command_as(
            &f.actor,
            Uuid::new_v4(),
            "link.create",
            board,
            json!({"note_id":note,"session_id":chat}),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "chat UUIDs cannot be used as session links"
    );
    let (status, detail) = f
        .request("GET", &format!("/notes/{note}"), Some(&f.key), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["note"]["body"], "preserved content");
    assert_eq!(detail["note"]["x"].as_f64(), Some(90.0));
    assert!(detail["links"].to_string().contains(&chat.to_string()));
    assert!(detail["links"].to_string().contains(&session.to_string()));
    let foreign = f.organization().await;
    let actor = f.actor(foreign, "owner", "admin").await;
    let (status, created) = f
        .command_as(
            &actor,
            Uuid::new_v4(),
            "channel.create",
            foreign,
            json!({"name":"Secret"}),
        )
        .await;
    assert!(status.is_success(), "{created}");
    let foreign_channel = id(&created["channel"]["id"]);
    let (_, sent) = f
        .command_as(
            &actor,
            Uuid::new_v4(),
            "chat.send",
            foreign_channel,
            json!({"body":"secret"}),
        )
        .await;
    let foreign_message = id(&sent["message"]["id"]);
    let (status, _) = f
        .command_as(
            &f.actor,
            Uuid::new_v4(),
            "link.create",
            board,
            json!({"note_id":note,"chat_message_id":foreign_message}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let foreign_session = Uuid::new_v4();
    sqlx::query("INSERT INTO sessions(id,org_id,user_id,repo,provider,model,policy,context) VALUES($1,$2,$3,'private/repo','openai','test','{}','[]')")
        .bind(foreign_session).bind(foreign).bind(actor.user_id).execute(&f.pool).await.unwrap();
    let (status, _) = f
        .command_as(
            &f.actor,
            Uuid::new_v4(),
            "link.create",
            board,
            json!({"note_id":note,"session_id":foreign_session}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let cross=sqlx::query("INSERT INTO chat_note_links(org_id,note_id,chat_message_id,created_by) VALUES($1,$2,$3,$4)").bind(f.org_id).bind(note).bind(foreign_message).bind(f.actor.user_id).execute(&f.pool).await.unwrap_err();
    assert_eq!(
        cross.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("23503")
    );
    let cross = sqlx::query(
        "INSERT INTO note_session_links(org_id,note_id,session_id,created_by) VALUES($1,$2,$3,$4)",
    )
    .bind(foreign)
    .bind(note)
    .bind(session)
    .bind(actor.user_id)
    .execute(&f.pool)
    .await
    .unwrap_err();
    assert_eq!(
        cross.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("23503")
    );
    f.cleanup().await;
}
