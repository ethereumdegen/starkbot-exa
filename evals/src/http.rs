//! Starkbot control-API client and durable-trace reconstruction shared by the
//! suite runner and the collaboration check.
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use spice_framework::{ToolCall, Turn};
use starkbot_core::{Event, Message, Run};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use uuid::Uuid;

#[derive(Clone)]
pub struct HttpApi {
    pub client: reqwest::Client,
    pub base: String,
    pub token: String,
    pub project_id: Uuid,
}
impl HttpApi {
    pub async fn new(base: String, token: String, project_id: Uuid) -> Result<Self> {
        let url = reqwest::Url::parse(&base)?;
        if url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/"
            || url.query().is_some()
            || url.fragment().is_some()
        {
            bail!("control API requires an origin without credentials, path, query or fragment");
        }
        if url.scheme() != "https"
            && !(url.scheme() == "http"
                && matches!(
                    url.host_str(),
                    Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
                ))
        {
            bail!("control API requires HTTPS except loopback");
        }
        let api = Self {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(30))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            base: base.trim_end_matches('/').into(),
            token,
            project_id,
        };
        let response = api
            .client
            .get(format!("{}/api/v2/me", api.base))
            .bearer_auth(&api.token)
            .send()
            .await?;
        if !response.status().is_success() {
            bail!("control API rejected evaluation credential");
        }
        let me: Value = response.json().await?;
        let project = project_id.to_string();
        if !me["projects"].as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item["id"].as_str() == Some(project.as_str())
                    && matches!(item["role"].as_str(), Some("admin" | "member"))
            })
        }) {
            bail!("evaluation credential must have control authority in the selected project");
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
            bail!("invalid project-relative evaluation API path");
        }
        let mut request = self
            .client
            .request(
                method.parse()?,
                format!("{}/api/v2/projects/{}{path}", self.base, self.project_id),
            )
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .context("control API request failed; check URL/connectivity")?;
        if !response.status().is_success() {
            bail!(
                "control API {method} {path}: HTTP {} (check credentials, scopes, readiness and workspace binding)",
                response.status()
            );
        }
        response
            .json()
            .await
            .context("control API returned invalid JSON")
    }
    pub async fn command(
        &self,
        operation: &str,
        resource_id: Uuid,
        payload: Value,
    ) -> Result<Value> {
        self.request("POST", "/commands", Some(json!({"id":Uuid::new_v4(),"operation":operation,"resource_id":resource_id,"payload":payload}))).await
    }
    /// Complete durable event trace of one run, paged by cursor.
    pub async fn trace(&self, run: Uuid) -> Result<Vec<Event>> {
        let mut events = vec![];
        let mut after = 0;
        loop {
            let page: Vec<Event> = self
                .request(
                    "GET",
                    &format!("/runs/{run}/trace?after={after}&limit=1000"),
                    None,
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
pub struct CancelOnDrop {
    pub api: HttpApi,
    pub run: Option<Uuid>,
}
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(run) = self.run.take() {
            let api = self.api.clone();
            tokio::spawn(async move {
                let result = api
                    .request::<Run>("POST", &format!("/runs/{run}/cancel"), None)
                    .await;
                if result.is_err() {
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
