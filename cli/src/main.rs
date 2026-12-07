//! Single-tenant v3 client. `login --device` uses real browser approval;
//! `login` otherwise consumes an issued key from STARKBOT_API_KEY or piped
//! stdin and validates it against `/api/v3/me`. Sessions and runs belong to a
//! bot chosen with `--bot`/STARKBOT_BOT_ID. The URL and key are saved atomically
//! in a private 0600 file; credentials are never sent to an overridden origin
//! without a new key. Manage invitations and keys in the browser.
//! Watches reconnect from durable event IDs; queued inputs stay separate from the active transcript.
use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use starkbot_cli::SseDecoder;
use starkbot_core::{Accepted, CreateSession, ErrorBody, Event, Policy, Run};
use std::{
    fs,
    io::{self, IsTerminal, Read, Write},
    path::PathBuf,
    time::Duration,
};
use uuid::Uuid;

#[derive(Parser)]
#[command(
    name = "starkbot",
    version,
    about = "Control durable Starkbot sessions; all app execution stays on Buildr"
)]
struct Cli {
    #[arg(long, env = "STARKBOT_URL", global = true)]
    url: Option<String>,
    /// Bot whose sessions, runs and approvals a command addresses: its UUID or exact
    /// name (resolved through `GET /api/v3/bots`). An empty value is ignored.
    #[arg(long, env = "STARKBOT_BOT_ID", global = true)]
    bot: Option<String>,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Read an API key from STARKBOT_API_KEY or piped stdin, never a command argument.
    Login {
        /// Authorize this device in the browser instead of supplying an issued key.
        #[arg(long)]
        device: bool,
    },
    /// Print your current verified user, role and credential.
    Me,
    /// List, show or create bots (creating needs a control or admin key).
    Bot {
        #[command(subcommand)]
        command: BotCommand,
    },
    Chat {
        #[command(subcommand)]
        command: ChatCommand,
    },
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    Send {
        session: Uuid,
        message: String,
        #[arg(long)]
        watch: bool,
    },
    Watch {
        run: Uuid,
        #[arg(long, default_value_t = 0)]
        after: i64,
        #[arg(long)]
        json: bool,
    },
    Status {
        run: Uuid,
    },
    Steer {
        run: Uuid,
        message: String,
    },
    Cancel {
        run: Uuid,
    },
    /// Verify known remote jobs have actually stopped; never relaunches a command.
    Reconcile {
        run: Uuid,
    },
    /// Every approval of a run (paged through); `--pending` shows only unresolved ones.
    Approvals {
        run: Uuid,
        #[arg(long)]
        pending: bool,
    },
    Approve {
        approval: Uuid,
        #[arg(long)]
        reject: bool,
    },
    Diff {
        session: Uuid,
    },
    Trace {
        run: Uuid,
        #[arg(long, default_value_t = 0)]
        after: i64,
    },
}
impl Command {
    /// Commands under `/api/v3/bots/{bot}/...`; the rest never resolve `--bot`.
    fn needs_bot(&self) -> bool {
        !matches!(
            self,
            Self::Login { .. } | Self::Me | Self::Bot { .. } | Self::Chat { .. } | Self::Task { .. }
        )
    }
}
#[derive(Subcommand)]
enum BotCommand {
    List,
    Show {
        bot: Uuid,
    },
    Create {
        name: String,
        /// `#RRGGBB`
        #[arg(long, default_value = "#6b7280")]
        color: String,
    },
}
#[derive(Subcommand)]
enum SessionCommand {
    New(NewSession),
    List {
        #[arg(long, default_value_t = 100)]
        limit: u32,
        #[arg(long)]
        after: Option<Uuid>,
    },
    Show {
        session: Uuid,
    },
    Runs {
        session: Uuid,
    },
    Messages {
        session: Uuid,
    },
    Rename {
        session: Uuid,
        title: String,
    },
    /// Configure inference before the draft session's first message.
    Configure {
        session: Uuid,
        #[arg(long)]
        provider: String,
        #[arg(long)]
        model: String,
    },
    Archive {
        session: Uuid,
        #[arg(long)]
        restore: bool,
    },
    /// Queue a future turn without injecting it into the active transcript.
    Queue {
        session: Uuid,
        message: String,
    },
    Inputs {
        session: Uuid,
    },
    RemoveInput {
        session: Uuid,
        input: Uuid,
    },
    /// Release this terminal session's workspace binding; does not delete the remote workspace.
    ReleaseWorkspace {
        session: Uuid,
    },
}
#[derive(Subcommand)]
enum ChatCommand {
    Channels {
        #[arg(long)]
        after: Option<Uuid>,
        #[arg(long, default_value_t=50, value_parser=clap::value_parser!(u32).range(1..=100))]
        limit: u32,
    },
    Show {
        channel: Uuid,
    },
    Send {
        channel: Uuid,
        message: String,
        #[arg(long)]
        reply_to: Option<Uuid>,
    },
    Search {
        query: String,
    },
}
#[derive(Subcommand)]
enum TaskCommand {
    Boards {
        #[arg(long)]
        after: Option<Uuid>,
        #[arg(long, default_value_t=50, value_parser=clap::value_parser!(u32).range(1..=100))]
        limit: u32,
    },
    Board {
        board: Uuid,
        #[arg(long)]
        before: Option<Uuid>,
        #[arg(long, default_value_t=100, value_parser=clap::value_parser!(u32).range(1..=200))]
        limit: u32,
    },
    Show {
        note: Uuid,
    },
    Create {
        board: Uuid,
        title: String,
        #[arg(long)]
        body: Option<String>,
    },
    Comment {
        note: Uuid,
        message: String,
    },
}
#[derive(Args)]
struct NewSession {
    #[arg(long, requires = "model")]
    provider: Option<String>,
    #[arg(long, requires = "provider")]
    model: Option<String>,
    #[arg(long)]
    title: Option<String>,
    #[arg(long)]
    task_id: Option<Uuid>,
    /// Disable the requested permission to provision remote workspaces.
    #[arg(long)]
    no_provision: bool,
    /// Disable the requested permission to write files remotely.
    #[arg(long)]
    no_write: bool,
    /// Disable the requested permission to execute remote shell commands.
    #[arg(long)]
    no_shell: bool,
    /// Disable the requested permission to publish changes.
    #[arg(long)]
    no_publish: bool,
    /// Disable the requested permission to expose a public preview.
    #[arg(long)]
    no_public_preview: bool,
}
impl NewSession {
    fn into_request(self) -> CreateSession {
        CreateSession {
            provider: self.provider,
            model: self.model,
            title: self.title,
            task_id: self.task_id,
            policy: Policy {
                allow_provision: !self.no_provision,
                allow_write: !self.no_write,
                allow_shell: !self.no_shell,
                allow_publish: !self.no_publish,
                allow_public_preview: !self.no_public_preview,
            },
        }
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    url: String,
    api_key: String,
}

struct Api {
    http: reqwest::Client,
    url: String,
    key: String,
    bot: Option<Uuid>,
}
impl Api {
    fn new(url: &str, key: String, bot: Option<Uuid>) -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .build()?,
            url: validate_url(url)?,
            key,
            bot,
        })
    }
    fn bot_path(&self, path: &str) -> Result<String> {
        let bot = self
            .bot
            .context("Choose a bot with --bot or STARKBOT_BOT_ID; see `starkbot bot list`")?;
        Ok(format!("/api/v3/bots/{bot}{path}"))
    }
    async fn global(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        Ok(self.response(method, path, body).await?.0)
    }
    async fn verify(&self) -> Result<Value> {
        let profile = self.get("/api/v3/me").await?;
        check_profile(&profile)?;
        Ok(profile)
    }
    async fn command(&self, operation: &str, resource_id: Uuid, payload: Value) -> Result<Value> {
        self.post("/api/v3/commands", json!({"id":Uuid::new_v4(),"operation":operation,"resource_id":resource_id,"payload":payload})).await
    }
    async fn response(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(Value, Option<String>)> {
        let mut request = self
            .http
            .request(method, format!("{}{}", self.url, path))
            .timeout(Duration::from_secs(60));
        if !self.key.is_empty() {
            request = request.bearer_auth(&self.key);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.context("API request failed")?;
        let status = response.status();
        let next_cursor = response
            .headers()
            .get("x-next-cursor")
            .map(|value| value.to_str().map(str::to_owned))
            .transpose()?;
        let bytes = response.bytes().await.context("Reading API response")?;
        if !status.is_success() {
            let message = match serde_json::from_slice::<ErrorBody>(&bytes) {
                Ok(error) => format!("{}: {} ({status})", error.error.code, error.error.message),
                Err(_) => format!("API returned {status}"),
            };
            return Err(HttpStatus { status, message }.into());
        }
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).context("Invalid JSON API response")?
        };
        Ok((value, next_cursor))
    }
    async fn get(&self, path: &str) -> Result<Value> {
        Ok(self.response(reqwest::Method::GET, path, None).await?.0)
    }
    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        Ok(self
            .response(reqwest::Method::POST, path, Some(body))
            .await?
            .0)
    }
    async fn patch(&self, path: &str, body: Value) -> Result<Value> {
        Ok(self
            .response(reqwest::Method::PATCH, path, Some(body))
            .await?
            .0)
    }
    /// One page; prints where the next one starts (the `x-next-cursor` header, a
    /// `next_after` field, or the last id of a full array page).
    async fn page(&self, path: &str, limit: u32) -> Result<Value> {
        let (value, cursor) = self.response(reqwest::Method::GET, path, None).await?;
        if let Some(cursor) = next_hint(&value, cursor, limit) {
            eprintln!("Next cursor: {cursor} (use --after)");
        }
        Ok(value)
    }
    /// Every item, following `x-next-cursor` until a page comes back without one.
    async fn all(&self, path: &str) -> Result<Value> {
        let mut values = Vec::new();
        let mut cursor = None;
        let mut seen = std::collections::HashSet::new();
        let separator = if path.contains('?') { '&' } else { '?' };
        loop {
            let mut page_path = format!("{path}{separator}limit=100");
            if let Some(cursor) = &cursor {
                page_path.push_str(&format!("&after={cursor}"));
            }
            let (value, next) = self
                .response(reqwest::Method::GET, &page_path, None)
                .await?;
            let Value::Array(page) = value else {
                bail!("Expected paginated array");
            };
            let empty = page.is_empty();
            values.extend(page);
            match next {
                Some(next) if !next.is_empty() && !empty => {
                    if !seen.insert(next.clone()) {
                        bail!("Pagination cursor did not advance");
                    }
                    cursor = Some(next);
                }
                _ => return Ok(Value::Array(values)),
            }
        }
    }
    async fn run(&self, id: Uuid) -> Result<Run> {
        Ok(serde_json::from_value(
            self.get(&self.bot_path(&format!("/runs/{id}"))?).await?,
        )?)
    }

    async fn watch(&self, id: Uuid, mut cursor: i64, force_json: bool) -> Result<Watched> {
        if cursor < 0 {
            bail!("--after must be nonnegative");
        }
        let terminal = io::stdout().is_terminal() && !force_json;
        loop {
            let request = self
                .http
                .get(format!(
                    "{}{}",
                    self.url,
                    self.bot_path(&format!("/runs/{id}/events?after={cursor}"))?
                ))
                .bearer_auth(&self.key)
                .header("Accept", "text/event-stream")
                .header("Last-Event-ID", cursor.to_string());
            let response = tokio::select! {
                _ = tokio::signal::ctrl_c() => return Ok(Watched::Interrupted),
                result = request.send() => result,
            };
            let mut stream_failed = false;
            match response {
                Ok(response) => {
                    let status = response.status();
                    if !status.is_success() {
                        if status.is_client_error() {
                            bail!("Event stream returned {status}");
                        }
                        stream_failed = true;
                    } else {
                        let mut decoder = SseDecoder::default();
                        let mut stream = response.bytes_stream();
                        loop {
                            let next = tokio::select! {
                                _ = tokio::signal::ctrl_c() => return Ok(Watched::Interrupted),
                                next = tokio::time::timeout(Duration::from_secs(45), stream.next()) => next,
                            };
                            match next {
                                Ok(Some(Ok(bytes))) => {
                                    for frame in decoder.push(&bytes)? {
                                        let event: Event = serde_json::from_str(&frame.data)
                                            .context("Invalid event JSON")?;
                                        if event.run_id != id {
                                            bail!("Event stream run identity mismatch");
                                        }
                                        if event.id <= cursor {
                                            continue;
                                        }
                                        if !frame.id.is_empty()
                                            && frame.id.parse::<i64>()? != event.id
                                        {
                                            bail!("Event cursor mismatch");
                                        }
                                        render_event(&event, terminal)?;
                                        cursor = event.id;
                                    }
                                }
                                Ok(None) => break,
                                Ok(Some(Err(_))) | Err(_) => {
                                    stream_failed = true;
                                    break;
                                }
                            }
                        }
                    }
                }
                Err(_) => stream_failed = true,
            }
            // Durable state, not the socket closing or model prose, determines completion.
            match self.run(id).await {
                Ok(run)
                    if run.status.terminal()
                        || run.status == starkbot_core::RunStatus::AwaitingInput =>
                {
                    // A connection failure might have omitted the final committed events. Replay
                    // from the cursor before exiting, using the durable JSON trace endpoint.
                    loop {
                        let events: Vec<Event> = serde_json::from_value(
                            self.get(&self.bot_path(&format!("/runs/{id}/trace?after={cursor}&limit=1000"))?)
                                .await?,
                        )?;
                        let count = events.len();
                        for event in events {
                            if event.id > cursor {
                                render_event(&event, terminal)?;
                                cursor = event.id;
                            }
                        }
                        if count < 1000 {
                            break;
                        }
                    }
                    if terminal {
                        eprintln!("\n[{}]", run.status.as_str());
                    }
                    if run.status == starkbot_core::RunStatus::Failed {
                        eprintln!(
                            "Run failed: {}",
                            terminal_safe(run.error.as_deref().unwrap_or("see trace"))
                        );
                    }
                    return Ok(Watched::Finished(run.status));
                }
                Ok(_) => {}
                Err(error) => {
                    if terminal {
                        eprintln!("Status unavailable: {error}");
                    }
                }
            }
            if terminal && stream_failed {
                eprintln!("Reconnecting after event {cursor}…");
            }
            tokio::select! { _ = tokio::signal::ctrl_c() => return Ok(Watched::Interrupted), _ = tokio::time::sleep(Duration::from_secs(2)) => {} }
        }
    }
}
/// How `watch` ended. The process exit code is [`Watched::exit_code`].
#[derive(Debug, PartialEq)]
enum Watched {
    Finished(starkbot_core::RunStatus),
    Interrupted,
}
impl Watched {
    /// 0 succeeded or awaiting input, 3 failed, 4 cancelled, 130 Ctrl-C
    /// (other errors exit 1).
    fn exit_code(&self) -> i32 {
        match self {
            Self::Finished(starkbot_core::RunStatus::Failed) => 3,
            Self::Finished(starkbot_core::RunStatus::Cancelled) => 4,
            Self::Finished(_) => 0,
            Self::Interrupted => 130,
        }
    }
}
fn exit_after_watch(watched: Watched) -> Result<()> {
    io::stdout().flush()?;
    match watched.exit_code() {
        0 => Ok(()),
        code => std::process::exit(code),
    }
}

/// A non-success HTTP answer; keeps the status so callers can tell transient failures.
#[derive(Debug)]
struct HttpStatus {
    status: reqwest::StatusCode,
    message: String,
}
impl std::fmt::Display for HttpStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}
impl std::error::Error for HttpStatus {}
/// A transport failure, a 5xx or a 429: worth retrying an idempotent request.
fn transient(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<reqwest::Error>()
            || cause.downcast_ref::<HttpStatus>().is_some_and(|http| {
                http.status.is_server_error()
                    || http.status == reqwest::StatusCode::TOO_MANY_REQUESTS
            })
    })
}
/// Where the next page starts: the `x-next-cursor` header, a `next_after` field, or the
/// last id of a full array page.
fn next_hint(value: &Value, header: Option<String>, limit: u32) -> Option<String> {
    header.filter(|cursor| !cursor.is_empty()).or_else(|| {
        if let Some(next) = value.get("next_after").and_then(Value::as_str) {
            return Some(next.to_owned());
        }
        let page = value.as_array()?;
        (page.len() >= limit as usize)
            .then(|| page.last()?.get("id")?.as_str().map(str::to_owned))
            .flatten()
    })
}
/// The CLI URL from `--url`/STARKBOT_URL or the profile, normalized like a saved one so
/// `https://Host/` and `https://host` name the same profile.
fn resolve_target(
    flag: Option<&str>,
    environment_key: Option<String>,
    config: Option<&Config>,
) -> Result<(String, String)> {
    let url = match flag {
        Some(url) => validate_url(url)?,
        None => match config {
            Some(config) => validate_url(&config.url)?,
            None => validate_url("http://127.0.0.1:8080")?,
        },
    };
    let key = environment_key
        .or_else(|| {
            config
                .filter(|c| validate_url(&c.url).is_ok_and(|saved| saved == url))
                .map(|c| c.api_key.clone())
        })
        .context("Not logged in: use starkbot login --url URL, or STARKBOT_API_KEY")?;
    Ok((url, key))
}
/// A bot UUID, or the id of the one bot with exactly this name.
async fn resolve_bot(api: &Api, value: &str) -> Result<Uuid> {
    if let Ok(id) = Uuid::parse_str(value) {
        return Ok(id);
    }
    let listed = api.get("/api/v3/bots").await?;
    let named: Vec<&Value> = listed["bots"]
        .as_array()
        .context("Invalid bot list")?
        .iter()
        .filter(|bot| bot["name"].as_str() == Some(value))
        .collect();
    match named.as_slice() {
        [bot] => Ok(Uuid::parse_str(bot["id"].as_str().context("Bot has no id")?)?),
        [] => bail!("No bot is named {value:?}; see `starkbot bot list`"),
        many => bail!(
            "{} bots are named {value:?}; pass the bot id instead",
            many.len()
        ),
    }
}
fn render_event(event: &Event, terminal: bool) -> Result<()> {
    if terminal {
        if event.kind == "text_delta" {
            if let Some(text) = event.data.get("text").and_then(Value::as_str) {
                print!("{}", terminal_safe(text));
                io::stdout().flush()?;
            }
        } else {
            eprintln!("\n[{} #{}] {}", event.kind, event.id, event.data);
        }
    } else {
        println!("{}", serde_json::to_string(event)?);
    }
    Ok(())
}

/// Model text is attacker-influenced (prompt injection). Drop C0/C1 controls other than
/// newline/tab so it cannot emit ESC/CSI/OSC sequences (clipboard writes, disguised links,
/// cursor tricks that rewrite what the run appears to have done).
fn terminal_safe(text: &str) -> String {
    text.chars()
        .filter(|c| matches!(c, '\n' | '\t') || !c.is_control())
        .collect()
}

fn validate_url(value: &str) -> Result<String> {
    let url = reqwest::Url::parse(value).context("Invalid API URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        bail!("API URL must be an HTTP(S) origin with no credentials, query, fragment or path");
    }
    if url.scheme() != "https"
        && !matches!(
            url.host_str(),
            Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
        )
    {
        bail!("Remote servers require HTTPS; HTTP is supported only on loopback");
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}
fn config_path() -> Result<PathBuf> {
    let root = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(value) => PathBuf::from(value),
        None => PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".config"),
    };
    Ok(root.join("starkbot-exa/client.json"))
}
#[cfg(unix)]
fn load_config() -> Result<Option<Config>> {
    let path = config_path()?;
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !metadata.file_type().is_file() {
        bail!("Config must be a regular file, not a symlink");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            bail!(
                "Config permissions are unsafe; chmod 600 {}",
                path.display()
            );
        }
    }
    let config = serde_json::from_slice(&fs::read(path)?).context(
        "Invalid client config; log in again with `starkbot login`",
    )?;
    Ok(Some(config))
}
#[cfg(unix)]
fn save_config(config: &Config) -> Result<()> {
    let path = config_path()?;
    let directory = path.parent().context("Config path has no parent")?;
    fs::create_dir_all(directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }
    let temporary = directory.join(format!(".client-{}.json", Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| -> Result<()> {
        let mut file = options.open(&temporary)?;
        file.write_all(&serde_json::to_vec(config)?)?;
        file.sync_all()?;
        fs::rename(&temporary, &path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}
// Never silently write a reusable bearer into a platform file without an
// implemented private-permissions contract. Environment credentials still work.
#[cfg(not(unix))]
fn load_config() -> Result<Option<Config>> {
    Ok(None)
}
#[cfg(not(unix))]
fn save_config(_: &Config) -> Result<()> {
    bail!(
        "Secure persisted login requires Unix permissions; use STARKBOT_API_KEY and STARKBOT_URL on this platform"
    )
}
fn print_json(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
/// `/api/v3/me` must name a user holding one of the instance roles.
fn check_profile(profile: &Value) -> Result<()> {
    if !matches!(
        profile["user"]["role"].as_str(),
        Some("admin" | "member" | "viewer")
    ) {
        bail!("Invalid user profile");
    }
    Ok(())
}

/// Device credentials are obtained only from the real server approval flow;
/// neither the browser URL nor polling output contains a bearer credential.
/// Transient poll failures (network, 5xx, 429) keep polling until the code expires.
/// Returns the approved key and its id.
async fn device_key(url: &str) -> Result<(String, String)> {
    let api = Api::new(url, String::new(), None)?;
    let start = api
        .global(
            reqwest::Method::POST,
            "/api/v3/device/start",
            Some(json!({})),
        )
        .await?;
    let code = start["device_code"]
        .as_str()
        .context("Missing device code")?;
    let verification = start["verification_uri"]
        .as_str()
        .context("Missing verification URI")?;
    let verification_url = reqwest::Url::parse(verification)?;
    if verification_url.origin() != reqwest::Url::parse(url)?.origin() {
        bail!("Device approval URI is not on the configured server");
    }
    eprintln!(
        "Open {verification} and approve code {}",
        start["user_code"].as_str().context("Missing user code")?
    );
    let expires = start["expires_in"]
        .as_u64()
        .context("Missing device expiry")?
        .min(1800);
    let mut interval = start["interval"]
        .as_u64()
        .context("Missing polling interval")?
        .clamp(1, 30);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(expires);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => bail!("Device login cancelled"),
            _ = tokio::time::sleep(Duration::from_secs(interval)) => {}
        }
        if tokio::time::Instant::now() >= deadline {
            bail!("Device authorization expired; start login again");
        }
        let poll = match api
            .global(
                reqwest::Method::POST,
                "/api/v3/device/poll",
                Some(json!({"device_code":code})),
            )
            .await
        {
            Ok(poll) => poll,
            Err(error) if transient(&error) => {
                if error
                    .downcast_ref::<HttpStatus>()
                    .is_some_and(|http| http.status == reqwest::StatusCode::TOO_MANY_REQUESTS)
                {
                    interval = (interval + 5).min(30);
                }
                eprintln!("Polling failed ({error}); retrying");
                continue;
            }
            Err(error) => return Err(error),
        };
        match poll["status"].as_str() {
            Some("pending") => {}
            Some("approved") => {
                let key = poll["key"]
                    .as_str()
                    .context("Approved device did not return a key")?;
                let id = poll["key_id"].as_str().unwrap_or("unknown");
                return Ok((key.to_owned(), id.to_owned()));
            }
            _ => bail!("Device authorization was not approved"),
        }
    }
}

/// Device login end to end: the approved key is verified against `/me` (retrying
/// transient failures). An API key cannot revoke itself, so if it can't be verified the
/// error names the unsaved key's id and where to revoke it, rather than orphaning it.
async fn device_login(url: &str, retry_delay: Duration) -> Result<(String, Value)> {
    let (key, key_id) = device_key(url).await?;
    let api = Api::new(url, key.clone(), None)?;
    let mut attempts = 0;
    loop {
        match api.verify().await {
            Ok(profile) => return Ok((key, profile)),
            Err(error) if transient(&error) && attempts < 5 => {
                attempts += 1;
                tokio::time::sleep(retry_delay).await;
            }
            Err(error) => {
                return Err(error.context(format!(
                    "Login authentication failed; config was not changed. The approved device key {key_id} was not saved: revoke it in the browser under Account → API keys ({url}/account)"
                )));
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let environment_key = std::env::var("STARKBOT_API_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty());
    if let Command::Login { device } = &cli.command {
        let url = validate_url(cli.url.as_deref().unwrap_or("http://127.0.0.1:8080"))?;
        let (key, profile) = if *device {
            device_login(&url, Duration::from_secs(2)).await?
        } else {
            let key = match environment_key {
                Some(key) => key,
                None => {
                    if io::stdin().is_terminal() {
                        bail!(
                            "Pipe the API key to stdin or set STARKBOT_API_KEY. Interactive echo is disabled by refusing terminal input."
                        );
                    }
                    let mut input = String::new();
                    io::stdin().take(8193).read_to_string(&mut input)?;
                    if input.len() > 8192 {
                        bail!("API key input is too long");
                    }
                    input.trim().to_owned()
                }
            };
            if key.is_empty() || key.chars().any(char::is_whitespace) {
                bail!("Expected one nonempty API key");
            }
            let profile = Api::new(&url, key.clone(), None)?
                .verify()
                .await
                .context("Login authentication failed; config was not changed")?;
            (key, profile)
        };
        save_config(&Config { url, api_key: key })?;
        eprintln!(
            "Authenticated as {} ({}). Saved permission-restricted client config.",
            profile["user"]["email"].as_str().unwrap_or("unknown"),
            profile["user"]["role"].as_str().unwrap_or("unknown"),
        );
        return Ok(());
    }
    // A fully environment-configured client does not read credentials from disk.
    let config = if cli.url.is_some() && environment_key.is_some() {
        None
    } else {
        load_config()?
    };
    let (url, key) = resolve_target(cli.url.as_deref(), environment_key, config.as_ref())?;
    let mut api = Api::new(&url, key, None)?;
    // Only bot-scoped commands resolve (and so can fail on) the bot selection.
    if cli.command.needs_bot()
        && let Some(bot) = cli.bot.as_deref().map(str::trim).filter(|bot| !bot.is_empty())
    {
        api.bot = Some(resolve_bot(&api, bot).await?);
    }
    let value = match cli.command {
        Command::Login { .. } => unreachable!(),
        Command::Me => api.verify().await?,
        Command::Bot { command } => match command {
            BotCommand::List => api.get("/api/v3/bots").await?,
            BotCommand::Show { bot } => api.get(&format!("/api/v3/bots/{bot}")).await?,
            BotCommand::Create { name, color } => {
                api.post("/api/v3/bots", json!({"name": name, "color": color})).await?
            }
        },
        Command::Chat { command } => match command {
            ChatCommand::Channels { after, limit } => {
                let mut path = format!("/api/v3/channels?limit={limit}");
                if let Some(after) = after {
                    path.push_str(&format!("&after={after}"));
                }
                api.get(&path).await?
            }
            ChatCommand::Show { channel } => {
                api.get(&format!("/api/v3/channels/{channel}")).await?
            }
            ChatCommand::Send {
                channel,
                message,
                reply_to,
            } => {
                api.command(
                    "chat.send",
                    channel,
                    json!({"body":message,"reply_to":reply_to}),
                )
                .await?
            }
            ChatCommand::Search { query } => {
                let query: String =
                    reqwest::Url::parse_with_params("https://query.invalid/", &[("q", query)])?
                        .query()
                        .context("Missing encoded query")?
                        .to_owned();
                api.get(&format!("/api/v3/chat/search?{query}")).await?
            }
        },
        Command::Task { command } => match command {
            TaskCommand::Boards { after, limit } => {
                let mut path = format!("/api/v3/boards?limit={limit}");
                if let Some(after) = after {
                    path.push_str(&format!("&after={after}"));
                }
                api.page(&path, limit).await?
            }
            TaskCommand::Board {
                board,
                before,
                limit,
            } => {
                let mut path = format!("/api/v3/boards/{board}?limit={limit}");
                if let Some(before) = before {
                    path.push_str(&format!("&before={before}"));
                }
                api.get(&path).await?
            }
            TaskCommand::Show { note } => api.get(&format!("/api/v3/notes/{note}")).await?,
            TaskCommand::Create { board, title, body } => {
                api.command(
                    "note.create",
                    board,
                    json!({"title":title,"body":body.unwrap_or_default()}),
                )
                .await?
            }
            TaskCommand::Comment { note, message } => {
                let task = api.get(&format!("/api/v3/notes/{note}")).await?;
                let board = task["note"]["board_id"]
                    .as_str()
                    .context("Task has no board")?;
                api.command(
                    "note.comment",
                    Uuid::parse_str(board)?,
                    json!({"note_id":note,"body":message}),
                )
                .await?
            }
        },
        Command::Session { command } => match command {
            SessionCommand::New(args) => {
                let body = args.into_request();
                api.post(&api.bot_path("/sessions")?, serde_json::to_value(body)?)
                    .await?
            }
            SessionCommand::List { limit, after } => {
                let mut path = api.bot_path(&format!("/sessions?limit={limit}"))?;
                if let Some(after) = after {
                    path.push_str(&format!("&after={after}"));
                }
                api.page(&path, limit).await?
            }
            SessionCommand::Show { session } => {
                api.get(&api.bot_path(&format!("/sessions/{session}"))?)
                    .await?
            }
            SessionCommand::Runs { session } => {
                api.all(&api.bot_path(&format!("/sessions/{session}/runs"))?)
                    .await?
            }
            SessionCommand::Messages { session } => {
                api.all(&api.bot_path(&format!("/sessions/{session}/messages"))?)
                    .await?
            }
            SessionCommand::Rename { session, title } => {
                api.patch(
                    &api.bot_path(&format!("/sessions/{session}"))?,
                    json!({"title":title}),
                )
                .await?
            }
            SessionCommand::Configure {
                session,
                provider,
                model,
            } => {
                api.patch(
                    &api.bot_path(&format!("/sessions/{session}"))?,
                    json!({"provider":provider,"model":model}),
                )
                .await?
            }
            SessionCommand::Archive { session, restore } => {
                api.patch(
                    &api.bot_path(&format!("/sessions/{session}"))?,
                    json!({"archived":!restore}),
                )
                .await?
            }
            SessionCommand::Queue { session, message } => {
                api.post(
                    &api.bot_path(&format!("/sessions/{session}/inputs"))?,
                    json!({"message":message}),
                )
                .await?
            }
            SessionCommand::Inputs { session } => {
                api.get(&api.bot_path(&format!("/sessions/{session}/inputs"))?)
                    .await?
            }
            SessionCommand::RemoveInput { session, input } => {
                api.global(
                    reqwest::Method::DELETE,
                    &api.bot_path(&format!("/sessions/{session}/inputs/{input}"))?,
                    None,
                )
                .await?
            }
            SessionCommand::ReleaseWorkspace { session } => {
                api.post(
                    &api.bot_path(&format!("/sessions/{session}/release-workspace"))?,
                    json!({}),
                )
                .await?
            }
        },
        Command::Send {
            session,
            message,
            watch,
        } => {
            let value = api
                .post(
                    &api.bot_path(&format!("/sessions/{session}/messages"))?,
                    json!({"message": message,"command_id":Uuid::new_v4()}),
                )
                .await?;
            if watch {
                let accepted: Accepted = serde_json::from_value(value)?;
                eprintln!("Run {}", accepted.run_id);
                return exit_after_watch(api.watch(accepted.run_id, 0, false).await?);
            }
            value
        }
        Command::Watch { run, after, json } => {
            return exit_after_watch(api.watch(run, after, json).await?);
        }
        Command::Status { run } => api.get(&api.bot_path(&format!("/runs/{run}"))?).await?,
        Command::Steer { run, message } => {
            api.post(
                &api.bot_path(&format!("/runs/{run}/steer"))?,
                json!({"message": message,"command_id":Uuid::new_v4()}),
            )
            .await?
        }
        Command::Cancel { run } => {
            api.post(&api.bot_path(&format!("/runs/{run}/cancel"))?, json!({}))
                .await?
        }
        Command::Reconcile { run } => {
            api.post(&api.bot_path(&format!("/runs/{run}/reconcile"))?, json!({}))
                .await?
        }
        Command::Approvals { run, pending } => {
            let filter = if pending { "?status=pending" } else { "" };
            api.all(&api.bot_path(&format!("/runs/{run}/approvals{filter}"))?)
                .await?
        }
        Command::Approve { approval, reject } => {
            api.post(
                &api.bot_path(&format!("/approvals/{approval}/resolve"))?,
                json!({"approved": !reject}),
            )
            .await?
        }
        Command::Diff { session } => {
            api.get(&api.bot_path(&format!("/sessions/{session}/diff"))?)
                .await?
        }
        Command::Trace { run, after } => {
            api.get(&api.bot_path(&format!(
                "/runs/{run}/trace?after={after}&limit=1000"
            ))?)
            .await?
        }
    };
    print_json(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_session(arguments: &[&str]) -> (Option<String>, CreateSession) {
        let cli = Cli::try_parse_from(
            ["starkbot", "session", "new"]
                .into_iter()
                .chain(arguments.iter().copied()),
        )
        .unwrap();
        let Command::Session {
            command: SessionCommand::New(args),
        } = cli.command
        else {
            panic!("Expected new session command");
        };
        (cli.bot, args.into_request())
    }

    #[test]
    fn new_session_is_immediate_draft_with_requested_permissions() {
        let (_, request) = new_session(&[]);
        for removed in ["--repo", "--branch", "--workspace-id"] {
            assert!(
                Cli::try_parse_from(["starkbot", "session", "new", removed, "x"]).is_err(),
                "{removed} must not exist"
            );
        }
        assert!(request.provider.is_none());
        assert!(request.model.is_none());
        assert!(request.policy.allow_provision);
        assert!(request.policy.allow_write);
        assert!(request.policy.allow_shell);
        assert!(request.policy.allow_publish);
        assert!(request.policy.allow_public_preview);
        let body = serde_json::to_value(request).unwrap();
        assert!(body.get("project_id").is_none());
        assert!(body["provider"].is_null());
        assert!(body["model"].is_null());
    }

    #[test]
    fn new_session_can_explicitly_disable_every_requested_permission() {
        let (_, request) = new_session(&[
            "--no-provision",
            "--no-write",
            "--no-shell",
            "--no-publish",
            "--no-public-preview",
        ]);
        assert!(!request.policy.allow_provision);
        assert!(!request.policy.allow_write);
        assert!(!request.policy.allow_shell);
        assert!(!request.policy.allow_publish);
        assert!(!request.policy.allow_public_preview);
    }

    #[test]
    fn inference_configuration_requires_an_explicit_pair() {
        for arguments in [
            vec!["starkbot", "session", "new", "--provider", "openai"],
            vec!["starkbot", "session", "new", "--model", "explicit-model"],
        ] {
            assert!(Cli::try_parse_from(arguments).is_err());
        }
        let (_, request) = new_session(&["--provider", "openai", "--model", "explicit-model"]);
        assert_eq!(request.provider.as_deref(), Some("openai"));
        assert_eq!(request.model.as_deref(), Some("explicit-model"));
    }

    #[test]
    fn bot_selection_is_global_and_profile_holds_only_url_and_key() {
        let bot = "11111111-1111-4111-8111-111111111111";
        let (selected, _) = new_session(&["--bot", bot]);
        assert_eq!(selected.as_deref(), Some(bot));
        let selected = Some(Uuid::parse_str(bot).unwrap());
        let api = Api::new("https://agent.example", "test-only".into(), selected).unwrap();
        assert_eq!(
            api.bot_path("/sessions").unwrap(),
            format!("/api/v3/bots/{bot}/sessions")
        );
        let unbound = Api::new("https://agent.example", "test-only".into(), None).unwrap();
        assert!(unbound.bot_path("/sessions").is_err());
        let profile: Config = serde_json::from_value(
            json!({"url":"https://agent.example", "api_key":"test-only"}),
        )
        .unwrap();
        assert_eq!(profile.url, "https://agent.example");
        assert!(
            serde_json::from_value::<Config>(json!({
                "url":"https://agent.example", "api_key":"test-only", "project_id":bot, "profile":{},
            }))
            .is_err(),
            "legacy project profiles are rejected"
        );
    }

    #[test]
    fn profile_requires_an_instance_role() {
        for role in ["admin", "member", "viewer"] {
            check_profile(&json!({"user":{"id":Uuid::new_v4(),"role":role},"credential":{"kind":"api_key","scope":"read"}})).unwrap();
        }
        assert!(check_profile(&json!({"user":{"role":"owner"}})).is_err());
        assert!(check_profile(&json!({"user":null})).is_err());
    }

    #[test]
    fn project_and_parent_scope_commands_are_gone() {
        assert!(Cli::try_parse_from(["starkbot", "project", "list"]).is_err());
        assert!(
            Cli::try_parse_from([
                "starkbot",
                "--project-id",
                "11111111-1111-4111-8111-111111111111",
                "me"
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["starkbot", "org"]).is_err());
        assert!(Cli::try_parse_from(["starkbot", "bot", "list"]).is_ok());
        assert!(validate_url("https://agent.example/steal").is_err());
        assert!(validate_url("https://token@agent.example").is_err());
    }

    #[test]
    fn terminal_output_cannot_carry_escape_sequences() {
        assert_eq!(
            terminal_safe("ok\x1b]52;c;ZWNobyBwd25lZA==\x07 done\u{9b}2J\n\tnext"),
            "ok]52;c;ZWNobyBwd25lZA== done2J\n\tnext"
        );
    }

    use axum::{
        http::{Method, StatusCode, Uri},
        response::{IntoResponse, Response},
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    /// Serves every request through `handler` on a loopback port; returns the origin.
    async fn serve<F>(handler: F) -> String
    where
        F: Fn(Method, Uri) -> Response + Clone + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let router = axum::Router::new().fallback(move |method: Method, uri: Uri| {
            let handler = handler.clone();
            async move { handler(method, uri) }
        });
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        url
    }
    fn json_response(value: Value) -> Response {
        axum::Json(value).into_response()
    }

    #[test]
    fn flag_and_env_urls_match_the_saved_profile_after_normalization() {
        let saved = Config {
            url: "https://agent.example".into(),
            api_key: "saved".into(),
        };
        for flag in [
            "https://agent.example/",
            "https://AGENT.example",
            "https://agent.example",
        ] {
            assert_eq!(
                resolve_target(Some(flag), None, Some(&saved)).unwrap(),
                ("https://agent.example".to_owned(), "saved".to_owned()),
                "{flag}"
            );
        }
        assert!(resolve_target(Some("https://other.example"), None, Some(&saved)).is_err());
        assert_eq!(
            resolve_target(None, Some("env".into()), Some(&saved)).unwrap().1,
            "env"
        );
    }

    #[tokio::test]
    async fn bot_names_resolve_and_never_break_botless_commands() {
        for bot in ["Release bot", ""] {
            let cli = Cli::try_parse_from(["starkbot", "--bot", bot, "me"]).unwrap();
            assert!(!cli.command.needs_bot(), "`me` ignores {bot:?}");
        }
        let cli = Cli::try_parse_from(["starkbot", "--bot", "Release bot", "session", "list"]);
        assert!(cli.unwrap().command.needs_bot());
        let release = Uuid::new_v4();
        let requests = Arc::new(AtomicUsize::new(0));
        let counted = requests.clone();
        let url = serve(move |_, uri| {
            counted.fetch_add(1, Ordering::SeqCst);
            assert_eq!(uri.path(), "/api/v3/bots");
            json_response(json!({"has_more":false,"bots":[
                {"id":release,"name":"Release bot"},
                {"id":Uuid::new_v4(),"name":"Twin"},
                {"id":Uuid::new_v4(),"name":"Twin"},
            ]}))
        })
        .await;
        let api = Api::new(&url, "test-only".into(), None).unwrap();
        assert_eq!(resolve_bot(&api, "Release bot").await.unwrap(), release);
        let twin = resolve_bot(&api, "Twin").await.unwrap_err().to_string();
        assert!(twin.contains("2 bots"), "{twin}");
        assert!(resolve_bot(&api, "Nope").await.is_err());
        let before = requests.load(Ordering::SeqCst);
        assert_eq!(resolve_bot(&api, &release.to_string()).await.unwrap(), release);
        assert_eq!(requests.load(Ordering::SeqCst), before, "a UUID needs no lookup");
    }

    #[tokio::test]
    async fn watch_exit_codes_distinguish_failed_cancelled_and_interrupted() {
        let status = Arc::new(Mutex::new("cancelled"));
        let current = status.clone();
        let run = Uuid::new_v4();
        let url = serve(move |_, uri| {
            let path = uri.path();
            if path.ends_with("/events") {
                ([("content-type", "text/event-stream")], "").into_response()
            } else if path.ends_with("/trace") {
                json_response(json!([]))
            } else {
                json_response(json!({
                    "id":run,"session_id":Uuid::new_v4(),"status":*current.lock().unwrap(),
                    "final_text":"","error":"boom","usage":{"input_tokens":0,"output_tokens":0},
                    "remote_job":null,"created_at":"2026-01-01T00:00:00Z"
                }))
            }
        })
        .await;
        let api = Api::new(&url, "test-only".into(), Some(Uuid::new_v4())).unwrap();
        for (name, expected, code) in [
            ("cancelled", starkbot_core::RunStatus::Cancelled, 4),
            ("failed", starkbot_core::RunStatus::Failed, 3),
            ("succeeded", starkbot_core::RunStatus::Succeeded, 0),
            ("awaiting_input", starkbot_core::RunStatus::AwaitingInput, 0),
        ] {
            *status.lock().unwrap() = name;
            let watched = api.watch(run, 0, true).await.unwrap();
            assert_eq!(watched, Watched::Finished(expected));
            assert_eq!(watched.exit_code(), code, "{name}");
        }
        assert_eq!(Watched::Interrupted.exit_code(), 130);
    }

    #[tokio::test]
    async fn runs_and_pending_approvals_page_through_every_item() {
        let queries = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = queries.clone();
        let url = serve(move |_, uri| {
            let query = uri.query().unwrap_or_default().to_owned();
            seen.lock().unwrap().push(format!("{}?{query}", uri.path()));
            if query.contains("after=") {
                return json_response(json!([{"id":"last"}]));
            }
            let page: Vec<Value> = (0..100).map(|n| json!({"id":format!("r{n}")})).collect();
            ([("x-next-cursor", "r99")], axum::Json(page)).into_response()
        })
        .await;
        let api = Api::new(&url, "test-only".into(), None).unwrap();
        let runs = api.all("/runs").await.unwrap();
        assert_eq!(runs.as_array().unwrap().len(), 101, "every page, not the newest 100");
        api.all("/runs/x/approvals?status=pending").await.unwrap();
        let queries = queries.lock().unwrap().clone();
        assert_eq!(
            queries,
            [
                "/runs?limit=100",
                "/runs?limit=100&after=r99",
                "/runs/x/approvals?status=pending&limit=100",
                "/runs/x/approvals?status=pending&limit=100&after=r99",
            ]
        );
        // `session list` / `task boards` hints.
        let full: Value = json!([{"id":"a"},{"id":"b"}]);
        assert_eq!(next_hint(&full, None, 2).as_deref(), Some("b"));
        assert_eq!(next_hint(&full, None, 3), None);
        assert_eq!(next_hint(&full, Some("h".into()), 3).as_deref(), Some("h"));
        let boards = json!({"boards":[],"has_more":true,"next_after":"n"});
        assert_eq!(next_hint(&boards, None, 50).as_deref(), Some("n"));
        assert_eq!(next_hint(&json!({"boards":[],"next_after":null}), None, 50), None);
    }

    /// A device-login stub: the first poll answers 503, the second approves `kid-1`;
    /// `/me` fails with 502 `me_failures` times, then returns a member profile.
    async fn device_server(me_failures: usize) -> (String, Arc<AtomicUsize>) {
        let polls = Arc::new(AtomicUsize::new(0));
        let me = Arc::new(AtomicUsize::new(0));
        let me_calls = me.clone();
        let origin = Arc::new(Mutex::new(String::new()));
        let verification = origin.clone();
        let url = serve(move |_, uri| match uri.path() {
            "/api/v3/device/start" => json_response(json!({
                "device_code":"dc","user_code":"ABCD","expires_in":60,"interval":1,
                "verification_uri":format!("{}/device", verification.lock().unwrap()),
            })),
            "/api/v3/device/poll" => match polls.fetch_add(1, Ordering::SeqCst) {
                0 => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                _ => json_response(json!({"status":"approved","key":"sk_test","key_id":"kid-1"})),
            },
            "/api/v3/me" if me_calls.fetch_add(1, Ordering::SeqCst) < me_failures => {
                StatusCode::BAD_GATEWAY.into_response()
            }
            "/api/v3/me" => json_response(json!({"user":{"role":"member","email":"m@example.test"}})),
            other => panic!("unexpected {other}"),
        })
        .await;
        *origin.lock().unwrap() = url.clone();
        (url, me)
    }

    #[tokio::test]
    async fn device_login_retries_transient_errors_and_names_an_unverified_key() {
        let (url, _) = device_server(1).await;
        let (key, profile) = device_login(&url, Duration::from_millis(10)).await.unwrap();
        assert_eq!((key.as_str(), &profile["user"]["role"]), ("sk_test", &json!("member")));

        let (url, me) = device_server(usize::MAX).await;
        let error = format!("{:#}", device_login(&url, Duration::from_millis(10)).await.unwrap_err());
        assert!(error.contains("kid-1") && error.contains("revoke"), "{error}");
        assert!(!error.contains("sk_test"), "the secret is never printed");
        assert_eq!(me.load(Ordering::SeqCst), 6, "transient /me failures are retried");
    }
}
