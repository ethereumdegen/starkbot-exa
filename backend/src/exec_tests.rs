//! Run execution on SQLite against the loopback Buildr simulator: every runtime write is
//! fenced; tool invocations are journaled (dispatch checkpoints, indeterminate outcomes,
//! write/edit read-back, settling ended runs' file mutations); exact-action approvals bind
//! a digest and expire; auto mode and plan approval; bot workspace guards; the worker run
//! loop with the scheduler heartbeat, which a long tool never starves.
use crate::{
    auth::{self, Principal},
    auth_tests::{Browser, Fixture},
    db::{self, RowExt},
    integrations,
    runtime::RunRuntime,
    scheduler,
    store::{self, Fence},
    worker,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use starkbot_agent::{Runtime, ToolAction};
use starkbot_buildr::testing::{ExecFault, FakeBuildr};
use starkbot_core::{Message, Policy, SessionMode, ToolCall, ToolResult};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(crate) const BUILDR_KEY: &str = "bsk_test_fixture_secret_1234567890";
pub(crate) const OPENAI_KEY: &str = "sk-test_fixture_secret_1234567890";

/// An instance with an admin, one bot, live Buildr (the simulator) and OpenAI
/// connections, and the simulator's workspace available as the bot workspace.
pub(crate) struct Exec {
    pub f: Fixture,
    pub fake: FakeBuildr,
    pub admin: Browser,
    pub principal: Principal,
    pub bot: Uuid,
    pub buildr: Uuid,
    pub provider: Uuid,
}

/// The pinned authority of a browser session.
pub(crate) async fn principal_of(f: &Fixture, browser: &Browser) -> Principal {
    let mut connection = f.state.db.reader.acquire().await.unwrap();
    let id = sqlx::query("SELECT id FROM auth_sessions WHERE token_hash=$1")
        .bind(auth::key_hash(&browser.token))
        .fetch_one(&mut *connection)
        .await
        .unwrap()
        .uuid("id")
        .unwrap();
    Principal::resolve(&mut connection, id, "session").await.unwrap().unwrap()
}
pub(crate) fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall { id: id.into(), name: name.into(), arguments }
}
pub(crate) async fn act(runtime: &RunRuntime, call: &ToolCall) -> ToolAction {
    runtime.tool(call, &CancellationToken::new()).await.unwrap()
}
pub(crate) fn result(action: ToolAction) -> ToolResult {
    match action {
        ToolAction::Completed(result) => result,
        ToolAction::AwaitingInput(reason) => panic!("unexpectedly paused: {reason}"),
    }
}
pub(crate) async fn completed(runtime: &RunRuntime, id: &str, name: &str, arguments: Value) -> ToolResult {
    result(act(runtime, &call(id, name, arguments)).await)
}
pub(crate) fn sha(content: &str) -> String {
    format!("{:x}", Sha256::digest(content.as_bytes()))
}

impl Exec {
    pub(crate) async fn new() -> Self {
        let fake = FakeBuildr::start().await;
        let f = Fixture::new(&[("BUILDR_BASE_URL", fake.url.as_str()), ("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
        let admin = f.admin().await;
        let principal = principal_of(&f, &admin).await;
        let (bot, buildr, provider) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let now = db::ts(db::now());
        let mut tx = f.state.db.write().await.unwrap();
        sqlx::query("INSERT INTO bots(id,name,color,created_by,created_at,updated_at) VALUES($1,'Fixture bot','#7c9cff',$2,$3,$3)")
            .bind(db::id(bot)).bind(db::id(principal.user_id)).bind(&now).execute(&mut *tx).await.unwrap();
        for (id, kind, secret, metadata) in [
            (buildr, "buildr", BUILDR_KEY, json!({"origin":fake.url,"owner_subject":"fixture"})),
            (provider, "openai", OPENAI_KEY, json!({"origin":"https://api.openai.com"})),
        ] {
            sqlx::query("INSERT INTO integrations(id,kind,name,secret_ciphertext,metadata,created_by,created_at) VALUES($1,$2,'Fixture connection',$3,$4,$5,$6)")
                .bind(db::id(id)).bind(kind).bind(integrations::encrypt_secret(&f.state, id, kind, secret).unwrap())
                .bind(metadata).bind(db::id(principal.user_id)).bind(&now).execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
        let exec = Self { f, fake, admin, principal, bot, buildr, provider };
        exec.set_policy(Policy::requested()).await;
        exec
    }
    pub(crate) async fn exec(&self, sql: &str, binds: &[&str]) {
        let mut query = sqlx::query(sql);
        for bind in binds {
            query = query.bind(*bind);
        }
        query.execute(&self.f.state.db.writer).await.unwrap();
    }
    pub(crate) async fn set_policy(&self, policy: Policy) {
        self.exec("UPDATE settings SET policy=$1", &[&serde_json::to_string(&policy).unwrap()]).await;
    }
    /// A session of the fixture bot requesting `policy`.
    pub(crate) async fn session(&self, policy: Policy) -> Uuid {
        self.session_of(self.bot, policy).await
    }
    pub(crate) async fn session_of(&self, bot: Uuid, policy: Policy) -> Uuid {
        let id = Uuid::new_v4();
        let now = db::ts(db::now());
        sqlx::query("INSERT INTO sessions(id,bot_id,provider,model,policy,updated_at,created_at) VALUES($1,$2,'openai','test-model',$3,$4,$4)")
            .bind(db::id(id)).bind(db::id(bot)).bind(serde_json::to_value(policy).unwrap()).bind(&now)
            .execute(&self.f.state.db.writer).await.unwrap();
        id
    }
    pub(crate) async fn load_session(&self, session: Uuid) -> starkbot_core::Session {
        let row = sqlx::query("SELECT * FROM sessions WHERE id=$1").bind(db::id(session)).fetch_one(&self.f.state.db.reader).await.unwrap();
        store::session(&row).unwrap()
    }
    /// Records the simulator's workspace as the bot workspace (owned by the fixture Buildr
    /// connection, with its unpublished `app` checkout) and attaches `session` to it.
    pub(crate) async fn bind_workspace(&self, session: Uuid) {
        let (workspace, now) = (self.fake.workspace, db::ts(db::now()));
        let mut tx = self.f.state.db.write().await.unwrap();
        let recorded: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM bot_workspaces WHERE bot_id=$1)")
            .bind(db::id(self.bot)).fetch_one(&mut *tx).await.unwrap();
        if !recorded {
            sqlx::query("INSERT INTO bot_workspaces(bot_id,workspace_id,integration_id,integration_version,created_by_session,created_at) VALUES($1,$2,$3,1,$4,$5)")
                .bind(db::id(self.bot)).bind(db::id(workspace)).bind(db::id(self.buildr)).bind(db::id(session)).bind(&now)
                .execute(&mut *tx).await.unwrap();
            sqlx::query("INSERT INTO bot_workspace_history(workspace_id,bot_id,recorded_at) VALUES($1,$2,$3)")
                .bind(db::id(workspace)).bind(db::id(self.bot)).bind(&now).execute(&mut *tx).await.unwrap();
        }
        sqlx::query("INSERT INTO workspace_checkouts(workspace_id,repo,dir,created_by_session,created_at) VALUES($1,NULL,'app',$2,$3) ON CONFLICT DO NOTHING")
            .bind(db::id(workspace)).bind(db::id(session)).bind(&now).execute(&mut *tx).await.unwrap();
        assert!(store::attach_session_workspace(&mut tx, session, workspace).await.unwrap());
        tx.commit().await.unwrap();
    }
    /// Queues a run of `session` pinned to the admin and the live connections.
    pub(crate) async fn queue(&self, session: Uuid, principal: &Principal) -> Uuid {
        let session = self.load_session(session).await;
        let mut tx = principal.write(&self.f.state).await.unwrap();
        let run = store::insert_run(&mut tx, &session, principal, None).await.unwrap();
        let message = serde_json::to_value(Message::text("user", "hello")).unwrap();
        sqlx::query("INSERT INTO messages(session_id,run_id,user_id,message,created_at) VALUES($1,$2,$3,$4,$5)")
            .bind(db::id(session.id)).bind(db::id(run)).bind(db::id(principal.user_id)).bind(&message).bind(db::ts(db::now()))
            .execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        run
    }
    /// A running run of `session` holding the lease (as a claim would leave it), and its
    /// runtime with the run's pinned connections.
    pub(crate) async fn runtime(&self, session: Uuid) -> (RunRuntime, Uuid) {
        let run = self.queue(session, &self.principal).await;
        (self.claim(session, run).await, run)
    }
    /// Marks the existing run `run` of `session` running under a new scheduler lease
    /// holder and token (a claim, or a resumed run's next claim), and returns its runtime.
    pub(crate) async fn claim(&self, session: Uuid, run: Uuid) -> RunRuntime {
        let holder = Uuid::new_v4();
        let mut tx = self.f.state.db.write().await.unwrap();
        let token: i64 = sqlx::query_scalar("SELECT token+1 FROM scheduler_lease").fetch_one(&mut *tx).await.unwrap();
        sqlx::query("UPDATE runs SET status='running',fence=$2 WHERE id=$1").bind(db::id(run)).bind(token).execute(&mut *tx).await.unwrap();
        store::sync_run_status(&mut tx, run).await.unwrap();
        sqlx::query("UPDATE scheduler_lease SET holder=$1,token=$2,run_id=$3,expires_at=$4")
            .bind(db::id(holder)).bind(token).bind(db::id(run)).bind(db::ts(db::now() + chrono::Duration::minutes(5)))
            .execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        let fence = Fence { db: self.f.state.db.clone(), run_id: run, holder, token };
        self.runtime_for(session, fence).await
    }
    /// A runtime for an existing fence, re-reading the session (mode changes included).
    pub(crate) async fn runtime_for(&self, session: Uuid, fence: Fence) -> RunRuntime {
        let session = self.load_session(session).await;
        let state = integrations::state_for_run(&self.f.state, &session, fence.run_id).await.unwrap();
        assert!(state.executor.is_some(), "the run's pinned Buildr connection configures the executor");
        RunRuntime::new(state, session, fence)
    }
    /// An ended run of `session` (as a holder's last run).
    pub(crate) async fn ended_run(&self, session: Uuid, status: &str) -> Uuid {
        let run = self.queue(session, &self.principal).await;
        self.set_run(run, status).await;
        run
    }
    pub(crate) async fn set_run(&self, run: Uuid, status: &str) {
        let mut tx = self.f.state.db.write().await.unwrap();
        sqlx::query("UPDATE runs SET status=$2 WHERE id=$1").bind(db::id(run)).bind(status).execute(&mut *tx).await.unwrap();
        store::sync_run_status(&mut tx, run).await.unwrap();
        tx.commit().await.unwrap();
    }
    /// Resolves the pending approval of `call_id` as the approval API does.
    pub(crate) async fn resolve(&self, run: Uuid, call_id: &str, approved: bool, note: Option<&str>, by: &Principal) {
        let changed = sqlx::query("UPDATE approvals SET status=$3,note=$4,resolved_by=$5,approver_user_version=$6,approver_credential_id=$7,approver_credential_kind=$8 WHERE run_id=$1 AND call_id=$2 AND status='pending'")
            .bind(db::id(run)).bind(call_id).bind(if approved { "approved" } else { "denied" }).bind(note)
            .bind(db::id(by.user_id)).bind(by.user_version).bind(db::id(by.credential_id)).bind(&by.credential_kind)
            .execute(&self.f.state.db.writer).await.unwrap().rows_affected();
        assert_eq!(changed, 1, "one pending approval for {call_id}");
    }
    /// A signed-in member (any `@example.com` address joins as member).
    pub(crate) async fn member(&self, email: &str) -> (Browser, Principal) {
        let (_, body, browser) = self.f.sign_in(email).await;
        let browser = browser.unwrap_or_else(|| panic!("{body}"));
        let principal = principal_of(&self.f, &browser).await;
        assert_eq!(principal.role, "member");
        (browser, principal)
    }
    pub(crate) async fn lease(&self, dir: &str) -> Option<Uuid> {
        sqlx::query("SELECT lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir=$2")
            .bind(db::id(self.fake.workspace)).bind(dir).fetch_one(&self.f.state.db.reader).await.unwrap()
            .opt_uuid("lease_session_id").unwrap()
    }
    pub(crate) async fn count(&self, sql: &str, run: Uuid) -> i64 {
        sqlx::query_scalar(sql).bind(db::id(run)).fetch_one(&self.f.state.db.reader).await.unwrap()
    }
    /// A single result as JSON: JSON text is parsed, other text becomes a string.
    pub(crate) async fn value(&self, sql: &str, run: Uuid) -> Value {
        let text: Option<String> = sqlx::query_scalar(sql).bind(db::id(run)).fetch_one(&self.f.state.db.reader).await.unwrap();
        text.map_or(Value::Null, |text| serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }
    pub(crate) async fn invocation(&self, run: Uuid, call: &str) -> (String, Value) {
        let row = sqlx::query("SELECT state,COALESCE(result,'null') AS result FROM tool_invocations WHERE run_id=$1 AND call_id=$2")
            .bind(db::id(run)).bind(call).fetch_one(&self.f.state.db.reader).await.unwrap();
        (sqlx::Row::get(&row, "state"), sqlx::Row::get(&row, "result"))
    }
    pub(crate) fn fail(&self, op: &str, status: u16, applied: bool) {
        self.fake.state.lock().unwrap().exec_faults.push(ExecFault { op: op.into(), status, applied });
    }
    pub(crate) fn execs(&self, op: &str) -> usize {
        self.fake.exec_ops().iter().filter(|o| *o == op).count()
    }
    /// A session attached to the bot workspace, requesting every policy permission the
    /// instance grants.
    pub(crate) async fn bound_session(&self) -> Uuid {
        let session = self.session(Policy::requested()).await;
        self.bind_workspace(session).await;
        session
    }
    /// A bound session with `ethereumdegen/reclipr` cloned through its runtime.
    pub(crate) async fn cloned(&self) -> (Uuid, RunRuntime, Uuid) {
        let session = self.bound_session().await;
        let (runtime, run) = self.runtime(session).await;
        let clone = completed(&runtime, "clone", "repo_clone", json!({"repo":"ethereumdegen/reclipr"})).await;
        assert!(!clone.is_error, "{}", clone.content);
        (session, runtime, run)
    }
    /// Another session attached to the workspace holding `dir`'s lease, whose cancelled
    /// run left `call` unresolved with `checkpoint`.
    pub(crate) async fn stale_holder(&self, dir: &str, call: &ToolCall, permission: &str, checkpoint: Value) -> (Uuid, Uuid) {
        let holder = self.bound_session().await;
        let run = self.ended_run(holder, "cancelled").await;
        let value = serde_json::to_value(call).unwrap();
        sqlx::query("INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,checkpoint,fence,created_at) VALUES($1,$2,$3,$4,$5,'indeterminate',$6,1,$7)")
            .bind(db::id(run)).bind(&call.id).bind(&value).bind(store::digest(&value).unwrap()).bind(permission).bind(&checkpoint).bind(db::ts(db::now()))
            .execute(&self.f.state.db.writer).await.unwrap();
        self.exec("UPDATE workspace_checkouts SET lease_session_id=$3 WHERE workspace_id=$1 AND dir=$2", &[&self.fake.workspace.to_string(), dir, &holder.to_string()]).await;
        (holder, run)
    }
    pub(crate) fn dispatching(&self, call: &str, kind: &str) -> Value {
        json!({"tool_call_id":call,"workspace_id":self.fake.workspace,"kind":kind,"phase":"dispatching"})
    }
    pub(crate) async fn settled_events(&self, run: Uuid) -> Vec<Value> {
        sqlx::query_scalar("SELECT data FROM events WHERE run_id=$1 AND kind='file_mutation_settled' ORDER BY id")
            .bind(db::id(run)).fetch_all(&self.f.state.db.reader).await.unwrap()
    }
    pub(crate) async fn unresolved(&self, session: Uuid) -> bool {
        let mut connection = self.f.state.db.reader.acquire().await.unwrap();
        store::has_unresolved(&mut connection, session, None, None).await.unwrap()
    }
}
fn listed<'a>(checkouts: &'a Value, dir: &str) -> &'a Value {
    checkouts.as_array().unwrap().iter().find(|c| c["dir"] == dir).unwrap()
}

#[tokio::test]
async fn fenced_runtime_writes_are_refused_after_the_lease_moves_on() {
    let x = Exec::new().await;
    let session = x.session(Policy::default()).await;
    let (runtime, run) = x.runtime(session).await;
    runtime.save_message(&Message::text("assistant", "first")).await.unwrap();
    runtime.emit("status", json!({"phase":"working"})).await.unwrap();
    let messages = || x.count("SELECT count(*) FROM messages WHERE run_id=$1", run);
    assert_eq!(messages().await, 2, "the user message and the saved one");
    assert_eq!(runtime.load_messages().await.unwrap().len(), 1, "the context carries the saved message");

    // An expired lease fences every write and the tool path.
    x.exec("UPDATE scheduler_lease SET expires_at='2000-01-01T00:00:00.000000Z'", &[]).await;
    let refused = runtime.save_message(&Message::text("assistant", "late")).await.unwrap_err().to_string();
    assert!(refused.contains("lease lost"), "{refused}");
    assert!(runtime.emit("status", json!({})).await.is_err());
    assert!(runtime.tool(&call("t1", "skill", json!({"op":"list"})), &CancellationToken::new()).await.is_err());
    assert!(runtime.steering().await.is_err() && runtime.cancelled().await.is_err());

    // Recovery hands the lease to a new holder and token: the old fence stays refused,
    // and a fence whose token no longer matches the run is refused even on a valid lease.
    let holder = Uuid::new_v4();
    x.exec("UPDATE scheduler_lease SET holder=$1,token=token+1,expires_at=$2", &[&holder.to_string(), &db::ts(db::now() + chrono::Duration::minutes(5))]).await;
    let token: i64 = sqlx::query_scalar("SELECT token FROM scheduler_lease").fetch_one(&x.f.state.db.reader).await.unwrap();
    assert!(runtime.save_message(&Message::text("assistant", "stale")).await.is_err(), "the old holder is fenced");
    let stale = Fence { db: x.f.state.db.clone(), run_id: run, holder, token };
    let error = stale.check().await.unwrap_err().to_string();
    assert!(error.contains("execution fenced"), "the run row still carries the old token: {error}");
    x.exec("UPDATE runs SET fence=$2 WHERE id=$1", &[&run.to_string(), &token.to_string()]).await;
    let recovered = x.runtime_for(session, stale).await;
    recovered.save_message(&Message::text("assistant", "recovered")).await.unwrap();
    assert_eq!(messages().await, 3, "only the current fence wrote");
    let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM events WHERE run_id=$1 ORDER BY id").bind(db::id(run)).fetch_all(&x.f.state.db.reader).await.unwrap();
    assert_eq!(kinds, ["status"]);
}

/// A tool that runs for seconds holds no write transaction: the heartbeat renews the
/// lease in between, so the run keeps its lease and is never cancelled.
#[tokio::test]
async fn a_long_running_tool_does_not_starve_lease_renewal() {
    let x = Exec::new().await;
    let session = x.bound_session().await;
    x.queue(session, &x.principal).await;
    let (claimed, fence) = scheduler::claim(&x.f.state).await.unwrap().expect("the queued run is claimed");
    assert_eq!(claimed.id, session);
    let runtime = x.runtime_for(session, fence.clone()).await;
    let cancel = CancellationToken::new();
    let heartbeat = scheduler::heartbeat(fence.clone(), cancel.clone(), x.f.state.shutdown.clone());
    let expiry = || async { sqlx::query_scalar::<_, String>("SELECT expires_at FROM scheduler_lease").fetch_one(&x.f.state.db.reader).await.unwrap() };
    let before = expiry().await;
    // Sample the lease while the tool runs.
    let sampler = {
        let reader = x.f.state.db.reader.clone();
        tokio::spawn(async move {
            let mut seen = std::collections::BTreeSet::new();
            for _ in 0..12 {
                tokio::time::sleep(Duration::from_millis(400)).await;
                seen.insert(sqlx::query_scalar::<_, String>("SELECT expires_at FROM scheduler_lease").fetch_one(&reader).await.unwrap());
            }
            seen
        })
    };
    let started = std::time::Instant::now();
    let slept = completed(&runtime, "slow", "bash", json!({"repo":"app","cmd":"sleep 5; echo done"})).await;
    assert!(started.elapsed() >= Duration::from_secs(5));
    assert!(!slept.is_error, "{}", slept.content);
    let renewals = sampler.await.unwrap();
    assert!(renewals.len() >= 2, "the lease was renewed while the tool ran: {renewals:?}");
    let after = expiry().await;
    let advanced = chrono::DateTime::parse_from_rfc3339(&after).unwrap() - chrono::DateTime::parse_from_rfc3339(&before).unwrap();
    assert!(advanced >= chrono::Duration::seconds(3), "{before} -> {after}");
    assert!(!cancel.is_cancelled(), "the heartbeat never missed a renewal");
    fence.check().await.unwrap();
    heartbeat.stop().await;
}

/// The worker loop records a run whose pinned funding is gone with an error, and frees
/// the lease through the fenced finish while the heartbeat runs.
#[tokio::test]
async fn the_worker_records_lost_funding_and_frees_the_lease() {
    let x = Exec::new().await;
    let session = x.session(Policy::default()).await;
    let run = x.queue(session, &x.principal).await;
    let (claimed, fence) = scheduler::claim(&x.f.state).await.unwrap().unwrap();
    // The provider connection is replaced after the claim.
    x.exec("UPDATE integrations SET revoked_at=$2,version=version+1 WHERE id=$1", &[&x.provider.to_string(), &db::ts(db::now())]).await;
    worker::drive(x.f.state.clone(), claimed, fence.clone()).await.unwrap();
    let row = sqlx::query("SELECT status,error FROM runs WHERE id=$1").bind(db::id(run)).fetch_one(&x.f.state.db.reader).await.unwrap();
    let (status, error): (String, Option<String>) = (sqlx::Row::get(&row, "status"), sqlx::Row::get(&row, "error"));
    assert_eq!(status, "awaiting_input");
    assert!(error.unwrap().contains("run provider funding is missing, revoked or changed"));
    let lease: Option<String> = sqlx::query_scalar("SELECT expires_at FROM scheduler_lease").fetch_one(&x.f.state.db.reader).await.unwrap();
    assert!(lease.is_none(), "finish freed the lease");
    assert!(fence.check().await.is_err());
}

#[tokio::test]
async fn unconfirmed_writes_and_edits_are_reconciled_and_the_run_continues() {
    let x = Exec::new().await;
    let session = x.bound_session().await;
    let (runtime, run) = x.runtime(session).await;
    let app = x.fake.dir("app");
    // Applied before Buildr's 502: read back as success and never repeated.
    x.fail("write", 502, true);
    let applied = completed(&runtime, "applied", "write", json!({"path":"notes.md","content":"notes\n"})).await;
    assert!(!applied.is_error && applied.content["state"] == "applied", "{}", applied.content);
    // Not applied: dispatched exactly once more.
    x.fail("write", 502, false);
    let retried = completed(&runtime, "retried", "write", json!({"path":"todo.md","content":"todo\n"})).await;
    assert!(!retried.is_error, "{}", retried.content);
    assert_eq!(std::fs::read_to_string(app.join("todo.md")).unwrap(), "todo\n");
    // An edit applied before the 502 is not applied twice.
    x.fail("edit", 502, true);
    let edited = completed(&runtime, "edited", "edit", json!({"path":"notes.md","expected_sha256":sha("notes\n"),"old":"notes","new":"notes\nmore notes"})).await;
    assert!(!edited.is_error && edited.content["state"] == "applied", "{}", edited.content);
    assert_eq!(std::fs::read_to_string(app.join("notes.md")).unwrap(), "notes\nmore notes\n");
    assert_eq!((x.execs("write"), x.execs("edit")), (3, 1));
    // Neither the intended result nor the expected original: an error result the model
    // can act on (re-read), not a cancelled run.
    std::fs::write(app.join("other.md"), "elsewhere\n").unwrap();
    x.fail("write", 502, false);
    let unknown = completed(&runtime, "unknown", "write", json!({"path":"other.md","content":"mine\n"})).await;
    assert!(unknown.is_error && unknown.content["state"] == "unknown", "{}", unknown.content);
    assert!(unknown.content["error"].as_str().unwrap().contains("read the file again"), "{}", unknown.content);
    assert_eq!(x.execs("write"), 4, "an unknown state is never retried");
    for id in ["applied", "retried", "edited", "unknown"] {
        assert_eq!(x.invocation(run, id).await.0, "completed", "{id}");
    }
    // The run continues: a read retries through two 503s.
    x.fail("read", 503, false);
    x.fail("read", 503, false);
    let read = completed(&runtime, "read", "read", json!({"path":"notes.md"})).await;
    assert_eq!(read.content["content"], "notes\nmore notes\n", "{}", read.content);
    assert_eq!(x.count("SELECT count(*) FROM events WHERE run_id=$1 AND kind='error'", run).await, 0, "no indeterminate mutation was recorded");
    // A mutation that cannot be verified is indeterminate and pauses the run.
    x.fail("sh", 502, true);
    assert!(matches!(act(&runtime, &call("shell", "bash", json!({"cmd":"echo hi"}))).await, ToolAction::AwaitingInput(_)));
    assert_eq!(x.invocation(run, "shell").await.0, "indeterminate");
    assert_eq!(x.execs("sh"), 1);
    let code = x.value("SELECT json_extract(data,'$.code') FROM events WHERE run_id=$1 AND kind='error'", run).await;
    assert_eq!(code, "indeterminate_mutation");
    // No new tool runs while it is unreconciled, and it is never repeated.
    match act(&runtime, &call("after", "read", json!({"path":"notes.md"}))).await {
        ToolAction::AwaitingInput(reason) => assert!(reason.contains("not been reconciled"), "{reason}"),
        ToolAction::Completed(result) => panic!("ran past an indeterminate mutation: {}", result.content),
    }
    assert!(matches!(act(&runtime, &call("shell", "bash", json!({"cmd":"echo hi"}))).await, ToolAction::AwaitingInput(_)));
    assert_eq!(x.execs("sh"), 1);
}

#[tokio::test]
async fn dispatch_is_checkpointed_and_an_interrupted_mutation_without_one_pauses() {
    let x = Exec::new().await;
    let session = x.bound_session().await;
    let (runtime, run) = x.runtime(session).await;
    let wrote = completed(&runtime, "w1", "write", json!({"path":"a.md","content":"a\n"})).await;
    assert!(!wrote.is_error, "{}", wrote.content);
    let row = sqlx::query("SELECT state,permission,fence,checkpoint FROM tool_invocations WHERE run_id=$1 AND call_id='w1'")
        .bind(db::id(run)).fetch_one(&x.f.state.db.reader).await.unwrap();
    let (state, permission, fence): (String, String, i64) = (sqlx::Row::get(&row, "state"), sqlx::Row::get(&row, "permission"), sqlx::Row::get(&row, "fence"));
    assert_eq!((state.as_str(), permission.as_str(), fence), ("completed", "write", runtime.fence.token));
    let checkpoint: Option<Value> = sqlx::Row::get(&row, "checkpoint");
    assert_eq!(checkpoint.unwrap()["workspace_id"], json!(x.fake.workspace), "the dispatch checkpoint names the workspace");
    // Replaying a completed call returns its journaled result without dispatching.
    let writes = x.execs("write");
    assert_eq!(completed(&runtime, "w1", "write", json!({"path":"a.md","content":"a\n"})).await.content, wrote.content);
    assert_eq!(x.execs("write"), writes);
    // A reused call id with other arguments is refused.
    assert!(runtime.tool(&call("w1", "write", json!({"path":"b.md","content":"b\n"})), &CancellationToken::new()).await.is_err());
    // A shell call left `started` by a lost worker, with no job checkpoint: it may have
    // run, so it becomes indeterminate and is never repeated.
    let lost = call("lost", "bash", json!({"repo":"app","cmd":"echo lost >> lost.txt"}));
    let value = serde_json::to_value(&lost).unwrap();
    sqlx::query("INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,fence,created_at) VALUES($1,'lost',$2,$3,'shell','started',$4,$5)")
        .bind(db::id(run)).bind(&value).bind(store::digest(&value).unwrap()).bind(runtime.fence.token).bind(db::ts(db::now()))
        .execute(&x.f.state.db.writer).await.unwrap();
    match act(&runtime, &lost).await {
        ToolAction::AwaitingInput(reason) => assert!(reason.contains("may have executed"), "{reason}"),
        ToolAction::Completed(result) => panic!("an interrupted mutation was repeated: {}", result.content),
    }
    assert_eq!(x.invocation(run, "lost").await.0, "indeterminate");
    assert!(!x.fake.dir("app").join("lost.txt").exists());
    assert!(x.unresolved(session).await);
    // Cancelled before dispatch: recorded as such, nothing runs.
    let session2 = x.bound_session().await;
    let (other, run2) = x.runtime(session2).await;
    x.exec("UPDATE runs SET cancel_requested=1 WHERE id=$1", &[&run2.to_string()]).await;
    let cancelled = completed(&other, "c1", "write", json!({"path":"c.md","content":"c\n"})).await;
    assert_eq!((cancelled.is_error, cancelled.disposition.as_deref()), (true, Some("cancelled_before_dispatch")));
    assert!(!x.fake.dir("app").join("c.md").exists());
}

#[tokio::test]
async fn a_reconciliation_interrupted_by_a_restart_resumes_its_read_back() {
    let x = Exec::new().await;
    let session = x.bound_session().await;
    let (runtime, run) = x.runtime(session).await;
    x.exec("UPDATE workspace_checkouts SET lease_session_id=$2 WHERE workspace_id=$1 AND dir='app'", &[&x.fake.workspace.to_string(), &session.to_string()]).await;
    // The previous worker stopped after journaling an unconfirmed dispatch as reconciling.
    let interrupted = call("interrupted", "write", json!({"path":"notes.md","content":"notes\n"}));
    let value = serde_json::to_value(&interrupted).unwrap();
    let checkpoint = json!({"tool_call_id":"interrupted","workspace_id":x.fake.workspace,"kind":"write","phase":"reconciling","may_retry":true,"cause":"HTTP 502: workspace exec failed"});
    sqlx::query("INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,checkpoint,fence,created_at) VALUES($1,'interrupted',$2,$3,'write','started',$4,$5,$6)")
        .bind(db::id(run)).bind(&value).bind(store::digest(&value).unwrap()).bind(&checkpoint).bind(runtime.fence.token).bind(db::ts(db::now()))
        .execute(&x.f.state.db.writer).await.unwrap();
    let resumed = result(act(&runtime, &interrupted).await);
    assert!(!resumed.is_error, "{}", resumed.content);
    assert_eq!(std::fs::read_to_string(x.fake.dir("app").join("notes.md")).unwrap(), "notes\n");
    assert_eq!(x.execs("write"), 1, "dispatched once, as the remaining retry");
    assert_eq!(x.invocation(run, "interrupted").await.0, "completed");
    let saved = x.value("SELECT checkpoint FROM tool_invocations WHERE run_id=$1 AND call_id='interrupted'", run).await;
    assert_eq!(saved["phase"], "completed");
}

#[tokio::test]
async fn a_cancelled_runs_applied_write_is_settled_and_its_changes_are_offered_for_takeover() {
    let x = Exec::new().await;
    let (_, runtime, _) = x.cloned().await;
    // The holder's write got Buildr's 502 but had applied; its run was then cancelled.
    std::fs::write(x.fake.dir("reclipr").join("NOTES.md"), "holder notes\n").unwrap();
    let stale = call("stale-write", "write", json!({"repo":"reclipr","path":"NOTES.md","content":"holder notes\n"}));
    let (holder, stale_run) = x.stale_holder("reclipr", &stale, "write", x.dispatching("stale-write", "write")).await;
    assert!(x.unresolved(holder).await);
    // A write there reads the holder's file back first: applied, so the holder is idle
    // and its uncommitted change is offered for takeover as usual.
    match act(&runtime, &call("mine", "write", json!({"repo":"reclipr","path":"MINE.md","content":"mine\n"}))).await {
        ToolAction::AwaitingInput(_) => {}
        ToolAction::Completed(result) => panic!("the takeover should await approval: {}", result.content),
    }
    let adoption: Value = sqlx::query_scalar("SELECT tool_call FROM approvals WHERE call_id='mine:adopt' AND status='pending'").fetch_one(&x.f.state.db.reader).await.unwrap();
    assert_eq!(adoption["arguments"]["previous"], json!(holder));
    let (state, settled) = x.invocation(stale_run, "stale-write").await;
    assert_eq!((state.as_str(), &settled["disposition"], &settled["content"]["state"], &settled["is_error"]), ("completed", &json!("remote_finished"), &json!("applied"), &json!(false)));
    let events = x.settled_events(stale_run).await;
    assert_eq!(events.len(), 1);
    assert_eq!((&events[0]["by"]["by"], &events[0]["dir"], &events[0]["sha256"]), (&json!("lease_check"), &json!("reclipr"), &json!(sha("holder notes\n"))));
    assert_eq!((x.execs("write"), x.execs("mutation_state")), (0, 1), "read back once, never re-dispatched");
    assert!(!x.unresolved(holder).await);
}

#[tokio::test]
async fn a_cancelled_runs_unapplied_write_is_settled_and_the_clean_lease_is_taken() {
    let x = Exec::new().await;
    let (session, runtime, _) = x.cloned().await;
    let stale = call("stale-write", "write", json!({"path":"NOTES.md","content":"holder notes\n"}));
    let mut checkpoint = x.dispatching("stale-write", "write");
    checkpoint["dir"] = json!("reclipr");
    let (holder, stale_run) = x.stale_holder("reclipr", &stale, "write", checkpoint).await;
    let mine = completed(&runtime, "mine", "write", json!({"repo":"reclipr","path":"MINE.md","content":"mine\n"})).await;
    assert!(!mine.is_error, "{}", mine.content);
    assert_eq!(x.lease("reclipr").await, Some(session), "the idle holder's clean lease moved to the writer");
    let (state, settled) = x.invocation(stale_run, "stale-write").await;
    assert_eq!((state.as_str(), &settled["disposition"], &settled["content"]["state"]), ("completed", &json!("remote_not_started"), &json!("unapplied")));
    assert!(!x.fake.dir("reclipr").join("NOTES.md").exists(), "the stale write is never re-dispatched");
    assert_eq!(x.execs("write"), 1);
    assert_eq!(x.settled_events(stale_run).await.len(), 1);
    assert!(!x.unresolved(holder).await);
}

#[tokio::test]
async fn a_hibernated_workspace_settles_an_ended_runs_write_as_remote_unknown_settled() {
    let x = Exec::new().await;
    let (session, runtime, _) = x.cloned().await;
    let stale = call("stale-write", "write", json!({"repo":"reclipr","path":"NOTES.md","content":"holder notes\n"}));
    let (holder, stale_run) = x.stale_holder("reclipr", &stale, "write", x.dispatching("stale-write", "write")).await;
    // The bot workspace hibernated after the holder's run ended; execs are refused now.
    x.fake.state.lock().unwrap().status = "hibernated".into();
    let listing = completed(&runtime, "list", "repo_list", json!({})).await;
    assert_eq!(listed(&listing.content["checkouts"], "reclipr")["lease"], json!({"session_id":holder,"holder":"idle"}), "{}", listing.content);
    let (state, settled) = x.invocation(stale_run, "stale-write").await;
    assert_eq!((state.as_str(), &settled["disposition"], &settled["content"]["state"], &settled["content"]["sha256"]), ("completed", &json!("remote_unknown_settled"), &json!("unknown"), &Value::Null));
    assert_eq!(settled["content"]["reason"], "workspace hibernated after the run ended");
    let events = x.settled_events(stale_run).await;
    assert_eq!((events.len(), &events[0]["reason"], &events[0]["by"]["by"]), (1, &json!("workspace hibernated after the run ended"), &json!("lease_check")));
    assert!(x.fake.requests_to("POST", "/wake").is_empty(), "settling never wakes the workspace");
    assert_eq!(x.execs("mutation_state"), 0, "no read-back");
    assert!(!x.unresolved(holder).await, "remote_unknown_settled is resolved");
    // Once the user wakes it, the next write there takes the (clean) lease as usual.
    x.fake.state.lock().unwrap().status = "ready".into();
    let mine = completed(&runtime, "mine", "write", json!({"repo":"reclipr","path":"MINE.md","content":"mine\n"})).await;
    assert!(!mine.is_error, "{}", mine.content);
    assert_eq!(x.lease("reclipr").await, Some(session));
}

#[tokio::test]
async fn an_unresolved_remote_build_job_stays_unreconciled_and_blocking() {
    let x = Exec::new().await;
    let (_, runtime, _) = x.cloned().await;
    let build = call("stale-build", "build", json!({"repo":"reclipr","cmd":"cargo build"}));
    let checkpoint = json!({"tool_call_id":"stale-build","workspace_id":x.fake.workspace,"job_id":Uuid::new_v4(),"kind":"build","phase":"polling"});
    let (holder, stale_run) = x.stale_holder("reclipr", &build, "shell", checkpoint).await;
    let listing = completed(&runtime, "list", "repo_list", json!({})).await;
    assert_eq!(listed(&listing.content["checkouts"], "reclipr")["lease"], json!({"session_id":holder,"holder":"unreconciled","run_id":stale_run}));
    let message = listing.content["message"].as_str().unwrap();
    assert!(message.contains(&format!("ethereumdegen/reclipr (session {holder}, run {stale_run})")) && message.contains("use Resolve on its run") && message.contains("Release lease"), "{message}");
    let shell = completed(&runtime, "shell", "bash", json!({"repo":"app","cmd":"true"})).await;
    let refusal = shell.content["error"].as_str().unwrap();
    assert!(shell.is_error && refusal.contains(&format!("unresolved remote operations in run {stale_run}")) && refusal.contains("use Resolve on its run") && refusal.contains("not Buildr's"), "{refusal}");
    assert_eq!(x.invocation(stale_run, "stale-build").await.0, "indeterminate", "a remote job is never settled by a file read-back");
    assert!(x.settled_events(stale_run).await.is_empty());
    assert_eq!(x.execs("mutation_state"), 0);
}

#[tokio::test]
async fn exact_action_approvals_bind_a_digest_expire_and_record_denials() {
    let x = Exec::new().await;
    // The instance grants nothing: every shell call needs an exact-action approval.
    x.set_policy(Policy::default()).await;
    let session = x.bound_session().await;
    let (runtime, run) = x.runtime(session).await;
    let b1 = call("b1", "bash", json!({"repo":"app","cmd":"echo one > one.txt"}));
    match act(&runtime, &b1).await {
        ToolAction::AwaitingInput(reason) => assert!(reason.contains("exact-action approval"), "{reason}"),
        ToolAction::Completed(result) => panic!("ran without approval: {}", result.content),
    }
    let row = sqlx::query("SELECT status,digest,binding,expires_at FROM approvals WHERE run_id=$1 AND call_id='b1'").bind(db::id(run)).fetch_one(&x.f.state.db.reader).await.unwrap();
    let binding: Value = sqlx::Row::get(&row, "binding");
    assert_eq!((&binding["workspace_id"], &binding["user_id"], &binding["provider_integration_id"]), (&json!(x.fake.workspace), &json!(x.principal.user_id), &json!(x.provider)));
    let digest: String = sqlx::Row::get(&row, "digest");
    assert_eq!(digest, store::digest(&json!({"call":b1,"binding":binding})).unwrap(), "the approval binds the exact call and its binding");
    let expires = row.time("expires_at").unwrap() - db::now();
    assert!(expires > chrono::Duration::minutes(29) && expires <= chrono::Duration::minutes(30));
    assert_eq!(x.value("SELECT json_extract(data,'$.permission') FROM events WHERE run_id=$1 AND kind='approval_requested'", run).await, "shell");
    // Asking again waits on the same approval.
    assert!(matches!(act(&runtime, &b1).await, ToolAction::AwaitingInput(_)));
    assert_eq!(x.count("SELECT count(*) FROM approvals WHERE run_id=$1", run).await, 1);
    assert!(!x.fake.dir("app").join("one.txt").exists(), "nothing runs before approval");

    x.resolve(run, "b1", true, None, &x.principal).await;
    let ran = result(act(&runtime, &b1).await);
    assert!(!ran.is_error, "{}", ran.content);
    assert!(x.fake.dir("app").join("one.txt").exists());
    assert_eq!(x.value("SELECT status FROM approvals WHERE run_id=$1 AND call_id='b1'", run).await, "consumed");

    // Denied with a note: an error result carrying the note; the decision stays durable.
    let b2 = call("b2", "bash", json!({"repo":"app","cmd":"echo two > two.txt"}));
    assert!(matches!(act(&runtime, &b2).await, ToolAction::AwaitingInput(_)));
    x.resolve(run, "b2", false, Some("not now"), &x.principal).await;
    let denied = result(act(&runtime, &b2).await);
    assert!(denied.is_error && denied.content["error"].as_str().unwrap().contains("Owner note: not now"), "{}", denied.content);
    assert_eq!(x.value("SELECT status FROM approvals WHERE run_id=$1 AND call_id='b2'", run).await, "denied");
    assert!(!x.fake.dir("app").join("two.txt").exists());

    // Approved too late: expired, never executed.
    let b3 = call("b3", "bash", json!({"repo":"app","cmd":"echo three > three.txt"}));
    assert!(matches!(act(&runtime, &b3).await, ToolAction::AwaitingInput(_)));
    x.resolve(run, "b3", true, None, &x.principal).await;
    x.exec("UPDATE approvals SET expires_at='2000-01-01T00:00:00.000000Z' WHERE call_id='b3'", &[]).await;
    let expired = result(act(&runtime, &b3).await);
    assert!(expired.is_error && expired.content["error"].as_str().unwrap().contains("approval expired"), "{}", expired.content);
    assert_eq!(x.value("SELECT status FROM approvals WHERE run_id=$1 AND call_id='b3'", run).await, "expired");

    // An approver who lost control authority (demoted to viewer) no longer counts.
    let (_, member) = x.member("reviewer@example.com").await;
    let b4 = call("b4", "bash", json!({"repo":"app","cmd":"echo four > four.txt"}));
    assert!(matches!(act(&runtime, &b4).await, ToolAction::AwaitingInput(_)));
    x.resolve(run, "b4", true, None, &member).await;
    x.exec("UPDATE users SET role='viewer',version=version+1 WHERE id=$1", &[&member.user_id.to_string()]).await;
    let revoked = result(act(&runtime, &b4).await);
    assert!(revoked.is_error, "{}", revoked.content);
    assert_eq!(x.value("SELECT status FROM approvals WHERE run_id=$1 AND call_id='b4'", run).await, "expired");

    // A digest that no longer matches the call and its binding is refused.
    let b5 = call("b5", "bash", json!({"repo":"app","cmd":"echo five > five.txt"}));
    assert!(matches!(act(&runtime, &b5).await, ToolAction::AwaitingInput(_)));
    x.resolve(run, "b5", true, None, &x.principal).await;
    x.exec("UPDATE approvals SET digest=$1 WHERE call_id='b5'", &[&"0".repeat(64)]).await;
    assert!(result(act(&runtime, &b5).await).is_error);
    for file in ["three.txt", "four.txt", "five.txt"] {
        assert!(!x.fake.dir("app").join(file).exists(), "{file}");
    }
}

async fn pending(x: &Exec, run: Uuid, id: &str) -> bool {
    x.count(&format!("SELECT count(*) FROM approvals WHERE run_id=$1 AND call_id='{id}' AND status='pending'"), run).await == 1
}
/// Turns auto mode on as `by`'s standing approval, or off (as the session API does).
async fn set_auto(x: &Exec, session: Uuid, by: Option<&Principal>) {
    match by {
        Some(by) => sqlx::query("UPDATE sessions SET auto_approve=1,auto_approved_by=$2,auto_approver_user_version=$3,auto_approver_credential_id=$4,auto_approver_credential_kind=$5 WHERE id=$1")
            .bind(db::id(session)).bind(db::id(by.user_id)).bind(by.user_version).bind(db::id(by.credential_id)).bind(by.credential_kind.clone())
            .execute(&x.f.state.db.writer).await.unwrap(),
        None => sqlx::query("UPDATE sessions SET auto_approve=0,auto_approved_by=NULL,auto_approver_user_version=NULL,auto_approver_credential_id=NULL,auto_approver_credential_kind=NULL WHERE id=$1")
            .bind(db::id(session)).execute(&x.f.state.db.writer).await.unwrap(),
    };
}

#[tokio::test]
async fn auto_mode_runs_requested_permissions_as_the_enablers_standing_approval() {
    let x = Exec::new().await;
    x.set_policy(Policy::default()).await;
    let session = x.bound_session().await;
    let (runtime, run) = x.runtime(session).await;
    let write = |id: &str, path: &str| call(id, "write", json!({"repo":"app","path":path,"content":"x\n"}));
    // Off: the write waits for an exact-action approval.
    assert!(matches!(act(&runtime, &write("asked", "asked.txt")).await, ToolAction::AwaitingInput(_)));
    assert!(pending(&x, run, "asked").await);
    // On (enabled by a member): later writes run without approval, attributed to them.
    let (_, member) = x.member("enabler@example.com").await;
    set_auto(&x, session, Some(&member)).await;
    assert!(!result(act(&runtime, &write("auto", "auto.txt")).await).is_error);
    assert!(x.fake.dir("app").join("auto.txt").exists());
    assert!(!pending(&x, run, "auto").await);
    let event = x.value("SELECT data FROM events WHERE run_id=$1 AND kind='tool_auto_approved'", run).await;
    assert_eq!((&event["tool_call_id"], &event["permission"], &event["approved_by"]), (&json!("auto"), &json!("write"), &json!(member.user_id)));
    // A request made before auto mode still needs its human decision.
    assert!(matches!(act(&runtime, &write("asked", "asked.txt")).await, ToolAction::AwaitingInput(_)));
    // Revoking the enabler's credential ends the standing approval.
    x.exec("UPDATE auth_sessions SET revoked_at=$2 WHERE id=$1", &[&member.credential_id.to_string(), &db::ts(db::now())]).await;
    assert!(matches!(act(&runtime, &write("revoked", "revoked.txt")).await, ToolAction::AwaitingInput(_)));
    assert!(!x.fake.dir("app").join("revoked.txt").exists());
    // Re-enabled by a current member, then turned off: asking resumes.
    set_auto(&x, session, Some(&x.principal)).await;
    assert!(matches!(act(&runtime, &write("again", "again.txt")).await, ToolAction::Completed(_)));
    set_auto(&x, session, None).await;
    assert!(matches!(act(&runtime, &write("off", "off.txt")).await, ToolAction::AwaitingInput(_)));
    assert!(!x.fake.dir("app").join("off.txt").exists());
    // Auto mode only covers permissions the session requested.
    x.set_run(run, "succeeded").await;
    x.exec("UPDATE sessions SET policy=$2 WHERE id=$1", &[&session.to_string(), &serde_json::to_string(&Policy { allow_write: false, ..Policy::requested() }).unwrap()]).await;
    set_auto(&x, session, Some(&x.principal)).await;
    let (narrowed, run) = x.runtime(session).await;
    assert!(matches!(act(&narrowed, &write("unrequested", "unrequested.txt")).await, ToolAction::AwaitingInput(_)));
    assert_eq!(x.count("SELECT count(*) FROM approvals WHERE run_id=$1 AND status='pending'", run).await, 1);
}

#[tokio::test]
async fn plan_mode_is_read_only_until_its_plan_is_approved() {
    let x = Exec::new().await;
    let plan_call = || call("plan_1", "propose_plan", json!({"title":"Add a Development section","body":"## Goal\nDocument build and test.\n## Changes per file\n- README.md"}));
    let session = x.session(Policy::requested()).await;
    x.exec("UPDATE sessions SET mode='plan' WHERE id=$1", &[&session.to_string()]).await;
    let (runtime, run) = x.runtime(session).await;
    for forced in [call("w1", "write", json!({"path":"README.md","content":"x"})), call("b1", "bash", json!({"cmd":"ls"}))] {
        let refused = result(act(&runtime, &forced).await);
        assert!(refused.is_error && refused.content["error"].as_str().unwrap().contains("Plan mode is read-only"));
    }
    assert_eq!(x.count("SELECT count(*) FROM tool_invocations WHERE run_id=$1", run).await, 0);
    assert!(matches!(act(&runtime, &plan_call()).await, ToolAction::AwaitingInput(_)));
    let expires = x.value("SELECT expires_at FROM approvals WHERE run_id=$1 AND call_id='plan_1'", run).await;
    let wait = chrono::DateTime::parse_from_rfc3339(expires.as_str().unwrap()).unwrap().with_timezone(&chrono::Utc) - db::now();
    assert!(wait > chrono::Duration::hours(167), "plan reviews wait 7 days: {wait}");
    assert_eq!(x.value("SELECT json_extract(data,'$.permission') FROM events WHERE run_id=$1 AND kind='approval_requested'", run).await, "planapproval");

    // Approval ends plan mode (as the approval API does); the resumed run keeps the
    // pending propose_plan dispatchable to consume it.
    x.resolve(run, "plan_1", true, None, &x.principal).await;
    x.exec("UPDATE sessions SET mode='default' WHERE id=$1", &[&session.to_string()]).await;
    let resumed = x.runtime_for(session, runtime.fence.clone()).await;
    let tools = worker::run_tools(&resumed.fence, true, resumed.session.mode).await.unwrap();
    assert!(tools.iter().any(|t| t.name == "write") && tools.iter().any(|t| t.name == "propose_plan"));
    let approved = result(act(&resumed, &plan_call()).await);
    assert_eq!((approved.is_error, &approved.content["approved"], &approved.content["title"]), (false, &json!(true), &json!("Add a Development section")));
    assert_eq!(x.value("SELECT status FROM approvals WHERE run_id=$1 AND call_id='plan_1'", run).await, "consumed");
    let tools = worker::run_tools(&resumed.fence, true, SessionMode::Default).await.unwrap();
    assert!(!tools.iter().any(|t| t.name == "propose_plan"));
    let outside = result(act(&resumed, &call("plan_2", "propose_plan", json!({"title":"Again","body":"x"}))).await);
    assert!(outside.is_error);
    assert_eq!(x.count("SELECT count(*) FROM approvals WHERE run_id=$1 AND call_id='plan_2'", run).await, 0);

    // A rejected plan returns the reviewer's note and stays in plan mode.
    let session = x.session(Policy::requested()).await;
    x.exec("UPDATE sessions SET mode='plan' WHERE id=$1", &[&session.to_string()]).await;
    let (runtime, run) = x.runtime(session).await;
    assert!(matches!(act(&runtime, &plan_call()).await, ToolAction::AwaitingInput(_)));
    x.resolve(run, "plan_1", false, Some("Also cover the release checklist"), &x.principal).await;
    let rejected = result(act(&runtime, &plan_call()).await);
    let error = rejected.content["error"].as_str().unwrap();
    assert!(rejected.is_error && error.contains("Plan rejected by user: Also cover the release checklist") && error.contains("propose_plan again"), "{error}");
}

#[tokio::test]
async fn bot_workspaces_are_never_recorded_twice_and_sessions_bind_only_their_bots() {
    let x = Exec::new().await;
    let other_bot = Uuid::new_v4();
    x.exec("INSERT INTO bots(id,name,color,created_at,updated_at) VALUES($1,'Other','#000000',$2,$2)", &[&other_bot.to_string(), &db::ts(db::now())]).await;
    let (a, b) = (x.session(Policy::requested()).await, x.session_of(other_bot, Policy::requested()).await);
    let run = x.ended_run(a, "succeeded").await;
    let (first, second, third) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let mut tx = x.f.state.db.write().await.unwrap();
    store::record_bot_workspace(&mut tx, x.bot, first, a, run).await.unwrap();
    assert!(store::attach_session_workspace(&mut tx, a, first).await.unwrap());
    let error = store::attach_session_workspace(&mut tx, b, first).await.unwrap_err().to_string();
    assert!(error.contains("its bot's workspace"), "another bot's session never binds it: {error}");
    // Replacement: the old workspace is retired into history; the session moves on.
    store::record_bot_workspace(&mut tx, x.bot, second, a, run).await.unwrap();
    let error = store::attach_session_workspace(&mut tx, a, first).await.unwrap_err().to_string();
    assert!(error.contains("its bot's workspace"), "a replaced workspace cannot be bound: {error}");
    assert!(store::attach_session_workspace(&mut tx, a, second).await.unwrap());
    let error = store::record_bot_workspace(&mut tx, x.bot, first, a, run).await.unwrap_err().to_string();
    assert!(error.contains("never recorded again"), "{error}");
    let other_run = sqlx::query("SELECT id FROM runs WHERE session_id=$1").bind(db::id(a)).fetch_one(&mut *tx).await.unwrap().uuid("id").unwrap();
    assert!(store::record_bot_workspace(&mut tx, other_bot, first, b, other_run).await.is_err(), "nor by another bot");
    // A session still bound to its bot's live workspace is not moved by another bot's.
    store::record_bot_workspace(&mut tx, other_bot, third, b, other_run).await.unwrap();
    assert!(store::attach_session_workspace(&mut tx, b, third).await.unwrap());
    let history: i64 = sqlx::query_scalar("SELECT count(*) FROM bot_workspace_history").fetch_one(&mut *tx).await.unwrap();
    assert_eq!(history, 3);
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn provisioning_needs_approval_while_attaching_to_the_bot_workspace_does_not() {
    let x = Exec::new().await;
    x.set_policy(Policy { allow_write: true, allow_shell: true, ..Policy::default() }).await;
    let (a, b) = (x.session(Policy::requested()).await, x.session(Policy::requested()).await);
    // No bot workspace yet: creating one is a provisioning decision.
    let (runtime, run) = x.runtime(a).await;
    assert!(matches!(act(&runtime, &call("create", "workspace_create", json!({}))).await, ToolAction::AwaitingInput(_)));
    let target = x.value("SELECT json_extract(binding,'$.target') FROM approvals WHERE run_id=$1", run).await;
    assert_eq!(target, json!({"bot_workspace":null}));
    assert!(x.fake.requests_to("POST", "/api/v1/workspaces").is_empty());
    x.set_run(run, "cancelled").await;
    // With the bot workspace recorded, another session attaches without approval.
    x.bind_workspace(a).await;
    let (runtime, run) = x.runtime(b).await;
    let attached = completed(&runtime, "attach", "workspace_create", json!({"name":"anything"})).await;
    assert!(!attached.is_error && attached.content["attached"] == true, "{}", attached.content);
    assert_eq!(x.count("SELECT count(*) FROM approvals WHERE run_id=$1", run).await, 0);
    let bound = x.load_session(b).await.workspace_id;
    assert_eq!(bound, Some(x.fake.workspace));
    assert!(x.fake.requests_to("POST", "/api/v1/workspaces").is_empty(), "attaching never provisions");
}

#[test]
fn tool_results_and_dispositions_classify_unresolved_effects() {
    for resolved in ["remote_finished", "remote_not_started", "cancelled_before_dispatch", "blocked_dependency", "remote_unknown_settled"] {
        assert!(!store::unresolved_disposition(Some(resolved)), "{resolved}");
    }
    assert!(store::unresolved_disposition(Some("interrupted_remote_unknown")));
    let result = ToolResult { content: json!({}), is_error: true, remote_job_id: Some("job".into()), disposition: Some("remote_unknown_settled".into()) };
    assert!(store::unresolved_result(&result), "a remote job is only resolved by its own finish");
}
