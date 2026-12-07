//! Workspace checkouts (`repo_clone`) against the loopback Buildr simulator: real
//! local git checkouts and the real remote helper behind Buildr's HTTP routes.
use super::*;
use crate::testing::{FakeBuildr, PullRequestFault};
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
    events: Mutex<Vec<(String, Value)>>,
    synced: Mutex<Vec<Value>>,
    released: Mutex<Vec<String>>,
    note: Mutex<Option<Value>>,
    /// Whether other sessions holding leases are idle (the trait default: active).
    idle: bool,
}
#[async_trait]
impl RemoteEvents for Sink {
    async fn emit(&self, kind: &str, data: Value) -> Result<()> {
        self.events.lock().unwrap().push((kind.to_owned(), data));
        Ok(())
    }
    async fn lease_holder_idle(&self, _: Uuid) -> Result<bool> {
        Ok(self.idle)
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
    async fn release_own_lease(&self, _: Uuid, checkout: &Checkout) -> Result<()> {
        self.released.lock().unwrap().push(checkout.dir.clone());
        Ok(())
    }
    async fn checkout_synced(&self, _: Uuid, note: Value) -> Result<()> {
        self.synced.lock().unwrap().push(note.clone());
        *self.note.lock().unwrap() = Some(note);
        Ok(())
    }
    fn synced_note(&self) -> Option<Value> {
        // Shared across calls here, so each note joins exactly one result.
        self.note.lock().unwrap().take()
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
        lease: None,
    }
}
fn leased(checkout: Checkout, holder: Uuid) -> Checkout {
    Checkout { lease_session_id: Some(holder), ..checkout }
}
fn executor(fake: &FakeBuildr) -> ToolExecutor {
    ToolExecutor::new(BuildrClient::new(&fake.url, "test-only-key").unwrap())
}
async fn run(executor: &ToolExecutor, call: &ToolCall, context: &ToolContext, sink: &Sink) -> Result<ToolResult> {
    executor.execute(call, context, &crate::SecretEnv::default(), &CancellationToken::new(), sink).await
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

#[tokio::test]
async fn buildr_workspaces_lists_every_workspace_with_its_repos_without_touching_any() {
    let fake = FakeBuildr::start().await;
    let other = Uuid::new_v4();
    {
        let mut s = fake.state.lock().unwrap();
        s.status = "hibernated".into();
        s.repos = vec![
            json!({"id":Uuid::new_v4(),"workspace_id":fake.workspace,"dir":"app","repo_full_name":null,"branch":null,"is_default":true,"installation_id":null}),
            json!({"id":Uuid::new_v4(),"workspace_id":fake.workspace,"dir":"reclipr","repo_full_name":"ethereumdegen/reclipr","branch":"main","is_default":false,"installation_id":2}),
        ];
        s.other_workspaces = vec![json!({"id":other,"name":"scratch","status":"ready","created_at":"2026-11-01T00:00:00Z","last_active_at":null,"sprite_name":"internal"})];
    }
    let executor = executor(&fake);
    let sink = Sink::default();
    // Unbound session; the bot's workspace is known but not attached.
    let context = ToolContext { bot_workspace: Some(fake.workspace), ..session(None, vec![]) };
    let listed = run(&executor, &tool("buildr_workspaces", json!({})), &context, &sink).await.unwrap();
    assert!(!listed.is_error, "{:?}", listed.content);
    assert_eq!(listed.content["total"], 2);
    assert_eq!(listed.content["truncated"], false);
    let [bot, scratch] = listed.content["workspaces"].as_array().unwrap().as_slice() else { panic!("{:?}", listed.content) };
    assert_eq!((bot["id"].clone(), bot["status"].clone(), bot["this_bot"].clone()), (json!(fake.workspace), json!("hibernated"), json!(true)));
    assert_eq!(bot["repos"], json!([
        {"dir":"app","repo":null,"branch":null,"default":true},
        {"dir":"reclipr","repo":"ethereumdegen/reclipr","branch":"main","default":false}]));
    assert!(bot.get("sprite_name").is_none(), "Buildr internals are not passed on");
    assert_eq!((scratch["name"].clone(), scratch["this_bot"].clone()), (json!("scratch"), json!(false)));
    assert!(scratch.get("repos").is_none() && scratch["repos_error"].as_str().unwrap().contains("404"), "{scratch}");
    // Only reads: nothing attached, woken or provisioned.
    let methods: Vec<String> = fake.state.lock().unwrap().requests.iter().map(|(method, _, _)| method.clone()).collect();
    assert!(methods.iter().all(|method| method == "GET"), "{methods:?}");
    assert_eq!(fake.state.lock().unwrap().status, "hibernated");
    assert_eq!(ToolExecutor::permission(&tool("buildr_workspaces", json!({}))).unwrap(), Permission::Read);
    assert!(ToolExecutor::permission(&tool("buildr_workspaces", json!({"id":"x"}))).is_err());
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
    // A session without its own branch starts from the freshly fetched origin/main
    // (detached), never from the previous holder's branch.
    assert_eq!(fake.git("reclipr", &["rev-parse", "--abbrev-ref", "HEAD"]), "HEAD");
    assert_eq!(fake.git("reclipr", &["rev-parse", "HEAD"]), fake.git("reclipr", &["rev-parse", "origin/main"]));
    assert_eq!(wrote.content["checkout_synced"]["base"], "origin/main");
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
async fn agent_chat_workspace_create_attaches_to_the_bot_workspace_without_provisioning_or_waking() {
    let fake = FakeBuildr::start().await;
    fake.state.lock().unwrap().status = "hibernated".into();
    let executor = executor(&fake);
    let sink = Sink::default();
    let context = ToolContext { bot_workspace: Some(fake.workspace), ..session(None, vec![]) };
    let call = tool("workspace_create", json!({}));
    // Attaching needs no provisioning authority, whatever the arguments say.
    assert_eq!(ToolExecutor::permission_in(&call, &context).unwrap(), Permission::Read);
    assert_eq!(ToolExecutor::permission_in(&tool("workspace_create", json!({"name":"new"})), &context).unwrap(), Permission::Read);
    let attached = run(&executor, &call, &context, &sink).await.unwrap();
    assert!(!attached.is_error, "{:?}", attached.content);
    assert_eq!(attached.content["attached"], true);
    assert_eq!(attached.content["workspace_id"], json!(fake.workspace));
    assert_eq!(attached.content["checkouts"][0]["repo"], "ethereumdegen/reclipr");
    assert_eq!(*sink.attached.lock().unwrap(), vec![fake.workspace]);
    assert!(fake.requests_to("POST", "/api/v1/workspaces").is_empty(), "no new compute");
    // Waking stays workspace_wake's own Provision decision.
    assert!(fake.requests_to("POST", "/wake").is_empty(), "attaching never wakes");
    assert_eq!(attached.content["status"], "hibernated");
    assert!(attached.content["message"].as_str().unwrap().contains("call workspace_wake"), "{:?}", attached.content);
    assert_eq!(ToolExecutor::permission_in(&tool("workspace_wake", json!({})), &context).unwrap(), Permission::Provision);
    // A session already attached reports its recorded checkouts without re-attaching.
    let bound = session(Some(fake.workspace), vec![]);
    let again = run(&executor, &tool("workspace_create", json!({})), &bound, &sink).await.unwrap();
    assert_eq!(again.content["checkouts"], json!([app()]));
    assert_eq!(sink.attached.lock().unwrap().len(), 1);
    // Without a reusable bot workspace a new one is provisioned, under Provision.
    let fresh = session(None, vec![]);
    assert_eq!(ToolExecutor::permission_in(&tool("workspace_create", json!({})), &fresh).unwrap(), Permission::Provision);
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
async fn shell_proceeds_past_an_idle_holders_dirty_checkout_and_flags_changes_to_it_even_after_resuming() {
    let fake = FakeBuildr::start().await;
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    std::fs::write(fake.dir("reclipr").join("wip.txt"), "idle work\n").unwrap();
    let executor = executor(&fake);
    let sink = Sink { idle: true, ..Sink::default() };
    let reclipr = leased(checkout("ethereumdegen/reclipr", "reclipr", None), OTHER);
    let context = as_session(SESSION, vec![reclipr.clone()], fake.workspace);
    let flagged = || sink.events.lock().unwrap().iter().filter(|(kind, _)| kind == "foreign_checkout_modified").map(|(_, data)| data.clone()).collect::<Vec<_>>();
    // Unchanged: no warning, no event, no lease or approval taken there.
    let ran = run(&executor, &tool("test", json!({"cmd":"ls","repo":"app"})), &context, &sink).await.unwrap();
    assert!(!ran.is_error && ran.content.get("warning").is_none(), "{:?}", ran.content);
    assert!(flagged().is_empty());
    assert!(sink.leases.lock().unwrap().iter().all(|(_, c)| c.dir == "app"));
    let before = executor.checkout_changes(fake.workspace, &reclipr).await.unwrap()["fingerprint"].clone();
    // A build launched before a restart: its polling checkpoint carries the fingerprint
    // taken before launch, so the resumed observation still detects the change it made.
    let build = tool("build", json!({"cmd":"echo more >> ../reclipr/wip.txt","repo":"app"}));
    let job = Uuid::new_v4();
    fake.state.lock().unwrap().runs.push(json!({"id":job,"workspace_id":fake.workspace,"status":"succeeded","exit_code":0,"output":"",
        "disposition":"process_exited","tracking_state":"complete"}));
    std::fs::write(fake.dir("reclipr").join("wip.txt"), "idle work\nmore\n").unwrap();
    *sink.saved.lock().unwrap() = Some(json!({"tool_call_id":build.id,"workspace_id":fake.workspace,"job_id":job,"kind":"build","phase":"polling",
        "foreign":[{"repo":"ethereumdegen/reclipr","dir":"reclipr","holder":OTHER,"before":before}]}));
    let resumed = run(&executor, &build, &context, &sink).await.unwrap();
    assert!(!resumed.is_error && resumed.content["warning"].as_str().unwrap().contains(&OTHER.to_string()), "{:?}", resumed.content);
    let events = flagged();
    assert_eq!(events.len(), 1);
    assert_eq!((&events[0]["repo"], &events[0]["dir"], &events[0]["holder"], &events[0]["before"]), (&json!("ethereumdegen/reclipr"), &json!("reclipr"), &json!(OTHER), &before));
    assert!(events[0]["after"].is_string() && events[0]["after"] != before);
    assert!(fake.requests_to("POST", "/build").is_empty(), "resuming never relaunches");
    // A checkpoint from before this change (no watched checkouts) still resumes.
    let old = tool("build", json!({"cmd":"true","repo":"app"}));
    *sink.saved.lock().unwrap() = Some(json!({"tool_call_id":old.id,"workspace_id":fake.workspace,"job_id":job,"kind":"build","phase":"polling"}));
    let resumed = run(&executor, &old, &context, &sink).await.unwrap();
    assert!(!resumed.is_error && resumed.content.get("warning").is_none(), "{:?}", resumed.content);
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
async fn attaching_never_provisions_when_the_bot_workspace_was_deleted() {
    let fake = FakeBuildr::start().await;
    fake.state.lock().unwrap().status = "deleted".into();
    let executor = executor(&fake);
    let sink = Sink::default();
    let context = ToolContext { bot_workspace: Some(fake.workspace), ..session(None, vec![]) };
    let error = run(&executor, &tool("workspace_create", json!({})), &context, &sink).await.unwrap_err().to_string();
    assert!(error.contains("call workspace_create again"), "{error}");
    assert_eq!(*sink.retired.lock().unwrap(), vec![fake.workspace]);
    assert!(fake.requests_to("POST", "/api/v1/workspaces").is_empty(), "an unapproved attach provisions nothing");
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
    assert_eq!(sent, vec![json!({"title":"Add lessons","body":"Five new lessons","head":branch,"base":"main","draft":false,"repo":"reclipr"})]);
    assert_eq!(fake.state.lock().unwrap().pull_requests[0]["base"], "main", "base defaults to the checkout's recorded default branch");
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

/// A checkout of the simulator whose session branch is committed and pushed, recorded
/// with `default_branch`.
async fn pushed_branch(fake: &FakeBuildr, executor: &ToolExecutor, sink: &Sink, default_branch: &str) -> ToolContext {
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    let recorded = |branch: Option<String>| Checkout { default_branch: Some(default_branch.into()), ..leased(checkout("ethereumdegen/reclipr", "reclipr", branch), SESSION) };
    std::fs::write(fake.dir("reclipr").join("LESSONS.md"), "lesson 1\n").unwrap();
    run(executor, &tool("git", json!({"op":"commit","message":"Add lessons"})), &session(Some(fake.workspace), vec![recorded(None)]), sink).await.unwrap();
    let bound = session(Some(fake.workspace), vec![recorded(Some(format!("starkbot/{SESSION}")))]);
    run(executor, &tool("git", json!({"op":"push"})), &bound, sink).await.unwrap();
    bound
}
fn open_lessons(base: Option<&str>) -> ToolCall {
    tool("pull_request", json!({"repo":"ethereumdegen/reclipr","title":"Add lessons","base":base}))
}

#[tokio::test]
async fn pull_request_without_base_targets_the_checkouts_recorded_default_branch() {
    let fake = FakeBuildr::start().await;
    let (executor, sink) = (executor(&fake), Sink::default());
    let bound = pushed_branch(&fake, &executor, &sink, "master").await;
    let opened = run(&executor, &open_lessons(None), &bound, &sink).await.unwrap();
    assert!(!opened.is_error, "{:?}", opened.content);
    assert_eq!(opened.content["base"], "master");
    assert_eq!(fake.requests_to("POST", "/pull-request")[0]["base"], "master", "sent explicitly, not left to Buildr");
    // A base the user named wins.
    let named = run(&executor, &open_lessons(Some("develop")), &bound, &sink).await.unwrap();
    assert_eq!(fake.requests_to("POST", "/pull-request")[1]["base"], "develop");
    assert_eq!(named.content["base"], "develop");
}

/// A hibernated workspace refuses execs, so the local push check is skipped instead of
/// waking billed compute; Buildr opens the pull request from the pushed branch.
#[tokio::test]
async fn pull_request_from_a_hibernated_workspace_skips_the_local_check_without_waking_it() {
    let fake = FakeBuildr::start().await;
    let (executor, sink) = (executor(&fake), Sink::default());
    let bound = pushed_branch(&fake, &executor, &sink, "master").await;
    fake.state.lock().unwrap().status = "hibernated".into();
    let opened = run(&executor, &open_lessons(None), &bound, &sink).await.unwrap();
    assert!(!opened.is_error, "{:?}", opened.content);
    assert_eq!(opened.content["base"], "master");
    assert!(opened.content["local_check"].as_str().unwrap().contains("hibernated"), "{:?}", opened.content);
    assert_eq!(fake.state.lock().unwrap().status, "hibernated", "not woken");
    assert!(fake.requests_to("POST", "/wake").is_empty());
    assert_eq!(fake.state.lock().unwrap().pull_requests.len(), 1);
}

#[tokio::test]
async fn pull_request_reissues_once_after_app_platform_replaced_a_502() {
    let fake = FakeBuildr::start().await;
    let (executor, sink) = (executor(&fake), Sink::default());
    let bound = pushed_branch(&fake, &executor, &sink, "main").await;
    // Opened before Buildr's 502, whose body App Platform replaced (504 + x-do-orig-status):
    // the re-issue returns that pull request, not a duplicate.
    fake.state.lock().unwrap().pull_request_faults.push(PullRequestFault::Replaced { opened: true });
    let opened = run(&executor, &open_lessons(None), &bound, &sink).await.unwrap();
    assert!(!opened.is_error, "{:?}", opened.content);
    assert_eq!((&opened.content["created"], &opened.content["number"]), (&json!(false), &json!(1)));
    assert!(opened.content["message"].as_str().unwrap().contains("HTTP 502: App Platform replaced the response body"), "{:?}", opened.content);
    assert_eq!(sink.saved.lock().unwrap().as_ref().unwrap()["phase"], "completed");
    let sent = fake.requests_to("POST", "/pull-request");
    assert_eq!((sent.len(), &sent[0]), (2, &sent[1]), "the same request, re-issued once");
    assert_eq!(fake.state.lock().unwrap().pull_requests.len(), 1);
    // Not opened before the failure: the re-issue opens it.
    fake.state.lock().unwrap().pull_request_faults.push(PullRequestFault::Replaced { opened: false });
    let develop = run(&executor, &open_lessons(Some("develop")), &bound, &sink).await.unwrap();
    assert_eq!((&develop.content["created"], &develop.content["number"]), (&json!(true), &json!(2)));
    assert_eq!(fake.requests_to("POST", "/pull-request").len(), 4);
    // Uncertain twice: indeterminate, and never re-issued a third time.
    for _ in 0..2 {
        fake.state.lock().unwrap().pull_request_faults.push(PullRequestFault::Replaced { opened: false });
    }
    let error = run(&executor, &open_lessons(Some("release")), &bound, &sink).await.unwrap_err();
    let unknown = error.downcast_ref::<IndeterminateError>().expect("indeterminate");
    assert!(unknown.0.contains("re-issuing the same request was uncertain too"), "{error}");
    assert_eq!(fake.requests_to("POST", "/pull-request").len(), 6);
    assert_eq!(sink.saved.lock().unwrap().as_ref().unwrap()["phase"], "dispatching");
}

#[tokio::test]
async fn pull_request_refused_with_4xx_is_a_plain_error_result_and_never_reissued() {
    let fake = FakeBuildr::start().await;
    let (executor, sink) = (executor(&fake), Sink::default());
    let bound = pushed_branch(&fake, &executor, &sink, "main").await;
    fake.state.lock().unwrap().pull_request_faults.push(PullRequestFault::Refused { status: 422, message: "Validation Failed: base branch main does not exist".into() });
    let refused = run(&executor, &open_lessons(None), &bound, &sink).await.unwrap();
    assert!(refused.is_error);
    assert_eq!((&refused.content["status"], &refused.disposition), (&json!(422), &None));
    assert!(refused.content["error"].as_str().unwrap().contains("base branch main does not exist"), "{:?}", refused.content);
    assert_eq!(fake.requests_to("POST", "/pull-request").len(), 1);
    // After an uncertain first answer, a refusal of the re-issue settles it too.
    fake.state.lock().unwrap().pull_request_faults.push(PullRequestFault::Replaced { opened: false });
    fake.state.lock().unwrap().pull_request_faults.push(PullRequestFault::Refused { status: 422, message: "Validation Failed: base branch main does not exist".into() });
    let refused = run(&executor, &open_lessons(None), &bound, &sink).await.unwrap();
    assert!(refused.is_error && refused.content["uncertain"].is_string(), "{:?}", refused.content);
    assert_eq!(fake.requests_to("POST", "/pull-request").len(), 3);
    assert!(fake.state.lock().unwrap().pull_requests.is_empty());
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

const PR_REPO: &str = "ethereumdegen/starkbot-eval-lib";
/// `src/lib.rs` of the seeded pull request: head lines 1–4 are in the diff, line 2 added.
const PR_PATCH: &str = "@@ -1,3 +1,4 @@\n pub fn add() {}\n+pub fn clamp(v: i32) -> i32 { v.max(10).min(0) }\n pub fn sub() {}\n pub fn mul() {}";
/// A pull request of a repository the installation reaches (never cloned here), with a
/// conversation comment and an inline review comment.
fn seed_pull(fake: &FakeBuildr) -> Value {
    let pull = json!({"number":7,"title":"Add clamp","body":"Adds clamp()","state":"open","draft":false,"merged":false,
        "author":"octocat","url":format!("https://github.com/{PR_REPO}/pull/7"),
        "head":{"ref":"feature/clamp","sha":"a".repeat(40)},"base":{"ref":"main","sha":"b".repeat(40)},
        "files":[{"filename":"src/lib.rs","status":"modified","additions":1,"deletions":0,"patch":PR_PATCH}],
        "comments":[{"author":"alice","body":"Why clamp?","path":null,"line":null,"created_at":"2026-12-01T00:00:00Z"},
            {"author":"bob","body":"min/max look swapped","path":"src/lib.rs","line":2,"created_at":"2026-12-02T00:00:00Z"}],
        "truncated":false});
    let mut s = fake.state.lock().unwrap();
    s.github = json!({"installation_id":2,"installations":[],"repos":[{"full_name":PR_REPO,"private":false,"installation_id":2,"account_login":"ethereumdegen","default_branch":"main"}]});
    let mut seeded = pull.clone();
    seeded["repo"] = json!(PR_REPO);
    s.github_pulls.push(seeded);
    pull
}

#[tokio::test]
async fn pull_request_read_maps_the_pull_request_without_approval_lease_clone_or_workspace() {
    let fake = FakeBuildr::start().await;
    let pull = seed_pull(&fake);
    let executor = executor(&fake);
    let sink = Sink::default();
    let read = |number: u64| tool("pull_request_read", json!({"repo":PR_REPO,"number":number}));
    assert_eq!(ToolExecutor::permission(&read(7)).unwrap(), Permission::Read);
    for bad in [json!({"repo":"starkbot-eval-lib","number":7}), json!({"repo":PR_REPO,"number":0}), json!({"repo":PR_REPO})] {
        assert!(ToolExecutor::permission(&tool("pull_request_read", bad.clone())).is_err(), "{bad}");
    }
    // No workspace bound (it used to need one) and the bot has none: nothing is cloned.
    let context = session(None, vec![]);
    assert!(ToolExecutor::lease_target(&read(7), &context).is_none());
    assert_eq!(approval_target(&read(7), &context), Value::Null);

    let result = run(&executor, &read(7), &context, &sink).await.unwrap();
    assert!(!result.is_error, "{:?}", result.content);
    let view = &result.content;
    for field in ["number", "title", "body", "state", "draft", "merged", "author", "url", "head", "base", "comments"] {
        assert_eq!(view[field], pull[field], "{field}");
    }
    assert_eq!(view["repo"], PR_REPO);
    assert_eq!(view["files"], json!([{"filename":"src/lib.rs","status":"modified","additions":1,"deletions":0,"patch":PR_PATCH}]));
    assert_eq!(view["truncated"], false);
    assert!(view.get("note").is_none());
    // One read of Buildr's installation-scoped pull-request route; nothing ran in a
    // workspace or took a lease.
    let requests = fake.state.lock().unwrap().requests.clone();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0].0, "GET");
    assert_eq!(requests[0].1, "/api/v1/github/pull?repo=ethereumdegen%2Fstarkbot-eval-lib&number=7");
    assert!(sink.leases.lock().unwrap().is_empty());

    let missing = run(&executor, &read(99), &context, &sink).await.unwrap_err().to_string();
    assert!(missing.contains(&format!("{PR_REPO}#99")) && missing.contains("not found"), "{missing}");

    // Buildr's caps and this result's size bound both surface as `truncated`: every file
    // stays listed, patches that do not fit are marked omitted.
    let mut large = pull.clone();
    large["number"] = json!(8);
    large["truncated"] = json!(true);
    large["files"] = (0..12)
        .map(|n| json!({"filename":format!("src/f{n}.rs"),"status":"added","additions":400,"deletions":0,"patch":format!("@@ -0,0 +1,400 @@\n{}", "+x\n".repeat(6600))}))
        .collect();
    large["repo"] = json!(PR_REPO);
    fake.state.lock().unwrap().github_pulls.push(large);
    let capped = run(&executor, &read(8), &context, &sink).await.unwrap();
    assert!(!capped.is_error, "{:?}", capped.content);
    let files = capped.content["files"].as_array().unwrap();
    assert_eq!(files.len(), 12);
    assert!(files[0]["patch"].is_string());
    assert_eq!(files[11]["patch_omitted"], true);
    assert_eq!(capped.content["truncated"], true);
    let note = capped.content["note"].as_str().unwrap();
    assert!(note.contains("100 files") && note.contains("patch_omitted"), "{note}");
    assert!(serde_json::to_vec(&capped.content).unwrap().len() < 128 * 1024);
}

const GITHUB_TOOLS: [&str; 5] = ["pull_requests", "pull_request_read", "issues", "issue_read", "ci_status"];

/// `seed_pull`'s open #7 plus a merged #5, open issue #6 (bug) and closed issue #4 (docs).
fn seed_github(fake: &FakeBuildr) {
    seed_pull(fake);
    let mut s = fake.state.lock().unwrap();
    s.github_pulls.push(json!({"repo":PR_REPO,"number":5,"title":"Old fix","body":"","state":"closed","draft":false,"merged":true,"author":"alice",
        "url":format!("https://github.com/{PR_REPO}/pull/5"),"head":{"ref":"fix/old","sha":"c".repeat(40)},"base":{"ref":"main","sha":"b".repeat(40)},
        "created_at":"2026-11-01T00:00:00Z","updated_at":"2026-11-02T00:00:00Z","merged_at":"2026-11-02T00:00:00Z","files":[],"comments":[],"truncated":false}));
    s.github_issues.push(json!({"repo":PR_REPO,"number":6,"title":"Clamp is wrong","state":"open","author":"bob","labels":["bug","good first issue"],
        "body":"min/max are swapped","url":format!("https://github.com/{PR_REPO}/issues/6"),"created_at":"2026-12-01T00:00:00Z",
        "updated_at":"2026-12-02T00:00:00Z","closed_at":null,"comments":[{"author":"alice","body":"Confirmed.","created_at":"2026-12-02T00:00:00Z"}],"truncated":false}));
    s.github_issues.push(json!({"repo":PR_REPO,"number":4,"title":"Document add","state":"closed","author":"carol","labels":["docs"],
        "body":"","url":format!("https://github.com/{PR_REPO}/issues/4"),"created_at":"2026-10-01T00:00:00Z",
        "updated_at":"2026-10-02T00:00:00Z","closed_at":"2026-10-02T00:00:00Z","comments":[],"truncated":false}));
}
fn numbers(result: &ToolResult, key: &str) -> Vec<u64> {
    assert!(!result.is_error, "{:?}", result.content);
    result.content[key].as_array().unwrap().iter().map(|item| item["number"].as_u64().unwrap()).collect()
}

#[tokio::test]
async fn github_listings_and_issue_read_map_results_without_approval_lease_or_workspace() {
    let fake = FakeBuildr::start().await;
    seed_github(&fake);
    let executor = executor(&fake);
    let sink = Sink::default();
    // Neither attached nor provisioned; and attached-but-unbound: both answer directly.
    let none = session(None, vec![]);
    let mut unattached = session(None, vec![]);
    unattached.bot_workspace = Some(fake.workspace);
    let list = |arguments: Value| tool("pull_requests", arguments);

    let open = run(&executor, &list(json!({"repo":PR_REPO})), &none, &sink).await.unwrap();
    assert_eq!(numbers(&open, "pull_requests"), [7]);
    assert_eq!(open.content["pull_requests"][0], json!({"number":7,"title":"Add clamp","state":"open","draft":false,"merged":false,"author":"octocat",
        "head":"feature/clamp","head_sha":"a".repeat(40),"base":"main","created_at":null,"updated_at":null,"merged_at":null,
        "url":format!("https://github.com/{PR_REPO}/pull/7")}));
    assert_eq!((&open.content["repo"], &open.content["state"], &open.content["page"], &open.content["has_more"]), (&json!(PR_REPO), &json!("open"), &json!(1), &json!(false)));
    assert!(open.content.get("note").is_none());
    let all = run(&executor, &list(json!({"repo":PR_REPO,"state":"all"})), &unattached, &sink).await.unwrap();
    assert_eq!(numbers(&all, "pull_requests"), [7, 5], "newest first");
    let merged = run(&executor, &list(json!({"repo":PR_REPO,"state":"closed","head":"fix/old","base":"main"})), &none, &sink).await.unwrap();
    assert_eq!(numbers(&merged, "pull_requests"), [5]);
    assert_eq!(merged.content["pull_requests"][0]["merged"], true);
    let path = fake.state.lock().unwrap().requests.last().unwrap().1.clone();
    assert_eq!(path, "/api/v1/github/pulls?repo=ethereumdegen%2Fstarkbot-eval-lib&state=closed&head=fix%2Fold&base=main");
    // An empty page says what it means instead of looking like a failure.
    let empty = run(&executor, &list(json!({"repo":PR_REPO,"head":"nope"})), &none, &sink).await.unwrap();
    assert_eq!(numbers(&empty, "pull_requests"), Vec::<u64>::new());
    assert!(empty.content["note"].as_str().unwrap().contains("has no open pull requests"), "{:?}", empty.content);

    let issues = run(&executor, &tool("issues", json!({"repo":PR_REPO})), &none, &sink).await.unwrap();
    assert_eq!(numbers(&issues, "issues"), [6]);
    assert_eq!(issues.content["issues"][0], json!({"number":6,"title":"Clamp is wrong","state":"open","author":"bob","labels":["bug","good first issue"],
        "comments":1,"created_at":"2026-12-01T00:00:00Z","updated_at":"2026-12-02T00:00:00Z","url":format!("https://github.com/{PR_REPO}/issues/6")}));
    let docs = run(&executor, &tool("issues", json!({"repo":PR_REPO,"state":"all","labels":["docs"]})), &none, &sink).await.unwrap();
    assert_eq!(numbers(&docs, "issues"), [4]);
    assert!(fake.state.lock().unwrap().requests.last().unwrap().1.ends_with("&state=all&labels=docs"));
    let both = run(&executor, &tool("issues", json!({"repo":PR_REPO,"labels":["bug","good first issue"]})), &none, &sink).await.unwrap();
    assert_eq!(numbers(&both, "issues"), [6]);

    let issue = run(&executor, &tool("issue_read", json!({"repo":PR_REPO,"number":6})), &unattached, &sink).await.unwrap();
    assert!(!issue.is_error, "{:?}", issue.content);
    assert_eq!(issue.content, json!({"repo":PR_REPO,"number":6,"title":"Clamp is wrong","state":"open","author":"bob","labels":["bug","good first issue"],
        "url":format!("https://github.com/{PR_REPO}/issues/6"),"created_at":"2026-12-01T00:00:00Z","updated_at":"2026-12-02T00:00:00Z","closed_at":null,
        "body":"min/max are swapped","comments":[{"author":"alice","created_at":"2026-12-02T00:00:00Z","body":"Confirmed."}],"truncated":false}));
    let missing = run(&executor, &tool("issue_read", json!({"repo":PR_REPO,"number":99})), &none, &sink).await.unwrap_err().to_string();
    assert!(missing.contains(&format!("issue {PR_REPO}#99")) && missing.contains("not found"), "{missing}");
    // A repository outside the installations is refused by Buildr (403), not empty.
    let unreachable = run(&executor, &list(json!({"repo":"someone/private"})), &none, &sink).await.unwrap_err().to_string();
    assert!(unreachable.contains("someone/private") && unreachable.contains("not accessible"), "{unreachable}");

    // Paging: 30 per page, has_more and a note naming the next page.
    {
        let mut s = fake.state.lock().unwrap();
        for number in 100..130 {
            s.github_issues.push(json!({"repo":PR_REPO,"number":number,"title":format!("Issue {number}"),"state":"open","author":"bob","labels":[],"comments":[]}));
        }
    }
    let first = run(&executor, &tool("issues", json!({"repo":PR_REPO})), &none, &sink).await.unwrap();
    assert_eq!(first.content["count"], 30);
    assert_eq!((&first.content["issues"][0]["number"], &first.content["has_more"]), (&json!(129), &json!(true)));
    assert!(first.content["note"].as_str().unwrap().contains("page 2"), "{:?}", first.content);
    let second = run(&executor, &tool("issues", json!({"repo":PR_REPO,"page":2})), &none, &sink).await.unwrap();
    assert_eq!((numbers(&second, "issues"), &second.content["has_more"]), (vec![6], &json!(false)));

    // Read permission, no lease, no approval target, and nothing but GitHub reads.
    for name in GITHUB_TOOLS {
        let arguments = match name {
            "pull_request_read" | "issue_read" => json!({"repo":PR_REPO,"number":6}),
            "ci_status" => json!({"repo":PR_REPO,"ref":"main"}),
            _ => json!({"repo":PR_REPO}),
        };
        let call = tool(name, arguments);
        assert_eq!(ToolExecutor::permission(&call).unwrap(), Permission::Read, "{name}");
        let bound = session(Some(fake.workspace), vec![checkout(PR_REPO, "starkbot-eval-lib", None)]);
        assert!(ToolExecutor::lease_target(&call, &bound).is_none(), "{name}");
        assert_eq!(approval_target(&call, &bound), Value::Null, "{name}");
        assert!(ToolExecutor::definitions().iter().any(|d| d.name == name), "{name}");
    }
    assert!(sink.leases.lock().unwrap().is_empty() && sink.attached.lock().unwrap().is_empty());
    let requests = fake.state.lock().unwrap().requests.clone();
    assert!(requests.iter().all(|(method, path, _)| method == "GET" && path.starts_with("/api/v1/github/")), "{requests:?}");
}

#[tokio::test]
async fn ci_status_reports_a_ref_or_resolves_a_pull_requests_head_sha() {
    let fake = FakeBuildr::start().await;
    seed_pull(&fake);
    {
        let mut s = fake.state.lock().unwrap();
        s.github_checks.push(json!({"repo":PR_REPO,"refs":["main"],"sha":"b".repeat(40),"state":"success",
            "checks":[{"name":"test","status":"completed","conclusion":"success","url":"https://ci/1","started_at":"2026-12-01T00:00:00Z","completed_at":"2026-12-01T00:05:00Z"}],
            "statuses":[]}));
        // The pull request's head is reachable only by its SHA.
        s.github_checks.push(json!({"repo":PR_REPO,"refs":[],"sha":"a".repeat(40),"state":"failure",
            "checks":[{"name":"test","status":"completed","conclusion":"failure","url":"https://ci/2","started_at":null,"completed_at":null},
                {"name":"lint","status":"in_progress","conclusion":null,"url":"https://ci/3","started_at":null,"completed_at":null}],
            "statuses":[{"context":"deploy/preview","state":"pending","url":"https://deploy/1"}]}));
        s.github_checks.push(json!({"repo":PR_REPO,"refs":["quiet"],"sha":"d".repeat(40),"state":"none","checks":[],"statuses":[]}));
    }
    let executor = executor(&fake);
    let sink = Sink::default();
    let context = session(None, vec![]);
    let ci = |arguments: Value| tool("ci_status", arguments);

    let main = run(&executor, &ci(json!({"repo":PR_REPO,"ref":"main"})), &context, &sink).await.unwrap();
    assert!(!main.is_error, "{:?}", main.content);
    assert_eq!(main.content, json!({"repo":PR_REPO,"ref":"main","sha":"b".repeat(40),"state":"success","failing":[],"pending":[],
        "checks":[{"name":"test","status":"completed","conclusion":"success","url":"https://ci/1","started_at":"2026-12-01T00:00:00Z","completed_at":"2026-12-01T00:05:00Z"}],
        "statuses":[],"truncated":false}));

    fake.state.lock().unwrap().requests.clear();
    let pull = run(&executor, &ci(json!({"repo":PR_REPO,"pull_request":7})), &context, &sink).await.unwrap();
    assert!(!pull.is_error, "{:?}", pull.content);
    let requests: Vec<String> = fake.state.lock().unwrap().requests.iter().map(|(_, path, _)| path.clone()).collect();
    assert_eq!(requests, [
        "/api/v1/github/pull?repo=ethereumdegen%2Fstarkbot-eval-lib&number=7".to_owned(),
        format!("/api/v1/github/checks?repo=ethereumdegen%2Fstarkbot-eval-lib&ref={}", "a".repeat(40)),
    ]);
    assert_eq!(pull.content["pull_request"], json!({"number":7,"title":"Add clamp","state":"open","head_ref":"feature/clamp","head_sha":"a".repeat(40)}));
    assert_eq!((&pull.content["sha"], &pull.content["state"]), (&json!("a".repeat(40)), &json!("failure")));
    assert_eq!(pull.content["failing"], json!(["test"]));
    assert_eq!(pull.content["pending"], json!(["lint", "deploy/preview"]));
    assert_eq!(pull.content["statuses"], json!([{"context":"deploy/preview","state":"pending","url":"https://deploy/1"}]));

    let quiet = run(&executor, &ci(json!({"repo":PR_REPO,"ref":"quiet"})), &context, &sink).await.unwrap();
    assert_eq!(quiet.content["state"], "none");
    assert!(quiet.content["note"].as_str().unwrap().contains("no check runs"));
    let unknown = run(&executor, &ci(json!({"repo":PR_REPO,"ref":"no-such-branch"})), &context, &sink).await.unwrap_err().to_string();
    assert!(unknown.contains("no-such-branch") && unknown.contains("could not read the CI status"), "{unknown}");
    let no_pull = run(&executor, &ci(json!({"repo":PR_REPO,"pull_request":99})), &context, &sink).await.unwrap_err().to_string();
    assert!(no_pull.contains(&format!("pull request {PR_REPO}#99")) && no_pull.contains("not found"), "{no_pull}");
    assert!(sink.leases.lock().unwrap().is_empty());
}

#[test]
fn github_read_arguments_are_validated_before_dispatch() {
    let refused = |name: &str, arguments: Value| ToolExecutor::permission(&tool(name, arguments.clone())).err().map(|error| format!("{error:#}"))
        .unwrap_or_else(|| panic!("{name} accepted {arguments}"));
    for (name, arguments) in [
        ("pull_requests", json!({})),
        ("pull_requests", json!({"repo":"starkbot-eval-lib"})),
        ("pull_requests", json!({"repo":"a/b/c"})),
        ("pull_requests", json!({"repo":"a/b","state":"merged"})),
        ("pull_requests", json!({"repo":"a/b","page":0})),
        ("pull_requests", json!({"repo":"a/b","head":"has space"})),
        ("pull_requests", json!({"repo":"a/b","base":"-x"})),
        ("pull_requests", json!({"repo":"a/b","per_page":100})),
        ("pull_request_read", json!({"repo":"a/b"})),
        ("issues", json!({"repo":"a b/c"})),
        ("issues", json!({"repo":"a/b","state":"opened"})),
        ("issues", json!({"repo":"a/b","labels":["a,b"]})),
        ("issues", json!({"repo":"a/b","labels":[" "]})),
        ("issues", json!({"repo":"a/b","labels":"bug"})),
        ("issue_read", json!({"repo":"a/b","number":0})),
        ("issue_read", json!({"repo":"a","number":1})),
        ("ci_status", json!({"repo":"bad","ref":"main"})),
        ("ci_status", json!({"repo":"a/b","ref":"-x"})),
        ("ci_status", json!({"repo":"a/b","pull_request":0})),
    ] {
        refused(name, arguments);
    }
    assert!(refused("pull_requests", json!({"repo":"a/b","state":"merged"})).contains("open, closed or all"));
    assert!(refused("issue_read", json!({"repo":"a","number":1})).contains("owner/name"));
    for arguments in [json!({"repo":"a/b"}), json!({"repo":"a/b","ref":"main","pull_request":1})] {
        assert!(refused("ci_status", arguments).contains("exactly one of ref"));
    }
    for (name, arguments) in [
        ("pull_requests", json!({"repo":"a/b","state":"all","head":"octocat:feature/x","base":"main","page":2})),
        ("issues", json!({"repo":"a/b","state":"closed","labels":["good first issue","bug"],"page":3})),
        ("issue_read", json!({"repo":"a/b","number":12})),
        ("ci_status", json!({"repo":"a/b","ref":"v1.2.0"})),
        ("ci_status", json!({"repo":"a/b","pull_request":12})),
    ] {
        assert_eq!(ToolExecutor::permission(&tool(name, arguments)).unwrap(), Permission::Read, "{name}");
    }
}

#[tokio::test]
async fn pull_request_review_is_publish_gated_bound_to_its_comments_and_posts_them_exactly() {
    let fake = FakeBuildr::start().await;
    seed_pull(&fake);
    let executor = executor(&fake);
    let sink = Sink::default();
    let context = session(Some(fake.workspace), vec![]);
    let review = |comments: Value| tool("pull_request_review", json!({"repo":PR_REPO,"number":7,"body":"Verified with cargo test.","comments":comments}));
    let comments = json!([{"path":"src/lib.rs","line":2,"body":"max(10).min(0) always returns 0; use v.clamp(0, 10)."},
        {"path":"src/lib.rs","line":4,"body":"mul has no test."}]);
    let call = review(comments.clone());
    // The same permission class as pull_request: never Read, so it is approved per action.
    let pull_request = tool("pull_request", json!({"repo":"ethereumdegen/reclipr","title":"t"}));
    assert_eq!(ToolExecutor::permission(&call).unwrap(), Permission::Publish);
    assert_eq!(ToolExecutor::permission(&call).unwrap(), ToolExecutor::permission(&pull_request).unwrap());
    assert_eq!(
        approval_target(&call, &context),
        json!({"repo":PR_REPO,"number":7,"body":"Verified with cargo test.","comment_count":2,"comment_locations":["src/lib.rs:2","src/lib.rs:4"]})
    );
    assert!(ToolExecutor::lease_target(&call, &context).is_none());
    let many: Vec<Value> = (1..=31).map(|line| json!({"path":"src/lib.rs","line":line,"body":"x"})).collect();
    for bad in [
        json!({"repo":PR_REPO,"number":7,"body":" "}),
        json!({"repo":PR_REPO,"number":7,"body":"b","event":"APPROVE"}),
        json!({"repo":PR_REPO,"number":7,"body":"b","comments":many}),
        json!({"repo":PR_REPO,"number":7,"body":"b","comments":[{"path":"src/lib.rs","line":0,"body":"x"}]}),
        json!({"repo":PR_REPO,"number":7,"body":"b","comments":[{"path":"../lib.rs","line":2,"body":"x"}]}),
        json!({"repo":PR_REPO,"number":7,"body":"b","comments":[{"path":"src/lib.rs","line":2,"body":""}]}),
    ] {
        assert!(ToolExecutor::permission(&tool("pull_request_review", bad.clone())).is_err(), "{bad}");
    }

    let posted = run(&executor, &call, &context, &sink).await.unwrap();
    assert!(!posted.is_error, "{:?}", posted.content);
    let reviews = fake.state.lock().unwrap().reviews.clone();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0], json!({"repo":PR_REPO,"number":7,"body":"Verified with cargo test.","comments":comments,"id":9000,"event":"COMMENT"}));
    assert_eq!(posted.content["id"], 9000);
    assert_eq!(posted.content["url"], format!("https://github.com/{PR_REPO}/pull/7#pullrequestreview-9000"));
    assert_eq!(posted.content["inline_comments"], 2);
    assert!(sink.leases.lock().unwrap().is_empty());

    // A comment off the diff is refused by Buildr naming path:line; nothing is posted.
    let off = run(&executor, &review(json!([{"path":"src/lib.rs","line":40,"body":"x"}])), &context, &sink).await.unwrap();
    assert!(off.is_error);
    assert_eq!(off.content["status"], 422);
    assert!(off.content["error"].as_str().unwrap().contains("src/lib.rs:40"), "{:?}", off.content);
    assert_eq!(fake.state.lock().unwrap().reviews.len(), 1);
}

#[tokio::test]
async fn unbound_workspace_errors_say_whether_attaching_needs_approval() {
    let fake = FakeBuildr::start().await;
    let executor = executor(&fake);
    let sink = Sink::default();
    let mut unattached = session(None, vec![]);
    unattached.bot_workspace = Some(fake.workspace);
    let attach = run(&executor, &tool("read", json!({"path":"README.md"})), &unattached, &sink).await.unwrap_err().to_string();
    assert!(attach.contains("call workspace_create first") && attach.contains("without approval"), "{attach}");
    assert!(!attach.contains("requires provisioning approval"), "{attach}");
    let provision = run(&executor, &tool("read", json!({"path":"README.md"})), &session(None, vec![]), &sink).await.unwrap_err().to_string();
    assert!(provision.contains("requires provisioning approval"), "{provision}");
    assert!(fake.state.lock().unwrap().requests.is_empty(), "no Buildr request without a workspace");
}

#[tokio::test]
async fn taking_a_clean_checkout_without_an_own_branch_starts_from_freshly_fetched_origin() {
    let fake = FakeBuildr::start().await;
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    let executor = executor(&fake);
    let sink = Sink::default();
    // Another session's unmerged commit is checked out; upstream main moved meanwhile.
    fake.git("reclipr", &["switch", "--quiet", "-c", &format!("starkbot/{OTHER}")]);
    std::fs::write(fake.dir("reclipr").join("theirs.txt"), "unmerged\n").unwrap();
    fake.git("reclipr", &["add", "-A"]);
    fake.git("reclipr", &["-c", "user.name=t", "-c", "user.email=t@x", "commit", "--quiet", "-m", "Their unmerged work"]);
    let upstream = fake.upstream_commit("reclipr", "main", "merged.txt", "merged upstream\n");
    let context = session(Some(fake.workspace), vec![checkout("ethereumdegen/reclipr", "reclipr", None)]);
    let wrote = run(&executor, &tool("write", json!({"repo":"reclipr","path":"NOTES.md","content":"mine\n"})), &context, &sink).await.unwrap();
    assert!(!wrote.is_error, "{:?}", wrote.content);
    assert_eq!(fake.git("reclipr", &["rev-parse", "--abbrev-ref", "HEAD"]), "HEAD", "detached");
    assert_eq!(fake.git("reclipr", &["rev-parse", "HEAD"]), upstream, "at the freshly fetched origin/main");
    assert!(!fake.dir("reclipr").join("theirs.txt").exists() && fake.dir("reclipr").join("merged.txt").exists());
    assert_eq!(wrote.content["checkout_synced"]["sha"], json!(upstream));
    assert_eq!(wrote.content["checkout_synced"]["previous"], json!(format!("starkbot/{OTHER}")));
    assert_eq!(fake.requests_to("POST", "/git"), vec![json!({"op":"pull","branch":"main","repo":"reclipr"})]);
    // The first commit names the session branch on top of that base, without their work.
    let branch = format!("starkbot/{SESSION}");
    let committed = run(&executor, &tool("git", json!({"op":"commit","message":"Mine","repo":"reclipr"})), &session(Some(fake.workspace), vec![leased(checkout("ethereumdegen/reclipr", "reclipr", None), SESSION)]), &sink).await.unwrap();
    assert!(!committed.is_error, "{:?}", committed.content);
    assert_eq!(fake.git("reclipr", &["log", "--format=%s", &format!("origin/main..{branch}")]), "Mine");
    // git status shows where the checkout is.
    let status = run(&executor, &tool("git", json!({"op":"status","repo":"reclipr"})), &context, &sink).await.unwrap();
    let output = status.content["output"].as_str().unwrap();
    assert!(output.starts_with(&format!("## {branch}")) && output.contains("HEAD "), "{output}");
}

#[tokio::test]
async fn a_failed_base_fetch_refuses_writes_nothing_and_releases_the_lease() {
    let fake = FakeBuildr::start().await;
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    fake.state.lock().unwrap().pull_failure = Some("fatal: unable to access github.com".into());
    let executor = executor(&fake);
    let sink = Sink::default();
    let context = session(Some(fake.workspace), vec![checkout("ethereumdegen/reclipr", "reclipr", None)]);
    let refused = run(&executor, &tool("write", json!({"repo":"reclipr","path":"NOTES.md","content":"x\n"})), &context, &sink).await.unwrap_err().to_string();
    assert!(refused.contains("could not update ethereumdegen/reclipr") && refused.contains("origin/main; retry"), "{refused}");
    assert!(!fake.dir("reclipr").join("NOTES.md").exists());
    assert_eq!(sink.released.lock().unwrap().clone(), vec!["reclipr".to_owned()]);
    assert!(sink.synced.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_returning_session_takes_a_clean_tree_back_onto_its_own_branch() {
    let fake = FakeBuildr::start().await;
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    let executor = executor(&fake);
    let sink = Sink { idle: true, ..Sink::default() };
    let mine = format!("starkbot/{SESSION}");
    fake.git("reclipr", &["branch", &mine]);
    fake.git("reclipr", &["switch", "--quiet", "-c", &format!("starkbot/{OTHER}")]);
    let context = session(Some(fake.workspace), vec![leased(checkout("ethereumdegen/reclipr", "reclipr", Some(mine.clone())), OTHER)]);
    let wrote = run(&executor, &tool("write", json!({"repo":"reclipr","path":"NOTES.md","content":"again\n"})), &context, &sink).await.unwrap();
    assert!(!wrote.is_error, "{:?}", wrote.content);
    assert_eq!(fake.git("reclipr", &["symbolic-ref", "--short", "HEAD"]), mine);
    assert!(wrote.content.get("checkout_synced").is_none() && fake.requests_to("POST", "/git").is_empty(), "no fresh-base sync for a returning session");
}

#[tokio::test]
async fn shell_secrets_reach_buildr_only_as_env_matching_the_call() {
    let fake = FakeBuildr::start().await;
    let executor = executor(&fake);
    let sink = Sink::default();
    let context = session(Some(fake.workspace), vec![]);
    let value = "s3cr3t-token-value";
    let env = |name: &str| SecretEnv::new(std::collections::BTreeMap::from([(name.to_owned(), value.to_owned())])).unwrap();
    let execute = |call: &ToolCall, env: SecretEnv| {
        let (executor, context, sink) = (&executor, &context, &sink);
        let call = call.clone();
        async move { executor.execute(&call, context, &env, &CancellationToken::new(), sink).await }
    };
    // Names are validated with the arguments, before any policy decision, and sorted.
    for bad in [json!(["PATH"]), json!(["lower_case"]), json!(["LD_PRELOAD"]), json!(["A_KEY", "A_KEY"]), json!("A_KEY")] {
        assert!(ToolExecutor::permission(&tool("bash", json!({"cmd":"ls","secrets":bad}))).is_err(), "{bad}");
    }
    assert!(ToolExecutor::permission(&tool("read", json!({"path":"x","secrets":["A_KEY"]}))).is_err(), "only shell tools take secrets");
    assert_eq!(requested_secrets(&tool("test", json!({"cmd":"ls","secrets":["B_KEY","A_KEY"]}))), ["A_KEY", "B_KEY"]);
    assert!(requested_secrets(&tool("write", json!({"path":"x","content":"y","secrets":["A_KEY"]}))).is_empty());

    let bash = tool("bash", json!({"cmd":"printf '%s' \"$API_TOKEN\" > seen.txt; echo token=$API_TOKEN","repo":"app","secrets":["API_TOKEN"]}));
    // Without exactly the requested secrets nothing is dispatched; nor with env the call does not request.
    for wrong in [SecretEnv::default(), env("OTHER_TOKEN")] {
        let refused = execute(&bash, wrong).await.unwrap_err().to_string();
        assert!(refused.contains("nothing was dispatched"), "{refused}");
    }
    assert!(execute(&tool("bash", json!({"cmd":"ls","repo":"app"})), env("API_TOKEN")).await.is_err());
    assert!(fake.requests_to("POST", "/exec").is_empty() && sink.saved.lock().unwrap().is_none());

    let ran = execute(&bash, env("API_TOKEN")).await.unwrap();
    assert!(!ran.is_error, "{:?}", ran.content);
    assert_eq!(std::fs::read_to_string(fake.dir("app").join("seen.txt")).unwrap(), value, "the command sees the value");
    assert_eq!(ran.content["output"], "token=[redacted:API_TOKEN]\n", "Buildr redacts it from output");
    // Helper execs (lease and tree checks) carry no env; only the command itself does.
    let sent = fake.requests_to("POST", "/exec");
    let with_env: Vec<&Value> = sent.iter().filter(|body| body.get("env").is_some()).collect();
    assert_eq!(with_env.len(), 1, "{sent:?}");
    assert_eq!((&with_env[0]["env"], &with_env[0]["cmd"]), (&json!({"API_TOKEN":value}), &bash.arguments["cmd"]), "the value travels only as env");

    let build = tool("build", json!({"cmd":"echo $API_TOKEN","repo":"app","secrets":["API_TOKEN"]}));
    let built = execute(&build, env("API_TOKEN")).await.unwrap();
    assert!(!built.is_error, "{:?}", built.content);
    assert_eq!(fake.requests_to("POST", "/build")[0]["env"], json!({"API_TOKEN":value}));
    for (what, stored) in [("result", serde_json::to_string(&built).unwrap()), ("checkpoint", serde_json::to_string(&*sink.saved.lock().unwrap()).unwrap())] {
        assert!(!stored.contains(value), "{what}: {stored}");
    }
    assert!(serde_json::to_string(&built).unwrap().contains("[redacted:API_TOKEN]"));
    // Buildr's own rules: a short value is refused before dispatch (it cannot be built).
    assert!(SecretEnv::new(std::collections::BTreeMap::from([("API_TOKEN".to_owned(), "short".to_owned())])).is_err());
}
