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
        .command(
            "board.create",
            f.project_id,
            json!({"name":"Durable board"}),
        )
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
        "SELECT count(*) FROM command_receipts WHERE project_id=$1 AND actor_id=$2 AND command_id=$3",
    )
    .bind(f.project_id)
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
    let alice = f.actor(f.project_id, "member", "control").await;
    let bob = f.actor(f.project_id, "member", "control").await;
    let created = f
        .command("channel.create", f.project_id, json!({"name":"Chat"}))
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
    let project_head_before: i64 = sqlx::query_scalar("SELECT position FROM realtime_heads WHERE project_id=$1 AND stream='project' AND resource_id=$1")
        .bind(f.project_id).fetch_one(&f.pool).await.unwrap();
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
    assert_eq!(first.1["events"], json!([]));
    assert_eq!(second.1["events"], json!([]));
    let stored: i64 = sqlx::query_scalar(
        "SELECT position FROM chat_read_positions WHERE project_id=$1 AND channel_id=$2 AND user_id=$3",
    )
    .bind(f.project_id)
    .bind(channel)
    .bind(bob.user_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(stored, position.parse::<i64>().unwrap());
    let channel_head:i64=sqlx::query_scalar("SELECT position FROM realtime_heads WHERE project_id=$1 AND stream='channel' AND resource_id=$2").bind(f.project_id).bind(channel).fetch_one(&f.pool).await.unwrap();
    assert_eq!(
        channel_head, stored,
        "marking read cannot advance the channel stream and create self-unread activity"
    );
    let project_head_after: i64 = sqlx::query_scalar("SELECT position FROM realtime_heads WHERE project_id=$1 AND stream='project' AND resource_id=$1")
        .bind(f.project_id).fetch_one(&f.pool).await.unwrap();
    assert_eq!(
        project_head_after, project_head_before,
        "private read cursors cannot advance shared project replay"
    );
    let disclosures: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM realtime_events WHERE project_id=$1 AND kind='chat.read'",
    )
    .bind(f.project_id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(disclosures, 0);
    let mut private_tx = f.runtime.begin().await.unwrap();
    sqlx::query("SELECT set_config('app.project_id',$1,true),set_config('app.user_id',$2,true)")
        .bind(f.project_id.to_string())
        .bind(alice.user_id.to_string())
        .execute(&mut *private_tx)
        .await
        .unwrap();
    let replay = crate::realtime::read_events(
        &mut private_tx,
        f.project_id,
        "project",
        f.project_id,
        0,
        16,
    )
    .await
    .unwrap();
    assert!(!replay.resync_required);
    assert!(
        replay
            .events
            .iter()
            .all(|event| event["kind"] != "chat.read"
                && event["data"].get("read_position").is_none())
    );
    let foreign_reads: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM chat_read_positions WHERE project_id=$1 AND user_id=$2",
    )
    .bind(f.project_id)
    .bind(bob.user_id)
    .fetch_one(&mut *private_tx)
    .await
    .unwrap();
    assert_eq!(
        foreign_reads, 0,
        "read cursor rows remain private under the runtime role"
    );
    private_tx.commit().await.unwrap();
    let (status, alice_channel) = f
        .request(
            "GET",
            &format!("/channels/{channel}"),
            Some(&alice.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(alice_channel["channel"]["read_position"], "0");
    let (status, bob_channel) = f
        .request("GET", &format!("/channels/{channel}"), Some(&bob.key), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bob_channel["channel"]["read_position"], position);
    let (status, search) = f
        .request("GET", "/chat/search?q=searchable", Some(&alice.key), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(search.to_string().contains("edited searchable sentence"));
    let other = f
        .command(
            "channel.create",
            f.project_id,
            json!({"name":"Other channel"}),
        )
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
async fn notes_always_keep_a_column_and_deleting_one_relocates_its_tasks() {
    let f = Fixture::new().await;
    let created_board = f
        .command("board.create", f.project_id, json!({"name":"Column rules"}))
        .await;
    let board = id(&created_board["board"]["id"]);
    let columns: Vec<Uuid> = created_board["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|column| id(&column["id"]))
        .collect();
    let created = f
        .command("note.create", board, json!({"title":"Task","body":"Task"}))
        .await;
    let note = id(&created["note"]["id"]);
    assert_eq!(id(&created["note"]["column_id"]), columns[0]);
    // A null column is a client error, never a success that silently keeps the old column.
    let (status, rejected) = f
        .command_as(
            &f.actor,
            Uuid::new_v4(),
            "note.move",
            board,
            json!({"note_id":note,"expected_placement_version":1,"column_id":Value::Null}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{rejected}");
    let (placement, column): (i64, Uuid) =
        sqlx::query_as("SELECT placement_version,column_id FROM notes WHERE id=$1")
            .bind(note)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!((placement, column), (1, columns[0]));
    let (status, deleted) = f
        .command_as(
            &f.actor,
            Uuid::new_v4(),
            "column.delete",
            board,
            json!({"column_id":columns[0],"expected_version":1,"move_to_column_id":columns[1]}),
        )
        .await;
    assert!(status.is_success(), "{deleted}");
    let column: Uuid = sqlx::query_scalar("SELECT column_id FROM notes WHERE id=$1")
        .bind(note)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(column, columns[1], "deleting a column never discards its tasks");
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn board_edit_and_move_cas_races_preserve_independent_versions_and_typed_links() {
    let f = Fixture::new().await;
    let created_board = f
        .command(
            "board.create",
            f.project_id,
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
        .command(
            "channel.create",
            f.project_id,
            json!({"name":"Linked chat"}),
        )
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
    let foreign = f.project().await;
    let actor = f.actor(foreign, "admin", "admin").await;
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
    sqlx::query("INSERT INTO sessions(id,project_id,user_id,repo,provider,model,policy,context) VALUES($1,$2,$3,'private/repo','openai','test','{}','[]')")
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
    let cross=sqlx::query("INSERT INTO chat_note_links(project_id,note_id,chat_message_id,created_by) VALUES($1,$2,$3,$4)").bind(f.project_id).bind(note).bind(foreign_message).bind(f.actor.user_id).execute(&f.pool).await.unwrap_err();
    assert_eq!(
        cross.as_database_error().and_then(|e| e.code()).as_deref(),
        Some("23503")
    );
    let cross = sqlx::query(
        "INSERT INTO note_session_links(project_id,note_id,session_id,created_by) VALUES($1,$2,$3,$4)",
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

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn project_channels_repeat_names_across_projects_and_keep_bounded_private_directories() {
    let f = Fixture::new().await;
    let mut channels = Vec::new();
    let shared_name = "Discussion";
    for name in [shared_name, "A channel with its exact name"] {
        let created = f
            .command("channel.create", f.project_id, json!({"name":name}))
            .await;
        assert_eq!(created["channel"]["name"], name);
        assert_eq!(created["channel"]["project_id"], json!(f.project_id));
        channels.push(id(&created["channel"]["id"]));
    }
    let foreign = f.project().await;
    let actor = f.actor(foreign, "admin", "admin").await;
    let (status, created) = f
        .command_as(
            &actor,
            Uuid::new_v4(),
            "channel.create",
            foreign,
            json!({"name":shared_name}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["channel"]["name"], shared_name);
    assert_eq!(created["channel"]["project_id"], json!(foreign));
    let sent = f
        .command(
            "chat.send",
            channels[0],
            json!({"body":"Keep independent history"}),
        )
        .await;
    let (status, first) = f
        .request("GET", "/channels?limit=2", Some(&f.key), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["channels"].as_array().unwrap().len(), 2);
    assert_eq!(first["has_more"], true);
    let mut listed = first["channels"].as_array().unwrap().clone();
    let mut page = first;
    while page["has_more"] == true {
        let (status, next) = f
            .request(
                "GET",
                &format!(
                    "/channels?limit=2&after={}",
                    page["next_after"].as_str().unwrap()
                ),
                Some(&f.key),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{next}");
        listed.extend(next["channels"].as_array().unwrap().iter().cloned());
        page = next;
    }
    for channel in &channels {
        assert_eq!(
            listed.iter().filter(|v| v["id"] == json!(channel)).count(),
            1
        );
    }
    assert!(!listed.iter().any(|v| v["id"] == created["channel"]["id"]));
    let (status, history) = f
        .request(
            "GET",
            &format!("/channels/{}/messages", channels[0]),
            Some(&f.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(history["messages"][0]["id"], sent["message"]["id"]);
    let (status, _) = f
        .request(
            "GET",
            &format!("/channels/{}", created["channel"]["id"].as_str().unwrap()),
            Some(&f.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn project_channel_command_and_directory_events_rollback_together() {
    let f = Fixture::new().await;
    sqlx::raw_sql("CREATE FUNCTION reject_channel_event() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.kind='project.channel_created' THEN RAISE EXCEPTION 'injected directory event failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER reject_channel_event BEFORE INSERT ON realtime_events FOR EACH ROW EXECUTE FUNCTION reject_channel_event();")
        .execute(&f.pool).await.unwrap();
    let before: (i64, i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM channels WHERE project_id=$1),(SELECT count(*) FROM realtime_events WHERE project_id=$1),(SELECT count(*) FROM command_receipts WHERE project_id=$1)")
        .bind(f.project_id).fetch_one(&f.pool).await.unwrap();
    let (status, _) = f
        .command_as(
            &f.actor,
            Uuid::new_v4(),
            "channel.create",
            f.project_id,
            json!({"name":"Must roll back"}),
        )
        .await;
    assert!(status.is_server_error());
    let remaining: (i64, i64, i64) = sqlx::query_as("SELECT (SELECT count(*) FROM channels WHERE project_id=$1),(SELECT count(*) FROM realtime_events WHERE project_id=$1),(SELECT count(*) FROM command_receipts WHERE project_id=$1)")
        .bind(f.project_id).fetch_one(&f.pool).await.unwrap();
    assert_eq!(remaining, before);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn project_boards_use_path_scope_allow_many_boards_and_reject_foreign_typed_links() {
    let f = Fixture::new().await;
    let a = f
        .command("board.create", f.project_id, json!({"name":"First board"}))
        .await;
    let b = f
        .command(
            "board.create",
            f.project_id,
            json!({"name":"Another board"}),
        )
        .await;
    let foreign = f.project().await;
    let actor = f.actor(foreign, "admin", "admin").await;
    let (status, c) = f
        .command_as(
            &actor,
            Uuid::new_v4(),
            "board.create",
            foreign,
            json!({"name":"Other project board"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{c}");
    let (status, listed) = f.request("GET", "/boards", Some(&f.key), None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let boards = listed["boards"].as_array().unwrap();
    assert_eq!(boards.len(), 2);
    assert!(boards.iter().any(|v| v["id"] == a["board"]["id"]));
    assert!(boards.iter().any(|v| v["id"] == b["board"]["id"]));
    assert!(!boards.iter().any(|v| v["id"] == c["board"]["id"]));
    let (status, _) = f
        .request(
            "GET",
            &format!("/boards?project_id={foreign}"),
            Some(&f.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = f
        .command_as(
            &f.actor,
            Uuid::new_v4(),
            "board.create",
            f.project_id,
            json!({"name":"Redundant scope","project_id":foreign}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = f
        .command_as(
            &f.actor,
            Uuid::new_v4(),
            "board.create",
            foreign,
            json!({"name":"Foreign scope"}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = f
        .request(
            "GET",
            &format!("/boards/{}", c["board"]["id"].as_str().unwrap()),
            Some(&f.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let board = id(&a["board"]["id"]);
    let note = f
        .command("note.create", board, json!({"title":"Inherited project"}))
        .await;
    let session = f.session().await;
    f.command(
        "link.create",
        board,
        json!({"note_id":note["note"]["id"],"session_id":session}),
    )
    .await;
    let foreign_session = Uuid::new_v4();
    sqlx::query("INSERT INTO sessions(id,project_id,user_id,repo,provider,model,policy,context) VALUES($1,$2,$3,'private/repo','openai','test','{}','[]')")
        .bind(foreign_session).bind(foreign).bind(actor.user_id).execute(&f.pool).await.unwrap();
    let (status, _) = f
        .command_as(
            &f.actor,
            Uuid::new_v4(),
            "link.create",
            board,
            json!({"note_id":note["note"]["id"],"session_id":foreign_session}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, detail) = f
        .request(
            "GET",
            &format!("/notes/{}", note["note"]["id"].as_str().unwrap()),
            Some(&f.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["note"]["project_id"], json!(f.project_id));
    assert_eq!(detail["links"]["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(
        detail["links"]["sessions"][0]["project_id"],
        json!(f.project_id)
    );
    assert_eq!(detail["links"]["sessions"][0]["id"], json!(session));
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn provider_only_resolution_keeps_null_run_funding_and_revoked_persisted_binding_closed() {
    let f = Fixture::new().await;
    let bound = f.session().await;
    let bound_run = Uuid::new_v4();
    sqlx::query("INSERT INTO runs(id,session_id,project_id,integration_id,integration_version,provider_integration_id,provider_integration_version,status) VALUES($1,$2,$3,$4,1,$5,1,'queued')")
        .bind(bound_run).bind(bound).bind(f.project_id).bind(f.buildr_id).bind(f.provider_id).execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE project_integrations SET revoked_at=now() WHERE id=$1")
        .bind(f.buildr_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let (status, session) = f
        .request(
            "POST",
            "/sessions",
            Some(&f.key),
            Some(json!({"provider":"openai","model":"test-model"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    let session: starkbot_core::Session = serde_json::from_value(session).unwrap();
    let scoped = crate::integrations::state_for_session(&f.state, &session)
        .await
        .unwrap();
    assert!(scoped.buildr.is_none());
    assert!(scoped.executor.is_none());
    assert!(scoped.config.buildr_api_key.is_none());
    assert!(scoped.config.openai_key.is_some());
    let run = Uuid::new_v4();
    sqlx::query("INSERT INTO runs(id,session_id,project_id,provider_integration_id,provider_integration_version,status) VALUES($1,$2,$3,$4,1,'queued')")
        .bind(run).bind(session.id).bind(f.project_id).bind(f.provider_id).execute(&f.pool).await.unwrap();
    let replacement = Uuid::new_v4();
    let ciphertext = crate::integrations::encrypt_secret(
        &f.state,
        f.project_id,
        replacement,
        "buildr",
        "bsk_test_replacement_secret_1234567890",
    )
    .unwrap();
    sqlx::query("INSERT INTO project_integrations(id,project_id,kind,name,secret_ciphertext,metadata) SELECT $1,project_id,kind,'New compute connection',$3,metadata FROM project_integrations WHERE id=$2")
        .bind(replacement).bind(f.buildr_id).bind(ciphertext).execute(&f.pool).await.unwrap();
    // New turns can use new compute; previously unfunded runs remain provider-only.
    let scoped = crate::integrations::state_for_session(&f.state, &session)
        .await
        .unwrap();
    assert!(scoped.buildr.is_some());
    let scoped = crate::integrations::state_for_run(&f.state, &session, run)
        .await
        .unwrap();
    assert!(scoped.buildr.is_none());
    assert!(scoped.executor.is_none());
    let (status, bound_session) = f
        .request("GET", &format!("/sessions/{bound}"), Some(&f.key), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let bound_session: starkbot_core::Session = serde_json::from_value(bound_session).unwrap();
    assert!(
        crate::integrations::state_for_run(&f.state, &bound_session, bound_run)
            .await
            .is_err()
    );
    sqlx::query("UPDATE project_integrations SET revoked_at=now() WHERE id=$1")
        .bind(f.provider_id)
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(
        crate::integrations::state_for_run(&f.state, &session, run)
            .await
            .is_err()
    );
    f.cleanup().await;
}
