//! Live todo list (process memory) and plan mode: tool filtering, runtime refusal,
//! `propose_plan` review through approvals, and the session routes around them.
use super::test_support::Fixture;
use crate::{
    runtime::RunRuntime,
    store::{self, Fence},
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use starkbot_agent::{Runtime, ToolAction};
use starkbot_core::{Message, SessionMode, ToolCall};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Runtime for an existing run, re-reading the session row (mode changes included).
async fn runtime_for(f: &Fixture, session: Uuid, run: Uuid) -> RunRuntime {
    let holder = Uuid::new_v4();
    sqlx::query("UPDATE runs SET status='running' WHERE id=$1")
        .bind(run)
        .execute(&f.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE scheduler_lease SET holder=$1,token=1,run_id=$2,expires_at=now()+interval '1 minute'").bind(holder).bind(run).execute(&f.pool).await.unwrap();
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1")
        .bind(session)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    RunRuntime::new(
        f.state.clone(),
        store::session(&row).unwrap(),
        Fence {
            pool: f.runtime.clone(),
            project_id: f.project_id,
            run_id: run,
            holder,
            token: 1,
        },
    )
}
async fn runtime(f: &Fixture, session: Uuid) -> (RunRuntime, Uuid) {
    let run = Uuid::new_v4();
    f.running_run(session, run, 1).await;
    (runtime_for(f, session, run).await, run)
}
async fn set_run(f: &Fixture, run: Uuid, status: &str) {
    sqlx::query("UPDATE runs SET status=$2 WHERE id=$1")
        .bind(run)
        .bind(status)
        .execute(&f.pool)
        .await
        .unwrap();
}
async fn plan_session(f: &Fixture) -> Uuid {
    let session = f.session().await;
    let (status, body) = f
        .request(
            "PATCH",
            &format!("/sessions/{session}"),
            Some(&f.key),
            Some(json!({"mode":"plan"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mode"], "plan");
    session
}
fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}
fn plan_call() -> ToolCall {
    call(
        "plan_1",
        "propose_plan",
        json!({"title":"Add a Development section","body":"## Goal\nDocument build and test.\n## Changes per file\n- README.md"}),
    )
}
async fn count(f: &Fixture, sql: &str, run: Uuid) -> i64 {
    sqlx::query_scalar(sql)
        .bind(run)
        .fetch_one(&f.pool)
        .await
        .unwrap()
}
async fn approval_id(f: &Fixture, run: Uuid) -> Uuid {
    sqlx::query_scalar("SELECT id FROM approvals WHERE run_id=$1 AND call_id='plan_1'")
        .bind(run)
        .fetch_one(&f.pool)
        .await
        .unwrap()
}
async fn session_mode(f: &Fixture, session: Uuid) -> String {
    sqlx::query_scalar("SELECT mode FROM sessions WHERE id=$1")
        .bind(session)
        .fetch_one(&f.pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn todo_results_update_live_list_and_user_edits_respect_runs_and_revisions() {
    let f = Fixture::new().await;
    let session = f.session().await;
    let (status, body) = f
        .request("GET", &format!("/sessions/{session}/todo"), Some(&f.read_key), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"phases":[],"revision":0}));

    let (runtime, run) = runtime(&f, session).await;
    let phases = json!([{"name":"Explore","tasks":[{"content":"Read README","status":"in_progress"},{"content":"Read CI","status":"pending"}]}]);
    let mut result = Message::text("tool", r#"{"content":{"op":"init"},"is_error":false}"#);
    result.tool_call_id = Some("todo_1".into());
    result.provider_data = Some(json!({"todo":phases}));
    runtime.save_message(&result).await.unwrap();
    // Ordinary messages leave the live list untouched.
    runtime
        .save_message(&Message::text("assistant", "working"))
        .await
        .unwrap();
    let (_, body) = f
        .request("GET", &format!("/sessions/{session}/todo"), Some(&f.read_key), None)
        .await;
    assert_eq!(body, json!({"phases":phases,"revision":1}));

    let edited = json!([{"name":"Explore","tasks":[{"content":"Read README","status":"completed"},{"content":"Read CI","status":"pending"}]}]);
    let (status, body) = f
        .request(
            "PUT",
            &format!("/sessions/{session}/todo"),
            Some(&f.key),
            Some(json!({"phases":edited,"expected_revision":1})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "active run must block edits: {body}");
    let (status, body) = f
        .request(
            "PATCH",
            &format!("/sessions/{session}"),
            Some(&f.key),
            Some(json!({"mode":"plan"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "active run must block mode changes: {body}");

    set_run(&f, run, "succeeded").await;
    let (status, body) = f
        .request(
            "PUT",
            &format!("/sessions/{session}/todo"),
            Some(&f.read_key),
            Some(json!({"phases":edited,"expected_revision":1})),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewers cannot edit: {body}");
    let (status, body) = f
        .request(
            "PUT",
            &format!("/sessions/{session}/todo"),
            Some(&f.key),
            Some(json!({"phases":edited,"expected_revision":0})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "stale revision: {body}");
    let (status, body) = f
        .request(
            "PUT",
            &format!("/sessions/{session}/todo"),
            Some(&f.key),
            Some(json!({"phases":[{"name":"A","tasks":[]},{"name":"A","tasks":[]}],"expected_revision":1})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "normalizer rejects duplicates: {body}");
    let (status, body) = f
        .request(
            "PUT",
            &format!("/sessions/{session}/todo"),
            Some(&f.key),
            Some(json!({"phases":edited,"expected_revision":1})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revision"], 2);
    // Normalization promotes the first pending task once nothing is in progress.
    assert_eq!(body["phases"][0]["tasks"][1]["status"], "in_progress");
    let (_, live) = f
        .request("GET", &format!("/sessions/{session}/todo"), Some(&f.read_key), None)
        .await;
    assert_eq!(live, body);
    // The edit is in the transcript and the provider context so the model sees it.
    let edit: Value = sqlx::query_scalar("SELECT message FROM messages WHERE session_id=$1 AND message->>'role'='user' AND message->'provider_data' ? 'todo'")
        .bind(session).fetch_one(&f.pool).await.unwrap();
    assert!(edit["text"].as_str().unwrap().contains("The user edited the todo list"));
    assert_eq!(edit["provider_data"]["todo"], body["phases"]);
    let in_context: bool = sqlx::query_scalar("SELECT context @> jsonb_build_array(jsonb_build_object('provider_data',jsonb_build_object('todo',$2::jsonb))) FROM sessions WHERE id=$1")
        .bind(session).bind(&body["phases"]).fetch_one(&f.pool).await.unwrap();
    assert!(in_context);

    let (status, body) = f
        .request(
            "PATCH",
            &format!("/sessions/{session}"),
            Some(&f.key),
            Some(json!({"mode":"plan"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["mode"], "plan");
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn plan_mode_offers_only_read_tools_and_refuses_mutations_without_approvals() {
    let f = Fixture::new().await;
    let names = |mode| -> Vec<String> {
        crate::scheduler::tools_for_run(true, mode)
            .into_iter()
            .map(|tool| tool.name)
            .collect()
    };
    let plan = names(SessionMode::Plan);
    for kept in [
        "read", "glob", "grep", "git", "workspace_status", "workspace_create", "workspace_wake",
        "repo_clone", "todo", "task", "skill", "propose_plan", "pull_request_read",
    ] {
        assert!(plan.iter().any(|name| name == kept), "plan mode keeps {kept}");
    }
    for dropped in [
        "write", "edit", "bash", "build", "test", "serve", "serve_stop", "preview", "expose",
        "fetch", "render", "publish_repository", "publication_snapshot", "workspace_hibernate",
        "pull_request", "pull_request_review",
    ] {
        assert!(!plan.iter().any(|name| name == dropped), "plan mode drops {dropped}");
    }
    let default = names(SessionMode::Default);
    assert!(!default.iter().any(|name| name == "workspace_clone"));
    assert!(default.iter().any(|name| name == "write"));
    assert!(default.iter().any(|name| name == "pull_request"));
    assert!(default.iter().any(|name| name == "skill"));
    assert!(!default.iter().any(|name| name == "propose_plan"));

    let session = plan_session(&f).await;
    let (runtime, run) = runtime(&f, session).await;
    for forced in [
        call("w1", "write", json!({"path":"README.md","content":"x"})),
        call("g1", "git", json!({"op":"commit","message":"x"})),
        call("b1", "bash", json!({"cmd":"ls"})),
        call("p1", "pull_request", json!({"repo":"owner/repo","title":"x"})),
        call("v1", "pull_request_review", json!({"repo":"owner/repo","number":1,"body":"x"})),
    ] {
        let ToolAction::Completed(result) = runtime
            .tool(&forced, &CancellationToken::new())
            .await
            .unwrap()
        else {
            panic!("plan mode must refuse {} immediately", forced.name)
        };
        assert!(result.is_error);
        assert!(result.content["error"].as_str().unwrap().contains("Plan mode is read-only"));
    }
    assert_eq!(count(&f, "SELECT count(*) FROM approvals WHERE run_id=$1", run).await, 0);
    assert_eq!(count(&f, "SELECT count(*) FROM tool_invocations WHERE run_id=$1", run).await, 0);
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn approved_plan_leaves_plan_mode_and_resumes_with_full_tools() {
    let f = Fixture::new().await;
    let session = plan_session(&f).await;
    let (runtime, run) = runtime(&f, session).await;
    let action = runtime
        .tool(&plan_call(), &CancellationToken::new())
        .await
        .unwrap();
    assert!(matches!(action, ToolAction::AwaitingInput(_)));
    let week: bool = sqlx::query_scalar("SELECT expires_at BETWEEN now()+interval '6 days 23 hours' AND now()+interval '7 days 1 minute' FROM approvals WHERE run_id=$1 AND call_id='plan_1'")
        .bind(run).fetch_one(&f.pool).await.unwrap();
    assert!(week, "plan approvals wait 7 days");
    // Other approvals keep the 30-minute window, even in plan mode.
    let action = runtime
        .tool(&call("ws", "workspace_create", json!({"name":"App"})), &CancellationToken::new())
        .await
        .unwrap();
    assert!(matches!(action, ToolAction::AwaitingInput(_)));
    let short: bool = sqlx::query_scalar("SELECT expires_at < now()+interval '31 minutes' FROM approvals WHERE run_id=$1 AND call_id='ws'")
        .bind(run).fetch_one(&f.pool).await.unwrap();
    assert!(short);
    sqlx::query("UPDATE approvals SET status='denied' WHERE run_id=$1 AND call_id='ws'")
        .bind(run)
        .execute(&f.pool)
        .await
        .unwrap();

    set_run(&f, run, "awaiting_input").await;
    let approval = approval_id(&f, run).await;
    let (status, body) = f
        .request(
            "POST",
            &format!("/approvals/{approval}/resolve"),
            Some(&f.key),
            Some(json!({"approved":true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(session_mode(&f, session).await, "default");
    let (_, current) = f
        .request("GET", &format!("/sessions/{session}"), Some(&f.key), None)
        .await;
    assert_eq!(current["mode"], "default");
    assert_eq!(current["title"], "Add a Development section", "default title takes the plan title");

    let resumed = runtime_for(&f, session, run).await;
    let tools = crate::scheduler::run_tools(&resumed.fence, true, resumed.session.mode)
        .await
        .unwrap();
    assert!(tools.iter().any(|tool| tool.name == "write"), "resumed run has full tools");
    assert!(
        tools.iter().any(|tool| tool.name == "propose_plan"),
        "the pending propose_plan call stays dispatchable to consume its approval"
    );
    let ToolAction::Completed(result) = resumed
        .tool(&plan_call(), &CancellationToken::new())
        .await
        .unwrap()
    else {
        panic!("approved plan must complete")
    };
    assert!(!result.is_error, "{:?}", result.content);
    assert_eq!(result.content["approved"], true);
    assert_eq!(result.content["title"], "Add a Development section");
    let consumed: String = sqlx::query_scalar("SELECT status FROM approvals WHERE id=$1")
        .bind(approval)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(consumed, "consumed");
    let tools = crate::scheduler::run_tools(&resumed.fence, true, SessionMode::Default)
        .await
        .unwrap();
    assert!(!tools.iter().any(|tool| tool.name == "propose_plan"));
    // A new proposal outside plan mode is refused without an approval.
    let ToolAction::Completed(result) = resumed
        .tool(
            &call("plan_2", "propose_plan", json!({"title":"Again","body":"x"})),
            &CancellationToken::new(),
        )
        .await
        .unwrap()
    else {
        panic!("default-mode proposal must be refused")
    };
    assert!(result.is_error);
    assert_eq!(
        count(&f, "SELECT count(*) FROM approvals WHERE run_id=$1 AND call_id='plan_2'", run).await,
        0
    );

    let (status, plans) = f
        .request("GET", &format!("/sessions/{session}/plans"), Some(&f.read_key), None)
        .await;
    assert_eq!(status, StatusCode::OK, "{plans}");
    assert_eq!(plans.as_array().unwrap().len(), 1);
    assert_eq!(plans[0]["approval_id"], json!(approval));
    assert_eq!(plans[0]["run_id"], json!(run));
    assert_eq!(plans[0]["call_id"], "plan_1");
    assert_eq!(plans[0]["title"], "Add a Development section");
    assert!(plans[0]["body"].as_str().unwrap().starts_with("## Goal"));
    assert_eq!(plans[0]["status"], "consumed");
    assert_eq!(plans[0]["resolved_by"], json!(f.actor.user_id));
    f.cleanup().await;
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn rejected_plan_returns_reviewer_note_and_stays_in_plan_mode() {
    let f = Fixture::new().await;
    let session = plan_session(&f).await;
    let (runtime, run) = runtime(&f, session).await;
    assert!(matches!(
        runtime.tool(&plan_call(), &CancellationToken::new()).await.unwrap(),
        ToolAction::AwaitingInput(_)
    ));
    set_run(&f, run, "awaiting_input").await;
    let approval = approval_id(&f, run).await;
    let (status, body) = f
        .request(
            "POST",
            &format!("/approvals/{approval}/resolve"),
            Some(&f.key),
            Some(json!({"approved":false,"note":"Also cover the release checklist"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(session_mode(&f, session).await, "plan");
    let note: Option<String> = sqlx::query_scalar("SELECT note FROM approvals WHERE id=$1")
        .bind(approval)
        .fetch_one(&f.pool)
        .await
        .unwrap();
    assert_eq!(note.as_deref(), Some("Also cover the release checklist"));

    let resumed = runtime_for(&f, session, run).await;
    let ToolAction::Completed(result) = resumed
        .tool(&plan_call(), &CancellationToken::new())
        .await
        .unwrap()
    else {
        panic!("rejected plan returns its stored result")
    };
    assert!(result.is_error);
    let error = result.content["error"].as_str().unwrap();
    assert!(error.contains("Plan rejected by user: Also cover the release checklist"), "{error}");
    assert!(error.contains("propose_plan again"));
    let message: Value = sqlx::query_scalar("SELECT message FROM messages WHERE run_id=$1 AND message->>'tool_call_id'='plan_1'")
        .bind(run).fetch_one(&f.pool).await.unwrap();
    assert!(message["text"].as_str().unwrap().contains("Also cover the release checklist"));
    let tools = crate::scheduler::run_tools(&resumed.fence, true, resumed.session.mode)
        .await
        .unwrap();
    assert!(!tools.iter().any(|tool| tool.name == "write"), "still read-only");

    let (_, plans) = f
        .request("GET", &format!("/sessions/{session}/plans"), Some(&f.read_key), None)
        .await;
    assert_eq!(plans[0]["status"], "denied");
    assert_eq!(plans[0]["note"], "Also cover the release checklist");
    let (status, body) = f
        .request(
            "POST",
            &format!("/approvals/{approval}/resolve"),
            Some(&f.key),
            Some(json!({"approved":false,"note":"x".repeat(4001)})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    f.cleanup().await;
}
