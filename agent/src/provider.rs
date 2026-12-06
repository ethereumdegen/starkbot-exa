//! Streaming adapters reference omp-desktop and pi-ai; see LICENSE-THIRD-PARTY.
use crate::sse::{Decoder, Event};
use crate::{ProviderConfig, Runtime, pending_tools, serialized_size};
use anyhow::{Result, anyhow, bail};
use futures_util::StreamExt;
use serde_json::{Value, json};
use starkbot_core::{Message, ToolCall, ToolDefinition, Usage};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const MAX_STREAM_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const MAX_ITEMS: usize = 128;
const TEXT_BATCH_BYTES: usize = 4096;
const TEXT_BATCH_DELAY: Duration = Duration::from_millis(50);
/// The namespace the ChatGPT plan route groups function tools in (preview limitation:
/// function tools must be grouped in namespaces or supplied as `additional_tools`).
const CHATGPT_TOOL_NAMESPACE: &str = "starkbot";
/// Whether `provider` speaks the OpenAI Responses API (API key or ChatGPT plan).
fn responses_api(provider: &str) -> bool {
    matches!(provider, "openai" | "chatgpt")
}

struct TextBuffer {
    text: String,
    deadline: tokio::time::Instant,
}
impl TextBuffer {
    fn new() -> Self {
        Self {
            text: String::new(),
            deadline: tokio::time::Instant::now(),
        }
    }

    async fn flush(&mut self, runtime: &dyn Runtime) -> Result<()> {
        if self.text.is_empty() {
            return Ok(());
        }
        runtime
            .emit("text_delta", json!({"text":self.text}))
            .await
            .map_err(|_| anyhow!("Cannot persist streamed provider text"))?;
        self.text.clear();
        Ok(())
    }

    async fn push(&mut self, mut delta: &str, runtime: &dyn Runtime) -> Result<()> {
        while !delta.is_empty() {
            if self.text.is_empty() {
                self.deadline = tokio::time::Instant::now() + TEXT_BATCH_DELAY;
            }
            let mut take = (TEXT_BATCH_BYTES - self.text.len()).min(delta.len());
            while !delta.is_char_boundary(take) {
                take -= 1;
            }
            if take == 0 {
                self.flush(runtime).await?;
                continue;
            }
            self.text.push_str(&delta[..take]);
            delta = &delta[take..];
            if self.text.len() == TEXT_BATCH_BYTES {
                self.flush(runtime).await?;
            }
        }
        if !self.text.is_empty() && tokio::time::Instant::now() >= self.deadline {
            self.flush(runtime).await?;
        }
        Ok(())
    }
}

pub(crate) struct Generation {
    pub message: Message,
    pub usage: Usage,
}
pub(crate) struct Failure {
    pub error: String,
    pub partial_text: String,
    pub usage: Usage,
    pub cancelled: bool,
}

fn string<'a>(value: &'a Value, field: &str) -> Result<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("Provider response is missing a required string field"))
}
fn index(value: &Value, field: &str) -> Result<u64> {
    value
        .get(field)
        .and_then(Value::as_u64)
        .filter(|n| *n < MAX_ITEMS as u64)
        .ok_or_else(|| {
            // Name the event and the offending value: provider stream drift is
            // otherwise impossible to diagnose from a failed run.
            let found = value.get(field).map_or("missing".to_owned(), |v| {
                let text = v.to_string();
                text.chars().take(40).collect()
            });
            anyhow!(
                "Provider response contains an invalid content index ({} in {} event: {found})",
                field,
                value["type"].as_str().unwrap_or("unknown")
            )
        })
}
fn validate_identifier(id: &str, max: usize) -> Result<()> {
    if id.is_empty()
        || id.len() > max
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        bail!("Provider returned an invalid tool identifier");
    }
    Ok(())
}
fn tool_call(id: &str, name: &str, arguments: &str) -> Result<ToolCall> {
    validate_identifier(id, 128)?;
    validate_identifier(name, 64)?;
    let arguments: Value = serde_json::from_str(arguments)
        .map_err(|_| anyhow!("Provider returned malformed or incomplete tool arguments"))?;
    if !arguments.is_object() {
        bail!("Provider tool arguments must be a JSON object");
    }
    Ok(ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments,
    })
}
fn unique_calls(calls: &[ToolCall]) -> Result<()> {
    let mut ids = BTreeSet::new();
    if calls.iter().any(|call| !ids.insert(&call.id)) {
        bail!("Provider returned duplicate tool call IDs");
    }
    Ok(())
}
fn endpoint(config: &ProviderConfig) -> Result<reqwest::Url> {
    if !matches!(config.provider.as_str(), "openai" | "anthropic" | "chatgpt") {
        bail!("Unsupported provider; choose openai, anthropic or chatgpt");
    }
    if config.provider == "chatgpt" {
        if config.bearer.is_none() {
            bail!("ChatGPT plan connection is not configured");
        }
    } else if config.api_key.is_empty() {
        bail!("Provider API key is not configured");
    }
    if config.model.trim().is_empty() || config.model.len() > 200 {
        bail!("Provider model is invalid");
    }
    if config.max_output_tokens == 0 || config.max_output_tokens > 65536 {
        bail!("Provider output token limit must be between 1 and 65536");
    }
    let mut url = reqwest::Url::parse(&config.base_url)
        .map_err(|_| anyhow!("Provider base URL is invalid"))?;
    let loopback = url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    let authority = config
        .base_url
        .split_once("://")
        .map(|(_, s)| s.split(['/', '?', '#']).next().unwrap_or(""));
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || authority.is_some_and(|s| s.contains('@'))
        || url.query().is_some()
        || url.fragment().is_some()
        || !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
    {
        bail!(
            "Provider URL must use HTTPS (or loopback HTTP), without credentials, query or fragment"
        );
    }
    let path = format!(
        "{}/{}",
        url.path().trim_end_matches('/'),
        if responses_api(&config.provider) {
            "responses"
        } else {
            "messages"
        }
    );
    url.set_path(&path);
    Ok(url)
}

pub(crate) fn request_body(
    config: &ProviderConfig,
    instructions: &str,
    messages: &[Message],
    tools: &[ToolDefinition],
) -> Result<Value> {
    if !pending_tools(messages)?.is_empty() {
        bail!("Cannot request a provider turn with unresolved tool calls");
    }
    if responses_api(&config.provider) {
        // The ChatGPT plan route rejects system messages (instructions or developer
        // messages instead) and accepts function tools only inside a namespace.
        let chatgpt = config.provider == "chatgpt";
        // Encrypted reasoning is replayed only to the account that produced it (a
        // replaced ChatGPT plan connection may be another account).
        let account = config.bearer.as_ref().and_then(|source| source.account());
        let mut input = Vec::new();
        for message in messages {
            match message.role.as_str() {
                "system" if chatgpt => input.push(json!({"role":"developer","content":[{"type":"input_text","text":message.text}]})),
                "user" | "system" => input.push(json!({"role":message.role,"content":[{"type":"input_text","text":message.text}]})),
                "assistant" => {
                    if let Some(data) = message.provider_data.as_ref().filter(|v| v["provider"] == "openai") {
                        let same_account = data["account"].as_str() == account.as_deref();
                        if let Some(items) = data["reasoning"].as_array() {
                            input.extend(items.iter().filter(|item| same_account || item.get("encrypted_content").is_none()).cloned());
                        }
                    }
                    if !message.text.is_empty() {
                        input.push(json!({"role":"assistant","content":[{"type":"output_text","text":message.text}]}));
                    }
                    for call in &message.tool_calls {
                        let mut item = json!({"type":"function_call","call_id":call.id,"name":call.name,"arguments":call.arguments.to_string()});
                        if chatgpt {
                            item["namespace"] = json!(CHATGPT_TOOL_NAMESPACE);
                        }
                        input.push(item);
                    }
                }
                "tool" => input.push(json!({"type":"function_call_output","call_id":message.tool_call_id,"output":message.text})),
                _ => bail!("Unsupported message role"),
            }
        }
        let functions: Vec<_> = tools.iter().map(|tool| json!({"type":"function","name":tool.name,"description":tool.description,"parameters":tool.parameters,"strict":false})).collect();
        if chatgpt {
            // Plan usage: `store:false`, `stream:true`, and none of the unsupported fields
            // (`max_output_tokens`, `temperature`, `metadata`, `previous_response_id`, …).
            let mut body = json!({"model":config.model,"instructions":instructions,"input":input,"stream":true,"store":false,"include":["reasoning.encrypted_content"]});
            if !functions.is_empty() {
                body["tools"] = json!([{"type":"namespace","name":CHATGPT_TOOL_NAMESPACE,"description":"starkbot agent tools","tools":functions}]);
            }
            return Ok(body);
        }
        Ok(
            json!({"model":config.model,"instructions":instructions,"input":input,"tools":functions,
            "max_output_tokens":config.max_output_tokens,"stream":true,"store":false,"include":["reasoning.encrypted_content"]}),
        )
    } else if config.provider == "anthropic" {
        let mut output: Vec<Value> = Vec::new();
        for message in messages {
            let (role, blocks) = match message.role.as_str() {
                "user" | "system" => ("user", vec![json!({"type":"text","text":message.text})]),
                "assistant" => {
                    let mut content = Vec::new();
                    if let Some(blocks) = message
                        .provider_data
                        .as_ref()
                        .filter(|v| v["provider"] == "anthropic")
                        .and_then(|v| v["thinking"].as_array())
                    {
                        content.extend(blocks.iter().cloned());
                    }
                    if !message.text.is_empty() {
                        content.push(json!({"type":"text","text":message.text}));
                    }
                    content.extend(message.tool_calls.iter().map(|call| json!({"type":"tool_use","id":call.id,"name":call.name,"input":call.arguments})));
                    ("assistant", content)
                }
                "tool" => (
                    "user",
                    vec![
                        json!({"type":"tool_result","tool_use_id":message.tool_call_id,"content":message.text,"is_error":message.is_error}),
                    ],
                ),
                _ => bail!("Unsupported message role"),
            };
            if blocks.is_empty() {
                continue;
            }
            if let Some(previous) = output.last_mut().filter(|p| p["role"] == role) {
                previous["content"]
                    .as_array_mut()
                    .ok_or_else(|| anyhow!("Invalid normalized message"))?
                    .extend(blocks);
            } else {
                output.push(json!({"role":role,"content":blocks}));
            }
        }
        let tools: Vec<_> = tools.iter().map(|tool| json!({"name":tool.name,"description":tool.description,"input_schema":tool.parameters})).collect();
        Ok(
            json!({"model":config.model,"system":instructions,"messages":output,"tools":tools,"max_tokens":config.max_output_tokens,"stream":true}),
        )
    } else {
        bail!("Unsupported provider; choose openai, anthropic or chatgpt");
    }
}

pub(crate) async fn generate(
    config: &ProviderConfig,
    instructions: &str,
    messages: &[Message],
    tools: &[ToolDefinition],
    runtime: &dyn Runtime,
    cancel: &CancellationToken,
    visible: bool,
    output_tokens: u32,
) -> std::result::Result<Generation, Failure> {
    let mut parser = if config.provider == "anthropic" {
        Parser::Anthropic(Anthropic::default())
    } else {
        Parser::Openai(Responses {
            chatgpt: config.provider == "chatgpt",
            account: config.bearer.as_ref().and_then(|source| source.account()),
            ..Responses::default()
        })
    };
    let mut text_buffer = TextBuffer::new();
    let mut result = generate_inner(
        config,
        instructions,
        messages,
        tools,
        runtime,
        cancel,
        visible,
        output_tokens,
        &mut parser,
        &mut text_buffer,
    )
    .await;
    // Flush before the assistant message, usage and tool lifecycle are persisted,
    // including when parsing, transport or cancellation interrupts a partial turn.
    if visible {
        if let Err(error) = text_buffer.flush(runtime).await {
            result = Err(error);
        }
    }
    match result {
        Ok(()) => parser.finish().map_err(|error| Failure {
            error: error.to_string(),
            partial_text: parser.text().to_owned(),
            usage: parser.usage(),
            cancelled: cancel.is_cancelled(),
        }),
        Err(error) => Err(Failure {
            error: error.to_string(),
            partial_text: parser.text().to_owned(),
            usage: parser.usage(),
            cancelled: cancel.is_cancelled(),
        }),
    }
}

async fn generate_inner(
    config: &ProviderConfig,
    instructions: &str,
    messages: &[Message],
    tools: &[ToolDefinition],
    runtime: &dyn Runtime,
    cancel: &CancellationToken,
    visible: bool,
    output_tokens: u32,
    parser: &mut Parser,
    text_buffer: &mut TextBuffer,
) -> Result<()> {
    let url = endpoint(config)?;
    let mut body = request_body(config, instructions, messages, tools)?;
    // The ChatGPT plan route does not accept an output token limit.
    match config.provider.as_str() {
        "openai" => body["max_output_tokens"] = json!(output_tokens.min(config.max_output_tokens).max(1)),
        "anthropic" => body["max_tokens"] = json!(output_tokens.min(config.max_output_tokens).max(1)),
        _ => {}
    }
    let body = serde_json::to_vec(&body)?;
    if body.len() > 8 * 1024 * 1024 {
        bail!("Provider request exceeds the byte limit");
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(600))
        .build()
        .map_err(|_| anyhow!("Cannot initialize provider HTTP client"))?;
    let mut request = client
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .body(body);
    request = match (config.provider.as_str(), &config.bearer) {
        ("anthropic", _) => request
            .header("x-api-key", &config.api_key)
            .header("anthropic-version", "2023-06-01"),
        ("chatgpt", Some(source)) => {
            let token = tokio::select! {
                biased;
                _ = cancel.cancelled() => bail!("Provider request cancelled"),
                token = source.bearer() => token?,
            };
            request.bearer_auth(token)
        }
        _ => request.bearer_auth(&config.api_key),
    };
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("Provider request cancelled"),
        result = request.send() => result.map_err(|_| anyhow!("Provider connection failed"))?,
    };
    let chatgpt = config.provider == "chatgpt";
    if !response.status().is_success() {
        if chatgpt {
            let status = response.status().as_u16();
            let request_id = response
                .headers()
                .get("x-request-id")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| safe_identifier(v, 160))
                .map(str::to_owned);
            let body = error_body(response, cancel).await;
            bail!("{}", chatgpt_failure(Some(status), &body, request_id.as_deref()));
        }
        bail!(
            "Provider request failed (HTTP {})",
            response.status().as_u16()
        );
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap_or("").trim().to_ascii_lowercase());
    // The ChatGPT plan's direct route may stream valid SSE without a Content-Type; the
    // events are still validated and `response.completed` is still required.
    if content_type.as_deref() != Some("text/event-stream") && !(chatgpt && content_type.is_none()) {
        bail!("Provider did not return text/event-stream");
    }
    let mut stream = response.bytes_stream();
    let mut decoder = Decoder::default();
    let mut bytes = 0usize;
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("Provider request cancelled"),
            _ = tokio::time::sleep_until(text_buffer.deadline), if visible && !text_buffer.text.is_empty() => {
                text_buffer.flush(runtime).await?;
                continue;
            }
            chunk = tokio::time::timeout(Duration::from_secs(60), stream.next()) => chunk.map_err(|_| anyhow!("Provider stream idle timeout"))?,
        };
        let Some(chunk) = chunk else {
            break;
        };
        let chunk = chunk.map_err(|_| anyhow!("Provider stream connection failed"))?;
        bytes = bytes.saturating_add(chunk.len());
        if bytes > MAX_STREAM_BYTES {
            bail!("Provider stream exceeds the total byte limit");
        }
        for event in decoder.push(&chunk)? {
            let deltas = parser.accept(event)?;
            if visible {
                for text in deltas {
                    text_buffer.push(&text, runtime).await?;
                }
            }
            if parser.terminal() {
                return Ok(());
            }
        }
    }
    decoder.finish()?;
    if !parser.terminal() {
        bail!("Provider stream ended before successful completion");
    }
    Ok(())
}

enum Parser {
    Openai(Responses),
    Anthropic(Anthropic),
}
impl Parser {
    fn accept(&mut self, event: Event) -> Result<Vec<String>> {
        match self {
            Self::Openai(p) => p.accept(event),
            Self::Anthropic(p) => p.accept(event),
        }
    }
    fn terminal(&self) -> bool {
        match self {
            Self::Openai(p) => p.terminal,
            Self::Anthropic(p) => p.terminal,
        }
    }
    fn text(&self) -> &str {
        match self {
            Self::Openai(p) => &p.text,
            Self::Anthropic(p) => &p.text,
        }
    }
    fn usage(&self) -> Usage {
        match self {
            Self::Openai(p) => p.usage.clone(),
            Self::Anthropic(p) => p.usage.clone(),
        }
    }
    fn finish(&self) -> Result<Generation> {
        if !self.terminal() {
            bail!("Provider stream did not complete");
        }
        let message = match self {
            Self::Openai(p) => p.message.clone(),
            Self::Anthropic(p) => p.message()?,
        };
        Ok(Generation {
            message,
            usage: self.usage(),
        })
    }
}

fn parse(event: &Event) -> Result<Value> {
    let value: Value = serde_json::from_str(&event.data)
        .map_err(|_| anyhow!("Provider SSE contains malformed JSON"))?;
    let kind = string(&value, "type")?;
    if !event.name.is_empty() && event.name != kind {
        bail!("Provider event name does not match its payload");
    }
    Ok(value)
}
fn append_bounded(target: &mut String, delta: &str) -> Result<()> {
    if target.len().saturating_add(delta.len()) > MAX_OUTPUT_BYTES {
        bail!("Provider output exceeds the byte limit");
    }
    target.push_str(delta);
    Ok(())
}
fn responses_message(output: &[Value], account: Option<&str>) -> Result<Message> {
    if output.len() > MAX_ITEMS {
        bail!("Provider returned too many output items");
    }
    let mut message = Message::text("assistant", "");
    let mut reasoning = Vec::new();
    for item in output {
        if item
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| s != "completed")
        {
            bail!("Provider returned an incomplete output item");
        }
        match string(item, "type")? {
            "message" => {
                let parts = item["content"]
                    .as_array()
                    .ok_or_else(|| anyhow!("Provider message content is missing"))?;
                if parts.len() > MAX_ITEMS {
                    bail!("Provider message contains too many content parts");
                }
                for part in parts {
                    let text = match string(part, "type")? {
                        "output_text" => string(part, "text")?,
                        "refusal" => string(part, "refusal")?,
                        _ => bail!("Provider returned unsupported message content"),
                    };
                    append_bounded(&mut message.text, text)?;
                }
            }
            "function_call" => message.tool_calls.push(tool_call(
                string(item, "call_id")?,
                string(item, "name")?,
                string(item, "arguments")?,
            )?),
            "reasoning" => reasoning.push(item.clone()),
            _ => bail!("Provider returned unsupported output item"),
        }
    }
    unique_calls(&message.tool_calls)?;
    if !reasoning.is_empty() {
        let mut data = json!({"provider":"openai","reasoning":reasoning});
        if let Some(account) = account {
            data["account"] = json!(account);
        }
        message.provider_data = Some(data);
    }
    if serialized_size(&message)? > MAX_OUTPUT_BYTES {
        bail!("Provider output exceeds the byte limit");
    }
    if message.text.is_empty() && message.tool_calls.is_empty() {
        bail!("Provider completed without assistant text or tool calls");
    }
    Ok(message)
}

/// A short machine-readable identifier from a provider response, or `None` (error
/// bodies can echo submitted input; only identifiers are surfaced).
fn safe_identifier(value: &str, max: usize) -> Option<&str> {
    (!value.is_empty()
        && value.len() <= max
        && value.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && value.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-' | '[' | ']')))
    .then_some(value)
}

/// The JSON error body of a failed request (at most 64 KiB, 10 s); `Null` otherwise.
async fn error_body(response: reqwest::Response, cancel: &CancellationToken) -> Value {
    let read = async {
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(Ok(chunk)) = stream.next().await {
            if bytes.len() + chunk.len() > 64 * 1024 {
                return Value::Null;
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Value::Null,
        value = tokio::time::timeout(Duration::from_secs(10), read) => value.unwrap_or(Value::Null),
    }
}

/// The run error for a failed ChatGPT plan request (HTTP status and/or a Responses or
/// admission error body), following OpenAI's "Errors and recovery" guidance. Plan
/// usage errors stop inference; nothing switches to another billing path.
pub(crate) fn chatgpt_failure(status: Option<u16>, body: &Value, request_id: Option<&str>) -> String {
    let mut detail = body;
    for _ in 0..4 {
        if detail["error"].is_object() {
            detail = &detail["error"];
        } else if detail["response"]["error"].is_object() {
            detail = &detail["response"]["error"];
        } else {
            break;
        }
    }
    // OAuth errors use a string `error`, Responses errors `error.code`. An admission
    // `detail` string is diagnostic text, not a code, and is not echoed.
    let code = detail["error"].as_str().or(detail["code"].as_str()).and_then(|code| safe_identifier(code, 100));
    let param = detail["param"].as_str().and_then(|param| safe_identifier(param, 100));
    let manage = crate::CHATGPT_MANAGE_USAGE_URL;
    let mut message = match code {
        Some("subscription_sharing_usage_limit_exceeded") => format!(
            "ChatGPT plan usage limit reached. The limit can apply to the whole plan or to this app; new requests on the plan stop until it resets or the limit changes. Manage usage: {manage}"
        ),
        Some("subscription_sharing_usage_unavailable") => {
            format!("ChatGPT plan usage could not be checked right now; try again shortly. Manage usage: {manage}")
        }
        Some("subscription_sharing_user_not_eligible") => {
            "ChatGPT plan usage is not available for the connected ChatGPT account, workspace or policy.".into()
        }
        Some("subscription_sharing_unsupported_capability") => format!(
            "This request uses something ChatGPT plan usage does not support{}.",
            param.map(|param| format!(" ({param})")).unwrap_or_default()
        ),
        Some("subscription_sharing_route_not_supported") => "ChatGPT plan usage does not support this API route.".into(),
        Some("subscription_sharing_invalid_user") => {
            "ChatGPT could not validate the connected account; an admin may need to reconnect ChatGPT in Admin › Connections.".into()
        }
        Some("subscription_sharing_user_unavailable") => {
            "The connected ChatGPT account or workspace is temporarily unavailable; try again shortly.".into()
        }
        Some("chatpass_v2_scope_not_authorized" | "chatpass_v2_invalid_authorization_context") => {
            "The ChatGPT permission granted to starkbot does not authorize this request; reconnect ChatGPT and allow plan usage.".into()
        }
        Some("model_not_found") => "This model is not available on the connected ChatGPT plan; choose another plan model.".into(),
        _ => match status {
            Some(401) => "ChatGPT did not accept the connection's identity or plan permission; an admin may need to reconnect ChatGPT in Admin › Connections.".into(),
            Some(403) => "A ChatGPT policy or permission check (for example the serving region) refused this request.".into(),
            Some(429) => format!("ChatGPT plan request rate or usage limit reached. Manage usage: {manage}"),
            Some(503) => "ChatGPT plan usage is temporarily unavailable; try again shortly.".into(),
            Some(status) if status >= 500 => "ChatGPT is temporarily unavailable; try again shortly.".into(),
            Some(400 | 422) => "ChatGPT rejected this request's format or options.".into(),
            _ => "ChatGPT could not complete this request.".into(),
        },
    };
    let mut facts = Vec::new();
    if let Some(status) = status {
        facts.push(format!("HTTP {status}"));
    }
    if let Some(code) = code {
        facts.push(code.to_owned());
    }
    if let Some(request_id) = request_id {
        facts.push(format!("request {request_id}"));
    }
    if !facts.is_empty() {
        message = format!("{message} ({})", facts.join(", "));
    }
    message
}

struct Responses {
    items: BTreeMap<u64, Value>,
    text: String,
    message: Message,
    usage: Usage,
    terminal: bool,
    /// ChatGPT plan stream: failures carry plan-specific recovery messages.
    chatgpt: bool,
    /// The credential's account, tagged on the reasoning items this response returns.
    account: Option<String>,
}
impl Default for Responses {
    fn default() -> Self {
        Self {
            items: BTreeMap::new(),
            text: String::new(),
            message: Message::text("assistant", ""),
            usage: Usage::default(),
            terminal: false,
            chatgpt: false,
            account: None,
        }
    }
}
impl Responses {
    fn set_item(&mut self, position: u64, item: &Value, complete: bool) -> Result<()> {
        if let Some(previous) = self.items.get(&position) {
            if previous["type"] != item["type"] {
                bail!("Provider output item changed type");
            }
            if item["type"] == "function_call" {
                for field in ["call_id", "name"] {
                    if previous[field]
                        .as_str()
                        .is_some_and(|s| !s.is_empty() && Some(s) != item[field].as_str())
                    {
                        bail!("Provider tool identity changed during streaming");
                    }
                }
                if complete
                    && !string(item, "arguments")?
                        .starts_with(previous["arguments"].as_str().unwrap_or(""))
                {
                    bail!("Provider completed tool arguments disagree with streamed arguments");
                }
            }
        }
        if item["type"] == "function_call" && complete {
            tool_call(
                string(item, "call_id")?,
                string(item, "name")?,
                string(item, "arguments")?,
            )?;
        }
        if self.items.len() >= MAX_ITEMS && !self.items.contains_key(&position) {
            bail!("Provider returned too many output items");
        }
        self.items.insert(position, item.clone());
        Ok(())
    }
    fn accept(&mut self, event: Event) -> Result<Vec<String>> {
        if self.terminal {
            bail!("Provider sent content after completion");
        }
        let value = parse(&event)?;
        if matches!(
            value["type"].as_str(),
            Some("response.completed" | "response.incomplete" | "response.failed")
        ) {
            let usage = &value["response"]["usage"];
            self.usage = Usage {
                input_tokens: usage["input_tokens"].as_u64().unwrap_or(0),
                output_tokens: usage["output_tokens"].as_u64().unwrap_or(0),
                cache_read_tokens: usage["input_tokens_details"]["cached_tokens"]
                    .as_u64()
                    .unwrap_or(0),
                cache_write_tokens: 0,
            };
        }
        match string(&value, "type")? {
            "error" | "response.failed" if self.chatgpt => bail!("{}", chatgpt_failure(None, &value, None)),
            "error" | "response.failed" => bail!("Provider reported a response error"),
            "response.incomplete" if self.chatgpt => {
                bail!("ChatGPT stopped before completing the response")
            }
            "response.incomplete" => {
                bail!("Provider response was incomplete or reached its output token limit")
            }
            "response.completed" => {
                let response = &value["response"];
                if response["status"] != "completed"
                    || response.get("error").is_some_and(|v| !v.is_null())
                    || response
                        .get("incomplete_details")
                        .is_some_and(|v| !v.is_null())
                {
                    bail!("Provider response did not complete successfully");
                }
                let output = response["output"]
                    .as_array()
                    .ok_or_else(|| anyhow!("Provider completion has no output array"))?;
                if output.len() > MAX_ITEMS || self.items.keys().any(|i| *i >= output.len() as u64)
                {
                    bail!("Provider completion disagrees with streamed items");
                }
                for (position, item) in output.iter().enumerate() {
                    self.set_item(position as u64, item, true)?;
                }
                self.message = responses_message(output, self.account.as_deref())?;
                if !self.message.text.starts_with(&self.text) {
                    bail!("Provider completed text disagrees with streamed text");
                }
                let suffix = self.message.text[self.text.len()..].to_owned();
                self.text.clone_from(&self.message.text);
                self.terminal = true;
                Ok(vec![suffix])
            }
            "response.output_item.added" | "response.output_item.done" => {
                let position = index(&value, "output_index")?;
                if value["type"] == "response.output_item.added"
                    && self.items.contains_key(&position)
                {
                    bail!("Provider sent a duplicate output item");
                }
                self.set_item(
                    position,
                    &value["item"],
                    value["type"] == "response.output_item.done",
                )?;
                Ok(vec![])
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                index(&value, "output_index")?;
                index(&value, "content_index")?;
                let delta = string(&value, "delta")?;
                append_bounded(&mut self.text, delta)?;
                Ok(vec![delta.to_owned()])
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let item = self
                    .items
                    .get_mut(&index(&value, "output_index")?)
                    .ok_or_else(|| anyhow!("Provider tool arguments have no matching call"))?;
                if item["type"] != "function_call" {
                    bail!("Provider tool delta targets a non-tool item");
                }
                let text = string(
                    &value,
                    if value["type"] == "response.function_call_arguments.done" {
                        "arguments"
                    } else {
                        "delta"
                    },
                )?;
                if value["type"] == "response.function_call_arguments.done" {
                    if !text.starts_with(item["arguments"].as_str().unwrap_or("")) {
                        bail!("Provider tool argument completion disagrees with its deltas");
                    }
                    item["arguments"] = Value::String(text.to_owned());
                } else {
                    append_field(item, "arguments", text)?;
                }
                Ok(vec![])
            }
            "response.created"
            | "response.in_progress"
            | "response.queued"
            | "response.content_part.added"
            | "response.content_part.done"
            | "response.output_text.done"
            | "response.refusal.done"
            | "response.reasoning_summary_part.added"
            | "response.reasoning_summary_part.done"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_text.delta"
            | "response.reasoning_text.done" => Ok(vec![]),
            _ => bail!("Provider sent an unsupported Responses event"),
        }
    }
}

struct Block {
    value: Value,
    arguments: String,
    initial_input: bool,
    stopped: bool,
}
#[derive(Default)]
struct Anthropic {
    blocks: BTreeMap<u64, Block>,
    text: String,
    usage: Usage,
    started: bool,
    stop_reason: Option<String>,
    terminal: bool,
}
impl Anthropic {
    fn message(&self) -> Result<Message> {
        let mut message = Message::text("assistant", &self.text);
        let mut thinking = Vec::new();
        for block in self.blocks.values() {
            match block.value["type"].as_str() {
                Some("tool_use") => message.tool_calls.push(tool_call(
                    string(&block.value, "id")?,
                    string(&block.value, "name")?,
                    &block.arguments,
                )?),
                Some("thinking" | "redacted_thinking") => thinking.push(block.value.clone()),
                _ => {}
            }
        }
        unique_calls(&message.tool_calls)?;
        if !thinking.is_empty() {
            message.provider_data = Some(json!({"provider":"anthropic","thinking":thinking}));
        }
        if self.stop_reason.as_deref() == Some("tool_use") && message.tool_calls.is_empty() {
            bail!("Provider tool-use stop contained no tool calls");
        }
        if self.stop_reason.as_deref() != Some("tool_use") && !message.tool_calls.is_empty() {
            bail!("Provider tool calls have an unexpected stop reason");
        }
        if message.text.is_empty() && message.tool_calls.is_empty() {
            bail!("Provider completed without assistant text or tool calls");
        }
        if serialized_size(&message)? > MAX_OUTPUT_BYTES {
            bail!("Provider output exceeds the byte limit");
        }
        Ok(message)
    }
    fn accept(&mut self, event: Event) -> Result<Vec<String>> {
        if self.terminal {
            bail!("Provider sent content after message completion");
        }
        let value = parse(&event)?;
        let kind = string(&value, "type")?;
        match kind {
            "ping" => Ok(vec![]),
            "error" => bail!("Provider reported a response error"),
            "message_start" => {
                if self.started || value["message"]["role"] != "assistant" {
                    bail!("Provider sent an invalid message start");
                }
                self.started = true;
                let usage = &value["message"]["usage"];
                self.usage.input_tokens = usage["input_tokens"].as_u64().unwrap_or(0);
                self.usage.output_tokens = usage["output_tokens"].as_u64().unwrap_or(0);
                self.usage.cache_read_tokens =
                    usage["cache_read_input_tokens"].as_u64().unwrap_or(0);
                self.usage.cache_write_tokens =
                    usage["cache_creation_input_tokens"].as_u64().unwrap_or(0);
                self.usage.input_tokens = self
                    .usage
                    .input_tokens
                    .saturating_add(self.usage.cache_read_tokens)
                    .saturating_add(self.usage.cache_write_tokens);
                Ok(vec![])
            }
            "content_block_start" => {
                if !self.started || self.stop_reason.is_some() {
                    bail!("Provider block started outside an active message");
                }
                let position = index(&value, "index")?;
                if self.blocks.contains_key(&position) {
                    bail!("Provider sent a duplicate content block");
                }
                let source = &value["content_block"];
                let mut delta = String::new();
                let mut arguments = String::new();
                let mut initial_input = false;
                match string(source, "type")? {
                    "text" => {
                        delta = string(source, "text")?.to_owned();
                        append_bounded(&mut self.text, &delta)?;
                    }
                    "tool_use" => {
                        validate_identifier(string(source, "id")?, 128)?;
                        validate_identifier(string(source, "name")?, 64)?;
                        let input = source["input"]
                            .as_object()
                            .ok_or_else(|| anyhow!("Provider tool input must be an object"))?;
                        if !input.is_empty() {
                            arguments = source["input"].to_string();
                            initial_input = true;
                        }
                    }
                    "thinking" => {
                        string(source, "thinking")?;
                    }
                    "redacted_thinking" => {
                        string(source, "data")?;
                    }
                    _ => bail!("Provider returned unsupported content block"),
                }
                self.blocks.insert(
                    position,
                    Block {
                        value: source.clone(),
                        arguments,
                        initial_input,
                        stopped: false,
                    },
                );
                Ok(vec![delta])
            }
            "content_block_delta" => {
                if self.stop_reason.is_some() {
                    bail!("Provider sent content after its stop reason");
                }
                let block = self
                    .blocks
                    .get_mut(&index(&value, "index")?)
                    .ok_or_else(|| anyhow!("Provider delta has no matching block"))?;
                if block.stopped {
                    bail!("Provider sent content after block completion");
                }
                let delta = &value["delta"];
                match string(delta, "type")? {
                    "text_delta" if block.value["type"] == "text" => {
                        let text = string(delta, "text")?;
                        append_bounded(&mut self.text, text)?;
                        Ok(vec![text.to_owned()])
                    }
                    "input_json_delta" if block.value["type"] == "tool_use" => {
                        if block.initial_input {
                            bail!(
                                "Provider appended streamed JSON to an already populated tool input"
                            );
                        }
                        append_bounded(&mut block.arguments, string(delta, "partial_json")?)?;
                        Ok(vec![])
                    }
                    "thinking_delta" if block.value["type"] == "thinking" => {
                        append_field(&mut block.value, "thinking", string(delta, "thinking")?)?;
                        Ok(vec![])
                    }
                    "signature_delta" if block.value["type"] == "thinking" => {
                        append_field(&mut block.value, "signature", string(delta, "signature")?)?;
                        Ok(vec![])
                    }
                    _ => bail!("Provider sent an unsupported content delta"),
                }
            }
            "content_block_stop" => {
                let block = self
                    .blocks
                    .get_mut(&index(&value, "index")?)
                    .ok_or_else(|| anyhow!("Provider stopped an unknown block"))?;
                if block.stopped {
                    bail!("Provider stopped a block twice");
                }
                if block.value["type"] == "tool_use" {
                    if block.arguments.is_empty() {
                        block.arguments = "{}".into();
                    }
                    tool_call(
                        string(&block.value, "id")?,
                        string(&block.value, "name")?,
                        &block.arguments,
                    )?;
                }
                if block.value["type"] == "thinking"
                    && block.value["signature"]
                        .as_str()
                        .is_none_or(|s| s.is_empty())
                {
                    bail!("Provider returned thinking without its replay signature");
                }
                block.stopped = true;
                Ok(vec![])
            }
            "message_delta" => {
                if !self.started || self.stop_reason.is_some() {
                    bail!("Provider sent an invalid message completion");
                }
                if let Some(tokens) = value["usage"]["output_tokens"].as_u64() {
                    self.usage.output_tokens = tokens;
                }
                let reason = string(&value["delta"], "stop_reason")?;
                if reason == "max_tokens" {
                    bail!("Provider response reached its output token limit");
                }
                if !matches!(
                    reason,
                    "end_turn" | "tool_use" | "stop_sequence" | "refusal"
                ) {
                    bail!("Provider response stopped unexpectedly");
                }
                self.stop_reason = Some(reason.to_owned());
                Ok(vec![])
            }
            "message_stop" => {
                if self.stop_reason.is_none() || self.blocks.values().any(|block| !block.stopped) {
                    bail!("Provider ended a message before all content completed");
                }
                self.message()?;
                self.terminal = true;
                Ok(vec![])
            }
            _ => bail!("Provider sent an unsupported Anthropic event"),
        }
    }
}
fn append_field(value: &mut Value, field: &str, delta: &str) -> Result<()> {
    if value.get(field).is_none() {
        value[field] = Value::String(String::new());
    }
    let Some(Value::String(text)) = value.get_mut(field) else {
        bail!("Provider text field has an invalid type");
    };
    append_bounded(text, delta)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn event(value: Value) -> Event {
        Event {
            name: String::new(),
            data: value.to_string(),
        }
    }
    fn config(provider: &str) -> ProviderConfig {
        ProviderConfig {
            provider: provider.into(),
            model: "test".into(),
            api_key: "secret".into(),
            bearer: None,
            base_url: "http://127.0.0.1:1/v1".into(),
            max_output_tokens: 1024,
        }
    }

    #[test]
    fn responses_interleaved_arguments_and_reasoning_survive_replay() {
        let mut parser = Responses::default();
        for value in [
            json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"a","name":"read","arguments":""}}),
            json!({"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","call_id":"b","name":"grep","arguments":""}}),
            json!({"type":"response.function_call_arguments.delta","output_index":2,"delta":"{\"pattern\":\"x\"}"}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"path\":"}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"\"AGENTS.md\"}"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[
                {"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque"},
                {"type":"function_call","call_id":"a","name":"read","arguments":"{\"path\":\"AGENTS.md\"}"},
                {"type":"function_call","call_id":"b","name":"grep","arguments":"{\"pattern\":\"x\"}"}
            ],"usage":{"input_tokens":12,"output_tokens":8}}}),
        ] {
            parser.accept(event(value)).unwrap();
        }
        assert_eq!(parser.message.tool_calls[0].id, "a");
        assert_eq!(parser.message.tool_calls[1].arguments["pattern"], "x");
        let mut messages = vec![Message::text("user", "inspect"), parser.message];
        for id in ["a", "b"] {
            let mut result = Message::text("tool", "result");
            result.tool_call_id = Some(id.into());
            messages.push(result);
        }
        let body = request_body(&config("openai"), "policy", &messages, &[]).unwrap();
        assert_eq!(body["input"][1]["encrypted_content"], "opaque");
        assert_eq!(body["input"][2]["call_id"], "a");
        assert_eq!(body["input"][4]["call_id"], "a");
    }

    struct Plan(&'static str);
    #[async_trait::async_trait]
    impl crate::BearerSource for Plan {
        async fn bearer(&self) -> Result<String> {
            Ok("token".into())
        }
        fn account(&self) -> Option<String> {
            Some(self.0.into())
        }
    }

    #[test]
    fn encrypted_reasoning_is_replayed_only_to_the_account_that_produced_it() {
        let plan = |account: &'static str| ProviderConfig { bearer: Some(std::sync::Arc::new(Plan(account))), ..config("chatgpt") };
        let mut parser = Responses { chatgpt: true, account: Some("connection-a".into()), ..Responses::default() };
        parser
            .accept(event(json!({"type":"response.completed","response":{"status":"completed","output":[
                {"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque-a"},
                {"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"done"}]}
            ],"usage":{"input_tokens":1,"output_tokens":1}}})))
            .unwrap();
        assert_eq!(parser.message.provider_data.as_ref().unwrap()["account"], "connection-a");
        let messages = [Message::text("user", "go"), parser.message, Message::text("user", "again")];
        let replayed = |config: &ProviderConfig| {
            let body = request_body(config, "policy", &messages, &[]).unwrap();
            body["input"].as_array().unwrap().iter().filter(|item| item["type"] == "reasoning").count()
        };
        assert_eq!(replayed(&plan("connection-a")), 1, "the same account gets its reasoning back");
        assert_eq!(replayed(&plan("connection-b")), 0, "another account never receives it");
        assert_eq!(replayed(&config("openai")), 0, "nor does an API-key provider");
        // Untagged (API-key) reasoning replays to the API key, not to a plan account.
        let mut untagged = messages.clone();
        untagged[1].provider_data.as_mut().unwrap().as_object_mut().unwrap().remove("account");
        let count = |config: &ProviderConfig| {
            request_body(config, "policy", &untagged, &[]).unwrap()["input"].as_array().unwrap().iter().filter(|item| item["type"] == "reasoning").count()
        };
        assert_eq!((count(&config("openai")), count(&plan("connection-a"))), (1, 0));
    }

    #[test]
    fn chatgpt_requests_follow_the_plan_route_limits() {
        let mut call = Message::text("assistant", "");
        call.tool_calls.push(tool_call("a", "read", "{\"path\":\"x\"}").unwrap());
        let mut result = Message::text("tool", "ok");
        result.tool_call_id = Some("a".into());
        let messages = vec![Message::text("system", "summary"), Message::text("user", "hi"), call, result];
        let tools = [ToolDefinition { name: "read".into(), description: "Read".into(), parameters: json!({"type":"object"}) }];
        let body = request_body(&config("chatgpt"), "policy", &messages, &tools).unwrap();
        assert_eq!((&body["store"], &body["stream"]), (&json!(false), &json!(true)));
        for field in ["max_output_tokens", "temperature", "top_p", "metadata", "previous_response_id", "user", "truncation"] {
            assert!(body.get(field).is_none(), "{field} is unsupported on the plan route");
        }
        assert_eq!(body["input"][0]["role"], "developer", "system messages are rejected");
        assert_eq!(body["input"][2]["namespace"], CHATGPT_TOOL_NAMESPACE);
        assert_eq!(body["tools"][0]["type"], "namespace");
        assert_eq!(body["tools"][0]["tools"][0]["name"], "read");
        let plain = request_body(&config("chatgpt"), "policy", &messages[1..2], &[]).unwrap();
        assert!(plain.get("tools").is_none(), "no empty namespace");
    }

    #[test]
    fn chatgpt_failures_name_the_recovery() {
        let limit = json!({"type":"response.failed","response":{"status":"failed","error":{"code":"subscription_sharing_usage_limit_exceeded","message":"echoed input"}}});
        let mut parser = Responses { chatgpt: true, ..Responses::default() };
        let error = parser.accept(event(limit)).unwrap_err().to_string();
        assert!(error.contains("usage limit") && error.contains(crate::CHATGPT_MANAGE_USAGE_URL), "{error}");
        assert!(!error.contains("echoed input"), "server messages are not echoed");
        let admission = chatgpt_failure(Some(429), &json!({"error":{"code":"subscription_sharing_usage_limit_exceeded","param":null}}), Some("req_1"));
        assert!(admission.contains("Manage usage") && admission.contains("HTTP 429") && admission.contains("req_1"), "{admission}");
        let detail = chatgpt_failure(Some(401), &json!({"detail":"Bearer sk-secret was rejected"}), None);
        assert!(detail.contains("reconnect") && !detail.contains("sk-secret"), "{detail}");
    }

    #[test]
    fn responses_reject_malformed_truncated_or_mismatched_calls() {
        for arguments in ["{", "null", "[]", "\"text\""] {
            let value = json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","call_id":"a","name":"read","arguments":arguments}]}});
            assert!(Responses::default().accept(event(value)).is_err());
        }
        assert!(
            Responses::default()
                .accept(event(json!({"type":"response.incomplete"})))
                .is_err()
        );
        let mut parser = Responses::default();
        parser.accept(event(json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"a","name":"read","arguments":"{"}}))).unwrap();
        assert!(parser.accept(event(json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","call_id":"different","name":"read","arguments":"{}"}]}}))).is_err());
        assert!(Parser::Openai(Responses::default()).finish().is_err());
    }

    #[test]
    fn anthropic_pairing_signatures_and_usage_survive_continuation() {
        let mut parser = Anthropic::default();
        for value in [
            json!({"type":"message_start","message":{"role":"assistant","usage":{"input_tokens":5,"cache_read_input_tokens":2}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"private"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"signed"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"tool_1","name":"read","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a\"}"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":9}}),
            json!({"type":"message_stop"}),
        ] {
            parser.accept(event(value)).unwrap();
        }
        let mut result = Message::text("tool", "not found");
        result.tool_call_id = Some("tool_1".into());
        result.is_error = true;
        let body = request_body(
            &config("anthropic"),
            "policy",
            &[
                Message::text("user", "inspect"),
                parser.message().unwrap(),
                result,
            ],
            &[],
        )
        .unwrap();
        assert_eq!(body["messages"][1]["content"][0]["signature"], "signed");
        assert_eq!(body["messages"][2]["content"][0]["tool_use_id"], "tool_1");
        assert_eq!(body["messages"][2]["content"][0]["is_error"], true);
        assert_eq!(parser.usage.output_tokens, 9);
    }

    #[test]
    fn anthropic_rejects_early_stop_and_token_limit() {
        let mut parser = Anthropic::default();
        parser
            .accept(event(
                json!({"type":"message_start","message":{"role":"assistant"}}),
            ))
            .unwrap();
        assert!(
            parser
                .accept(event(json!({"type":"message_stop"})))
                .is_err()
        );
        assert!(
            parser
                .accept(event(
                    json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"}})
                ))
                .is_err()
        );
    }
}
