// A workspace bound inside a tool batch must load its repository instructions before any
// later call in that same batch mutates the new checkout.
use anyhow::Result;
use async_trait::async_trait;
use serde_json::{Value, json};
use starkbot_agent::{AgentConfig, ProviderConfig, Runtime, ToolAction, run};
use starkbot_core::{Message, ToolCall, ToolDefinition, ToolResult};
use std::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct Probe {
    workspace: Mutex<Option<Uuid>>,
    order: Mutex<Vec<String>>,
    saved: Mutex<Vec<Message>>,
    cancel: CancellationToken,
}

#[async_trait]
impl Runtime for Probe {
    async fn emit(&self, _kind: &str, _data: Value) -> Result<()> {
        Ok(())
    }
    async fn load_messages(&self) -> Result<Vec<Message>> {
        let saved = self.saved.lock().unwrap().clone();
        if saved.iter().any(|m| m.role == "assistant") {
            let mut all = vec![Message::text("user", "build the app")];
            all.extend(saved);
            return Ok(all);
        }
        let mut assistant = Message::text("assistant", "");
        assistant.tool_calls = vec![
            ToolCall {
                id: "call_provision".into(),
                name: "workspace_create".into(),
                arguments: json!({}),
            },
            ToolCall {
                id: "call_write".into(),
                name: "write".into(),
                arguments: json!({"path":"src/main.rs","content":"fn main() {}"}),
            },
        ];
        let mut all = vec![Message::text("user", "build the app"), assistant];
        all.extend(saved);
        Ok(all)
    }
    async fn save_message(&self, message: &Message) -> Result<()> {
        for call in &message.tool_calls {
            self.order
                .lock()
                .unwrap()
                .push(format!("injected:{}:{}", call.name, call.arguments["path"]));
            if call.name == "read" {
                // The bootstrap read reached dispatch; stop before any provider call.
                self.cancel.cancel();
            }
        }
        self.saved.lock().unwrap().push(message.clone());
        Ok(())
    }
    async fn replace_context(&self, _messages: Vec<Message>) -> Result<()> {
        Ok(())
    }
    async fn workspace_id(&self) -> Result<Option<Uuid>> {
        Ok(*self.workspace.lock().unwrap())
    }
    async fn tool(&self, call: &ToolCall, _cancel: &CancellationToken) -> Result<ToolAction> {
        self.order.lock().unwrap().push(call.name.clone());
        if call.name == "workspace_create" {
            *self.workspace.lock().unwrap() = Some(Uuid::new_v4());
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

fn tool(name: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.into(),
        description: name.into(),
        parameters: json!({"type":"object","properties":{}}),
    }
}

#[tokio::test]
async fn mutation_batched_after_workspace_create_waits_for_repository_instructions() {
    let cancel = CancellationToken::new();
    let probe = Probe {
        workspace: Mutex::new(None),
        order: Mutex::new(vec![]),
        saved: Mutex::new(vec![]),
        cancel: cancel.clone(),
    };
    let config = AgentConfig {
        provider: ProviderConfig {
            provider: "openai".into(),
            model: "gpt-6-luna".into(),
            api_key: "unused-test-key".into(),
            bearer: None,
            base_url: "http://127.0.0.1:1/v1".into(),
            max_output_tokens: 1024,
        },
        instructions: "test".into(),
        max_turns: 2,
        context_bytes: 65536,
    };
    let tools = vec![tool("workspace_create"), tool("write"), tool("read")];
    run(&config, &probe, &tools, &cancel).await.unwrap();
    let order = probe.order.lock().unwrap().clone();
    assert_eq!(
        order,
        vec![
            "workspace_create".to_string(),
            "injected:read:\"AGENTS.md\"".to_string()
        ],
        "the batched write must not run before the new workspace's AGENTS.md read"
    );
    let results: Vec<Value> = probe
        .saved
        .lock()
        .unwrap()
        .iter()
        .filter(|message| message.role == "tool")
        .map(|message| serde_json::from_str(&message.text).unwrap())
        .collect();
    assert_eq!(results.len(), 2, "both batched calls keep a paired result");
    assert_eq!(results[0]["is_error"], false);
    assert_eq!(results[1]["is_error"], true);
    assert!(
        results[1]["content"]["error"]
            .as_str()
            .unwrap()
            .contains("not loaded yet"),
        "{}",
        results[1]
    );
}
