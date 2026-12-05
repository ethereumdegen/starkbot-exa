//! Getting a session unstuck after an uncertain remote operation, on SQLite with the
//! loopback Buildr simulator: an uncertain `pull_request` is re-issued once (in the run,
//! and by reconciliation) and settles; a member resolves an unresolved operation by hand;
//! the bot's manager (an admin, or its creator) force-releases a stuck session's checkout
//! lease; and a holder paused on unresolved operations is listed `unreconciled`.
use crate::{
    api_tests::id,
    auth_tests::{Auth, Browser},
    db,
    exec_tests::{Exec, completed},
    store,
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use starkbot_agent::ToolAction;
use starkbot_buildr::testing::PullRequestFault;
use starkbot_core::{Message, ToolCall, ToolResult};
use uuid::Uuid;

/// The bound session that cloned `ethereumdegen/reclipr`, committed to its branch and
/// pushed it, with its running run's runtime.
async fn pushed(x: &Exec) -> (Uuid, crate::runtime::RunRuntime, Uuid) {
    let (session, runtime, run) = x.cloned().await;
    for (id, name, arguments) in [
        ("lessons", "write", json!({"repo":"reclipr","path":"LESSONS.md","content":"lesson 1\n"})),
        ("commit", "git", json!({"op":"commit","message":"Add lessons","repo":"reclipr"})),
        ("push", "git", json!({"op":"push","repo":"reclipr"})),
    ] {
        let result = completed(&runtime, id, name, arguments).await;
        assert!(!result.is_error, "{id}: {}", result.content);
    }
    (session, runtime, run)
}
fn open_pr() -> Value {
    json!({"repo":"ethereumdegen/reclipr","title":"Add lessons","body":"Five new lessons"})
}
fn fault(x: &Exec, fault: PullRequestFault) {
    x.fake.state.lock().unwrap().pull_request_faults.push(fault);
}
async fn events(x: &Exec, run: Uuid, kind: &str) -> Vec<Value> {
    sqlx::query_scalar("SELECT data FROM events WHERE run_id=$1 AND kind=$2 ORDER BY id")
        .bind(db::id(run)).bind(kind).fetch_all(&x.f.state.db.reader).await.unwrap()
}
async fn run_status(x: &Exec, run: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM runs WHERE id=$1").bind(db::id(run)).fetch_one(&x.f.state.db.reader).await.unwrap()
}
async fn context(x: &Exec, session: Uuid) -> Value {
    sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1").bind(db::id(session)).fetch_one(&x.f.state.db.reader).await.unwrap()
}
async fn audit(x: &Exec, action: &str) -> Vec<Value> {
    sqlx::query_scalar("SELECT data FROM audit_log WHERE action=$1 ORDER BY id").bind(action).fetch_all(&x.f.state.db.reader).await.unwrap()
}
fn listed<'a>(checkouts: &'a Value, dir: &str) -> &'a Value {
    checkouts.as_array().unwrap().iter().find(|c| c["dir"] == dir).unwrap()
}
fn bot_path(x: &Exec) -> String {
    format!("/api/v3/bots/{}", x.bot)
}
/// Records `call` of `run` as journaled in the state a dispatch left it.
async fn invoke(x: &Exec, run: Uuid, call: &ToolCall, permission: &str, result: Option<&ToolResult>, checkpoint: Value) {
    let value = serde_json::to_value(call).unwrap();
    sqlx::query("INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,result,checkpoint,fence,created_at) VALUES($1,$2,$3,$4,$5,'indeterminate',$6,$7,1,$8)")
        .bind(db::id(run)).bind(&call.id).bind(&value).bind(store::digest(&value).unwrap()).bind(permission)
        .bind(result.map(|r| serde_json::to_value(r).unwrap())).bind(&checkpoint).bind(db::ts(db::now()))
        .execute(&x.f.state.db.writer).await.unwrap();
}
async fn set_context(x: &Exec, session: Uuid, messages: &[Message]) {
    x.exec("UPDATE sessions SET context=$2 WHERE id=$1", &[&session.to_string(), &serde_json::to_string(messages).unwrap()]).await;
}
/// Session `holder` attached to the workspace, holding `dir`'s lease, whose run paused
/// (awaiting input) on an indeterminate `pull_request` (as App Platform's replaced 502
/// left the production run): its context ends with that unanswered call.
async fn paused_holder(x: &Exec, dir: &str) -> (Uuid, Uuid, ToolCall) {
    let holder = x.bound_session().await;
    let run = x.queue(holder, &x.principal).await;
    x.set_run(run, "awaiting_input").await;
    x.exec(
        "UPDATE runs SET error=$2 WHERE id=$1",
        &[&run.to_string(), "remote outcome is indeterminate: HTTP 502: App Platform replaced the response body; do not replay this mutation without reconciliation"],
    )
    .await;
    let call = ToolCall { id: "stuck-pr".into(), name: "pull_request".into(), arguments: open_pr() };
    invoke(x, run, &call, "publish", None, json!({"tool_call_id":call.id,"workspace_id":x.fake.workspace,"kind":"pull_request","phase":"dispatching"})).await;
    let mut assistant = Message::text("assistant", "");
    assistant.tool_calls = vec![call.clone()];
    sqlx::query("INSERT INTO messages(session_id,run_id,message,created_at) VALUES($1,$2,$3,$4)")
        .bind(db::id(holder)).bind(db::id(run)).bind(serde_json::to_value(&assistant).unwrap()).bind(db::ts(db::now()))
        .execute(&x.f.state.db.writer).await.unwrap();
    set_context(x, holder, &[Message::text("user", "open a PR"), assistant]).await;
    x.exec("UPDATE workspace_checkouts SET lease_session_id=$3 WHERE workspace_id=$1 AND dir=$2", &[&x.fake.workspace.to_string(), dir, &holder.to_string()]).await;
    (holder, run, call)
}

#[tokio::test]
async fn an_uncertain_pull_request_is_reissued_once_and_settles_in_the_run() {
    let x = Exec::new().await;
    let (session, runtime, run) = pushed(&x).await;
    // Buildr's 502 after GitHub opened it, replaced by App Platform: the re-issue
    // returns that open pull request instead of a duplicate.
    fault(&x, PullRequestFault::Replaced { opened: true });
    let opened = completed(&runtime, "pr", "pull_request", open_pr()).await;
    assert!(!opened.is_error, "{}", opened.content);
    assert_eq!((&opened.content["created"], &opened.content["html_url"]), (&json!(false), &json!("https://github.com/ethereumdegen/reclipr/pull/1")));
    assert!(opened.content["message"].as_str().unwrap().contains("re-issuing the same request returned the open pull request"), "{}", opened.content);
    let sent = x.fake.requests_to("POST", "/pull-request");
    assert_eq!(sent.len(), 2, "re-issued exactly once");
    assert_eq!(sent[0], sent[1], "the same request");
    // Omitted base: the checkout's recorded default branch, sent explicitly.
    assert_eq!(sent[0]["base"], "main");
    assert_eq!(x.fake.state.lock().unwrap().pull_requests.len(), 1);
    assert_eq!(x.invocation(run, "pr").await.0, "completed");
    assert!(!x.unresolved(session).await, "nothing is left unresolved");
    assert!(events(&x, run, "error").await.is_empty(), "no indeterminate pause was recorded");

    // A definite refusal (422 with GitHub's reason) is a plain error result, never re-issued.
    fault(&x, PullRequestFault::Refused { status: 422, message: "Validation Failed: base branch nope does not exist".into() });
    let refused = completed(&runtime, "refused", "pull_request", json!({"repo":"reclipr","title":"Into nope","base":"nope"})).await;
    assert!(refused.is_error && refused.content["status"] == 422, "{}", refused.content);
    assert!(refused.content["error"].as_str().unwrap().contains("base branch nope does not exist"), "{}", refused.content);
    assert_eq!(refused.disposition, None);
    assert_eq!(x.fake.requests_to("POST", "/pull-request").len(), 3);
    assert_eq!(x.invocation(run, "refused").await.0, "completed");
    assert!(!x.unresolved(session).await);
}

#[tokio::test]
async fn a_pull_request_uncertain_twice_pauses_and_reconcile_reissues_it_and_resumes_the_run() {
    let x = Exec::new().await;
    let (session, runtime, run) = pushed(&x).await;
    fault(&x, PullRequestFault::Replaced { opened: false });
    fault(&x, PullRequestFault::Replaced { opened: false });
    let ToolAction::AwaitingInput(reason) = crate::exec_tests::act(&runtime, &crate::exec_tests::call("pr", "pull_request", open_pr())).await else {
        panic!("both answers were uncertain")
    };
    assert!(reason.contains("re-issuing the same request was uncertain too"), "{reason}");
    assert_eq!(x.invocation(run, "pr").await.0, "indeterminate");
    assert_eq!(x.fake.requests_to("POST", "/pull-request").len(), 2);
    assert!(x.unresolved(session).await);
    // The agent loop pauses the run awaiting input with that reason.
    x.set_run(run, "awaiting_input").await;
    x.exec("UPDATE runs SET error=$2 WHERE id=$1", &[&run.to_string(), &reason]).await;
    let read_key = x.key("read").await;
    let listing = x.ok("GET", &format!("{}/sessions/{session}/unresolved", bot_path(&x)), Auth::Key(&read_key), None, StatusCode::OK).await;
    assert_eq!(
        (listing[0]["tool"].as_str(), listing[0]["tool_call_id"].as_str(), &listing[0]["arguments"]["title"]),
        (Some("pull_request"), Some("pr"), &json!("Add lessons"))
    );

    // Reconcile re-issues the same request once; Buildr's answer settles the call and
    // the paused run resumes, like after an approval.
    let body = x.ok("POST", &format!("{}/runs/{run}/reconcile", bot_path(&x)), Auth::Browser(&x.admin), None, StatusCode::OK).await;
    assert_eq!(body["status"], "queued", "the settled run resumes");
    let (state, result) = x.invocation(run, "pr").await;
    assert_eq!((state.as_str(), &result["content"]["created"], &result["content"]["reconciled"]), ("completed", &json!(true), &json!(true)), "{result}");
    let sent = x.fake.requests_to("POST", "/pull-request");
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[2], sent[0], "reconciliation re-issues exactly the same request");
    assert_eq!(x.fake.state.lock().unwrap().pull_requests.len(), 1);
    let settled = events(&x, run, "pull_request_settled").await;
    assert_eq!((settled.len(), &settled[0]["by"]["by"]), (1, &json!("reconcile")));
    let audited = audit(&x, "remote_jobs_reconciled").await;
    assert_eq!(
        (&audited[0]["settled_call_ids"], &audited[0]["remaining_uncertainty"], &audited[0]["automatically_resumed"]),
        (&json!(["pr"]), &json!(false), &json!(true))
    );
    assert!(!x.unresolved(session).await);
    // The resumed run gets the settled result for the waiting call, without dispatching.
    let resumed = x.claim(session, run).await;
    let again = completed(&resumed, "pr", "pull_request", open_pr()).await;
    assert_eq!(again.content["html_url"], "https://github.com/ethereumdegen/reclipr/pull/1");
    assert_eq!(x.fake.requests_to("POST", "/pull-request").len(), 3);
}

#[tokio::test]
async fn a_holder_paused_on_unresolved_operations_is_listed_unreconciled_and_named_in_refusals() {
    let x = Exec::new().await;
    let (session, runtime, _) = x.cloned().await;
    let (holder, stuck, call) = paused_holder(&x, "reclipr").await;
    let expected = json!({"session_id":holder,"holder":"unreconciled","run_id":stuck});
    let admin = Auth::Browser(&x.admin);
    let checkouts = x.ok("GET", &format!("{}/sessions/{session}/checkouts", bot_path(&x)), admin, None, StatusCode::OK).await;
    assert_eq!(listed(&checkouts, "reclipr")["lease"], expected, "awaiting input on unresolved operations is not active");
    let listing = completed(&runtime, "list", "repo_list", json!({})).await;
    assert_eq!(listed(&listing.content["checkouts"], "reclipr")["lease"], expected);
    let workspace = x.ok("GET", &format!("{}/workspace", bot_path(&x)), admin, None, StatusCode::OK).await;
    assert_eq!(listed(&workspace["checkouts"], "reclipr")["lease"], expected);
    // Refusals send the user to Starkbot's Resolve or Release lease, never to Buildr.
    let refused = completed(&runtime, "mine", "write", json!({"repo":"reclipr","path":"MINE.md","content":"mine\n"})).await;
    let message = refused.content["error"].as_str().unwrap();
    assert!(
        refused.is_error && message.contains(&format!("in run {stuck}")) && message.contains("use Resolve on its run") && message.contains("Release lease") && message.contains("not Buildr's"),
        "{message}"
    );
    // A holder awaiting only an approval is active.
    x.exec("UPDATE tool_invocations SET state='prepared',checkpoint=NULL WHERE run_id=$1", &[&stuck.to_string()]).await;
    sqlx::query("INSERT INTO approvals(id,run_id,call_id,tool_call,digest,binding,status,expires_at,created_at) VALUES($1,$2,$3,$4,'d','{}','pending',$5,$6)")
        .bind(db::id(Uuid::new_v4())).bind(db::id(stuck)).bind(&call.id).bind(serde_json::to_value(&call).unwrap())
        .bind(db::ts(db::now() + chrono::Duration::minutes(30))).bind(db::ts(db::now()))
        .execute(&x.f.state.db.writer).await.unwrap();
    let checkouts = x.ok("GET", &format!("{}/sessions/{session}/checkouts", bot_path(&x)), admin, None, StatusCode::OK).await;
    assert_eq!(listed(&checkouts, "reclipr")["lease"], json!({"session_id":holder,"holder":"active"}));
}

#[tokio::test]
async fn a_member_resolves_an_unresolved_operation_and_the_paused_run_resumes() {
    let x = Exec::new().await;
    let first = x.bound_session().await;
    x.fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    sqlx::query("INSERT INTO workspace_checkouts(workspace_id,repo,dir,default_branch,created_by_session,created_at) VALUES($1,'ethereumdegen/reclipr','reclipr','main',$2,$3)")
        .bind(db::id(x.fake.workspace)).bind(db::id(first)).bind(db::ts(db::now()))
        .execute(&x.f.state.db.writer).await.unwrap();
    let (holder, stuck, call) = paused_holder(&x, "reclipr").await;
    let viewer = x.viewer().await;
    let (member, member_principal) = x.member("member@example.com").await;
    let read_key = x.key("read").await;
    let resolve_path = format!("{}/runs/{stuck}/resolve", bot_path(&x));
    let resolve = |outcome: &str| Some(json!({"tool_call_id":call.id,"outcome":outcome}));
    // Only control authority resolves.
    for reader in [Auth::Browser(&viewer), Auth::Key(&read_key)] {
        let (status, _) = x.api("POST", &resolve_path, reader, resolve("not_applied")).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let listing = x.ok("GET", &format!("{}/sessions/{holder}/unresolved", bot_path(&x)), Auth::Browser(&viewer), None, StatusCode::OK).await;
    assert_eq!((listing.as_array().unwrap().len(), &listing[0]["run_id"], &listing[0]["run_status"]), (1, &json!(stuck), &json!("awaiting_input")));
    // A run is reached only through its bot.
    let (status, _) = x.api("POST", &format!("/api/v3/bots/{}/runs/{stuck}/resolve", Uuid::new_v4()), Auth::Browser(&member), resolve("not_applied")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let run = x.ok("POST", &resolve_path, Auth::Browser(&member), resolve("not_applied"), StatusCode::OK).await;
    assert_eq!(run["status"], "queued", "nothing else is unresolved, so the paused run resumes");
    let (state, result) = x.invocation(stuck, &call.id).await;
    assert_eq!(
        (state.as_str(), &result["is_error"], &result["disposition"], &result["content"]["outcome"]),
        ("completed", &json!(true), &json!("remote_not_started"), &json!("not_applied"))
    );
    assert!(result["content"]["error"].as_str().unwrap().contains("confirmed it did not happen"), "{result}");
    let resolved = events(&x, stuck, "operation_resolved").await;
    assert_eq!((&resolved[0]["user_id"], &resolved[0]["outcome"], &resolved[0]["tool"]), (&json!(member_principal.user_id), &json!("not_applied"), &json!("pull_request")));
    assert_eq!(audit(&x, "operation_resolved").await.len(), 1);
    assert!(!x.unresolved(holder).await);
    assert_eq!(x.fake.requests_to("POST", "/pull-request").len(), 0, "resolving never dispatches");
    let (status, _) = x.api("POST", &resolve_path, Auth::Browser(&member), resolve("applied")).await;
    assert_eq!(status, StatusCode::CONFLICT, "already settled");

    // `applied` on an ended run: success by attestation, the unknown result in the
    // session's context replaced, and the run stays ended.
    x.set_run(stuck, "succeeded").await;
    let ended = x.queue(holder, &x.principal).await;
    x.set_run(ended, "cancelled").await;
    x.exec("UPDATE runs SET cancel_requested=1 WHERE id=$1", &[&ended.to_string()]).await;
    let build = ToolCall { id: "stuck-build".into(), name: "build".into(), arguments: json!({"repo":"reclipr","cmd":"cargo build"}) };
    let unknown = ToolResult {
        content: json!({"error":"The originating run ended (cancelled) before this tool result was recorded."}),
        is_error: true,
        remote_job_id: None,
        disposition: Some("interrupted_remote_unknown".into()),
    };
    invoke(&x, ended, &build, "shell", Some(&unknown), json!({"tool_call_id":build.id,"workspace_id":x.fake.workspace,"job_id":Uuid::new_v4(),"kind":"build","phase":"polling"})).await;
    let mut assistant = Message::text("assistant", "");
    assistant.tool_calls = vec![build.clone()];
    let mut tool = Message::text("tool", serde_json::to_string(&unknown).unwrap());
    tool.tool_call_id = Some(build.id.clone());
    tool.is_error = true;
    set_context(&x, holder, &[assistant, tool]).await;
    assert!(x.unresolved(holder).await);
    let run = x.ok("POST", &format!("{}/runs/{ended}/resolve", bot_path(&x)), Auth::Browser(&x.admin), Some(json!({"tool_call_id":build.id,"outcome":"applied"})), StatusCode::OK).await;
    assert_eq!(run["status"], "cancelled", "an ended run stays ended");
    let (_, result) = x.invocation(ended, &build.id).await;
    assert_eq!((&result["is_error"], &result["disposition"], &result["content"]["outcome"]), (&json!(false), &json!("remote_finished"), &json!("applied")));
    let replaced: ToolResult = serde_json::from_str(context(&x, holder).await[1]["text"].as_str().unwrap()).unwrap();
    assert_eq!(replaced.disposition.as_deref(), Some("remote_finished"), "the session's next run is not parked on it");
    assert!(!x.unresolved(holder).await);
}

async fn release(x: &Exec, auth: Auth<'_>, dir: &str, holder: Uuid) -> (StatusCode, Value) {
    x.api("POST", &format!("{}/workspace/release-lease", bot_path(x)), auth, Some(json!({"dir":dir,"session_id":holder}))).await
}
async fn can_release(x: &Exec, browser: &Browser) -> Value {
    x.ok("GET", &format!("{}/workspace", bot_path(x)), Auth::Browser(browser), None, StatusCode::OK).await["can_release_leases"].clone()
}

#[tokio::test]
async fn the_bots_owner_or_an_admin_force_releases_a_stuck_sessions_lease() {
    let x = Exec::new().await;
    let (session, runtime, _) = x.cloned().await;
    let (holder, stuck, call) = paused_holder(&x, "reclipr").await;
    let (member, member_principal) = x.member("member@example.com").await;
    let viewer = x.viewer().await;
    let read_key = x.key("read").await;
    // A plain member (not the bot's creator), a viewer and a read key are refused.
    for actor in [&member, &viewer] {
        assert_eq!(release(&x, Auth::Browser(actor), "reclipr", holder).await.0, StatusCode::FORBIDDEN);
        assert_eq!(can_release(&x, actor).await, json!(false));
    }
    assert_eq!(release(&x, Auth::Key(&read_key), "reclipr", holder).await.0, StatusCode::FORBIDDEN);
    assert_eq!(can_release(&x, &x.admin).await, json!(true));
    // Another bot's id is unknown; a stale view of the holder is refused.
    let (status, _) = x.api("POST", &format!("/api/v3/bots/{}/workspace/release-lease", Uuid::new_v4()), Auth::Browser(&x.admin), Some(json!({"dir":"reclipr","session_id":holder}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(release(&x, Auth::Browser(&x.admin), "reclipr", Uuid::new_v4()).await.0, StatusCode::CONFLICT);
    assert_eq!(x.lease("reclipr").await, Some(holder));

    let (status, released) = release(&x, Auth::Browser(&x.admin), "reclipr", holder).await;
    assert_eq!(status, StatusCode::OK, "{released}");
    assert_eq!(
        (&released["previous_session_id"], &released["cancelled_run_ids"], &released["dirty"]),
        (&json!(holder), &json!([stuck]), &json!(false))
    );
    assert_eq!(released["abandoned"], json!([{"run_id":stuck,"tool_call_id":call.id,"tool":"pull_request"}]));
    assert!(released["message"].as_str().unwrap().contains("clean"), "{released}");
    assert_eq!(run_status(&x, stuck).await, "cancelled");
    assert_eq!(x.lease("reclipr").await, None);
    let (state, result) = x.invocation(stuck, &call.id).await;
    assert_eq!((state.as_str(), &result["disposition"], &result["content"]["outcome"]), ("completed", &json!("remote_unknown_settled"), &json!("abandoned")));
    let abandoned = events(&x, stuck, "operation_abandoned").await;
    assert_eq!((abandoned.len(), &abandoned[0]["user_id"]), (1, &json!(x.principal.user_id)));
    assert!(!x.unresolved(holder).await);
    // The holder's context carries the abandoned result, not an unknown one.
    let settled: ToolResult = serde_json::from_str(context(&x, holder).await.as_array().unwrap().last().unwrap()["text"].as_str().unwrap()).unwrap();
    assert_eq!(settled.disposition.as_deref(), Some("remote_unknown_settled"));
    assert_eq!(x.fake.requests_to("POST", "/pull-request").len(), 0);
    // Another session now takes the checkout.
    let mine = completed(&runtime, "mine", "write", json!({"repo":"reclipr","path":"MINE.md","content":"mine\n"})).await;
    assert!(!mine.is_error, "{}", mine.content);
    assert_eq!(x.lease("reclipr").await, Some(session));

    // The bot's creator may release even as a plain member.
    x.exec("UPDATE bots SET created_by=$2 WHERE id=$1", &[&x.bot.to_string(), &member_principal.user_id.to_string()]).await;
    assert_eq!(can_release(&x, &member).await, json!(true));
    let (status, released) = release(&x, Auth::Browser(&member), "reclipr", session).await;
    assert_eq!(status, StatusCode::OK, "{released}");
    assert_eq!(released["dirty"], json!(true), "the new holder's uncommitted file stays");
    assert_eq!(released["stopping_run_ids"].as_array().unwrap().len(), 1, "the holder's running run is asked to stop");
    assert!(released["message"].as_str().unwrap().contains("orphaned checkout"), "{released}");
    assert!(x.fake.dir("reclipr").join("MINE.md").exists(), "files are never touched");
    assert_eq!(x.lease("reclipr").await, None);
    let audited = audit(&x, "checkout_lease_released").await;
    assert_eq!(audited.len(), 2);
    assert_eq!(id(&audited[1], "previous_session_id"), session);
}
