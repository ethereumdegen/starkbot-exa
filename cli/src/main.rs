//! Project-bound v2 client. `login --device` uses real browser approval;
//! `login` otherwise consumes an issued key from STARKBOT_API_KEY or piped
//! stdin. STARKBOT_PROJECT_ID/--project-id selects a verified project.
//! Keys and the project profile are saved atomically in a private 0600 file;
//! credentials are never sent to an overridden origin without a new key.
//! Create bots (each with its agent project) and manage invitations/keys in the browser at /bots.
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
    /// Project selected from your verified memberships; overrides the saved profile.
    #[arg(long, env = "STARKBOT_PROJECT_ID", global = true)]
    project_id: Option<Uuid>,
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
    /// Print your current verified user and project memberships.
    Me,
    /// List/select projects. Create bots in the browser at SERVER/bots.
    Project {
        #[command(subcommand)]
        command: ProjectCommand,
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
    Approvals {
        run: Uuid,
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
#[derive(Subcommand)]
enum ProjectCommand {
    List {
        #[arg(long)]
        after: Option<Uuid>,
        #[arg(long, default_value_t=50, value_parser=clap::value_parser!(u32).range(1..=100))]
        limit: u32,
    },
    /// Validate and save the project for this server and credential.
    Select { project: Uuid },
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
    project_id: Uuid,
    profile: Value,
}

struct Api {
    http: reqwest::Client,
    url: String,
    key: String,
    project_id: Option<Uuid>,
}
impl Api {
    fn new(url: &str, key: String) -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(10))
                .build()?,
            url: validate_url(url)?,
            key,
            project_id: None,
        })
    }
    fn project_path(&self, path: &str) -> Result<String> {
        let project = self.project_id.context(
            "Select a project with --project-id or `starkbot project select UUID`; create bots in the browser at /bots",
        )?;
        Ok(format!("/api/v2/projects/{project}{path}"))
    }
    async fn global(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        Ok(self.response(method, path, body).await?.0)
    }
    async fn verify(&mut self, selected: Option<Uuid>) -> Result<Value> {
        let profile = self
            .global(reqwest::Method::GET, "/api/v2/me", None)
            .await?;
        self.bind_profile(&profile, selected)?;
        Ok(profile)
    }
    fn bind_profile(&mut self, profile: &Value, selected: Option<Uuid>) -> Result<()> {
        let projects = profile["projects"]
            .as_array()
            .context("Invalid project membership profile")?;
        let project = selected.or_else(|| {
            (projects.len() == 1)
                .then(|| {
                    projects[0]["id"]
                        .as_str()
                        .and_then(|id| Uuid::parse_str(id).ok())
                })
                .flatten()
        });
        if let Some(project) = project {
            if !projects.iter().any(|item| {
                item["id"].as_str() == Some(project.to_string().as_str())
                    && matches!(item["role"].as_str(), Some("admin" | "member" | "viewer"))
            }) {
                bail!("Credential is not authorized for the selected project");
            }
            self.project_id = Some(project);
        }
        Ok(())
    }
    async fn command(&self, operation: &str, resource_id: Uuid, payload: Value) -> Result<Value> {
        self.post("/commands", json!({"id":Uuid::new_v4(),"operation":operation,"resource_id":resource_id,"payload":payload})).await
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
            if let Ok(error) = serde_json::from_slice::<ErrorBody>(&bytes) {
                bail!("{}: {} ({status})", error.error.code, error.error.message);
            }
            bail!("API returned {status}");
        }
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).context("Invalid JSON API response")?
        };
        Ok((value, next_cursor))
    }
    async fn get(&self, path: &str) -> Result<Value> {
        Ok(self
            .response(reqwest::Method::GET, &self.project_path(path)?, None)
            .await?
            .0)
    }
    fn save_project(&self, project: Uuid, profile: &Value) -> Result<()> {
        save_config(&Config {
            url: self.url.clone(),
            api_key: self.key.clone(),
            profile: profile.clone(),
            project_id: project,
        })
    }
    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        Ok(self
            .response(reqwest::Method::POST, &self.project_path(path)?, Some(body))
            .await?
            .0)
    }
    async fn page(&self, path: &str) -> Result<Value> {
        let (value, cursor) = self
            .response(reqwest::Method::GET, &self.project_path(path)?, None)
            .await?;
        if let Some(cursor) = cursor {
            eprintln!("Next cursor: {cursor} (use --after)");
        }
        Ok(value)
    }
    async fn all(&self, path: &str) -> Result<Value> {
        let mut values = Vec::new();
        let mut cursor = None;
        let mut seen = std::collections::HashSet::new();
        loop {
            let mut page_path = format!("{path}?limit=100");
            if let Some(cursor) = &cursor {
                page_path.push_str(&format!("&after={cursor}"));
            }
            let (value, next) = self
                .response(reqwest::Method::GET, &self.project_path(&page_path)?, None)
                .await?;
            let Value::Array(page) = value else {
                bail!("Expected paginated array");
            };
            values.extend(page);
            match next {
                Some(next) if !next.is_empty() => {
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
            self.get(&format!("/runs/{id}")).await?,
        )?)
    }

    async fn watch(&self, id: Uuid, mut cursor: i64, force_json: bool) -> Result<()> {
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
                    self.project_path(&format!("/runs/{id}/events?after={cursor}"))?
                ))
                .bearer_auth(&self.key)
                .header("Accept", "text/event-stream")
                .header("Last-Event-ID", cursor.to_string());
            let response = tokio::select! {
                _ = tokio::signal::ctrl_c() => return Ok(()),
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
                                _ = tokio::signal::ctrl_c() => return Ok(()),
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
                            self.get(&format!("/runs/{id}/trace?after={cursor}&limit=1000"))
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
                        bail!(
                            "Run failed: {}",
                            terminal_safe(run.error.as_deref().unwrap_or("see trace"))
                        );
                    }
                    return Ok(());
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
            tokio::select! { _ = tokio::signal::ctrl_c() => return Ok(()), _ = tokio::time::sleep(Duration::from_secs(2)) => {} }
        }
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
        "Invalid client config; log in again with a new project key using `starkbot login`",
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
        "Secure persisted login requires Unix permissions; use STARKBOT_API_KEY, STARKBOT_PROJECT_ID and STARKBOT_URL on this platform"
    )
}
fn print_json(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

/// Device credentials are obtained only from the real server approval flow;
/// neither the browser URL nor polling output contains a bearer credential.
async fn device_key(url: &str) -> Result<String> {
    let api = Api::new(url, String::new())?;
    let start = api
        .global(
            reqwest::Method::POST,
            "/api/v2/device/start",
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
    let interval = start["interval"]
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
        let poll = api
            .global(
                reqwest::Method::POST,
                "/api/v2/device/poll",
                Some(json!({"device_code":code})),
            )
            .await?;
        match poll["status"].as_str() {
            Some("pending") => {}
            Some("approved") => {
                return Ok(poll["key"]
                    .as_str()
                    .context("Approved device did not return a key")?
                    .to_owned());
            }
            _ => bail!("Device authorization was not approved"),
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
        let key = if *device {
            device_key(&url).await?
        } else {
            match environment_key {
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
            }
        };
        if key.is_empty() || key.chars().any(char::is_whitespace) {
            bail!("Expected one nonempty API key");
        }
        let mut api = Api::new(&url, key.clone())?;
        let profile = api
            .verify(cli.project_id)
            .await
            .context("Login authentication failed; config was not changed")?;
        let project_id = api
            .project_id
            .context("No authorized project; create a bot in the browser at /bots")?;
        save_config(&Config {
            url,
            api_key: key,
            profile,
            project_id,
        })?;
        eprintln!(
            "Authenticated for project {project_id}. Saved permission-restricted client config."
        );
        return Ok(());
    }
    // A fully environment-configured client does not read credentials from disk.
    let config = if cli.url.is_some() && environment_key.is_some() {
        None
    } else {
        load_config()?
    };
    let url = cli
        .url
        .or_else(|| config.as_ref().map(|c| c.url.clone()))
        .unwrap_or_else(|| "http://127.0.0.1:8080".into());
    let selected = match &cli.command {
        Command::Project {
            command: ProjectCommand::Select { project },
        } => Some(*project),
        _ => cli.project_id.or_else(|| {
            config
                .as_ref()
                .filter(|c| c.url == url)
                .map(|c| c.project_id)
        }),
    };
    let key = environment_key
        .or_else(|| {
            config
                .as_ref()
                .filter(|c| c.url == url)
                .map(|c| c.api_key.clone())
        })
        .context("Not logged in: use starkbot login --url URL, or STARKBOT_API_KEY")?;
    let mut api = Api::new(&url, key)?;
    let profile = api.verify(selected).await?;
    let value = match cli.command {
        Command::Login { .. } => unreachable!(),
        Command::Me => profile,
        Command::Project { command } => match command {
            ProjectCommand::List { after, limit } => {
                let mut path = format!("/api/v2/projects?limit={limit}");
                if let Some(after) = after {
                    path.push_str(&format!("&after={after}"));
                }
                api.global(reqwest::Method::GET, &path, None).await?
            }
            ProjectCommand::Select { project } => {
                let value = api
                    .global(
                        reqwest::Method::GET,
                        &format!("/api/v2/projects/{project}"),
                        None,
                    )
                    .await?;
                api.verify(Some(project)).await?;
                api.save_project(project, &profile)?;
                value
            }
        },
        Command::Chat { command } => match command {
            ChatCommand::Channels { after, limit } => {
                let mut path = format!("/channels?limit={limit}");
                if let Some(after) = after {
                    path.push_str(&format!("&after={after}"));
                }
                api.get(&path).await?
            }
            ChatCommand::Show { channel } => api.get(&format!("/channels/{channel}")).await?,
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
                api.get(&format!("/chat/search?{query}")).await?
            }
        },
        Command::Task { command } => match command {
            TaskCommand::Boards { after, limit } => {
                let mut path = format!("/boards?limit={limit}");
                if let Some(after) = after {
                    path.push_str(&format!("&after={after}"));
                }
                api.page(&path).await?
            }
            TaskCommand::Board {
                board,
                before,
                limit,
            } => {
                let mut path = format!("/boards/{board}?limit={limit}");
                if let Some(before) = before {
                    path.push_str(&format!("&before={before}"));
                }
                api.get(&path).await?
            }
            TaskCommand::Show { note } => api.get(&format!("/notes/{note}")).await?,
            TaskCommand::Create { board, title, body } => {
                api.command(
                    "note.create",
                    board,
                    json!({"title":title,"body":body.unwrap_or_default()}),
                )
                .await?
            }
            TaskCommand::Comment { note, message } => {
                let task = api.get(&format!("/notes/{note}")).await?;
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
                api.post("/sessions", serde_json::to_value(body)?).await?
            }
            SessionCommand::List { limit, after } => {
                let mut path = format!("/sessions?limit={limit}");
                if let Some(after) = after {
                    path.push_str(&format!("&after={after}"));
                }
                api.page(&path).await?
            }
            SessionCommand::Show { session } => api.get(&format!("/sessions/{session}")).await?,
            SessionCommand::Runs { session } => {
                api.all(&format!("/sessions/{session}/runs")).await?
            }
            SessionCommand::Messages { session } => {
                api.all(&format!("/sessions/{session}/messages")).await?
            }
            SessionCommand::Rename { session, title } => {
                api.response(
                    reqwest::Method::PATCH,
                    &api.project_path(&format!("/sessions/{session}"))?,
                    Some(json!({"title":title})),
                )
                .await?
                .0
            }
            SessionCommand::Configure {
                session,
                provider,
                model,
            } => {
                api.response(
                    reqwest::Method::PATCH,
                    &api.project_path(&format!("/sessions/{session}"))?,
                    Some(json!({"provider":provider,"model":model})),
                )
                .await?
                .0
            }
            SessionCommand::Archive { session, restore } => {
                api.response(
                    reqwest::Method::PATCH,
                    &api.project_path(&format!("/sessions/{session}"))?,
                    Some(json!({"archived":!restore})),
                )
                .await?
                .0
            }
            SessionCommand::Queue { session, message } => {
                api.post(
                    &format!("/sessions/{session}/inputs"),
                    json!({"message":message}),
                )
                .await?
            }
            SessionCommand::Inputs { session } => {
                api.get(&format!("/sessions/{session}/inputs")).await?
            }
            SessionCommand::RemoveInput { session, input } => {
                api.response(
                    reqwest::Method::DELETE,
                    &api.project_path(&format!("/sessions/{session}/inputs/{input}"))?,
                    None,
                )
                .await?
                .0
            }
            SessionCommand::ReleaseWorkspace { session } => {
                api.post(&format!("/sessions/{session}/release-workspace"), json!({}))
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
                    &format!("/sessions/{session}/messages"),
                    json!({"message": message,"command_id":Uuid::new_v4()}),
                )
                .await?;
            if watch {
                let accepted: Accepted = serde_json::from_value(value)?;
                eprintln!("Run {}", accepted.run_id);
                return api.watch(accepted.run_id, 0, false).await;
            }
            value
        }
        Command::Watch { run, after, json } => return api.watch(run, after, json).await,
        Command::Status { run } => api.get(&format!("/runs/{run}")).await?,
        Command::Steer { run, message } => {
            api.post(
                &format!("/runs/{run}/steer"),
                json!({"message": message,"command_id":Uuid::new_v4()}),
            )
            .await?
        }
        Command::Cancel { run } => api.post(&format!("/runs/{run}/cancel"), json!({})).await?,
        Command::Reconcile { run } => {
            api.post(&format!("/runs/{run}/reconcile"), json!({}))
                .await?
        }
        Command::Approvals { run } => api.get(&format!("/runs/{run}/approvals")).await?,
        Command::Approve { approval, reject } => {
            api.post(
                &format!("/approvals/{approval}/resolve"),
                json!({"approved": !reject}),
            )
            .await?
        }
        Command::Diff { session } => api.get(&format!("/sessions/{session}/diff")).await?,
        Command::Trace { run, after } => {
            api.get(&format!("/runs/{run}/trace?after={after}&limit=1000"))
                .await?
        }
    };
    print_json(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_session(arguments: &[&str]) -> (Option<Uuid>, CreateSession) {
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
        (cli.project_id, args.into_request())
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
    fn project_selection_is_global_and_profile_has_no_parent_tenant() {
        let project = "11111111-1111-4111-8111-111111111111";
        let (selected, _) = new_session(&["--project-id", project]);
        assert_eq!(selected, Some(Uuid::parse_str(project).unwrap()));
        let profile: Config = serde_json::from_value(json!({
            "url":"https://agent.example", "api_key":"test-only", "profile":{}, "project_id":project,
        })).unwrap();
        assert_eq!(profile.project_id, Uuid::parse_str(project).unwrap());
    }

    #[test]
    fn project_profile_binding_rejects_foreign_authority_and_removed_roles() {
        let project = Uuid::new_v4();
        let foreign = Uuid::new_v4();
        let mut api = Api::new("https://agent.example", "test-only".into()).unwrap();
        let profile = json!({"user":{"id":Uuid::new_v4()},"projects":[{"id":project,"name":"Test","role":"viewer"}],"csrf_token":null});
        api.bind_profile(&profile, None).unwrap();
        assert_eq!(api.project_id, Some(project));
        assert_eq!(
            api.project_path("/sessions").unwrap(),
            format!("/api/v2/projects/{project}/sessions")
        );
        assert!(api.bind_profile(&profile, Some(foreign)).is_err());
        let invalid = json!({"projects":[{"id":project,"role":"owner"}]});
        assert!(api.bind_profile(&invalid, Some(project)).is_err());
        assert!(api.bind_profile(&json!({"projects":null}), None).is_err());
    }

    #[test]
    fn project_creation_and_parent_scope_are_not_key_commands() {
        assert!(Cli::try_parse_from(["starkbot", "project", "create", "Tenant"]).is_err());
        assert!(
            Cli::try_parse_from([
                "starkbot",
                "--org",
                "11111111-1111-4111-8111-111111111111",
                "me"
            ])
            .is_err()
        );
        assert!(Cli::try_parse_from(["starkbot", "org"]).is_err());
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
}
