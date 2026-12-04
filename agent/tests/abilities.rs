// Todo completion nudge and skill bootstraps against a scripted loopback Responses provider.
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};
use starkbot_agent::{AgentConfig, ProviderConfig, Runtime, ToolAction, run};
use starkbot_core::{Message, RunStatus, ToolCall, ToolDefinition, ToolResult};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Serves one scripted `response.completed` per request; records every request body.
struct FakeProvider {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
}
async fn fake_provider(script: Vec<Vec<Value>>) -> FakeProvider {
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
                let mut chunk = [0u8; 8192];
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
            let output = script
                .next()
                .expect("provider called more often than scripted");
            let event = json!({"type":"response.completed","response":{"status":"completed","output":output,"usage":{"input_tokens":1,"output_tokens":1}}});
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: {event}\n\n"
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.ok();
        }
    });
    FakeProvider { url, requests }
}
fn text(text: &str) -> Vec<Value> {
    vec![
        json!({"type":"message","status":"completed","content":[{"type":"output_text","text":text}]}),
    ]
}
fn call(id: &str, name: &str, arguments: Value) -> Vec<Value> {
    vec![
        json!({"type":"function_call","status":"completed","call_id":id,"name":name,"arguments":arguments.to_string()}),
    ]
}

struct Fake {
    transcript: Mutex<Vec<Message>>,
    workspace: Option<Uuid>,
    tools: Mutex<Vec<ToolCall>>,
}
impl Fake {
    fn new(transcript: Vec<Message>, workspace: Option<Uuid>) -> Self {
        Self {
            transcript: Mutex::new(transcript),
            workspace,
            tools: Mutex::new(vec![]),
        }
    }
    fn transcript(&self) -> Vec<Message> {
        self.transcript.lock().unwrap().clone()
    }
}
#[async_trait]
impl Runtime for Fake {
    async fn emit(&self, _kind: &str, _data: Value) -> Result<()> {
        Ok(())
    }
    async fn load_messages(&self) -> Result<Vec<Message>> {
        Ok(self.transcript())
    }
    async fn save_message(&self, message: &Message) -> Result<()> {
        self.transcript.lock().unwrap().push(message.clone());
        Ok(())
    }
    async fn replace_context(&self, _messages: Vec<Message>) -> Result<()> {
        panic!("tests stay below the compaction threshold")
    }
    async fn workspace_id(&self) -> Result<Option<Uuid>> {
        Ok(self.workspace)
    }
    async fn tool(&self, call: &ToolCall, _cancel: &CancellationToken) -> Result<ToolAction> {
        self.tools.lock().unwrap().push(call.clone());
        Ok(ToolAction::Completed(ToolResult::success(
            json!({"ok":true}),
        )))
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

fn config(url: &str) -> AgentConfig {
    AgentConfig {
        provider: ProviderConfig {
            provider: "openai".into(),
            model: "gpt-test".into(),
            api_key: "unused-test-key".into(),
            base_url: url.into(),
            max_output_tokens: 1024,
        },
        instructions: "test".into(),
        max_turns: 8,
        context_bytes: 256 * 1024,
    }
}
fn tools(names: &[&str]) -> Vec<ToolDefinition> {
    let mut tools: Vec<_> = names
        .iter()
        .filter(|name| **name != "todo")
        .map(|name| ToolDefinition {
            name: (*name).into(),
            description: (*name).into(),
            parameters: json!({"type":"object","properties":{}}),
        })
        .collect();
    if names.contains(&"todo") {
        tools.extend(
            starkbot_agent::definitions()
                .into_iter()
                .filter(|t| t.name == "todo"),
        );
    }
    tools
}
fn reminders(messages: &[Message]) -> usize {
    messages
        .iter()
        .filter(|m| {
            m.provider_data
                .as_ref()
                .is_some_and(|v| v["todo_reminder"] == true)
        })
        .count()
}
fn user(text: &str, data: Option<Value>) -> Message {
    let mut message = Message::text("user", text);
    message.provider_data = data;
    message
}

#[tokio::test]
async fn open_todo_nudges_exactly_once_then_succeeds() {
    let provider = fake_provider(vec![
        call(
            "call_init",
            "todo",
            json!({"op":"init","items":["inspect","fix"]}),
        ),
        text("Finished early"),
        text("Still finishing"),
    ])
    .await;
    let runtime = Fake::new(vec![user("fix the bug", None)], None);
    let cancel = CancellationToken::new();
    let outcome = run(&config(&provider.url), &runtime, &tools(&["todo"]), &cancel)
        .await
        .unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded, "{:?}", outcome.error);
    assert_eq!(outcome.final_text, "Still finishing");
    let transcript = runtime.transcript();
    assert_eq!(reminders(&transcript), 1);
    let reminder = transcript
        .iter()
        .find(|m| {
            m.provider_data
                .as_ref()
                .is_some_and(|v| v["todo_reminder"] == true)
        })
        .unwrap();
    assert!(
        reminder.text.starts_with("<system-reminder>") && reminder.text.contains("[>] inspect"),
        "{}",
        reminder.text
    );
    let result = transcript.iter().find(|m| m.role == "tool").unwrap();
    assert_eq!(
        result.provider_data.as_ref().unwrap()["todo"][0]["tasks"][0]["status"],
        "in_progress"
    );
    let requests = provider.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].to_string().contains("system-reminder"));
    assert!(!requests[1].to_string().contains("system-reminder"));
    assert!(
        runtime.tools.lock().unwrap().is_empty(),
        "todo is agent-owned"
    );
}

#[tokio::test]
async fn closed_todo_does_not_nudge() {
    let provider = fake_provider(vec![
        call(
            "call_init",
            "todo",
            json!({"op":"init","items":["inspect"]}),
        ),
        call("call_done", "todo", json!({"op":"done"})),
        text("All done"),
    ])
    .await;
    let runtime = Fake::new(vec![user("fix the bug", None)], None);
    let outcome = run(
        &config(&provider.url),
        &runtime,
        &tools(&["todo"]),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded, "{:?}", outcome.error);
    assert_eq!(reminders(&runtime.transcript()), 0);
    assert_eq!(provider.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn skill_list_bootstrap_runs_once_per_workspace_only_with_skill_tool() {
    let workspace = Uuid::new_v4();
    let provider = fake_provider(vec![text("one"), text("two"), text("three")]).await;
    let runtime = Fake::new(vec![user("look around", None)], Some(workspace));
    let config = config(&provider.url);
    let with_skill = tools(&["read", "skill"]);
    run(&config, &runtime, &with_skill, &CancellationToken::new())
        .await
        .unwrap();
    runtime.transcript.lock().unwrap().push(user("again", None));
    run(&config, &runtime, &with_skill, &CancellationToken::new())
        .await
        .unwrap();
    let calls: Vec<(String, Value)> = runtime
        .tools
        .lock()
        .unwrap()
        .iter()
        .map(|c| (c.name.clone(), c.arguments.clone()))
        .collect();
    assert_eq!(
        calls,
        vec![
            (
                "read".into(),
                json!({"path":"AGENTS.md","offset":1,"limit":200})
            ),
            ("skill".into(), json!({"op":"list"})),
        ]
    );
    let bootstrap: Vec<_> = runtime
        .transcript()
        .into_iter()
        .filter(|m| {
            m.provider_data
                .as_ref()
                .is_some_and(|v| v["repo_context"] == json!(workspace))
        })
        .collect();
    assert_eq!(bootstrap.len(), 1);
    assert_eq!(bootstrap[0].tool_calls.len(), 2);

    let runtime = Fake::new(vec![user("look around", None)], Some(workspace));
    run(
        &config,
        &runtime,
        &tools(&["read"]),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let names: Vec<_> = runtime
        .tools
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.name.clone())
        .collect();
    assert_eq!(names, vec!["read".to_string()]);
}

#[tokio::test]
async fn invoke_skill_synthesizes_exactly_one_load() {
    let provider = fake_provider(vec![text("loaded"), text("next")]).await;
    let config = config(&provider.url);
    let runtime = Fake::new(
        vec![user(
            "deploy please",
            Some(json!({"invoke_skill":"deploy"})),
        )],
        None,
    );
    let with_skill = tools(&["skill"]);
    let outcome = run(&config, &runtime, &with_skill, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded, "{:?}", outcome.error);
    runtime
        .transcript
        .lock()
        .unwrap()
        .push(user("follow up", None));
    run(&config, &runtime, &with_skill, &CancellationToken::new())
        .await
        .unwrap();
    let calls: Vec<Value> = runtime
        .tools
        .lock()
        .unwrap()
        .iter()
        .map(|c| c.arguments.clone())
        .collect();
    assert_eq!(calls, vec![json!({"op":"load","name":"deploy"})]);
    // The load call and its result precede the model's first request.
    assert!(
        provider.requests.lock().unwrap()[0]
            .to_string()
            .contains("function_call_output")
    );

    let provider = fake_provider(vec![text("no skill tool")]).await;
    let runtime = Fake::new(
        vec![user(
            "deploy please",
            Some(json!({"invoke_skill":"deploy"})),
        )],
        None,
    );
    run(
        &self::config(&provider.url),
        &runtime,
        &tools(&["read"]),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(runtime.tools.lock().unwrap().is_empty());
}
