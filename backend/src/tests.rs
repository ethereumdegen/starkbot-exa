//! Real PostgreSQL consumer and execution-safety coverage.
//! Explicit invocation: TEST_DATABASE_URL=... cargo test -p starkbot-backend -- --include-ignored.
//! The URL must identify a dedicated test cluster with CREATEDB/CREATEROLE privileges.
#[path = "agent_tenant_tests.rs"]
mod agent_tenant_tests;
#[path = "collaboration_tests.rs"]
mod collaboration_tests;
#[path = "organization_tests.rs"]
mod organization_tests;
#[path = "realtime_tests.rs"]
mod realtime_tests;
#[path = "test_support.rs"]
mod test_support;
use crate::store::{self, Fence};
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use sqlx::Row;
use starkbot_agent::{Runtime, ToolAction};
use starkbot_core::{Message, Policy, ToolCall};
use test_support::{Fixture, config};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use uuid::Uuid;

#[tokio::test]
async fn health_distinguishes_live_process_from_unavailable_database() {
    let router = crate::routes(crate::AppState::from_config(config()));
    for (path, expected) in [
        ("/health/live", StatusCode::OK),
        ("/health/ready", StatusCode::SERVICE_UNAVAILABLE),
    ] {
        let response = router
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_http_auth_isolation_queue_replay_and_release() {
    let f = Fixture::new().await;
    assert_eq!(
        f.request(
            "GET",
            &format!("/sessions?project_id={}", f.project_id),
            None,
            None
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        f.request(
            "POST",
            "/sessions",
            Some(&f.read_key),
            Some(json!({"repo":"test/app","provider":"openai","model":"test","project_id":f.project_id}))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.request(
            "POST",
            "/sessions",
            Some(&f.key),
            Some(json!({"repo":"test/app","provider":"openai","model":"x".repeat(129),"project_id":f.project_id}))
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let session = f.session().await;
    let foreign = Uuid::new_v4();
    let foreign_org = f.organization().await;
    let foreign_actor = f.actor(foreign_org, "owner", "admin").await;
    sqlx::query("INSERT INTO sessions(id,org_id,user_id,repo,provider,model,policy,context) VALUES($1,$2,$3,'test/private','openai','test','{}','[]')")
        .bind(foreign).bind(foreign_org).bind(foreign_actor.user_id).execute(&f.pool).await.unwrap();
    assert_eq!(
        f.request("GET", &format!("/sessions/{foreign}"), Some(&f.key), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    let workspace = Uuid::new_v4();
    sqlx::query("UPDATE sessions SET workspace_id=$2 WHERE id=$1")
        .bind(session)
        .bind(workspace)
        .execute(&f.pool)
        .await
        .unwrap();
    let path = format!("/sessions/{session}/messages");
    let (status, accepted) = f
        .request(
            "POST",
            &path,
            Some(&f.key),
            Some(json!({"message":"inspect app"})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let run: Uuid = serde_json::from_value(accepted["run_id"].clone()).unwrap();
    assert_eq!(
        f.request(
            "POST",
            &path,
            Some(&f.key),
            Some(json!({"message":"second run"}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let release = format!("/sessions/{session}/release-workspace");
    for status in ["queued", "running", "awaiting_input"] {
        sqlx::query("UPDATE runs SET status=$2 WHERE id=$1")
            .bind(run)
            .bind(status)
            .execute(&f.pool)
            .await
            .unwrap();
        assert_eq!(
            f.request("POST", &release, Some(&f.key), None).await.0,
            StatusCode::CONFLICT
        );
    }
    assert_eq!(
        f.request(
            "POST",
            &format!("/runs/{run}/cancel"),
            Some(&f.read_key),
            None
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        f.request("POST", &format!("/runs/{run}/cancel"), Some(&f.key), None)
            .await
            .1["status"],
        "cancelled"
    );
    let (status, session_body) = f.request("POST", &release, Some(&f.key), None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(session_body["workspace_id"].is_null());
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_log WHERE resource_id=$1 AND action='workspace_released'",
    )
    .bind(session)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(audited, 1);
    let (_, trace) = f
        .request(
            "GET",
            &format!("/runs/{run}/trace?limit=1"),
            Some(&f.key),
            None,
        )
        .await;
    assert_eq!(trace.as_array().unwrap().len(), 1);
    let after = trace[0]["id"].as_i64().unwrap();
    let (status, replay) = f
        .request(
            "GET",
            &format!("/runs/{run}/events?after={after}"),
            Some(&f.key),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let replay = replay["raw"].as_str().unwrap();
    assert!(replay.contains("event: run_end") || replay.contains("event:run_end"));
    assert!(!replay.contains("inspect app"));
    sqlx::query("UPDATE api_keys SET revoked_at=now() WHERE key_hash=$1")
        .bind(crate::auth::key_hash(&f.key))
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        f.request(
            "GET",
            &format!("/sessions?project_id={}", f.project_id),
            Some(&f.key),
            None
        )
        .await
        .0,
        StatusCode::UNAUTHORIZED
    );
    f.cleanup().await;
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_approval_denial_is_durable_and_bound_to_same_run() {
    let f = Fixture::new().await;
    let session = f.session().await;
    let (_, accepted) = f
        .request(
            "POST",
            &format!("/sessions/{session}/messages"),
            Some(&f.key),
            Some(json!({"message":"change file"})),
        )
        .await;
    let run: Uuid = serde_json::from_value(accepted["run_id"].clone()).unwrap();
    let holder = Uuid::new_v4();
    sqlx::query("UPDATE runs SET status='running',fence=1 WHERE id=$1")
        .bind(run)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE scheduler_lease SET holder=$1,token=1,run_id=$2,expires_at=now()+interval '1 minute'").bind(holder).bind(run).execute(&f.pool).await.unwrap();
    let session_row = sqlx::query("SELECT * FROM sessions WHERE id=$1")
        .bind(session)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let runtime = crate::runtime::RunRuntime::new(
        f.state.clone(),
        store::session(&session_row).unwrap(),
        Fence {
            org_id: f.org_id,
            pool: f.pool.clone(),
            run_id: run,
            holder,
            token: 1,
        },
    );
    let call = ToolCall {
        id: "write-1".into(),
        name: "write".into(),
        arguments: json!({"path":"src/app.txt","content":"changed"}),
    };
    let mut assistant = Message::text("assistant", "");
    assistant.tool_calls.push(call.clone());
    runtime.save_message(&assistant).await.unwrap();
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
    let (_, approvals) = f
        .request("GET", &format!("/runs/{run}/approvals"), Some(&f.key), None)
        .await;
    let approval = approvals[0]["id"].as_str().unwrap();
    assert_eq!(
        f.request(
            "POST",
            &format!("/runs/{run}/steer"),
            Some(&f.key),
            Some(json!({"message":"skip approval"}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        f.request(
            "POST",
            &format!("/approvals/{approval}/resolve"),
            Some(&f.read_key),
            Some(json!({"approved":false}))
        )
        .await
        .0,
        StatusCode::FORBIDDEN
    );
    let (status, result) = f
        .request(
            "POST",
            &format!("/approvals/{approval}/resolve"),
            Some(&f.key),
            Some(json!({"approved":false})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["id"], json!(run));
    assert_eq!(result["status"], "queued");
    let tool: Value = sqlx::query_scalar(
        "SELECT message FROM messages WHERE run_id=$1 AND message->>'role'='tool'",
    )
    .bind(run)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(tool["tool_call_id"], "write-1");
    assert_eq!(tool["is_error"], true);
    let state: String = sqlx::query_scalar(
        "SELECT state FROM tool_invocations WHERE run_id=$1 AND call_id='write-1'",
    )
    .bind(run)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(state, "completed");
    assert_eq!(
        f.request(
            "POST",
            &format!("/approvals/{approval}/resolve"),
            Some(&f.key),
            Some(json!({"approved":true}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    f.cleanup().await;
}
#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_fencing_redaction_and_unknown_mutation_recovery() {
    let f = Fixture::new().await;
    let session = f.session().await;
    let run = Uuid::new_v4();
    let holder = Uuid::new_v4();
    f.running_run(session, run, 3).await;
    sqlx::query("UPDATE scheduler_lease SET holder=$1,token=3,run_id=$2,expires_at=now()+interval '1 minute'").bind(holder).bind(run).execute(&f.pool).await.unwrap();
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1")
        .bind(session)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let mut session = store::session(&row).unwrap();
    session.policy = Policy {
        allow_write: true,
        ..Policy::default()
    };
    let runtime = crate::runtime::RunRuntime::new(
        f.state.clone(),
        session,
        Fence {
            org_id: f.org_id,
            pool: f.pool.clone(),
            run_id: run,
            holder,
            token: 3,
        },
    );
    runtime.emit("text_delta",json!({"text":"key sk-test_server_secret_1234567890 and bsk_foreign_secret_1234567890"})).await.unwrap();
    let (_, trace) = f
        .request("GET", &format!("/runs/{run}/trace"), Some(&f.key), None)
        .await;
    assert!(!trace.to_string().contains("secret_1234567890"));
    assert!(trace.to_string().contains("REDACTED"));
    runtime.flush_text().await.unwrap();
    for text in ["sk-test_", "server_secret_", "1234567890 "] {
        runtime
            .emit("text_delta", json!({"text":text}))
            .await
            .unwrap();
    }
    runtime.flush_text().await.unwrap();
    let (_, trace) = f
        .request("GET", &format!("/runs/{run}/trace"), Some(&f.key), None)
        .await;
    assert!(!trace.to_string().contains("secret_1234567890"));
    let cached = ToolCall {
        id: "parent:child:cached-read".into(),
        name: "read".into(),
        arguments: json!({"path":"cached.txt"}),
    };
    let result =
        starkbot_core::ToolResult::success(json!({"text":"previously checkpointed evidence"}));
    let checkpoint =
        json!({"tool_call_id":cached.id,"phase":"completed","workspace_id":null,"result":result});
    sqlx::query("INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,checkpoint,fence) VALUES($1,$2,$3,$4,'read','started',$5,2)").bind(run).bind(&cached.id).bind(serde_json::to_value(&cached).unwrap()).bind(store::digest(&serde_json::to_value(&cached).unwrap()).unwrap()).bind(checkpoint).execute(&f.pool).await.unwrap();
    match runtime
        .tool(&cached, &CancellationToken::new())
        .await
        .unwrap()
    {
        ToolAction::Completed(result) => {
            assert_eq!(result.content["text"], "previously checkpointed evidence")
        }
        _ => panic!("completed checkpoint must not dispatch remote work"),
    }
    let kinds: Vec<String> = sqlx::query_scalar(
        "SELECT kind FROM events WHERE run_id=$1 AND data->>'tool_call_id'=$2 ORDER BY id",
    )
    .bind(run)
    .bind(&cached.id)
    .fetch_all(&f.pool)
    .await
    .unwrap();
    assert!(kinds.contains(&"task_tool_start".into()));
    assert!(kinds.contains(&"task_tool_result".into()));
    assert!(!kinds.contains(&"tool_result".into()));
    let call = ToolCall {
        id: "lost-write".into(),
        name: "write".into(),
        arguments: json!({"path":"lost.txt","content":"must never replay"}),
    };
    sqlx::query("INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,fence) VALUES($1,$2,$3,$4,'write','started',2)").bind(run).bind(&call.id).bind(serde_json::to_value(&call).unwrap()).bind(store::digest(&serde_json::to_value(&call).unwrap()).unwrap()).execute(&f.pool).await.unwrap();
    assert!(matches!(
        runtime
            .tool(&call, &CancellationToken::new())
            .await
            .unwrap(),
        ToolAction::AwaitingInput(_)
    ));
    let state: String =
        sqlx::query_scalar("SELECT state FROM tool_invocations WHERE run_id=$1 AND call_id=$2")
            .bind(run)
            .bind(&call.id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(state, "indeterminate");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE run_id=$1")
        .bind(run)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE scheduler_lease SET token=4 WHERE singleton")
        .execute(&f.pool)
        .await
        .unwrap();
    assert!(runtime.emit("turn_end", json!({})).await.is_err());
    assert!(
        runtime
            .save_message(&Message::text("assistant", "stale"))
            .await
            .is_err()
    );
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE run_id=$1")
        .bind(run)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(count, after);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_terminal_orphans_cannot_cross_into_new_run_journal() {
    let f = Fixture::new().await;
    for (terminal, journal_state) in [
        ("cancelled", "indeterminate"),
        ("failed", "indeterminate"),
        ("cancelled", "prepared"),
    ] {
        let session = f.session().await;
        let (_, accepted) = f
            .request(
                "POST",
                &format!("/sessions/{session}/messages"),
                Some(&f.key),
                Some(json!({"message":"first task"})),
            )
            .await;
        let old: Uuid = serde_json::from_value(accepted["run_id"].clone()).unwrap();
        let call = ToolCall {
            id: format!("orphan-{terminal}-{journal_state}"),
            name: "write".into(),
            arguments: json!({"path":"file.txt","content":"must not repeat"}),
        };
        let mut assistant = Message::text("assistant", "");
        assistant.tool_calls.push(call.clone());
        let message = serde_json::to_value(assistant).unwrap();
        sqlx::query("INSERT INTO messages(session_id,run_id,message) VALUES($1,$2,$3)")
            .bind(session)
            .bind(old)
            .bind(&message)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE sessions SET context=context||$2::jsonb WHERE id=$1")
            .bind(session)
            .bind(json!([message]))
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,fence) VALUES($1,$2,$3,$4,'write',$5,1)").bind(old).bind(&call.id).bind(serde_json::to_value(&call).unwrap()).bind(store::digest(&serde_json::to_value(&call).unwrap()).unwrap()).bind(journal_state).execute(&f.pool).await.unwrap();
        if terminal == "cancelled" {
            sqlx::query("UPDATE runs SET status='awaiting_input' WHERE id=$1")
                .bind(old)
                .execute(&f.pool)
                .await
                .unwrap();
            assert_eq!(
                f.request("POST", &format!("/runs/{old}/cancel"), Some(&f.key), None)
                    .await
                    .1["status"],
                "cancelled"
            );
        } else {
            sqlx::query("UPDATE runs SET status='failed' WHERE id=$1")
                .bind(old)
                .execute(&f.pool)
                .await
                .unwrap();
        }
        let (status, next) = f
            .request(
                "POST",
                &format!("/sessions/{session}/messages"),
                Some(&f.key),
                Some(json!({"message":"inspect remote state; do not repeat the prior mutation"})),
            )
            .await;
        let uncertain = journal_state == "indeterminate";
        assert_eq!(
            status,
            if uncertain {
                StatusCode::CONFLICT
            } else {
                StatusCode::ACCEPTED
            },
            "{next}"
        );
        let result: Value = sqlx::query_scalar(
            "SELECT message FROM messages WHERE run_id=$1 AND message->>'tool_call_id'=$2",
        )
        .bind(old)
        .bind(&call.id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
        assert_eq!(result["is_error"], true);
        assert!(result["text"].as_str().unwrap().contains(if uncertain {
            "interrupted_remote_unknown"
        } else {
            "cancelled_before_dispatch"
        }));
        let copied:i64=sqlx::query_scalar("SELECT count(*) FROM tool_invocations i JOIN runs r ON r.id=i.run_id WHERE r.session_id=$1 AND i.run_id<>$2 AND i.call_id=$3").bind(session).bind(old).bind(&call.id).fetch_one(&f.pool).await.unwrap();
        assert_eq!(copied, 0);
        let context: Value = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1")
            .bind(session)
            .fetch_one(&f.pool)
            .await
            .unwrap();
        let context: Vec<Message> = serde_json::from_value(context).unwrap();
        assert!(
            context
                .iter()
                .any(|m| m.tool_call_id.as_deref() == Some(call.id.as_str()))
        );
        if uncertain {
            assert_eq!(
                f.request(
                    "POST",
                    &format!("/sessions/{session}/release-workspace"),
                    Some(&f.key),
                    None
                )
                .await
                .0,
                StatusCode::CONFLICT
            );
        }
    }
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_root_lease_serializes_workers_and_fences_recovery() {
    let f = Fixture::new().await;
    for _ in 0..2 {
        let session = f.session().await;
        assert_eq!(
            f.request(
                "POST",
                &format!("/sessions/{session}/messages"),
                Some(&f.key),
                Some(json!({"message":"queued task"}))
            )
            .await
            .0,
            StatusCode::ACCEPTED
        );
    }
    let (_, first) = crate::scheduler::claim(&f.state).await.unwrap().unwrap();
    assert!(crate::scheduler::claim(&f.state).await.unwrap().is_none());
    sqlx::query("UPDATE scheduler_lease SET expires_at=now()-interval '1 second'")
        .execute(&f.pool)
        .await
        .unwrap();
    let (_, recovered) = crate::scheduler::claim(&f.state).await.unwrap().unwrap();
    assert_eq!(first.run_id, recovered.run_id);
    assert!(recovered.token > first.token);
    assert!(first.check().await.is_err());
    recovered.check().await.unwrap();
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_expired_approval_records_denial_and_changed_binding_is_rejected() {
    let f = Fixture::new().await;
    let session = f.session().await;
    let (_, accepted) = f
        .request(
            "POST",
            &format!("/sessions/{session}/messages"),
            Some(&f.key),
            Some(json!({"message":"request exact write"})),
        )
        .await;
    let run: Uuid = serde_json::from_value(accepted["run_id"].clone()).unwrap();
    let call = ToolCall {
        id: "expiring-write".into(),
        name: "write".into(),
        arguments: json!({"path":"file","content":"text"}),
    };
    let mut binding_tx = f.pool.begin().await.unwrap();
    let branch: Option<String> = sqlx::query_scalar("SELECT branch FROM sessions WHERE id=$1")
        .bind(session)
        .fetch_one(&mut *binding_tx)
        .await
        .unwrap();
    let binding = store::approval_binding(
        &mut binding_tx,
        run,
        &starkbot_core::ToolContext {
            session_id: session,
            run_id: run,
            repo: "test/app".into(),
            workspace_id: None,
            branch,
        },
    )
    .await
    .unwrap();
    binding_tx.commit().await.unwrap();
    let approval = Uuid::new_v4();
    let mut assistant = Message::text("assistant", "");
    assistant.tool_calls.push(call.clone());
    let message = serde_json::to_value(assistant).unwrap();
    sqlx::query("INSERT INTO messages(session_id,run_id,message) VALUES($1,$2,$3)")
        .bind(session)
        .bind(run)
        .bind(&message)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET context=context||$2::jsonb WHERE id=$1")
        .bind(session)
        .bind(json!([message]))
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,fence) VALUES($1,$2,$3,$4,'write','prepared',1)").bind(run).bind(&call.id).bind(serde_json::to_value(&call).unwrap()).bind(store::digest(&serde_json::to_value(&call).unwrap()).unwrap()).execute(&f.pool).await.unwrap();
    sqlx::query("INSERT INTO approvals(id,run_id,call_id,tool_call,digest,binding,status,expires_at) VALUES($1,$2,$3,$4,$5,$6,'pending',now()+interval '1 minute')").bind(approval).bind(run).bind(&call.id).bind(serde_json::to_value(&call).unwrap()).bind(store::digest(&json!({"call":call,"binding":binding})).unwrap()).bind(binding).execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE runs SET status='awaiting_input' WHERE id=$1")
        .bind(run)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE sessions SET workspace_id=$2 WHERE id=$1")
        .bind(session)
        .bind(Uuid::new_v4())
        .execute(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        f.request(
            "POST",
            &format!("/approvals/{approval}/resolve"),
            Some(&f.key),
            Some(json!({"approved":true}))
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    sqlx::query("UPDATE sessions SET workspace_id=NULL WHERE id=$1")
        .bind(session)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE approvals SET expires_at=now()-interval '1 second' WHERE id=$1")
        .bind(approval)
        .execute(&f.pool)
        .await
        .unwrap();
    let (status, run) = f
        .request(
            "POST",
            &format!("/approvals/{approval}/resolve"),
            Some(&f.key),
            Some(json!({"approved":true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(run["status"], "queued");
    let status: String = sqlx::query_scalar("SELECT status FROM approvals WHERE id=$1")
        .bind(approval)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(status, "expired");
    let result:Value=sqlx::query_scalar("SELECT message FROM messages WHERE session_id=$1 AND message->>'tool_call_id'='expiring-write'").bind(session).fetch_one(&f.pool).await.unwrap();
    assert_eq!(result["is_error"], true);
    assert!(result["text"].as_str().unwrap().contains("expired"));
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_reconciliation_requires_real_terminal_exit_before_release() {
    reconciliation_case(false).await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_proven_no_launch_clears_fence_without_fabricating_exit() {
    reconciliation_case(true).await;
}

async fn reconciliation_case(no_start: bool) {
    use axum::{Json, routing::get};
    use std::sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    };
    let mut f = Fixture::new().await;
    let session = f.session().await;
    let workspace = Uuid::new_v4();
    let job = Uuid::new_v4();
    let remote_owner = Uuid::new_v4();
    let exit = Arc::new(AtomicI64::new(-1));
    let observed = exit.clone();
    let remote=Router::new()
        .route("/api/v1/whoami",get(move||async move{Json(json!({"sub":remote_owner}))}))
        .route(&format!("/api/v1/workspaces/{workspace}"),get(move||async move{Json(json!({"id":workspace,"user_id":remote_owner,"status":"ready","repo_full_name":"test/app"}))}))
        .route(&format!("/api/v1/workspaces/{workspace}/repos"),get(||async{Json(json!([{"repo_full_name":"test/app","dir":"repo"}]))}))
        .route(&format!("/api/v1/workspaces/{workspace}/exec"),axum::routing::post(||async{Json(json!({"exit_code":0,"output":json!({"ok":true,"data":{"root":"/workspace/repo","repo":"test/app","branch":"starkbot/fixture"}}).to_string()}))}))
        .route(&format!("/api/v1/workspaces/{workspace}/runs/{job}"),get(move||{let observed=observed.clone();async move{let code=observed.load(Ordering::SeqCst);Json(json!({"id":job,"workspace_id":workspace,"status":if code==0{"succeeded"}else{"failed"},"exit_code":if code==256{None}else{Some(code)},"disposition":if code==0{"process_exited"}else if code==256{"not_started"}else{"indeterminate"},"tracking_state":if code==0||code==256{"complete"}else{"stopped"},"stdout":"independent observed output"}))}}));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, remote).await.unwrap();
    });
    f.controller_origin(&format!("http://{address}")).await;
    sqlx::query("UPDATE sessions SET workspace_id=$2 WHERE id=$1")
        .bind(session)
        .bind(workspace)
        .execute(&f.pool)
        .await
        .unwrap();
    let (_, accepted) = f
        .request(
            "POST",
            &format!("/sessions/{session}/messages"),
            Some(&f.key),
            Some(json!({"message":"start remote job"})),
        )
        .await;
    let run: Uuid = serde_json::from_value(accepted["run_id"].clone()).unwrap();
    let call = ToolCall {
        id: "unknown-job".into(),
        name: "build".into(),
        arguments: json!({"cmd":"build"}),
    };
    let mut assistant = Message::text("assistant", "");
    assistant.tool_calls.push(call.clone());
    let unknown = starkbot_core::ToolResult {
        content: json!({"remote_cancelled":false,"remote_exit_observed":false}),
        is_error: true,
        remote_job_id: Some(job.to_string()),
        disposition: Some("cancelled_remote_running".into()),
    };
    let mut tool = Message::text("tool", serde_json::to_string(&unknown).unwrap());
    tool.tool_call_id = Some(call.id.clone());
    tool.is_error = true;
    for message in [&assistant, &tool] {
        let value = serde_json::to_value(message).unwrap();
        sqlx::query("INSERT INTO messages(session_id,run_id,message) VALUES($1,$2,$3)")
            .bind(session)
            .bind(run)
            .bind(&value)
            .execute(&f.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE sessions SET context=context||$2::jsonb WHERE id=$1")
            .bind(session)
            .bind(json!([value]))
            .execute(&f.pool)
            .await
            .unwrap();
    }
    let checkpoint = json!({"tool_call_id":call.id,"workspace_id":workspace,"phase":"completed","result":unknown});
    sqlx::query("INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,checkpoint,result,fence) VALUES($1,$2,$3,$4,'shell','indeterminate',$5,$6,1)").bind(run).bind(&call.id).bind(serde_json::to_value(&call).unwrap()).bind(store::digest(&serde_json::to_value(&call).unwrap()).unwrap()).bind(checkpoint).bind(serde_json::to_value(&unknown).unwrap()).execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE runs SET status='cancelled',remote_job=$2 WHERE id=$1")
        .bind(run)
        .bind(json!({"job_id":job,"workspace_id":workspace,"phase":"unknown","result":unknown}))
        .execute(&f.pool)
        .await
        .unwrap();
    let release = format!("/sessions/{session}/release-workspace");
    let reconcile = format!("/runs/{run}/reconcile");
    assert_eq!(
        f.request("POST", &release, Some(&f.key), None).await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        f.request("POST", &reconcile, Some(&f.read_key), None)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, observation) = f.request("POST", &reconcile, Some(&f.key), None).await;
    assert_eq!(status, StatusCode::OK, "{observation}");
    assert_eq!(
        f.request("POST", &release, Some(&f.key), None).await.0,
        StatusCode::CONFLICT,
        "failed exit -1 does not prove termination"
    );
    exit.store(if no_start { 256 } else { 0 }, Ordering::SeqCst);
    let resolved_disposition = if no_start {
        "remote_not_started"
    } else {
        "remote_finished"
    };
    let (status, result) = f.request("POST", &reconcile, Some(&f.key), None).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert_eq!(
        result["status"], "cancelled",
        "reconciliation must not requeue or restart the root"
    );
    assert_eq!(
        result["remote_job"]["result"]["disposition"],
        resolved_disposition
    );
    let original: Value = sqlx::query_scalar(
        "SELECT message FROM messages WHERE run_id=$1 AND message->>'tool_call_id'=$2",
    )
    .bind(run)
    .bind(&call.id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert!(
        original["text"]
            .as_str()
            .unwrap()
            .contains("cancelled_remote_running"),
        "full transcript must retain original uncertainty"
    );
    let active: Value = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1")
        .bind(session)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let active: Vec<Message> = serde_json::from_value(active).unwrap();
    let active = active
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some(call.id.as_str()))
        .unwrap();
    let active: starkbot_core::ToolResult = serde_json::from_str(&active.text).unwrap();
    assert_eq!(active.disposition.as_deref(), Some(resolved_disposition));
    assert_eq!(
        active.content["exit_code"],
        if no_start { Value::Null } else { json!(0) }
    );
    assert_eq!(
        f.request("POST", &release, Some(&f.key), None).await.0,
        StatusCode::OK
    );
    server.abort();
    let _ = server.await;
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_shutdown_preserves_pending_known_job_for_same_call_recovery() {
    let f = Fixture::new().await;
    let session = f.session().await;
    let workspace = Uuid::new_v4();
    let job = Uuid::new_v4();
    let run = Uuid::new_v4();
    let holder = Uuid::new_v4();
    sqlx::query("UPDATE sessions SET workspace_id=$2 WHERE id=$1")
        .bind(session)
        .bind(workspace)
        .execute(&f.pool)
        .await
        .unwrap();
    f.running_run(session, run, 1).await;
    sqlx::query("UPDATE scheduler_lease SET holder=$1,token=1,run_id=$2,expires_at=now()+interval '1 minute'").bind(holder).bind(run).execute(&f.pool).await.unwrap();
    let call = ToolCall {
        id: "restart-job".into(),
        name: "build".into(),
        arguments: json!({"cmd":"build"}),
    };
    let checkpoint = json!({"tool_call_id":call.id,"workspace_id":workspace,"job_id":job,"kind":"build","phase":"polling"});
    sqlx::query("INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,checkpoint,fence) VALUES($1,$2,$3,$4,'shell','started',$5,1)").bind(run).bind(&call.id).bind(serde_json::to_value(&call).unwrap()).bind(store::digest(&serde_json::to_value(&call).unwrap()).unwrap()).bind(checkpoint).execute(&f.pool).await.unwrap();
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1")
        .bind(session)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let runtime = crate::runtime::RunRuntime::new(
        f.state.clone(),
        store::session(&row).unwrap(),
        Fence {
            org_id: f.org_id,
            pool: f.pool.clone(),
            run_id: run,
            holder,
            token: 1,
        },
    );
    f.state.shutdown.cancel();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(runtime.tool(&call, &cancelled).await.is_err());
    let pending:Value=sqlx::query_scalar("SELECT checkpoint FROM tool_invocations WHERE run_id=$1 AND call_id=$2 AND state='started' AND result IS NULL").bind(run).bind(&call.id).fetch_one(&f.pool).await.unwrap();
    assert_eq!(pending["job_id"], json!(job));
    assert_eq!(pending["phase"], "polling");
    let paired: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM messages WHERE run_id=$1 AND message->>'tool_call_id'=$2",
    )
    .bind(run)
    .bind(&call.id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(
        paired, 0,
        "server shutdown must not save a user-cancellation tool result"
    );
    let mut partial = Message::text("assistant", "interrupted response");
    partial.provider_data = Some(json!({"incomplete":true,"cancelled":true}));
    assert!(runtime.save_message(&partial).await.is_err());
    let partials: i64 = sqlx::query_scalar("SELECT count(*) FROM messages WHERE run_id=$1 AND message->'provider_data'->>'incomplete'='true'")
        .bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(
        partials, 0,
        "shutdown must not persist a terminal provider-cancellation marker"
    );
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_approval_exposes_complete_content_and_refuses_credentials() {
    let f = Fixture::new().await;
    let session = f.session().await;
    let run = Uuid::new_v4();
    let holder = Uuid::new_v4();
    f.running_run(session, run, 1).await;
    sqlx::query("UPDATE scheduler_lease SET holder=$1,token=1,run_id=$2,expires_at=now()+interval '1 minute'")
        .bind(holder).bind(run).execute(&f.pool).await.unwrap();
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1")
        .bind(session)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let runtime = crate::runtime::RunRuntime::new(
        f.state.clone(),
        store::session(&row).unwrap(),
        Fence {
            org_id: f.org_id,
            pool: f.pool.clone(),
            run_id: run,
            holder,
            token: 1,
        },
    );
    let content = format!("{}\\nsecurity-relevant-tail", "a".repeat(40_000));
    let call = ToolCall {
        id: "large-write".into(),
        name: "write".into(),
        arguments: json!({"path":"script.sh","content":content}),
    };
    assert!(matches!(
        runtime
            .tool(&call, &CancellationToken::new())
            .await
            .unwrap(),
        ToolAction::AwaitingInput(_)
    ));
    let (status, approvals) = f
        .request("GET", &format!("/runs/{run}/approvals"), Some(&f.key), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(approvals[0]["tool_call"]["arguments"]["content"], content);
    let protected = ToolCall {
        id: "credential-write".into(),
        name: "write".into(),
        arguments: json!({"path":"secret.txt","content":f.state.config.openai_key}),
    };
    match runtime
        .tool(&protected, &CancellationToken::new())
        .await
        .unwrap()
    {
        ToolAction::Completed(result) => assert!(result.is_error),
        _ => panic!("credentials must not become an approvable action"),
    }
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM tool_invocations WHERE run_id=$1 AND call_id=$2")
            .bind(run)
            .bind(&protected.id)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(recorded, 0);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_malformed_poll_keeps_known_job_recoverable() {
    use axum::{Json, routing::get};
    let mut f = Fixture::new().await;
    let session = f.session().await;
    let workspace = Uuid::new_v4();
    let job = Uuid::new_v4();
    let run = Uuid::new_v4();
    let holder = Uuid::new_v4();
    let remote = Router::new().route(
        &format!("/api/v1/workspaces/{workspace}/runs/{job}"),
        get(move || async move {
            Json(json!({"id":job,"workspace_id":workspace,"status":"unexpected_remote_state"}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, remote).await.unwrap();
    });
    f.state.executor = Some(starkbot_buildr::ToolExecutor::new(
        starkbot_buildr::BuildrClient::new(&format!("http://{address}"), "test-only").unwrap(),
    ));
    sqlx::query("UPDATE sessions SET workspace_id=$2 WHERE id=$1")
        .bind(session)
        .bind(workspace)
        .execute(&f.pool)
        .await
        .unwrap();
    f.running_run(session, run, 1).await;
    sqlx::query("UPDATE scheduler_lease SET holder=$1,token=1,run_id=$2,expires_at=now()+interval '1 minute'")
        .bind(holder).bind(run).execute(&f.pool).await.unwrap();
    let call = ToolCall {
        id: "poll-job".into(),
        name: "build".into(),
        arguments: json!({"cmd":"build"}),
    };
    let checkpoint = json!({"tool_call_id":call.id,"workspace_id":workspace,"job_id":job,"kind":"build","phase":"polling"});
    sqlx::query("INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,checkpoint,fence) VALUES($1,$2,$3,$4,'shell','started',$5,1)")
        .bind(run).bind(&call.id).bind(serde_json::to_value(&call).unwrap()).bind(store::digest(&serde_json::to_value(&call).unwrap()).unwrap()).bind(checkpoint).execute(&f.pool).await.unwrap();
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1")
        .bind(session)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    let runtime = crate::runtime::RunRuntime::new(
        f.state.clone(),
        store::session(&row).unwrap(),
        Fence {
            org_id: f.org_id,
            pool: f.pool.clone(),
            run_id: run,
            holder,
            token: 1,
        },
    );
    assert!(matches!(
        runtime
            .tool(&call, &CancellationToken::new())
            .await
            .unwrap(),
        ToolAction::AwaitingInput(_)
    ));
    let row = sqlx::query(
        "SELECT state,checkpoint,result FROM tool_invocations WHERE run_id=$1 AND call_id=$2",
    )
    .bind(run)
    .bind(&call.id)
    .fetch_one(&f.pool)
    .await
    .unwrap();
    assert_eq!(row.try_get::<String, _>("state").unwrap(), "started");
    assert_eq!(
        row.try_get::<Value, _>("checkpoint").unwrap()["job_id"],
        json!(job)
    );
    assert!(row.try_get::<Option<Value>, _>("result").unwrap().is_none());
    server.abort();
    let _ = server.await;
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_security_unclaimed_root_input_never_reaches_the_next_authorized_context() {
    for revoked in [true, false] {
        let f = Fixture::new().await;
        let contributor = f.actor(f.org_id, "member", "control").await;
        let session = f.session().await;
        let discarded = "unclaimed contributor instruction must remain audit-only";
        let accepted_text = "authorized owner follow-up";
        let (status, submitted) = f
            .request(
                "POST",
                &format!("/sessions/{session}/messages"),
                Some(&contributor.key),
                Some(json!({"message":discarded,"command_id":Uuid::new_v4()})),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{submitted}");
        let discarded_run: Uuid = serde_json::from_value(submitted["run_id"].clone()).unwrap();
        let (status, pending) = f
            .request(
                "POST",
                &format!("/sessions/{session}/inputs"),
                Some(&f.key),
                Some(json!({"message":accepted_text,"command_id":Uuid::new_v4()})),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{pending}");
        if revoked {
            sqlx::query("UPDATE api_keys SET revoked_at=now() WHERE id=$1")
                .bind(contributor.key_id)
                .execute(&f.pool)
                .await
                .unwrap();
            assert!(crate::scheduler::claim(&f.state).await.unwrap().is_none());
        } else {
            let (status, cancelled) = f
                .request(
                    "POST",
                    &format!("/runs/{discarded_run}/cancel"),
                    Some(&f.key),
                    None,
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{cancelled}");
        }
        let discarded_state: (String, i64) =
            sqlx::query_as("SELECT status,fence FROM runs WHERE id=$1")
                .bind(discarded_run)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(discarded_state, ("cancelled".into(), 0));
        let (session, first) = crate::scheduler::claim(&f.state).await.unwrap().unwrap();
        assert_ne!(first.run_id, discarded_run);
        let runtime =
            crate::runtime::configured_runtime(f.state.clone(), session.clone(), first.clone());
        let executable = runtime.load_messages().await.unwrap();
        assert!(
            executable.iter().all(|message| message.text != discarded),
            "revoked or cancelled never-claimed input must not enter provider context"
        );
        let mut expected = Message::text("user", accepted_text);
        expected.user_id = Some(f.actor.user_id);
        let expected = serde_json::to_value(expected).unwrap();
        assert_eq!(
            serde_json::to_value(&executable).unwrap(),
            json!([expected])
        );
        let audit: Vec<(Uuid, Value)> =
            sqlx::query_as("SELECT run_id,message FROM messages WHERE session_id=$1 ORDER BY id")
                .bind(session.id)
                .fetch_all(&f.pool)
                .await
                .unwrap();
        let mut discarded_message = Message::text("user", discarded);
        discarded_message.user_id = Some(contributor.user_id);
        assert_eq!(
            audit,
            vec![
                (
                    discarded_run,
                    serde_json::to_value(discarded_message).unwrap()
                ),
                (first.run_id, expected.clone()),
            ],
            "claim must preserve attributed audit messages without saving them twice"
        );
        let message_events: i64 =
            sqlx::query_scalar("SELECT count(*) FROM events WHERE run_id=$1 AND kind='message'")
                .bind(first.run_id)
                .fetch_one(&f.pool)
                .await
                .unwrap();
        assert_eq!(message_events, 1, "claim must not emit a duplicate message");
        sqlx::query("UPDATE scheduler_lease SET expires_at=now()-interval '1 second'")
            .execute(&f.pool)
            .await
            .unwrap();
        let (session, recovered) = crate::scheduler::claim(&f.state).await.unwrap().unwrap();
        assert_eq!(recovered.run_id, first.run_id);
        assert!(recovered.token > first.token);
        assert!(first.check().await.is_err());
        let recovered_runtime =
            crate::runtime::configured_runtime(f.state.clone(), session, recovered.clone());
        assert_eq!(
            serde_json::to_value(recovered_runtime.load_messages().await.unwrap()).unwrap(),
            json!([expected]),
            "lease recovery must not admit the root input twice"
        );
        f.cleanup().await;
    }
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_security_authorized_root_is_admitted_once_across_recovery_and_resume() {
    let f = Fixture::new().await;
    let session_id = f.session().await;
    let root = "authorized root input";
    let (status, submitted) = f
        .request(
            "POST",
            &format!("/sessions/{session_id}/messages"),
            Some(&f.key),
            Some(json!({"message":root})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{submitted}");
    let (session, first) = crate::scheduler::claim(&f.state).await.unwrap().unwrap();
    let runtime =
        crate::runtime::configured_runtime(f.state.clone(), session.clone(), first.clone());
    let mut expected_root = Message::text("user", root);
    expected_root.user_id = Some(f.actor.user_id);
    let expected_root = serde_json::to_value(expected_root).unwrap();
    assert_eq!(
        serde_json::to_value(runtime.load_messages().await.unwrap()).unwrap(),
        json!([expected_root])
    );
    sqlx::query("UPDATE runs SET status='awaiting_input' WHERE id=$1")
        .bind(first.run_id)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE scheduler_lease SET expires_at=now()-interval '1 second'")
        .execute(&f.pool)
        .await
        .unwrap();
    let (status, resumed) = f
        .request(
            "POST",
            &format!("/runs/{}/steer", first.run_id),
            Some(&f.key),
            Some(json!({"message":"authorized steering after pause","command_id":Uuid::new_v4()})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{resumed}");
    let (session, resumed) = crate::scheduler::claim(&f.state).await.unwrap().unwrap();
    assert_eq!(resumed.run_id, first.run_id);
    assert!(resumed.token > first.token);
    let runtime =
        crate::runtime::configured_runtime(f.state.clone(), session.clone(), resumed.clone());
    assert_eq!(
        serde_json::to_value(runtime.load_messages().await.unwrap()).unwrap(),
        json!([expected_root]),
        "resume must preserve root admission without consuming steering early"
    );
    let steering = runtime.steering().await.unwrap();
    assert_eq!(steering.len(), 1);
    assert_eq!(steering[0].text, "authorized steering after pause");
    assert_eq!(steering[0].user_id, Some(f.actor.user_id));
    assert!(runtime.steering().await.unwrap().is_empty());
    let expected = json!([expected_root, serde_json::to_value(&steering[0]).unwrap()]);
    assert_eq!(
        serde_json::to_value(runtime.load_messages().await.unwrap()).unwrap(),
        expected
    );
    sqlx::query("UPDATE scheduler_lease SET expires_at=now()-interval '1 second'")
        .execute(&f.pool)
        .await
        .unwrap();
    let (session, recovered) = crate::scheduler::claim(&f.state).await.unwrap().unwrap();
    assert_eq!(recovered.run_id, resumed.run_id);
    assert!(resumed.check().await.is_err());
    let runtime = crate::runtime::configured_runtime(f.state.clone(), session, recovered);
    assert_eq!(
        serde_json::to_value(runtime.load_messages().await.unwrap()).unwrap(),
        expected
    );
    let audit_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM messages WHERE run_id=$1 AND message->>'text'=$2")
            .bind(first.run_id)
            .bind(root)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    assert_eq!(audit_count, 1);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn postgres_security_root_admission_cutover_preserves_audit_and_refuses_unsafe_recovery() {
    const CUTOVER: &str = include_str!("../migrations/0008_root_input_admission.sql");
    async fn assert_cutover_rejected(f: &Fixture, session: Uuid, reason: &str) {
        let before: Value = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1")
            .bind(session)
            .fetch_one(&f.pool)
            .await
            .unwrap();
        let mut tx = f.pool.begin().await.unwrap();
        let error = sqlx::raw_sql(CUTOVER).execute(&mut *tx).await.unwrap_err();
        let error = error.as_database_error().unwrap();
        assert_eq!(error.code().as_deref(), Some("55000"));
        assert!(error.message().contains(reason), "{error}");
        tx.rollback().await.unwrap();
        let after: Value = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1")
            .bind(session)
            .fetch_one(&f.pool)
            .await
            .unwrap();
        assert_eq!(
            after, before,
            "failed cutover cannot discard executable context"
        );
    }
    let f = Fixture::new().await;
    let session_id = f.session().await;
    let root_text = "pre-cutover queued root already present in derived context";
    let (status, submitted) = f
        .request(
            "POST",
            &format!("/sessions/{session_id}/messages"),
            Some(&f.key),
            Some(json!({"message":root_text})),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{submitted}");
    let root_run: Uuid = serde_json::from_value(submitted["run_id"].clone()).unwrap();
    let root: Value =
        sqlx::query_scalar("SELECT message FROM messages WHERE run_id=$1 ORDER BY id LIMIT 1")
            .bind(root_run)
            .fetch_one(&f.pool)
            .await
            .unwrap();
    sqlx::query("UPDATE runs SET status='cancelled' WHERE id=$1")
        .bind(root_run)
        .execute(&f.pool)
        .await
        .unwrap();
    let historical_run = Uuid::new_v4();
    f.running_run(session_id, historical_run, 1).await;
    let call = ToolCall {
        id: "retained-cutover-effect".into(),
        name: "exec".into(),
        arguments: json!({"cmd":"write authorized artifact"}),
    };
    let result = json!({"content":{"exit_code":0},"is_error":false,"remote_job_id":null,"disposition":"remote_finished"});
    let mut assistant = Message::text("assistant", "");
    assistant.tool_calls.push(call.clone());
    let mut tool = Message::text("tool", serde_json::to_string(&result).unwrap());
    tool.tool_call_id = Some(call.id.clone());
    for message in [&assistant, &tool] {
        sqlx::query("INSERT INTO messages(org_id,session_id,run_id,message) VALUES($1,$2,$3,$4)")
            .bind(f.org_id)
            .bind(session_id)
            .bind(historical_run)
            .bind(serde_json::to_value(message).unwrap())
            .execute(&f.pool)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO tool_invocations(org_id,run_id,call_id,call,digest,permission,state,result,fence) VALUES($1,$2,$3,$4,$5,'shell','completed',$6,1)")
        .bind(f.org_id).bind(historical_run).bind(&call.id).bind(serde_json::to_value(&call).unwrap())
        .bind(store::digest(&serde_json::to_value(&call).unwrap()).unwrap()).bind(&result)
        .execute(&f.pool).await.unwrap();
    sqlx::query("UPDATE sessions SET context=$2 WHERE id=$1")
        .bind(session_id)
        .bind(json!([assistant, tool, root]))
        .execute(&f.pool)
        .await
        .unwrap();
    assert_cutover_rejected(&f, session_id, "draining claimed runs").await;
    sqlx::query("UPDATE runs SET status='succeeded' WHERE id=$1")
        .bind(historical_run)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE tool_invocations SET state='indeterminate',result=$2 WHERE run_id=$1")
        .bind(historical_run)
        .bind(json!({"disposition":"interrupted_remote_unknown","remote_job_id":Uuid::new_v4()}))
        .execute(&f.pool)
        .await
        .unwrap();
    assert_cutover_rejected(&f, session_id, "reconciling unresolved tools").await;
    sqlx::query("UPDATE tool_invocations SET state='completed',result=$2 WHERE run_id=$1")
        .bind(historical_run)
        .bind(&result)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE runs SET remote_job=$2 WHERE id=$1")
        .bind(historical_run)
        .bind(json!({"job_id":Uuid::new_v4(),"phase":"polling"}))
        .execute(&f.pool)
        .await
        .unwrap();
    assert_cutover_rejected(&f, session_id, "reconciling unresolved tools").await;
    let known_job = json!({"job_id":Uuid::new_v4(),"phase":"completed","result":{"disposition":"remote_finished","content":{"exit_code":0}}});
    sqlx::query("UPDATE runs SET remote_job=$2 WHERE id=$1")
        .bind(historical_run)
        .bind(&known_job)
        .execute(&f.pool)
        .await
        .unwrap();
    let mut unpaired = Message::text("assistant", "");
    unpaired.tool_calls.push(ToolCall {
        id: "unpaired-cutover-call".into(),
        name: "read".into(),
        arguments: json!({"path":"README"}),
    });
    sqlx::query("INSERT INTO messages(org_id,session_id,run_id,message) VALUES($1,$2,$3,$4)")
        .bind(f.org_id)
        .bind(session_id)
        .bind(historical_run)
        .bind(serde_json::to_value(unpaired).unwrap())
        .execute(&f.pool)
        .await
        .unwrap();
    assert_cutover_rejected(&f, session_id, "reconciling unresolved tools").await;
    let mut paired = Message::text(
        "tool",
        r#"{"content":"Never dispatched before interruption","is_error":true,"disposition":"cancelled_before_dispatch"}"#,
    );
    paired.tool_call_id = Some("unpaired-cutover-call".into());
    sqlx::query("INSERT INTO messages(org_id,session_id,run_id,message) VALUES($1,$2,$3,$4)")
        .bind(f.org_id)
        .bind(session_id)
        .bind(historical_run)
        .bind(serde_json::to_value(paired).unwrap())
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE runs SET status='queued' WHERE id=$1")
        .bind(root_run)
        .execute(&f.pool)
        .await
        .unwrap();
    let durable_before: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object('messages',(SELECT jsonb_agg(to_jsonb(m) ORDER BY id) FROM messages m WHERE session_id=$1),'events',(SELECT jsonb_agg(to_jsonb(e) ORDER BY id) FROM events e WHERE run_id=$2),'tools',(SELECT jsonb_agg(to_jsonb(t) ORDER BY call_id) FROM tool_invocations t WHERE run_id=$3),'runs',(SELECT jsonb_agg(to_jsonb(r) ORDER BY id) FROM runs r WHERE session_id=$1))",
    )
    .bind(session_id).bind(root_run).bind(historical_run).fetch_one(&f.pool).await.unwrap();
    let mut tx = f.pool.begin().await.unwrap();
    sqlx::raw_sql(CUTOVER).execute(&mut *tx).await.unwrap();
    tx.commit().await.unwrap();
    let context: Value = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1")
        .bind(session_id)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(
        context,
        json!([]),
        "only the ambiguous derived cache is reset"
    );
    let durable_after: Value = sqlx::query_scalar(
        "SELECT jsonb_build_object('messages',(SELECT jsonb_agg(to_jsonb(m) ORDER BY id) FROM messages m WHERE session_id=$1),'events',(SELECT jsonb_agg(to_jsonb(e) ORDER BY id) FROM events e WHERE run_id=$2),'tools',(SELECT jsonb_agg(to_jsonb(t) ORDER BY call_id) FROM tool_invocations t WHERE run_id=$3),'runs',(SELECT jsonb_agg(to_jsonb(r) ORDER BY id) FROM runs r WHERE session_id=$1))",
    )
    .bind(session_id).bind(root_run).bind(historical_run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(
        durable_after, durable_before,
        "cutover must not rewrite audit or effect journals"
    );
    let (session, fence) = crate::scheduler::claim(&f.state).await.unwrap().unwrap();
    assert_eq!(fence.run_id, root_run);
    let runtime = crate::runtime::configured_runtime(f.state.clone(), session, fence);
    assert_eq!(
        serde_json::to_value(runtime.load_messages().await.unwrap()).unwrap(),
        json!([root]),
        "an old queued root is admitted once, not duplicated or silently discarded"
    );
    f.cleanup().await;
}
