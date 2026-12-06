// Context compaction against a scripted loopback Responses provider.
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};
use starkbot_agent::{AgentConfig, ProviderConfig, Runtime, ToolAction, run};
use starkbot_core::{Message, RunStatus, ToolCall, ToolResult};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const SUMMARY_PROMPT: &str = "Create a factual compact continuation summary";

/// Answers each request with the next scripted SSE event; records request bodies.
async fn provider(script: Vec<Value>) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = requests.clone();
    tokio::spawn(async move {
        let mut script = script.into_iter();
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = Vec::new();
            let body = loop {
                let mut chunk = [0u8; 65536];
                let read = socket.read(&mut chunk).await.unwrap();
                assert!(read > 0, "request ended early");
                buffer.extend_from_slice(&chunk[..read]);
                let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buffer[..end]).to_ascii_lowercase();
                let length: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                if buffer.len() >= end + 4 + length {
                    break serde_json::from_slice::<Value>(&buffer[end + 4..end + 4 + length])
                        .unwrap();
                }
            };
            recorded.lock().unwrap().push(body);
            let event = script.next().expect("provider called more often than scripted");
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {event}\n\n"
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.ok();
        }
    });
    (url, requests)
}

fn completed(text: &str) -> Value {
    json!({"type":"response.completed","response":{"status":"completed","output":[
        {"type":"message","status":"completed","content":[{"type":"output_text","text":text}]}
    ],"usage":{"input_tokens":1,"output_tokens":1}}})
}
fn output_limit_reached() -> Value {
    json!({"type":"response.incomplete","response":{"status":"incomplete",
        "incomplete_details":{"reason":"max_output_tokens"},"output":[],
        "usage":{"input_tokens":1,"output_tokens":8192}}})
}

struct Fake {
    transcript: Mutex<Vec<Message>>,
    replaced: Mutex<Option<Vec<Message>>>,
}
#[async_trait]
impl Runtime for Fake {
    async fn emit(&self, _kind: &str, _data: Value) -> Result<()> {
        Ok(())
    }
    async fn load_messages(&self) -> Result<Vec<Message>> {
        Ok(self.transcript.lock().unwrap().clone())
    }
    async fn save_message(&self, message: &Message) -> Result<()> {
        self.transcript.lock().unwrap().push(message.clone());
        Ok(())
    }
    async fn replace_context(&self, messages: Vec<Message>) -> Result<()> {
        *self.replaced.lock().unwrap() = Some(messages);
        Ok(())
    }
    async fn workspace_id(&self) -> Result<Option<Uuid>> {
        Ok(None)
    }
    async fn checkout_target(&self, _call: &ToolCall) -> Result<Option<(Uuid, String)>> {
        Ok(None)
    }
    async fn tool(&self, _call: &ToolCall, _cancel: &CancellationToken) -> Result<ToolAction> {
        Ok(ToolAction::Completed(ToolResult::success(json!({"ok":true}))))
    }
    async fn steering(&self) -> Result<Vec<Message>> {
        Ok(vec![])
    }
    async fn cancelled(&self) -> Result<bool> {
        Ok(false)
    }
    async fn authorize_effect(&self) -> Result<()> {
        Ok(())
    }
}

/// Completed tool exchanges that together exceed the context budget, then a fresh user turn.
fn oversized_history() -> Vec<Message> {
    let mut messages = vec![Message::text("user", "add lessons to the curriculum")];
    for i in 0..4 {
        let id = format!("read_{i}");
        let mut assistant = Message::text("assistant", "");
        assistant.tool_calls.push(ToolCall {
            id: id.clone(),
            name: "read".into(),
            arguments: json!({"path":"content/curriculum.json"}),
        });
        messages.push(assistant);
        let mut result = Message::text(
            "tool",
            serde_json::to_string(&ToolResult::success(json!({"text":"x".repeat(12_000)}))).unwrap(),
        );
        result.tool_call_id = Some(id);
        messages.push(result);
    }
    messages.push(Message::text("user", "continue"));
    messages
}

/// Production failure (2026-12-05): the summary call was capped at 2048 output
/// tokens while the prompt asked for ~55 KB, so a reasoning model hit the limit
/// and the run failed mid-task. The summary now uses the run's output allowance
/// with a target that fits it, and one output-limit failure retries smaller.
#[tokio::test]
async fn compaction_fits_the_output_allowance_and_retries_once_after_the_limit() {
    let (url, requests) = provider(vec![
        output_limit_reached(),
        completed("Goal: add lessons. Read content/curriculum.json four times; no edits yet."),
        completed("Done."),
    ])
    .await;
    let runtime = Fake {
        transcript: Mutex::new(oversized_history()),
        replaced: Mutex::new(None),
    };
    let config = AgentConfig {
        provider: ProviderConfig {
            provider: "openai".into(),
            model: "gpt-test".into(),
            api_key: "unused-test-key".into(),
            bearer: None,
            base_url: url,
            max_output_tokens: 8192,
        },
        instructions: "test".into(),
        max_turns: 4,
        context_bytes: 32 * 1024,
    };
    let outcome = run(&config, &runtime, &[], &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded, "{:?}", outcome.error);

    let requests = requests.lock().unwrap();
    let summaries: Vec<&Value> = requests
        .iter()
        .filter(|r| r["instructions"].as_str().is_some_and(|i| i.starts_with(SUMMARY_PROMPT)))
        .collect();
    assert_eq!(summaries.len(), 2, "one failed attempt and one retry");
    let target = |request: &Value| -> usize {
        let instructions = request["instructions"].as_str().unwrap();
        let after = instructions.split("Target at most ").nth(1).unwrap();
        after.split(' ').next().unwrap().parse().unwrap()
    };
    for request in &summaries {
        assert_eq!(request["max_output_tokens"], 8192, "summary uses the run's allowance");
        assert!(target(request) <= 8192 * 2, "requested size fits the allowance");
    }
    assert_eq!(target(summaries[1]), target(summaries[0]) / 2, "retry asks for half");
    assert!(
        runtime.replaced.lock().unwrap().is_some(),
        "the compacted context replaced the history"
    );
}

#[tokio::test]
async fn a_second_output_limit_failure_still_fails_the_run_clearly() {
    let (url, _requests) = provider(vec![output_limit_reached(), output_limit_reached()]).await;
    let runtime = Fake {
        transcript: Mutex::new(oversized_history()),
        replaced: Mutex::new(None),
    };
    let config = AgentConfig {
        provider: ProviderConfig {
            provider: "openai".into(),
            model: "gpt-test".into(),
            api_key: "unused-test-key".into(),
            bearer: None,
            base_url: url,
            max_output_tokens: 8192,
        },
        instructions: "test".into(),
        max_turns: 4,
        context_bytes: 32 * 1024,
    };
    let outcome = run(&config, &runtime, &[], &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(outcome.status, RunStatus::Failed);
    assert!(outcome.error.unwrap().starts_with("Context compaction failed"));
    assert!(runtime.replaced.lock().unwrap().is_none());
}
