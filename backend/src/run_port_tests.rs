//! The run loop's authority and durability on SQLite (ported from the Postgres suite):
//! streamed secrets are redacted; journaled results replay without dispatch; shutdown
//! and malformed job polls keep known jobs recoverable; new effects re-check the
//! initiator, approver and pinned connections while truthful cleanup is still recorded;
//! runs pin their exact funding; a conversation needs no repository reads and coding
//! waits for provisioning approval; turn admission and member revocation serialize.
use crate::{
    api_tests::id,
    auth::Principal,
    auth_tests::Auth,
    db,
    exec_tests::{BUILDR_KEY, Exec, OPENAI_KEY, act, call, result},
    integrations,
    runtime::RunRuntime,
    scheduler, store, worker,
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use starkbot_agent::{AgentConfig, Runtime, ToolAction};
use starkbot_core::{Message, Policy, RunStatus, SessionMode, ToolCall, ToolResult};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Changes a member's role or disabled flag through the team API, as an admin would.
async fn change_member(x: &Exec, user: Uuid, change: Value) {
    x.ok("PATCH", &format!("/api/v3/members/{user}"), Auth::Browser(&x.admin), Some(change), StatusCode::OK).await;
}
/// Journals `call` on `run` as `started` with `checkpoint`, as an interrupted worker leaves it.
async fn started(x: &Exec, run: Uuid, call: &ToolCall, permission: &str, checkpoint: Value) {
    let value = serde_json::to_value(call).unwrap();
    sqlx::query("INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,checkpoint,fence,created_at) VALUES($1,$2,$3,$4,$5,'started',$6,1,$7)")
        .bind(db::id(run)).bind(&call.id).bind(&value).bind(store::digest(&value).unwrap()).bind(permission).bind(&checkpoint).bind(db::ts(db::now()))
        .execute(&x.f.state.db.writer).await.unwrap();
}
/// A loopback OpenAI Responses endpoint that completes every request with `output`.
async fn provider_stub(output: Value) -> (String, tokio::task::JoinHandle<()>) {
    let completion = json!({"type":"response.completed","response":{"status":"completed","output":output,"usage":{"input_tokens":1,"output_tokens":1}}});
    let router = axum::Router::new().route(
        "/responses",
        axum::routing::post(move || {
            let completion = completion.clone();
            async move { ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], format!("data: {completion}\n\n")) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    (origin, tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }))
}
/// Runs the agent loop of `runtime` against a provider stub answering with `output`.
async fn agent_turn(runtime: &RunRuntime, output: Value) -> starkbot_agent::RunOutcome {
    let (origin, server) = provider_stub(output).await;
    let mut provider = runtime.state.config.provider("openai", "test-model").unwrap();
    provider.base_url = origin;
    let config = AgentConfig { provider, instructions: "Answer the user, or request workspace_create for coding.".into(), max_turns: 4, context_bytes: 262_144 };
    let tools = worker::tools_for_run(runtime.state.executor.is_some(), SessionMode::Default);
    let outcome = starkbot_agent::run(&config, runtime, &tools, &CancellationToken::new()).await.unwrap();
    server.abort();
    outcome
}
fn reply(text: &str) -> Value {
    json!([{"type":"message","id":"reply","role":"assistant","content":[{"type":"output_text","text":text}]}])
}

#[tokio::test]
async fn streamed_secrets_are_redacted_even_when_split_across_deltas() {
    let x = Exec::new().await;
    let session = x.session(Policy::default()).await;
    let (runtime, run) = x.runtime(session).await;
    let trace = format!("/api/v3/bots/{}/runs/{run}/trace", x.bot);
    runtime.emit("text_delta", json!({"text":format!("keys {OPENAI_KEY} and {BUILDR_KEY} done")})).await.unwrap();
    runtime.flush_text().await.unwrap();
    let streamed = x.ok("GET", &trace, Auth::Browser(&x.admin), None, StatusCode::OK).await.to_string();
    assert!(!streamed.contains("fixture_secret") && streamed.contains("[REDACTED]"), "{streamed}");
    // A key split across provider deltas is held back until its token ends.
    for piece in ["sk-test_", "fixture_secret_", "1234567890 "] {
        runtime.emit("text_delta", json!({"text":piece})).await.unwrap();
    }
    runtime.flush_text().await.unwrap();
    let streamed = x.ok("GET", &trace, Auth::Browser(&x.admin), None, StatusCode::OK).await.to_string();
    assert!(!streamed.contains("fixture_secret") && !streamed.contains("1234567890"), "{streamed}");
}

#[tokio::test]
async fn a_completed_checkpoint_replays_without_dispatch_and_child_calls_journal_as_task_events() {
    let x = Exec::new().await;
    let session = x.bound_session().await;
    let (runtime, run) = x.runtime(session).await;
    let cached = call("parent:child:cached-read", "read", json!({"path":"cached.txt"}));
    let saved = ToolResult::success(json!({"text":"previously checkpointed evidence"}));
    started(&x, run, &cached, "read", json!({"tool_call_id":cached.id,"phase":"completed","workspace_id":null,"result":saved})).await;
    let replayed = result(act(&runtime, &cached).await);
    assert_eq!(replayed.content["text"], "previously checkpointed evidence");
    assert_eq!(x.execs("read"), 0, "a completed checkpoint is never dispatched again");
    let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM events WHERE run_id=$1 AND json_extract(data,'$.tool_call_id')=$2 ORDER BY id")
        .bind(db::id(run)).bind(&cached.id).fetch_all(&x.f.state.db.reader).await.unwrap();
    assert_eq!(kinds, ["task_tool_start", "task_tool_result"]);
    assert_eq!(x.invocation(run, &cached.id).await.0, "completed");
}

#[tokio::test]
async fn server_shutdown_keeps_a_polled_job_recoverable_and_records_no_cancellation() {
    let x = Exec::new().await;
    let session = x.bound_session().await;
    let (runtime, run) = x.runtime(session).await;
    let job = Uuid::new_v4();
    let build = call("restart-job", "build", json!({"repo":"app","cmd":"cargo build"}));
    started(&x, run, &build, "shell", json!({"tool_call_id":build.id,"workspace_id":x.fake.workspace,"job_id":job,"kind":"build","phase":"polling"})).await;
    x.f.state.shutdown.cancel();
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(runtime.tool(&build, &cancelled).await.is_err(), "shutdown leaves the call pending");
    let (state, saved) = x.invocation(run, &build.id).await;
    assert_eq!((state.as_str(), saved), ("started", Value::Null));
    let checkpoint = x.value("SELECT checkpoint FROM tool_invocations WHERE run_id=$1 AND call_id='restart-job'", run).await;
    assert_eq!((&checkpoint["job_id"], &checkpoint["phase"]), (&json!(job), &json!("polling")), "the same call recovers the same job");
    assert_eq!(x.count("SELECT count(*) FROM messages WHERE run_id=$1 AND json_extract(message,'$.tool_call_id')='restart-job'", run).await, 0, "no user-cancellation result is saved");
    let mut partial = Message::text("assistant", "interrupted response");
    partial.provider_data = Some(json!({"incomplete":true,"cancelled":true}));
    assert!(runtime.save_message(&partial).await.is_err());
    assert_eq!(x.count("SELECT count(*) FROM messages WHERE run_id=$1 AND json_extract(message,'$.provider_data.incomplete')", run).await, 0);
}

#[tokio::test]
async fn a_malformed_job_poll_keeps_the_known_job_recoverable() {
    let x = Exec::new().await;
    let session = x.bound_session().await;
    let (runtime, run) = x.runtime(session).await;
    let job = Uuid::new_v4();
    x.fake.state.lock().unwrap().runs.push(json!({"id":job,"workspace_id":x.fake.workspace,"status":"unexpected_remote_state"}));
    let build = call("poll-job", "build", json!({"repo":"app","cmd":"cargo build"}));
    started(&x, run, &build, "shell", json!({"tool_call_id":build.id,"workspace_id":x.fake.workspace,"job_id":job,"kind":"build","phase":"polling"})).await;
    assert!(matches!(act(&runtime, &build).await, ToolAction::AwaitingInput(_)));
    let (state, saved) = x.invocation(run, &build.id).await;
    assert_eq!((state.as_str(), saved), ("started", Value::Null), "an unreadable poll never becomes a result");
    let checkpoint = x.value("SELECT checkpoint FROM tool_invocations WHERE run_id=$1 AND call_id='poll-job'", run).await;
    assert_eq!(checkpoint["job_id"], json!(job));
}

#[tokio::test]
async fn new_effects_recheck_the_initiator_and_connections_but_truthful_cleanup_is_still_recorded() {
    let x = Exec::new().await;
    // A member's run loses authority when the member is downgraded mid-flight, and a
    // later promotion does not restore it: authority is pinned at the queuing version.
    let (_, member) = x.member("initiator@example.com").await;
    let session = x.session(Policy::default()).await;
    let run = x.queue(session, &member).await;
    let (_, fence) = scheduler::claim(&x.f.state).await.unwrap().expect("the member's run is claimed");
    assert_eq!(fence.run_id, run);
    let runtime = x.runtime_for(session, fence).await;
    runtime.authorize_effect().await.unwrap();
    change_member(&x, member.user_id, json!({"role":"viewer"})).await;
    let refused = runtime.authorize_effect().await.unwrap_err().to_string();
    assert!(refused.contains("revoked"), "{refused}");
    assert!(runtime.cancelled().await.unwrap(), "the run reads as cancelled");
    let error = runtime.tool(&call("after-downgrade", "skill", json!({"op":"list"})), &CancellationToken::new()).await.err().expect("refused").to_string();
    assert!(error.contains("revoked"), "{error}");
    runtime.emit("cleanup_observation", json!({"remote_exit_observed":true})).await.unwrap();
    assert_eq!(x.count("SELECT count(*) FROM events WHERE run_id=$1 AND kind='cleanup_observation'", run).await, 1, "known results stay recordable");
    change_member(&x, member.user_id, json!({"role":"member"})).await;
    assert!(runtime.authorize_effect().await.is_err());

    // The admin's run: a revoked credential, then a revoked provider connection.
    let session = x.session(Policy::default()).await;
    let (runtime, run) = x.runtime(session).await;
    runtime.authorize_effect().await.unwrap();
    let credential = x.principal.credential_id.to_string();
    x.exec("UPDATE auth_sessions SET revoked_at=$2 WHERE id=$1", &[&credential, &db::ts(db::now())]).await;
    assert!(runtime.authorize_effect().await.is_err());
    x.exec("UPDATE auth_sessions SET revoked_at=NULL WHERE id=$1", &[&credential]).await;
    runtime.authorize_effect().await.unwrap();
    x.exec("UPDATE integrations SET revoked_at=$2 WHERE id=$1", &[&x.provider.to_string(), &db::ts(db::now())]).await;
    assert!(runtime.authorize_effect().await.is_err());
    runtime.emit("cleanup_observation", json!({"provider_request_already_finished":true})).await.unwrap();
    assert_eq!(x.count("SELECT count(*) FROM events WHERE run_id=$1 AND kind='cleanup_observation'", run).await, 1);
    // Revocation never weakens the execution fence for cleanup.
    x.exec("UPDATE scheduler_lease SET token=token+1", &[]).await;
    assert!(runtime.emit("cleanup_observation", json!({"stale_worker":true})).await.is_err());
}

#[tokio::test]
async fn an_approval_is_consumed_only_while_its_approver_and_the_initiator_hold_authority() {
    let x = Exec::new().await;
    x.set_policy(Policy::default()).await;
    let session = x.bound_session().await;
    let (runtime, run) = x.runtime(session).await;
    let (approver_browser, approver) = x.member("approver@example.com").await;
    let write = call("approved-write", "write", json!({"repo":"app","path":"app.txt","content":"approved exact content\n"}));
    assert!(matches!(act(&runtime, &write).await, ToolAction::AwaitingInput(_)));
    x.set_run(run, "awaiting_input").await;
    let approval = x.value("SELECT id FROM approvals WHERE run_id=$1", run).await;
    let resolve = format!("/api/v3/bots/{}/approvals/{}/resolve", x.bot, approval.as_str().unwrap());
    let resumed = x.ok("POST", &resolve, Auth::Browser(&approver_browser), Some(json!({"approved":true})), StatusCode::OK).await;
    assert_eq!(resumed["status"], "queued");
    // The run resumes under the same fence; the approver was downgraded in between.
    x.set_run(run, "running").await;
    change_member(&x, approver.user_id, json!({"role":"viewer"})).await;
    let refused = result(act(&runtime, &write).await);
    assert!(refused.is_error, "{}", refused.content);
    assert!(!x.fake.dir("app").join("app.txt").exists());
    assert_eq!(x.value("SELECT status FROM approvals WHERE run_id=$1", run).await, "expired");
    assert_eq!(
        x.count("SELECT count(*) FROM tool_invocations WHERE run_id=$1 AND call_id='approved-write' AND state='completed' AND checkpoint IS NULL", run).await,
        1,
        "an explicit refusal, never a dispatch"
    );
    assert_eq!(x.count("SELECT count(*) FROM events WHERE run_id=$1 AND kind='tool_result' AND json_extract(data,'$.tool_call_id')='approved-write'", run).await, 1);
    // The initiator's credential is revoked: no new effect and no new tool.
    x.exec("UPDATE auth_sessions SET revoked_at=$2 WHERE id=$1", &[&x.principal.credential_id.to_string(), &db::ts(db::now())]).await;
    assert!(runtime.authorize_effect().await.is_err());
    let fresh = call("fresh-write", "write", json!({"repo":"app","path":"fresh.txt","content":"x\n"}));
    assert!(runtime.tool(&fresh, &CancellationToken::new()).await.is_err());
    assert!(!x.fake.dir("app").join("fresh.txt").exists());
}

#[tokio::test]
async fn a_conversation_needs_no_repository_reads_and_coding_waits_for_provisioning_approval() {
    let x = Exec::new().await;
    x.set_policy(Policy::default()).await;
    for coding in [false, true] {
        let session = x.session(Policy::requested()).await;
        let (runtime, run) = x.runtime(session).await;
        let output = if coding {
            json!([{"type":"function_call","call_id":"create_app","name":"workspace_create","arguments":"{\"name\":\"App\"}"}])
        } else {
            reply("Hello! How can I help?")
        };
        let outcome = agent_turn(&runtime, output).await;
        assert_eq!(x.count("SELECT count(*) FROM tool_invocations WHERE run_id=$1 AND json_extract(call,'$.name')='read'", run).await, 0, "unbound sessions bootstrap no reads");
        if coding {
            assert_eq!(outcome.status, RunStatus::AwaitingInput);
            assert_eq!(x.value("SELECT json_extract(tool_call,'$.name') FROM approvals WHERE run_id=$1 AND status='pending'", run).await, "workspace_create");
            assert_eq!(x.load_session(session).await.workspace_id, None, "approval precedes provisioning");
            assert!(x.fake.requests_to("POST", "/api/v1/workspaces").is_empty());
        } else {
            assert_eq!((outcome.status, outcome.final_text.as_str()), (RunStatus::Succeeded, "Hello! How can I help?"));
        }
        x.set_run(run, if coding { "awaiting_input" } else { "succeeded" }).await;
    }
}

#[tokio::test]
async fn runs_pin_their_exact_funding_and_never_adopt_replacement_connections() {
    let x = &Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let sessions = format!("/api/v3/bots/{}/sessions", x.bot);
    let now = || db::ts(db::now());
    let revoke = |id: Uuid| async move { x.exec("UPDATE integrations SET revoked_at=$2 WHERE id=$1", &[&id.to_string(), &now()]).await };
    let restore = |id: Uuid| async move { x.exec("UPDATE integrations SET revoked_at=NULL WHERE id=$1", &[&id.to_string()]).await };
    let send = |text: &'static str| {
        let sessions = sessions.clone();
        async move {
            let created = x.ok("POST", &sessions, admin, Some(json!({"provider":"openai","model":"test-model"})), StatusCode::CREATED).await;
            let session = id(&created, "id");
            let accepted = x.ok("POST", &format!("{sessions}/{session}/messages"), admin, Some(json!({"message":text})), StatusCode::ACCEPTED).await;
            (session, id(&accepted, "run_id"))
        }
    };
    let replace = |kind: &'static str, secret: &'static str, metadata: Value| async move {
        let replacement = Uuid::new_v4();
        sqlx::query("INSERT INTO integrations(id,kind,name,secret_ciphertext,metadata,created_by,created_at) VALUES($1,$2,'Replacement',$3,$4,$5,$6)")
            .bind(db::id(replacement)).bind(kind).bind(integrations::encrypt_secret(&x.f.state, replacement, kind, secret).unwrap())
            .bind(metadata).bind(db::id(x.principal.user_id)).bind(now())
            .execute(&x.f.state.db.writer).await.unwrap();
    };

    // Without Buildr a run is funded by the provider alone: conversation works, remote
    // tools pause with an actionable message, and Buildr coming back is not adopted.
    revoke(x.buildr).await;
    let (_, run) = send("conversation without remote tools").await;
    let funding = sqlx::query("SELECT integration_id,integration_version,provider_integration_id,provider_integration_version FROM runs WHERE id=$1")
        .bind(db::id(run)).fetch_one(&x.f.state.db.reader).await.unwrap();
    use sqlx::Row;
    assert_eq!(
        (funding.get::<Option<String>, _>(0), funding.get::<Option<i64>, _>(1), funding.get::<Option<String>, _>(2), funding.get::<Option<i64>, _>(3)),
        (None, None, Some(x.provider.to_string()), Some(1))
    );
    let (claimed, fence) = scheduler::claim(&x.f.state).await.unwrap().unwrap();
    let scoped = integrations::state_for_run(&x.f.state, &claimed, run).await.unwrap();
    assert!(scoped.executor.is_none() && scoped.buildr.is_none());
    let runtime = RunRuntime::new(scoped, claimed.clone(), fence);
    runtime.authorize_effect().await.unwrap();
    let outcome = agent_turn(&runtime, reply("Conversation reached inference without remote compute.")).await;
    assert_eq!((outcome.status, outcome.final_text.as_str()), (RunStatus::Succeeded, "Conversation reached inference without remote compute."));
    assert_eq!(x.count("SELECT count(*) FROM tool_invocations WHERE run_id=$1", run).await, 0);
    match act(&runtime, &call("limits", "buildr_limits", json!({}))).await {
        ToolAction::AwaitingInput(message) => assert!(message.contains("Buildr connection") && message.contains("no host command"), "{message}"),
        ToolAction::Completed(result) => panic!("a missing remote dependency must pause: {}", result.content),
    }
    restore(x.buildr).await;
    assert!(integrations::state_for_run(&x.f.state, &claimed, run).await.unwrap().executor.is_none(), "recovery never adopts new funding");

    // A Buildr-funded run: observation survives a provider revocation; replacements are
    // used by new turns only.
    let (session, funded) = send("pin available funding").await;
    assert_eq!(x.value("SELECT integration_id FROM runs WHERE id=$1", funded).await, json!(x.buildr.to_string()));
    let record = x.load_session(session).await;
    revoke(x.provider).await;
    assert!(integrations::state_for_remote_run(&x.f.state, &record, funded).await.unwrap().buildr.is_some());
    assert!(integrations::state_for_run(&x.f.state, &record, funded).await.is_err());
    restore(x.provider).await;
    revoke(x.buildr).await;
    replace("buildr", "bsk_test_replacement_secret_1234567890", json!({"origin":x.fake.url,"owner_subject":"fixture"})).await;
    assert!(integrations::state_for_session(&x.f.state, &record).await.unwrap().executor.is_some(), "new turns use the live connection");
    assert!(integrations::state_for_run(&x.f.state, &record, funded).await.is_err(), "the run keeps its revoked Buildr binding");
    assert!(integrations::state_for_remote_run(&x.f.state, &record, funded).await.is_err(), "reconciliation never adopts a replacement");
    revoke(x.provider).await;
    replace("openai", "sk-test_replacement_secret_1234567890", json!({"origin":"https://api.openai.com"})).await;
    let mut connection = x.f.state.db.reader.acquire().await.unwrap();
    assert!(!store::run_authorized(&mut connection, run).await.unwrap(), "a revoked provider is never substituted");
    drop(connection);
    assert!(integrations::state_for_run(&x.f.state, &claimed, run).await.is_err());
}

#[tokio::test]
async fn turn_admission_and_member_disable_serialize_and_an_admitted_turn_loses_authority() {
    let x = Exec::new().await;
    let sessions = format!("/api/v3/bots/{}/sessions", x.bot);
    let created = x.ok("POST", &sessions, Auth::Browser(&x.admin), Some(json!({"provider":"openai","model":"test-model"})), StatusCode::CREATED).await;
    let messages = format!("{sessions}/{}/messages", created["id"].as_str().unwrap());
    let (browser, member): (_, Principal) = x.member("racer@example.com").await;
    let member_path = format!("/api/v3/members/{}", member.user_id);
    // Admission and disable race; both finish and the single writer orders them.
    let (admitted, disabled) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(
            x.api("POST", &messages, Auth::Browser(&browser), Some(json!({"message":"racing turn"}))),
            x.api("PATCH", &member_path, Auth::Browser(&x.admin), Some(json!({"disabled":true}))),
        )
    })
    .await
    .expect("admission and revocation both finish");
    assert_eq!(disabled.0, StatusCode::OK, "{}", disabled.1);
    match admitted.0 {
        StatusCode::ACCEPTED => {
            // Admitted first: the turn exists but no longer holds authority, and the
            // scheduler cancels it instead of running it.
            let run = id(&admitted.1, "run_id");
            let mut connection = x.f.state.db.reader.acquire().await.unwrap();
            assert!(!store::run_authorized(&mut connection, run).await.unwrap());
            drop(connection);
            assert!(scheduler::claim(&x.f.state).await.unwrap().is_none());
            assert_eq!(x.value("SELECT status FROM runs WHERE id=$1", run).await, "cancelled");
        }
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => assert_eq!(x.f.count("SELECT count(*) FROM runs").await, 0),
        other => panic!("unexpected admission outcome {other}: {}", admitted.1),
    }
    // The disabled member's browser session is gone.
    assert_eq!(x.api("GET", &sessions, Auth::Browser(&browser), None).await.0, StatusCode::UNAUTHORIZED);
}
