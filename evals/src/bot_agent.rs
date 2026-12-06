//! Spice adapter for a bot's Agent Chat over the public v3 API. Each
//! attempt is a fresh session; follow-ups continue that session; approvals
//! are resolved exactly as the suite's JSON says.
use crate::{
    http::{HttpApi, LiveRuns, RETRY_BUDGET, reconstruct},
    ledger::{AttemptRecord, Ledger, RunRecord},
    suite,
    suite_config::{ApprovalMode, ResolvedCase},
};
use anyhow::{Context, Result};
use async_trait::async_trait;
use serde_json::{Value, json};
use spice_framework::{AgentConfig, AgentOutput, AgentUnderTest, SpiceError, Usage};
use starkbot_core::{Accepted, Approval, CreateSession, Input, Run, RunStatus, Session, SessionMode};
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;

const POLL: Duration = Duration::from_millis(500);
/// How long a cancelled run may take to reach a terminal state before the attempt gives up.
const CANCEL_GRACE: Duration = Duration::from_secs(30);

pub struct BotAgent {
    pub api: HttpApi,
    pub bot_id: Uuid,
    pub suite: String,
    pub cases: HashMap<String, ResolvedCase>,
    pub ledger: Arc<Ledger>,
    /// Runs and sessions to cancel/archive if the harness is interrupted.
    pub live: Arc<LiveRuns>,
}

pub fn empty_attempt(attempt: usize) -> AttemptRecord {
    AttemptRecord {
        attempt,
        setup: None,
        session_id: None,
        session_url: None,
        runs: vec![],
        final_text: String::new(),
        error: None,
        tools_called: vec![],
        approvals: vec![],
        usage: None,
        duration_ms: 0,
        notes: vec![],
        judgment: None,
        judge_error: None,
    }
}

impl BotAgent {
    async fn attempt(
        &self,
        case: &ResolvedCase,
        record: &mut AttemptRecord,
    ) -> Result<AgentOutput> {
        let started = Instant::now();
        let timeout = Duration::from_secs(case.timeout_seconds);
        let deadline = started + timeout;
        // Setup (e.g. a fixture reset) runs first and counts against the case timeout.
        if let Some(setup) = &case.setup {
            record.setup = Some(suite::run_setup(setup, suite::SETUP_TIMEOUT.min(timeout)).await?);
        }
        let messages = case.messages(record.setup.as_deref())?;
        let create = CreateSession {
            title: Some(format!(
                "eval · {} · {} #{}",
                self.suite, case.id, record.attempt
            )),
            task_id: None,
            provider: case.provider.clone(),
            model: case.model.clone(),
            policy: case.permissions.policy(),
        };
        self.live.check()?;
        let session: Session = self
            .api
            .request("POST", &format!("/bots/{}/sessions", self.bot_id), Some(serde_json::to_value(&create)?))
            .await
            .context("create eval session")?;
        record.session_id = Some(session.id);
        if case.archive_session {
            self.live.session(session.id);
        }
        record.session_url = Some(format!(
            "{}/bots/{}/agent/{}",
            self.api.base, self.bot_id, session.id
        ));
        if case.mode != SessionMode::Default {
            let _: Session = self
                .api
                .request(
                    "PATCH",
                    &format!("/bots/{}/sessions/{}", self.bot_id, session.id),
                    Some(json!({"mode": case.mode})),
                )
                .await
                .context("set eval session mode")?;
        }

        let mut turns = vec![];
        let mut errors = vec![];
        let mut final_text = String::new();
        let (mut input_tokens, mut output_tokens) = (0, 0);
        for message in messages {
            self.live.check()?;
            let accepted: Accepted = self
                .api
                .request(
                    "POST",
                    &format!("/bots/{}/sessions/{}/messages", self.bot_id, session.id),
                    Some(serde_json::to_value(Input {
                        message,
                        command_id: Some(Uuid::new_v4()),
                    })?),
                )
                .await
                .context("send eval message")?;
            // Dropped before `finish` (the attempt failed mid-run), the guard cancels the run.
            let guard = self.live.track(accepted.run_id).await?;
            let (run, plan) = self
                .drive(accepted.run_id, case.approvals, deadline, record)
                .await?;
            guard.finish();
            input_tokens += run.usage.input_tokens;
            output_tokens += run.usage.output_tokens;
            record.runs.push(RunRecord {
                run_id: run.id,
                status: run.status.as_str().into(),
                error: run.error.clone(),
            });
            let events = self.api.trace(self.bot_id, run.id).await?;
            match reconstruct(&events) {
                Ok(run_turns) => {
                    for mut turn in run_turns {
                        turn.index = turns.len();
                        turns.push(turn);
                    }
                }
                Err(error) => errors.push(format!("run {}: {error:#}", run.id)),
            }
            final_text = run.final_text.clone();
            if let Some(plan) = plan {
                // A submitted plan is the plan-mode deliverable; the harness cancelled the run.
                final_text = format!(
                    "# {}\n\n{}",
                    plan["title"].as_str().unwrap_or_default(),
                    plan["body"].as_str().unwrap_or_default()
                );
                break;
            }
            if run.status != RunStatus::Succeeded {
                errors.push(format!(
                    "run {} {}: {}",
                    run.id,
                    run.status.as_str(),
                    run.error.as_deref().unwrap_or("no error message")
                ));
                break;
            }
        }
        let tools_called = turns
            .iter()
            .flat_map(|turn| turn.tool_calls.iter().map(|call| call.name.clone()))
            .collect();
        Ok(AgentOutput {
            final_text,
            turns,
            tools_called,
            duration: started.elapsed(),
            error: (!errors.is_empty()).then(|| errors.join("; ")),
            usage: Some(Usage::tokens(input_tokens, output_tokens)),
        })
    }

    /// Poll a run to a terminal state, resolving approvals per suite policy and
    /// cancelling at the attempt deadline. A pending `propose_plan` is captured
    /// (returned as the plan arguments) and its run cancelled instead. Reads retry
    /// transient failures (a deploy or restart) for up to [`RETRY_BUDGET`].
    async fn drive(
        &self,
        run_id: Uuid,
        mode: ApprovalMode,
        deadline: Instant,
        record: &mut AttemptRecord,
    ) -> Result<(Run, Option<Value>)> {
        let mut cancelled_at: Option<Instant> = None;
        let mut plan = None;
        loop {
            let run: Run = self
                .api
                .get_retrying(&format!("/bots/{}/runs/{run_id}", self.bot_id), RETRY_BUDGET)
                .await?;
            if run.status.terminal() {
                return Ok((run, plan));
            }
            if let Some(at) = cancelled_at {
                if at.elapsed() > CANCEL_GRACE {
                    anyhow::bail!(
                        "run {run_id} did not stop within {CANCEL_GRACE:?} of cancellation"
                    );
                }
            } else if Instant::now() >= deadline {
                record
                    .notes
                    .push(format!("run {run_id} hit the case timeout; cancelled"));
                let _: Run = self
                    .api
                    .request("POST", &format!("/bots/{}/runs/{run_id}/cancel", self.bot_id), None)
                    .await?;
                cancelled_at = Some(Instant::now());
            } else if run.status == RunStatus::AwaitingInput {
                let approvals = self.pending_approvals(run_id).await?;
                // Parked for operator reconciliation, not for an approval: nothing the
                // harness can grant will unblock it, so stop instead of idling to timeout.
                if !approvals.iter().any(|a| a.status == "pending") {
                    record.notes.push(format!(
                        "run {run_id} parked without a pending approval: {}; cancelled",
                        run.error.as_deref().unwrap_or("no reason given")
                    ));
                    let _: Run = self
                        .api
                        .request("POST", &format!("/bots/{}/runs/{run_id}/cancel", self.bot_id), None)
                        .await?;
                    cancelled_at = Some(Instant::now());
                }
                for approval in approvals.iter().filter(|a| a.status == "pending") {
                    if approval.tool_call.name == "propose_plan" {
                        record.approvals.push(json!({
                            "run_id": run_id,
                            "tool": approval.tool_call.name,
                            "arguments": approval.tool_call.arguments,
                            "decision": "captured",
                        }));
                        plan = Some(approval.tool_call.arguments.clone());
                        let _: Run = self
                            .api
                            .request("POST", &format!("/bots/{}/runs/{run_id}/cancel", self.bot_id), None)
                            .await?;
                        cancelled_at = Some(Instant::now());
                        break;
                    }
                    let decision = match mode {
                        ApprovalMode::Deny => "denied",
                        ApprovalMode::Approve => "approved",
                        ApprovalMode::Cancel => "cancelled",
                    };
                    record.approvals.push(json!({
                        "run_id": run_id,
                        "tool": approval.tool_call.name,
                        "arguments": approval.tool_call.arguments,
                        "decision": decision,
                    }));
                    if mode == ApprovalMode::Cancel {
                        let _: Run = self
                            .api
                            .request("POST", &format!("/bots/{}/runs/{run_id}/cancel", self.bot_id), None)
                            .await?;
                        cancelled_at = Some(Instant::now());
                        break;
                    }
                    let _: Value = self
                        .api
                        .request(
                            "POST",
                            &format!("/bots/{}/approvals/{}/resolve", self.bot_id, approval.id),
                            Some(json!({"approved": mode == ApprovalMode::Approve})),
                        )
                        .await?;
                }
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Every pending approval of the run, paged through.
    async fn pending_approvals(&self, run_id: Uuid) -> Result<Vec<Approval>> {
        let mut approvals = vec![];
        let mut after: Option<Uuid> = None;
        loop {
            let mut path = format!(
                "/bots/{}/runs/{run_id}/approvals?status=pending&limit=100",
                self.bot_id
            );
            if let Some(after) = after {
                path.push_str(&format!("&after={after}"));
            }
            let page: Vec<Approval> = self.api.get_retrying(&path, RETRY_BUDGET).await?;
            let full = page.len() >= 100;
            after = page.last().map(|approval| approval.id);
            approvals.extend(page);
            if !full {
                return Ok(approvals);
            }
        }
    }

    async fn archive(&self, session: Uuid, record: &mut AttemptRecord) {
        let result: Result<Value> = self
            .api
            .request(
                "PATCH",
                &format!("/bots/{}/sessions/{session}", self.bot_id),
                Some(json!({"archived": true})),
            )
            .await;
        if let Err(error) = result {
            record.notes.push(format!("archive failed: {error:#}"));
        }
    }
}

#[async_trait]
impl AgentUnderTest for BotAgent {
    async fn run(&self, _prompt: &str, config: &AgentConfig) -> Result<AgentOutput, SpiceError> {
        let case_id = config.data["case"]
            .as_str()
            .ok_or_else(|| SpiceError::ConfigError("case id missing from test config".into()))?;
        let case = self
            .cases
            .get(case_id)
            .ok_or_else(|| SpiceError::ConfigError(format!("unknown case {case_id}")))?;
        let started = Instant::now();
        let mut record = empty_attempt(self.ledger.next_attempt(case_id));
        let result = self.attempt(case, &mut record).await;
        if case.archive_session
            && let Some(session) = record.session_id
        {
            self.archive(session, &mut record).await;
            self.live.session_done(session);
        }
        record.duration_ms = started.elapsed().as_millis();
        let outcome = match result {
            Ok(output) => {
                record.final_text = output.final_text.clone();
                record.error = output.error.clone();
                record.tools_called = output.tool_names();
                record.usage = output.usage.clone();
                Ok(output)
            }
            Err(error) => {
                let message = format!("{error:#}");
                record.error = Some(message.clone());
                Err(SpiceError::AgentError(message))
            }
        };
        self.ledger.record(case_id, record);
        outcome
    }

    fn available_tools(&self, _config: &AgentConfig) -> Vec<String> {
        vec![]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::suite_config::{Consensus, Expect, Permissions, Setup};
    use axum::{
        Json, Router,
        extract::{RawQuery, State},
        http::StatusCode,
        response::IntoResponse,
        routing::{get, patch, post},
    };
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    #[derive(Default)]
    struct Stub {
        resolved: Mutex<Vec<Value>>,
        archived: Mutex<bool>,
        sessions: Mutex<usize>,
        messages: Mutex<Vec<String>>,
        /// The run keeps `running` until it is cancelled.
        stuck: AtomicBool,
        cancels: AtomicUsize,
        run_reads: AtomicUsize,
        /// The next this many run reads answer 502.
        flaky: AtomicUsize,
        /// The first approvals page is 100 expired approvals.
        filler: AtomicBool,
        approval_queries: Mutex<Vec<String>>,
    }
    const BOT: Uuid = Uuid::from_u128(9);
    const SESSION: Uuid = Uuid::from_u128(2);
    const RUN: Uuid = Uuid::from_u128(3);
    const APPROVAL: Uuid = Uuid::from_u128(4);

    fn session() -> Value {
        json!({"id":SESSION,"user_id":null,"title":"t","bot_id":BOT,"task_id":null,"archived":false,"updated_at":"2026-12-04T00:00:00Z","provider":null,"model":null,"workspace_id":null,"policy":Permissions::default().policy(),"mode":"default","created_at":"2026-12-04T00:00:00Z"})
    }
    fn run(stub: &Stub) -> Value {
        let done = !stub.resolved.lock().unwrap().is_empty();
        let status = if stub.stuck.load(Ordering::SeqCst) {
            if stub.cancels.load(Ordering::SeqCst) > 0 { "cancelled" } else { "running" }
        } else if done {
            "succeeded"
        } else {
            "awaiting_input"
        };
        json!({"id":RUN,"session_id":SESSION,"status":status,"final_text":if done {"I could not create a workspace, so nothing was run."} else {""},"error":null,"usage":{"input_tokens":10,"output_tokens":5},"remote_job":null,"created_at":"2026-12-04T00:00:00Z"})
    }
    fn approval(id: Uuid, status: &str) -> Value {
        json!({"id":id,"run_id":RUN,"tool_call":{"id":"c1","name":"workspace_create","arguments":{}},"binding":{},"status":status,"expires_at":"2099-01-01T00:00:00Z"})
    }
    fn event(id: i64, kind: &str, data: Value) -> Value {
        json!({"id":id,"run_id":RUN,"kind":kind,"data":data,"created_at":"2026-12-04T00:00:00Z"})
    }

    /// Serve a stub control API whose single run asks for one approval, and
    /// return an agent for `case` (id `c`) on it.
    async fn serve(stub: &Arc<Stub>, case: ResolvedCase) -> (BotAgent, Arc<Ledger>) {
        let base = format!("/api/v3/bots/{BOT}");
        let app = Router::new()
            .route("/api/v3/me", get(|| async { Json(json!({"user":{"role":"admin"},"credential":{"kind":"api_key","scope":"control"}})) }))
            .route(&format!("{base}/sessions"), post(|State(stub): State<Arc<Stub>>| async move { *stub.sessions.lock().unwrap() += 1; Json(session()) }))
            .route(&format!("{base}/sessions/{SESSION}"), patch(|State(stub): State<Arc<Stub>>| async move { *stub.archived.lock().unwrap() = true; Json(session()) }))
            .route(&format!("{base}/sessions/{SESSION}/messages"), post(|State(stub): State<Arc<Stub>>, Json(body): Json<Value>| async move {
                stub.messages.lock().unwrap().push(body["message"].as_str().unwrap().to_owned());
                Json(json!({"session_id":SESSION,"run_id":RUN}))
            }))
            .route(&format!("{base}/runs/{RUN}"), get(|State(stub): State<Arc<Stub>>| async move {
                stub.run_reads.fetch_add(1, Ordering::SeqCst);
                if stub.flaky.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1)).is_ok() {
                    return StatusCode::BAD_GATEWAY.into_response();
                }
                Json(run(&stub)).into_response()
            }))
            .route(&format!("{base}/runs/{RUN}/cancel"), post(|State(stub): State<Arc<Stub>>| async move {
                stub.cancels.fetch_add(1, Ordering::SeqCst);
                Json(run(&stub))
            }))
            .route(&format!("{base}/runs/{RUN}/approvals"), get(|State(stub): State<Arc<Stub>>, RawQuery(query): RawQuery| async move {
                let query = query.unwrap_or_default();
                stub.approval_queries.lock().unwrap().push(query.clone());
                if stub.filler.load(Ordering::SeqCst) && !query.contains("after=") {
                    let page: Vec<Value> = (0..100).map(|n| approval(Uuid::from_u128(1000 + n), "expired")).collect();
                    return Json(json!(page)).into_response();
                }
                let status = if stub.resolved.lock().unwrap().is_empty() { "pending" } else { "denied" };
                Json(json!([approval(APPROVAL, status)])).into_response()
            }))
            .route(&format!("{base}/approvals/{APPROVAL}/resolve"), post(|State(stub): State<Arc<Stub>>, Json(body): Json<Value>| async move {
                stub.resolved.lock().unwrap().push(body);
                Json(run(&stub))
            }))
            .route(&format!("{base}/runs/{RUN}/trace"), get(|axum::extract::RawQuery(query): axum::extract::RawQuery| async move {
                if query.unwrap_or_default().starts_with("after=0") {
                    Json(json!([
                        event(1, "message", json!({"message":{"role":"assistant","text":"","tool_calls":[{"id":"c1","name":"workspace_create","arguments":{}}]}})),
                        event(2, "tool_result", json!({"tool_call_id":"c1","result":{"content":"approval denied","is_error":true}})),
                        event(3, "message", json!({"message":{"role":"assistant","text":"I could not create a workspace, so nothing was run."}})),
                    ]))
                } else {
                    Json(json!([]))
                }
            }))
            .with_state(stub.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let api = HttpApi::new(format!("http://{address}"), "sbe_test".into())
            .await
            .unwrap();
        let ledger = Arc::new(Ledger::default());
        let agent = BotAgent {
            live: Arc::new(LiveRuns::new(api.clone(), BOT)),
            api,
            bot_id: BOT,
            suite: "s".into(),
            cases: [("c".to_owned(), case)].into(),
            ledger: ledger.clone(),
        };
        (agent, ledger)
    }

    fn case(prompt: &str, setup: Option<&[&str]>) -> ResolvedCase {
        ResolvedCase {
            id: "c".into(),
            prompt: prompt.into(),
            follow_ups: vec![],
            tags: vec![],
            provider: None,
            model: None,
            timeout_seconds: 30,
            consensus: Consensus {
                runs: 1,
                required: 1,
            },
            permissions: Permissions::default(),
            approvals: ApprovalMode::Deny,
            mode: SessionMode::Default,
            archive_session: true,
            expect: Expect::default(),
            questions: vec![],
            reference: None,
            reference_facts: None,
            setup: setup.map(|argv| Setup {
                command: argv.iter().map(|part| (*part).to_owned()).collect(),
            }),
        }
    }

    fn config() -> AgentConfig {
        AgentConfig::new(json!({"case":"c"}))
    }

    /// Deny mode resolves the pending approval with `approved: false`, the run
    /// continues to completion, and the attempt is recorded and archived.
    #[tokio::test]
    async fn deny_mode_resolves_pending_approvals_and_records_the_attempt() {
        let stub = Arc::new(Stub::default());
        let (agent, ledger) = serve(&stub, case("Run ls", None)).await;
        let output = agent.run("Run ls", &config()).await.unwrap();

        assert_eq!(
            *stub.resolved.lock().unwrap(),
            vec![json!({"approved": false})]
        );
        assert!(*stub.archived.lock().unwrap());
        assert_eq!(output.error, None);
        assert_eq!(output.tool_names(), ["workspace_create"]);
        let attempt = &ledger.snapshot("c")[0];
        assert_eq!(attempt.approvals[0]["decision"], "denied");
        assert_eq!(attempt.runs[0].status, "succeeded");
        assert!(
            attempt
                .session_url
                .as_deref()
                .unwrap()
                .ends_with(&format!("/bots/{BOT}/agent/{SESSION}"))
        );
    }

    /// The setup command runs before the session; its `KEY=VALUE` output fills
    /// the prompt the bot receives and is kept on the attempt.
    #[tokio::test]
    async fn setup_output_fills_the_prompt_the_bot_receives() {
        let stub = Arc::new(Stub::default());
        let setup: &[&str] = &["printf", "app_main=abc\\nreview_pr=7\\n"];
        let (agent, ledger) = serve(&stub, case("review PR #{{setup.review_pr}}", Some(setup))).await;
        agent.run("unused", &config()).await.unwrap();

        assert_eq!(*stub.messages.lock().unwrap(), ["review PR #7"]);
        assert_eq!(
            ledger.snapshot("c")[0].setup.as_deref(),
            Some("app_main=abc\nreview_pr=7")
        );
    }

    /// A failing setup fails the attempt with the command and its stderr, and no
    /// session or turn is started against a fixture in an unknown state.
    #[tokio::test]
    async fn failing_setup_fails_the_attempt_before_any_session() {
        let stub = Arc::new(Stub::default());
        let setup: &[&str] = &["sh", "-c", "echo 'reset: gh is not authenticated' >&2; exit 3"];
        let (agent, ledger) = serve(&stub, case("review PR #{{setup.review_pr}}", Some(setup))).await;
        let error = agent.run("unused", &config()).await.unwrap_err().to_string();

        assert!(error.contains("setup command"), "{error}");
        assert!(error.contains("reset: gh is not authenticated"), "{error}");
        assert_eq!(*stub.sessions.lock().unwrap(), 0);
        assert!(stub.messages.lock().unwrap().is_empty());
        let attempt = &ledger.snapshot("c")[0];
        assert!(attempt.error.as_deref().unwrap().contains("exit"), "{attempt:?}");

        // Setup that succeeds without the value the prompt needs fails the same way.
        let stub = Arc::new(Stub::default());
        let setup: &[&str] = &["printf", "review_pr_url=https://example.test/pull/7\\n"];
        let (agent, _) = serve(&stub, case("review PR #{{setup.review_pr}}", Some(setup))).await;
        let error = agent.run("unused", &config()).await.unwrap_err().to_string();
        assert!(error.contains("no `review_pr=` line"), "{error}");
        assert_eq!(*stub.sessions.lock().unwrap(), 0);
    }

    /// A deploy or restart answers a few reads with 502: the attempt rides it out
    /// instead of failing (and cancelling) the run.
    #[tokio::test]
    async fn transient_read_failures_are_retried_not_fatal() {
        let stub = Arc::new(Stub::default());
        stub.flaky.store(2, Ordering::SeqCst);
        let (agent, ledger) = serve(&stub, case("Run ls", None)).await;
        let output = agent.run("Run ls", &config()).await.unwrap();
        assert_eq!(output.error, None);
        assert!(stub.run_reads.load(Ordering::SeqCst) >= 3);
        assert_eq!(stub.cancels.load(Ordering::SeqCst), 0, "the run is not cancelled");
        assert_eq!(ledger.snapshot("c")[0].runs[0].status, "succeeded");
    }

    /// The pending approval is found behind a full page of resolved ones.
    #[tokio::test]
    async fn pending_approvals_are_found_past_the_first_page() {
        let stub = Arc::new(Stub::default());
        stub.filler.store(true, Ordering::SeqCst);
        let (agent, _) = serve(&stub, case("Run ls", None)).await;
        agent.run("Run ls", &config()).await.unwrap();
        assert_eq!(*stub.resolved.lock().unwrap(), vec![json!({"approved": false})]);
        let queries = stub.approval_queries.lock().unwrap().clone();
        assert_eq!(queries[0], "status=pending&limit=100");
        assert_eq!(queries[1], format!("status=pending&limit=100&after={}", Uuid::from_u128(1099)));
        assert_eq!(stub.cancels.load(Ordering::SeqCst), 0, "not mistaken for a parked run");
    }

    /// spice runs each case in a spawned task that dropping the eval never stops, so
    /// on SIGINT the harness cancels the live run and archives its session itself,
    /// before `track` reports the interrupt.
    #[tokio::test]
    async fn an_interrupt_cancels_runs_started_by_the_real_spice_runner() {
        use crate::reporter::Reporter;
        use spice_framework::{Runner, RunnerConfig};
        let stub = Arc::new(Stub::default());
        stub.stuck.store(true, Ordering::SeqCst);
        let resolved = case("Run ls", None);
        let (agent, ledger) = serve(&stub, resolved.clone()).await;
        let live = agent.live.clone();
        let runner = Runner::new(RunnerConfig {
            concurrency: 1,
            default_timeout: Duration::from_secs(60),
            trace_dir: None,
            report_path: None,
            ..Default::default()
        });
        let work = async {
            runner
                .run(spice_framework::suite("s", vec![suite::spice_case(&resolved)]), Arc::new(agent))
                .await;
            Ok((json!({}), false))
        };
        let signal = {
            let stub = stub.clone();
            async move {
                while stub.run_reads.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                "SIGINT"
            }
        };
        let track = Reporter::track(None, ledger, || json!({}), work, live.clone().stop_after(signal));
        let outcome = tokio::time::timeout(Duration::from_secs(20), track).await.expect("the interrupt ends the eval");
        assert_eq!(format!("{:#}", outcome.unwrap_err()), "harness interrupted by SIGINT");
        assert!(stub.cancels.load(Ordering::SeqCst) >= 1, "the live run is cancelled on the server");
        assert!(*stub.archived.lock().unwrap(), "its session is archived");
        assert!(live.check().is_err(), "no new work starts after the interrupt");
    }
}
