//! Session checkouts (`repo_clone`) against the loopback Buildr simulator: real
//! local git checkouts and the real remote helper behind Buildr's HTTP routes.
use super::*;
use crate::testing::FakeBuildr;
use starkbot_core::{Checkout, ToolResult};

#[derive(Default)]
struct Sink {
    saved: Mutex<Option<Value>>,
    recorded: Mutex<Vec<(Uuid, Checkout)>>,
    branches: Mutex<Vec<(Uuid, Checkout)>>,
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
}
fn tool(name: &str, arguments: Value) -> ToolCall {
    ToolCall { id: format!("call-{}", Uuid::new_v4().simple()), name: name.into(), arguments }
}
fn session(workspace: Option<Uuid>, checkouts: Vec<Checkout>) -> ToolContext {
    ToolContext {
        session_id: Uuid::from_u128(7),
        run_id: Uuid::new_v4(),
        repo: String::new(),
        workspace_id: workspace,
        branch: None,
        checkouts,
    }
}
fn checkout(repo: &str, dir: &str, branch: Option<String>) -> Checkout {
    Checkout { repo: repo.into(), dir: dir.into(), branch }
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
fn repo_resolution_none_one_many_unknown_and_legacy() {
    let reclipr = checkout("ethereumdegen/reclipr", "reclipr", None);
    let other = checkout("acme/api", "api", Some(format!("starkbot/{}", Uuid::from_u128(7))));
    let none = session(Some(Uuid::new_v4()), vec![]);
    assert_eq!(resolve_checkout(None, &none).unwrap(), None, "empty project without checkouts keeps app");
    assert_eq!(resolve_checkout(Some("app"), &none).unwrap(), None);
    let error = resolve_checkout(Some("ethereumdegen/reclipr"), &none).unwrap_err().to_string();
    assert!(error.contains("repo_clone"), "{error}");
    let one = session(Some(Uuid::new_v4()), vec![reclipr.clone()]);
    assert_eq!(resolve_checkout(None, &one).unwrap(), Some(&reclipr));
    assert_eq!(resolve_checkout(Some("EthereumDegen/Reclipr"), &one).unwrap(), Some(&reclipr));
    assert_eq!(resolve_checkout(Some("reclipr"), &one).unwrap(), Some(&reclipr));
    assert!(resolve_checkout(Some("acme/api"), &one).is_err(), "never-cloned repository is refused");
    let many = session(Some(Uuid::new_v4()), vec![reclipr.clone(), other.clone()]);
    let error = resolve_checkout(None, &many).unwrap_err().to_string();
    assert!(error.contains("ethereumdegen/reclipr") && error.contains("acme/api"), "{error}");
    assert_eq!(resolve_checkout(Some("api"), &many).unwrap(), Some(&other));
    let mut legacy = session(Some(Uuid::new_v4()), vec![]);
    legacy.repo = "owner/project".into();
    assert_eq!(resolve_checkout(None, &legacy).unwrap(), None);
    assert_eq!(resolve_checkout(Some("OWNER/project"), &legacy).unwrap(), None);
    assert!(resolve_checkout(Some("app"), &legacy).is_err());
    // The approval binding carries the resolved target, not just the raw argument.
    assert_eq!(approval_target(&tool("write", json!({"path":"a","content":"b"})), &one),
        json!({"repo":"ethereumdegen/reclipr","dir":"reclipr","branch":null}));
    assert_eq!(approval_target(&tool("git", json!({"op":"push","repo":"api"})), &many),
        json!({"repo":"acme/api","dir":"api","branch":other.branch}));
    assert_eq!(approval_target(&tool("repo_clone", json!({"repo":"acme/web"})), &none), json!({"repo":"acme/web"}));
    assert_eq!(approval_target(&tool("bash", json!({"cmd":"ls"})), &legacy), json!({"repo":"owner/project","dir":null}));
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
    assert!(refused.to_string().contains("not a repository checkout of this session"), "{refused}");
    let listed = run(&executor, &tool("repo_list", json!({})), &context, &sink).await.unwrap();
    assert_eq!(listed.content["checkouts"], json!([{"repo":"ethereumdegen/reclipr","dir":"reclipr","branch":null}]));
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
async fn repo_clone_requires_an_empty_project_session_and_a_ready_workspace() {
    let fake = FakeBuildr::start().await;
    let executor = executor(&fake);
    let sink = Sink::default();
    let mut legacy = session(Some(fake.workspace), vec![]);
    legacy.repo = "owner/project".into();
    let refused = run(&executor, &tool("repo_clone", json!({"repo":"ethereumdegen/reclipr"})), &legacy, &sink).await.unwrap();
    assert!(refused.is_error && refused.content["error"].as_str().unwrap().contains("workspace_clone"));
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
    let fresh = session(Some(fake.workspace), vec![checkout("ethereumdegen/reclipr", "reclipr", None)]);
    let branch = format!("starkbot/{}", fresh.session_id);
    let early = run(&executor, &tool("git", json!({"op":"push","repo":"reclipr"})), &fresh, &sink).await.unwrap_err();
    assert!(early.to_string().contains("commit first"), "{early}");
    let other = run(&executor, &tool("git", json!({"op":"commit","message":"m","branch":"main"})), &fresh, &sink).await.unwrap_err();
    assert!(other.to_string().contains("dedicated session branch"));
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
    assert_eq!(sink.branches.lock().unwrap().clone(), vec![(fake.workspace, checkout("ethereumdegen/reclipr", "reclipr", Some(branch.clone())))]);

    let bound = session(Some(fake.workspace), vec![checkout("ethereumdegen/reclipr", "reclipr", Some(branch.clone()))]);
    std::fs::write(fake.dir("reclipr").join("NOTES.md"), "more\n").unwrap();
    let again = run(&executor, &tool("git", json!({"op":"commit","message":"More notes"})), &bound, &sink).await.unwrap();
    assert_eq!(again.content["branch_created"], false);
    assert_eq!(sink.branches.lock().unwrap().len(), 1);
    let wrong = run(&executor, &tool("git", json!({"op":"push","branch":"main"})), &bound, &sink).await.unwrap_err();
    assert!(wrong.to_string().contains("dedicated session branch"));
    let pushed = run(&executor, &tool("git", json!({"op":"push"})), &bound, &sink).await.unwrap();
    assert!(!pushed.is_error, "{:?}", pushed.content);
    assert_eq!(fake.state.lock().unwrap().pushed, vec![("reclipr".to_owned(), branch.clone())]);
    // Moving the checkout off the recorded branch fails verification before any effect.
    fake.git("reclipr", &["switch", "main"]);
    let moved = run(&executor, &tool("git", json!({"op":"push"})), &bound, &sink).await.unwrap_err();
    assert!(moved.to_string().contains("verification"), "{moved}");
    assert_eq!(fake.state.lock().unwrap().pushed.len(), 1);
}

#[tokio::test]
async fn empty_project_dir_stays_verifiable_beside_checkouts_and_diff_selects_a_checkout() {
    let fake = FakeBuildr::start().await;
    fake.seed_checkout("ethereumdegen/reclipr", "reclipr");
    fake.seed_checkout("acme/api", "api");
    let client = BuildrClient::new(&fake.url, "test-only-key").unwrap();
    // Buildr now mirrors a checkout as the workspace repo; the empty project still verifies.
    client.verify_workspace(fake.workspace, "").await.unwrap();
    let executor = executor(&fake);
    let context = session(Some(fake.workspace), vec![
        checkout("ethereumdegen/reclipr", "reclipr", None), checkout("acme/api", "api", None)]);
    std::fs::write(fake.dir("api").join("README.md"), "changed\n").unwrap();
    assert!(executor.diff(&context, None).await.unwrap_err().to_string().contains("pass repo"));
    let diff = executor.diff(&context, Some("acme/api")).await.unwrap();
    assert!(diff.content["output"].as_str().unwrap().contains("+changed"), "{:?}", diff.content);
    let empty = executor.diff(&context, Some("app")).await.unwrap();
    assert_eq!(empty.content["diff"], Value::Null);
    assert!(executor.diff(&context, Some("other/repo")).await.is_err());
}
