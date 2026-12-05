//! A `write`/`edit` whose outcome Buildr did not confirm is reconciled by reading the
//! file back, and effect-free calls retry transient gateway failures: the loopback
//! Buildr simulator with injected transient exec failures and the real remote helper.
use super::*;
use crate::testing::{ExecFault, FakeBuildr};
use sha2::{Digest, Sha256};
use starkbot_core::{Checkout, ToolResult};

const SESSION: Uuid = Uuid::from_u128(11);

/// Records every checkpoint; the latest is the durable one.
#[derive(Default)]
struct Journal {
    checkpoints: Mutex<Vec<Value>>,
}
#[async_trait]
impl RemoteEvents for Journal {
    async fn emit(&self, _: &str, _: Value) -> Result<()> {
        Ok(())
    }
    async fn bind_workspace(&self, _: Uuid) -> Result<()> {
        Ok(())
    }
    async fn checkpoint(&self, state: Value) -> Result<()> {
        self.checkpoints.lock().unwrap().push(state);
        Ok(())
    }
    async fn checkpoint_state(&self) -> Result<Option<Value>> {
        Ok(self.checkpoints.lock().unwrap().last().cloned())
    }
}
impl Journal {
    fn resuming(state: Value) -> Self {
        Self { checkpoints: Mutex::new(vec![state]) }
    }
    /// The `reconciling` checkpoints, in order.
    fn reconciling(&self) -> Vec<Value> {
        self.checkpoints.lock().unwrap().iter().filter(|c| c["phase"] == "reconciling").cloned().collect()
    }
    fn last_phase(&self) -> Value {
        self.checkpoints.lock().unwrap().last().unwrap()["phase"].clone()
    }
}

/// A session holding the working-tree lease of its workspace's `app` checkout.
fn holder(workspace: Uuid) -> ToolContext {
    ToolContext {
        session_id: SESSION,
        run_id: Uuid::new_v4(),
        workspace_id: Some(workspace),
        checkouts: vec![Checkout {
            repo: None,
            dir: "app".into(),
            branch: None,
            default_branch: None,
            lease_session_id: Some(SESSION),
            lease: None,
        }],
        bot_workspace: Some(workspace),
    }
}
/// Make the next exec of helper operation `op` fail with HTTP `status`, after running it when `applied`.
fn fail(fake: &FakeBuildr, op: &str, status: u16, applied: bool) {
    fake.state.lock().unwrap().exec_faults.push(ExecFault { op: op.into(), status, applied });
}
fn execs(fake: &FakeBuildr, op: &str) -> usize {
    fake.exec_ops().iter().filter(|o| *o == op).count()
}
async fn run(fake: &FakeBuildr, call: &ToolCall, journal: &Journal) -> Result<ToolResult> {
    ToolExecutor::new(BuildrClient::new(&fake.url, "test-only-key").unwrap()).execute(call, &holder(fake.workspace), &crate::SecretEnv::default(), &CancellationToken::new(), journal)
        .await
}
fn sha(content: &str) -> String {
    format!("{:x}", Sha256::digest(content.as_bytes()))
}
fn file(fake: &FakeBuildr, path: &str) -> String {
    std::fs::read_to_string(fake.dir("app").join(path)).unwrap()
}
fn put(fake: &FakeBuildr, path: &str, content: &str) {
    std::fs::write(fake.dir("app").join(path), content).unwrap();
}
fn message(result: &ToolResult) -> &str {
    result.content[if result.is_error { "error" } else { "message" }].as_str().unwrap()
}

#[tokio::test]
async fn a_write_applied_before_a_502_is_read_back_as_success_and_not_repeated() {
    let fake = FakeBuildr::start().await;
    fail(&fake, "write", 502, true);
    let journal = Journal::default();
    let result = run(&fake, &call("write", json!({"path":"notes.md","content":"notes\n"})), &journal).await.unwrap();
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(result.content["state"], "applied");
    assert_eq!(result.content["sha256"], sha("notes\n"));
    assert!(message(&result).contains("HTTP 502") && message(&result).contains("not repeated"), "{}", result.content);
    assert_eq!(file(&fake, "notes.md"), "notes\n");
    assert_eq!((execs(&fake, "write"), execs(&fake, "mutation_state")), (1, 1), "an applied write is never repeated");
    // Journaled as reconciling (retry still available) before the read-back, then completed.
    let reconciling = journal.reconciling();
    assert_eq!(reconciling.len(), 1);
    assert_eq!((&reconciling[0]["may_retry"], &reconciling[0]["kind"]), (&json!(true), &json!("write")));
    // Both name the checkout, so a run that ends unresolved can be read back exactly there.
    assert_eq!(reconciling[0]["dir"], "app");
    assert!(journal.checkpoints.lock().unwrap().iter().any(|c| c["phase"] == "dispatching" && c["dir"] == "app"));
    assert_eq!(journal.last_phase(), "completed");
}

#[tokio::test]
async fn a_write_lost_by_a_502_is_dispatched_exactly_once_more() {
    let fake = FakeBuildr::start().await;
    fail(&fake, "write", 502, false);
    let journal = Journal::default();
    let result = run(&fake, &call("write", json!({"path":"notes.md","content":"notes\n"})), &journal).await.unwrap();
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(result.content["sha256"], sha("notes\n"));
    assert!(message(&result).contains("dispatched once more and applied"), "{}", result.content);
    assert_eq!(file(&fake, "notes.md"), "notes\n");
    assert_eq!((execs(&fake, "write"), execs(&fake, "mutation_state")), (2, 1));
    // The retry is journaled as a new effect with no retry left before it is dispatched.
    let reconciling = journal.reconciling();
    assert_eq!(reconciling.len(), 2);
    assert_eq!((&reconciling[1]["may_retry"], &reconciling[1]["effect"]), (&json!(false), &json!(true)));
    assert_eq!(journal.last_phase(), "completed");
}

#[tokio::test]
async fn a_write_unconfirmed_twice_is_settled_by_the_file_after_its_single_retry() {
    let fake = FakeBuildr::start().await;
    put(&fake, "notes.md", "old\n");
    let write = call("write", json!({"path":"notes.md","content":"new\n","expected_sha256":sha("old\n")}));
    // Lost twice: the file still holds the original, so the write is reported not applied.
    fail(&fake, "write", 502, false);
    fail(&fake, "write", 504, false);
    let lost = run(&fake, &write, &Journal::default()).await.unwrap();
    assert!(lost.is_error, "{}", lost.content);
    assert_eq!((&lost.content["state"], &lost.content["sha256"]), (&json!("unapplied"), &json!(sha("old\n"))));
    assert!(message(&lost).contains("dispatched once more, but") && message(&lost).contains("is not applied"), "{}", lost.content);
    assert_eq!(file(&fake, "notes.md"), "old\n");
    assert_eq!((execs(&fake, "write"), execs(&fake, "mutation_state")), (2, 2), "never a second retry");
    // Applied by the unconfirmed retry: the read-back proves success.
    fail(&fake, "write", 502, false);
    fail(&fake, "write", 502, true);
    let applied = run(&fake, &write, &Journal::default()).await.unwrap();
    assert!(!applied.is_error, "{}", applied.content);
    assert!(message(&applied).contains("dispatched once more, and reading the file back shows it applied"), "{}", applied.content);
    assert_eq!(file(&fake, "notes.md"), "new\n");
    assert_eq!(execs(&fake, "write"), 4);
}

#[tokio::test]
async fn an_edit_applied_before_a_502_succeeds_without_applying_twice() {
    let fake = FakeBuildr::start().await;
    let original = "fn main() {\n}\n";
    put(&fake, "main.rs", original);
    // An insertion whose new text contains the old text: the original is restored exactly.
    fail(&fake, "edit", 502, true);
    let inserted = run(&fake, &call("edit", json!({"path":"main.rs","expected_sha256":sha(original),"old":"fn main() {","new":"fn main() {\n    run();"})), &Journal::default()).await.unwrap();
    assert!(!inserted.is_error, "{}", inserted.content);
    assert_eq!(inserted.content["state"], "applied");
    let edited = "fn main() {\n    run();\n}\n";
    assert_eq!(file(&fake, "main.rs"), edited);
    // A deletion: the new text (none) is present and the old text is gone.
    fail(&fake, "edit", 502, true);
    let deleted = run(&fake, &call("edit", json!({"path":"main.rs","expected_sha256":sha(edited),"old":"    run();\n","new":""})), &Journal::default()).await.unwrap();
    assert!(!deleted.is_error, "{}", deleted.content);
    assert_eq!(file(&fake, "main.rs"), original);
    assert_eq!((execs(&fake, "edit"), execs(&fake, "mutation_state")), (2, 2), "no edit was dispatched twice");
}

#[tokio::test]
async fn an_edit_lost_by_a_503_is_retried_once() {
    let fake = FakeBuildr::start().await;
    put(&fake, "main.rs", "let x = 1;\n");
    fail(&fake, "edit", 503, false);
    let result = run(&fake, &call("edit", json!({"path":"main.rs","expected_sha256":sha("let x = 1;\n"),"old":"1","new":"2"})), &Journal::default()).await.unwrap();
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(result.content["sha256"], sha("let x = 2;\n"));
    assert_eq!(file(&fake, "main.rs"), "let x = 2;\n");
    assert_eq!(execs(&fake, "edit"), 2);
}

#[tokio::test]
async fn an_unknown_file_state_is_an_error_result_and_never_retried() {
    let fake = FakeBuildr::start().await;
    // The file changed after the model read it: neither the edit's result nor its original.
    put(&fake, "main.rs", "changed elsewhere\n");
    fail(&fake, "edit", 502, false);
    let journal = Journal::default();
    let unknown = run(&fake, &call("edit", json!({"path":"main.rs","expected_sha256":sha("original\n"),"old":"original","new":"updated"})), &journal).await.unwrap();
    assert!(unknown.is_error, "{}", unknown.content);
    assert_eq!((&unknown.content["state"], &unknown.content["sha256"]), (&json!("unknown"), &json!(sha("changed elsewhere\n"))));
    assert!(message(&unknown).contains("Its state is unknown: read the file again"), "{}", unknown.content);
    assert_eq!(journal.last_phase(), "completed", "a definite error result, not an indeterminate call");
    assert_eq!(file(&fake, "main.rs"), "changed elsewhere\n");
    assert_eq!(execs(&fake, "edit"), 1);
    // The read-back itself failing (after its own retries) leaves the state unknown too.
    for _ in 0..3 {
        fail(&fake, "mutation_state", 503, false);
    }
    fail(&fake, "write", 502, false);
    let unread = run(&fake, &call("write", json!({"path":"notes.md","content":"notes\n"})), &Journal::default()).await.unwrap();
    assert!(unread.is_error && unread.content["state"] == "unknown", "{}", unread.content);
    assert!(message(&unread).contains("reading the file back failed"), "{}", unread.content);
    assert_eq!(execs(&fake, "write"), 1);
}

#[tokio::test]
async fn non_verifiable_mutations_stay_indeterminate() {
    let fake = FakeBuildr::start().await;
    fail(&fake, "sh", 502, true);
    let journal = Journal::default();
    let error = run(&fake, &call("bash", json!({"cmd":"echo ran >> shell.txt"})), &journal).await.unwrap_err();
    assert!(error.downcast_ref::<IndeterminateError>().is_some(), "{error}");
    assert_eq!(journal.last_phase(), "dispatching");
    assert_eq!((execs(&fake, "sh"), execs(&fake, "mutation_state")), (1, 0), "never verified or replayed");
}

#[tokio::test]
async fn effect_free_calls_retry_transient_gateway_failures() {
    let fake = FakeBuildr::start().await;
    put(&fake, "notes.md", "hello\n");
    let read = call("read", json!({"path":"notes.md"}));
    fail(&fake, "verify", 502, false);
    fail(&fake, "read", 503, false);
    fail(&fake, "read", 503, false);
    let started = std::time::Instant::now();
    let result = run(&fake, &read, &Journal::default()).await.unwrap();
    assert!(!result.is_error && result.content["content"] == "hello\n", "{}", result.content);
    assert_eq!(execs(&fake, "read"), 3);
    assert!(started.elapsed() >= Duration::from_millis(2500), "retries back off 0.5 s, then 1.5 s");
    // A third failure is a definite error, never an indeterminate outcome.
    for _ in 0..3 {
        fail(&fake, "read", 503, false);
    }
    let error = run(&fake, &read, &Journal::default()).await.unwrap_err();
    assert!(error.downcast_ref::<IndeterminateError>().is_none(), "{error}");
    assert_eq!(error.downcast_ref::<RemoteError>().map(|e| e.status), Some(503), "{error}");
    assert_eq!(execs(&fake, "read"), 6);
}

#[tokio::test]
async fn an_interrupted_reconciliation_resumes_by_reading_the_file_back() {
    let fake = FakeBuildr::start().await;
    let write = call("write", json!({"path":"notes.md","content":"notes\n"}));
    let saved = |may_retry: bool| json!({"tool_call_id":"test-call","workspace_id":fake.workspace,"kind":"write",
        "phase":"reconciling","may_retry":may_retry,"cause":"HTTP 502: workspace exec failed"});
    // The retry was already dispatched before the interruption and nothing changed: not applied.
    let spent = run(&fake, &write, &Journal::resuming(saved(false))).await.unwrap();
    assert!(spent.is_error && spent.content["state"] == "unapplied", "{}", spent.content);
    assert_eq!(execs(&fake, "write"), 0, "a spent retry is never dispatched again");
    // With its retry left, the write is dispatched once.
    let retried = run(&fake, &write, &Journal::resuming(saved(true))).await.unwrap();
    assert!(!retried.is_error, "{}", retried.content);
    assert_eq!((file(&fake, "notes.md"), execs(&fake, "write")), ("notes\n".into(), 1));
    // Already applied: success without dispatching anything.
    let applied = run(&fake, &write, &Journal::resuming(saved(true))).await.unwrap();
    assert!(!applied.is_error && applied.content["state"] == "applied", "{}", applied.content);
    assert_eq!(execs(&fake, "write"), 1);
    // A session that no longer holds the lease only verifies.
    put(&fake, "notes.md", "rewritten\n");
    let mut lost = holder(fake.workspace);
    lost.checkouts[0].lease_session_id = Some(Uuid::new_v4());
    let journal = Journal::resuming(saved(true));
    let unleased = ToolExecutor::new(BuildrClient::new(&fake.url, "test-only-key").unwrap()).execute(&call("write", json!({"path":"notes.md","content":"notes\n","expected_sha256":sha("rewritten\n")})), &lost, &crate::SecretEnv::default(), &CancellationToken::new(), &journal)
        .await
        .unwrap();
    assert!(unleased.is_error && unleased.content["state"] == "unapplied", "{}", unleased.content);
    assert_eq!(execs(&fake, "write"), 1);
}

#[tokio::test]
async fn app_platform_replaced_responses_report_and_retry_on_the_original_status() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // App Platform turned Buildr's 502 into its own HTML page with status 504.
    let server = tokio::spawn(async move {
        for _ in 0..4 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_request(&mut socket).await;
            let page = "<html><body>504 Gateway Timeout</body></html>";
            socket.write_all(format!("HTTP/1.1 504 Gateway Timeout\r\nContent-Type: text/html; charset=utf-8\r\nx-do-orig-status: 502\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}", page.len()).as_bytes()).await.unwrap();
        }
        assert!(tokio::time::timeout(Duration::from_millis(200), listener.accept()).await.is_err(), "no further attempt");
    });
    let client = BuildrClient::new(&format!("http://{address}"), "test-only-key").unwrap();
    // Effect-free: retried as the 502 it was (three attempts), then reported as 502.
    let error = client.whoami().await.unwrap_err();
    assert_eq!(error.downcast_ref::<RemoteError>().map(|e| e.status), Some(502), "{error}");
    assert!(error.to_string().contains("Buildr HTTP 502") && error.to_string().contains("App Platform replaced the response body"), "{error}");
    // A mutation stays indeterminate (the body that could prove a refusal is gone), naming 502.
    let error = client.request("POST", "/api/v1/workspaces", Some(&json!({}))).await.unwrap_err();
    let unknown = error.downcast_ref::<IndeterminateError>().expect("indeterminate");
    assert!(unknown.0.contains("HTTP 502: App Platform replaced the response body"), "{error}");
    server.await.unwrap();
}
