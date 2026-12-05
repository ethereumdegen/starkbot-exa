//! Agent Chat consumer behavior over HTTP on SQLite (ported from the Postgres suite):
//! session defaults and the model binding, queued inputs (idempotent, attributed,
//! promoted once, never resurrected, refused when their contributor lost authority),
//! root input admission across recovery and resume, approvals (steering waits, denials
//! are durable, expiry and binding changes), ended runs' interrupted calls, workspace
//! release, run replay, todo lists, plan reviews, skill invocations, read positions, and
//! reconciling a known remote job before release.
use crate::{
    api_tests::id,
    auth_tests::{Auth, Browser},
    db,
    exec_tests::{Exec, OPENAI_KEY, act, call},
    model_catalog::{DEFAULT_MODEL, DEFAULT_PROVIDER},
    scheduler,
};
use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use serde_json::{Value, json};
use starkbot_agent::{RunOutcome, Runtime, ToolAction};
use starkbot_core::{Message, Policy, RunStatus, ToolResult};
use tower::ServiceExt;
use uuid::Uuid;

const EXPIRED: &str = "2000-01-01T00:00:00.000000Z";

fn sessions(x: &Exec) -> String {
    format!("/api/v3/bots/{}/sessions", x.bot)
}
fn run_path(x: &Exec, run: Uuid) -> String {
    format!("/api/v3/bots/{}/runs/{run}", x.bot)
}
/// A session of the fixture bot created over HTTP by the admin.
async fn create(x: &Exec) -> Uuid {
    let created = x.ok("POST", &sessions(x), Auth::Browser(&x.admin), Some(json!({"provider":"openai","model":"test-model"})), StatusCode::CREATED).await;
    id(&created, "id")
}
/// Sends `message` as `by`; returns the queued run.
async fn send(x: &Exec, session: Uuid, by: &Browser, message: Value) -> Uuid {
    let accepted = x.ok("POST", &format!("{}/{session}/messages", sessions(x)), Auth::Browser(by), Some(message), StatusCode::ACCEPTED).await;
    id(&accepted, "run_id")
}
async fn change_member(x: &Exec, user: Uuid, change: Value) {
    x.ok("PATCH", &format!("/api/v3/members/{user}"), Auth::Browser(&x.admin), Some(change), StatusCode::OK).await;
}
async fn expire_lease(x: &Exec) {
    x.exec("UPDATE scheduler_lease SET expires_at=$1", &[EXPIRED]).await;
}
fn done() -> anyhow::Result<RunOutcome> {
    Ok(RunOutcome { status: RunStatus::Succeeded, final_text: "done".into(), error: None })
}
async fn context(x: &Exec, session: Uuid) -> Vec<Value> {
    let context: Option<String> = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1").bind(db::id(session)).fetch_one(&x.f.state.db.reader).await.unwrap();
    context.map_or_else(Vec::new, |c| serde_json::from_str(&c).unwrap())
}
fn user_message(text: &str, user: Uuid) -> Value {
    let mut message = Message::text("user", text);
    message.user_id = Some(user);
    serde_json::to_value(message).unwrap()
}
/// Appends an assistant message calling `call` to the transcript and provider context.
async fn assistant_called(x: &Exec, session: Uuid, run: Uuid, call: &starkbot_core::ToolCall) {
    let mut assistant = Message::text("assistant", "");
    assistant.tool_calls.push(call.clone());
    append(x, session, run, &serde_json::to_value(assistant).unwrap()).await;
}
async fn append(x: &Exec, session: Uuid, run: Uuid, message: &Value) {
    sqlx::query("INSERT INTO messages(session_id,run_id,message,created_at) VALUES($1,$2,$3,$4)")
        .bind(db::id(session)).bind(db::id(run)).bind(message).bind(db::ts(db::now()))
        .execute(&x.f.state.db.writer).await.unwrap();
    sqlx::query("UPDATE sessions SET context=json_insert(COALESCE(context,'[]'),'$[#]',json($2)) WHERE id=$1")
        .bind(db::id(session)).bind(message).execute(&x.f.state.db.writer).await.unwrap();
}
async fn journal(x: &Exec, run: Uuid, call: &starkbot_core::ToolCall, permission: &str, state: &str, checkpoint: Option<Value>, result: Option<Value>) {
    let value = serde_json::to_value(call).unwrap();
    sqlx::query("INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,checkpoint,result,fence,created_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,1,$9)")
        .bind(db::id(run)).bind(&call.id).bind(&value).bind(crate::store::digest(&value).unwrap()).bind(permission).bind(state).bind(checkpoint).bind(result).bind(db::ts(db::now()))
        .execute(&x.f.state.db.writer).await.unwrap();
}
/// The tool result message of `call` in `run`'s transcript.
async fn tool_message(x: &Exec, run: Uuid, call: &str) -> Value {
    let text: String = sqlx::query_scalar("SELECT message FROM messages WHERE run_id=$1 AND json_extract(message,'$.tool_call_id')=$2")
        .bind(db::id(run)).bind(call).fetch_one(&x.f.state.db.reader).await.unwrap();
    serde_json::from_str(&text).unwrap()
}
/// The raw server-sent event stream of a run, read to its end.
async fn replay(x: &Exec, path: &str) -> String {
    let request = Request::get(path).header(header::COOKIE, format!("starkbot_session={}", x.admin.token)).body(Body::empty()).unwrap();
    let response = x.f.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = tokio::time::timeout(std::time::Duration::from_secs(10), axum::body::to_bytes(response.into_body(), 1 << 20))
        .await
        .expect("the replay of an ended run ends")
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn sessions_default_to_the_catalog_model_and_refuse_bad_or_pinned_bindings() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let sessions = sessions(&x);
    for input in [json!({}), json!({"provider":null,"model":null})] {
        let created = x.ok("POST", &sessions, admin, Some(input), StatusCode::CREATED).await;
        assert_eq!((&created["provider"], &created["model"]), (&json!(DEFAULT_PROVIDER), &json!(DEFAULT_MODEL)));
        assert!(created["workspace_id"].is_null());
        assert_eq!(created["policy"], serde_json::to_value(Policy::requested()).unwrap());
    }
    for input in [
        json!({"provider":"openai","model":"x".repeat(129)}),
        json!({"provider":"openai"}),
        json!({"model":"test-model"}),
        json!({"provider":"other","model":"test-model"}),
        json!({"provider":"openai","model":"bad model"}),
        json!({"provider":"openai","model":"sk-test_credential_1234567890"}),
    ] {
        let (status, body) = x.api("POST", &sessions, admin, Some(input.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{input}: {body}");
        assert!(!body.to_string().contains("credential_1234567890"));
    }
    // A session pins no repository, branch, workspace or other bot.
    for (field, value) in [("repo", json!("test/app")), ("branch", json!("main")), ("workspace_id", json!(Uuid::new_v4())), ("bot_id", json!(Uuid::new_v4()))] {
        let mut input = json!({"provider":"openai","model":"test-model"});
        input[field] = value;
        assert_eq!(x.api("POST", &sessions, admin, Some(input)).await.0, StatusCode::UNPROCESSABLE_ENTITY, "{field}");
    }
    assert_eq!(x.f.count("SELECT count(*) FROM sessions").await, 2);
    // Sessions and read states page with `after` and `limit`.
    for (endpoint, key) in [(sessions.clone(), "id"), (format!("{sessions}/read-state"), "session_id")] {
        let first = x.ok("GET", &format!("{endpoint}?limit=1"), admin, None, StatusCode::OK).await;
        assert_eq!(first.as_array().unwrap().len(), 1);
        let after = first[0][key].as_str().unwrap();
        let next = x.ok("GET", &format!("{endpoint}?limit=1&after={after}"), admin, None, StatusCode::OK).await;
        assert_eq!(next.as_array().unwrap().len(), 1);
        assert_ne!(next[0][key], first[0][key]);
        let last = next[0][key].as_str().unwrap();
        assert_eq!(x.ok("GET", &format!("{endpoint}?after={last}"), admin, None, StatusCode::OK).await, json!([]));
    }
}

#[tokio::test]
async fn the_model_changes_only_before_the_first_run_and_refused_bindings_are_never_published() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let created = x.ok("POST", &sessions(&x), admin, Some(json!({})), StatusCode::CREATED).await;
    let session = id(&created, "id");
    let path = format!("{}/{session}", sessions(&x));
    let head = x.ok("GET", &format!("{path}/read"), admin, None, StatusCode::OK).await["head"].clone();
    for input in [
        json!({"provider":"openai"}),
        json!({"model":"test"}),
        json!({"provider":"other","model":"test"}),
        json!({"provider":"openai","model":"bad model"}),
        json!({"provider":"openai","model":"sk-test_credential_1234567890"}),
    ] {
        let (status, body) = x.api("PATCH", &path, admin, Some(input.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{input}: {body}");
        assert!(!body.to_string().contains("credential_1234567890"));
    }
    assert_eq!(x.api("PATCH", &path, admin, Some(json!({"bot_id":Uuid::new_v4()}))).await.0, StatusCode::UNPROCESSABLE_ENTITY, "a session never moves to another bot");
    let unchanged = x.ok("GET", &path, admin, None, StatusCode::OK).await;
    assert_eq!((&unchanged["provider"], &unchanged["model"]), (&json!(DEFAULT_PROVIDER), &json!(DEFAULT_MODEL)));
    assert_eq!(x.ok("GET", &format!("{path}/read"), admin, None, StatusCode::OK).await["head"], head, "refused bindings publish nothing");

    // Before the first run the binding changes freely; afterwards never, even once the run ended.
    for (provider, model) in [("openai", "test-model"), ("anthropic", "other-model"), ("openai", "test-model")] {
        let changed = x.ok("PATCH", &path, admin, Some(json!({"provider":provider,"model":model})), StatusCode::OK).await;
        assert_eq!((&changed["provider"], &changed["model"]), (&json!(provider), &json!(model)));
    }
    let run = send(&x, session, &x.admin, json!({"message":"configure then send"})).await;
    assert_eq!(x.api("PATCH", &path, admin, Some(json!({"provider":"openai","model":"new-model"}))).await.0, StatusCode::CONFLICT);
    x.ok("POST", &format!("{}/cancel", run_path(&x, run)), admin, None, StatusCode::OK).await;
    assert_eq!(x.api("PATCH", &path, admin, Some(json!({"provider":"anthropic","model":"another-model"}))).await.0, StatusCode::CONFLICT);
    let locked = x.ok("GET", &path, admin, None, StatusCode::OK).await;
    assert_eq!((&locked["provider"], &locked["model"]), (&json!("openai"), &json!("test-model")));

    // Consumed provider context locks it too, and is never rewritten.
    let consumed = create(&x).await;
    let stored = r#"[{"role":"assistant","text":"consumed context"}]"#;
    x.exec("UPDATE sessions SET context=$2 WHERE id=$1", &[&consumed.to_string(), stored]).await;
    let consumed_path = format!("{}/{consumed}", sessions(&x));
    assert_eq!(x.api("PATCH", &consumed_path, admin, Some(json!({"provider":"anthropic","model":"other-model"}))).await.0, StatusCode::CONFLICT);
    assert_eq!(context(&x, consumed).await, serde_json::from_str::<Vec<Value>>(stored).unwrap());

    // A session without a model starts no run until one is chosen.
    let unset = create(&x).await;
    x.exec("UPDATE sessions SET provider=NULL,model=NULL WHERE id=$1", &[&unset.to_string()]).await;
    let unset_path = format!("{}/{unset}", sessions(&x));
    let read = x.ok("GET", &unset_path, admin, None, StatusCode::OK).await;
    assert!(read["provider"].is_null() && read["model"].is_null());
    assert_eq!(x.api("POST", &format!("{unset_path}/messages"), admin, Some(json!({"message":"hi"}))).await.0, StatusCode::BAD_REQUEST);
    x.ok("PATCH", &unset_path, admin, Some(json!({"provider":"openai","model":DEFAULT_MODEL})), StatusCode::OK).await;
    send(&x, unset, &x.admin, json!({"message":"hi"})).await;
}

#[tokio::test]
async fn queued_inputs_are_idempotent_attributed_promoted_once_and_never_resurrected() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let session = create(&x).await;
    let base = format!("{}/{session}", sessions(&x));
    let command = Uuid::new_v4();
    let turn = json!({"message":"active turn","command_id":command});
    let first = x.ok("POST", &format!("{base}/messages"), admin, Some(turn.clone()), StatusCode::ACCEPTED).await;
    assert_eq!(x.ok("POST", &format!("{base}/messages"), admin, Some(turn), StatusCode::ACCEPTED).await, first, "a lost acknowledgement is retried safely");
    let run = id(&first, "run_id");
    let next = Uuid::new_v4();
    let text = "queued confidential next turn";
    let payload = json!({"message":text,"command_id":next});
    let inputs = format!("{base}/inputs");
    let queued = x.ok("POST", &inputs, admin, Some(payload.clone()), StatusCode::ACCEPTED).await;
    assert_eq!(queued["user_id"], json!(x.principal.user_id));
    assert_eq!(x.ok("POST", &inputs, admin, Some(payload.clone()), StatusCode::ACCEPTED).await, queued);
    // A command id belongs to one input: other text, or a turn under it, is refused.
    assert_eq!(x.api("POST", &inputs, admin, Some(json!({"message":"different","command_id":next}))).await.0, StatusCode::CONFLICT);
    assert_eq!(x.api("POST", &inputs, admin, Some(json!({"message":"active turn","command_id":command}))).await.0, StatusCode::CONFLICT);
    assert_eq!(x.api("POST", &format!("{base}/messages"), admin, Some(payload.clone())).await.0, StatusCode::CONFLICT);
    let viewer = x.viewer().await;
    assert_eq!(x.ok("GET", &inputs, Auth::Browser(&viewer), None, StatusCode::OK).await.as_array().unwrap().len(), 1);
    assert_eq!(x.api("DELETE", &format!("{inputs}/{}", queued["id"].as_str().unwrap()), Auth::Browser(&viewer), None).await.0, StatusCode::FORBIDDEN);
    // Queued text joins neither the transcript nor the provider context.
    assert!(!serde_json::to_string(&context(&x, session).await).unwrap().contains(text));
    let mentions = || x.count("SELECT count(*) FROM messages WHERE session_id=$1 AND json_extract(message,'$.text')='queued confidential next turn'", session);
    assert_eq!(mentions().await, 0);
    assert_eq!(x.count("SELECT count(*) FROM runs WHERE session_id=$1", session).await, 1);

    // The active turn never consumes its successor; once it ends the input is promoted.
    let pending = || x.count("SELECT count(*) FROM pending_inputs WHERE session_id=$1 AND status='pending'", session);
    let (_, active) = scheduler::claim(&x.f.state).await.unwrap().unwrap();
    assert_eq!(active.run_id, run);
    assert_eq!(pending().await, 1);
    scheduler::finish(&x.f.state, session, &active, done(), false).await.unwrap();
    let (claimed, promoted) = scheduler::claim(&x.f.state).await.unwrap().unwrap();
    assert_eq!(claimed.id, session);
    assert_ne!(promoted.run_id, run);
    assert_eq!(pending().await, 0);
    let consumed = sqlx::query("SELECT status,run_id FROM pending_inputs WHERE id=$1").bind(queued["id"].as_str().unwrap()).fetch_one(&x.f.state.db.reader).await.unwrap();
    use sqlx::Row;
    assert_eq!((consumed.get::<String, _>("status"), consumed.get::<String, _>("run_id")), ("consumed".into(), promoted.run_id.to_string()));
    let in_context = || x.count("SELECT count(*) FROM sessions s,json_each(s.context) c WHERE s.id=$1 AND json_extract(c.value,'$.text')='queued confidential next turn'", session);
    assert_eq!((mentions().await, in_context().await), (1, 1));
    // Recovery takes the same run with a new token and admits the input only once.
    assert!(scheduler::claim(&x.f.state).await.unwrap().is_none());
    expire_lease(&x).await;
    let (_, recovered) = scheduler::claim(&x.f.state).await.unwrap().unwrap();
    assert_eq!(recovered.run_id, promoted.run_id);
    assert!(recovered.token > promoted.token && promoted.check().await.is_err());
    assert_eq!((mentions().await, in_context().await), (1, 1));
    assert_eq!(x.ok("POST", &inputs, admin, Some(payload), StatusCode::ACCEPTED).await, queued, "a consumed command replays its input");
    assert_eq!(x.count("SELECT count(*) FROM runs WHERE session_id=$1", session).await, 2);

    // A withdrawn input stays withdrawn when its command is retried.
    let withdrawn = json!({"message":"withdrawn turn","command_id":Uuid::new_v4()});
    let queued = x.ok("POST", &inputs, admin, Some(withdrawn.clone()), StatusCode::ACCEPTED).await;
    x.ok("DELETE", &format!("{inputs}/{}", queued["id"].as_str().unwrap()), admin, None, StatusCode::NO_CONTENT).await;
    assert_eq!(x.ok("POST", &inputs, admin, Some(withdrawn), StatusCode::ACCEPTED).await, queued);
    assert_eq!(pending().await, 0);
    assert_eq!(x.ok("GET", &inputs, admin, None, StatusCode::OK).await, json!([]));
}

#[tokio::test]
async fn inputs_of_contributors_who_lost_authority_never_run_and_unresolved_effects_hold_the_queue() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let (contributor_browser, contributor) = x.member("contributor@example.com").await;
    let session = create(&x).await;
    let inputs = format!("{}/{session}/inputs", sessions(&x));
    let root = send(&x, session, &x.admin, json!({"message":"root turn"})).await;
    let queued = x.ok("POST", &inputs, Auth::Browser(&contributor_browser), Some(json!({"message":"contributor next turn"})), StatusCode::ACCEPTED).await;
    change_member(&x, contributor.user_id, json!({"role":"viewer"})).await;
    x.set_run(root, "succeeded").await;
    assert!(scheduler::claim(&x.f.state).await.unwrap().is_none(), "the downgraded contributor's input is not promoted");
    assert_eq!(x.value("SELECT status FROM pending_inputs WHERE id=$1", id(&queued, "id")).await, "rejected");
    assert_eq!(x.count("SELECT count(*) FROM runs WHERE user_id=$1", contributor.user_id).await, 0);
    assert_eq!(x.count("SELECT count(*) FROM messages WHERE session_id=$1 AND json_extract(message,'$.text') LIKE '%contributor next turn%'", session).await, 0);

    // An unknown remote outcome holds every follow-up.
    journal(&x, root, &call("unknown-effect", "write", json!({"path":"a","content":"must not repeat"})), "write", "indeterminate", None, None).await;
    let held = x.ok("POST", &inputs, admin, Some(json!({"message":"do not cross the unknown effect"})), StatusCode::ACCEPTED).await;
    assert!(scheduler::claim(&x.f.state).await.unwrap().is_none());
    assert_eq!(x.count("SELECT count(*) FROM runs WHERE session_id=$1", session).await, 1);
    assert_eq!(x.value("SELECT status FROM pending_inputs WHERE id=$1", id(&held, "id")).await, "pending");
    assert!(!serde_json::to_string(&context(&x, session).await).unwrap().contains("do not cross"));
}

#[tokio::test]
async fn an_unclaimed_turn_of_a_revoked_or_cancelled_contributor_never_reaches_the_next_context() {
    for revoked in [true, false] {
        let x = Exec::new().await;
        let (contributor_browser, contributor) = x.member("contributor@example.com").await;
        let session = create(&x).await;
        let discarded_text = "unclaimed contributor instruction stays audit-only";
        let accepted_text = "authorized owner follow-up";
        let discarded = send(&x, session, &contributor_browser, json!({"message":discarded_text,"command_id":Uuid::new_v4()})).await;
        x.ok("POST", &format!("{}/{session}/inputs", sessions(&x)), Auth::Browser(&x.admin), Some(json!({"message":accepted_text})), StatusCode::ACCEPTED).await;
        if revoked {
            change_member(&x, contributor.user_id, json!({"role":"viewer"})).await;
            assert!(scheduler::claim(&x.f.state).await.unwrap().is_none(), "the revoked turn is cancelled, not run");
        } else {
            x.ok("POST", &format!("{}/cancel", run_path(&x, discarded)), Auth::Browser(&x.admin), None, StatusCode::OK).await;
        }
        let state = sqlx::query("SELECT status,fence FROM runs WHERE id=$1").bind(db::id(discarded)).fetch_one(&x.f.state.db.reader).await.unwrap();
        use sqlx::Row;
        assert_eq!((state.get::<String, _>("status"), state.get::<i64, _>("fence")), ("cancelled".into(), 0), "never claimed");

        let (_, first) = scheduler::claim(&x.f.state).await.unwrap().expect("the owner's input runs");
        assert_ne!(first.run_id, discarded);
        let expected = user_message(accepted_text, x.principal.user_id);
        let runtime = x.runtime_for(session, first.clone()).await;
        assert_eq!(serde_json::to_value(runtime.load_messages().await.unwrap()).unwrap(), json!([expected]), "revoked={revoked}");
        let audit: Vec<(String, String)> = sqlx::query_as("SELECT run_id,message FROM messages WHERE session_id=$1 ORDER BY id")
            .bind(db::id(session)).fetch_all(&x.f.state.db.reader).await.unwrap();
        let audit: Vec<(String, Value)> = audit.into_iter().map(|(run, message)| (run, serde_json::from_str(&message).unwrap())).collect();
        assert_eq!(audit, [(discarded.to_string(), user_message(discarded_text, contributor.user_id)), (first.run_id.to_string(), expected.clone())], "attributed audit, each saved once");
        assert_eq!(x.count("SELECT count(*) FROM events WHERE run_id=$1 AND kind='message'", first.run_id).await, 1);
        expire_lease(&x).await;
        let (_, recovered) = scheduler::claim(&x.f.state).await.unwrap().unwrap();
        assert_eq!(recovered.run_id, first.run_id);
        assert!(recovered.token > first.token && first.check().await.is_err());
        let runtime = x.runtime_for(session, recovered).await;
        assert_eq!(serde_json::to_value(runtime.load_messages().await.unwrap()).unwrap(), json!([expected]), "recovery admits the root input once");
    }
}

#[tokio::test]
async fn an_authorized_root_input_is_admitted_once_across_recovery_and_resume() {
    let x = Exec::new().await;
    let session = create(&x).await;
    let root = "authorized root input";
    let run = send(&x, session, &x.admin, json!({"message":root})).await;
    let expected_root = user_message(root, x.principal.user_id);
    let loaded = |fence| async { serde_json::to_value(x.runtime_for(session, fence).await.load_messages().await.unwrap()).unwrap() };
    let (_, first) = scheduler::claim(&x.f.state).await.unwrap().unwrap();
    assert_eq!(loaded(first.clone()).await, json!([expected_root]));
    // Paused, the lease lost, then resumed by steering.
    x.set_run(run, "awaiting_input").await;
    expire_lease(&x).await;
    let steered = x.ok("POST", &format!("{}/steer", run_path(&x, run)), Auth::Browser(&x.admin), Some(json!({"message":"authorized steering after pause","command_id":Uuid::new_v4()})), StatusCode::ACCEPTED).await;
    assert_eq!(steered["status"], "queued");
    let (_, resumed) = scheduler::claim(&x.f.state).await.unwrap().unwrap();
    assert_eq!(resumed.run_id, run);
    assert!(resumed.token > first.token);
    let runtime = x.runtime_for(session, resumed.clone()).await;
    assert_eq!(serde_json::to_value(runtime.load_messages().await.unwrap()).unwrap(), json!([expected_root]), "steering is consumed by the loop, not by the claim");
    let steering = runtime.steering().await.unwrap();
    assert_eq!(steering.len(), 1);
    assert_eq!((steering[0].text.as_str(), steering[0].user_id), ("authorized steering after pause", Some(x.principal.user_id)));
    assert!(runtime.steering().await.unwrap().is_empty());
    let expected = json!([expected_root, serde_json::to_value(&steering[0]).unwrap()]);
    assert_eq!(serde_json::to_value(runtime.load_messages().await.unwrap()).unwrap(), expected);
    expire_lease(&x).await;
    let (_, recovered) = scheduler::claim(&x.f.state).await.unwrap().unwrap();
    assert_eq!(recovered.run_id, run);
    assert!(resumed.check().await.is_err());
    assert_eq!(loaded(recovered).await, expected);
    assert_eq!(x.count("SELECT count(*) FROM messages WHERE run_id=$1 AND json_extract(message,'$.text')='authorized root input'", run).await, 1);
}

#[tokio::test]
async fn approvals_hold_steering_deny_durably_and_expire_or_refuse_a_changed_binding() {
    let x = Exec::new().await;
    x.set_policy(Policy::default()).await;
    let admin = Auth::Browser(&x.admin);
    let viewer = x.viewer().await;
    let session = create(&x).await;
    let run = send(&x, session, &x.admin, json!({"message":"change file"})).await;
    let write = call("write-1", "write", json!({"path":"src/app.txt","content":"changed"}));
    x.pause_for_approval(session, run, &write).await;
    let approval = x.ok("GET", &format!("{}/approvals", run_path(&x, run)), admin, None, StatusCode::OK).await[0]["id"].as_str().unwrap().to_owned();
    let resolve = format!("/api/v3/bots/{}/approvals/{approval}/resolve", x.bot);
    assert_eq!(x.api("POST", &format!("{}/steer", run_path(&x, run)), admin, Some(json!({"message":"skip approval"}))).await.0, StatusCode::CONFLICT, "steering cannot bypass a pending approval");
    assert_eq!(x.api("POST", &resolve, Auth::Browser(&viewer), Some(json!({"approved":false}))).await.0, StatusCode::FORBIDDEN);
    let denied = x.ok("POST", &resolve, admin, Some(json!({"approved":false})), StatusCode::OK).await;
    assert_eq!((&denied["id"], &denied["status"]), (&json!(run), &json!("queued")), "the same run resumes");
    let result = tool_message(&x, run, "write-1").await;
    assert_eq!(result["is_error"], true);
    assert_eq!(x.invocation(run, "write-1").await.0, "completed");
    assert_eq!(x.api("POST", &resolve, admin, Some(json!({"approved":true}))).await.0, StatusCode::CONFLICT);
    x.ok("POST", &format!("{}/cancel", run_path(&x, run)), admin, None, StatusCode::OK).await;

    // Requested with no workspace bound: binding one changes the approved action.
    let session = create(&x).await;
    let run = send(&x, session, &x.admin, json!({"message":"request exact write"})).await;
    let write = call("expiring-write", "write", json!({"path":"file","content":"text"}));
    x.pause_for_approval(session, run, &write).await;
    let approval = x.value("SELECT id FROM approvals WHERE run_id=$1", run).await;
    let approval = approval.as_str().unwrap();
    let resolve = format!("/api/v3/bots/{}/approvals/{approval}/resolve", x.bot);
    x.bind_workspace(session).await;
    let (status, body) = x.api("POST", &resolve, admin, Some(json!({"approved":true}))).await;
    assert!(status == StatusCode::CONFLICT && body.to_string().contains("no longer matches"), "{status}: {body}");
    assert_eq!(x.value("SELECT status FROM approvals WHERE run_id=$1", run).await, "pending");
    // Approved too late: recorded as expired, and the model learns it.
    x.exec("UPDATE sessions SET workspace_id=NULL WHERE id=$1", &[&session.to_string()]).await;
    x.exec("UPDATE approvals SET expires_at=$2 WHERE id=$1", &[approval, EXPIRED]).await;
    let resumed = x.ok("POST", &resolve, admin, Some(json!({"approved":true})), StatusCode::OK).await;
    assert_eq!(resumed["status"], "queued");
    assert_eq!(x.value("SELECT status FROM approvals WHERE run_id=$1", run).await, "expired");
    let result = tool_message(&x, run, "expiring-write").await;
    assert!(result["is_error"] == true && result["text"].as_str().unwrap().contains("expired"), "{result}");
}

#[tokio::test]
async fn approvals_show_the_complete_call_and_credentials_never_become_approvable() {
    let x = Exec::new().await;
    x.set_policy(Policy::default()).await;
    let session = x.session(Policy::requested()).await;
    let (runtime, run) = x.runtime(session).await;
    let content = format!("{}\nsecurity-relevant-tail", "a".repeat(40_000));
    assert!(matches!(act(&runtime, &call("large-write", "write", json!({"path":"script.sh","content":content}))).await, ToolAction::AwaitingInput(_)));
    let approvals = x.ok("GET", &format!("{}/approvals", run_path(&x, run)), Auth::Browser(&x.admin), None, StatusCode::OK).await;
    assert_eq!(approvals[0]["tool_call"]["arguments"]["content"], content, "an approval shows exactly what runs");
    match act(&runtime, &call("credential-write", "write", json!({"path":"secret.txt","content":OPENAI_KEY}))).await {
        ToolAction::Completed(result) => assert!(result.is_error, "{}", result.content),
        ToolAction::AwaitingInput(reason) => panic!("credentials became approvable: {reason}"),
    }
    assert_eq!(x.count("SELECT count(*) FROM tool_invocations WHERE run_id=$1 AND call_id='credential-write'", run).await, 0);
    assert_eq!(x.count("SELECT count(*) FROM approvals WHERE run_id=$1", run).await, 1);
}

#[tokio::test]
async fn ended_runs_settle_interrupted_calls_and_only_unknown_outcomes_block_follow_ups() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    for (terminal, journal_state) in [("cancelled", "indeterminate"), ("failed", "indeterminate"), ("cancelled", "prepared")] {
        let session = create(&x).await;
        let old = send(&x, session, &x.admin, json!({"message":"first task"})).await;
        let orphan = call(&format!("orphan-{terminal}-{journal_state}"), "write", json!({"path":"file.txt","content":"must not repeat"}));
        assistant_called(&x, session, old, &orphan).await;
        journal(&x, old, &orphan, "write", journal_state, None, None).await;
        if terminal == "cancelled" {
            x.set_run(old, "awaiting_input").await;
            assert_eq!(x.ok("POST", &format!("{}/cancel", run_path(&x, old)), admin, None, StatusCode::OK).await["status"], "cancelled");
        } else {
            x.set_run(old, "failed").await;
        }
        let uncertain = journal_state == "indeterminate";
        let (status, body) = x.api("POST", &format!("{}/{session}/messages", sessions(&x)), admin, Some(json!({"message":"inspect remote state; do not repeat"}))).await;
        assert_eq!(status, if uncertain { StatusCode::CONFLICT } else { StatusCode::ACCEPTED }, "{terminal}/{journal_state}: {body}");
        let result = tool_message(&x, old, &orphan.id).await;
        assert_eq!(result["is_error"], true);
        let disposition = if uncertain { "interrupted_remote_unknown" } else { "cancelled_before_dispatch" };
        assert!(result["text"].as_str().unwrap().contains(disposition), "{result}");
        let copied: i64 = sqlx::query_scalar("SELECT count(*) FROM tool_invocations i JOIN runs r ON r.id=i.run_id WHERE r.session_id=$1 AND i.run_id<>$2 AND i.call_id=$3")
            .bind(db::id(session)).bind(db::id(old)).bind(&orphan.id).fetch_one(&x.f.state.db.reader).await.unwrap();
        assert_eq!(copied, 0, "a new run never adopts an old call id");
        assert!(context(&x, session).await.iter().any(|m| m["tool_call_id"] == json!(orphan.id)), "the provider context pairs the call");
        if uncertain {
            assert_eq!(x.api("POST", &format!("{}/{session}/release-workspace", sessions(&x)), admin, None).await.0, StatusCode::CONFLICT);
        }
    }
}

#[tokio::test]
async fn the_workspace_is_released_only_without_an_active_run_and_replay_ends_with_the_run() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let session = create(&x).await;
    x.bind_workspace(session).await;
    let run = send(&x, session, &x.admin, json!({"message":"inspect app"})).await;
    let release = format!("{}/{session}/release-workspace", sessions(&x));
    for status in ["queued", "running", "awaiting_input"] {
        x.set_run(run, status).await;
        assert_eq!(x.api("POST", &release, admin, None).await.0, StatusCode::CONFLICT, "{status}");
    }
    assert_eq!(x.ok("POST", &format!("{}/cancel", run_path(&x, run)), admin, None, StatusCode::OK).await["status"], "cancelled");
    let released = x.ok("POST", &release, admin, None, StatusCode::OK).await;
    assert!(released["workspace_id"].is_null());
    assert_eq!(x.count("SELECT count(*) FROM audit_log WHERE resource_id=$1 AND action='workspace_released'", session).await, 1);
    // Replay resumes after a cursor and ends with the ended run.
    let trace = x.ok("GET", &format!("{}/trace?limit=1", run_path(&x, run)), admin, None, StatusCode::OK).await;
    assert_eq!(trace.as_array().unwrap().len(), 1);
    let after = trace[0]["id"].as_i64().unwrap();
    let stream = replay(&x, &format!("{}/events?after={after}", run_path(&x, run))).await;
    assert!(stream.contains("event: run_end") || stream.contains("event:run_end"), "{stream}");
    assert!(!stream.contains("inspect app"), "events up to the cursor are not replayed");
}

#[tokio::test]
async fn todo_lists_follow_tool_results_and_user_edits_respect_runs_and_revisions() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let viewer = x.viewer().await;
    let session = x.session(Policy::default()).await;
    let path = format!("{}/{session}", sessions(&x));
    let todo = format!("{path}/todo");
    assert_eq!(x.ok("GET", &todo, Auth::Browser(&viewer), None, StatusCode::OK).await, json!({"phases":[],"revision":0}));
    let (runtime, run) = x.runtime(session).await;
    let phases = json!([{"name":"Explore","tasks":[{"content":"Read README","status":"in_progress"},{"content":"Read CI","status":"pending"}]}]);
    let mut result = Message::text("tool", r#"{"content":{"op":"init"},"is_error":false}"#);
    result.tool_call_id = Some("todo_1".into());
    result.provider_data = Some(json!({"todo":phases}));
    runtime.save_message(&result).await.unwrap();
    runtime.save_message(&Message::text("assistant", "working")).await.unwrap();
    let live = x.ok("GET", &todo, admin, None, StatusCode::OK).await;
    assert_eq!(live["revision"], 1, "ordinary messages leave the list alone");
    assert_eq!((&live["phases"][0]["name"], &live["phases"][0]["tasks"][1]["content"]), (&json!("Explore"), &json!("Read CI")));

    let edited = json!([{"name":"Explore","tasks":[{"content":"Read README","status":"completed"},{"content":"Read CI","status":"pending"}]}]);
    let edit = |phases: &Value, revision: u64| json!({"phases":phases,"expected_revision":revision});
    assert_eq!(x.api("PUT", &todo, admin, Some(edit(&edited, 1))).await.0, StatusCode::CONFLICT, "an active run blocks edits");
    assert_eq!(x.api("PATCH", &path, admin, Some(json!({"mode":"plan"}))).await.0, StatusCode::CONFLICT, "and mode changes");
    x.set_run(run, "succeeded").await;
    assert_eq!(x.api("PUT", &todo, Auth::Browser(&viewer), Some(edit(&edited, 1))).await.0, StatusCode::FORBIDDEN);
    assert_eq!(x.api("PUT", &todo, admin, Some(edit(&edited, 0))).await.0, StatusCode::CONFLICT, "stale revision");
    assert_eq!(x.api("PUT", &todo, admin, Some(edit(&json!([{"name":"A","tasks":[]},{"name":"A","tasks":[]}]), 1))).await.0, StatusCode::BAD_REQUEST);
    let saved = x.ok("PUT", &todo, admin, Some(edit(&edited, 1)), StatusCode::OK).await;
    assert_eq!(saved["revision"], 2);
    assert_eq!(saved["phases"][0]["tasks"][1]["status"], "in_progress", "the first pending task starts once nothing is in progress");
    assert_eq!(x.ok("GET", &todo, admin, None, StatusCode::OK).await, saved);
    // The edit reaches the transcript and the provider context.
    let message: String = sqlx::query_scalar("SELECT message FROM messages WHERE session_id=$1 AND json_extract(message,'$.role')='user' AND json_extract(message,'$.provider_data.todo') IS NOT NULL")
        .bind(db::id(session)).fetch_one(&x.f.state.db.reader).await.unwrap();
    let message: Value = serde_json::from_str(&message).unwrap();
    assert!(message["text"].as_str().unwrap().contains("The user edited the todo list"));
    assert_eq!(message["provider_data"]["todo"], saved["phases"]);
    assert_eq!(context(&x, session).await.last().unwrap()["provider_data"]["todo"], saved["phases"]);
    assert_eq!(x.ok("PATCH", &path, admin, Some(json!({"mode":"plan"})), StatusCode::OK).await["mode"], "plan");
}

#[tokio::test]
async fn plan_reviews_record_the_reviewers_note_which_is_bounded() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let session = create(&x).await;
    let path = format!("{}/{session}", sessions(&x));
    x.ok("PATCH", &path, admin, Some(json!({"mode":"plan"})), StatusCode::OK).await;
    let run = send(&x, session, &x.admin, json!({"message":"plan the docs"})).await;
    let plan = call("plan_1", "propose_plan", json!({"title":"Add a Development section","body":"## Goal\nDocument build and test."}));
    x.pause_for_approval(session, run, &plan).await;
    let approval = x.value("SELECT id FROM approvals WHERE run_id=$1", run).await;
    let resolve = format!("/api/v3/bots/{}/approvals/{}/resolve", x.bot, approval.as_str().unwrap());
    assert_eq!(x.api("POST", &resolve, admin, Some(json!({"approved":false,"note":"x".repeat(4001)}))).await.0, StatusCode::BAD_REQUEST);
    x.ok("POST", &resolve, admin, Some(json!({"approved":false,"note":"Also cover the release checklist"})), StatusCode::OK).await;
    let plans = x.ok("GET", &format!("{path}/plans"), admin, None, StatusCode::OK).await;
    assert_eq!(plans.as_array().unwrap().len(), 1);
    let review = &plans[0];
    assert_eq!((&review["approval_id"], &review["run_id"], &review["call_id"]), (&approval, &json!(run), &json!("plan_1")));
    assert_eq!((&review["title"], &review["status"], &review["note"]), (&json!("Add a Development section"), &json!("denied"), &json!("Also cover the release checklist")));
    assert!(review["body"].as_str().unwrap().starts_with("## Goal"));
    assert_eq!(review["resolved_by"], json!(x.principal.user_id));
    assert_eq!(x.ok("GET", &path, admin, None, StatusCode::OK).await["mode"], "plan", "a denied plan stays in plan mode");
}

#[tokio::test]
async fn skill_invocations_are_validated_and_recorded_on_turns_inputs_and_steering() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let skill = x.ok("POST", "/api/v3/skills", admin, Some(json!({"name":"deploy","description":"deploy things","body":"# Deploy"})), StatusCode::CREATED).await;
    x.ok("PUT", &format!("/api/v3/bots/{}/skills/{}", x.bot, skill["id"].as_str().unwrap()), admin, Some(json!({"enabled":true})), StatusCode::NO_CONTENT).await;
    let session = create(&x).await;
    let base = format!("{}/{session}", sessions(&x));
    for unknown in ["/skill:missing do it", "/skill:repo/deploy do it"] {
        assert_eq!(x.api("POST", &format!("{base}/messages"), admin, Some(json!({"message":unknown}))).await.0, StatusCode::BAD_REQUEST, "{unknown}");
    }
    let run = send(&x, session, &x.admin, json!({"message":"/skill:deploy ship the release"})).await;
    let stored: String = sqlx::query_scalar("SELECT message FROM messages WHERE run_id=$1").bind(db::id(run)).fetch_one(&x.f.state.db.reader).await.unwrap();
    let stored: Message = serde_json::from_str(&stored).unwrap();
    assert_eq!((stored.text.as_str(), stored.provider_data), ("ship the release", Some(json!({"invoke_skill":"deploy"}))));
    let transcript = x.ok("GET", &format!("{base}/messages"), admin, None, StatusCode::OK).await;
    assert_eq!(transcript[0]["invoke_skill"], "deploy");
    assert!(transcript[0].get("provider_data").is_none(), "provider data stays private");

    // An embedded token in a queued input.
    let payload = json!({"message":"after that /skill:deploy again","command_id":Uuid::new_v4()});
    let queued = x.ok("POST", &format!("{base}/inputs"), admin, Some(payload.clone()), StatusCode::ACCEPTED).await;
    assert_eq!(queued["message"], "after that again");
    assert_eq!(x.ok("POST", &format!("{base}/inputs"), admin, Some(payload), StatusCode::ACCEPTED).await, queued);
    assert_eq!(x.value("SELECT invoke_skill FROM pending_inputs WHERE id=$1", id(&queued, "id")).await, "deploy");
    assert_eq!(x.api("POST", &format!("{base}/inputs"), admin, Some(json!({"message":"x /skill:nope"}))).await.0, StatusCode::BAD_REQUEST);

    // Steering the queued run.
    let steer = format!("{}/steer", run_path(&x, run));
    assert_eq!(x.api("POST", &steer, admin, Some(json!({"message":"/skill:nope"}))).await.0, StatusCode::BAD_REQUEST);
    x.ok("POST", &steer, admin, Some(json!({"message":"/skill:deploy"})), StatusCode::ACCEPTED).await;
    let row = sqlx::query("SELECT message,invoke_skill FROM steering WHERE run_id=$1").bind(db::id(run)).fetch_one(&x.f.state.db.reader).await.unwrap();
    use sqlx::Row;
    assert_eq!((row.get::<String, _>("message"), row.get::<Option<String>, _>("invoke_skill")), ("Use the `deploy` skill.".into(), Some("deploy".into())));
}

#[tokio::test]
async fn read_positions_are_per_user_monotonic_bounded_by_the_head_and_publish_nothing() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let viewer = x.viewer().await;
    let session = create(&x).await;
    let path = format!("{}/{session}", sessions(&x));
    let read = format!("{path}/read");
    let initial = x.ok("GET", &read, admin, None, StatusCode::OK).await;
    assert_eq!((&initial["session_id"], &initial["position"]), (&json!(session), &json!("0")));
    let head: i64 = initial["head"].as_str().unwrap().parse().unwrap();
    assert!(head > 0, "creation is on the session stream");
    assert_eq!(initial["unread"], head.to_string());
    let updated_at = || x.value("SELECT updated_at FROM sessions WHERE id=$1", session);
    let events = || x.f.count("SELECT count(*) FROM realtime_events");
    let (updated_before, events_before) = (updated_at().await, events().await);
    let read_path = read.as_str();
    let mark = |browser: &Browser, position: i64| {
        let (x, browser) = (&x, browser.clone());
        async move { x.api("POST", read_path, Auth::Browser(&browser), Some(json!({"position":position.to_string()}))).await }
    };

    let (status, marked) = mark(&x.admin, head).await;
    assert_eq!((status, &marked["position"], &marked["unread"]), (StatusCode::OK, &json!(head.to_string()), &json!("0")));
    let (status, stale) = mark(&x.admin, 0).await;
    assert_eq!((status, &stale["position"]), (StatusCode::OK, &json!(head.to_string())), "never backwards");
    assert_eq!(mark(&x.admin, head + 1).await.0, StatusCode::BAD_REQUEST, "never past the committed head");
    // Positions are per user: a viewer's is its own, and it may mark it.
    let other = x.ok("GET", &read, Auth::Browser(&viewer), None, StatusCode::OK).await;
    assert_eq!((&other["position"], &other["unread"]), (&json!("0"), &json!(head.to_string())));
    assert_eq!(mark(&viewer, 0).await.0, StatusCode::OK);
    assert_eq!(x.ok("GET", &read, admin, None, StatusCode::OK).await["unread"], "0");
    assert_eq!((updated_at().await, events().await), (updated_before, events_before), "marking read reorders nothing and publishes nothing");

    // New activity is unread; concurrent marks keep the highest.
    x.ok("PATCH", &path, admin, Some(json!({"title":"Activity advances unread"})), StatusCode::OK).await;
    let state = x.ok("GET", &read, admin, None, StatusCode::OK).await;
    let new_head: i64 = state["head"].as_str().unwrap().parse().unwrap();
    assert!(new_head > head);
    assert_eq!(state["unread"], (new_head - head).to_string());
    let (high, low) = tokio::join!(mark(&x.admin, new_head), mark(&x.admin, head));
    assert_eq!((high.0, low.0), (StatusCode::OK, StatusCode::OK));
    let state = x.ok("GET", &read, admin, None, StatusCode::OK).await;
    assert_eq!((&state["position"], &state["unread"]), (&json!(new_head.to_string()), &json!("0")));
    for (browser, expected) in [(&x.admin, new_head), (&viewer, 0)] {
        let states = x.ok("GET", &format!("{}/read-state?limit=100", sessions(&x)), Auth::Browser(browser), None, StatusCode::OK).await;
        let mine = states.as_array().unwrap().iter().find(|s| s["session_id"] == json!(session)).unwrap();
        assert_eq!(mine["position"], expected.to_string());
    }
}

#[tokio::test]
async fn reconciling_a_known_job_needs_a_proven_exit_or_no_launch_before_release() {
    for no_launch in [false, true] {
        let x = Exec::new().await;
        let admin = Auth::Browser(&x.admin);
        let session = x.bound_session().await;
        let run = x.queue(session, &x.principal).await;
        let job = Uuid::new_v4();
        let build = call("unknown-job", "build", json!({"repo":"app","cmd":"cargo build"}));
        let unknown = ToolResult {
            content: json!({"remote_cancelled":false,"remote_exit_observed":false}),
            is_error: true,
            remote_job_id: Some(job.to_string()),
            disposition: Some("cancelled_remote_running".into()),
        };
        assistant_called(&x, session, run, &build).await;
        let mut tool = Message::text("tool", serde_json::to_string(&unknown).unwrap());
        tool.tool_call_id = Some(build.id.clone());
        tool.is_error = true;
        append(&x, session, run, &serde_json::to_value(&tool).unwrap()).await;
        let unknown = serde_json::to_value(&unknown).unwrap();
        let checkpoint = json!({"tool_call_id":build.id,"workspace_id":x.fake.workspace,"phase":"completed","result":unknown});
        journal(&x, run, &build, "shell", "indeterminate", Some(checkpoint), Some(unknown.clone())).await;
        x.set_run(run, "cancelled").await;
        x.exec("UPDATE runs SET remote_job=$2 WHERE id=$1", &[&run.to_string(), &json!({"job_id":job,"workspace_id":x.fake.workspace,"phase":"unknown","result":unknown}).to_string()]).await;
        // Buildr has stopped tracking the job without observing its exit.
        x.fake.state.lock().unwrap().runs.push(json!({"id":job,"workspace_id":x.fake.workspace,"status":"failed","exit_code":-1,"disposition":"indeterminate","tracking_state":"stopped","stdout":"independent observed output"}));
        let release = format!("{}/{session}/release-workspace", sessions(&x));
        let reconcile = format!("{}/reconcile", run_path(&x, run));
        assert_eq!(x.api("POST", &release, admin, None).await.0, StatusCode::CONFLICT);
        let viewer = x.viewer().await;
        assert_eq!(x.api("POST", &reconcile, Auth::Browser(&viewer), None).await.0, StatusCode::FORBIDDEN);
        x.ok("POST", &reconcile, admin, None, StatusCode::OK).await;
        assert_eq!(x.api("POST", &release, admin, None).await.0, StatusCode::CONFLICT, "exit -1 does not prove termination");

        {
            let mut fake = x.fake.state.lock().unwrap();
            let observed = fake.runs.iter_mut().find(|r| r["id"] == json!(job)).unwrap();
            *observed = if no_launch {
                json!({"id":job,"workspace_id":x.fake.workspace,"status":"failed","exit_code":null,"disposition":"not_started","tracking_state":"complete"})
            } else {
                json!({"id":job,"workspace_id":x.fake.workspace,"status":"succeeded","exit_code":0,"disposition":"process_exited","tracking_state":"complete","stdout":"independent observed output"})
            };
        }
        let resolved = if no_launch { "remote_not_started" } else { "remote_finished" };
        let reconciled = x.ok("POST", &reconcile, admin, None, StatusCode::OK).await;
        assert_eq!(reconciled["status"], "cancelled", "reconciliation never requeues the run");
        assert_eq!(reconciled["remote_job"]["result"]["disposition"], resolved);
        let original = tool_message(&x, run, &build.id).await;
        assert!(original["text"].as_str().unwrap().contains("cancelled_remote_running"), "the transcript keeps the original uncertainty");
        let active = context(&x, session).await.into_iter().find(|m| m["tool_call_id"] == json!(build.id)).unwrap();
        let active: ToolResult = serde_json::from_str(active["text"].as_str().unwrap()).unwrap();
        assert_eq!(active.disposition.as_deref(), Some(resolved));
        assert_eq!(active.content["exit_code"], if no_launch { Value::Null } else { json!(0) }, "no exit code is invented");
        let released = x.ok("POST", &release, admin, None, StatusCode::OK).await;
        assert!(released["workspace_id"].is_null());
    }
}
