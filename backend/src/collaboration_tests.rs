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
            f.org_id,
            json!({"name":"Durable board","project_id":f.project_id}),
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
            json!({"name":"Shared canvas and kanban","project_id":f.project_id}),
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

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn name_only_projects_create_distinct_exact_name_channels_and_bounded_directory() {
    let f = Fixture::new().await;
    let ordinary = f
        .command("channel.create", f.org_id, json!({"name":"General"}))
        .await;
    let ordinary_id = id(&ordinary["channel"]["id"]);
    let message = f
        .command(
            "chat.send",
            ordinary_id,
            json!({"body":"Keep ordinary history"}),
        )
        .await;
    // Metadata creation cannot require a usable key or contact a compute service.
    sqlx::query("UPDATE org_integrations SET revoked_at=now() WHERE org_id=$1")
        .bind(f.org_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let mut created = Vec::new();
    for name in ["General", "General", "A project with its exact name"] {
        let (status, project) = f
            .request(
                "POST",
                "/projects",
                Some(&f.key),
                Some(json!({"name":name})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{project}");
        assert_eq!(project["name"], name);
        assert_eq!(project["integration_id"], Value::Null);
        let channel_id = id(&project["channel_id"]);
        assert_ne!(channel_id, ordinary_id);
        let (status, channel) = f
            .request(
                "GET",
                &format!("/channels/{channel_id}"),
                Some(&f.key),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{channel}");
        assert_eq!(channel["channel"]["name"], name);
        assert_eq!(channel["channel"]["project_id"], project["id"]);
        let (status, detail) = f
            .request(
                "GET",
                &format!("/projects/{}", project["id"].as_str().unwrap()),
                Some(&f.key),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(detail, project);
        created.push(project);
    }
    assert_ne!(created[0]["channel_id"], created[1]["channel_id"]);
    for project in &created {
        let event_channel: Value = sqlx::query_scalar("SELECT data->'channel' FROM realtime_events WHERE org_id=$1 AND kind='org.channel_created' AND data->'channel'->>'project_id'=$2")
            .bind(f.org_id).bind(project["id"].as_str().unwrap()).fetch_one(&f.pool).await.unwrap();
        assert_eq!(event_channel["id"], project["channel_id"]);
        assert_eq!(event_channel["name"], project["name"]);
    }
    let (status, history) = f
        .request(
            "GET",
            &format!("/channels/{ordinary_id}/messages"),
            Some(&f.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(history["messages"][0]["id"], message["message"]["id"]);
    let (status, first) = f
        .request("GET", "/projects?limit=2", Some(&f.key), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["projects"].as_array().unwrap().len(), 2);
    assert_eq!(first["has_more"], true);
    let (status, second) = f
        .request(
            "GET",
            &format!(
                "/projects?limit=2&after={}",
                first["next_after"].as_str().unwrap()
            ),
            Some(&f.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["projects"].as_array().unwrap().len(), 2);
    assert_eq!(second["has_more"], false);
    let other = f.organization().await;
    let actor = f.actor(other, "owner", "admin").await;
    let (status, _) = f
        .request(
            "GET",
            &format!(
                "/api/v2/orgs/{other}/projects/{}",
                created[0]["id"].as_str().unwrap()
            ),
            Some(&actor.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = f
        .request(
            "POST",
            "/projects",
            Some(&f.key),
            Some(json!({"name":"Revoked","integration_id":f.buildr_id})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn project_channel_and_directory_events_rollback_together() {
    let f = Fixture::new().await;
    sqlx::raw_sql("CREATE FUNCTION reject_project_event() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.kind='project.created' THEN RAISE EXCEPTION 'injected directory event failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER reject_project_event BEFORE INSERT ON realtime_events FOR EACH ROW EXECUTE FUNCTION reject_project_event();")
        .execute(&f.pool).await.unwrap();
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM realtime_events WHERE org_id=$1")
        .bind(f.org_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let (status, _) = f
        .request(
            "POST",
            "/projects",
            Some(&f.key),
            Some(json!({"name":"Must roll back"})),
        )
        .await;
    assert!(status.is_server_error());
    let remaining: (i64,i64,i64) = sqlx::query_as("SELECT (SELECT count(*) FROM projects WHERE org_id=$1 AND name='Must roll back'),(SELECT count(*) FROM channels WHERE org_id=$1 AND name='Must roll back'),(SELECT count(*) FROM realtime_events WHERE org_id=$1)")
        .bind(f.org_id).fetch_one(&f.pool).await.unwrap();
    assert_eq!(remaining, (0, 0, before));
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn project_boards_require_scope_preserve_many_boards_and_inherit_note_links() {
    let f = Fixture::new().await;
    let (status, project) = f
        .request(
            "POST",
            "/projects",
            Some(&f.key),
            Some(json!({"name":"Second project"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let second_project = id(&project["id"]);
    let a = f
        .command(
            "board.create",
            f.org_id,
            json!({"name":"First board","project_id":f.project_id}),
        )
        .await;
    let b = f
        .command(
            "board.create",
            f.org_id,
            json!({"name":"Another board","project_id":f.project_id}),
        )
        .await;
    let c = f
        .command(
            "board.create",
            f.org_id,
            json!({"name":"Other project board","project_id":second_project}),
        )
        .await;
    let (status, listed) = f
        .request(
            "GET",
            &format!("/boards?project_id={}", f.project_id),
            Some(&f.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let boards = listed["boards"].as_array().unwrap();
    assert_eq!(boards.len(), 2);
    assert!(boards.iter().any(|v| v["id"] == a["board"]["id"]));
    assert!(boards.iter().any(|v| v["id"] == b["board"]["id"]));
    assert!(!boards.iter().any(|v| v["id"] == c["board"]["id"]));
    let (status, _) = f.request("GET", "/boards", Some(&f.key), None).await;
    assert!(status.is_client_error());
    let (status, _) = f
        .command_as(
            &f.actor,
            Uuid::new_v4(),
            "board.create",
            f.org_id,
            json!({"name":"Missing project"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let other = f.organization().await;
    let foreign = Uuid::new_v4();
    sqlx::query("INSERT INTO projects(id,org_id,name) VALUES($1,$2,'Foreign')")
        .bind(foreign)
        .bind(other)
        .execute(&f.pool)
        .await
        .unwrap();
    let (status, _) = f
        .request(
            "GET",
            &format!("/boards?project_id={foreign}"),
            Some(&f.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = f
        .command_as(
            &f.actor,
            Uuid::new_v4(),
            "board.create",
            f.org_id,
            json!({"name":"Foreign project","project_id":foreign}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let board = id(&a["board"]["id"]);
    let note = f
        .command("note.create", board, json!({"title":"Inherited project"}))
        .await;
    let (status, session) = f
        .request(
            "POST",
            "/sessions",
            Some(&f.key),
            Some(json!({"project_id":second_project})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    f.command(
        "link.create",
        board,
        json!({"note_id":note["note"]["id"],"session_id":session["id"]}),
    )
    .await;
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
    assert_eq!(
        detail["links"]["sessions"][0]["project_id"],
        json!(second_project)
    );
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn migration_imports_boards_without_reassigning_history_or_adopting_channels() {
    let f = Fixture::legacy().await;
    let board = Uuid::new_v4();
    let column = Uuid::new_v4();
    let note = Uuid::new_v4();
    let channel = Uuid::new_v4();
    let message = Uuid::new_v4();
    let bound_session = Uuid::new_v4();
    let legacy_session = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO boards(id,org_id,name,created_by) VALUES($1,$2,'Historical board',$3)",
    )
    .bind(board)
    .bind(f.org_id)
    .bind(f.actor.user_id)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO board_columns(id,org_id,board_id,name,rank) VALUES($1,$2,$3,'Ready',1)",
    )
    .bind(column)
    .bind(f.org_id)
    .bind(board)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO notes(id,org_id,board_id,column_id,title,body,rank,created_by) VALUES($1,$2,$3,$4,'Historical note','Original content',1,$5)")
        .bind(note).bind(f.org_id).bind(board).bind(column).bind(f.actor.user_id).execute(&f.pool).await.unwrap();
    sqlx::query("INSERT INTO note_revisions(org_id,note_id,version,placement_version,snapshot,actor_id) SELECT org_id,id,version,placement_version,to_jsonb(n),created_by FROM notes n WHERE id=$1")
        .bind(note).execute(&f.pool).await.unwrap();
    sqlx::query(
        "INSERT INTO channels(id,org_id,name,created_by) VALUES($1,$2,'Fixture project',$3)",
    )
    .bind(channel)
    .bind(f.org_id)
    .bind(f.actor.user_id)
    .execute(&f.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO chat_messages(id,org_id,channel_id,author_id,body,position) VALUES($1,$2,$3,$4,'Historical chat',1)")
        .bind(message).bind(f.org_id).bind(channel).bind(f.actor.user_id).execute(&f.pool).await.unwrap();
    for (session, project) in [(bound_session, Some(f.project_id)), (legacy_session, None)] {
        sqlx::query("INSERT INTO sessions(id,org_id,user_id,repo,provider,model,policy,project_id) VALUES($1,$2,$3,'test/app','openai','historical-model','{}',$4)")
            .bind(session).bind(f.org_id).bind(f.actor.user_id).bind(project).execute(&f.pool).await.unwrap();
    }
    crate::MIGRATOR.run(&f.pool).await.unwrap();
    let (imported, name): (Uuid,String) = sqlx::query_as("SELECT p.id,p.name FROM boards b JOIN projects p ON p.org_id=b.org_id AND p.id=b.project_id WHERE b.id=$1")
        .bind(board).fetch_one(&f.pool).await.unwrap();
    assert_ne!(imported, f.project_id);
    assert_eq!(name, "Imported legacy boards");
    let preserved: (String,i64,i64) = sqlx::query_as("SELECT body,version,(SELECT count(*) FROM note_revisions WHERE note_id=$1) FROM notes WHERE id=$1")
        .bind(note).fetch_one(&f.pool).await.unwrap();
    assert_eq!(preserved, ("Original content".into(), 1, 1));
    let original_channel: Option<Uuid> =
        sqlx::query_scalar("SELECT project_id FROM channels WHERE id=$1")
            .bind(channel)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(original_channel, None);
    let generated: Uuid = sqlx::query_scalar("SELECT id FROM channels WHERE project_id=$1")
        .bind(f.project_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_ne!(generated, channel);
    let chat: String =
        sqlx::query_scalar("SELECT body FROM chat_messages WHERE id=$1 AND channel_id=$2")
            .bind(message)
            .bind(channel)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(chat, "Historical chat");
    for (session, project) in [(bound_session, Some(f.project_id)), (legacy_session, None)] {
        let actual: Option<Uuid> =
            sqlx::query_scalar("SELECT project_id FROM sessions WHERE id=$1")
                .bind(session)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(actual, project);
    }
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn provider_only_resolution_keeps_null_run_funding_and_revoked_explicit_binding_closed() {
    let f = Fixture::new().await;
    let bound = f.session().await;
    sqlx::query("UPDATE org_integrations SET revoked_at=now() WHERE id=$1")
        .bind(f.buildr_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let (status, project) = f
        .request(
            "POST",
            "/projects",
            Some(&f.key),
            Some(json!({"name":"Conversation without compute"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, session) = f
        .request(
            "POST",
            "/sessions",
            Some(&f.key),
            Some(json!({"project_id":project["id"],"provider":"openai","model":"test-model"})),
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
    sqlx::query("INSERT INTO runs(id,session_id,org_id,provider_integration_id,provider_integration_version,status) VALUES($1,$2,$3,$4,1,'queued')")
        .bind(run).bind(session.id).bind(f.org_id).bind(f.provider_id).execute(&f.pool).await.unwrap();
    let replacement = Uuid::new_v4();
    let ciphertext = crate::integrations::encrypt_secret(
        &f.state,
        f.org_id,
        replacement,
        "buildr",
        "bsk_test_replacement_secret_1234567890",
    )
    .unwrap();
    sqlx::query("INSERT INTO org_integrations(id,org_id,kind,name,secret_ciphertext,metadata) SELECT $1,org_id,kind,'New compute connection',$3,metadata FROM org_integrations WHERE id=$2")
        .bind(replacement).bind(f.buildr_id).bind(ciphertext).execute(&f.pool).await.unwrap();
    // The newly connected credential is not substituted into an already unfunded run.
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
        crate::integrations::state_for_session(&f.state, &bound_session)
            .await
            .is_err()
    );
    sqlx::query("UPDATE org_integrations SET revoked_at=now() WHERE id=$1")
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
