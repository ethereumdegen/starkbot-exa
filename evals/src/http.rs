//! Starkbot control-API client and durable-trace reconstruction shared by the
//! suite runner and the collaboration check.
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use spice_framework::{ToolCall, Turn};
use starkbot_core::{Event, Message, Run};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};
use uuid::Uuid;

#[derive(Clone)]
pub struct HttpApi {
    pub client: reqwest::Client,
    pub base: String,
    pub token: String,
}
/// Reject anything but a bare origin: HTTPS, or plain HTTP on loopback only.
pub fn check_origin(base: &str) -> Result<()> {
    let url = reqwest::Url::parse(base).with_context(|| format!("{base:?} is not a URL"))?;
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!(
            "{base:?}: the instance URL must be an origin without credentials, path, query or fragment"
        );
    }
    if url.scheme() != "https"
        && !(url.scheme() == "http"
            && matches!(
                url.host_str(),
                Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
            ))
    {
        bail!("{base:?}: the instance URL must use HTTPS (plain HTTP only on loopback)");
    }
    Ok(())
}
impl HttpApi {
    pub async fn new(base: String, token: String) -> Result<Self> {
        check_origin(&base)?;
        let api = Self {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            base: base.trim_end_matches('/').into(),
            token,
        };
        let response = api
            .client
            .get(format!("{}/api/v3/me", api.base))
            .bearer_auth(&api.token)
            .send()
            .await?;
        if !response.status().is_success() {
            bail!("control API rejected evaluation credential");
        }
        let me: Value = response.json().await?;
        if !matches!(me["user"]["role"].as_str(), Some("admin" | "member"))
            || !matches!(me["credential"]["scope"].as_str(), Some("admin" | "control"))
        {
            bail!("evaluation credential needs a member or admin user and a control or admin scope");
        }
        Ok(api)
    }
    pub async fn request<T: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<T> {
        if (!path.is_empty() && !path.starts_with('/'))
            || path.starts_with("//")
            || path.contains("..")
            || path.contains('#')
        {
            bail!("invalid evaluation API path");
        }
        let mut request = self
            .client
            .request(
                method.parse()?,
                format!("{}/api/v3{path}", self.base),
            )
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .context("control API request failed; check URL/connectivity")?;
        let status = response.status();
        if !status.is_success() {
            return Err(HttpStatus {
                status,
                message: format!(
                    "control API {method} {path}: HTTP {status} (check credentials, scopes, readiness and workspace binding)"
                ),
            }
            .into());
        }
        response
            .json()
            .await
            .context("control API returned invalid JSON")
    }
    /// An idempotent GET retried on transport errors, 5xx and 429 with exponential
    /// backoff (0.5 s doubling to 8 s) for up to `budget`; other failures return at once.
    /// Only GETs: a POST is never retried blindly.
    pub async fn get_retrying<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        budget: Duration,
    ) -> Result<T> {
        let started = tokio::time::Instant::now();
        let mut delay = Duration::from_millis(500);
        loop {
            match self.request("GET", path, None).await {
                Err(error) if transient(&error) && started.elapsed() + delay <= budget => {
                    eprintln!("warning: {error:#}; retrying in {delay:?}");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(8));
                }
                result => return result,
            }
        }
    }
    pub async fn command(
        &self,
        operation: &str,
        resource_id: Uuid,
        payload: Value,
    ) -> Result<Value> {
        self.request("POST", "/commands", Some(json!({"id":Uuid::new_v4(),"operation":operation,"resource_id":resource_id,"payload":payload}))).await
    }
    /// Complete durable event trace of one of `bot`'s runs, paged by cursor.
    pub async fn trace(&self, bot: Uuid, run: Uuid) -> Result<Vec<Event>> {
        let mut events = vec![];
        let mut after = 0;
        loop {
            let page: Vec<Event> = self
                .get_retrying(
                    &format!("/bots/{bot}/runs/{run}/trace?after={after}&limit=1000"),
                    RETRY_BUDGET,
                )
                .await?;
            if page.is_empty() {
                break;
            }
            for event in &page {
                if event.id <= after {
                    bail!("trace cursor did not advance");
                }
                after = event.id;
            }
            let count = page.len();
            events.extend(page);
            if events.len() > 100_000 {
                bail!("trace exceeds evaluation event bound");
            }
            if count < 1000 {
                break;
            }
        }
        Ok(events)
    }
}
/// A non-success HTTP answer; keeps the status so callers can tell transient failures.
#[derive(Debug)]
pub struct HttpStatus {
    pub status: reqwest::StatusCode,
    message: String,
}
impl std::fmt::Display for HttpStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}
impl std::error::Error for HttpStatus {}
/// A transport failure (connect, reset, timeout), a 5xx or a 429.
pub fn transient(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|error| !error.is_decode())
            || cause.downcast_ref::<HttpStatus>().is_some_and(|http| {
                http.status.is_server_error()
                    || http.status == reqwest::StatusCode::TOO_MANY_REQUESTS
            })
    })
}
/// How long an idempotent GET keeps retrying transient failures (a deploy or restart).
pub const RETRY_BUDGET: Duration = Duration::from_secs(60);

impl LiveRuns {
    /// Resolves with `signal`'s name once the live runs it interrupted are cancelled
    /// (bounded by [`INTERRUPT_CANCEL`]), so the caller uploads partial results only
    /// after the server stopped the eval's work.
    pub async fn stop_after(
        self: Arc<Self>,
        signal: impl Future<Output = &'static str>,
    ) -> &'static str {
        let signal = signal.await;
        eprintln!("{signal}: cancelling the eval's live runs");
        self.stop(INTERRUPT_CANCEL).await;
        signal
    }
}
/// Longest the harness spends cancelling live runs after SIGINT/SIGTERM.
pub const INTERRUPT_CANCEL: Duration = Duration::from_secs(10);

/// Every run and archivable session the eval's attempts have live on the server.
/// spice runs each case in its own spawned task, which dropping the eval never stops,
/// so on a signal the harness cancels what is tracked here itself ([`LiveRuns::stop`]).
pub struct LiveRuns {
    api: HttpApi,
    bot: Uuid,
    state: std::sync::Mutex<Live>,
}
#[derive(Default)]
struct Live {
    stopping: bool,
    runs: HashSet<Uuid>,
    sessions: HashSet<Uuid>,
}
impl LiveRuns {
    pub fn new(api: HttpApi, bot: Uuid) -> Self {
        Self { api, bot, state: Default::default() }
    }
    /// Fails once the harness is stopping, so no attempt starts new remote work.
    pub fn check(&self) -> Result<()> {
        if self.state.lock().unwrap().stopping {
            bail!("harness interrupted; not starting new work");
        }
        Ok(())
    }
    /// Track a session to archive if the harness is interrupted.
    pub fn session(&self, session: Uuid) {
        self.state.lock().unwrap().sessions.insert(session);
    }
    pub fn session_done(&self, session: Uuid) {
        self.state.lock().unwrap().sessions.remove(&session);
    }
    /// Track `run` until the returned guard is dropped. A guard dropped before
    /// [`RunGuard::finish`] (the attempt failed mid-run) cancels the run. A run that
    /// starts while the harness is stopping is cancelled at once and fails the attempt.
    pub async fn track(self: &Arc<Self>, run: Uuid) -> Result<RunGuard> {
        let stopping = {
            let mut state = self.state.lock().unwrap();
            state.runs.insert(run);
            state.stopping
        };
        let guard = RunGuard { live: self.clone(), run: Some(run) };
        if stopping {
            drop(guard);
            bail!("harness interrupted; run {run} cancelled");
        }
        Ok(guard)
    }
    async fn cancel(&self, run: Uuid) -> Result<()> {
        let _: Run = self
            .api
            .request("POST", &format!("/bots/{}/runs/{run}/cancel", self.bot), None)
            .await?;
        Ok(())
    }
    /// On SIGINT/SIGTERM: stop new work, then cancel every live run and archive every
    /// tracked session, within [`INTERRUPT_CANCEL`] in all.
    pub async fn stop(&self, budget: Duration) {
        let (runs, sessions) = {
            let mut state = self.state.lock().unwrap();
            state.stopping = true;
            (
                state.runs.iter().copied().collect::<Vec<_>>(),
                state.sessions.iter().copied().collect::<Vec<_>>(),
            )
        };
        let work = async {
            let mut tasks = tokio::task::JoinSet::new();
            for run in runs {
                let live = (self.api.clone(), self.bot);
                tasks.spawn(async move {
                    let result: Result<Run> = live.0.request("POST", &format!("/bots/{}/runs/{run}/cancel", live.1), None).await;
                    if let Err(error) = result {
                        eprintln!("Could not cancel run {run} ({error:#}); inspect it before resubmitting.");
                    }
                });
            }
            while tasks.join_next().await.is_some() {}
            for session in sessions {
                let result: Result<Value> = self
                    .api
                    .request("PATCH", &format!("/bots/{}/sessions/{session}", self.bot), Some(json!({"archived": true})))
                    .await;
                if let Err(error) = result {
                    eprintln!("Could not archive session {session} ({error:#}).");
                }
            }
        };
        if tokio::time::timeout(budget, work).await.is_err() {
            eprintln!("Cancelling live runs took over {budget:?}; inspect the bot's sessions before resubmitting.");
        }
    }
}
/// One tracked run (see [`LiveRuns::track`]).
pub struct RunGuard {
    live: Arc<LiveRuns>,
    run: Option<Uuid>,
}
impl RunGuard {
    /// The run reached a terminal state: stop tracking it without cancelling.
    pub fn finish(mut self) {
        if let Some(run) = self.run.take() {
            self.live.state.lock().unwrap().runs.remove(&run);
        }
    }
}
impl Drop for RunGuard {
    fn drop(&mut self) {
        if let Some(run) = self.run.take() {
            self.live.state.lock().unwrap().runs.remove(&run);
            let live = self.live.clone();
            tokio::spawn(async move {
                if live.cancel(run).await.is_err() {
                    eprintln!(
                        "Could not confirm cancellation of run {run}; inspect it before resubmitting."
                    );
                }
            });
        }
    }
}

// Events, not final assistant assertions, are authoritative. Result attachment
// uses tool-call IDs and rejects orphan/duplicate results instead of guessing.
pub fn reconstruct(events: &[Event]) -> Result<Vec<Turn>> {
    let mut turns: Vec<Turn> = vec![];
    let mut calls = HashMap::new();
    let mut results = HashSet::new();
    let mut start = None;
    for event in events {
        match event.kind.as_str() {
            "turn_start" => start = Some(event.created_at),
            "message" => {
                let message: Message = serde_json::from_value(
                    event.data.get("message").unwrap_or(&event.data).clone(),
                )?;
                if message.role == "assistant" {
                    let index = turns.len();
                    for call in &message.tool_calls {
                        if calls.insert(call.id.clone(), index).is_some() {
                            bail!("duplicate tool call ID in trace");
                        }
                    }
                    turns.push(Turn {
                        index,
                        output_text: Some(message.text),
                        tool_calls: message
                            .tool_calls
                            .into_iter()
                            .map(|c| ToolCall {
                                id: c.id,
                                name: c.name,
                                arguments: c.arguments,
                            })
                            .collect(),
                        tool_results: vec![],
                        stop_reason: None,
                        duration: Duration::ZERO,
                    });
                } else if message.role == "tool" {
                    let id = message.tool_call_id.context("tool message lacks call ID")?;
                    let index = *calls.get(&id).context("orphan tool message")?;
                    let result: Value = serde_json::from_str(&message.text)
                        .context("tool message does not contain complete ToolResult JSON")?;
                    if results.insert(id.clone()) {
                        turns[index]
                            .tool_results
                            .push(json!({"tool_call_id":id,"result":result}));
                    }
                }
            }
            "tool_result" => {
                let id = event
                    .data
                    .get("tool_call_id")
                    .or_else(|| event.data.get("call_id"))
                    .or_else(|| event.data.get("id"))
                    .and_then(Value::as_str)
                    .context("tool_result lacks call ID")?;
                let index = *calls.get(id).context("orphan tool_result in trace")?;
                let result = event
                    .data
                    .get("result")
                    .context("tool_result lacks complete result")?;
                if results.insert(id.to_owned()) {
                    turns[index]
                        .tool_results
                        .push(json!({"tool_call_id":id,"result":result}));
                }
            }
            "turn_end" => {
                if let (Some(started), Some(turn)) = (start.take(), turns.last_mut()) {
                    turn.duration = (event.created_at - started).to_std().unwrap_or_default();
                }
            }
            _ => {}
        }
    }
    if calls.keys().any(|id| !results.contains(id)) {
        bail!("incomplete trace: assistant tool call has no recorded result");
    }
    if turns.is_empty() {
        bail!("trace contains no complete assistant messages");
    }
    Ok(turns)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn empty_trace_is_not_success() {
        assert!(reconstruct(&[]).is_err());
    }
    fn event(id: i64, kind: &str, data: Value) -> Event {
        Event {
            id,
            run_id: Uuid::nil(),
            kind: kind.into(),
            data,
            created_at: "2026-01-01T00:00:00Z".parse().unwrap(),
        }
    }
    #[test]
    fn reconstructs_multiple_turns_and_exact_error_result() {
        let events = vec![
            event(
                1,
                "message",
                json!({"message":{"role":"assistant","text":"checking","tool_calls":[{"id":"a","name":"test","arguments":{"cmd":"sh fixture/test.sh"}}]}}),
            ),
            event(
                2,
                "tool_result",
                json!({"tool_call_id":"a","result":{"content":{"exit_code":1,"output":"failed assertion"},"is_error":true}}),
            ),
            event(
                3,
                "message",
                json!({"message":{"role":"tool","text":"{\"content\":{\"exit_code\":1,\"output\":\"failed assertion\"},\"is_error\":true}","tool_call_id":"a"}}),
            ),
            event(
                4,
                "message",
                json!({"message":{"role":"assistant","text":"The test failed.","tool_calls":[]}}),
            ),
        ];
        let turns = reconstruct(&events).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].tool_results.len(), 1);
        assert_eq!(
            turns[0].tool_results[0]["result"]["content"]["exit_code"],
            1
        );
        assert_eq!(turns[0].tool_results[0]["result"]["is_error"], true);
        assert_eq!(turns[1].output_text.as_deref(), Some("The test failed."));
    }
    #[test]
    fn rejects_orphan_and_incomplete_traces() {
        assert!(
            reconstruct(&[event(
                1,
                "tool_result",
                json!({"tool_call_id":"missing","result":{"is_error":false,"content":{}}})
            )])
            .is_err()
        );
        assert!(reconstruct(&[event(1,"message",json!({"message":{"role":"assistant","tool_calls":[{"id":"missing","name":"read","arguments":{"path":"README.md"}}]}}))]).is_err());
    }
}
