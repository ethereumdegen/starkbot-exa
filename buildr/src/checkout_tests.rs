//! Workspace checkouts (`repo_clone`) against the loopback Buildr simulator: real
//! local git checkouts and the real remote helper behind Buildr's HTTP routes.
use super::*;
use crate::testing::FakeBuildr;
use starkbot_core::{Checkout, ToolResult};

#[derive(Default)]
struct Sink {
    saved: Mutex<Option<Value>>,
    recorded: Mutex<Vec<(Uuid, Checkout)>>,
    branches: Mutex<Vec<(Uuid, Checkout)>>,
    leases: Mutex<Vec<(Uuid, Checkout)>>,
    attached: Mutex<Vec<Uuid>>,
    retired: Mutex<Vec<Uuid>>,
    published: Mutex<Vec<(Uuid, String, Value)>>,
}
#[async_trait]
impl RemoteEvents for Sink {
    async fn emit(&self, _: &str, _: Value) -> Result<()> {
        Ok(())
    }
    async fn bind_workspace(&self, _: Uuid) -> Result<()> {
        Ok(())
    }
    async fn checkpoint(&self, state: Value) -> Result<()> {
        *self.saved.lock().unwrap() = Some(state);
        Ok(())
    }
    async fn checkpoint_state(&self) -> Result<Option<Value>> {
        Ok(self.saved.lock().unwrap().clone())
    }
    async fn record_checkout(&self, workspace: Uuid, checkout: &Checkout) -> Result<()> {
        self.recorded.lock().unwrap().push((workspace, checkout.clone()));
        Ok(())
    }
    async fn record_checkout_branch(&self, workspace: Uuid, checkout: &Checkout) -> Result<()> {
        self.branches.lock().unwrap().push((workspace, checkout.clone()));
        Ok(())
    }
    async fn take_checkout_lease(&self, workspace: Uuid, checkout: &Checkout) -> Result<()> {
        self.leases.lock().unwrap().push((workspace, checkout.clone()));
        Ok(())
    }
    async fn attach_workspace(&self, workspace: Uuid) -> Result<Vec<Checkout>> {
        self.attached.lock().unwrap().push(workspace);
        Ok(vec![checkout("ethereumdegen/reclipr", "reclipr", None)])
    }
    async fn retire_bot_workspace(&self, workspace: Uuid) -> Result<()> {
        self.retired.lock().unwrap().push(workspace);
        Ok(())
    }
    async fn publication_state(&self, workspace: Uuid) -> Result<Option<Value>> {
        let saved = self.saved.lock().unwrap().clone();
        Ok(saved.filter(|s| s["phase"] == "publication" && s["workspace_id"] == json!(workspace)))
    }
    async fn publish_checkout(&self, workspace: Uuid, dir: &str, publication: &Value) -> Result<()> {
        self.published.lock().unwrap().push((workspace, dir.to_owned(), publication.clone()));
        Ok(())
    }
}
fn tool(name: &str, arguments: Value) -> ToolCall {
    ToolCall { id: format!("call-{}", Uuid::new_v4().simple()), name: name.into(), arguments }
}
const SESSION: Uuid = Uuid::from_u128(7);
/// A session attached to its bot's `workspace`: the unpublished `app` checkout first,
/// then the given cloned checkouts. Without a workspace, nothing is checked out.
fn session(workspace: Option<Uuid>, checkouts: Vec<Checkout>) -> ToolContext {
    ToolContext {
        session_id: SESSION,
        run_id: Uuid::new_v4(),
        workspace_id: workspace,
        checkouts: workspace.map(|_| app()).into_iter().chain(checkouts).collect(),
        bot_workspace: workspace,
    }
}
/// A recorded checkout cloned from the simulator's `main`, with a free lease.
fn checkout(repo: &str, dir: &str, branch: Option<String>) -> Checkout {
    Checkout {
        repo: Some(repo.into()),
        dir: dir.into(),
        branch,
        default_branch: Some("main".into()),
        lease_session_id: None,
    }
}
fn leased(checkout: Checkout, holder: Uuid) -> Checkout {
    Checkout { lease_session_id: Some(holder), ..checkout }
}
fn executor(fake: &FakeBuildr) -> ToolExecutor {
    ToolExecutor::new(BuildrClient::new(&fake.url, "test-only-key").unwrap())
}
async fn run(executor: &ToolExecutor, call: &ToolCall, context: &ToolContext, sink: &Sink) -> Result<ToolResult> {
    executor.execute(call, context, &CancellationToken::new(), sink).await
}

#[tokio::test]
async fn github_repos_filters_case_insensitively_bounds_and_reports_installation_errors() {
    let fake = FakeBuildr::start().await;
    let mut repos: Vec<Value> = (0..250)
        .map(|n| json!({"full_name":format!("acme/service-{n}"),"private":true,"default_branch":"main","installation_id":1,"account_login":"acme","html_url":"x"}))
        .collect();
    repos.push(json!({"full_name":"ethereumdegen/reclipr","private":false,"default_branch":"main","installation_id":2,"account_login":"ethereumdegen"}));
    fake.state.lock().unwrap().github = json!({"installation_id":2,"repos":repos,"installations":[
        {"installation_id":1,"account_login":"acme","repos":[]},
        {"installation_id":3,"account_login":"broken-org","repos":[],"error":"GitHub API 401: installation suspended"}]});
    let executor = executor(&fake);
    let sink = Sink::default();
    // No workspace is needed to discover repositories.
    let found = run(&executor, &tool("github_repos", json!({"query":"RECLIPR"})), &session(None, vec![]), &sink).await.unwrap();
    assert!(!found.is_error);
    assert_eq!(found.content["repos"], json!([{"full_name":"ethereumdegen/reclipr","private":false,"installation_id":2,"account_login":"ethereumdegen","default_branch":"main"}]));
    assert_eq!(found.content["errors"], json!([{"installation_id":3,"account_login":"broken-org","error":"GitHub API 401: installation suspended"}]));
    let all = run(&executor, &tool("github_repos", json!({})), &session(None, vec![]), &sink).await.unwrap();
    assert_eq!(all.content["repos"].as_array().unwrap().len(), 200);
    assert_eq!(all.content["total_matches"], 251);
    assert_eq!(all.content["truncated"], true);
    assert_eq!(ToolExecutor::permission(&tool("github_repos", json!({"query":"x"}))).unwrap(), Permission::Read);
    assert!(ToolExecutor::permission(&tool("github_repos", json!({"owner":"x"}))).is_err());
}

#[test]
fn repo_clone_validates_owner_name_and_requires_write() {
    assert_eq!(ToolExecutor::permission(&tool("repo_clone", json!({"repo":"ethereumdegen/reclipr"}))).unwrap(), Permission::Write);
    for bad in ["reclipr", "a/b/c", "../x", "owner/..", "owner/na me", "-x/y;rm", ""] {
        assert!(ToolExecutor::permission(&tool("repo_clone", json!({"repo":bad}))).is_err(), "{bad}");
    }
    assert!(ToolExecutor::permission(&tool("read", json!({"path":"a","repo":"../etc"}))).is_err());
    assert!(ToolExecutor::permission(&tool("read", json!({"path":"a","repo":"owner/x y"}))).is_err());
    assert_eq!(ToolExecutor::permission(&tool("git", json!({"op":"log","limit":50,"repo":"reclipr"}))).unwrap(), Permission::Read);
    assert_eq!(ToolExecutor::permission(&tool("git", json!({"op":"show","rev":"HEAD~1"}))).unwrap(), Permission::Read);
    for bad in [json!({"op":"log","limit":51}), json!({"op":"log","limit":0}), json!({"op":"show","rev":"--output=/tmp/x"}),
        json!({"op":"show","rev":"HEAD;id"}), json!({"op":"show","rev":"$(id)"}), json!({"op":"status","limit":1}), json!({"op":"commit","message":"m","rev":"HEAD"})] {
        assert!(ToolExecutor::permission(&tool("git", bad.clone())).is_err(), "{bad}");
    }
}

#[test]
fn repo_resolution_app_one_many_and_unknown() {
    let reclipr = checkout("ethereumdegen/reclipr", "reclipr", None);
    let other = checkout("acme/api", "api", Some(format!("starkbot/{}", Uuid::from_u128(7))));
    // Before any clone the workspace's own app checkout is the only target.
    let none = session(Some(Uuid::new_v4()), vec![]);
    assert_eq!(resolve_checkout(None, &none).unwrap(), &app());
    assert_eq!(resolve_checkout(Some("app"), &none).unwrap(), &app());
    let error = resolve_checkout(Some("ethereumdegen/reclipr"), &none).unwrap_err().to_string();
    assert!(error.contains("repo_clone") && error.contains("app (unpublished, no remote)"), "{error}");
    // Without a workspace there is nothing to act in.
    let error = resolve_checkout(None, &session(None, vec![])).unwrap_err().to_string();
    assert!(error.contains("workspace_create"), "{error}");
    // With one cloned repository it is the default; app stays reachable by name.
    let one = session(Some(Uuid::new_v4()), vec![reclipr.clone()]);
    assert_eq!(resolve_checkout(None, &one).unwrap(), &reclipr);
    assert_eq!(resolve_checkout(Some("EthereumDegen/Reclipr"), &one).unwrap(), &reclipr);
    assert_eq!(resolve_checkout(Some("reclipr"), &one).unwrap(), &reclipr);
    assert_eq!(resolve_checkout(Some("app"), &one).unwrap(), &app());
    assert!(resolve_checkout(Some("acme/api"), &one).is_err(), "never-cloned repository is refused");
    // Several remotes need repo.
    let many = session(Some(Uuid::new_v4()), vec![reclipr.clone(), other.clone()]);
    let error = resolve_checkout(None, &many).unwrap_err().to_string();
    assert!(error.contains("pass repo") && error.contains("ethereumdegen/reclipr") && error.contains("acme/api"), "{error}");
    assert_eq!(resolve_checkout(Some("api"), &many).unwrap(), &other);
    // Without remotes, several checkouts never silently pick one.
    let extra = Checkout { repo: None, dir: "scratch".into(), ..app() };
    let ambiguous = ToolContext { checkouts: vec![app(), extra], ..none.clone() };
    assert!(resolve_checkout(None, &ambiguous).unwrap_err().to_string().contains("no checkout to act in"));
    // The approval binding carries the resolved target, not just the raw argument.
    assert_eq!(approval_target(&tool("write", json!({"path":"a","content":"b"})), &one),
        json!({"repo":"ethereumdegen/reclipr","dir":"reclipr","branch":null}));
    assert_eq!(approval_target(&tool("git", json!({"op":"push","repo":"api"})), &many),
        json!({"repo":"acme/api","dir":"api","branch":other.branch}));
    assert_eq!(approval_target(&tool("bash", json!({"cmd":"ls"})), &none), json!({"repo":null,"dir":"app","branch":null}));
    assert_eq!(approval_target(&tool("publish_repository", json!({"repo":"app"})), &one), json!({"repo":null,"dir":"app","branch":null}));
    assert_eq!(approval_target(&tool("publication_snapshot", json!({"repo":"acme/web"})), &one), json!({"unresolved":"acme/web"}));
    assert_eq!(approval_target(&tool("repo_clone", json!({"repo":"acme/web"})), &none), json!({"repo":"acme/web"}));
    assert_eq!(approval_target(&tool("workspace_wake", json!({})), &one), Value::Null);
}

#[tokio::test]
async fn fresh_clone_is_recorded_once_and_read_only_tools_never_create_a_branch() {
    let fake = FakeBuildr::start().await;
    let executor = executor(&fake);
    let sink = Sink::default();
    let empty = session(Some(fake.workspace), vec![]);
    let cloned = run(&executor, &tool("repo_clone", json!({"repo":"ethereumdegen/reclipr"})), &empty, &sink).await.unwrap();
    assert!(!cloned.is_error, "{:?}", cloned.content);
    assert_eq!(cloned.content["dir"], "reclipr");
    assert_eq!(cloned.content["workspace_id"], json!(fake.workspace));
    assert_eq!(cloned.content["head"]["subject"], "Add clip trimming");
    assert_eq!(cloned.content["head"]["sha"], fake.git("reclipr", &["rev-parse", "HEAD"]));
    assert_eq!(fake.requests_to("POST", "/clone"), vec![json!({"repo_full_name":"ethereumdegen/reclipr","dir":"reclipr","replace":false})]);
    let recorded = sink.recorded.lock().unwrap().clone();
    assert_eq!(recorded, vec![(fake.workspace, checkout("ethereumdegen/reclipr", "reclipr", None))]);
    assert_eq!(fake.branches("reclipr"), vec!["main"]);

    let context = session(Some(fake.workspace), vec![checkout("ethereumdegen/reclipr", "reclipr", None)]);
    let log = run(&executor, &tool("git", json!({"op":"log","limit":5,"repo":"ethereumdegen/reclipr"})), &context, &sink).await.unwrap();
    assert!(!log.is_error, "{:?}", log.content);
    let output = log.content["output"].as_str().unwrap();
    assert!(output.lines().next().unwrap().ends_with("Add clip trimming"), "{output}");
    assert!(output.contains("Initial commit"));
    let show = run(&executor, &tool("git", json!({"op":"show","repo":"reclipr"})), &context, &sink).await.unwrap();
    let output = show.content["output"].as_str().unwrap();
    assert!(output.contains("src/clips.rs") && output.contains("+pub fn trim_clip() {}"), "{output}");
    // A single checkout is the default target; AGENTS.md comes from the checkout, not app.
    let read = run(&executor, &tool("read", json!({"path":"AGENTS.md"})), &context, &sink).await.unwrap();
    assert!(read.content["content"].as_str().unwrap().contains("Run the tests before committing."), "{:?}", read.content);
    let status = run(&executor, &tool("git", json!({"op":"status"})), &context, &sink).await.unwrap();
    assert!(!status.is_error);
    assert_eq!(fake.branches("reclipr"), vec!["main"], "read operations never create branches");
    assert!(fake.requests_to("POST", "/git").is_empty());
    assert!(sink.branches.lock().unwrap().is_empty());
    // A repository this session never cloned is refused before any remote effect.
    let refused = run(&executor, &tool("read", json!({"path":"README.md","repo":"acme/secret"})), &context, &sink).await.unwrap_err();
    assert!(refused.to_string().contains("not a checkout of this session's workspace"), "{refused}");
    let listed = run(&executor, &tool("repo_list", json!({})), &context, &sink).await.unwrap();
    assert_eq!(listed.content["checkouts"], json!([
        {"repo":null,"dir":"app","branch":null,"default_branch":null,"lease_session_id":null},
        {"repo":"ethereumdegen/reclipr","dir":"reclipr","branch":null,"default_branch":"main","lease_session_id":null}]));
    assert!(sink.leases.lock().unwrap().is_empty(), "read tools never take the lease");
}

#[tokio::test]
async fn recloning_a_recorded_checkout_verifies_and_preserves_changes() {
    let fake = FakeBuildr::start().await;
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    std::fs::write(fake.dir("reclipr").join("work.txt"), "uncommitted").unwrap();
    let executor = executor(&fake);
    let sink = Sink::default();
    let context = session(Some(fake.workspace), vec![checkout("ethereumdegen/reclipr", "reclipr", None)]);
    let result = run(&executor, &tool("repo_clone", json!({"repo":"EthereumDegen/Reclipr"})), &context, &sink).await.unwrap();
    assert!(!result.is_error);
    assert_eq!(result.content["already_cloned"], true);
    assert_eq!(result.content["dir"], "reclipr");
    assert!(fake.requests_to("POST", "/clone").is_empty());
    assert!(sink.recorded.lock().unwrap().is_empty());
    assert_eq!(std::fs::read_to_string(fake.dir("reclipr").join("work.txt")).unwrap(), "uncommitted");
}

#[tokio::test]
async fn clone_dir_collisions_get_a_suffix_and_unrecorded_clones_are_never_repeated() {
    let fake = FakeBuildr::start().await;
    fake.seed_checkout("someone/reclipr", "reclipr");
    let executor = executor(&fake);
    let sink = Sink::default();
    let context = session(Some(fake.workspace), vec![]);
    let cloned = run(&executor, &tool("repo_clone", json!({"repo":"ethereumdegen/reclipr"})), &context, &sink).await.unwrap();
    assert_eq!(cloned.content["dir"], "reclipr-2");
    assert_eq!(fake.git("reclipr-2", &["remote", "get-url", "origin"]), "https://github.com/ethereumdegen/reclipr.git");
    // someone/reclipr is in the workspace but was never recorded by this session.
    let refused = run(&executor, &tool("repo_clone", json!({"repo":"someone/reclipr"})), &context, &sink).await.unwrap_err();
    assert!(refused.to_string().contains("will not be cloned again"), "{refused}");
    assert_eq!(fake.requests_to("POST", "/clone").len(), 1);
}

#[tokio::test]
async fn failed_clone_records_nothing_and_interrupted_clone_is_indeterminate() {
    let fake = FakeBuildr::start().await;
    fake.state.lock().unwrap().clone_failure = Some("fatal: repository not found".into());
    let executor = executor(&fake);
    let sink = Sink::default();
    let context = session(Some(fake.workspace), vec![]);
    let failed = run(&executor, &tool("repo_clone", json!({"repo":"ethereumdegen/missing"})), &context, &sink).await.unwrap();
    assert!(failed.is_error);
    assert!(failed.content["output"].as_str().unwrap().contains("repository not found"));
    assert!(sink.recorded.lock().unwrap().is_empty());

    {
        let mut state = fake.state.lock().unwrap();
        state.clone_failure = None;
        state.drop_clone = true;
    }
    let call = tool("repo_clone", json!({"repo":"ethereumdegen/reclipr"}));
    let error = run(&executor, &call, &context, &sink).await.unwrap_err();
    assert!(error.downcast_ref::<IndeterminateError>().is_some(), "{error}");
    assert!(sink.recorded.lock().unwrap().is_empty());
    // Replaying the same journaled call never reaches the clone route again.
    let replay = run(&executor, &call, &context, &sink).await.unwrap_err();
    assert!(replay.downcast_ref::<IndeterminateError>().is_some());
    assert_eq!(fake.requests_to("POST", "/clone").len(), 2, "one failed clone and one interrupted clone");
}

#[tokio::test]
async fn repo_clone_requires_a_bound_ready_workspace() {
    let fake = FakeBuildr::start().await;
    let executor = executor(&fake);
    let sink = Sink::default();
    fake.state.lock().unwrap().status = "hibernated".into();
    let error = run(&executor, &tool("repo_clone", json!({"repo":"ethereumdegen/reclipr"})), &session(Some(fake.workspace), vec![]), &sink).await.unwrap_err();
    assert!(error.to_string().contains("not ready"), "{error}");
    assert!(run(&executor, &tool("repo_clone", json!({"repo":"ethereumdegen/reclipr"})), &session(None, vec![]), &sink).await.is_err());
    assert!(fake.requests_to("POST", "/clone").is_empty());
}

#[tokio::test]
async fn first_commit_lazily_creates_the_session_branch_and_push_is_restricted_to_it() {
    let fake = FakeBuildr::start().await;
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    let executor = executor(&fake);
    let sink = Sink::default();
    let fresh = session(Some(fake.workspace), vec![leased(checkout("ethereumdegen/reclipr", "reclipr", None), SESSION)]);
    let branch = format!("starkbot/{}", fresh.session_id);
    let early = run(&executor, &tool("git", json!({"op":"push","repo":"reclipr"})), &fresh, &sink).await.unwrap_err();
    assert!(early.to_string().contains("commit first"), "{early}");
    let other = run(&executor, &tool("git", json!({"op":"commit","message":"m","branch":"main"})), &fresh, &sink).await.unwrap_err();
    assert!(other.to_string().contains("this session's branch"), "{other}");
    assert!(fake.requests_to("POST", "/git").is_empty());

    let wrote = run(&executor, &tool("write", json!({"path":"NOTES.md","content":"notes\n","repo":"ethereumdegen/reclipr"})), &fresh, &sink).await.unwrap();
    assert!(!wrote.is_error, "{:?}", wrote.content);
    assert_eq!(fake.branches("reclipr"), vec!["main"], "writes alone create no branch");
    let committed = run(&executor, &tool("git", json!({"op":"commit","message":"Add notes"})), &fresh, &sink).await.unwrap();
    assert!(!committed.is_error, "{:?}", committed.content);
    assert_eq!(committed.content["branch"], branch);
    assert_eq!(committed.content["branch_created"], true);
    assert_eq!(fake.git("reclipr", &["symbolic-ref", "--short", "HEAD"]), branch);
    assert_eq!(fake.git("reclipr", &["log", "-1", "--format=%s"]), "Add notes");
    assert_eq!(fake.git("reclipr", &["rev-parse", "main"]), fake.git("reclipr", &["rev-parse", "HEAD~1"]), "main is untouched");
    assert_eq!(sink.branches.lock().unwrap().clone(), vec![(fake.workspace, leased(checkout("ethereumdegen/reclipr", "reclipr", Some(branch.clone())), SESSION))]);
    assert!(sink.leases.lock().unwrap().is_empty(), "the holder never re-takes its lease");

    let bound = session(Some(fake.workspace), vec![leased(checkout("ethereumdegen/reclipr", "reclipr", Some(branch.clone())), SESSION)]);
    std::fs::write(fake.dir("reclipr").join("NOTES.md"), "more\n").unwrap();
    let again = run(&executor, &tool("git", json!({"op":"commit","message":"More notes"})), &bound, &sink).await.unwrap();
    assert_eq!(again.content["branch_created"], false);
    assert_eq!(sink.branches.lock().unwrap().len(), 1);
    let wrong = run(&executor, &tool("git", json!({"op":"push","branch":"main"})), &bound, &sink).await.unwrap_err();
    assert!(wrong.to_string().contains("this session's branch"), "{wrong}");
    let pushed = run(&executor, &tool("git", json!({"op":"push"})), &bound, &sink).await.unwrap();
    assert!(!pushed.is_error, "{:?}", pushed.content);
    assert_eq!(fake.state.lock().unwrap().pushed, vec![("reclipr".to_owned(), branch.clone())]);
    // A clean tree left on the default branch (e.g. by an interrupted lease switch) is put
    // back on the holder's own branch instead of wedging every later call.
    fake.git("reclipr", &["switch", "main"]);
    let resumed = run(&executor, &tool("git", json!({"op":"push"})), &bound, &sink).await.unwrap();
    assert!(!resumed.is_error, "{:?}", resumed.content);
    assert_eq!(fake.git("reclipr", &["symbolic-ref", "--short", "HEAD"]), branch);
    assert_eq!(fake.state.lock().unwrap().pushed.len(), 2);
    // A dirty tree is never switched, and a checkout moved to any other branch fails
    // verification before any effect.
    fake.git("reclipr", &["switch", "main"]);
    std::fs::write(fake.dir("reclipr").join("wip.txt"), "wip\n").unwrap();
    let dirty = run(&executor, &tool("git", json!({"op":"push"})), &bound, &sink).await.unwrap_err();
    assert!(dirty.to_string().contains("uncommitted"), "{dirty}");
    std::fs::remove_file(fake.dir("reclipr").join("wip.txt")).unwrap();
    fake.git("reclipr", &["switch", "-c", "feature"]);
    let moved = run(&executor, &tool("git", json!({"op":"push"})), &bound, &sink).await.unwrap_err();
    assert!(moved.to_string().contains("verification"), "{moved}");
    assert_eq!(fake.state.lock().unwrap().pushed.len(), 2);
}

#[tokio::test]
async fn app_dir_stays_verifiable_beside_checkouts_and_diff_selects_a_checkout() {
    let fake = FakeBuildr::start().await;
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    fake.seed_checkout("acme/api", "api");
    let client = BuildrClient::new(&fake.url, "test-only-key").unwrap();
    // Buildr mirrors a checkout as the workspace repo; the workspace still verifies.
    assert_eq!(client.verify_workspace(fake.workspace).await.unwrap()["id"], json!(fake.workspace));
    let executor = executor(&fake);
    let context = session(Some(fake.workspace), vec![
        checkout("ethereumdegen/reclipr", "reclipr", None), checkout("acme/api", "api", None)]);
    std::fs::write(fake.dir("api").join("README.md"), "changed\n").unwrap();
    assert!(executor.diff(&context, None).await.unwrap_err().to_string().contains("pass repo"));
    let diff = executor.diff(&context, Some("acme/api")).await.unwrap();
    assert!(diff.content["output"].as_str().unwrap().contains("+changed"), "{:?}", diff.content);
    // The app checkout stays a verifiable plain directory beside the clones.
    let empty = executor.diff(&context, Some("app")).await.unwrap();
    assert_eq!(empty.content["diff"], Value::Null);
    assert_eq!(empty.content["repo"], Value::Null);
    assert!(empty.content["message"].as_str().unwrap().contains("no git history until it is published"));
    assert!(executor.diff(&context, Some("other/repo")).await.is_err());
}

const OTHER: Uuid = Uuid::from_u128(8);
fn as_session(id: Uuid, checkouts: Vec<Checkout>, workspace: Uuid) -> ToolContext {
    ToolContext { session_id: id, ..session(Some(workspace), checkouts) }
}

#[tokio::test]
async fn shared_checkout_lease_refuses_a_dirty_foreign_tree_and_switches_branches_on_transfer() {
    let fake = FakeBuildr::start().await;
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    let executor = executor(&fake);
    let sink = Sink::default();
    let (mine, theirs) = (format!("starkbot/{SESSION}"), format!("starkbot/{OTHER}"));
    let base = checkout("ethereumdegen/reclipr", "reclipr", None);
    // SESSION holds the lease and leaves uncommitted work in the shared tree.
    let holder = as_session(SESSION, vec![leased(base.clone(), SESSION)], fake.workspace);
    let wrote = run(&executor, &tool("write", json!({"path":"NOTES.md","content":"A\n"})), &holder, &sink).await.unwrap();
    assert!(!wrote.is_error, "{:?}", wrote.content);

    // Another session reads the current tree but cannot mutate it.
    let other = as_session(OTHER, vec![leased(base.clone(), SESSION)], fake.workspace);
    let read = run(&executor, &tool("read", json!({"path":"NOTES.md"})), &other, &sink).await.unwrap();
    assert_eq!(read.content["content"], "A\n");
    for call in [tool("write", json!({"path":"B.md","content":"B\n"})), tool("bash", json!({"cmd":"touch B.md"})),
        tool("git", json!({"op":"commit","message":"B"}))] {
        let refused = run(&executor, &call, &other, &sink).await.unwrap_err().to_string();
        assert!(refused.contains(&SESSION.to_string()) && refused.contains("uncommitted"), "{refused}");
    }
    assert!(!fake.dir("reclipr").join("B.md").exists());
    assert!(sink.leases.lock().unwrap().is_empty() && sink.branches.lock().unwrap().is_empty());
    assert!(fake.requests_to("POST", "/git").is_empty());

    // Once the holder commits (clean tree on its own branch), the lease transfers and the
    // tree returns to the default branch for a session without its own branch.
    let committed = run(&executor, &tool("git", json!({"op":"commit","message":"A notes"})), &holder, &sink).await.unwrap();
    assert!(!committed.is_error, "{:?}", committed.content);
    assert_eq!(fake.git("reclipr", &["symbolic-ref", "--short", "HEAD"]), mine);
    let wrote = run(&executor, &tool("write", json!({"path":"B.md","content":"B\n"})), &other, &sink).await.unwrap();
    assert!(!wrote.is_error, "{:?}", wrote.content);
    assert_eq!(sink.leases.lock().unwrap().clone(), vec![(fake.workspace, leased(base.clone(), SESSION))], "compare-and-set names the previous holder");
    assert_eq!(fake.git("reclipr", &["symbolic-ref", "--short", "HEAD"]), "main");
    assert!(!fake.dir("reclipr").join("NOTES.md").exists(), "the other session's commit stays on its branch");
    let other = as_session(OTHER, vec![leased(base.clone(), OTHER)], fake.workspace);
    let committed = run(&executor, &tool("git", json!({"op":"commit","message":"B notes"})), &other, &sink).await.unwrap();
    assert_eq!(committed.content["branch"], theirs);
    assert_eq!(fake.git("reclipr", &["symbolic-ref", "--short", "HEAD"]), theirs);
    assert_eq!(fake.git("reclipr", &["log", "-2", "--format=%s", &theirs]), "B notes\nAdd clip trimming", "branches stay per session");
    assert_eq!(fake.git("reclipr", &["log", "-1", "--format=%s", &mine]), "A notes");

    // The first session takes the clean tree back onto its own branch.
    let holder = as_session(SESSION, vec![leased(checkout("ethereumdegen/reclipr", "reclipr", Some(mine.clone())), OTHER)], fake.workspace);
    let wrote = run(&executor, &tool("write", json!({"path":"MORE.md","content":"A2\n"})), &holder, &sink).await.unwrap();
    assert!(!wrote.is_error, "{:?}", wrote.content);
    assert_eq!(fake.git("reclipr", &["symbolic-ref", "--short", "HEAD"]), mine);
    assert_eq!(sink.leases.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn agent_chat_workspace_create_attaches_to_the_bot_workspace_without_provisioning() {
    let fake = FakeBuildr::start().await;
    fake.state.lock().unwrap().status = "hibernated".into();
    let executor = executor(&fake);
    let sink = Sink::default();
    let context = ToolContext { bot_workspace: Some(fake.workspace), ..session(None, vec![]) };
    let call = tool("workspace_create", json!({}));
    assert_eq!(approval_target(&call, &context), json!({"bot_workspace":fake.workspace}));
    let attached = run(&executor, &call, &context, &sink).await.unwrap();
    assert!(!attached.is_error, "{:?}", attached.content);
    assert_eq!(attached.content["attached"], true);
    assert_eq!(attached.content["workspace_id"], json!(fake.workspace));
    assert_eq!(attached.content["checkouts"][0]["repo"], "ethereumdegen/reclipr");
    assert_eq!(*sink.attached.lock().unwrap(), vec![fake.workspace]);
    assert!(fake.requests_to("POST", "/api/v1/workspaces").is_empty(), "no new compute");
    assert_eq!(fake.requests_to("POST", "/wake").len(), 1, "a hibernated bot workspace is woken");
    // A session already attached reports its recorded checkouts without re-attaching.
    let bound = session(Some(fake.workspace), vec![]);
    let again = run(&executor, &tool("workspace_create", json!({})), &bound, &sink).await.unwrap();
    assert_eq!(again.content["checkouts"], json!([app()]));
    assert_eq!(sink.attached.lock().unwrap().len(), 1);
    // Without a reusable bot workspace a new one is provisioned.
    let fresh = session(None, vec![]);
    assert_eq!(approval_target(&tool("workspace_create", json!({})), &fresh), json!({"bot_workspace":null}));
    let created = run(&executor, &tool("workspace_create", json!({})), &fresh, &sink).await.unwrap();
    assert!(!created.is_error, "{:?}", created.content);
    assert_eq!(fake.requests_to("POST", "/api/v1/workspaces").len(), 1);
}

#[tokio::test]
async fn shell_waits_for_other_sessions_leases_on_every_checkout_including_app() {
    let fake = FakeBuildr::start().await;
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    fake.seed_checkout("acme/api", "api");
    let executor = executor(&fake);
    let sink = Sink::default();
    // Shell can reach any directory: while another session leases reclipr, bash/build/
    // test/serve are refused in app and in other checkouts alike.
    let (reclipr, api) = (checkout("ethereumdegen/reclipr", "reclipr", None), checkout("acme/api", "api", None));
    let context = as_session(SESSION, vec![leased(reclipr.clone(), OTHER), api.clone()], fake.workspace);
    for (name, arguments) in [("bash", json!({"cmd":"rm -rf ../reclipr","repo":"app"})), ("bash", json!({"cmd":"ls","repo":"api"})),
        ("serve", json!({"cmd":"npm start","repo":"api"})), ("serve", json!({"cmd":"npm start","repo":"app"}))] {
        let refused = run(&executor, &tool(name, arguments), &context, &sink).await.unwrap_err().to_string();
        assert!(refused.contains(&OTHER.to_string()) && refused.contains("reclipr"), "{name}: {refused}");
    }
    assert!(fake.requests_to("POST", "/exec").is_empty() && sink.leases.lock().unwrap().is_empty(), "nothing ran");
    // Typed file tools stay scoped to their own checkout and take its lease.
    let wrote = run(&executor, &tool("write", json!({"path":"NOTES.md","content":"x\n","repo":"api"})), &context, &sink).await.unwrap();
    assert!(!wrote.is_error, "{:?}", wrote.content);
    // With no foreign lease, shell runs and takes the target checkout's lease.
    let context = as_session(SESSION, vec![reclipr.clone(), leased(api.clone(), SESSION)], fake.workspace);
    let ran = run(&executor, &tool("bash", json!({"cmd":"git add -A && git -c user.name=t -c user.email=t@x commit -qm notes","repo":"api"})), &context, &sink).await.unwrap();
    assert!(!ran.is_error, "{:?}", ran.content);
    let ran = run(&executor, &tool("bash", json!({"cmd":"ls","repo":"reclipr"})), &context, &sink).await.unwrap();
    assert!(!ran.is_error, "{:?}", ran.content);
    assert_eq!(sink.leases.lock().unwrap().iter().map(|(_, c)| c.dir.as_str()).collect::<Vec<_>>(), ["api", "reclipr"]);
    // Another session's app lease (e.g. unpublished edits or a publication in flight)
    // blocks shell everywhere too: shell from any checkout reaches /workspace/app.
    let foreign_app = |checkouts: Vec<Checkout>| ToolContext {
        checkouts: std::iter::once(leased(app(), OTHER)).chain(checkouts).collect(),
        ..as_session(SESSION, vec![], fake.workspace)
    };
    let context = foreign_app(vec![leased(reclipr.clone(), SESSION), api.clone()]);
    for (name, arguments) in [("bash", json!({"cmd":"rm -rf ../app","repo":"reclipr"})), ("bash", json!({"cmd":"ls","repo":"api"})),
        ("serve", json!({"cmd":"npm start","repo":"reclipr"})), ("serve", json!({"cmd":"npm start","repo":"api"}))] {
        let refused = run(&executor, &tool(name, arguments), &context, &sink).await.unwrap_err().to_string();
        assert!(refused.contains(&OTHER.to_string()) && refused.contains("dir app"), "{name}: {refused}");
    }
    // Shell in app itself never takes the held app lease over.
    let refused = run(&executor, &tool("bash", json!({"cmd":"echo hi > shell.txt","repo":"app"})), &context, &sink).await.unwrap_err().to_string();
    assert!(refused.contains(&OTHER.to_string()) && refused.contains("releases the workspace"), "{refused}");
    assert!(!fake.dir("app").join("shell.txt").exists() && fake.dir("app").exists());
    // A foreign lease on a checkout with a remote still refuses shell in app.
    let context = foreign_app(vec![leased(reclipr.clone(), OTHER)]);
    let refused = run(&executor, &tool("bash", json!({"cmd":"ls","repo":"app"})), &context, &sink).await.unwrap_err().to_string();
    assert!(refused.contains(&OTHER.to_string()), "{refused}");
    assert_eq!(sink.leases.lock().unwrap().len(), 2, "no lease was taken while another session held one");
}

#[tokio::test]
async fn a_free_lease_on_a_dirty_tree_is_never_taken() {
    let fake = FakeBuildr::start().await;
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    std::fs::write(fake.dir("reclipr").join("stray.txt"), "left behind\n").unwrap();
    let executor = executor(&fake);
    let sink = Sink::default();
    let context = as_session(SESSION, vec![checkout("ethereumdegen/reclipr", "reclipr", None)], fake.workspace);
    for call in [tool("write", json!({"path":"B.md","content":"b\n"})), tool("git", json!({"op":"commit","message":"take it"}))] {
        let refused = run(&executor, &call, &context, &sink).await.unwrap_err().to_string();
        assert!(refused.contains("outside any working-tree lease"), "{refused}");
    }
    assert!(sink.leases.lock().unwrap().is_empty());
    assert!(!fake.dir("reclipr").join("B.md").exists());
}

#[tokio::test]
async fn an_attach_approval_never_provisions_when_the_bot_workspace_was_deleted() {
    let fake = FakeBuildr::start().await;
    fake.state.lock().unwrap().status = "deleted".into();
    let executor = executor(&fake);
    let sink = Sink::default();
    let context = ToolContext { bot_workspace: Some(fake.workspace), ..session(None, vec![]) };
    let error = run(&executor, &tool("workspace_create", json!({})), &context, &sink).await.unwrap_err().to_string();
    assert!(error.contains("call workspace_create again"), "{error}");
    assert_eq!(*sink.retired.lock().unwrap(), vec![fake.workspace]);
    assert!(fake.requests_to("POST", "/api/v1/workspaces").is_empty(), "the attach approval provisions nothing");
}

#[tokio::test]
async fn app_mutations_take_a_free_app_lease_never_a_held_one_and_git_waits_for_publication() {
    let fake = FakeBuildr::start().await;
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    let executor = executor(&fake);
    let sink = Sink::default();
    // Only app checked out: it is the default target, and a free lease is taken.
    let alone = session(Some(fake.workspace), vec![]);
    let wrote = run(&executor, &tool("write", json!({"path":"index.html","content":"<h1>A</h1>\n"})), &alone, &sink).await.unwrap();
    assert!(!wrote.is_error, "{:?}", wrote.content);
    assert_eq!(std::fs::read_to_string(fake.dir("app").join("index.html")).unwrap(), "<h1>A</h1>\n");
    assert_eq!(sink.leases.lock().unwrap().clone(), vec![(fake.workspace, app())]);
    // Held by another session: app has no git state to prove clean, so its lease never
    // transfers; the refusal names the holder and nothing is written.
    let other = as_session(SESSION, vec![checkout("ethereumdegen/reclipr", "reclipr", None)], fake.workspace);
    let other = ToolContext { checkouts: vec![leased(app(), OTHER), other.checkouts[1].clone()], ..other };
    let read = run(&executor, &tool("read", json!({"path":"index.html","repo":"app"})), &other, &sink).await.unwrap();
    assert_eq!(read.content["content"], "<h1>A</h1>\n", "reads see the holder's tree");
    for call in [tool("edit", json!({"path":"index.html","repo":"app","expected_sha256":read.content["sha256"],"old":"A","new":"B"})),
        tool("write", json!({"path":"other.txt","content":"x","repo":"app"})), tool("bash", json!({"cmd":"touch other.txt","repo":"app"}))] {
        let refused = run(&executor, &call, &other, &sink).await.unwrap_err().to_string();
        assert!(refused.contains(&OTHER.to_string()) && refused.contains("releases the workspace"), "{refused}");
    }
    assert_eq!(std::fs::read_to_string(fake.dir("app").join("index.html")).unwrap(), "<h1>A</h1>\n");
    assert!(!fake.dir("app").join("other.txt").exists());
    assert_eq!(sink.leases.lock().unwrap().len(), 1, "a held app lease is never taken");
    // The holder writes without re-taking it.
    let holder = ToolContext { checkouts: vec![leased(app(), SESSION), other.checkouts[1].clone()], ..other.clone() };
    let wrote = run(&executor, &tool("write", json!({"path":"more.txt","content":"x","repo":"app"})), &holder, &sink).await.unwrap();
    assert!(!wrote.is_error, "{:?}", wrote.content);
    assert_eq!(sink.leases.lock().unwrap().len(), 1);
    // No branch is ever created or switched: app has no git, the clone stays on main.
    assert!(!fake.dir("app").join(".git").exists());
    assert_eq!(fake.branches("reclipr"), vec!["main"]);
    assert!(fake.requests_to("POST", "/git").is_empty() && sink.branches.lock().unwrap().is_empty());
    // git in app reports that it has no history until publication; nothing is taken.
    for op in [json!({"op":"status"}), json!({"op":"commit","message":"m","repo":"app"}), json!({"op":"log","limit":1,"repo":"app"})] {
        let result = run(&executor, &tool("git", op.clone()), if op["repo"].is_null() { &alone } else { &other }, &sink).await.unwrap();
        assert!(result.is_error, "{op}");
        assert!(result.content.to_string().contains("no git history until it is published"), "{:?}", result.content);
    }
    assert_eq!(sink.leases.lock().unwrap().len(), 1);
    assert!(!fake.dir("app").join(".git").exists() && fake.requests_to("POST", "/git").is_empty());
    // A git repository appearing in app fails its plain-directory verification.
    fake.git("app", &["init", "--initial-branch=main"]);
    let refused = run(&executor, &tool("write", json!({"path":"x.txt","content":"x","repo":"app"})), &holder, &sink).await.unwrap_err();
    assert!(refused.to_string().contains("verification failed"), "{refused}");
    assert!(!fake.dir("app").join("x.txt").exists());
}

fn publish(repo: &str, snapshot: &str) -> Value {
    json!({"repo":repo,"installation_id":42,"name":"new-app","commit_message":"Publish the app","expected_snapshot":snapshot})
}

#[tokio::test]
async fn publication_names_the_app_checkout_and_refuses_checkouts_with_a_remote() {
    let fake = FakeBuildr::start().await;
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    let executor = executor(&fake);
    let sink = Sink::default();
    let context = session(Some(fake.workspace), vec![checkout("ethereumdegen/reclipr", "reclipr", None)]);
    for call in [tool("publication_snapshot", json!({})), tool("publish_repository", json!({"installation_id":42,"name":"new-app","commit_message":"m","expected_snapshot":"a".repeat(64)}))] {
        assert!(run(&executor, &call, &context, &sink).await.is_err(), "{} requires repo", call.name);
    }
    let refused = run(&executor, &tool("publication_snapshot", json!({"repo":"reclipr"})), &context, &sink).await.unwrap_err();
    assert!(refused.to_string().contains("already has a remote"), "{refused}");
    let refused = run(&executor, &tool("publish_repository", publish("ethereumdegen/reclipr", &"a".repeat(64))), &context, &sink).await.unwrap_err();
    assert!(refused.to_string().contains("already has remote"), "{refused}");
    let refused = run(&executor, &tool("publish_repository", publish("acme/web", &"a".repeat(64))), &context, &sink).await.unwrap_err();
    assert!(refused.to_string().contains("not a checkout of this session's workspace"), "{refused}");
    assert!(sink.leases.lock().unwrap().is_empty() && sink.published.lock().unwrap().is_empty());
    assert!(fake.requests_to("POST", "/publish").is_empty());
}

#[tokio::test]
async fn publishing_the_app_checkout_creates_its_remote_on_the_session_branch_only() {
    let fake = FakeBuildr::start().await;
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    let reclipr_head = fake.git("reclipr", &["rev-parse", "HEAD"]);
    let executor = executor(&fake);
    let sink = Sink::default();
    let branch = format!("starkbot/{SESSION}");
    let clone = checkout("ethereumdegen/reclipr", "reclipr", None);
    let context = session(Some(fake.workspace), vec![clone.clone()]);
    let wrote = run(&executor, &tool("write", json!({"path":"index.html","content":"<h1>App</h1>\n","repo":"app"})), &context, &sink).await.unwrap();
    assert!(!wrote.is_error, "{:?}", wrote.content);
    // The runtime recorded the lease; the session now holds it.
    let holder = ToolContext { checkouts: vec![leased(app(), SESSION), clone.clone()], ..context.clone() };
    let snapshot = run(&executor, &tool("publication_snapshot", json!({"repo":"app"})), &holder, &sink).await.unwrap();
    assert!(!snapshot.is_error, "{:?}", snapshot.content);
    let digest = snapshot.content["snapshot"].as_str().unwrap().to_owned();
    // A stale approval publishes nothing.
    let stale = run(&executor, &tool("publish_repository", publish("app", &"0".repeat(64))), &holder, &sink).await.unwrap();
    assert!(stale.is_error && !fake.dir("app").join(".git").exists());
    let published = run(&executor, &tool("publish_repository", publish("app", &digest)), &holder, &sink).await.unwrap();
    assert!(!published.is_error, "{:?}", published.content);
    let publication = fake.state.lock().unwrap().publications.clone();
    assert_eq!(publication.len(), 1);
    assert_eq!(published.content, publication[0]);
    assert_eq!(publication[0]["repo_full_name"], "octo-owner/new-app");
    assert_eq!(*sink.published.lock().unwrap(), vec![(fake.workspace, "app".to_owned(), publication[0].clone())]);
    assert_eq!(sink.saved.lock().unwrap().clone().unwrap()["stage"], "succeeded");
    assert_eq!(sink.saved.lock().unwrap().clone().unwrap()["dir"], "app");
    // app is now a git repository on this session's branch with the new origin.
    assert_eq!(fake.git("app", &["remote", "get-url", "origin"]), "https://github.com/octo-owner/new-app.git");
    assert_eq!(fake.git("app", &["symbolic-ref", "--short", "HEAD"]), branch);
    assert_eq!(fake.git("app", &["log", "-1", "--format=%s"]), "Publish the app");
    assert_eq!(fake.git("app", &["status", "--porcelain"]), "");
    assert_eq!(fake.state.lock().unwrap().pushed, vec![("app".to_owned(), branch.clone())]);
    // The other checkout of the same workspace is untouched.
    assert_eq!(fake.branches("reclipr"), vec!["main"]);
    assert_eq!(fake.git("reclipr", &["rev-parse", "HEAD"]), reclipr_head);
    assert_eq!(fake.git("reclipr", &["status", "--porcelain"]), "");
    assert_eq!(fake.git("reclipr", &["remote", "get-url", "origin"]), "https://github.com/ethereumdegen/reclipr.git");
    // Replaying the succeeded journal records the same publication without a new one.
    let replay = run(&executor, &tool("publish_repository", publish("app", &digest)), &holder, &sink).await.unwrap();
    assert_eq!(replay.content, publication[0]);
    assert_eq!(fake.state.lock().unwrap().publications.len(), 1);
    assert_eq!(fake.requests_to("POST", "/publish").len(), 1);
}

#[test]
fn pull_request_requires_publish_names_its_checkout_and_never_takes_a_head() {
    let call = tool("pull_request", json!({"repo":"ethereumdegen/reclipr","title":"Add lessons","body":"More lessons","base":"main","draft":true}));
    assert_eq!(ToolExecutor::permission(&call).unwrap(), Permission::Publish);
    for bad in [
        json!({"title":"t"}), json!({"repo":"ethereumdegen/reclipr"}), json!({"repo":"ethereumdegen/reclipr","title":" "}),
        json!({"repo":"ethereumdegen/reclipr","title":"two\nlines"}), json!({"repo":"ethereumdegen/reclipr","title":"t","base":"-x"}),
        json!({"repo":"ethereumdegen/reclipr","title":"t","head":"main"}), json!({"repo":"../x","title":"t"}),
    ] {
        assert!(ToolExecutor::permission(&tool("pull_request", bad.clone())).is_err(), "{bad}");
    }
    // The approval binding names the resolved checkout and this session's branch.
    let branch = format!("starkbot/{SESSION}");
    let context = session(Some(Uuid::new_v4()), vec![checkout("ethereumdegen/reclipr", "reclipr", Some(branch.clone()))]);
    assert_eq!(approval_target(&call, &context), json!({"repo":"ethereumdegen/reclipr","dir":"reclipr","branch":branch}));
    assert_eq!(targeted_checkout(&call, &context).unwrap().dir, "reclipr");
    assert!(ToolExecutor::definitions().iter().any(|d| d.name == "pull_request" && d.parameters["required"] == json!(["repo","title"])));
}

#[tokio::test]
async fn pull_request_opens_only_this_sessions_pushed_branch_idempotently() {
    let fake = FakeBuildr::start().await;
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    let executor = executor(&fake);
    let sink = Sink::default();
    let branch = format!("starkbot/{SESSION}");
    let open = |base: Option<&str>| tool("pull_request", json!({"repo":"ethereumdegen/reclipr","title":"Add lessons","body":"Five new lessons","base":base}));
    let fresh = session(Some(fake.workspace), vec![leased(checkout("ethereumdegen/reclipr", "reclipr", None), SESSION)]);
    let early = run(&executor, &open(None), &fresh, &sink).await.unwrap_err();
    assert!(early.to_string().contains("commit and git push first"), "{early}");

    std::fs::write(fake.dir("reclipr").join("LESSONS.md"), "lesson 1\n").unwrap();
    run(&executor, &tool("git", json!({"op":"commit","message":"Add lessons"})), &fresh, &sink).await.unwrap();
    let bound = session(Some(fake.workspace), vec![leased(checkout("ethereumdegen/reclipr", "reclipr", Some(branch.clone())), SESSION)]);
    let unpushed = run(&executor, &open(None), &bound, &sink).await.unwrap_err();
    assert!(unpushed.to_string().contains("never pushed: commit and git push first"), "{unpushed}");
    run(&executor, &tool("git", json!({"op":"push"})), &bound, &sink).await.unwrap();
    std::fs::write(fake.dir("reclipr").join("LESSONS.md"), "lesson 1\nlesson 2\n").unwrap();
    run(&executor, &tool("git", json!({"op":"commit","message":"One more"})), &bound, &sink).await.unwrap();
    let behind = run(&executor, &open(None), &bound, &sink).await.unwrap_err();
    assert!(behind.to_string().contains("1 commit(s)") && behind.to_string().contains("git push first"), "{behind}");
    assert!(fake.requests_to("POST", "/pull-request").is_empty(), "refusals never reach Buildr's pull-request route");
    run(&executor, &tool("git", json!({"op":"push"})), &bound, &sink).await.unwrap();

    let opened = run(&executor, &open(None), &bound, &sink).await.unwrap();
    assert!(!opened.is_error, "{:?}", opened.content);
    assert_eq!(opened.content["html_url"], "https://github.com/ethereumdegen/reclipr/pull/1");
    assert_eq!(opened.content["created"], true);
    assert_eq!(opened.content["head"], branch);
    assert_eq!(sink.saved.lock().unwrap().as_ref().unwrap()["phase"], "completed");
    let sent = fake.requests_to("POST", "/pull-request");
    assert_eq!(sent, vec![json!({"title":"Add lessons","body":"Five new lessons","head":branch,"base":null,"draft":false,"repo":"reclipr"})]);
    assert_eq!(fake.state.lock().unwrap().pull_requests[0]["base"], "main", "base defaults to the repository's default branch");
    // A deliberate retry returns the open pull request instead of a duplicate.
    let again = run(&executor, &open(None), &bound, &sink).await.unwrap();
    assert_eq!(again.content["created"], false);
    assert_eq!(again.content["html_url"], opened.content["html_url"]);
    assert_eq!(fake.state.lock().unwrap().pull_requests.len(), 1);
    let develop = run(&executor, &open(Some("develop")), &bound, &sink).await.unwrap();
    assert_eq!(develop.content["base"], "develop");
    assert_eq!(fake.state.lock().unwrap().pull_requests[1]["base"], "develop");

    // GitHub's refusal (Buildr 502) is a definite error result carrying its reason.
    fake.state.lock().unwrap().pull_request_refusal = Some("Validation Failed: No commits between main and starkbot/x".into());
    let refused = run(&executor, &open(Some("release")), &bound, &sink).await.unwrap();
    assert!(refused.is_error);
    assert!(refused.content["error"].as_str().unwrap().contains("No commits between main"), "{:?}", refused.content);
    assert_eq!(refused.content["status"], 502);
}

#[tokio::test]
async fn lease_targets_and_change_fingerprints_identify_orphaned_trees() {
    let fresh = session(Some(Uuid::new_v4()), vec![checkout("ethereumdegen/reclipr", "reclipr", None)]);
    let target = |name: &str, arguments: Value| ToolExecutor::lease_target(&tool(name, arguments), &fresh).map(|c| c.dir.clone());
    for (name, arguments) in [("write", json!({"repo":"reclipr","path":"a","content":"b"})), ("bash", json!({"repo":"reclipr","cmd":"ls"})), ("git", json!({"repo":"reclipr","op":"commit","message":"m"}))] {
        assert_eq!(target(name, arguments), Some("reclipr".into()), "{name}");
    }
    for (name, arguments) in [("read", json!({"repo":"reclipr","path":"a"})), ("git", json!({"repo":"reclipr","op":"log"})), ("git", json!({"repo":"reclipr","op":"push"})), ("pull_request", json!({"repo":"reclipr","title":"t"}))] {
        assert_eq!(target(name, arguments), None, "{name}");
    }

    let fake = FakeBuildr::start().await;
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    let executor = executor(&fake);
    let reclipr = checkout("ethereumdegen/reclipr", "reclipr", None);
    let clean = executor.checkout_changes(fake.workspace, &reclipr).await.unwrap();
    assert_eq!((clean["clean"].clone(), clean["files"].clone()), (json!(true), json!([])));
    std::fs::write(fake.dir("reclipr").join("README.md"), "edited\n").unwrap();
    std::fs::write(fake.dir("reclipr").join("new.txt"), "one\n").unwrap();
    let dirty = executor.checkout_changes(fake.workspace, &reclipr).await.unwrap();
    assert_eq!(dirty["clean"], false);
    assert_eq!(dirty["files"], json!([{"status":"M","path":"README.md"},{"status":"??","path":"new.txt"}]));
    assert_ne!(dirty["fingerprint"], clean["fingerprint"]);
    assert_eq!(executor.checkout_changes(fake.workspace, &reclipr).await.unwrap()["fingerprint"], dirty["fingerprint"], "stable while unchanged");
    // Untracked contents count, not just their names.
    std::fs::write(fake.dir("reclipr").join("new.txt"), "two\n").unwrap();
    assert_ne!(executor.checkout_changes(fake.workspace, &reclipr).await.unwrap()["fingerprint"], dirty["fingerprint"]);
    assert!(fake.requests_to("POST", "/git").is_empty(), "inspection is read-only");
}
