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
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Read an API key from STARKBOT_API_KEY or piped stdin, never a command argument.
    Login,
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
    /// Release this terminal session's workspace binding; does not delete the remote workspace.
    ReleaseWorkspace {
        session: Uuid,
    },
}
#[derive(Args)]
struct NewSession {
    #[arg(long)]
    repo: String,
    #[arg(long)]
    provider: String,
    #[arg(long)]
    model: String,
    #[arg(long)]
    workspace_id: Option<Uuid>,
    #[arg(long)]
    branch: Option<String>,
    #[arg(long)]
    allow_provision: bool,
    #[arg(long)]
    allow_write: bool,
    /// Broad permission to run arbitrary remote shell commands, including mutations.
    #[arg(long)]
    allow_shell: bool,
    #[arg(long)]
    allow_publish: bool,
    #[arg(long)]
    allow_public_preview: bool,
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
        })
    }
    async fn response(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<(Value, Option<String>)> {
        let mut request = self
            .http
            .request(method, format!("{}/api/v1{}", self.url, path))
            .bearer_auth(&self.key)
            .timeout(Duration::from_secs(60));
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
        Ok(self.response(reqwest::Method::GET, path, None).await?.0)
    }
    async fn post(&self, path: &str, body: Value) -> Result<Value> {
        Ok(self
            .response(reqwest::Method::POST, path, Some(body))
            .await?
            .0)
    }
    async fn page(&self, path: &str) -> Result<Value> {
        let (value, cursor) = self.response(reqwest::Method::GET, path, None).await?;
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
                .response(reqwest::Method::GET, &page_path, None)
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
                    "{}/api/v1/runs/{id}/events?after={cursor}",
                    self.url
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
                            run.error.as_deref().unwrap_or("see trace")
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
                print!("{text}");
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
    let config = serde_json::from_slice(&fs::read(path)?).context("Invalid client config")?;
    Ok(Some(config))
}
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
fn print_json(value: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let environment_key = std::env::var("STARKBOT_API_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty());
    if matches!(&cli.command, Command::Login) {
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
        let url = validate_url(cli.url.as_deref().unwrap_or("http://127.0.0.1:8080"))?;
        Api::new(&url, key.clone())?
            .get("/sessions?limit=1")
            .await
            .context("Login authentication failed; config was not changed")?;
        save_config(&Config { url, api_key: key })?;
        eprintln!("Authenticated. Saved permission-restricted client config.");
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
    let key = environment_key
        .or_else(|| config.map(|c| c.api_key))
        .context("Not logged in: use starkbot login --url URL, or STARKBOT_API_KEY")?;
    let api = Api::new(&url, key)?;
    let value = match cli.command {
        Command::Login => unreachable!(),
        Command::Session { command } => match command {
            SessionCommand::New(args) => {
                let body = CreateSession {
                    repo: args.repo,
                    provider: args.provider,
                    model: args.model,
                    workspace_id: args.workspace_id,
                    branch: args.branch,
                    policy: Policy {
                        allow_provision: args.allow_provision,
                        allow_write: args.allow_write,
                        allow_shell: args.allow_shell,
                        allow_publish: args.allow_publish,
                        allow_public_preview: args.allow_public_preview,
                    },
                };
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
                    json!({"message": message}),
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
            api.post(&format!("/runs/{run}/steer"), json!({"message": message}))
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
