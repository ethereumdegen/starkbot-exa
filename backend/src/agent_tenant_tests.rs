use super::test_support::Fixture;
use crate::{
    runtime::RunRuntime,
    store::{self, Fence},
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::Row;
use starkbot_agent::{Runtime, ToolAction};
use starkbot_core::{Message, ToolCall};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

async fn runtime(f: &Fixture, session: Uuid) -> (RunRuntime, Uuid) {
    let run = Uuid::new_v4();
    let holder = Uuid::new_v4();
    f.running_run(session, run, 1).await;
    sqlx::query("UPDATE scheduler_lease SET holder=$1,token=1,run_id=$2,expires_at=now()+interval '1 minute'").bind(holder).bind(run).execute(&f.pool).await.unwrap();
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1")
        .bind(session)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let runtime = RunRuntime::new(
        f.state.clone(),
        store::session(&row).unwrap(),
        Fence {
            pool: f.runtime.clone(),
            org_id: f.org_id,
            run_id: run,
            holder,
            token: 1,
        },
    );
    (runtime, run)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn pending_inputs_are_idempotent_attributed_and_never_enter_the_active_transcript() {
    let f = Fixture::new().await;
    let session = f.session().await;
    let path = format!("/sessions/{session}/messages");
    let command = Uuid::new_v4();
    let (status, first) = f
        .request(
            "POST",
            &path,
            Some(&f.key),
            Some(json!({"message":"active turn","command_id":command})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let (status, retry) = f
        .request(
            "POST",
            &path,
            Some(&f.key),
            Some(json!({"message":"active turn","command_id":command})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{retry}");
    assert_eq!(first, retry);
    let inputs = format!("/sessions/{session}/inputs");
    let next = Uuid::new_v4();
    let payload = json!({"message":"queued confidential future turn","command_id":next});
    let (status, queued) = f
        .request("POST", &inputs, Some(&f.key), Some(payload.clone()))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    assert_eq!(queued["user_id"], json!(f.actor.user_id));
    let (status, retry) = f
        .request("POST", &inputs, Some(&f.key), Some(payload))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(retry, queued);
    let (status, _) = f
        .request(
            "POST",
            &inputs,
            Some(&f.key),
            Some(json!({"message":"different future turn","command_id":next})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, listed) = f.request("GET", &inputs, Some(&f.read_key), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed.as_array().unwrap().len(), 1);
    let context: Value = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1")
        .bind(session)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(!context.to_string().contains("queued confidential"));
    let active_messages: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM messages WHERE session_id=$1 AND message->>'role'='user'",
    )
    .bind(session)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        active_messages, 1,
        "lost turn acknowledgement must not duplicate user context"
    );
    let active_runs: i64 = sqlx::query_scalar("SELECT count(*) FROM runs WHERE session_id=$1")
        .bind(session)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(active_runs, 1);
    assert_eq!(
        f.request(
            "DELETE",
            &format!("{inputs}/{}", queued["id"].as_str().unwrap()),
            Some(&f.read_key),
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.request(
            "DELETE",
            &format!("{inputs}/{}", queued["id"].as_str().unwrap()),
            Some(&f.key),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    let (status, retried_withdrawn) = f
        .request(
            "POST",
            &inputs,
            Some(&f.key),
            Some(json!({"message":"queued confidential future turn","command_id":next})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(retried_withdrawn, queued);
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pending_inputs WHERE session_id=$1 AND status='pending'",
    )
    .bind(session)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        pending, 0,
        "replayed withdrawn input must never be resurrected"
    );
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn pending_inputs_with_revoked_contributors_never_dispatch_and_uncertainty_blocks_followups()
{
    let f = Fixture::new().await;
    let contributor = f.actor(f.org_id, "member", "control").await;
    let session = f.session().await;
    let path = format!("/sessions/{session}/messages");
    let (_, accepted) = f
        .request(
            "POST",
            &path,
            Some(&f.key),
            Some(json!({"message":"root turn"})),
        )
        .await;
    let run: Uuid = serde_json::from_value(accepted["run_id"].clone()).unwrap();
    let inputs = format!("/sessions/{session}/inputs");
    let (status, queued) = f
        .request(
            "POST",
            &inputs,
            Some(&contributor.key),
            Some(json!({"message":"revoked contributor future turn","command_id":Uuid::new_v4()})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    sqlx::query("UPDATE api_keys SET revoked_at=now() WHERE id=$1")
        .bind(contributor.key_id)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE runs SET status='succeeded' WHERE id=$1")
        .bind(run)
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(crate::scheduler::claim(&f.state).await.unwrap().is_none());
    let dispatched: i64 =
        sqlx::query_scalar("SELECT count(*) FROM runs WHERE session_id=$1 AND user_id=$2")
            .bind(session)
            .bind(contributor.user_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(dispatched, 0);
    let transcript:i64=sqlx::query_scalar("SELECT count(*) FROM messages WHERE session_id=$1 AND message->>'text' LIKE '%revoked contributor%'").bind(session).fetch_one(&f.pool).await.unwrap();
    assert_eq!(transcript, 0);
    let call = ToolCall {
        id: "unknown-effect".into(),
        name: "write".into(),
        arguments: json!({"path":"a","content":"must not repeat"}),
    };
    sqlx::query("INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,fence) VALUES($1,$2,$3,$4,'write','indeterminate',1)")
        .bind(run).bind(&call.id).bind(serde_json::to_value(&call).unwrap()).bind(store::digest(&serde_json::to_value(&call).unwrap()).unwrap()).execute(&f.pool).await.unwrap();
    let (status, queued) = f
        .request(
            "POST",
            &inputs,
            Some(&f.key),
            Some(json!({"message":"do not cross unknown effect","command_id":Uuid::new_v4()})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    assert!(crate::scheduler::claim(&f.state).await.unwrap().is_none());
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM runs WHERE session_id=$1")
        .bind(session)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(runs, 1);
    let context: Value = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1")
        .bind(session)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert!(!context.to_string().contains("do not cross unknown effect"));
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn effect_authorization_rechecks_actor_and_integration_but_allows_truthful_cleanup() {
    let f = Fixture::new().await;
    let session = f.session().await;
    let (runtime, run) = runtime(&f, session).await;
    runtime.authorize_effect().await.unwrap();
    sqlx::query("UPDATE api_keys SET revoked_at=now() WHERE id=$1")
        .bind(f.actor.key_id)
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(runtime.authorize_effect().await.is_err());
    // A remote result already known to the worker remains recordable after
    // authority revocation; new effects, not truthful cleanup, are forbidden.
    runtime
        .emit("cleanup_observation", json!({"remote_exit_observed":true}))
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE run_id=$1 AND kind='cleanup_observation'",
    )
    .bind(run)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
    sqlx::query("UPDATE api_keys SET revoked_at=NULL WHERE id=$1")
        .bind(f.actor.key_id)
        .execute(&f.pool)
        .await
        .unwrap();
    runtime.authorize_effect().await.unwrap();
    sqlx::query("UPDATE org_integrations SET revoked_at=now() WHERE id=$1")
        .bind(f.provider_id)
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(runtime.authorize_effect().await.is_err());
    runtime
        .emit(
            "cleanup_observation",
            json!({"provider_request_already_finished":true}),
        )
        .await
        .unwrap();
    sqlx::query("UPDATE scheduler_lease SET token=token+1 WHERE singleton")
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(
        runtime
            .emit("cleanup_observation", json!({"stale_worker":true}))
            .await
            .is_err(),
        "revocation must not weaken the execution fence for cleanup"
    );
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn approval_consumption_requires_current_approver_and_original_actor_authority() {
    let f = Fixture::new().await;
    let session = f.session().await;
    let approver = f.actor(f.org_id, "admin", "admin").await;
    let (runtime, run) = runtime(&f, session).await;
    let call = ToolCall {
        id: "current-authority-write".into(),
        name: "write".into(),
        arguments: json!({"path":"app.txt","content":"approved exact content"}),
    };
    let mut message = Message::text("assistant", "");
    message.tool_calls.push(call.clone());
    runtime.save_message(&message).await.unwrap();
    assert!(matches!(
        runtime
            .tool(&call, &CancellationToken::new())
            .await
            .unwrap(),
        ToolAction::AwaitingInput(_)
    ));
    sqlx::query("UPDATE runs SET status='awaiting_input' WHERE id=$1")
        .bind(run)
        .execute(&f.pool)
        .await
        .unwrap();
    let approval: Uuid = sqlx::query_scalar("SELECT id FROM approvals WHERE run_id=$1")
        .bind(run)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let path = format!("/approvals/{approval}/resolve");
    let (status, result) = f
        .request(
            "POST",
            &path,
            Some(&approver.key),
            Some(json!({"approved":true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let row=sqlx::query("SELECT resolved_by,approver_credential_id,approver_membership_id FROM approvals WHERE id=$1").bind(approval).fetch_one(&f.pool).await.unwrap();
    assert_eq!(row.get::<Uuid, _>("resolved_by"), approver.user_id);
    assert_eq!(
        row.get::<Uuid, _>("approver_credential_id"),
        approver.key_id
    );
    assert_eq!(
        row.get::<Uuid, _>("approver_membership_id"),
        approver.membership_id
    );
    sqlx::query("UPDATE api_keys SET revoked_at=now() WHERE id=$1")
        .bind(approver.key_id)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE runs SET status='running' WHERE id=$1")
        .bind(run)
        .execute(&f.pool)
        .await
        .unwrap();
    // Losing the approval response or pausing between approval and consumption
    // does not freeze authority at the time the user clicked Approve.
    match runtime
        .tool(&call, &CancellationToken::new())
        .await
        .unwrap()
    {
        ToolAction::Completed(result) => assert!(
            result.is_error,
            "revoked approval cannot authorize a remote write"
        ),
        _ => panic!("invalidated approval must be completed as an explicit refused action"),
    }
    let journal =
        sqlx::query("SELECT state,checkpoint FROM tool_invocations WHERE run_id=$1 AND call_id=$2")
            .bind(run)
            .bind(&call.id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(journal.get::<String, _>("state"), "completed");
    assert!(
        journal.get::<Option<Value>, _>("checkpoint").is_none(),
        "refusal must not cross into remote dispatch"
    );
    let status: String = sqlx::query_scalar("SELECT status FROM approvals WHERE id=$1")
        .bind(approval)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(status, "expired");
    let results:i64=sqlx::query_scalar("SELECT count(*) FROM events WHERE run_id=$1 AND kind='tool_result' AND data->>'tool_call_id'=$2").bind(run).bind(&call.id).fetch_one(&f.pool).await.unwrap();
    assert_eq!(
        results, 1,
        "one explicit refusal must be durably visible to consumers"
    );
    sqlx::query("UPDATE api_keys SET revoked_at=now() WHERE id=$1")
        .bind(f.actor.key_id)
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(runtime.authorize_effect().await.is_err());
    assert!(
        runtime
            .tool(
                &ToolCall {
                    id: "fresh-write-after-revoke".into(),
                    ..call
                },
                &CancellationToken::new()
            )
            .await
            .is_err()
    );
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn pending_turn_promotes_once_only_after_prior_terminal_and_recovers_same_run() {
    let f = Fixture::new().await;
    let session = f.session().await;
    let (_, first) = f
        .request(
            "POST",
            &format!("/sessions/{session}/messages"),
            Some(&f.key),
            Some(json!({"message":"first turn"})),
        )
        .await;
    let first_run: Uuid = serde_json::from_value(first["run_id"].clone()).unwrap();
    let command = Uuid::new_v4();
    let queued_payload = json!({"message":"queued next turn","command_id":command});
    let (status, queued) = f
        .request(
            "POST",
            &format!("/sessions/{session}/inputs"),
            Some(&f.key),
            Some(queued_payload.clone()),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{queued}");
    let (_, active) = crate::scheduler::claim(&f.state).await.unwrap().unwrap();
    assert_eq!(active.run_id, first_run);
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pending_inputs WHERE session_id=$1 AND status='pending'",
    )
    .bind(session)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        pending, 1,
        "an active turn must not consume its queued successor"
    );
    sqlx::query("UPDATE runs SET status='succeeded' WHERE id=$1")
        .bind(first_run)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE scheduler_lease SET expires_at=now()-interval '1 second',holder=NULL,run_id=NULL",
    )
    .execute(&f.pool)
    .await
    .unwrap();
    let (claimed, next) = crate::scheduler::claim(&f.state).await.unwrap().unwrap();
    assert_eq!(claimed.id, session);
    assert_ne!(next.run_id, first_run);
    let pending: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pending_inputs WHERE session_id=$1 AND status='pending'",
    )
    .bind(session)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(pending, 0);
    let consumed: (String, Uuid) =
        sqlx::query_as("SELECT status,run_id FROM pending_inputs WHERE id=$1")
            .bind(serde_json::from_value::<Uuid>(queued["id"].clone()).unwrap())
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(consumed, ("consumed".into(), next.run_id));
    let user_messages: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM messages WHERE session_id=$1 AND message->>'text'='queued next turn'",
    )
    .bind(session)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(user_messages, 1);
    assert!(crate::scheduler::claim(&f.state).await.unwrap().is_none());
    sqlx::query("UPDATE scheduler_lease SET expires_at=now()-interval '1 second'")
        .execute(&f.pool)
        .await
        .unwrap();
    let (_, recovered) = crate::scheduler::claim(&f.state).await.unwrap().unwrap();
    assert_eq!(recovered.run_id, next.run_id);
    assert!(recovered.token > next.token);
    assert!(next.check().await.is_err());
    recovered.check().await.unwrap();
    let user_messages: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM messages WHERE session_id=$1 AND message->>'text'='queued next turn'",
    )
    .bind(session)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(user_messages, 1);
    let (status, replayed) = f
        .request(
            "POST",
            &format!("/sessions/{session}/inputs"),
            Some(&f.key),
            Some(queued_payload),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(replayed, queued);
    let total_runs: i64 = sqlx::query_scalar("SELECT count(*) FROM runs WHERE session_id=$1")
        .bind(session)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        total_runs, 2,
        "retrying a consumed queue command cannot create a third run"
    );
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn session_read_positions_are_monotonic_private_and_do_not_create_self_unread_activity() {
    let f = Fixture::new().await;
    let viewer = f.actor(f.org_id, "viewer", "read").await;
    let session = f.session().await;
    let read_path = format!("/sessions/{session}/read");
    let (status, initial) = f.request("GET", &read_path, Some(&f.read_key), None).await;
    assert_eq!(status, StatusCode::OK, "{initial}");
    assert_eq!(initial["session_id"], json!(session));
    assert_eq!(initial["position"], "0");
    let head = initial["head"].as_str().unwrap().parse::<i64>().unwrap();
    assert!(
        head > 0,
        "session creation must have a durable session-stream position"
    );
    assert_eq!(initial["unread"], head.to_string());
    let updated_before: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT updated_at FROM sessions WHERE id=$1")
            .bind(session)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let (status, marked) = f
        .request(
            "POST",
            &read_path,
            Some(&f.read_key),
            Some(json!({"position":head.to_string()})),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "read scope can mark its own state: {marked}"
    );
    assert_eq!(marked["position"], head.to_string());
    assert_eq!(marked["unread"], "0");
    let (status, stale) = f
        .request(
            "POST",
            &read_path,
            Some(&f.read_key),
            Some(json!({"position":"0"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stale["position"], head.to_string());
    let (status, _) = f
        .request(
            "POST",
            &read_path,
            Some(&f.read_key),
            Some(json!({"position":(head+1).to_string()})),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "future positions must not erase unread activity that has not committed"
    );
    let (status, other) = f.request("GET", &read_path, Some(&viewer.key), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(other["position"], "0");
    assert_eq!(other["unread"], head.to_string());
    let (status, other) = f
        .request(
            "POST",
            &read_path,
            Some(&viewer.key),
            Some(json!({"position":"0"})),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "viewer may mark only its own read state: {other}"
    );
    let (status, after_marks) = f.request("GET", &read_path, Some(&f.read_key), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(after_marks["head"], head.to_string());
    assert_eq!(after_marks["unread"], "0");
    let updated_after: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT updated_at FROM sessions WHERE id=$1")
            .bind(session)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(
        updated_after, updated_before,
        "marking read cannot reorder the sidebar or create a new self-unread event"
    );
    let (status, renamed) = f
        .request(
            "PATCH",
            &format!("/sessions/{session}"),
            Some(&f.key),
            Some(json!({"title":"Activity advances unread"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    let (_, new_state) = f.request("GET", &read_path, Some(&f.read_key), None).await;
    let new_head = new_state["head"].as_str().unwrap().parse::<i64>().unwrap();
    assert!(new_head > head);
    assert_eq!(new_state["unread"], (new_head - head).to_string());
    let (high, low) = tokio::join!(
        f.request(
            "POST",
            &read_path,
            Some(&f.read_key),
            Some(json!({"position":new_head.to_string()}))
        ),
        f.request(
            "POST",
            &read_path,
            Some(&f.read_key),
            Some(json!({"position":head.to_string()}))
        )
    );
    assert_eq!(high.0, StatusCode::OK, "{}", high.1);
    assert_eq!(low.0, StatusCode::OK, "{}", low.1);
    let (_, final_state) = f.request("GET", &read_path, Some(&f.read_key), None).await;
    assert_eq!(final_state["position"], new_head.to_string());
    assert_eq!(final_state["unread"], "0");
    for (key, expected_position) in [(&f.read_key, new_head), (&viewer.key, 0)] {
        let (status, states) = f
            .request(
                "GET",
                &format!("/sessions/read-state?project_id={}&limit=100", f.project_id),
                Some(key),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{states}");
        let state = states
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["session_id"] == json!(session))
            .unwrap();
        assert_eq!(state["position"], expected_position.to_string());
    }
    // Actual RLS must bind the private read row to both tenant and current user.
    let reused = f.single_runtime().await;
    for user in [f.actor.user_id, viewer.user_id, f.actor.user_id] {
        let mut tx = reused.begin().await.unwrap();
        sqlx::query(
            "SELECT set_config('starkbot.org_id',$1,true),set_config('starkbot.user_id',$2,true)",
        )
        .bind(f.org_id.to_string())
        .bind(user.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
        let visible: Vec<Uuid> =
            sqlx::query_scalar("SELECT user_id FROM session_reads WHERE session_id=$1")
                .bind(session)
                .fetch_all(&mut *tx)
                .await
                .unwrap();
        assert_eq!(visible, vec![user]);
        if user == f.actor.user_id {
            let changed = sqlx::query(
                "UPDATE session_reads SET position=$1 WHERE session_id=$2 AND user_id=$3",
            )
            .bind(new_head)
            .bind(session)
            .bind(viewer.user_id)
            .execute(&mut *tx)
            .await
            .unwrap();
            assert_eq!(
                changed.rows_affected(),
                0,
                "one member cannot mark another member's private read row"
            );
        }
        tx.commit().await.unwrap();
        let unscoped: i64 = sqlx::query_scalar("SELECT count(*) FROM session_reads")
            .fetch_one(&reused)
            .await
            .unwrap();
        assert_eq!(unscoped, 0);
    }
    reused.close().await;
    let foreign = f.organization().await;
    let foreign_actor = f.actor(foreign, "owner", "read").await;
    let (status, _) = f
        .request(
            "GET",
            &format!("/api/v2/orgs/{foreign}/sessions/{session}/read"),
            Some(&foreign_actor.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn project_drafts_need_no_connections_and_directories_isolate_many_sessions() {
    let f = Fixture::new().await;
    sqlx::query("UPDATE org_integrations SET revoked_at=now() WHERE org_id=$1")
        .bind(f.org_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let mut projects = Vec::new();
    for name in ["Draft workspace A", "Draft workspace B"] {
        let (status, project) = f
            .request(
                "POST",
                "/projects",
                Some(&f.key),
                Some(json!({"name":name})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{project}");
        projects.push(serde_json::from_value::<Uuid>(project["id"].clone()).unwrap());
    }
    let requested = json!({"allow_provision":true,"allow_write":true,"allow_shell":true,"allow_publish":true,"allow_public_preview":true});
    let mut ids = Vec::new();
    for project in [projects[0], projects[0], projects[1]] {
        let (status, draft) = f
            .request(
                "POST",
                "/sessions",
                Some(&f.key),
                Some(json!({"project_id":project})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        assert!(draft["provider"].is_null() && draft["model"].is_null());
        assert!(draft["workspace_id"].is_null());
        assert_eq!(draft["repo"], "");
        assert_eq!(
            draft["policy"], requested,
            "store requested permissions, not the restrictive organization intersection"
        );
        ids.push(serde_json::from_value::<Uuid>(draft["id"].clone()).unwrap());
    }
    let (status, missing_config) = f
        .request(
            "POST",
            &format!("/sessions/{}/messages", ids[0]),
            Some(&f.key),
            Some(json!({"message":"hello"})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{missing_config}");
    assert!(missing_config.to_string().contains("provider and model"));
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM runs")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(runs, 0);
    for endpoint in ["/sessions", "/sessions/read-state"] {
        assert_eq!(
            f.request("GET", endpoint, Some(&f.read_key), None).await.0,
            StatusCode::BAD_REQUEST
        );
        for (project, expected) in [(projects[0], &ids[..2]), (projects[1], &ids[2..])] {
            let (status, rows) = f
                .request(
                    "GET",
                    &format!("{endpoint}?project_id={project}"),
                    Some(&f.read_key),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{rows}");
            assert_eq!(rows.as_array().unwrap().len(), expected.len());
            for row in rows.as_array().unwrap() {
                let id = if endpoint == "/sessions" {
                    &row["id"]
                } else {
                    &row["session_id"]
                };
                assert!(expected.contains(&serde_json::from_value::<Uuid>(id.clone()).unwrap()));
            }
        }
        let (status, page) = f
            .request(
                "GET",
                &format!("{endpoint}?project_id={}&limit=1", projects[0]),
                Some(&f.read_key),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let first = &page[0][if endpoint == "/sessions" {
            "id"
        } else {
            "session_id"
        }];
        let (status, next) = f
            .request(
                "GET",
                &format!(
                    "{endpoint}?project_id={}&limit=1&after={}",
                    projects[0],
                    first.as_str().unwrap()
                ),
                Some(&f.read_key),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{next}");
        assert_eq!(next.as_array().unwrap().len(), 1);
        let foreign = f.organization().await;
        let outsider = f.actor(foreign, "owner", "read").await;
        assert_eq!(
            f.request(
                "GET",
                &format!(
                    "/api/v2/orgs/{foreign}{endpoint}?project_id={}",
                    projects[0]
                ),
                Some(&outsider.key),
                None
            )
            .await
            .0,
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        f.request(
            "POST",
            "/sessions",
            Some(&f.key),
            Some(json!({"provider":"openai","model":"test"}))
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        f.request(
            "POST",
            "/sessions",
            Some(&f.key),
            Some(json!({"project_id":projects[0],"repo":"different/repo"}))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let (status, inferred) = f
        .request(
            "POST",
            "/sessions",
            Some(&f.key),
            Some(json!({"project_id":f.project_id})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{inferred}");
    assert_eq!(inferred["repo"], "test/app");
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn draft_initial_model_configuration_is_validated_and_never_rewrites_provider_context() {
    let f = Fixture::new().await;
    let (status, draft) = f
        .request(
            "POST",
            "/sessions",
            Some(&f.key),
            Some(json!({"project_id":f.project_id})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    let path = format!("/sessions/{}", draft["id"].as_str().unwrap());
    for input in [
        json!({"provider":"openai"}),
        json!({"model":"test"}),
        json!({"provider":"other","model":"test"}),
        json!({"provider":"openai","model":"bad model"}),
    ] {
        assert_eq!(
            f.request("PATCH", &path, Some(&f.key), Some(input)).await.0,
            StatusCode::BAD_REQUEST
        );
    }
    let (status, configured) = f
        .request(
            "PATCH",
            &path,
            Some(&f.key),
            Some(json!({"provider":"openai","model":"test-model"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{configured}");
    assert_eq!(configured["provider"], "openai");
    assert_eq!(configured["model"], "test-model");
    assert_eq!(
        f.request(
            "PATCH",
            &path,
            Some(&f.key),
            Some(json!({"provider":"anthropic","model":"other-model"}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let (status, accepted) = f
        .request(
            "POST",
            &format!("{path}/messages"),
            Some(&f.key),
            Some(json!({"message":"configure then send"})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    assert_eq!(
        f.request(
            "PATCH",
            &path,
            Some(&f.key),
            Some(json!({"provider":"openai","model":"new-model"}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let (status, second) = f
        .request(
            "POST",
            "/sessions",
            Some(&f.key),
            Some(json!({"project_id":f.project_id})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    let second_id: Uuid = serde_json::from_value(second["id"].clone()).unwrap();
    sqlx::query("UPDATE sessions SET context=$2 WHERE id=$1")
        .bind(second_id)
        .bind(json!([{"role":"assistant","text":"consumed context"}]))
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        f.request(
            "PATCH",
            &format!("/sessions/{second_id}"),
            Some(&f.key),
            Some(json!({"provider":"openai","model":"test-model"}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn selected_project_rejects_foreign_tasks_and_requested_policy_obeys_live_org_boundary() {
    let f = Fixture::new().await;
    let (_, other) = f
        .request(
            "POST",
            "/projects",
            Some(&f.key),
            Some(json!({"name":"Other task workspace"})),
        )
        .await;
    let board = f
        .command(
            "board.create",
            f.org_id,
            json!({"name":"Tasks","project_id":f.project_id}),
        )
        .await;
    let board_id: Uuid = serde_json::from_value(board["board"]["id"].clone()).unwrap();
    let note = f
        .command("note.create", board_id, json!({"title":"Bound task"}))
        .await;
    let note_id: Uuid = serde_json::from_value(note["note"]["id"].clone()).unwrap();
    assert_eq!(
        f.request(
            "POST",
            "/sessions",
            Some(&f.key),
            Some(json!({"project_id":other["id"],"task_id":note_id}))
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let (status, bound) = f.request("POST", "/sessions", Some(&f.key), Some(json!({"project_id":f.project_id,"task_id":note_id,"provider":"openai","model":"test-model"}))).await;
    assert_eq!(status, StatusCode::CREATED, "{bound}");
    assert_eq!(bound["task_id"], json!(note_id));
    let session: Uuid = serde_json::from_value(bound["id"].clone()).unwrap();
    let (runtime, run) = runtime(&f, session).await;
    let call = ToolCall {
        id: "requested-on-org-denied".into(),
        name: "write".into(),
        arguments: json!({"path":"app.txt","content":"must wait"}),
    };
    assert!(matches!(
        runtime
            .tool(&call, &CancellationToken::new())
            .await
            .unwrap(),
        ToolAction::AwaitingInput(_)
    ));
    let prepared: (String, Option<Value>) = sqlx::query_as(
        "SELECT state,checkpoint FROM tool_invocations WHERE run_id=$1 AND call_id=$2",
    )
    .bind(run)
    .bind(&call.id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(prepared.0, "prepared");
    assert!(prepared.1.is_none());
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM approvals WHERE run_id=$1 AND status='pending'")
            .bind(run)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(
        count, 1,
        "requested ON does not bypass the current organization approval boundary"
    );
    let restrictive = json!({"allow_provision":false,"allow_write":false,"allow_shell":false,"allow_publish":false,"allow_public_preview":false});
    assert_eq!(
        f.request(
            "PATCH",
            &format!("/sessions/{session}"),
            Some(&f.key),
            Some(json!({"policy":restrictive}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn provider_only_runs_pin_exact_funding_and_revocation_cannot_select_replacements() {
    let f = Fixture::new().await;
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
            Some(json!({"name":"Conversation only"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let project_id: Uuid = serde_json::from_value(project["id"].clone()).unwrap();
    let (status, session) = f
        .request(
            "POST",
            "/sessions",
            Some(&f.key),
            Some(json!({"project_id":project_id,"provider":"openai","model":"test-model"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    let session_id: Uuid = serde_json::from_value(session["id"].clone()).unwrap();
    let (status, accepted) = f
        .request(
            "POST",
            &format!("/sessions/{session_id}/messages"),
            Some(&f.key),
            Some(json!({"message":"conversation without remote tools"})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let run_id: Uuid = serde_json::from_value(accepted["run_id"].clone()).unwrap();
    let funding: (Option<Uuid>, Option<i64>, Option<Uuid>, Option<i64>) = sqlx::query_as("SELECT integration_id,integration_version,provider_integration_id,provider_integration_version FROM runs WHERE id=$1")
        .bind(run_id).fetch_one(&f.pool).await.unwrap();
    assert_eq!(funding, (None, None, Some(f.provider_id), Some(1)));
    let (claimed, fence) = crate::scheduler::claim(&f.state).await.unwrap().unwrap();
    let scoped = crate::integrations::state_for_run(&f.state, &claimed, run_id)
        .await
        .unwrap();
    assert!(scoped.executor.is_none() && scoped.buildr.is_none());
    scoped.config.provider("openai", "test-model").unwrap();
    let runtime = RunRuntime::new(scoped, claimed.clone(), fence.clone());
    runtime.authorize_effect().await.unwrap();
    let completion = json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","id":"conversation_reply","role":"assistant","content":[{"type":"output_text","text":"Conversation reached inference without remote compute."}]}],"usage":{"input_tokens":1,"output_tokens":1}}});
    let provider = axum::Router::new().route(
        "/responses",
        axum::routing::post(move || {
            let completion = completion.clone();
            async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    format!("data: {completion}\n\n"),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let provider_origin = format!("http://{}", listener.local_addr().unwrap());
    let provider_server =
        tokio::spawn(async move { axum::serve(listener, provider).await.unwrap() });
    let mut provider = runtime
        .state
        .config
        .provider("openai", "test-model")
        .unwrap();
    provider.base_url = provider_origin;
    let config = starkbot_agent::AgentConfig {
        provider,
        instructions: "Answer the user's conversation. No remote work is requested.".into(),
        max_turns: 4,
        context_bytes: 16_384,
    };
    let outcome = starkbot_agent::run(
        &config,
        &runtime,
        &crate::scheduler::tools_for_run(runtime.state.executor.is_some()),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(outcome.status, starkbot_core::RunStatus::Succeeded);
    assert_eq!(
        outcome.final_text,
        "Conversation reached inference without remote compute."
    );
    let implicit_remote_calls: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tool_invocations WHERE run_id=$1")
            .bind(run_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(
        implicit_remote_calls, 0,
        "a conversation must not require an automatic remote repository read"
    );
    provider_server.abort();
    let _ = provider_server.await;
    let call = ToolCall {
        id: "missing-remote-limits".into(),
        name: "buildr_limits".into(),
        arguments: json!({}),
    };
    match runtime
        .tool(&call, &CancellationToken::new())
        .await
        .unwrap()
    {
        ToolAction::AwaitingInput(message) => {
            assert!(message.contains("Buildr connection") && message.contains("no host command"))
        }
        _ => panic!("missing remote dependency must produce an actionable pause, never success"),
    }
    sqlx::query("UPDATE org_integrations SET revoked_at=NULL WHERE id=$1")
        .bind(f.buildr_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let still_unfunded = crate::integrations::state_for_run(&f.state, &claimed, run_id)
        .await
        .unwrap();
    assert!(
        still_unfunded.executor.is_none(),
        "recovery cannot silently adopt newly available funding"
    );
    let (status, new_session) = f
        .request(
            "POST",
            "/sessions",
            Some(&f.key),
            Some(json!({"project_id":project_id,"provider":"openai","model":"test-model"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{new_session}");
    let (status, new_run) = f
        .request(
            "POST",
            &format!("/sessions/{}/messages", new_session["id"].as_str().unwrap()),
            Some(&f.key),
            Some(json!({"message":"pin available funding"})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{new_run}");
    let pinned: Option<Uuid> =
        sqlx::query_scalar("SELECT integration_id FROM projects WHERE id=$1")
            .bind(project_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(pinned, Some(f.buildr_id));
    let new_run_id: Uuid = serde_json::from_value(new_run["run_id"].clone()).unwrap();
    let pinned_run: Option<Uuid> =
        sqlx::query_scalar("SELECT integration_id FROM runs WHERE id=$1")
            .bind(new_run_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(pinned_run, pinned);
    sqlx::query("UPDATE org_integrations SET revoked_at=now() WHERE id=$1")
        .bind(f.buildr_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let remote_replacement = Uuid::new_v4();
    let remote_secret = crate::integrations::encrypt_secret(
        &f.state,
        f.org_id,
        remote_replacement,
        "buildr",
        "bsk_test_server_secret_1234567890",
    )
    .unwrap();
    sqlx::query("INSERT INTO org_integrations(id,org_id,kind,name,secret_ciphertext,metadata,created_by) SELECT $2,org_id,kind,'Replacement Buildr',$3,metadata,created_by FROM org_integrations WHERE id=$1")
        .bind(f.buildr_id).bind(remote_replacement).bind(remote_secret).execute(&f.pool).await.unwrap();
    let session_record: starkbot_core::Session = serde_json::from_value(new_session).unwrap();
    assert!(
        crate::integrations::state_for_session(&f.state, &session_record)
            .await
            .is_err(),
        "explicit revoked project Buildr never falls back to another credential"
    );
    assert!(
        crate::integrations::state_for_run(&f.state, &session_record, new_run_id)
            .await
            .is_err(),
        "funded run retains its revoked exact Buildr binding"
    );
    sqlx::query("UPDATE org_integrations SET revoked_at=now() WHERE id=$1")
        .bind(f.provider_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let replacement = Uuid::new_v4();
    let secret = crate::integrations::encrypt_secret(
        &f.state,
        f.org_id,
        replacement,
        "openai",
        "sk-test_server_secret_1234567890",
    )
    .unwrap();
    sqlx::query("INSERT INTO org_integrations(id,org_id,kind,name,secret_ciphertext,metadata,created_by) SELECT $2,org_id,kind,'Replacement provider',$3,metadata,created_by FROM org_integrations WHERE id=$1")
        .bind(f.provider_id).bind(replacement).bind(secret).execute(&f.pool).await.unwrap();
    let mut tx = store::tenant_tx(&f.runtime, f.org_id).await.unwrap();
    assert!(
        !store::run_authorized(&mut tx, run_id).await.unwrap(),
        "revoked explicit provider cannot be substituted"
    );
    tx.commit().await.unwrap();
    assert!(
        crate::integrations::state_for_run(&f.state, &claimed, run_id)
            .await
            .is_err()
    );
    f.cleanup().await;
}

type CursorSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct CursorServer(tokio::task::JoinHandle<()>);
impl Drop for CursorServer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn cursor_frame(socket: &mut CursorSocket) -> Value {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            match socket.next().await.expect("cursor consumer ended").unwrap() {
                Message::Text(text) => return serde_json::from_str(&text).unwrap(),
                Message::Ping(data) => socket.send(Message::Pong(data)).await.unwrap(),
                Message::Close(close) => panic!("unexpected cursor consumer close: {close:?}"),
                _ => {}
            }
        }
    })
    .await
    .expect("bounded wait for cursor consumer frame")
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_security_session_read_is_private_to_http_not_shared_replay_or_subscription() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

    let f = Fixture::new().await;
    let viewer = f.actor(f.org_id, "viewer", "read").await;
    let session = f.session().await;
    let path = format!("/sessions/{session}/read");
    let (_, initial) = f.request("GET", &path, Some(&f.read_key), None).await;
    let session_head = initial["head"].as_str().unwrap().parse::<i64>().unwrap();
    assert!(session_head > 0);
    let updated_before: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT updated_at FROM sessions WHERE id=$1")
            .bind(session)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let org_head: i64 = sqlx::query_scalar(
        "SELECT position FROM realtime_heads WHERE org_id=$1 AND stream='org' AND resource_id=$1",
    )
    .bind(f.org_id)
    .fetch_optional(&f.pool)
    .await
    .unwrap()
    .unwrap_or(0);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = f.router.clone();
    let _server = CursorServer(tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    }));
    let mut request = format!("ws://{address}/api/v2/orgs/{}/realtime", f.org_id)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", viewer.key).parse().unwrap(),
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(cursor_frame(&mut socket).await["type"], "hello");
    socket
        .send(Message::Text(
            json!({"type":"subscribe","stream":"org","resource_id":f.org_id,"after":org_head.to_string()})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    assert_eq!(cursor_frame(&mut socket).await["type"], "subscribed");

    let (status, marked) = f
        .request(
            "POST",
            &path,
            Some(&f.read_key),
            Some(json!({"position":session_head.to_string()})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{marked}");
    assert_eq!(marked["position"], session_head.to_string());
    assert_eq!(marked["unread"], "0");
    let (_, own) = f.request("GET", &path, Some(&f.read_key), None).await;
    assert_eq!(
        own, marked,
        "a new HTTP request must recover the durable marker"
    );
    let (_, other) = f.request("GET", &path, Some(&viewer.key), None).await;
    assert_eq!(other["position"], "0");
    assert_eq!(other["unread"], session_head.to_string());
    assert_eq!(own["head"], session_head.to_string());
    let updated_after: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT updated_at FROM sessions WHERE id=$1")
            .bind(session)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(updated_after, updated_before);

    // A later public event is a deterministic barrier: the subscription must
    // traverse every committed position before it, without an absence timeout.
    let created = f
        .command(
            "channel.create",
            f.org_id,
            json!({"name":"Cursor privacy barrier"}),
        )
        .await;
    let channel = created["channel"]["id"].clone();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let frame = cursor_frame(&mut socket).await;
            assert_ne!(frame["type"], "error", "{frame}");
            assert_ne!(frame["type"], "resync_required", "{frame}");
            if frame["type"] == "event" {
                assert_ne!(
                    frame["event"]["kind"], "session.read",
                    "same-org viewers must not observe another actor's read activity: {frame}"
                );
                if frame["event"]["data"]["channel"]["id"] == channel {
                    break;
                }
            }
        }
    })
    .await
    .expect("subscription must reach the public barrier");

    // Exercise the same durable replay reader under B's actual restricted role.
    let mut tx = f.runtime.begin().await.unwrap();
    sqlx::query(
        "SELECT set_config('starkbot.org_id',$1,true),set_config('starkbot.user_id',$2,true)",
    )
    .bind(f.org_id.to_string())
    .bind(viewer.user_id.to_string())
    .execute(&mut *tx)
    .await
    .unwrap();
    let replay = crate::realtime::read_events(&mut tx, f.org_id, "org", f.org_id, org_head, 100)
        .await
        .unwrap();
    assert!(!replay.resync_required);
    assert!(
        replay
            .events
            .iter()
            .all(|event| event["kind"] != "session.read")
    );
    assert!(
        replay
            .events
            .iter()
            .any(|event| event["data"]["channel"]["id"] == channel)
    );
    tx.commit().await.unwrap();
    drop(socket);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_security_historical_session_reads_force_resnapshot_without_transcript_loss() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

    let f = Fixture::new().await;
    let viewer = f.actor(f.org_id, "viewer", "read").await;
    let session = f.session().await;
    let run = Uuid::new_v4();
    f.running_run(session, run, 1).await;
    let journal = json!({"role":"user","text":"Durable transcript survives replay cleanup"});
    sqlx::query(
        "INSERT INTO messages(org_id,user_id,session_id,run_id,message) VALUES($1,$2,$3,$4,$5)",
    )
    .bind(f.org_id)
    .bind(f.actor.user_id)
    .bind(session)
    .bind(run)
    .bind(&journal)
    .execute(&f.pool)
    .await
    .unwrap();
    let read_path = format!("/sessions/{session}/read");
    let (_, initial) = f.request("GET", &read_path, Some(&f.read_key), None).await;
    let (status, marked) = f
        .request(
            "POST",
            &read_path,
            Some(&f.read_key),
            Some(json!({"position":initial["head"]})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{marked}");
    let session_before: Value =
        sqlx::query_scalar("SELECT to_jsonb(s) FROM sessions s WHERE id=$1")
            .bind(session)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    let session_events_before: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(e) FROM realtime_events e WHERE org_id=$1 AND stream='session' AND resource_id=$2 ORDER BY position",
    )
    .bind(f.org_id)
    .bind(session)
    .fetch_all(&f.pool)
    .await
    .unwrap();

    let foreign_affected = f.organization().await;
    let unaffected_org = f.organization().await;
    let mut tx = f.pool.begin().await.unwrap();
    let unaffected = crate::realtime::emit(
        &mut tx,
        unaffected_org,
        "org",
        unaffected_org,
        "test.unaffected",
        json!({"preserve":"another organization's public event"}),
    )
    .await
    .unwrap();
    let unrelated_resource = Uuid::new_v4();
    let unrelated = crate::realtime::emit(
        &mut tx,
        f.org_id,
        "channel",
        unrelated_resource,
        "test.unrelated",
        json!({"preserve":"another stream"}),
    )
    .await
    .unwrap();
    let mut affected = Vec::new();
    let mut deleted_ids = Vec::new();
    for org in [f.org_id, foreign_affected] {
        let mut last_private = 0;
        // Include public events between disclosures: pruning only private rows
        // would create holes and make otherwise-current subscriptions gap-loop.
        for kind in [
            "test.public_before",
            "session.read",
            "test.public_between",
            "session.read",
        ] {
            let event = crate::realtime::emit(
                &mut tx,
                org,
                "org",
                org,
                kind,
                json!({"session_id":session,"user_id":f.actor.user_id,"position":"1"}),
            )
            .await
            .unwrap();
            deleted_ids.push(serde_json::from_value::<Uuid>(event["id"].clone()).unwrap());
            if kind == "session.read" {
                last_private = event["position"].as_str().unwrap().parse::<i64>().unwrap();
            }
        }
        let later = crate::realtime::emit(
            &mut tx,
            org,
            "org",
            org,
            "test.public_after",
            json!({"preserve":"public suffix"}),
        )
        .await
        .unwrap();
        affected.push((org, last_private, later));
    }
    // Both published and pending outbox rows must disappear with the prefix.
    sqlx::query("UPDATE realtime_outbox SET published_at=now() WHERE event_id=$1")
        .bind(deleted_ids[1])
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let mut migration = f.pool.begin().await.unwrap();
    sqlx::raw_sql(include_str!("../migrations/0007_private_read_privacy.sql"))
        .execute(&mut *migration)
        .await
        .unwrap();
    migration.commit().await.unwrap();
    let private_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM realtime_events WHERE stream='org' AND kind='session.read'",
    )
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        private_events, 0,
        "cleanup must cover every affected organization"
    );
    let deleted_outbox: i64 =
        sqlx::query_scalar("SELECT count(*) FROM realtime_outbox WHERE event_id=ANY($1)")
            .bind(&deleted_ids)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(deleted_outbox, 0);
    for event in [&unaffected, &unrelated, &affected[0].2, &affected[1].2] {
        let preserved: Value = sqlx::query_scalar("SELECT data FROM realtime_events WHERE id=$1")
            .bind(serde_json::from_value::<Uuid>(event["id"].clone()).unwrap())
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(preserved, event["data"]);
        let outbox: i64 =
            sqlx::query_scalar("SELECT count(*) FROM realtime_outbox WHERE event_id=$1")
                .bind(serde_json::from_value::<Uuid>(event["id"].clone()).unwrap())
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(outbox, 1);
    }
    for (org, last_private, later) in &affected {
        let (head, floor): (i64, i64) = sqlx::query_as(
            "SELECT position,replay_floor FROM realtime_heads WHERE org_id=$1 AND stream='org' AND resource_id=$1",
        )
        .bind(org)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(head.to_string(), later["position"].as_str().unwrap());
        assert_eq!(floor, last_private + 1);
        let mut replay_tx = f.runtime.begin().await.unwrap();
        sqlx::query(
            "SELECT set_config('starkbot.org_id',$1,true),set_config('starkbot.user_id',$2,true)",
        )
        .bind(org.to_string())
        .bind(viewer.user_id.to_string())
        .execute(&mut *replay_tx)
        .await
        .unwrap();
        let stale = crate::realtime::read_events(&mut replay_tx, *org, "org", *org, 0, 100)
            .await
            .unwrap();
        assert!(stale.resync_required);
        assert!(stale.events.is_empty());
        assert_eq!(stale.replay_floor, floor);
        let suffix =
            crate::realtime::read_events(&mut replay_tx, *org, "org", *org, *last_private, 100)
                .await
                .unwrap();
        assert!(!suffix.resync_required);
        assert_eq!(suffix.events.len(), 1);
        for field in ["id", "position", "kind", "data"] {
            assert_eq!(suffix.events[0][field], later[field]);
        }
        replay_tx.commit().await.unwrap();
    }
    let session_after: Value = sqlx::query_scalar("SELECT to_jsonb(s) FROM sessions s WHERE id=$1")
        .bind(session)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(session_after, session_before);
    let session_events_after: Vec<Value> = sqlx::query_scalar(
        "SELECT to_jsonb(e) FROM realtime_events e WHERE org_id=$1 AND stream='session' AND resource_id=$2 ORDER BY position",
    )
    .bind(f.org_id)
    .bind(session)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert_eq!(session_events_after, session_events_before);
    let journal_after: Vec<Value> =
        sqlx::query_scalar("SELECT message FROM messages WHERE session_id=$1 ORDER BY id")
            .bind(session)
            .fetch_all(&f.pool)
            .await
            .unwrap();
    assert_eq!(journal_after, vec![journal]);
    let (_, own) = f.request("GET", &read_path, Some(&f.read_key), None).await;
    assert_eq!(own, marked);
    assert_eq!(own["unread"], "0");
    let (_, other) = f.request("GET", &read_path, Some(&viewer.key), None).await;
    assert_eq!(other["position"], "0");

    // The actual subscription protocol tells a stale viewer to resnapshot and
    // supports resubscribing at its supplied head without repeating the gap.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = f.router.clone();
    let _server = CursorServer(tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    }));
    let mut request = format!("ws://{address}/api/v2/orgs/{}/realtime", f.org_id)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", viewer.key).parse().unwrap(),
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(cursor_frame(&mut socket).await["type"], "hello");
    socket
        .send(Message::Text(
            json!({"type":"subscribe","stream":"org","resource_id":f.org_id,"after":"0"})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    assert_eq!(cursor_frame(&mut socket).await["type"], "subscribed");
    let resync = cursor_frame(&mut socket).await;
    assert_eq!(resync["type"], "resync_required", "{resync}");
    assert_eq!(resync["position"], affected[0].2["position"]);
    assert_eq!(resync["replay_floor"], (affected[0].1 + 1).to_string());
    let snapshot_path = resync["snapshot_url"].as_str().unwrap();
    let (status, snapshot) = f
        .request("GET", snapshot_path, Some(&viewer.key), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{snapshot}");
    assert!(snapshot["channels"].is_array());
    socket
        .send(Message::Text(
            json!({"type":"subscribe","stream":"org","resource_id":f.org_id,"after":resync["position"]})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    assert_eq!(cursor_frame(&mut socket).await["type"], "subscribed");
    let created = f
        .command(
            "channel.create",
            f.org_id,
            json!({"name":"After privacy resnapshot"}),
        )
        .await;
    let resumed = cursor_frame(&mut socket).await;
    assert_eq!(resumed["type"], "event", "{resumed}");
    assert_eq!(resumed["event"]["kind"], "org.channel_created");
    assert_eq!(
        resumed["event"]["data"]["channel"]["id"],
        created["channel"]["id"]
    );
    drop(socket);
    f.cleanup().await;
}
