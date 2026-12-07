//! The bot workspace and its checkouts on SQLite with the loopback Buildr simulator:
//! cloning, read-only inspection and per-session branches; approvals bound to the resolved
//! checkout; provisioning, attaching, waking and retiring the shared workspace; the
//! scheduler's one-running-run-per-workspace guard; releasing a workspace over HTTP;
//! reconciling ended runs' file mutations over HTTP; publishing the `app` checkout; and
//! pull request review approval.
use crate::{
    auth_tests::Auth,
    db::{self, RowExt},
    exec_tests::{Exec, act, call, completed, result, sha},
    scheduler, store,
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::Row;
use starkbot_agent::{Runtime, ToolAction};
use starkbot_core::{Message, Policy, ToolCall, ToolResult};
use uuid::Uuid;

/// The instance grants writes and shell but never publishing.
fn write_and_shell() -> Policy {
    Policy { allow_write: true, allow_shell: true, ..Policy::default() }
}
async fn http(x: &Exec, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let (status, _, body) = x.f.call(method, path, Auth::Browser(&x.admin), body).await;
    (status, body)
}
fn session_path(x: &Exec, session: Uuid) -> String {
    format!("/api/v3/bots/{}/sessions/{session}", x.bot)
}
async fn checkouts(x: &Exec, session: Uuid) -> Value {
    let (status, body) = http(x, "GET", &format!("{}/checkouts", session_path(x, session)), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}
async fn release(x: &Exec, session: Uuid) -> (StatusCode, Value) {
    http(x, "POST", &format!("{}/release-workspace", session_path(x, session)), None).await
}
async fn reconcile(x: &Exec, run: Uuid) -> Value {
    let (status, body) = http(x, "POST", &format!("/api/v3/bots/{}/runs/{run}/reconcile", x.bot), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}
fn listed<'a>(checkouts: &'a Value, dir: &str) -> &'a Value {
    checkouts.as_array().unwrap().iter().find(|c| c["dir"] == dir).unwrap()
}
/// The session's bound workspace.
async fn binding(x: &Exec, session: Uuid) -> Option<Uuid> {
    x.load_session(session).await.workspace_id
}
/// Approval rows and `approval_requested` events of `run`, as (call names, permissions).
async fn approvals(x: &Exec, run: Uuid) -> (Vec<String>, Vec<String>) {
    let reader = &x.f.state.db.reader;
    let names = sqlx::query_scalar("SELECT json_extract(tool_call,'$.name') FROM approvals WHERE run_id=$1 ORDER BY created_at")
        .bind(db::id(run)).fetch_all(reader).await.unwrap();
    let permissions = sqlx::query_scalar("SELECT json_extract(data,'$.permission') FROM events WHERE run_id=$1 AND kind='approval_requested' ORDER BY id")
        .bind(db::id(run)).fetch_all(reader).await.unwrap();
    (names, permissions)
}
async fn awaiting(runtime: &crate::runtime::RunRuntime, id: &str, name: &str) {
    assert!(matches!(act(runtime, &call(id, name, json!({}))).await, ToolAction::AwaitingInput(_)), "{name} must await approval");
}
async fn audit(x: &Exec, action: &str, resource: Uuid) -> Value {
    let data: String = sqlx::query_scalar("SELECT data FROM audit_log WHERE action=$1 AND resource_id=$2")
        .bind(action).bind(db::id(resource)).fetch_one(&x.f.state.db.reader).await.unwrap();
    serde_json::from_str(&data).unwrap()
}
async fn context(x: &Exec, session: Uuid, run: Uuid) -> starkbot_core::ToolContext {
    let mut connection = x.f.state.db.reader.acquire().await.unwrap();
    store::tool_context(&mut connection, session, run).await.unwrap()
}

#[tokio::test]
async fn agent_chat_clones_inspects_read_only_refuses_unknown_repos_and_branches_on_first_commit() {
    let x = Exec::new().await;
    x.set_policy(write_and_shell()).await;
    let other = x.session(Policy::default()).await;
    let session = x.bound_session().await;
    let (runtime, run) = x.runtime(session).await;
    let cloned = completed(&runtime, "clone", "repo_clone", json!({"repo":"ethereumdegen/reclipr"})).await;
    assert!(!cloned.is_error, "{:?}", cloned.content);
    assert_eq!(cloned.content["head"]["subject"], "Add clip trimming");
    let row = sqlx::query("SELECT repo,default_branch,created_by_session,lease_session_id,run_id,call_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir='reclipr'")
        .bind(db::id(x.fake.workspace)).fetch_one(&x.f.state.db.reader).await.unwrap();
    assert_eq!((row.get::<Option<String>, _>("repo").as_deref(), row.get::<Option<String>, _>("default_branch").as_deref()), (Some("ethereumdegen/reclipr"), Some("main")));
    assert_eq!((row.uuid("created_by_session").unwrap(), row.opt_uuid("lease_session_id").unwrap()), (session, None));
    assert_eq!((row.opt_uuid("run_id").unwrap(), row.get::<Option<String>, _>("call_id").as_deref()), (Some(run), Some("clone")));
    assert_eq!(x.count("SELECT count(*) FROM events WHERE run_id=$1 AND kind='checkout_recorded'", run).await, 1);

    let log = completed(&runtime, "log", "git", json!({"op":"log","limit":5,"repo":"ethereumdegen/reclipr"})).await;
    assert!(!log.is_error && log.content["output"].as_str().unwrap().contains("Add clip trimming"), "{:?}", log.content);
    let show = completed(&runtime, "show", "git", json!({"op":"show","repo":"ethereumdegen/reclipr"})).await;
    assert!(show.content["output"].as_str().unwrap().contains("src/clips.rs"), "{:?}", show.content);
    let read = completed(&runtime, "agents", "read", json!({"repo":"reclipr","path":"AGENTS.md"})).await;
    assert!(read.content["content"].as_str().unwrap().contains("Run the tests"), "{:?}", read.content);
    assert_eq!(x.fake.branches("reclipr"), vec!["main"], "read-only inspection creates no branch");
    assert_eq!(runtime.binding().await.unwrap().checkouts.iter().find(|c| c.dir == "reclipr").unwrap().branch, None);

    // A checkout recorded in a workspace this session is not attached to is not its authority.
    x.exec("INSERT INTO workspace_checkouts(workspace_id,repo,dir,created_by_session,run_id,call_id,created_at) VALUES($1,'acme/other','other',$2,$3,'foreign',$4)",
        &[&Uuid::new_v4().to_string(), &other.to_string(), &Uuid::new_v4().to_string(), &db::ts(db::now())]).await;
    for (id, repo) in [("never-cloned", "acme/secret"), ("foreign", "acme/other")] {
        let refused = completed(&runtime, id, "read", json!({"repo":repo,"path":"README.md"})).await;
        assert!(refused.is_error && refused.content["error"].as_str().unwrap().contains("repo_clone"), "{:?}", refused.content);
    }
    assert!(x.fake.requests_to("POST", "/exec").iter().all(|body| body["repo"] == "reclipr"), "refused repositories never reach Buildr");

    let wrote = completed(&runtime, "write", "write", json!({"repo":"reclipr","path":"NOTES.md","content":"notes\n"})).await;
    assert!(!wrote.is_error, "{:?}", wrote.content);
    let committed = completed(&runtime, "commit", "git", json!({"op":"commit","message":"Add notes","repo":"reclipr"})).await;
    assert!(!committed.is_error, "{:?}", committed.content);
    let branch = format!("starkbot/{session}");
    assert_eq!(x.fake.git("reclipr", &["symbolic-ref", "--short", "HEAD"]), branch);
    let stored: Option<String> = sqlx::query_scalar("SELECT branch FROM checkout_branches WHERE session_id=$1 AND workspace_id=$2 AND dir='reclipr'")
        .bind(db::id(session)).bind(db::id(x.fake.workspace)).fetch_optional(&x.f.state.db.reader).await.unwrap();
    assert_eq!(stored, Some(branch.clone()));
    assert_eq!(x.lease("reclipr").await, Some(session), "the first write took the working-tree lease");

    // Publish is not granted: the push waits for exact approval bound to this checkout and branch.
    assert!(matches!(act(&runtime, &call("push", "git", json!({"op":"push","repo":"reclipr"}))).await, ToolAction::AwaitingInput(_)));
    let binding = x.value("SELECT binding FROM approvals WHERE run_id=$1 AND call_id='push'", run).await;
    assert_eq!(binding["target"], json!({"repo":"ethereumdegen/reclipr","dir":"reclipr","branch":branch}));
    assert_eq!(binding["workspace_id"], json!(x.fake.workspace));
    assert!(x.fake.state.lock().unwrap().pushed.is_empty());

    // Releasing detaches the session and frees its clean lease; the bot keeps its checkouts.
    x.set_run(run, "succeeded").await;
    x.exec("UPDATE approvals SET status='expired' WHERE run_id=$1", &[&run.to_string()]).await;
    assert_eq!(checkouts(&x, session).await, json!([
        {"repo":null,"dir":"app","branch":null,"default_branch":null,"lease_session_id":null},
        {"repo":"ethereumdegen/reclipr","dir":"reclipr","branch":branch,"default_branch":"main","lease_session_id":session}]));
    let (status, body) = release(&x, session).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["workspace_id"], Value::Null);
    let left: Vec<(String, Option<String>)> = sqlx::query_as("SELECT dir,lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 ORDER BY dir")
        .bind(db::id(x.fake.workspace)).fetch_all(&x.f.state.db.reader).await.unwrap();
    assert_eq!(left, vec![("app".into(), None), ("reclipr".into(), None)]);
    assert_eq!(audit(&x, "workspace_released", session).await["leases_released"], json!(["reclipr"]));
    assert_eq!(checkouts(&x, session).await, json!([]), "a detached session has no checkout authority");
}

#[tokio::test]
async fn approval_for_a_checkout_write_binds_the_resolved_repository() {
    let x = Exec::new().await;
    x.set_policy(Policy::default()).await;
    let session = x.bound_session().await;
    let (runtime, run) = x.runtime(session).await;
    assert!(matches!(act(&runtime, &call("clone", "repo_clone", json!({"repo":"ethereumdegen/reclipr"}))).await, ToolAction::AwaitingInput(_)));
    let binding = x.value("SELECT binding FROM approvals WHERE run_id=$1 AND call_id='clone'", run).await;
    assert_eq!(binding["target"], json!({"repo":"ethereumdegen/reclipr"}));
    for removed in ["repo", "branch", "source_dir"] {
        assert!(binding.get(removed).is_none(), "sessions pin no {removed}");
    }
    assert!(x.fake.requests_to("POST", "/clone").is_empty(), "approval precedes the clone");
    // A write to the unpublished app checkout binds that checkout (no remote, no branch).
    assert!(matches!(act(&runtime, &call("write-app", "write", json!({"repo":"app","path":"index.html","content":"hi\n"}))).await, ToolAction::AwaitingInput(_)));
    let binding = x.value("SELECT binding FROM approvals WHERE run_id=$1 AND call_id='write-app'", run).await;
    assert_eq!(binding["target"], json!({"repo":null,"dir":"app","branch":null}));
    // Non-repository tools keep their pre-checkout binding shape (stable digests).
    awaiting(&runtime, "wake", "workspace_wake").await;
    let binding = x.value("SELECT binding FROM approvals WHERE run_id=$1 AND call_id='wake'", run).await;
    assert!(binding.get("target").is_none(), "{binding}");
}

#[tokio::test]
async fn workspace_checkouts_and_branches_are_constrained_and_seen_per_session() {
    let x = Exec::new().await;
    let session = x.session(Policy::default()).await;
    let workspace = Uuid::new_v4().to_string();
    let now = db::ts(db::now());
    let insert = "INSERT INTO workspace_checkouts(workspace_id,repo,dir,created_by_session,run_id,call_id,created_at) VALUES($1,$2,$3,$4,$5,$6,$7)";
    let checkout = |repo: Option<&'static str>, dir: &'static str, run: Option<String>, call: Option<&'static str>| {
        sqlx::query(insert).bind(workspace.clone()).bind(repo).bind(dir).bind(db::id(session)).bind(run).bind(call).bind(now.clone())
            .execute(&x.f.state.db.writer)
    };
    checkout(Some("owner/repo"), "repo", Some(Uuid::new_v4().to_string()), Some("c")).await.unwrap();
    // A dir is never `..`; a repository and a dir appear once per workspace; only app lacks a remote.
    for (repo, dir) in [(Some("owner/x"), ".."), (Some("owner/repo"), "repo-2"), (Some("owner/other"), "repo"), (None, "unpublished")] {
        assert!(checkout(repo, dir, Some(Uuid::new_v4().to_string()), Some("c")).await.is_err(), "{repo:?} {dir}");
    }
    // A recording run and call come together.
    assert!(checkout(None, "app", None, Some("c")).await.is_err(), "run_id and call_id are set together");
    checkout(None, "app", None, None).await.unwrap();
    let branch = "INSERT INTO checkout_branches(session_id,workspace_id,dir,branch,created_at) VALUES($1,$2,$3,$4,$5)";
    for (dir, name) in [("repo", "main".to_owned()), ("repo", format!("starkbot/{}", Uuid::new_v4())), ("missing", format!("starkbot/{session}"))] {
        let inserted = sqlx::query(branch).bind(db::id(session)).bind(&workspace).bind(dir).bind(&name).bind(&now).execute(&x.f.state.db.writer).await;
        assert!(inserted.is_err(), "{dir} {name}");
    }
    sqlx::query(branch).bind(db::id(session)).bind(&workspace).bind("repo").bind(format!("starkbot/{session}")).bind(&now)
        .execute(&x.f.state.db.writer).await.unwrap();
    let workspace: Uuid = workspace.parse().unwrap();
    let mut connection = x.f.state.db.reader.acquire().await.unwrap();
    let mine = store::workspace_checkouts(&mut connection, session, Some(workspace)).await.unwrap();
    assert_eq!(mine.len(), 2);
    let repo = mine.iter().find(|c| c.dir == "repo").unwrap();
    assert_eq!((repo.repo.as_deref(), repo.branch.clone()), (Some("owner/repo"), Some(format!("starkbot/{session}"))));
    let app = mine.iter().find(|c| c.dir == "app").unwrap();
    assert_eq!((app.repo.as_deref(), app.branch.as_deref()), (None, None));
    let seen_by_other = store::workspace_checkouts(&mut connection, Uuid::new_v4(), Some(workspace)).await.unwrap();
    assert!(seen_by_other.iter().all(|c| c.branch.is_none()), "branches are per session");
    assert!(store::workspace_checkouts(&mut connection, session, Some(Uuid::new_v4())).await.unwrap().is_empty(), "checkouts are scoped to the workspace");
}

#[tokio::test]
async fn repository_skill_invocation_resolves_its_checkout_when_several_are_cloned() {
    let x = Exec::new().await;
    x.set_policy(write_and_shell()).await;
    let session = x.bound_session().await;
    let (runtime, _) = x.runtime(session).await;
    for (repo, skill) in [("ethereumdegen/reclipr", "clip-review"), ("acme/api", "api-deploy")] {
        let dir = repo.rsplit('/').next().unwrap();
        let cloned = completed(&runtime, &format!("clone-{dir}"), "repo_clone", json!({"repo":repo})).await;
        assert!(!cloned.is_error, "{:?}", cloned.content);
        let path = x.fake.dir(dir).join(format!(".starkbot/skills/{skill}"));
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("SKILL.md"), format!("---\nname: {skill}\ndescription: {skill} steps\n---\n# {skill} body\n")).unwrap();
        // The bootstrap's skill list, persisted like the agent loop does.
        let list = call(&format!("list-{dir}"), "skill", json!({"op":"list","repo":dir}));
        let mut assistant = Message::text("assistant", "");
        assistant.tool_calls.push(list.clone());
        runtime.save_message(&assistant).await.unwrap();
        let listed = completed(&runtime, &list.id, "skill", list.arguments.clone()).await;
        assert_eq!(listed.content["repo"], dir);
        assert!(listed.content["skills"].as_array().unwrap().iter().any(|s| s["name"] == skill), "{:?}", listed.content);
        let mut tool = Message::text("tool", serde_json::to_string(&listed).unwrap());
        tool.tool_call_id = Some(list.id.clone());
        runtime.save_message(&tool).await.unwrap();
    }
    // Both checkouts' skills stay invocable, not only the latest list.
    let (status, available) = http(&x, "GET", &format!("{}/skills", session_path(&x, session)), None).await;
    assert_eq!(status, StatusCode::OK, "{available}");
    let names: Vec<&str> = available.as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"clip-review") && names.contains(&"api-deploy"), "{names:?}");
    // `/skill:<name>` injects a load without repo; it resolves the unique defining checkout.
    for (skill, dir) in [("api-deploy", "api"), ("clip-review", "reclipr")] {
        let loaded = completed(&runtime, &format!("load-{skill}"), "skill", json!({"op":"load","name":skill})).await;
        assert!(!loaded.is_error, "{:?}", loaded.content);
        assert_eq!(loaded.content["repo"], dir);
        assert!(loaded.content["body"].as_str().unwrap().contains(&format!("# {skill} body")));
    }
    assert!(completed(&runtime, "load-missing", "skill", json!({"op":"load","name":"nowhere"})).await.is_error);
}

#[tokio::test]
async fn attaching_to_the_bot_workspace_needs_no_approval_but_waking_it_does() {
    let x = Exec::new().await;
    x.set_policy(write_and_shell()).await;
    let (a, b) = (x.session(Policy::requested()).await, x.session(Policy::requested()).await);
    x.bind_workspace(a).await;
    x.fake.state.lock().unwrap().status = "hibernated".into();
    let (runtime, run) = x.runtime(b).await;
    let attached = completed(&runtime, "attach", "workspace_create", json!({"name":"anything"})).await;
    assert!(!attached.is_error, "{:?}", attached.content);
    assert_eq!((&attached.content["attached"], &attached.content["status"]), (&json!(true), &json!("hibernated")));
    assert_eq!(approvals(&x, run).await, (vec![], vec![]), "attaching requests no approval");
    assert_eq!(binding(&x, b).await, Some(x.fake.workspace));
    assert!(x.fake.requests_to("POST", "/api/v1/workspaces").is_empty() && x.fake.requests_to("POST", "/wake").is_empty(), "attaching neither provisions nor wakes");
    // Waking stays workspace_wake's own provisioning decision.
    awaiting(&runtime, "wake", "workspace_wake").await;
    assert_eq!(approvals(&x, run).await, (vec!["workspace_wake".into()], vec!["provision".into()]));
    assert!(x.fake.requests_to("POST", "/wake").is_empty());
}

#[tokio::test]
async fn a_deleted_bot_workspace_is_retired_and_its_replacement_needs_approval() {
    let x = Exec::new().await;
    x.set_policy(write_and_shell()).await;
    let (a, b) = (x.session(Policy::requested()).await, x.session(Policy::requested()).await);
    x.bind_workspace(a).await;
    x.fake.state.lock().unwrap().status = "deleted".into();
    let (runtime, run) = x.runtime(b).await;
    let retired = completed(&runtime, "attach", "workspace_create", json!({})).await;
    assert!(retired.is_error && retired.content["error"].as_str().unwrap().contains("call workspace_create again"), "{:?}", retired.content);
    assert_eq!(x.f.count("SELECT count(*) FROM bot_workspaces").await, 0, "the deleted workspace is retired");
    assert_eq!(approvals(&x, run).await, (vec![], vec![]));
    awaiting(&runtime, "create", "workspace_create").await;
    assert_eq!(approvals(&x, run).await, (vec!["workspace_create".into()], vec!["provision".into()]));
    assert!(x.fake.requests_to("POST", "/api/v1/workspaces").is_empty(), "nothing is provisioned before approval");
    assert_eq!(binding(&x, b).await, None);
}

#[tokio::test]
async fn bot_sessions_share_one_workspace_with_working_tree_leases_and_per_session_branches() {
    let x = Exec::new().await;
    x.set_policy(Policy { allow_provision: true, ..write_and_shell() }).await;
    let (a, b) = (x.session(Policy::requested()).await, x.session(Policy::requested()).await);
    let workspace = x.fake.workspace;

    // A provisions the bot's workspace, clones a repository and leaves uncommitted work.
    let (runtime, run) = x.runtime(a).await;
    let created = completed(&runtime, "create", "workspace_create", json!({})).await;
    assert!(!created.is_error, "{:?}", created.content);
    assert_eq!(x.fake.requests_to("POST", "/api/v1/workspaces").len(), 1);
    let bot = sqlx::query("SELECT workspace_id,integration_id,integration_version,created_by_session FROM bot_workspaces WHERE bot_id=$1")
        .bind(db::id(x.bot)).fetch_one(&x.f.state.db.reader).await.unwrap();
    assert_eq!((bot.uuid("workspace_id").unwrap(), bot.uuid("integration_id").unwrap()), (workspace, x.buildr));
    assert_eq!((bot.get::<i64, _>("integration_version"), bot.uuid("created_by_session").unwrap()), (1, a));
    assert_eq!(binding(&x, a).await, Some(workspace));
    let app = sqlx::query("SELECT repo,created_by_session,lease_session_id,run_id,call_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir='app'")
        .bind(db::id(workspace)).fetch_one(&x.f.state.db.reader).await.unwrap();
    assert_eq!(app.get::<Option<String>, _>("repo"), None, "the workspace's own app directory is an unpublished checkout");
    assert_eq!((app.uuid("created_by_session").unwrap(), app.opt_uuid("lease_session_id").unwrap()), (a, None));
    assert_eq!((app.opt_uuid("run_id").unwrap(), app.get::<Option<String>, _>("call_id").as_deref()), (Some(run), Some("create")));
    assert!(!completed(&runtime, "clone", "repo_clone", json!({"repo":"ethereumdegen/reclipr"})).await.is_error);
    let wrote = completed(&runtime, "write", "write", json!({"repo":"reclipr","path":"NOTES.md","content":"A notes\n"})).await;
    assert!(!wrote.is_error, "{:?}", wrote.content);
    assert_eq!(x.lease("reclipr").await, Some(a));
    x.set_run(run, "succeeded").await;

    // B attaches with no Buildr create call.
    let (runtime, run) = x.runtime(b).await;
    let bound = context(&x, b, run).await;
    assert_eq!((bound.workspace_id, bound.bot_workspace), (None, Some(workspace)));
    let attached = completed(&runtime, "attach", "workspace_create", json!({})).await;
    assert!(!attached.is_error, "{:?}", attached.content);
    assert_eq!(attached.content["attached"], true);
    assert_eq!(attached.content["checkouts"], json!([
        {"repo":null,"dir":"app","branch":null,"default_branch":null,"lease_session_id":null},
        {"repo":"ethereumdegen/reclipr","dir":"reclipr","branch":null,"default_branch":"main","lease_session_id":a,
         "lease":{"session_id":a,"holder":"idle"}}]));
    assert_eq!(x.fake.requests_to("POST", "/api/v1/workspaces").len(), 1, "attaching provisions nothing");
    assert_eq!(binding(&x, b).await, Some(workspace));
    // B reads A's checkout as it is, uncommitted work included, without taking the lease.
    let read = completed(&runtime, "read", "read", json!({"repo":"ethereumdegen/reclipr","path":"NOTES.md"})).await;
    assert_eq!(read.content["content"], "A notes\n", "{:?}", read.content);
    // A is idle but left a dirty tree: B's write awaits the approval to take A's changes over.
    match act(&runtime, &call("write", "write", json!({"repo":"reclipr","path":"B.md","content":"B\n"}))).await {
        ToolAction::AwaitingInput(reason) => assert!(reason.contains(&a.to_string()), "{reason}"),
        ToolAction::Completed(result) => panic!("B's write must await taking over A's changes: {}", result.content),
    }
    assert!(!x.fake.dir("reclipr").join("B.md").exists());
    assert_eq!(x.lease("reclipr").await, Some(a));
    // A repository already checked out is never cloned or recorded again.
    let again = completed(&runtime, "reclone", "repo_clone", json!({"repo":"EthereumDegen/Reclipr"})).await;
    assert_eq!(again.content["already_cloned"], true, "{:?}", again.content);
    assert_eq!(x.fake.requests_to("POST", "/clone").len(), 1);
    x.set_run(run, "succeeded").await;

    // A commits: its tree is clean on its own branch.
    let (runtime, run) = x.runtime(a).await;
    assert!(!completed(&runtime, "commit", "git", json!({"op":"commit","message":"A notes","repo":"reclipr"})).await.is_error);
    let (branch_a, branch_b) = (format!("starkbot/{a}"), format!("starkbot/{b}"));
    assert_eq!(x.fake.git("reclipr", &["symbolic-ref", "--short", "HEAD"]), branch_a);
    x.set_run(run, "succeeded").await;

    // B takes idle A's clean lease: the tree moves to the freshly fetched origin/main
    // (detached), not A's unmerged branch, and B's first commit puts it on B's branch.
    let upstream = x.fake.upstream_commit("reclipr", "main", "UPSTREAM.md", "merged elsewhere\n");
    let (runtime, run) = x.runtime(b).await;
    let wrote = completed(&runtime, "write", "write", json!({"repo":"reclipr","path":"B.md","content":"B\n"})).await;
    assert!(!wrote.is_error, "{:?}", wrote.content);
    assert_eq!(x.lease("reclipr").await, Some(b));
    assert_eq!(x.fake.git("reclipr", &["rev-parse", "--abbrev-ref", "HEAD"]), "HEAD", "detached");
    assert_eq!(x.fake.git("reclipr", &["rev-parse", "HEAD"]), upstream);
    assert!(x.fake.dir("reclipr").join("UPSTREAM.md").exists() && !x.fake.dir("reclipr").join("NOTES.md").exists(), "A's unmerged work is not B's base");
    assert_eq!((&wrote.content["checkout_synced"]["base"], &wrote.content["checkout_synced"]["sha"]), (&json!("origin/main"), &json!(upstream)));
    let synced = x.value("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_synced'", run).await;
    assert_eq!((&synced["dir"], &synced["base"], &synced["sha"], &synced["previous"]), (&json!("reclipr"), &json!("origin/main"), &json!(upstream), &json!(branch_a)));
    let acquired = x.value("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_lease_acquired'", run).await;
    assert_eq!(acquired["previous_session_id"], json!(a));
    assert!(!completed(&runtime, "commit", "git", json!({"op":"commit","message":"B notes","repo":"reclipr"})).await.is_error);
    assert_eq!(x.fake.git("reclipr", &["symbolic-ref", "--short", "HEAD"]), branch_b);
    assert_eq!(x.fake.git("reclipr", &["log", "-1", "--format=%s", &branch_a]), "A notes");
    assert_eq!(x.fake.git("reclipr", &["log", "-3", "--format=%s", &branch_b]), "B notes\nUpstream change to UPSTREAM.md\nAdd clip trimming", "branches stay per session, on the fresh base");
    let branches: Vec<(String, String)> = sqlx::query_as("SELECT session_id,branch FROM checkout_branches WHERE workspace_id=$1 ORDER BY created_at")
        .bind(db::id(workspace)).fetch_all(&x.f.state.db.reader).await.unwrap();
    assert_eq!(branches, vec![(a.to_string(), branch_a.clone()), (b.to_string(), branch_b.clone())]);
    x.set_run(run, "succeeded").await;

    // The bot page shows the workspace, its checkouts and the lease holder.
    let (status, page) = http(&x, "GET", &format!("/api/v3/bots/{}/workspace", x.bot), None).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!((&page["workspace_id"], &page["status"], &page["current_connection"]), (&json!(workspace), &json!("ready"), &json!(true)));
    assert_eq!((&page["checkouts"][0]["dir"], &page["checkouts"][0]["repo"]), (&json!("app"), &Value::Null));
    assert_eq!(page["checkouts"][1]["lease_session_id"], json!(b));
    assert_eq!(page["checkouts"][1]["branches"], json!([branch_a, branch_b]));
    assert_eq!(page["sessions"].as_array().unwrap().len(), 2);

    // Releasing keeps the bot workspace and its checkouts. A holds no lease; B left its
    // tree dirty, so B keeps the lease until it returns and the tree is clean.
    let (status, body) = release(&x, a).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    std::fs::write(x.fake.dir("reclipr").join("scratch.txt"), "wip\n").unwrap();
    let (status, body) = release(&x, b).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!((binding(&x, a).await, binding(&x, b).await), (None, None));
    assert_eq!(x.lease("reclipr").await, Some(b), "a dirty tree keeps its lease");
    assert_eq!(audit(&x, "workspace_released", b).await["leases_kept"], json!(["reclipr"]));
    assert_eq!(x.f.count(&format!("SELECT count(*) FROM bot_workspaces WHERE workspace_id='{workspace}'")).await, 1, "release never deletes the bot workspace");
    assert_eq!(x.f.count(&format!("SELECT count(*) FROM workspace_checkouts WHERE workspace_id='{workspace}'")).await, 2, "nor its checkouts");
    assert!(x.fake.dir("reclipr").join("scratch.txt").exists());
    // B re-attaches, cleans up, and a clean release frees the lease.
    let (runtime, run) = x.runtime(b).await;
    assert!(!completed(&runtime, "reattach", "workspace_create", json!({})).await.is_error);
    x.set_run(run, "succeeded").await;
    std::fs::remove_file(x.fake.dir("reclipr").join("scratch.txt")).unwrap();
    let (status, body) = release(&x, b).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(x.lease("reclipr").await, None);
    assert_eq!(x.fake.requests_to("POST", "/api/v1/workspaces").len(), 1);
}

#[tokio::test]
async fn the_scheduler_admits_one_running_run_per_shared_workspace() {
    let x = Exec::new().await;
    let (a, b) = (x.bound_session().await, x.bound_session().await);
    let running = x.queue(a, &x.principal).await;
    let queued = x.queue(b, &x.principal).await;
    // B's run is older, so the fair queue would pick it, were A not running in the workspace.
    x.exec("UPDATE runs SET created_at='2000-01-01T00:00:00.000000Z' WHERE id=$1", &[&queued.to_string()]).await;
    x.set_run(running, "running").await;
    let (claimed, fence) = scheduler::claim(&x.f.state).await.unwrap().expect("the running run is recovered");
    assert_eq!((claimed.id, fence.run_id), (a, running), "the queued run of the same workspace is never selected");
    {
        let mut connection = x.f.state.db.reader.acquire().await.unwrap();
        assert!(store::workspace_busy(&mut connection, x.fake.workspace, queued).await.unwrap());
        assert!(!store::workspace_busy(&mut connection, x.fake.workspace, running).await.unwrap());
    }
    x.set_run(running, "succeeded").await;
    x.exec("UPDATE scheduler_lease SET holder=NULL,run_id=NULL,expires_at=NULL", &[]).await;
    let (claimed, fence) = scheduler::claim(&x.f.state).await.unwrap().expect("the queued run is admitted once the workspace is free");
    assert_eq!((claimed.id, fence.run_id), (b, queued));
}

#[tokio::test]
async fn a_bot_workspace_serves_only_runs_of_its_creating_connection() {
    let x = Exec::new().await;
    let a = x.bound_session().await;
    let old = x.fake.workspace;
    x.exec("INSERT INTO workspace_checkouts(workspace_id,repo,dir,created_by_session,run_id,call_id,lease_session_id,created_at) VALUES($1,'ethereumdegen/reclipr','reclipr',$2,$3,'clone',$2,$4)",
        &[&old.to_string(), &a.to_string(), &Uuid::new_v4().to_string(), &db::ts(db::now())]).await;
    // A run pinned to the creating connection uses the workspace.
    let current = x.queue(a, &x.principal).await;
    let bound = context(&x, a, current).await;
    assert_eq!((bound.workspace_id, bound.bot_workspace, bound.checkouts.len()), (Some(old), Some(old), 2));
    x.set_run(current, "succeeded").await;
    // Once the connection is replaced, runs see no binding (tools refuse; workspace_create
    // provisions anew); read-only views (nil run) still show it.
    x.exec("UPDATE integrations SET version=2 WHERE id=$1", &[&x.buildr.to_string()]).await;
    let replaced = x.queue(a, &x.principal).await;
    let pinned: i64 = sqlx::query_scalar("SELECT integration_version FROM runs WHERE id=$1").bind(db::id(replaced)).fetch_one(&x.f.state.db.reader).await.unwrap();
    assert_eq!(pinned, 2);
    let stale = context(&x, a, replaced).await;
    assert_eq!((stale.workspace_id, stale.bot_workspace, stale.checkouts.len()), (None, None, 0), "a stale bot workspace is never used");
    assert_eq!(context(&x, a, Uuid::nil()).await.workspace_id, Some(old), "read-only views still show the binding");
    assert_eq!(x.lease("reclipr").await, Some(a), "the old checkout and its lease are untouched");
}

#[tokio::test]
async fn reconcile_settles_a_cancelled_runs_unresolved_edit_and_its_context() {
    let x = Exec::new().await;
    let (session, _runtime, _) = x.cloned().await;
    // The file holds neither the edit's result nor the original it expected.
    let stale = call("stale-edit", "edit", json!({"repo":"reclipr","path":"README.md","expected_sha256":sha("original\n"),"old":"original","new":"edited"}));
    let (holder, stale_run) = x.stale_holder("reclipr", &stale, "write", x.dispatching("stale-edit", "edit")).await;
    // Listings name the run to reconcile instead of calling the holder active.
    assert_eq!(listed(&checkouts(&x, session).await, "reclipr")["lease"], json!({"session_id":holder,"holder":"unreconciled","run_id":stale_run}));
    // The holder's context carries the unknown result recorded when its run ended.
    let mut assistant = Message::text("assistant", "");
    assistant.tool_calls = vec![stale.clone()];
    let unknown = ToolResult { content: json!({"error":"The originating run ended (cancelled) before this tool result was recorded."}), is_error: true, remote_job_id: None, disposition: Some("interrupted_remote_unknown".into()) };
    let mut tool = Message::text("tool", serde_json::to_string(&unknown).unwrap());
    tool.tool_call_id = Some(stale.id.clone());
    tool.is_error = true;
    x.exec("UPDATE sessions SET context=$2 WHERE id=$1", &[&holder.to_string(), &serde_json::to_string(&vec![assistant, tool]).unwrap()]).await;

    let run = reconcile(&x, stale_run).await;
    assert_eq!(run["status"], "cancelled", "reconciliation never restarts the run");
    let (state, settled) = x.invocation(stale_run, "stale-edit").await;
    assert_eq!((state.as_str(), &settled["disposition"], &settled["content"]["state"]), ("completed", &json!("remote_unknown_settled"), &json!("unknown")));
    assert_eq!(settled["content"]["sha256"], json!(sha("# ethereumdegen/reclipr\n")));
    assert!(settled["content"]["error"].as_str().unwrap().contains("read the file before relying on it"), "{settled}");
    let context: String = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1").bind(db::id(holder)).fetch_one(&x.f.state.db.reader).await.unwrap();
    let context: Value = serde_json::from_str(&context).unwrap();
    let replaced: ToolResult = serde_json::from_str(context[1]["text"].as_str().unwrap()).unwrap();
    assert_eq!(replaced.disposition.as_deref(), Some("remote_unknown_settled"), "the holder's next run is not parked on it");
    let events = x.settled_events(stale_run).await;
    assert_eq!((events.len(), &events[0]["by"]["by"]), (1, &json!("reconcile")));
    let audited = audit(&x, "remote_jobs_reconciled", stale_run).await;
    assert_eq!((&audited["settled_call_ids"], &audited["remaining_uncertainty"]), (&json!(["stale-edit"]), &json!(false)));
    assert_eq!(x.execs("edit"), 0);
    assert!(!x.unresolved(holder).await);
    assert_eq!(listed(&checkouts(&x, holder).await, "reclipr")["lease_session_id"], json!(holder));
}

#[tokio::test]
async fn reconcile_settles_file_mutations_on_a_hibernated_workspace() {
    let x = Exec::new().await;
    let _cloned = x.cloned().await;
    let stale = call("stale-write", "write", json!({"repo":"reclipr","path":"NOTES.md","content":"holder notes\n"}));
    let (holder, stale_run) = x.stale_holder("reclipr", &stale, "write", x.dispatching("stale-write", "write")).await;
    x.fake.state.lock().unwrap().status = "hibernated".into();
    reconcile(&x, stale_run).await;
    let (state, settled) = x.invocation(stale_run, "stale-write").await;
    assert_eq!((state.as_str(), &settled["disposition"], &settled["content"]["reason"]), ("completed", &json!("remote_unknown_settled"), &json!("workspace hibernated after the run ended")));
    let audited = audit(&x, "remote_jobs_reconciled", stale_run).await;
    assert_eq!((&audited["settled_call_ids"], &audited["remaining_uncertainty"]), (&json!(["stale-write"]), &json!(false)));
    assert!(!x.unresolved(holder).await);
    assert!(x.fake.requests_to("POST", "/wake").is_empty(), "reconciling never wakes the workspace");
}

#[tokio::test]
async fn a_remote_build_job_on_a_hibernated_workspace_is_not_settled_by_hibernation() {
    let x = Exec::new().await;
    let (_, runtime, _) = x.cloned().await;
    let build = call("stale-build", "build", json!({"repo":"reclipr","cmd":"cargo build"}));
    let checkpoint = json!({"tool_call_id":"stale-build","workspace_id":x.fake.workspace,"job_id":Uuid::new_v4(),"kind":"build","phase":"polling"});
    let (holder, stale_run) = x.stale_holder("reclipr", &build, "shell", checkpoint).await;
    // Before hibernation: the listing and the shell refusal point at Starkbot's Resolve
    // on the run (or Release lease), never at Buildr.
    let listing = completed(&runtime, "list", "repo_list", json!({})).await;
    let message = listing.content["message"].as_str().unwrap();
    assert!(message.contains(&format!("ethereumdegen/reclipr (session {holder}, run {stale_run})")) && message.contains("use Resolve on its run") && message.contains("Release lease"), "{message}");
    let shell = completed(&runtime, "shell", "bash", json!({"repo":"app","cmd":"true"})).await;
    let refusal = shell.content["error"].as_str().unwrap();
    assert!(refusal.contains(&format!("unresolved remote operations in run {stale_run}")) && refusal.contains("use Resolve on its run") && refusal.contains("not Buildr's"), "{refusal}");
    x.fake.state.lock().unwrap().status = "hibernated".into();
    let listing = completed(&runtime, "list2", "repo_list", json!({})).await;
    assert_eq!(listed(&listing.content["checkouts"], "reclipr")["lease"], json!({"session_id":holder,"holder":"unreconciled","run_id":stale_run}));
    assert_eq!(x.invocation(stale_run, "stale-build").await.0, "indeterminate");
    assert!(x.settled_events(stale_run).await.is_empty());
    assert!(x.unresolved(holder).await);
}

fn publication_call(snapshot: &str) -> ToolCall {
    call("publish-approved-source", "publish_repository", json!({
        "repo":"app","installation_id":42,"name":"published-app","visibility":"private","description":"Approved app",
        "commit_message":"Publish reviewed source","expected_snapshot":snapshot}))
}
/// Records the tool call in the transcript, as the agent loop does before dispatch.
async fn announce(runtime: &crate::runtime::RunRuntime, call: &ToolCall) {
    let mut message = Message::text("assistant", "");
    message.tool_calls.push(call.clone());
    runtime.save_message(&message).await.unwrap();
}
async fn insert_publication(x: &Exec, session: Uuid, state: &Value) {
    let now = db::ts(db::now());
    sqlx::query("INSERT INTO session_publications(workspace_id,session_id,operation_id,integration_id,integration_version,state,created_at,updated_at) VALUES($1,$2,$3,$4,1,$5,$6,$6)")
        .bind(db::id(x.fake.workspace)).bind(db::id(session)).bind(state["operation_id"].as_str().unwrap()).bind(db::id(x.buildr)).bind(state).bind(&now)
        .execute(&x.f.state.db.writer).await.unwrap();
}

#[tokio::test]
async fn publication_always_requests_exact_approval_and_denial_leaves_no_transition() {
    let x = Exec::new().await;
    let session = x.bound_session().await;
    let (runtime, run) = x.runtime(session).await;
    let publish = publication_call(&"a".repeat(64));
    announce(&runtime, &publish).await;
    // Publishing is granted by the instance policy, yet the publication waits for the human.
    assert!(matches!(act(&runtime, &publish).await, ToolAction::AwaitingInput(_)));
    let pending = x.value("SELECT tool_call FROM approvals WHERE run_id=$1", run).await;
    assert_eq!(pending["arguments"], publish.arguments);
    let binding = x.value("SELECT binding FROM approvals WHERE run_id=$1", run).await;
    assert_eq!(binding["workspace_id"], json!(x.fake.workspace));
    assert_eq!(binding["target"], json!({"repo":null,"dir":"app","branch":null}));
    assert_eq!(binding["owned_publication_branch"], format!("starkbot/{session}"));
    for removed in ["repo", "branch", "source_dir"] {
        assert!(binding.get(removed).is_none(), "{removed}");
    }
    assert_eq!(x.f.count("SELECT count(*) FROM session_publications").await, 0, "approval precedes source preparation");
    x.resolve(run, &publish.id, false, None, &x.principal).await;
    assert!(result(act(&runtime, &publish).await).is_error, "denial completes without remote effects");
    let bound = runtime.binding().await.unwrap();
    assert_eq!(bound.workspace_id, Some(x.fake.workspace));
    let app = bound.checkouts.iter().find(|c| c.dir == "app").unwrap();
    assert_eq!((app.repo.as_deref(), app.lease_session_id), (None, None), "denial takes no lease and publishes nothing");
    assert_eq!(x.f.count("SELECT count(*) FROM session_publications").await, 0);
    assert!(x.fake.state.lock().unwrap().publications.is_empty());
    assert!(!x.unresolved(session).await);
}

/// Session A publishes the bot workspace's app checkout in place while session B keeps
/// its own leased, dirty checkout untouched.
#[tokio::test]
async fn publishing_the_shared_app_checkout_records_its_remote_without_touching_other_sessions() {
    let x = Exec::new().await;
    x.set_policy(write_and_shell()).await;
    let workspace = x.fake.workspace;
    let (a, b) = (x.bound_session().await, x.bound_session().await);
    let (branch_a, branch_b) = (format!("starkbot/{a}"), format!("starkbot/{b}"));

    // B clones a repository, commits on its own branch and leaves uncommitted work.
    let (runtime_b, run) = x.runtime(b).await;
    assert!(!completed(&runtime_b, "clone", "repo_clone", json!({"repo":"ethereumdegen/reclipr"})).await.is_error);
    assert!(!completed(&runtime_b, "write", "write", json!({"repo":"reclipr","path":"B.md","content":"B\n"})).await.is_error);
    assert!(!completed(&runtime_b, "commit", "git", json!({"op":"commit","message":"B notes","repo":"reclipr"})).await.is_error);
    assert!(!completed(&runtime_b, "dirty", "write", json!({"repo":"reclipr","path":"WIP.md","content":"wip\n"})).await.is_error);
    x.set_run(run, "succeeded").await;
    let b_checkout = || async {
        let row: (Option<String>, Option<String>, Option<String>, String) = sqlx::query_as("SELECT repo,default_branch,lease_session_id,created_by_session FROM workspace_checkouts WHERE workspace_id=$1 AND dir='reclipr'")
            .bind(db::id(workspace)).fetch_one(&x.f.state.db.reader).await.unwrap();
        let branches: Vec<(String, String)> = sqlx::query_as("SELECT session_id,branch FROM checkout_branches WHERE workspace_id=$1 AND dir='reclipr' ORDER BY session_id")
            .bind(db::id(workspace)).fetch_all(&x.f.state.db.reader).await.unwrap();
        (row, branches)
    };
    let b_before = b_checkout().await;
    assert_eq!((b_before.0.2.clone(), b_before.1.clone()), (Some(b.to_string()), vec![(b.to_string(), branch_b.clone())]));
    let tree = || (x.fake.git("reclipr", &["status", "--porcelain"]), x.fake.git("reclipr", &["symbolic-ref", "--short", "HEAD"]), x.fake.git("reclipr", &["rev-parse", "HEAD"]));
    let tree_before = tree();
    assert_eq!((tree_before.0.as_str(), tree_before.1.as_str()), ("?? WIP.md", branch_b.as_str()));

    // A develops in the unpublished app checkout (taking its lease) and snapshots it.
    let (runtime_a, run) = x.runtime(a).await;
    assert!(!completed(&runtime_a, "index", "write", json!({"repo":"app","path":"index.html","content":"<h1>App</h1>\n"})).await.is_error);
    assert_eq!(x.lease("app").await, Some(a));
    let snapshot = completed(&runtime_a, "snapshot", "publication_snapshot", json!({"repo":"app"})).await;
    assert!(!snapshot.is_error, "{:?}", snapshot.content);
    let digest = snapshot.content["snapshot"].as_str().unwrap().to_owned();
    x.set_run(run, "succeeded").await;

    // A's unpublished edits in app have no git state to prove clean: B never takes its
    // lease, neither now nor while A's publication of app is unfinished.
    let (runtime_b, run) = x.runtime(b).await;
    let refused = completed(&runtime_b, "take-app", "write", json!({"repo":"app","path":"B.html","content":"B\n"})).await;
    let error = refused.content["error"].as_str().unwrap_or_default();
    assert!(refused.is_error && error.contains(&a.to_string()) && error.contains("releases the workspace"), "{:?}", refused.content);
    x.set_run(run, "succeeded").await;
    let operation = Uuid::new_v4();
    insert_publication(&x, a, &json!({"phase":"publication","stage":"preparing","operation_id":operation,"workspace_id":workspace,"dir":"app","branch":branch_a,"arguments":publication_call(&digest).arguments})).await;
    let (runtime_b, run) = x.runtime(b).await;
    let refused = completed(&runtime_b, "take-app-publishing", "write", json!({"repo":"app","path":"B.html","content":"B\n"})).await;
    assert!(refused.is_error && refused.content["error"].as_str().unwrap().contains(&a.to_string()), "{:?}", refused.content);
    assert!(!x.fake.dir("app").join("B.html").exists());
    assert_eq!(x.lease("app").await, Some(a));
    x.set_run(run, "succeeded").await;
    // An unfinished publication also retains A's workspace.
    let (status, body) = release(&x, a).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    x.exec("DELETE FROM session_publications WHERE workspace_id=$1", &[&workspace.to_string()]).await;

    // A publishes: exact approval bound to the app checkout and A's owned branch.
    let bot_row = || async {
        sqlx::query_scalar::<_, String>("SELECT name||color||updated_at FROM bots WHERE id=$1").bind(db::id(x.bot)).fetch_one(&x.f.state.db.reader).await.unwrap()
    };
    let bot_before = bot_row().await;
    let (runtime_a, run) = x.runtime(a).await;
    let publish = publication_call(&digest);
    announce(&runtime_a, &publish).await;
    let session_row = || async {
        sqlx::query_as::<_, (String, String, Option<String>)>("SELECT provider,model,context FROM sessions WHERE id=$1").bind(db::id(a)).fetch_one(&x.f.state.db.reader).await.unwrap()
    };
    let before = session_row().await;
    assert!(matches!(act(&runtime_a, &publish).await, ToolAction::AwaitingInput(_)));
    let binding = x.value("SELECT binding FROM approvals WHERE run_id=$1 AND call_id='publish-approved-source'", run).await;
    assert_eq!(binding["target"], json!({"repo":null,"dir":"app","branch":null}));
    assert_eq!((&binding["owned_publication_branch"], &binding["workspace_id"]), (&json!(branch_a), &json!(workspace)));
    assert_eq!(x.f.count("SELECT count(*) FROM session_publications").await, 0, "approval precedes the journal");
    assert!(x.fake.state.lock().unwrap().publications.is_empty());
    x.resolve(run, &publish.id, true, None, &x.principal).await;
    let published = result(act(&runtime_a, &publish).await);
    assert!(!published.is_error, "{:?}", published.content);
    assert_eq!(published.content["repo_full_name"], "octo-owner/published-app");
    assert_eq!(x.fake.state.lock().unwrap().pushed, vec![("app".to_owned(), branch_a.clone())]);

    // The app checkout now has its remote, A's branch as default; A keeps the lease.
    let app: (Option<String>, Option<String>, Option<String>) = sqlx::query_as("SELECT repo,default_branch,lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir='app'")
        .bind(db::id(workspace)).fetch_one(&x.f.state.db.reader).await.unwrap();
    assert_eq!(app, (Some("octo-owner/published-app".into()), Some(branch_a.clone()), Some(a.to_string())));
    let branches: Vec<(String, String)> = sqlx::query_as("SELECT session_id,branch FROM checkout_branches WHERE workspace_id=$1 AND dir='app'")
        .bind(db::id(workspace)).fetch_all(&x.f.state.db.reader).await.unwrap();
    assert_eq!(branches, vec![(a.to_string(), branch_a.clone())]);
    let journal: (String, String) = sqlx::query_as("SELECT session_id,state FROM session_publications WHERE workspace_id=$1").bind(db::id(workspace)).fetch_one(&x.f.state.db.reader).await.unwrap();
    let state: Value = serde_json::from_str(&journal.1).unwrap();
    assert_eq!((journal.0, &state["stage"], &state["dir"]), (a.to_string(), &json!("succeeded"), &json!("app")));
    let event = x.value("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_published'", run).await;
    assert_eq!((&event["dir"], &event["repo"], &event["branch"]), (&json!("app"), &json!("octo-owner/published-app"), &json!(branch_a)));
    assert_eq!(x.fake.git("app", &["symbolic-ref", "--short", "HEAD"]), branch_a);
    let fresh = runtime_a.binding().await.unwrap();
    let checkout = fresh.checkouts.iter().find(|c| c.dir == "app").unwrap();
    assert_eq!((checkout.repo.as_deref(), checkout.branch.as_deref()), (Some("octo-owner/published-app"), Some(branch_a.as_str())));
    // B's checkout, lease, branch and working tree are untouched; session and bot too.
    assert_eq!(b_checkout().await, b_before);
    assert_eq!(tree(), tree_before);
    assert_eq!(session_row().await, before);
    assert_eq!(bot_row().await, bot_before);
    x.set_run(run, "succeeded").await;

    // After success, B takes the clean published tree's lease (from A's branch).
    let (runtime_b, run) = x.runtime(b).await;
    let wrote = completed(&runtime_b, "edit-app", "write", json!({"repo":"app","path":"B.html","content":"B\n"})).await;
    assert!(!wrote.is_error, "{:?}", wrote.content);
    assert_eq!(x.lease("app").await, Some(b));
    let acquired = x.value("SELECT data FROM events WHERE run_id=$1 AND kind='checkout_lease_acquired'", run).await;
    assert_eq!((&acquired["dir"], &acquired["previous_session_id"]), (&json!("app"), &json!(a)));
    x.set_run(run, "succeeded").await;
    // A verified publication never fences the publisher's next turn.
    let (status, next) = http(&x, "POST", &format!("{}/messages", session_path(&x, a)), Some(json!({"message":"Continue editing the published app"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{next}");
}

#[tokio::test]
async fn a_cancelled_publication_keeps_its_recoverable_transition_without_poisoning_new_turns() {
    let x = Exec::new().await;
    let session = x.session(Policy { allow_provision: false, ..Policy::requested() }).await;
    x.bind_workspace(session).await;
    let (runtime, run) = x.runtime(session).await;
    let publish = publication_call(&"a".repeat(64));
    announce(&runtime, &publish).await;
    assert!(matches!(act(&runtime, &publish).await, ToolAction::AwaitingInput(_)));
    let operation = Uuid::new_v4();
    let state = json!({"phase":"publication","stage":"preparing","operation_id":operation,"workspace_id":x.fake.workspace,
        "dir":"app","branch":format!("starkbot/{session}"),"arguments":publish.arguments});
    insert_publication(&x, session, &state).await;
    x.exec("UPDATE tool_invocations SET state='started',checkpoint=$3 WHERE run_id=$1 AND call_id=$2", &[&run.to_string(), &publish.id, &state.to_string()]).await;
    x.set_run(run, "cancelled").await;
    let mut tx = x.f.state.db.write().await.unwrap();
    store::repair_terminal_tools(&mut tx, session).await.unwrap();
    assert!(!store::has_unresolved(&mut tx, session, None, None).await.unwrap(), "durable publication recovery never blindly replays an orphaned mutation");
    tx.commit().await.unwrap();
    let transition = x.value("SELECT state FROM session_publications WHERE session_id=$1", session).await;
    assert_eq!(transition["operation_id"], json!(operation));
    let (state, settled) = x.invocation(run, &publish.id).await;
    assert_eq!((state.as_str(), &settled["disposition"]), ("completed", &json!("blocked_dependency")));
    let (status, body) = release(&x, session).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("durable publication"), "{body}");
    // A new turn runs on the retained workspace (waking it still needs its own approval).
    let (continued, _) = x.runtime(session).await;
    let wake = call("wake-preserved-publication", "workspace_wake", json!({}));
    announce(&continued, &wake).await;
    assert!(matches!(act(&continued, &wake).await, ToolAction::AwaitingInput(_)));
    assert_eq!(continued.binding().await.unwrap().workspace_id, Some(x.fake.workspace));
}

const PULL_REPO: &str = "ethereumdegen/starkbot-eval-lib";

#[tokio::test]
async fn reading_a_pull_request_needs_no_approval_and_a_review_posts_exactly_what_was_approved() {
    let x = Exec::new().await;
    x.set_policy(write_and_shell()).await;
    {
        let mut s = x.fake.state.lock().unwrap();
        s.github = json!({"installation_id":2,"installations":[],"repos":[{"full_name":PULL_REPO,"private":false,"installation_id":2,"account_login":"ethereumdegen","default_branch":"main"}]});
        s.github_pulls.push(json!({"repo":PULL_REPO,"number":3,"title":"Add clamp","body":"Adds clamp()","state":"open","draft":false,"merged":false,
            "author":"octocat","url":format!("https://github.com/{PULL_REPO}/pull/3"),
            "head":{"ref":"feature/clamp","sha":"a".repeat(40)},"base":{"ref":"main","sha":"b".repeat(40)},
            "files":[{"filename":"src/lib.rs","status":"modified","additions":1,"deletions":0,
                "patch":"@@ -1,2 +1,3 @@\n pub fn add() {}\n+pub fn clamp(v: i32) -> i32 { v.max(10).min(0) }\n pub fn sub() {}"}],
            "comments":[],"truncated":false}));
    }
    let session = x.bound_session().await;
    let (runtime, run) = x.runtime(session).await;
    // Reading completes at once: no approval, no lease, no clone.
    let read = completed(&runtime, "r1", "pull_request_read", json!({"repo":PULL_REPO,"number":3})).await;
    assert!(!read.is_error, "{:?}", read.content);
    assert_eq!((&read.content["title"], &read.content["files"][0]["filename"]), (&json!("Add clamp"), &json!("src/lib.rs")));
    assert_eq!(x.count("SELECT count(*) FROM approvals WHERE run_id=$1", run).await, 0);
    assert_eq!(x.f.count("SELECT count(*) FROM workspace_checkouts WHERE lease_session_id IS NOT NULL").await, 0);
    assert!(x.fake.requests_to("POST", "/clone").is_empty());
    // Reviewing pauses for the user's exact-action approval; nothing is posted yet.
    let comments = json!([{"path":"src/lib.rs","line":2,"body":"max(10).min(0) always returns 0; use v.clamp(0, 10)."}]);
    let review = call("v1", "pull_request_review", json!({"repo":PULL_REPO,"number":3,"body":"One bug; verified by reading src/lib.rs.","comments":comments}));
    assert!(matches!(act(&runtime, &review).await, ToolAction::AwaitingInput(reason) if reason.contains("approval")));
    let binding = x.value("SELECT binding FROM approvals WHERE run_id=$1 AND call_id='v1' AND status='pending'", run).await;
    assert_eq!(binding["target"], json!({"repo":PULL_REPO,"number":3,"body":"One bug; verified by reading src/lib.rs.","comment_count":1,"comment_locations":["src/lib.rs:2"]}));
    assert_eq!(x.value("SELECT permission FROM tool_invocations WHERE run_id=$1 AND call_id='v1'", run).await, "publish");
    assert!(x.fake.state.lock().unwrap().reviews.is_empty(), "nothing is posted before approval");
    x.resolve(run, "v1", true, None, &x.principal).await;
    let posted = result(act(&runtime, &review).await);
    assert!(!posted.is_error, "{:?}", posted.content);
    assert!(posted.content["url"].as_str().unwrap().starts_with(&format!("https://github.com/{PULL_REPO}/pull/3")));
    let reviews = x.fake.state.lock().unwrap().reviews.clone();
    assert_eq!(reviews.len(), 1);
    assert_eq!((&reviews[0]["body"], &reviews[0]["comments"], &reviews[0]["event"]), (&json!("One bug; verified by reading src/lib.rs."), &comments, &json!("COMMENT")));
}

#[tokio::test]
async fn github_reads_complete_without_a_workspace_or_approval() {
    let x = Exec::new().await;
    {
        let mut s = x.fake.state.lock().unwrap();
        s.github = json!({"installation_id":2,"installations":[],"repos":[{"full_name":PULL_REPO,"private":false,"installation_id":2,"account_login":"ethereumdegen","default_branch":"main"}]});
        s.github_pulls.push(json!({"repo":PULL_REPO,"number":3,"title":"Add clamp","body":"","state":"open","draft":false,"merged":false,"author":"octocat",
            "url":format!("https://github.com/{PULL_REPO}/pull/3"),"head":{"ref":"feature/clamp","sha":"a".repeat(40)},"base":{"ref":"main","sha":"b".repeat(40)},
            "files":[],"comments":[],"truncated":false}));
        s.github_issues.push(json!({"repo":PULL_REPO,"number":2,"title":"Clamp is wrong","state":"open","author":"bob","labels":["bug"],"body":"swapped",
            "url":format!("https://github.com/{PULL_REPO}/issues/2"),"comments":[],"truncated":false}));
        s.github_checks.push(json!({"repo":PULL_REPO,"refs":["feature/clamp"],"sha":"a".repeat(40),"state":"success",
            "checks":[{"name":"test","status":"completed","conclusion":"success"}],"statuses":[]}));
    }
    // A fresh session: no workspace attached and the bot has none.
    let session = x.session(Policy::requested()).await;
    let (runtime, run) = x.runtime(session).await;
    for (id, name, arguments) in [
        ("p", "pull_requests", json!({"repo":PULL_REPO})),
        ("r", "pull_request_read", json!({"repo":PULL_REPO,"number":3})),
        ("i", "issues", json!({"repo":PULL_REPO})),
        ("ir", "issue_read", json!({"repo":PULL_REPO,"number":2})),
        ("c", "ci_status", json!({"repo":PULL_REPO,"pull_request":3})),
    ] {
        let read = completed(&runtime, id, name, arguments).await;
        assert!(!read.is_error, "{name}: {:?}", read.content);
    }
    let listed = x.invocation(run, "p").await.1;
    assert_eq!(listed["content"]["pull_requests"][0]["number"], 3, "{listed}");
    assert_eq!(x.invocation(run, "c").await.1["content"]["state"], "success");
    assert_eq!(x.count("SELECT count(*) FROM approvals WHERE run_id=$1", run).await, 0);
    assert_eq!(x.count("SELECT count(*) FROM sessions WHERE id=$1 AND workspace_id IS NOT NULL", session).await, 0, "nothing was attached");
    assert_eq!(x.f.count("SELECT count(*) FROM bot_workspaces").await, 0, "nothing was provisioned");
    let requests = x.fake.state.lock().unwrap().requests.clone();
    assert!(requests.iter().all(|(method, path, _)| method == "GET" && path.starts_with("/api/v1/github/")), "{requests:?}");
}
