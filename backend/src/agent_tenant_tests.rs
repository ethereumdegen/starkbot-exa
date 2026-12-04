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
            project_id: f.project_id,
            run_id: run,
            holder,
            token: 1,
        },
    );
    (runtime, run)
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn fresh_funded_sessions_chat_without_reads_and_request_provisioning_approval() {
    let f = Fixture::new().await;
    for coding in [false, true] {
        let session = f.session().await;
        let (runtime, run) = runtime(&f, session).await;
        runtime
            .save_message(&Message::text(
                "user",
                if coding { "Create an app" } else { "Hello" },
            ))
            .await
            .unwrap();
        let output = if coding {
            json!([{"type":"function_call","call_id":"create_app","name":"workspace_create","arguments":"{\"name\":\"App\"}"}])
        } else {
            json!([{"type":"message","id":"greeting","role":"assistant","content":[{"type":"output_text","text":"Hello! How can I help?"}]}])
        };
        let completion = json!({"type":"response.completed","response":{"status":"completed","output":output,"usage":{"input_tokens":1,"output_tokens":1}}});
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
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, provider).await.unwrap() });
        let mut provider = runtime.state.config.provider("openai", "test-model").unwrap();
        provider.base_url = origin;
        let outcome = starkbot_agent::run(
            &starkbot_agent::AgentConfig {
                provider,
                instructions: "Answer the user or request workspace_create for coding.".into(),
                max_turns: 4,
                context_bytes: 262_144,
            },
            &runtime,
            &crate::scheduler::tools_for_run(true, starkbot_core::SessionMode::Default),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        server.abort();
        let _ = server.await;
        let reads: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM tool_invocations WHERE run_id=$1 AND call->>'name'='read'",
        )
        .bind(run)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(reads, 0, "unbound sessions must not bootstrap repository reads");
        if coding {
            assert_eq!(outcome.status, starkbot_core::RunStatus::AwaitingInput);
            let approval: Value = sqlx::query_scalar(
                "SELECT tool_call FROM approvals WHERE run_id=$1 AND status='pending'",
            )
            .bind(run)
            .fetch_one(&f.pool)
            .await
            .unwrap();
            assert_eq!(approval["name"], "workspace_create");
            let workspace: Option<Uuid> =
                sqlx::query_scalar("SELECT workspace_id FROM sessions WHERE id=$1")
                    .bind(session)
                    .fetch_one(&f.pool)
                    .await
                    .unwrap();
            assert_eq!(workspace, None, "approval must precede provisioning");
        } else {
            assert_eq!(outcome.status, starkbot_core::RunStatus::Succeeded);
        }
        sqlx::query("UPDATE runs SET status=$2 WHERE id=$1")
            .bind(run)
            .bind(if coding { "awaiting_input" } else { "succeeded" })
            .execute(&f.pool)
            .await
            .unwrap();
    }
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn member_turn_admission_does_not_deadlock_project_admin_revocation() {
    let f = Fixture::new().await;
    let member = f.actor(f.project_id, "member", "control").await;
    let session_id = f.session().await;
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1")
        .bind(session_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let session = store::session(&row).unwrap();
    let principal = crate::auth::Principal {
        project_id: f.project_id,
        user_id: member.user_id,
        membership_id: member.membership_id,
        membership_version: 1,
        credential_id: member.key_id,
        credential_kind: "api_key".into(),
        role: "member".into(),
        scope: "control".into(),
    };
    let admin = crate::auth::Principal {
        user_id: f.actor.user_id,
        membership_id: f.actor.membership_id,
        credential_id: f.actor.key_id,
        role: "admin".into(),
        scope: "admin".into(),
        ..principal.clone()
    };
    // Establish the real production ordering without sleeps: admission holds the
    // member authority lock before membership mutation takes the project lock.
    let mut admission_tx = principal.transaction(&f.state).await.unwrap();
    crate::integrations::execution_allowed(&mut admission_tx, f.project_id)
        .await
        .unwrap();
    let mut revocation_tx = admin.membership_transaction(&f.state).await.unwrap();
    let membership_id = member.membership_id;
    let project_id = f.project_id;
    let admission = async move {
        let run = store::insert_run(&mut admission_tx, &session, &principal, None).await?;
        admission_tx.commit().await?;
        Ok::<_, anyhow::Error>(run)
    };
    let revocation = async move {
        sqlx::query("SELECT id FROM project_memberships WHERE id=$1 AND project_id=$2 FOR UPDATE")
            .bind(membership_id)
            .bind(project_id)
            .fetch_one(&mut *revocation_tx)
            .await?;
        sqlx::query("UPDATE project_memberships SET status='removed',version=version+1 WHERE id=$1 AND project_id=$2")
            .bind(membership_id).bind(project_id).execute(&mut *revocation_tx).await?;
        sqlx::query("UPDATE api_keys SET revoked_at=COALESCE(revoked_at,now()) WHERE project_id=$1 AND membership_id=$2")
            .bind(project_id).bind(membership_id).execute(&mut *revocation_tx).await?;
        revocation_tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    };
    let (admitted, revoked) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(admission, revocation)
    })
    .await
    .expect("turn admission and project member revocation must both finish");
    let run = admitted.expect("turn admission must not deadlock with member revocation");
    revoked.expect("project member revocation must not deadlock with turn admission");
    let mut tx = store::tenant_tx(&f.runtime, project_id).await.unwrap();
    assert!(
        !store::run_authorized(&mut tx, run).await.unwrap(),
        "a turn admitted before member revocation must lose execution authority"
    );
    tx.rollback().await.unwrap();
    admin.refresh(&f.state).await.unwrap().admin().unwrap();
    f.cleanup().await;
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
    let contributor = f.actor(f.project_id, "member", "control").await;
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
    sqlx::query("INSERT INTO tool_invocations(project_id,run_id,call_id,call,digest,permission,state,fence) VALUES($1,$2,$3,$4,$5,'write','indeterminate',1)").bind(f.project_id)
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
    sqlx::query("UPDATE project_integrations SET revoked_at=now() WHERE id=$1")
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
    let approver = f.actor(f.project_id, "admin", "admin").await;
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
    let viewer = f.actor(f.project_id, "viewer", "read").await;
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
            .request("GET", "/sessions/read-state?limit=100", Some(key), None)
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
            "SELECT set_config('app.project_id',$1,true),set_config('app.user_id',$2,true)",
        )
        .bind(f.project_id.to_string())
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
    let foreign = f.project().await;
    let foreign_actor = f.actor(foreign, "admin", "read").await;
    let (status, _) = f
        .request(
            "GET",
            &format!("/api/v2/projects/{foreign}/sessions/{session}/read"),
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
    let mut projects = Vec::new();
    for name in ["Draft workspace A", "Draft workspace B"] {
        let (status, project) = f
            .browser(
                &f.actor,
                "POST",
                "/api/v2/projects",
                Some(json!({"name":name})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{project}");
        projects.push(serde_json::from_value::<Uuid>(project["id"].clone()).unwrap());
    }
    let requested = json!({"allow_provision":true,"allow_write":true,"allow_shell":true,"allow_publish":true,"allow_public_preview":true});
    let mut ids = Vec::new();
    for (project, input) in [
        (projects[0], json!({})),
        (projects[0], json!({"provider":null,"model":null})),
        (projects[1], json!({})),
    ] {
        let (status, draft) = f
            .browser(
                &f.actor,
                "POST",
                &format!("/api/v2/projects/{project}/sessions"),
                Some(input),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{draft}");
        assert_eq!(draft["project_id"], json!(project));
        assert_eq!(draft["provider"], "openai");
        assert_eq!(draft["model"], "gpt-6-luna");
        assert!(draft["workspace_id"].is_null());
        assert!(draft.get("repo").is_none() && draft.get("branch").is_none());
        assert_eq!(draft["policy"], requested);
        ids.push(serde_json::from_value::<Uuid>(draft["id"].clone()).unwrap());
    }
    let (status, missing_config) = f
        .browser(
            &f.actor,
            "POST",
            &format!(
                "/api/v2/projects/{}/sessions/{}/messages",
                projects[0], ids[0]
            ),
            Some(json!({"message":"hello"})),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{missing_config}");
    assert!(
        missing_config
            .to_string()
            .contains("provider integration is missing")
    );
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM runs")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(runs, 0);
    for endpoint in ["/sessions", "/sessions/read-state"] {
        for (project, expected) in [(projects[0], &ids[..2]), (projects[1], &ids[2..])] {
            let (status, rows) = f
                .browser(
                    &f.actor,
                    "GET",
                    &format!("/api/v2/projects/{project}{endpoint}"),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{rows}");
            assert_eq!(rows.as_array().unwrap().len(), expected.len());
            for row in rows.as_array().unwrap() {
                let id = &row[if endpoint == "/sessions" {
                    "id"
                } else {
                    "session_id"
                }];
                assert!(expected.contains(&serde_json::from_value::<Uuid>(id.clone()).unwrap()));
            }
        }
        let (status, page) = f
            .browser(
                &f.actor,
                "GET",
                &format!("/api/v2/projects/{}{endpoint}?limit=1", projects[0]),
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
            .browser(
                &f.actor,
                "GET",
                &format!(
                    "/api/v2/projects/{}{endpoint}?limit=1&after={}",
                    projects[0],
                    first.as_str().unwrap()
                ),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{next}");
        assert_eq!(next.as_array().unwrap().len(), 1);
        assert_ne!(
            &next[0][if endpoint == "/sessions" {
                "id"
            } else {
                "session_id"
            }],
            first
        );
        let (status, outside_scope) = f
            .request(
                "GET",
                &format!("/api/v2/projects/{}{endpoint}", projects[0]),
                Some(&f.key),
                None,
            )
            .await;
        assert!(
            matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
            "{outside_scope}"
        );
    }
    assert_eq!(
        f.browser(
            &f.actor,
            "GET",
            &format!("/api/v2/projects/{}/sessions/{}", projects[1], ids[0]),
            None
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        f.request(
            "POST",
            "/sessions",
            Some(&f.key),
            Some(json!({"project_id":projects[0]}))
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY,
        "the path is the only create-session tenant binding"
    );
    assert_eq!(
        f.request(
            "POST",
            "/sessions",
            Some(&f.key),
            Some(json!({"repo":"different/repo"}))
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY,
        "sessions cannot pin a repository"
    );
    let (status, inferred) = f
        .request("POST", "/sessions", Some(&f.key), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{inferred}");
    assert_eq!(inferred["project_id"], json!(f.project_id));
    assert!(inferred["workspace_id"].is_null());
    assert_eq!(inferred["provider"], "openai");
    assert_eq!(inferred["model"], "gpt-6-luna");
    let (status, explicit_nulls) = f
        .request(
            "POST",
            "/sessions",
            Some(&f.key),
            Some(json!({"provider":null,"model":null})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{explicit_nulls}");
    assert_eq!(explicit_nulls["provider"], "openai");
    assert_eq!(explicit_nulls["model"], "gpt-6-luna");
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn model_changes_before_first_run_are_validated_and_never_rewrite_provider_context() {
    let f = Fixture::new().await;
    let (status, draft) = f
        .request("POST", "/sessions", Some(&f.key), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{draft}");
    assert_eq!(draft["provider"], "openai");
    assert_eq!(draft["model"], "gpt-6-luna");
    let path = format!("/sessions/{}", draft["id"].as_str().unwrap());
    let draft_id: Uuid = serde_json::from_value(draft["id"].clone()).unwrap();
    let head_before: i64 = sqlx::query_scalar("SELECT position FROM realtime_heads WHERE project_id=$1 AND stream='session' AND resource_id=$2")
        .bind(f.project_id).bind(draft_id).fetch_one(&f.pool).await.unwrap();
    for input in [
        json!({"provider":"openai"}),
        json!({"model":"test"}),
        json!({"provider":"other","model":"test"}),
        json!({"provider":"openai","model":"bad model"}),
        json!({"provider":"openai","model":"sk-test_credential_1234567890"}),
    ] {
        let (status, rejected) = f.request("PATCH", &path, Some(&f.key), Some(input)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{rejected}");
        assert!(
            !rejected
                .to_string()
                .contains("sk-test_credential_1234567890")
        );
    }
    let (_, unchanged) = f.request("GET", &path, Some(&f.key), None).await;
    assert_eq!(unchanged["provider"], "openai");
    assert_eq!(unchanged["model"], "gpt-6-luna");
    let stored_model: Option<String> = sqlx::query_scalar("SELECT model FROM sessions WHERE id=$1")
        .bind(draft_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        stored_model.as_deref(),
        Some("gpt-6-luna"),
        "protected identifiers must never replace the saved default"
    );
    let head_after: i64 = sqlx::query_scalar("SELECT position FROM realtime_heads WHERE project_id=$1 AND stream='session' AND resource_id=$2")
        .bind(f.project_id).bind(draft_id).fetch_one(&f.pool).await.unwrap();
    assert_eq!(
        head_after, head_before,
        "rejected bindings must never be emitted"
    );
    assert_eq!(
        f.request(
            "PATCH",
            &path,
            Some(&f.key),
            Some(json!({"project_id":Uuid::new_v4()}))
        )
        .await
        .0,
        StatusCode::UNPROCESSABLE_ENTITY,
        "session project authority cannot be rebound"
    );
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
    let (status, changed_provider) = f
        .request(
            "PATCH",
            &path,
            Some(&f.key),
            Some(json!({"provider":"anthropic","model":"other-model"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed_provider}");
    assert_eq!(changed_provider["provider"], "anthropic");
    assert_eq!(changed_provider["model"], "other-model");
    let (status, reconfigured) = f
        .request(
            "PATCH",
            &path,
            Some(&f.key),
            Some(json!({"provider":"openai","model":"test-model"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{reconfigured}");
    assert_eq!(reconfigured["provider"], "openai");
    assert_eq!(reconfigured["model"], "test-model");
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
    let run_id: Uuid = serde_json::from_value(accepted["run_id"].clone()).unwrap();
    sqlx::query("UPDATE runs SET status='succeeded' WHERE id=$1")
        .bind(run_id)
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        f.request(
            "PATCH",
            &path,
            Some(&f.key),
            Some(json!({"provider":"anthropic","model":"another-model"})),
        )
        .await
        .0,
        StatusCode::CONFLICT,
        "terminal runs still permanently lock the provider binding"
    );
    let (_, locked) = f.request("GET", &path, Some(&f.key), None).await;
    assert_eq!(locked["provider"], "openai");
    assert_eq!(locked["model"], "test-model");
    let (status, second) = f
        .request("POST", "/sessions", Some(&f.key), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    let second_id: Uuid = serde_json::from_value(second["id"].clone()).unwrap();
    // Existing null drafts are read without migration, then configured by explicit action.
    sqlx::query("UPDATE sessions SET provider=NULL,model=NULL WHERE id=$1")
        .bind(second_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let second_path = format!("/sessions/{second_id}");
    let (_, legacy) = f.request("GET", &second_path, Some(&f.key), None).await;
    assert!(legacy["provider"].is_null() && legacy["model"].is_null());
    let (status, configured_legacy) = f
        .request(
            "PATCH",
            &second_path,
            Some(&f.key),
            Some(json!({"provider":"openai","model":"gpt-6-luna"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{configured_legacy}");
    assert_eq!(configured_legacy["model"], "gpt-6-luna");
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
    let stored = sqlx::query("SELECT provider,model,context FROM sessions WHERE id=$1")
        .bind(second_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(stored.get::<String, _>("provider"), "openai");
    assert_eq!(stored.get::<String, _>("model"), "gpt-6-luna");
    assert_eq!(
        stored.get::<Value, _>("context"),
        json!([{"role":"assistant","text":"consumed context"}])
    );
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn model_catalog_is_project_readable_secret_free_and_not_a_funding_fallback() {
    let f = Fixture::new().await;
    let expected = json!({
        "default_provider":"openai",
        "default_model":"gpt-6-luna",
        "providers":[
            {
                "id":"openai","name":"OpenAI","configured":true,
                "models":[
                    {"id":"gpt-6-luna","name":"GPT-6 Luna"},
                    {"id":"gpt-6.2-sol","name":"GPT-6.2 Sol"},
                    {"id":"gpt-6.2-astra","name":"GPT-6.2 Astra"}
                ]
            },
            {
                "id":"anthropic","name":"Anthropic","configured":false,
                "models":[
                    {"id":"claude-sonnet-5-5","name":"Claude Sonnet 5.5"},
                    {"id":"claude-opus-5-5","name":"Claude Opus 5.5"},
                    {"id":"claude-haiku-5-5","name":"Claude Haiku 5.5"}
                ]
            }
        ]
    });
    let (status, catalog) = f.request("GET", "/models", Some(&f.read_key), None).await;
    assert_eq!(status, StatusCode::OK, "{catalog}");
    assert_eq!(
        catalog, expected,
        "the DTO contains only curated public model metadata"
    );
    let viewer = f.actor(f.project_id, "viewer", "read").await;
    let (status, browser_catalog) = f.browser(&viewer, "GET", "/models", None).await;
    assert_eq!(status, StatusCode::OK, "{browser_catalog}");
    assert_eq!(browser_catalog, expected);
    assert_eq!(
        f.request("GET", "/models", None, None).await.0,
        StatusCode::UNAUTHORIZED
    );

    let foreign = f.project().await;
    let foreign_actor = f.actor(foreign, "viewer", "read").await;
    let foreign_path = format!("/api/v2/projects/{foreign}/models");
    let (status, mut disconnected) = f
        .request("GET", &foreign_path, Some(&foreign_actor.key), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{disconnected}");
    let mut expected_disconnected = expected.clone();
    expected_disconnected["providers"][0]["configured"] = json!(false);
    assert_eq!(disconnected, expected_disconnected);
    assert!(
        matches!(
            f.request("GET", &foreign_path, Some(&f.key), None).await.0,
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
        ),
        "project-bound keys cannot inspect another project's connection flags"
    );
    let foreign_integration = Uuid::new_v4();
    let secret = "sk-ant-test_catalog_credential_1234567890";
    let ciphertext = crate::integrations::encrypt_secret(
        &f.state,
        foreign,
        foreign_integration,
        "anthropic",
        secret,
    )
    .unwrap();
    sqlx::query("INSERT INTO project_integrations(id,project_id,kind,name,secret_ciphertext,metadata,created_by) VALUES($1,$2,'anthropic','Private connection',$3,$4,$5)")
        .bind(foreign_integration)
        .bind(foreign)
        .bind(&ciphertext)
        .bind(json!({"private_marker":"not_catalog_metadata"}))
        .bind(foreign_actor.user_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let (status, connected_foreign) = f
        .request("GET", &foreign_path, Some(&foreign_actor.key), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{connected_foreign}");
    disconnected["providers"][1]["configured"] = json!(true);
    assert_eq!(connected_foreign, disconnected);
    let serialized = connected_foreign.to_string();
    for private in [
        secret,
        ciphertext.as_str(),
        "Private connection",
        "not_catalog_metadata",
    ] {
        assert!(!serialized.contains(private));
    }
    assert_eq!(
        f.request("GET", "/models", Some(&f.read_key), None).await.1,
        expected,
        "another project's saved integration never configures this project"
    );
    let (status, revoked) = f
        .request(
            "DELETE",
            &format!("/integrations/{}", f.provider_id),
            Some(&f.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{revoked}");
    let (status, revoked_catalog) = f.request("GET", "/models", Some(&f.read_key), None).await;
    assert_eq!(status, StatusCode::OK, "{revoked_catalog}");
    assert_eq!(revoked_catalog, expected_disconnected);
    let (status, session) = f
        .request("POST", "/sessions", Some(&f.key), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{session}");
    let (status, rejected) = f
        .request(
            "POST",
            &format!("/sessions/{}/messages", session["id"].as_str().unwrap()),
            Some(&f.key),
            Some(json!({"message":"server keys and another project must not fund this run"})),
        )
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{rejected}");
    let run_count: i64 = sqlx::query_scalar("SELECT count(*) FROM runs")
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(run_count, 0);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn selected_project_rejects_foreign_tasks_and_requested_policy_obeys_live_project_boundary() {
    let f = Fixture::new().await;
    let other = f.project().await;
    let outsider = f.actor(other, "admin", "control").await;
    let board = f
        .command("board.create", f.project_id, json!({"name":"Tasks"}))
        .await;
    let board_id: Uuid = serde_json::from_value(board["board"]["id"].clone()).unwrap();
    let note = f
        .command("note.create", board_id, json!({"title":"Bound task"}))
        .await;
    let note_id: Uuid = serde_json::from_value(note["note"]["id"].clone()).unwrap();
    assert_eq!(
        f.request(
            "POST",
            &format!("/api/v2/projects/{other}/sessions"),
            Some(&outsider.key),
            Some(json!({"task_id":note_id}))
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    let (status, bound) = f
        .request(
            "POST",
            "/sessions",
            Some(&f.key),
            Some(json!({"task_id":note_id,"provider":"openai","model":"test-model"})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{bound}");
    assert_eq!(bound["task_id"], json!(note_id));
    let session: Uuid = serde_json::from_value(bound["id"].clone()).unwrap();
    let (runtime, run) = runtime(&f, session).await;
    let call = ToolCall {
        id: "requested-on-project-denied".into(),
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
        "requested ON does not bypass the current project approval boundary"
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
        &crate::scheduler::tools_for_run(
            runtime.state.executor.is_some(),
            starkbot_core::SessionMode::Default,
        ),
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
    sqlx::query("UPDATE project_integrations SET revoked_at=NULL WHERE id=$1")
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
            Some(json!({"provider":"openai","model":"test-model"})),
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
    let new_run_id: Uuid = serde_json::from_value(new_run["run_id"].clone()).unwrap();
    let pinned_run: Option<Uuid> =
        sqlx::query_scalar("SELECT integration_id FROM runs WHERE id=$1")
            .bind(new_run_id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(pinned_run, Some(f.buildr_id));
    let session_record: starkbot_core::Session = serde_json::from_value(new_session).unwrap();
    sqlx::query("UPDATE project_integrations SET revoked_at=now() WHERE id=$1")
        .bind(f.provider_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let cleanup = crate::integrations::state_for_remote_run(&f.state, &session_record, new_run_id)
        .await
        .unwrap();
    assert!(
        cleanup.buildr.is_some(),
        "provider revocation must not prevent exact-funded remote observation"
    );
    assert!(
        crate::integrations::state_for_run(&f.state, &session_record, new_run_id)
            .await
            .is_err()
    );
    sqlx::query("UPDATE project_integrations SET revoked_at=NULL WHERE id=$1")
        .bind(f.provider_id)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE project_integrations SET revoked_at=now() WHERE id=$1")
        .bind(f.buildr_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let remote_replacement = Uuid::new_v4();
    let remote_secret = crate::integrations::encrypt_secret(
        &f.state,
        f.project_id,
        remote_replacement,
        "buildr",
        "bsk_test_server_secret_1234567890",
    )
    .unwrap();
    sqlx::query("INSERT INTO project_integrations(id,project_id,kind,name,secret_ciphertext,metadata,created_by) SELECT $2,project_id,kind,'Replacement Buildr',$3,metadata,created_by FROM project_integrations WHERE id=$1")
        .bind(f.buildr_id).bind(remote_replacement).bind(remote_secret).execute(&f.pool).await.unwrap();
    let new_turn = crate::integrations::state_for_session(&f.state, &session_record)
        .await
        .unwrap();
    assert!(
        new_turn.executor.is_some(),
        "new turns may select the current active Buildr connection"
    );
    assert!(
        crate::integrations::state_for_run(&f.state, &session_record, new_run_id)
            .await
            .is_err(),
        "funded run retains its revoked exact Buildr binding"
    );
    assert!(
        crate::integrations::state_for_remote_run(&f.state, &session_record, new_run_id)
            .await
            .is_err(),
        "remote reconciliation cannot adopt replacement Buildr funding"
    );
    sqlx::query("UPDATE project_integrations SET revoked_at=now() WHERE id=$1")
        .bind(f.provider_id)
        .execute(&f.pool)
        .await
        .unwrap();
    let replacement = Uuid::new_v4();
    let secret = crate::integrations::encrypt_secret(
        &f.state,
        f.project_id,
        replacement,
        "openai",
        "sk-test_server_secret_1234567890",
    )
    .unwrap();
    sqlx::query("INSERT INTO project_integrations(id,project_id,kind,name,secret_ciphertext,metadata,created_by) SELECT $2,project_id,kind,'Replacement provider',$3,metadata,created_by FROM project_integrations WHERE id=$1")
        .bind(f.provider_id).bind(replacement).bind(secret).execute(&f.pool).await.unwrap();
    let mut tx = store::tenant_tx(&f.runtime, f.project_id).await.unwrap();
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
    let viewer = f.actor(f.project_id, "viewer", "read").await;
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
    let project_head: i64 = sqlx::query_scalar(
        "SELECT position FROM realtime_heads WHERE project_id=$1 AND stream='project' AND resource_id=$1",
    )
    .bind(f.project_id)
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
    let mut request = format!("ws://{address}/api/v2/projects/{}/realtime", f.project_id)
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
            json!({"type":"subscribe","stream":"project","resource_id":f.project_id,"after":project_head.to_string()})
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
            f.project_id,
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
                    "same-project viewers must not observe another actor's read activity: {frame}"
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
    sqlx::query("SELECT set_config('app.project_id',$1,true),set_config('app.user_id',$2,true)")
        .bind(f.project_id.to_string())
        .bind(viewer.user_id.to_string())
        .execute(&mut *tx)
        .await
        .unwrap();
    let replay = crate::realtime::read_events(
        &mut tx,
        f.project_id,
        "project",
        f.project_id,
        project_head,
        100,
    )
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
