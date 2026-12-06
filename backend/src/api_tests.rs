//! Agent Chat over HTTP on SQLite: the session and run lifecycle (create, send → queued
//! run, approval resolution, cancel), queued inputs, steering, read positions, and
//! authority (viewers read only; API keys are held to their scope).
use crate::{
    auth_tests::{Auth, Browser},
    db,
    exec_tests::{Exec, act, call},
    scheduler,
};
use axum::http::StatusCode;
use serde_json::{Value, json};
use starkbot_agent::ToolAction;
use uuid::Uuid;

pub(crate) fn id(value: &Value, key: &str) -> Uuid {
    value[key].as_str().unwrap_or_else(|| panic!("no {key} in {value}")).parse().unwrap()
}

impl Exec {
    pub(crate) async fn api(&self, method: &str, path: &str, auth: Auth<'_>, body: Option<Value>) -> (StatusCode, Value) {
        let (status, _, body) = self.f.call(method, path, auth, body).await;
        (status, body)
    }
    pub(crate) async fn ok(&self, method: &str, path: &str, auth: Auth<'_>, body: Option<Value>, expected: StatusCode) -> Value {
        let (status, body) = self.api(method, path, auth, body).await;
        assert_eq!(status, expected, "{method} {path}: {body}");
        body
    }
    /// A signed-in viewer (invited as viewer by the admin).
    pub(crate) async fn viewer(&self) -> Browser {
        self.ok("POST", "/api/v3/invitations", Auth::Browser(&self.admin), Some(json!({"email":"viewer@viewers.test","role":"viewer"})), StatusCode::OK).await;
        let (status, body, browser) = self.f.sign_in("viewer@viewers.test").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["user"]["role"], "viewer");
        browser.unwrap()
    }
    /// An API key of the admin with `scope`.
    pub(crate) async fn key(&self, scope: &str) -> String {
        let created = self.ok("POST", "/api/v3/keys", Auth::Browser(&self.admin), Some(json!({"name":scope,"scope":scope})), StatusCode::OK).await;
        created["key"].as_str().unwrap().to_owned()
    }
    /// Claims the queued run (as the worker would), asks for `tool` through its runtime
    /// until it pauses for approval, and leaves the run awaiting input.
    pub(crate) async fn pause_for_approval(&self, session: Uuid, run: Uuid, tool: &starkbot_core::ToolCall) {
        let (claimed, fence) = scheduler::claim(&self.f.state).await.unwrap().expect("the queued run is claimed");
        assert_eq!((claimed.id, fence.run_id), (session, run));
        let runtime = self.runtime_for(session, fence).await;
        assert!(matches!(act(&runtime, tool).await, ToolAction::AwaitingInput(_)));
        self.set_run(run, "awaiting_input").await;
        self.exec("UPDATE scheduler_lease SET holder=NULL,run_id=NULL,expires_at=NULL", &[]).await;
    }
}

#[tokio::test]
async fn sessions_runs_approvals_and_cancel_through_http() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let bot = x.bot;
    let sessions = format!("/api/v3/bots/{bot}/sessions");

    // Create: the catalog default model when none is given; another bot's id is unknown.
    let created = x.ok("POST", &sessions, admin, Some(json!({})), StatusCode::CREATED).await;
    assert_eq!((&created["bot_id"], &created["title"], &created["mode"], &created["archived"]), (&json!(bot), &json!("Untitled session"), &json!("default"), &json!(false)));
    assert!(created["provider"].is_string() && created["model"].is_string());
    let (status, _) = x.api("POST", &format!("/api/v3/bots/{}/sessions", Uuid::new_v4()), admin, Some(json!({}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let session = x.ok("POST", &sessions, admin, Some(json!({"provider":"openai","model":"test-model"})), StatusCode::CREATED).await;
    let s = id(&session, "id");
    let base = format!("{sessions}/{s}");
    let listed = x.ok("GET", &sessions, admin, None, StatusCode::OK).await;
    assert_eq!(listed.as_array().unwrap().len(), 2);
    assert_eq!(listed[0]["id"], json!(s), "newest first");
    let page = x.ok("GET", &format!("{sessions}?after={s}"), admin, None, StatusCode::OK).await;
    assert_eq!(page[0]["id"], created["id"]);
    let (status, _) = x.api("GET", &format!("/api/v3/bots/{}/sessions/{s}", Uuid::new_v4()), admin, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a session is reached only through its bot");

    // Update: plan mode and auto mode (the caller becomes the standing approver), archive.
    let updated = x.ok("PATCH", &base, admin, Some(json!({"mode":"plan","auto_approve":true})), StatusCode::OK).await;
    assert_eq!((&updated["mode"], &updated["auto_approve"]), (&json!("plan"), &json!(true)));
    let approver: String = sqlx::query_scalar("SELECT auto_approved_by FROM sessions WHERE id=$1").bind(db::id(s)).fetch_one(&x.f.state.db.reader).await.unwrap();
    assert_eq!(approver, x.principal.user_id.to_string());
    let updated = x.ok("PATCH", &base, admin, Some(json!({"auto_approve":false,"archived":true,"mode":"default"})), StatusCode::OK).await;
    assert_eq!((&updated["auto_approve"], &updated["archived"]), (&json!(false), &json!(true)));
    let (status, body) = x.api("POST", &format!("{base}/messages"), admin, Some(json!({"message":"hi"}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "archived sessions start no runs: {body}");
    x.ok("PATCH", &base, admin, Some(json!({"archived":false})), StatusCode::OK).await;

    // Send: a queued run; the same command id returns it, different input under it is refused.
    let command = Uuid::new_v4();
    let accepted = x.ok("POST", &format!("{base}/messages"), admin, Some(json!({"message":"Plan the docs","command_id":command})), StatusCode::ACCEPTED).await;
    let run = id(&accepted, "run_id");
    let again = x.ok("POST", &format!("{base}/messages"), admin, Some(json!({"message":"Plan the docs","command_id":command})), StatusCode::ACCEPTED).await;
    assert_eq!(id(&again, "run_id"), run);
    let (status, _) = x.api("POST", &format!("{base}/messages"), admin, Some(json!({"message":"other","command_id":command}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = x.api("POST", &format!("{base}/messages"), admin, Some(json!({"message":"second"}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "one active run per session");
    let run_path = format!("/api/v3/bots/{bot}/runs/{run}");
    assert_eq!(x.ok("GET", &run_path, admin, None, StatusCode::OK).await["status"], "queued");
    assert_eq!(x.ok("GET", &base, admin, None, StatusCode::OK).await["run_status"], "queued");
    let messages = x.ok("GET", &format!("{base}/messages"), admin, None, StatusCode::OK).await;
    assert_eq!((&messages[0]["role"], &messages[0]["text"], &messages[0]["user_id"]), (&json!("user"), &json!("Plan the docs"), &json!(x.principal.user_id)));
    let trace = x.ok("GET", &format!("{run_path}/trace"), admin, None, StatusCode::OK).await;
    let kinds: Vec<&str> = trace.as_array().unwrap().iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["message", "run_queued"]);
    assert_eq!(x.ok("GET", &format!("{sessions}/{s}/runs"), admin, None, StatusCode::OK).await[0]["id"], json!(run));
    let (status, _) = x.api("GET", &format!("/api/v3/bots/{}/runs/{run}", created["id"].as_str().unwrap()), admin, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Queued inputs and steering while the run is active.
    let input = x.ok("POST", &format!("{base}/inputs"), admin, Some(json!({"message":"after that, tests"})), StatusCode::ACCEPTED).await;
    assert_eq!(x.ok("GET", &format!("{base}/inputs"), admin, None, StatusCode::OK).await.as_array().unwrap().len(), 1);
    x.ok("DELETE", &format!("{base}/inputs/{}", id(&input, "id")), admin, None, StatusCode::NO_CONTENT).await;
    assert_eq!(x.ok("GET", &format!("{base}/inputs"), admin, None, StatusCode::OK).await, json!([]));
    let steered = x.ok("POST", &format!("{run_path}/steer"), admin, Some(json!({"message":"keep it short"})), StatusCode::ACCEPTED).await;
    assert_eq!(steered["id"], json!(run));
    assert_eq!(x.count("SELECT count(*) FROM steering WHERE run_id=$1 AND NOT consumed", run).await, 1);

    // The plan review: the run pauses on propose_plan; approving resolves it over HTTP,
    // records the approver, leaves plan mode, retitles the session and requeues the run.
    x.ok("PATCH", &base, admin, Some(json!({"mode":"plan"})), StatusCode::CONFLICT).await;
    x.exec("UPDATE sessions SET mode='plan' WHERE id=$1", &[&s.to_string()]).await;
    let plan = call("plan_1", "propose_plan", json!({"title":"Add a Development section","body":"## Goal\nDocument build and test."}));
    x.pause_for_approval(s, run, &plan).await;
    let approvals = x.ok("GET", &format!("{run_path}/approvals"), admin, None, StatusCode::OK).await;
    assert_eq!((approvals.as_array().unwrap().len(), &approvals[0]["status"], &approvals[0]["tool_call"]["name"]), (1, &json!("pending"), &json!("propose_plan")));
    let approval = id(&approvals[0], "id");
    let plans = x.ok("GET", &format!("{base}/plans"), admin, None, StatusCode::OK).await;
    assert_eq!((&plans[0]["title"], &plans[0]["status"]), (&json!("Add a Development section"), &json!("pending")));
    let resolve = format!("/api/v3/bots/{bot}/approvals/{approval}/resolve");
    let (status, _) = x.api("POST", &format!("/api/v3/bots/{}/approvals/{approval}/resolve", Uuid::new_v4()), admin, Some(json!({"approved":true}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let resumed = x.ok("POST", &resolve, admin, Some(json!({"approved":true})), StatusCode::OK).await;
    assert_eq!(resumed["status"], "queued");
    let row = sqlx::query("SELECT status,resolved_by,approver_user_version,approver_credential_id,approver_credential_kind FROM approvals WHERE id=$1")
        .bind(db::id(approval)).fetch_one(&x.f.state.db.reader).await.unwrap();
    use sqlx::Row;
    assert_eq!(
        (row.get::<String, _>("status"), row.get::<String, _>("resolved_by"), row.get::<i64, _>("approver_user_version"), row.get::<String, _>("approver_credential_id"), row.get::<String, _>("approver_credential_kind")),
        ("approved".into(), x.principal.user_id.to_string(), x.principal.user_version, x.principal.credential_id.to_string(), "session".into())
    );
    let current = x.ok("GET", &base, admin, None, StatusCode::OK).await;
    assert_eq!((&current["mode"], &current["title"]), (&json!("default"), &json!("Add a Development section")));
    let (status, _) = x.api("POST", &resolve, admin, Some(json!({"approved":true}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "resolved once");
    let events = x.ok("GET", &format!("{run_path}/trace"), admin, None, StatusCode::OK).await;
    assert!(events.as_array().unwrap().iter().any(|e| e["kind"] == "approval_resolved" && e["data"]["status"] == "approved"));

    // Cancel: a queued run ends at once; cancelling again changes nothing.
    let cancelled = x.ok("POST", &format!("{run_path}/cancel"), admin, None, StatusCode::OK).await;
    assert_eq!((&cancelled["status"], &cancelled["cancelled_by"]), (&json!("cancelled"), &json!(x.principal.user_id)));
    assert_eq!(x.ok("POST", &format!("{run_path}/cancel"), admin, None, StatusCode::OK).await["status"], "cancelled");
    assert_eq!(x.ok("GET", &base, admin, None, StatusCode::OK).await["run_status"], "cancelled");
    let (status, _) = x.api("POST", &format!("{run_path}/steer"), admin, Some(json!({"message":"late"}))).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // A denied plan returns the note to the model as an error result in the transcript.
    x.exec("UPDATE sessions SET mode='plan' WHERE id=$1", &[&s.to_string()]).await;
    let accepted = x.ok("POST", &format!("{base}/messages"), admin, Some(json!({"message":"Plan again"})), StatusCode::ACCEPTED).await;
    let run = id(&accepted, "run_id");
    x.pause_for_approval(s, run, &call("plan_2", "propose_plan", json!({"title":"Second","body":"b"}))).await;
    let approval: String = sqlx::query_scalar("SELECT id FROM approvals WHERE call_id='plan_2'").fetch_one(&x.f.state.db.reader).await.unwrap();
    let denied = x.ok("POST", &format!("/api/v3/bots/{bot}/approvals/{approval}/resolve"), admin, Some(json!({"approved":false,"note":"cover releases too"})), StatusCode::OK).await;
    assert_eq!(denied["status"], "queued");
    let (state, result) = x.invocation(run, "plan_2").await;
    assert_eq!(state, "completed");
    assert!(result["is_error"] == true && result.to_string().contains("cover releases too"), "{result}");
    let context: String = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1").bind(db::id(s)).fetch_one(&x.f.state.db.reader).await.unwrap();
    let context: Vec<Value> = serde_json::from_str(&context).unwrap();
    assert_eq!(context.last().unwrap()["tool_call_id"], "plan_2", "the denial joins the provider context");
    assert_eq!(x.ok("GET", &base, admin, None, StatusCode::OK).await["mode"], "plan", "a denied plan stays in plan mode");

    // Read positions follow the session stream head.
    let read = x.ok("GET", &format!("{base}/read"), admin, None, StatusCode::OK).await;
    assert_eq!(read["position"], "0");
    let head = read["head"].as_str().unwrap().to_owned();
    assert_ne!(head, "0");
    let marked = x.ok("POST", &format!("{base}/read"), admin, Some(json!({"position":head})), StatusCode::OK).await;
    assert_eq!((&marked["position"], &marked["unread"]), (&json!(head), &json!("0")));
    let states = x.ok("GET", &format!("{sessions}/read-state"), admin, None, StatusCode::OK).await;
    assert_eq!(states.as_array().unwrap().len(), 2);
    assert_eq!(x.ok("GET", &format!("/api/v3/bots/{bot}/workspace"), admin, None, StatusCode::OK).await, Value::Null);
}

#[tokio::test]
async fn viewers_read_agent_chat_but_cannot_act_and_keys_are_held_to_their_scope() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let sessions = format!("/api/v3/bots/{}/sessions", x.bot);
    let session = x.ok("POST", &sessions, admin, Some(json!({"provider":"openai","model":"test-model"})), StatusCode::CREATED).await;
    let base = format!("{sessions}/{}", session["id"].as_str().unwrap());
    let accepted = x.ok("POST", &format!("{base}/messages"), admin, Some(json!({"message":"hello"})), StatusCode::ACCEPTED).await;
    let run_path = format!("/api/v3/bots/{}/runs/{}", x.bot, accepted["run_id"].as_str().unwrap());

    let viewer = x.viewer().await;
    let viewer = Auth::Browser(&viewer);
    let read_key = x.key("read").await;
    let control_key = x.key("control").await;
    for reader in [viewer, Auth::Key(&read_key)] {
        for path in [sessions.clone(), base.clone(), format!("{base}/messages"), format!("{base}/inputs"), format!("{base}/todo"), run_path.clone(), format!("{run_path}/approvals")] {
            x.ok("GET", &path, reader, None, StatusCode::OK).await;
        }
        for (method, path, body) in [
            ("POST", sessions.clone(), json!({})),
            ("PATCH", base.clone(), json!({"title":"renamed"})),
            ("POST", format!("{base}/messages"), json!({"message":"x"})),
            ("POST", format!("{base}/inputs"), json!({"message":"x"})),
            ("PUT", format!("{base}/todo"), json!({"phases":[],"expected_revision":0})),
            ("POST", format!("{base}/release-workspace"), json!(null)),
            ("POST", format!("{run_path}/steer"), json!({"message":"x"})),
            ("POST", format!("{run_path}/cancel"), json!(null)),
            ("POST", format!("{run_path}/reconcile"), json!(null)),
            ("POST", format!("/api/v3/bots/{}/approvals/{}/resolve", x.bot, Uuid::new_v4()), json!({"approved":true})),
            ("POST", format!("/api/v3/bots/{}/evals", x.bot), json!({"suite":"s","status":"running","results":{"cases":[],"totals":{}}})),
        ] {
            let (status, body) = x.api(method, &path, reader, (!body.is_null()).then_some(body)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
        }
    }
    // Viewers may still mark what they read.
    x.ok("POST", &format!("{base}/read"), viewer, Some(json!({"position":"0"})), StatusCode::OK).await;
    assert_eq!(x.ok("GET", &run_path, viewer, None, StatusCode::OK).await["status"], "queued");

    // A control key acts; the run pins the key as its initiating credential.
    let created = x.ok("POST", &sessions, Auth::Key(&control_key), Some(json!({"provider":"openai","model":"test-model"})), StatusCode::CREATED).await;
    let other = format!("{sessions}/{}", created["id"].as_str().unwrap());
    let accepted = x.ok("POST", &format!("{other}/messages"), Auth::Key(&control_key), Some(json!({"message":"hi"})), StatusCode::ACCEPTED).await;
    let kind: String = sqlx::query_scalar("SELECT credential_kind FROM runs WHERE id=$1").bind(accepted["run_id"].as_str().unwrap()).fetch_one(&x.f.state.db.reader).await.unwrap();
    assert_eq!(kind, "api_key");
    x.ok("POST", &format!("{run_path}/cancel"), Auth::Key(&control_key), None, StatusCode::OK).await;
    // Unauthenticated requests are refused before anything else.
    let (status, _) = x.api("GET", &sessions, Auth::None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn eval_runs_belong_to_a_bot_and_stale_runs_are_abandoned() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let evals = format!("/api/v3/bots/{}/evals", x.bot);
    let results = json!({"cases":[],"totals":{"passed":0},"jev_usage":{"credits":3}});
    let created = x.ok("POST", &evals, admin, Some(json!({"suite":"smoke","status":"running","results":results})), StatusCode::CREATED).await;
    assert_eq!((&created["status"], &created["totals"], &created["jev_usage"]), (&json!("running"), &json!({"passed":0}), &json!({"credits":3})));
    let run = created["id"].as_str().unwrap().to_owned();
    let (status, _) = x.api("POST", &format!("/api/v3/bots/{}/evals", Uuid::new_v4()), admin, Some(json!({"suite":"s","status":"running","results":results}))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = x.api("POST", &evals, admin, Some(json!({"suite":"s","status":"running","results":{"cases":{}}}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Documents far above the global request limit (96 KiB) pass up to 4 MiB; larger ones are refused.
    let big = json!({"cases":[{"log":"x".repeat(512 * 1024)}],"totals":{}});
    let updated = x.ok("PUT", &format!("{evals}/{run}"), admin, Some(json!({"status":"running","results":big})), StatusCode::OK).await;
    assert_eq!(updated["status"], "running");
    let huge = json!({"cases":[{"log":"x".repeat(4 * 1024 * 1024)}],"totals":{}});
    let (status, _) = x.api("PUT", &format!("{evals}/{run}"), admin, Some(json!({"status":"running","results":huge}))).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let detail = x.ok("GET", &format!("{evals}/{run}"), admin, None, StatusCode::OK).await;
    assert_eq!((&detail["bot_id"], &detail["suite"]), (&json!(x.bot), &json!("smoke")));
    // A run the harness stopped reporting on is abandoned, and stays so.
    x.exec("UPDATE eval_runs SET updated_at='2000-01-01T00:00:00.000000Z' WHERE id=$1", &[&run]).await;
    let listed = x.ok("GET", &evals, admin, None, StatusCode::OK).await;
    assert_eq!(listed[0]["status"], "abandoned");
    assert!(listed[0]["reason"].as_str().unwrap().contains("stopped reporting"));
    let (status, body) = x.api("PUT", &format!("{evals}/{run}"), admin, Some(json!({"status":"passed","results":results}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let finished = x.ok("POST", &evals, admin, Some(json!({"suite":"done","status":"error","results":{"cases":[],"totals":{},"error":"boom"}})), StatusCode::CREATED).await;
    assert_eq!(finished["reason"], "boom");
    let (status, _) = x.api("PUT", &format!("{evals}/{}", finished["id"].as_str().unwrap()), admin, Some(json!({"status":"passed","results":results}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "finished runs are immutable");
}

#[tokio::test]
async fn runs_page_with_next_cursor_and_approvals_filter_pending() {
    let x = Exec::new().await;
    let admin = Auth::Browser(&x.admin);
    let bot = x.bot;
    let session = x.ok("POST", &format!("/api/v3/bots/{bot}/sessions"), admin, Some(json!({"provider":"openai","model":"test-model"})), StatusCode::CREATED).await;
    let s = id(&session, "id");
    let base = format!("/api/v3/bots/{bot}/sessions/{s}");
    x.exec("UPDATE sessions SET mode='plan' WHERE id=$1", &[&s.to_string()]).await;
    let first = id(&x.ok("POST", &format!("{base}/messages"), admin, Some(json!({"message":"one"})), StatusCode::ACCEPTED).await, "run_id");
    x.pause_for_approval(s, first, &call("plan_p", "propose_plan", json!({"title":"T","body":"b"}))).await;
    let approvals = format!("/api/v3/bots/{bot}/runs/{first}/approvals");
    let pending = x.ok("GET", &format!("{approvals}?status=pending"), admin, None, StatusCode::OK).await;
    assert_eq!(pending.as_array().unwrap().len(), 1);
    let (_, headers, _) = x.f.call("GET", &format!("{approvals}?limit=1"), admin, None).await;
    assert!(headers.get("x-next-cursor").is_some(), "a full approvals page has a cursor");
    x.exec("UPDATE approvals SET status='denied' WHERE run_id=$1", &[&first.to_string()]).await;
    assert_eq!(x.ok("GET", &format!("{approvals}?status=pending"), admin, None, StatusCode::OK).await, json!([]));
    assert_eq!(x.ok("GET", &approvals, admin, None, StatusCode::OK).await.as_array().unwrap().len(), 1);
    x.ok("GET", &format!("{approvals}?status=approved"), admin, None, StatusCode::BAD_REQUEST).await;

    x.ok("POST", &format!("/api/v3/bots/{bot}/runs/{first}/cancel"), admin, None, StatusCode::OK).await;
    x.exec("UPDATE sessions SET mode='default' WHERE id=$1", &[&s.to_string()]).await;
    let second = id(&x.ok("POST", &format!("{base}/messages"), admin, Some(json!({"message":"two"})), StatusCode::ACCEPTED).await, "run_id");
    let mut seen = Vec::new();
    let mut path = format!("{base}/runs?limit=1");
    loop {
        let (status, headers, body) = x.f.call("GET", &path, admin, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        seen.extend(body.as_array().unwrap().iter().map(|run| id(run, "id")));
        let Some(cursor) = headers.get("x-next-cursor") else { break };
        path = format!("{base}/runs?limit=1&after={}", cursor.to_str().unwrap());
        assert!(seen.len() <= 2, "paging terminates");
    }
    assert_eq!(seen, [second, first], "every run, newest first, across pages");
    let (_, headers, _) = x.f.call("GET", &format!("{base}/runs"), admin, None).await;
    assert!(headers.get("x-next-cursor").is_none(), "a partial page is the last");
}
