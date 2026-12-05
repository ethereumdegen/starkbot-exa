//! Workspace checkout leases on SQLite with the loopback Buildr simulator: a lease moves
//! only from an idle holder of a clean tree; uncommitted changes nobody owns (or an idle
//! holder's) are adopted only with the user's exact approval, re-verified against the
//! approved fingerprint; a clean takeover starts from a freshly fetched base; shell is
//! guarded by other sessions' leases and flags changes to an idle holder's tree.
use crate::{
    db,
    exec_tests::{Exec, act, call, result},
    runtime::RunRuntime,
};
use serde_json::{Value, json};
use starkbot_agent::ToolAction;
use starkbot_core::{Permission, Policy, ToolCall};
use uuid::Uuid;

/// Clones reclipr through the runtime (lease stays free), then leaves uncommitted changes
/// behind as a stale workspace checkpoint would: a modified and an untracked file.
async fn orphaned_checkout(x: &Exec, runtime: &RunRuntime) {
    let cloned = act(runtime, &call("clone", "repo_clone", json!({"repo":"ethereumdegen/reclipr"}))).await;
    assert!(matches!(&cloned, ToolAction::Completed(result) if !result.is_error));
    std::fs::write(x.fake.dir("reclipr").join("README.md"), "# resurrected edit\n").unwrap();
    std::fs::write(x.fake.dir("reclipr").join("stale.txt"), "left behind\n").unwrap();
}
fn write_notes() -> ToolCall {
    call("w1", "write", json!({"repo":"reclipr","path":"NOTES.md","content":"task notes\n"}))
}
/// The pending adoption request of `run`: it names the checkout, its files and fingerprint.
async fn requested(x: &Exec, run: Uuid) -> Value {
    let tool_call = x.value("SELECT tool_call FROM approvals WHERE run_id=$1 AND call_id='w1:adopt' AND status='pending'", run).await;
    assert_eq!(tool_call["name"], "adopt_checkout");
    tool_call["arguments"].clone()
}
/// An idle holder of `dir` (no queued, running or awaiting-input run, no unresolved effects).
async fn idle_holder(x: &Exec, holder: Uuid, dir: &str) {
    x.exec("UPDATE workspace_checkouts SET lease_session_id=$3 WHERE workspace_id=$1 AND dir=$2", &[&x.fake.workspace.to_string(), dir, &holder.to_string()]).await;
    x.ended_run(holder, "succeeded").await;
}
async fn granted() -> (Exec, Uuid) {
    let x = Exec::new().await;
    let session = x.bound_session().await;
    (x, session)
}

#[test]
fn checkout_adoption_is_never_granted_by_policy() {
    assert!(!Policy::requested().allows(&Permission::CheckoutAdoption));
}

#[tokio::test]
async fn approved_adoption_takes_the_lease_and_runs_the_call_with_a_review_notice() {
    let (x, session) = granted().await;
    let (runtime, run) = x.runtime(session).await;
    orphaned_checkout(&x, &runtime).await;
    // Every policy permission is granted, yet adopting needs the human.
    assert!(matches!(act(&runtime, &write_notes()).await, ToolAction::AwaitingInput(reason) if reason.contains("adopt")));
    let request = requested(&x, run).await;
    assert_eq!((&request["repo"], &request["dir"], &request["workspace_id"]), (&json!("ethereumdegen/reclipr"), &json!("reclipr"), &json!(x.fake.workspace)));
    assert_eq!(request["files"], json!([{"status":"M","path":"README.md"},{"status":"??","path":"stale.txt"}]));
    assert_eq!(request["files_total"], 2);
    assert!(request["fingerprint"].as_str().is_some_and(|f| f.len() == 64));
    assert_eq!(request["for_call"], json!({"id":"w1","name":"write"}));
    assert_eq!(x.value("SELECT permission FROM tool_invocations WHERE run_id=$1 AND call_id='w1:adopt'", run).await, "checkoutadoption");
    assert!(!x.fake.dir("reclipr").join("NOTES.md").exists(), "nothing runs before approval");
    assert_eq!(x.lease("reclipr").await, None);
    // Waiting again does not request a second approval.
    assert!(matches!(act(&runtime, &write_notes()).await, ToolAction::AwaitingInput(_)));
    assert_eq!(x.count("SELECT count(*) FROM approvals WHERE run_id=$1", run).await, 1);

    x.resolve(run, "w1:adopt", true, None, &x.principal).await;
    let wrote = result(act(&runtime, &write_notes()).await);
    assert!(!wrote.is_error, "{:?}", wrote.content);
    let adopted = &wrote.content["adopted_checkout"];
    assert_eq!(adopted["files"], request["files"]);
    assert!(adopted["notice"].as_str().unwrap().contains("git checkout --"), "{adopted}");
    assert_eq!(x.lease("reclipr").await, Some(session));
    assert_eq!(std::fs::read_to_string(x.fake.dir("reclipr").join("NOTES.md")).unwrap(), "task notes\n");
    assert_eq!(std::fs::read_to_string(x.fake.dir("reclipr").join("README.md")).unwrap(), "# resurrected edit\n", "adopted changes are kept");
    let event = x.value("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_adopted'", run).await;
    assert_eq!((&event["repo"], &event["dir"], &event["previous"]), (&json!("ethereumdegen/reclipr"), &json!("reclipr"), &Value::Null));
    assert_eq!(event["files"], request["files"]);
    assert_eq!(x.value("SELECT status FROM approvals WHERE run_id=$1 AND call_id='w1:adopt'", run).await, "consumed");
    // The holder keeps working on its now-owned tree without further approvals.
    let next = result(act(&runtime, &call("w2", "write", json!({"repo":"reclipr","path":"MORE.md","content":"x\n"}))).await);
    assert!(!next.is_error && next.content.get("adopted_checkout").is_none(), "{:?}", next.content);
}

#[tokio::test]
async fn changes_after_the_request_refuse_adoption_and_keep_the_lease_free() {
    let (x, session) = granted().await;
    let (runtime, run) = x.runtime(session).await;
    orphaned_checkout(&x, &runtime).await;
    assert!(matches!(act(&runtime, &write_notes()).await, ToolAction::AwaitingInput(_)));
    requested(&x, run).await;
    std::fs::write(x.fake.dir("reclipr").join("stale.txt"), "edited after the request\n").unwrap();
    x.resolve(run, "w1:adopt", true, None, &x.principal).await;
    let refused = result(act(&runtime, &write_notes()).await);
    assert!(refused.is_error && refused.content["error"].as_str().unwrap().contains("changed since you approved"), "{:?}", refused.content);
    assert_eq!(x.lease("reclipr").await, None);
    assert!(!x.fake.dir("reclipr").join("NOTES.md").exists());
    assert_eq!(x.value("SELECT status FROM approvals WHERE run_id=$1 AND call_id='w1:adopt'", run).await, "expired");
    assert_eq!(x.count("SELECT count(*) FROM events WHERE run_id=$1 AND kind='checkout_adopted'", run).await, 0);
}

#[tokio::test]
async fn declined_adoption_changes_nothing_and_explains_why() {
    let (x, session) = granted().await;
    let (runtime, run) = x.runtime(session).await;
    orphaned_checkout(&x, &runtime).await;
    assert!(matches!(act(&runtime, &write_notes()).await, ToolAction::AwaitingInput(_)));
    x.resolve(run, "w1:adopt", false, None, &x.principal).await;
    let declined = result(act(&runtime, &write_notes()).await);
    let message = declined.content["error"].as_str().unwrap();
    assert!(declined.is_error && message.contains("declined") && message.contains("stay as they are"), "{message}");
    assert_eq!(x.lease("reclipr").await, None);
    assert!(!x.fake.dir("reclipr").join("NOTES.md").exists());
    assert_eq!(std::fs::read_to_string(x.fake.dir("reclipr").join("README.md")).unwrap(), "# resurrected edit\n");
    // The adoption request is no model tool call: no transcript entry belongs to it.
    let entries: i64 = sqlx::query_scalar("SELECT count(*) FROM messages WHERE session_id=$1 AND json_extract(message,'$.tool_call_id')='w1:adopt'")
        .bind(db::id(session)).fetch_one(&x.f.state.db.reader).await.unwrap();
    assert_eq!(entries, 0);
    assert_eq!(x.invocation(run, "w1").await.0, "completed");
}

#[tokio::test]
async fn a_lease_held_by_an_active_session_is_refused_without_an_adoption_request() {
    let (x, session) = granted().await;
    let holder = x.session(Policy::default()).await;
    let (runtime, run) = x.runtime(session).await;
    orphaned_checkout(&x, &runtime).await;
    x.exec("UPDATE workspace_checkouts SET lease_session_id=$2 WHERE workspace_id=$1 AND dir='reclipr'", &[&x.fake.workspace.to_string(), &holder.to_string()]).await;
    let holder_run = x.ended_run(holder, "running").await;
    for (index, status) in ["running", "awaiting_input"].into_iter().enumerate() {
        x.set_run(holder_run, status).await;
        let refused = result(act(&runtime, &call(&format!("w{index}"), "write", json!({"repo":"reclipr","path":"NOTES.md","content":"x\n"}))).await);
        assert!(refused.is_error && refused.content["error"].as_str().unwrap().contains(&holder.to_string()), "{:?}", refused.content);
        // The shell guard: another active session's lease blocks shell anywhere.
        for (name, cmd) in [("bash", "ls"), ("test", "true")] {
            let shell = result(act(&runtime, &call(&format!("{name}{index}"), name, json!({"repo":"app","cmd":cmd}))).await);
            let message = shell.content["error"].as_str().unwrap();
            assert!(shell.is_error && message.contains(&holder.to_string()) && message.contains("active session"), "{status} {name}: {message}");
        }
    }
    assert_eq!(x.count("SELECT count(*) FROM approvals WHERE run_id=$1", run).await, 0);
    assert_eq!(x.lease("reclipr").await, Some(holder));
    assert_eq!(x.count("SELECT count(*) FROM events WHERE run_id=$1 AND kind='checkout_lease_reclaimed'", run).await, 0);
}

#[tokio::test]
async fn an_idle_holders_clean_lease_no_longer_blocks_shell_and_is_reclaimed() {
    let (x, session) = granted().await;
    let holder = x.session(Policy::default()).await;
    let (runtime, run) = x.runtime(session).await;
    let cloned = result(act(&runtime, &call("clone", "repo_clone", json!({"repo":"ethereumdegen/reclipr"}))).await);
    assert!(!cloned.is_error, "{:?}", cloned.content);
    idle_holder(&x, holder, "reclipr").await;
    let ran = result(act(&runtime, &call("b1", "bash", json!({"repo":"app","cmd":"ls"}))).await);
    assert!(!ran.is_error, "{:?}", ran.content);
    assert_eq!(x.lease("reclipr").await, None, "the idle clean lease was released");
    let event = x.value("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_lease_reclaimed'", run).await;
    assert_eq!((&event["previous"], &event["dir"], &event["repo"]), (&json!(holder), &json!("reclipr"), &json!("ethereumdegen/reclipr")));
    // A clean lease held by an idle session also transfers to a mutating call there.
    x.exec("UPDATE workspace_checkouts SET lease_session_id=$2 WHERE workspace_id=$1 AND dir='reclipr'", &[&x.fake.workspace.to_string(), &holder.to_string()]).await;
    let wrote = result(act(&runtime, &write_notes()).await);
    assert!(!wrote.is_error, "{:?}", wrote.content);
    assert_eq!(x.lease("reclipr").await, Some(session));
    let acquired = x.value("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_lease_acquired' AND json_extract(data,'$.dir')='reclipr'", run).await;
    assert_eq!(acquired["previous_session_id"], json!(holder));
}

#[tokio::test]
async fn an_idle_holders_dirty_checkout_is_taken_over_only_with_approval() {
    let (x, session) = granted().await;
    let holder = x.session(Policy::default()).await;
    let (runtime, run) = x.runtime(session).await;
    orphaned_checkout(&x, &runtime).await;
    idle_holder(&x, holder, "reclipr").await;
    // Its uncommitted changes do not block shell elsewhere (nothing is taken over).
    let shell = result(act(&runtime, &call("b1", "bash", json!({"repo":"app","cmd":"ls"}))).await);
    assert!(!shell.is_error && shell.content.get("warning").is_none(), "{:?}", shell.content);
    assert_eq!(x.lease("reclipr").await, Some(holder));
    assert!(matches!(act(&runtime, &write_notes()).await, ToolAction::AwaitingInput(reason) if reason.contains("take over") && reason.contains(&holder.to_string())));
    let request = requested(&x, run).await;
    assert_eq!(request["previous"], json!(holder));
    assert_eq!(x.lease("reclipr").await, Some(holder));
    x.resolve(run, "w1:adopt", true, None, &x.principal).await;
    let wrote = result(act(&runtime, &write_notes()).await);
    assert!(!wrote.is_error, "{:?}", wrote.content);
    assert!(wrote.content["adopted_checkout"]["notice"].as_str().unwrap().contains(&holder.to_string()));
    assert_eq!(x.lease("reclipr").await, Some(session));
    let event = x.value("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_adopted'", run).await;
    assert_eq!(event["previous"], json!(holder));
}

/// A `test` call in this session's own checkout reaches every directory of the shared
/// workspace: an idle holder's uncommitted changes elsewhere must not block it, and a
/// change to them by the call is flagged (foreign fingerprints before and after).
#[tokio::test]
async fn an_idle_holders_dirty_checkout_does_not_block_shell_elsewhere_and_changes_to_it_are_flagged() {
    let (x, session) = granted().await;
    let holder = x.session(Policy::default()).await;
    let (runtime, run) = x.runtime(session).await;
    orphaned_checkout(&x, &runtime).await;
    idle_holder(&x, holder, "reclipr").await;
    let modified = || async {
        sqlx::query_scalar::<_, Value>("SELECT data FROM events WHERE run_id=$1 AND kind='foreign_checkout_modified' ORDER BY id")
            .bind(db::id(run)).fetch_all(&x.f.state.db.reader).await.unwrap()
    };
    // Unchanged: the test runs with no warning and no event; nothing is taken over.
    let tested = result(act(&runtime, &call("t1", "test", json!({"repo":"app","cmd":"echo ok > result.txt"}))).await);
    assert!(!tested.is_error && tested.content.get("warning").is_none(), "{:?}", tested.content);
    assert_eq!(std::fs::read_to_string(x.fake.dir("app").join("result.txt")).unwrap(), "ok\n", "the test ran in app");
    assert!(modified().await.is_empty());
    assert_eq!(x.lease("reclipr").await, Some(holder));
    assert_eq!(x.count("SELECT count(*) FROM approvals WHERE run_id=$1", run).await, 0);
    // A failing test that changes the idle holder's tree: its own result, plus a warning and the event.
    let tested = result(act(&runtime, &call("t2", "test", json!({"repo":"app","cmd":"echo touched >> ../reclipr/stale.txt; exit 3"}))).await);
    assert!(tested.is_error && tested.content["exit_code"] == 3, "{:?}", tested.content);
    let warning = tested.content["warning"].as_str().unwrap();
    assert!(warning.contains("WARNING") && warning.contains("ethereumdegen/reclipr") && warning.contains(&holder.to_string()) && warning.contains("never modify other checkouts from shell"), "{warning}");
    let events = modified().await;
    assert_eq!(events.len(), 1, "{events:?}");
    let event = &events[0];
    assert_eq!((&event["repo"], &event["dir"], &event["holder"], &event["tool_call_id"]), (&json!("ethereumdegen/reclipr"), &json!("reclipr"), &json!(holder), &json!("t2")));
    let (before, after) = (event["before"].as_str().unwrap(), event["after"].as_str().unwrap());
    assert!(before.len() == 64 && after.len() == 64 && before != after, "{event}");
    // The journal keeps the warning with the completed result.
    let journaled = x.invocation(run, "t2").await.1;
    let checkpoint = x.value("SELECT checkpoint FROM tool_invocations WHERE run_id=$1 AND call_id='t2'", run).await;
    assert_eq!((&checkpoint["result"]["content"]["warning"], &journaled["content"]["warning"]), (&json!(warning), &json!(warning)), "{journaled}");
    // bash is watched the same way; the next call compares against the tree as it is now.
    let ran = result(act(&runtime, &call("b1", "bash", json!({"repo":"app","cmd":"rm ../reclipr/stale.txt"}))).await);
    assert!(!ran.is_error && ran.content["warning"].as_str().unwrap().contains("ethereumdegen/reclipr"), "{:?}", ran.content);
    let events = modified().await;
    assert_eq!((events.len(), &events[1]["before"]), (2, &json!(after)));
    assert_eq!(x.lease("reclipr").await, Some(holder), "detection never takes the lease");
}

#[tokio::test]
async fn taking_over_an_idle_holders_checkout_refuses_after_fingerprint_drift() {
    let (x, session) = granted().await;
    let holder = x.session(Policy::default()).await;
    let (runtime, run) = x.runtime(session).await;
    orphaned_checkout(&x, &runtime).await;
    idle_holder(&x, holder, "reclipr").await;
    assert!(matches!(act(&runtime, &write_notes()).await, ToolAction::AwaitingInput(_)));
    std::fs::write(x.fake.dir("reclipr").join("stale.txt"), "changed after the request\n").unwrap();
    x.resolve(run, "w1:adopt", true, None, &x.principal).await;
    let refused = result(act(&runtime, &write_notes()).await);
    assert!(refused.is_error && refused.content["error"].as_str().unwrap().contains("changed since you approved"), "{:?}", refused.content);
    assert_eq!(x.lease("reclipr").await, Some(holder), "the previous holder keeps its lease");
}

#[tokio::test]
async fn a_holder_that_became_active_after_approval_is_not_adopted_from() {
    let (x, session) = granted().await;
    let holder = x.session(Policy::default()).await;
    let (runtime, run) = x.runtime(session).await;
    orphaned_checkout(&x, &runtime).await;
    idle_holder(&x, holder, "reclipr").await;
    assert!(matches!(act(&runtime, &write_notes()).await, ToolAction::AwaitingInput(_)));
    x.resolve(run, "w1:adopt", true, None, &x.principal).await;
    // The holder queued a new run meanwhile: the compare-and-set re-checks idleness.
    x.queue(holder, &x.principal).await;
    let refused = result(act(&runtime, &write_notes()).await);
    assert!(refused.is_error, "{:?}", refused.content);
    assert_eq!(x.lease("reclipr").await, Some(holder));
    assert_eq!(x.count("SELECT count(*) FROM events WHERE run_id=$1 AND kind='checkout_adopted'", run).await, 0);
}

#[tokio::test]
async fn adopting_a_dirty_tree_keeps_its_head_and_says_where_it_stands() {
    let (x, session) = granted().await;
    let holder = x.session(Policy::default()).await;
    let (runtime, run) = x.runtime(session).await;
    let cloned = result(act(&runtime, &call("clone", "repo_clone", json!({"repo":"ethereumdegen/reclipr"}))).await);
    assert!(!cloned.is_error, "{:?}", cloned.content);
    // The idle holder left one unmerged commit on its branch, plus uncommitted work.
    let theirs = format!("starkbot/{holder}");
    x.fake.git("reclipr", &["switch", "--quiet", "-c", &theirs]);
    std::fs::write(x.fake.dir("reclipr").join("theirs.txt"), "committed\n").unwrap();
    x.fake.git("reclipr", &["add", "-A"]);
    x.fake.git("reclipr", &["-c", "user.name=t", "-c", "user.email=t@x", "commit", "--quiet", "-m", "Their unmerged work"]);
    std::fs::write(x.fake.dir("reclipr").join("README.md"), "# uncommitted\n").unwrap();
    let head = x.fake.git("reclipr", &["rev-parse", "HEAD"]);
    idle_holder(&x, holder, "reclipr").await;
    assert!(matches!(act(&runtime, &write_notes()).await, ToolAction::AwaitingInput(_)));
    x.resolve(run, "w1:adopt", true, None, &x.principal).await;
    let wrote = result(act(&runtime, &write_notes()).await);
    assert!(!wrote.is_error, "{:?}", wrote.content);
    assert_eq!(x.fake.git("reclipr", &["symbolic-ref", "--short", "HEAD"]), theirs, "adoption changes no branch");
    assert_eq!(x.fake.git("reclipr", &["rev-parse", "HEAD"]), head, "adoption changes no HEAD");
    let adopted = &wrote.content["adopted_checkout"];
    let notice = adopted["notice"].as_str().unwrap();
    assert!(notice.contains(&format!("branch {theirs} at {head}")) && notice.contains("1 commit(s) ahead of and 0 behind origin/main"), "{notice}");
    assert_eq!(adopted["base"], json!({"base":"origin/main","known":true,"ahead":1,"behind":0}));
    assert!(wrote.content.get("checkout_synced").is_none() && x.fake.requests_to("POST", "/git").is_empty(), "a dirty adoption never syncs");
}

#[tokio::test]
async fn an_idle_sessions_app_lease_keeps_its_rules() {
    let (x, session) = granted().await;
    let holder = x.session(Policy::default()).await;
    let (runtime, run) = x.runtime(session).await;
    let cloned = result(act(&runtime, &call("clone", "repo_clone", json!({"repo":"ethereumdegen/reclipr"}))).await);
    assert!(!cloned.is_error, "{:?}", cloned.content);
    idle_holder(&x, holder, "app").await;
    // app has no git history to fingerprint, so a change by shell could not be detected.
    for (name, cmd) in [("bash", "ls"), ("test", "true")] {
        let shell = result(act(&runtime, &call(&format!("{name}1"), name, json!({"repo":"reclipr","cmd":cmd}))).await);
        let message = shell.content["error"].as_str().unwrap();
        assert!(shell.is_error && message.contains(&holder.to_string()) && message.contains("idle session") && message.contains("could not be detected"), "{name}: {message}");
    }
    let write = result(act(&runtime, &call("w2", "write", json!({"repo":"app","path":"x.txt","content":"x\n"}))).await);
    assert!(write.is_error && write.content["error"].as_str().unwrap().contains("no git history"), "{:?}", write.content);
    assert_eq!(x.lease("app").await, Some(holder));
    assert_eq!(x.count("SELECT count(*) FROM approvals WHERE run_id=$1", run).await, 0);
    let listed = result(act(&runtime, &call("list", "repo_list", json!({}))).await);
    let message = listed.content["message"].as_str().unwrap();
    assert!(message.contains("app checkout is held by an idle session") && !message.contains("idle sessions (app)"), "{message}");
}

#[tokio::test]
async fn checkout_listings_show_whether_another_sessions_lease_holder_is_idle_or_active() {
    let (x, session) = granted().await;
    let (holder, newcomer) = (x.session(Policy::default()).await, x.session(Policy::requested()).await);
    let (own, own_run) = x.runtime(session).await;
    let cloned = result(act(&own, &call("clone", "repo_clone", json!({"repo":"ethereumdegen/reclipr"}))).await);
    assert!(!cloned.is_error, "{:?}", cloned.content);
    let reclipr = |listing: &Value| listing["checkouts"].as_array().unwrap().iter().find(|c| c["dir"] == "reclipr").cloned().unwrap();
    idle_holder(&x, holder, "reclipr").await;
    let listed = result(act(&own, &call("list1", "repo_list", json!({}))).await);
    assert_eq!(reclipr(&listed.content)["lease"], json!({"session_id":holder,"holder":"idle"}));
    assert_eq!(reclipr(&listed.content)["lease_session_id"], json!(holder), "existing fields are kept");
    let message = listed.content["message"].as_str().unwrap();
    assert!(message.contains("idle sessions (ethereumdegen/reclipr) do not block") && !message.contains("active sessions"), "{message}");
    assert!(message.contains("do not block shell") && message.contains("never modify those checkouts from shell") && !message.contains("app checkout is held"), "{message}");
    // While the holder has a running run it is active.
    let holder_run = x.ended_run(holder, "running").await;
    let listed = result(act(&own, &call("list2", "repo_list", json!({}))).await);
    assert_eq!(reclipr(&listed.content)["lease"], json!({"session_id":holder,"holder":"active"}));
    assert!(listed.content["message"].as_str().unwrap().contains("Active holders block"));
    // The current session's own lease carries no holder state or message.
    x.exec("UPDATE workspace_checkouts SET lease_session_id=$2 WHERE workspace_id=$1 AND dir='reclipr'", &[&x.fake.workspace.to_string(), &session.to_string()]).await;
    let listed = result(act(&own, &call("list3", "repo_list", json!({}))).await);
    assert!(listed.content["checkouts"].as_array().unwrap().iter().all(|c| c.get("lease").is_none()), "{:?}", listed.content);
    assert_eq!(reclipr(&listed.content)["lease_session_id"], json!(session));
    assert!(listed.content.get("message").is_none(), "{:?}", listed.content);
    // Another session attaching once every run finished sees the idle holder.
    x.exec("UPDATE workspace_checkouts SET lease_session_id=$2 WHERE workspace_id=$1 AND dir='reclipr'", &[&x.fake.workspace.to_string(), &holder.to_string()]).await;
    x.set_run(holder_run, "succeeded").await;
    x.set_run(own_run, "succeeded").await;
    let (attacher, _) = x.runtime(newcomer).await;
    let attached = result(act(&attacher, &call("attach", "workspace_create", json!({}))).await);
    assert!(!attached.is_error, "{:?}", attached.content);
    assert_eq!(reclipr(&attached.content)["lease"], json!({"session_id":holder,"holder":"idle"}));
    assert!(attached.content["message"].as_str().unwrap().contains("asks the user's approval to take them over"), "{:?}", attached.content);
}

#[tokio::test]
async fn a_clean_takeover_starts_from_a_freshly_fetched_base() {
    let (x, session) = granted().await;
    let holder = x.session(Policy::default()).await;
    let (runtime, run) = x.runtime(session).await;
    let cloned = result(act(&runtime, &call("clone", "repo_clone", json!({"repo":"ethereumdegen/reclipr"}))).await);
    assert!(!cloned.is_error, "{:?}", cloned.content);
    // Upstream moved on after the clone; an idle holder left the tree clean.
    let upstream = x.fake.upstream_commit("reclipr", "main", "UPSTREAM.md", "new upstream\n");
    idle_holder(&x, holder, "reclipr").await;
    let wrote = result(act(&runtime, &write_notes()).await);
    assert!(!wrote.is_error, "{:?}", wrote.content);
    assert_eq!(wrote.content["checkout_synced"]["base"], "origin/main", "{:?}", wrote.content);
    assert!(x.fake.dir("reclipr").join("UPSTREAM.md").exists(), "the takeover fetched the fresh base");
    assert!(x.fake.git("reclipr", &["log", "--format=%H"]).contains(&upstream));
    assert_eq!(x.lease("reclipr").await, Some(session));
    let synced = x.value("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_synced'", run).await;
    assert_eq!((&synced["dir"], &synced["base"]), (&json!("reclipr"), &json!("origin/main")));
}

#[tokio::test]
async fn a_failed_base_fetch_refuses_the_call_and_leaves_the_lease_free() {
    let (x, session) = granted().await;
    let (runtime, run) = x.runtime(session).await;
    let cloned = result(act(&runtime, &call("clone", "repo_clone", json!({"repo":"ethereumdegen/reclipr"}))).await);
    assert!(!cloned.is_error, "{:?}", cloned.content);
    x.fake.state.lock().unwrap().pull_failure = Some("fatal: unable to access github.com".into());
    let refused = result(act(&runtime, &write_notes()).await);
    let message = refused.content["error"].as_str().unwrap();
    assert!(refused.is_error && message.contains("could not update ethereumdegen/reclipr") && message.contains("origin/main; retry"), "{message}");
    assert!(!x.fake.dir("reclipr").join("NOTES.md").exists());
    assert_eq!(x.lease("reclipr").await, None, "the lease is released so the next call syncs again");
    assert_eq!(x.count("SELECT count(*) FROM events WHERE run_id=$1 AND kind='checkout_lease_released'", run).await, 1);
    // Once the fetch works, the retried call syncs and writes.
    x.fake.state.lock().unwrap().pull_failure = None;
    let wrote = result(act(&runtime, &call("w2", "write", json!({"repo":"reclipr","path":"NOTES.md","content":"task notes\n"}))).await);
    assert!(!wrote.is_error && wrote.content["checkout_synced"]["base"] == "origin/main", "{:?}", wrote.content);
    assert_eq!(x.lease("reclipr").await, Some(session));
}

#[tokio::test]
async fn a_returning_session_continues_on_its_own_branch() {
    let (x, session) = granted().await;
    let other = x.session(Policy::default()).await;
    let (runtime, run) = x.runtime(session).await;
    let cloned = result(act(&runtime, &call("clone", "repo_clone", json!({"repo":"ethereumdegen/reclipr"}))).await);
    assert!(!cloned.is_error, "{:?}", cloned.content);
    assert!(!result(act(&runtime, &write_notes()).await).is_error);
    let committed = result(act(&runtime, &call("c1", "git", json!({"op":"commit","message":"Mine","repo":"reclipr"}))).await);
    assert!(!committed.is_error, "{:?}", committed.content);
    let mine = format!("starkbot/{session}");
    let branch = x.value("SELECT json_extract(data,'$.branch') FROM events WHERE run_id=$1 AND kind='checkout_branch_created'", run).await;
    assert_eq!(branch, json!(mine), "the first commit records the session branch");
    // Another (now idle) session took the clean tree to its fresh base meanwhile.
    x.fake.git("reclipr", &["switch", "--quiet", "--detach", "origin/main"]);
    idle_holder(&x, other, "reclipr").await;
    let wrote = result(act(&runtime, &call("w2", "write", json!({"repo":"reclipr","path":"MORE.md","content":"more\n"}))).await);
    assert!(!wrote.is_error, "{:?}", wrote.content);
    assert_eq!(x.fake.git("reclipr", &["symbolic-ref", "--short", "HEAD"]), mine);
    assert_eq!(x.fake.git("reclipr", &["log", "-1", "--format=%s"]), "Mine");
    assert!(wrote.content.get("checkout_synced").is_none());
    assert_eq!(x.lease("reclipr").await, Some(session));
}
