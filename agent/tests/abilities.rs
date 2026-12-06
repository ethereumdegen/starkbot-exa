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
    /// Dirs of checkouts other sessions cloned into the shared workspace.
    shared: Vec<&'static str>,
}
impl Fake {
    fn new(transcript: Vec<Message>, workspace: Option<Uuid>) -> Self {
        Self {
            transcript: Mutex::new(transcript),
            workspace,
            tools: Mutex::new(vec![]),
            shared: vec![],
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
    async fn checkout_target(&self, call: &ToolCall) -> Result<Option<(Uuid, String)>> {
        // Mirrors resolution: `repo` names a checkout by dir or owner/name.
        let requested = call.arguments["repo"].as_str().map(|repo| repo.rsplit('/').next().unwrap());
        Ok(self.workspace.zip(
            requested.and_then(|dir| self.shared.iter().find(|shared| **shared == dir)).map(|dir| dir.to_string()),
        ))
    }
    async fn tool(&self, call: &ToolCall, _cancel: &CancellationToken) -> Result<ToolAction> {
        self.tools.lock().unwrap().push(call.clone());
        if call.name == "repo_clone" {
            // Mirrors the executor: the checkout dir is the repository name.
            let repo = call.arguments["repo"].as_str().unwrap();
            let dir = repo.rsplit('/').next().unwrap();
            return Ok(ToolAction::Completed(ToolResult::success(
                json!({"workspace_id":self.workspace,"repo":repo,"dir":dir}),
            )));
        }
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
            bearer: None,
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

#[tokio::test]
async fn checkout_bootstrap_runs_once_per_checkout_and_survives_compaction() {
    let workspace = Uuid::new_v4();
    // An earlier compaction already loaded the workspace context and acme/api's checkout.
    let summary = user(
        "Continuation summary",
        Some(json!({"compacted":true,"repo_context":workspace,
            "checkout_contexts":[{"workspace_id":workspace,"dir":"api"}]})),
    );
    let both = |a: Vec<Value>, b: Vec<Value>| a.into_iter().chain(b).collect::<Vec<_>>();
    let provider = fake_provider(vec![
        both(
            call("clone_1", "repo_clone", json!({"repo":"ethereumdegen/reclipr"})),
            call("early_read", "read", json!({"repo":"reclipr","path":"README.md"})),
        ),
        both(
            call("clone_2", "repo_clone", json!({"repo":"ethereumdegen/reclipr"})),
            call("clone_3", "repo_clone", json!({"repo":"acme/api"})),
        ),
        text("done"),
    ])
    .await;
    let runtime = Fake::new(vec![summary, user("inspect reclipr", None)], Some(workspace));
    let outcome = run(
        &config(&provider.url),
        &runtime,
        &tools(&["read", "skill", "repo_clone"]),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded);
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
            ("repo_clone".into(), json!({"repo":"ethereumdegen/reclipr"})),
            (
                "read".into(),
                json!({"repo":"reclipr","path":"AGENTS.md","offset":1,"limit":200})
            ),
            ("skill".into(), json!({"op":"list","repo":"reclipr"})),
            ("repo_clone".into(), json!({"repo":"ethereumdegen/reclipr"})),
            ("repo_clone".into(), json!({"repo":"acme/api"})),
        ],
        "one bootstrap for the new checkout; none for re-clones or the compacted one"
    );
    let transcript = runtime.transcript();
    let blocked = transcript
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("early_read"))
        .unwrap();
    assert!(blocked.is_error && blocked.text.contains("cloned during the current tool batch"));
    let markers: Vec<_> = transcript
        .iter()
        .filter_map(|m| m.provider_data.as_ref())
        .filter(|v| v.get("checkout_context").is_some())
        .collect();
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0]["checkout_context"], json!({"workspace_id":workspace,"dir":"reclipr"}));
    assert_eq!(provider.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn two_clones_in_one_batch_each_get_agents_md_and_skills_exactly_once() {
    let workspace = Uuid::new_v4();
    let loaded = user("Earlier", Some(json!({"compacted":true,"repo_context":workspace})));
    let provider = fake_provider(vec![
        call("clone_a", "repo_clone", json!({"repo":"ethereumdegen/reclipr"}))
            .into_iter()
            .chain(call("clone_b", "repo_clone", json!({"repo":"acme/api"})))
            .collect(),
        text("done"),
    ])
    .await;
    let runtime = Fake::new(vec![loaded, user("clone both", None)], Some(workspace));
    let outcome = run(
        &config(&provider.url),
        &runtime,
        &tools(&["read", "skill", "repo_clone"]),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded);
    let calls: Vec<(String, Value)> = runtime
        .tools
        .lock()
        .unwrap()
        .iter()
        .map(|c| (c.name.clone(), c.arguments.clone()))
        .collect();
    let bootstrap = |dir: &str| {
        vec![
            (
                "read".to_owned(),
                json!({"repo":dir,"path":"AGENTS.md","offset":1,"limit":200}),
            ),
            ("skill".to_owned(), json!({"op":"list","repo":dir})),
        ]
    };
    let mut expected = vec![
        ("repo_clone".to_owned(), json!({"repo":"ethereumdegen/reclipr"})),
        ("repo_clone".to_owned(), json!({"repo":"acme/api"})),
    ];
    expected.extend(bootstrap("reclipr"));
    expected.extend(bootstrap("api"));
    assert_eq!(calls, expected);
    assert!(
        runtime
            .transcript()
            .iter()
            .filter(|m| m.role == "tool")
            .all(|m| !m.is_error),
        "no bootstrap call may be refused"
    );
}

#[tokio::test]
async fn first_target_of_a_shared_checkout_this_session_did_not_clone_bootstraps_it_once() {
    let workspace = Uuid::new_v4();
    // This session attached to the bot's workspace, where another session cloned reclipr.
    let loaded = user("Earlier", Some(json!({"compacted":true,"repo_context":workspace})));
    let provider = fake_provider(vec![
        call("early_read", "read", json!({"repo":"ethereumdegen/reclipr","path":"README.md"})),
        call("read_again", "read", json!({"repo":"reclipr","path":"README.md"})),
        call("write", "write", json!({"repo":"reclipr","path":"B.md","content":"b"})),
        text("done"),
    ])
    .await;
    let mut runtime = Fake::new(vec![loaded, user("what is in reclipr?", None)], Some(workspace));
    runtime.shared = vec!["reclipr"];
    let outcome = run(
        &config(&provider.url),
        &runtime,
        &tools(&["read", "write", "skill"]),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(outcome.status, RunStatus::Succeeded);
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
                json!({"repo":"reclipr","path":"AGENTS.md","offset":1,"limit":200})
            ),
            ("skill".into(), json!({"op":"list","repo":"reclipr"})),
            ("read".into(), json!({"repo":"reclipr","path":"README.md"})),
            ("write".into(), json!({"repo":"reclipr","path":"B.md","content":"b"})),
        ],
        "the first targeting call waits for one bootstrap; later calls run directly"
    );
    let transcript = runtime.transcript();
    let refused = transcript
        .iter()
        .find(|m| m.tool_call_id.as_deref() == Some("early_read"))
        .unwrap();
    assert!(refused.is_error && refused.text.contains("not loaded the instructions"), "{}", refused.text);
    let markers = transcript
        .iter()
        .filter_map(|m| m.provider_data.as_ref())
        .filter(|v| v.get("checkout_context").is_some())
        .count();
    assert_eq!(markers, 1);
}
