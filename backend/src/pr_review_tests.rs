//! Reading and reviewing a GitHub pull request through the run runtime, against real
//! Postgres and the loopback Buildr simulator, under the default project policy
//! (publishing not granted).
use super::test_support::Fixture;
use crate::{runtime::RunRuntime, store::{self, Fence}};
use axum::http::StatusCode;
use serde_json::{Value, json};
use starkbot_agent::{Runtime, ToolAction};
use starkbot_buildr::testing::FakeBuildr;
use starkbot_core::{ToolCall, ToolResult};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const REPO: &str = "ethereumdegen/starkbot-eval-lib";

async fn runtime(f: &Fixture, session: Uuid) -> (RunRuntime, Uuid) {
    let run = Uuid::new_v4();
    let holder = Uuid::new_v4();
    f.running_run(session, run, 1).await;
    sqlx::query("UPDATE scheduler_lease SET holder=$1,token=1,run_id=$2,expires_at=now()+interval '5 minutes'")
        .bind(holder).bind(run).execute(&f.pool).await.unwrap();
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1").bind(session).fetch_one(&f.pool).await.unwrap();
    (RunRuntime::new(f.state.clone(), store::session(&row).unwrap(), Fence { pool: f.runtime.clone(), project_id: f.project_id, run_id: run, holder, token: 1 }), run)
}
/// A session on the simulated bot workspace (only its `app` checkout: the reviewed
/// repository is never cloned) with the default policy, which grants no publishing.
async fn default_session(f: &mut Fixture, fake: &FakeBuildr) -> Uuid {
    let session = f.session().await;
    f.bind_workspace(session, fake.workspace).await;
    f.controller_origin(&fake.url).await;
    let client = starkbot_buildr::BuildrClient::new(&fake.url, "fixture-key").unwrap();
    f.state.buildr = Some(client.clone());
    f.state.executor = Some(starkbot_buildr::ToolExecutor::new(client));
    session
}
fn seed_pull(fake: &FakeBuildr) {
    let mut s = fake.state.lock().unwrap();
    s.github = json!({"installation_id":2,"installations":[],"repos":[{"full_name":REPO,"private":false,"installation_id":2,"account_login":"ethereumdegen","default_branch":"main"}]});
    s.github_pulls.push(json!({"repo":REPO,"number":3,"title":"Add clamp","body":"Adds clamp()","state":"open","draft":false,"merged":false,
        "author":"octocat","url":format!("https://github.com/{REPO}/pull/3"),
        "head":{"ref":"feature/clamp","sha":"a".repeat(40)},"base":{"ref":"main","sha":"b".repeat(40)},
        "files":[{"filename":"src/lib.rs","status":"modified","additions":1,"deletions":0,
            "patch":"@@ -1,2 +1,3 @@\n pub fn add() {}\n+pub fn clamp(v: i32) -> i32 { v.max(10).min(0) }\n pub fn sub() {}"}],
        "comments":[],"truncated":false}));
}
fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall { id: id.into(), name: name.into(), arguments }
}
async fn act(runtime: &RunRuntime, call: &ToolCall) -> ToolAction {
    runtime.tool(call, &CancellationToken::new()).await.unwrap()
}
fn result(action: ToolAction) -> ToolResult {
    match action {
        ToolAction::Completed(result) => result,
        ToolAction::AwaitingInput(reason) => panic!("unexpectedly paused: {reason}"),
    }
}
async fn approve(f: &Fixture, run: Uuid) {
    sqlx::query("UPDATE runs SET status='awaiting_input' WHERE id=$1").bind(run).execute(&f.pool).await.unwrap();
    let id: Uuid = sqlx::query_scalar("SELECT id FROM approvals WHERE run_id=$1 AND status='pending'").bind(run).fetch_one(&f.pool).await.unwrap();
    let (status, body) = f.request("POST", &format!("/approvals/{id}/resolve"), Some(&f.key), Some(json!({"approved":true}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    sqlx::query("UPDATE runs SET status='running' WHERE id=$1").bind(run).execute(&f.pool).await.unwrap();
}

#[tokio::test]
#[ignore = "requires isolated PostgreSQL TEST_DATABASE_URL with CREATEDB/CREATEROLE"]
async fn reading_needs_no_approval_and_a_review_posts_exactly_what_was_approved() {
    let mut f = Fixture::new().await;
    let fake = FakeBuildr::start().await;
    seed_pull(&fake);
    let session = default_session(&mut f, &fake).await;
    let (runtime, run) = runtime(&f, session).await;

    // Reading completes at once: no approval, no lease, no clone.
    let read = result(act(&runtime, &call("r1", "pull_request_read", json!({"repo":REPO,"number":3}))).await);
    assert!(!read.is_error, "{:?}", read.content);
    assert_eq!(read.content["title"], "Add clamp");
    assert_eq!(read.content["files"][0]["filename"], "src/lib.rs");
    let approvals: i64 = sqlx::query_scalar("SELECT count(*) FROM approvals WHERE run_id=$1").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(approvals, 0);
    let leased: i64 = sqlx::query_scalar("SELECT count(*) FROM workspace_checkouts WHERE workspace_id=$1 AND lease_session_id IS NOT NULL").bind(fake.workspace).fetch_one(&f.pool).await.unwrap();
    assert_eq!(leased, 0);

    // Reviewing pauses for the user's exact-action approval; nothing is posted yet.
    let comments = json!([{"path":"src/lib.rs","line":2,"body":"max(10).min(0) always returns 0; use v.clamp(0, 10)."}]);
    let review = call("v1", "pull_request_review", json!({"repo":REPO,"number":3,"body":"One bug; verified by reading src/lib.rs.","comments":comments}));
    assert!(matches!(act(&runtime, &review).await, ToolAction::AwaitingInput(reason) if reason.contains("approval")));
    let binding: Value = sqlx::query_scalar("SELECT binding FROM approvals WHERE run_id=$1 AND call_id='v1' AND status='pending'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(binding["target"], json!({"repo":REPO,"number":3,"body":"One bug; verified by reading src/lib.rs.","comment_count":1,"comment_locations":["src/lib.rs:2"]}));
    let permission: String = sqlx::query_scalar("SELECT permission FROM tool_invocations WHERE run_id=$1 AND call_id='v1'").bind(run).fetch_one(&f.pool).await.unwrap();
    assert_eq!(permission, "publish");
    assert!(fake.state.lock().unwrap().reviews.is_empty(), "nothing is posted before approval");

    approve(&f, run).await;
    let posted = result(act(&runtime, &review).await);
    assert!(!posted.is_error, "{:?}", posted.content);
    assert!(posted.content["url"].as_str().unwrap().starts_with(&format!("https://github.com/{REPO}/pull/3")));
    let reviews = fake.state.lock().unwrap().reviews.clone();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0]["body"], "One bug; verified by reading src/lib.rs.");
    assert_eq!(reviews[0]["comments"], comments);
    assert_eq!(reviews[0]["event"], "COMMENT");
    drop(fake);
    f.cleanup().await;
}
