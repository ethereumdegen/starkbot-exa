mod bot_agent;
mod collaboration;
mod http;
mod jev_judge;
mod ledger;
mod reporter;
mod suite;
mod suite_config;
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use http::HttpApi;
use serde_json::{Value, json};
use starkbot_buildr::BuildrClient;
use std::{
    env, fs,
    path::PathBuf,
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Parser)]
#[command(
    about = "Real opt-in Spice evaluation and read-only deployment diagnostics. No automatic provisioning or mock judge."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Read-only health/schema/identity/plan checks; model keys are presence-only.
    Doctor,
    /// Real collaboration/dedup/conflict and issued-key revocation checks in an explicitly isolated test project.
    Collaboration {
        #[arg(long)]
        live: bool,
        #[arg(long)]
        output: PathBuf,
    },
    /// Explicit paid provision/clone/build acceptance; retains the owned workspace.
    Acceptance {
        #[arg(long)]
        live: bool,
        #[arg(long)]
        allow_paid: bool,
        #[arg(long)]
        output: PathBuf,
        #[arg(long,default_value_t=7200,value_parser=clap::value_parser!(u64).range(30..=90000))]
        timeout: u64,
        /// Remote execution deadline; defaults to the authenticated Buildr plan maximum.
        #[arg(long, env="STARKBOT_EVAL_BUILD_TIMEOUT_SECS", value_parser=clap::value_parser!(u64).range(1..=86400))]
        build_timeout_secs: Option<u64>,
    },
    /// Validate a JSON eval suite offline and print its maximum live cost.
    Check { config: PathBuf },
    /// Run a JSON eval suite against a bot's Agent Chat; Jev grades typed questions.
    Suite {
        config: PathBuf,
        /// Authorizes real billed model turns (and Jev requests when the suite has questions).
        #[arg(long)]
        live: bool,
        /// New private result directory. Parent directory must already exist.
        #[arg(long)]
        output: PathBuf,
        /// report.json from an earlier run; regressions fail this run.
        #[arg(long)]
        baseline: Option<PathBuf>,
        /// Run only these case ids (repeatable).
        #[arg(long = "case")]
        cases: Vec<String>,
        /// Keep results local: do not upload progress and results to the bot's Evals page.
        #[arg(long)]
        no_upload: bool,
    },
}
fn present(name: &str) -> bool {
    env::var(name).is_ok_and(|value| !value.trim().is_empty())
}
fn required(name: &str) -> Result<String> {
    env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .with_context(|| {
            format!(
                "missing {name}; configure explicitly (no live calls were authorized by defaults)"
            )
        })
}
fn isolated_project(project: &str, isolation: &str) -> Result<Uuid> {
    let id = Uuid::parse_str(project).context("STARKBOT_PROJECT_ID must be a UUID")?;
    if isolation != project {
        bail!(
            "STARKBOT_EVAL_ISOLATED_PROJECT must exactly match STARKBOT_PROJECT_ID; fixtures are real and retained, never use a production project"
        );
    }
    Ok(id)
}
fn base() -> String {
    env::var("BUILDR_BASE_URL").unwrap_or_else(|_| "https://buildr.space".into())
}
fn repo() -> Result<String> {
    let repo = required("STARKBOT_EVAL_REPO")?;
    if repo.split('/').count() != 2
        || !repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
    {
        bail!("STARKBOT_EVAL_REPO must identify the authorized owner/repository test checkout");
    }
    Ok(repo)
}
fn private_directory(path: &PathBuf) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).context("output must be a NEW directory with an existing parent; reports contain private source/tool traces")?;
    Ok(())
}
fn write_json(path: PathBuf, value: &Value) -> Result<()> {
    fs::write(path, serde_json::to_vec_pretty(value)?)?;
    Ok(())
}
async fn public_probe(http: &reqwest::Client, url: String) -> Value {
    match http.get(url).send().await {
        Ok(response) => {
            json!({"ok":response.status().is_success(),"http_status":response.status().as_u16()})
        }
        Err(_) => {
            json!({"ok":false,"error":"network/TLS failure; check service URL and connectivity"})
        }
    }
}
async fn doctor() -> Result<()> {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let buildr_base = base().trim_end_matches('/').to_owned();
    let health = public_probe(&http, format!("{buildr_base}/health")).await;
    let schema = match http
        .get(format!("{buildr_base}/api/v1/openapi.json"))
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => match response.json::<Value>().await {
            Ok(value) => {
                json!({"ok":value["openapi"].is_string() && value["paths"]["/api/v1/whoami"].is_object() && value["paths"]["/api/v1/billing/plan"].is_object(),"openapi":value["openapi"],"required_endpoints":["/api/v1/whoami","/api/v1/billing/plan"]})
            }
            Err(_) => json!({"ok":false,"error":"invalid OpenAPI JSON"}),
        },
        Ok(response) => json!({"ok":false,"http_status":response.status().as_u16()}),
        Err(_) => json!({"ok":false,"error":"schema endpoint unreachable"}),
    };
    let mut identity =
        json!({"ok":false,"error":"missing BUILDR_API_KEY; create a Buildr PAT with read scope"});
    let mut plan = json!({"ok":false,"error":"missing BUILDR_API_KEY; authenticated entitlement check unavailable"});
    if present("BUILDR_API_KEY") {
        let client = BuildrClient::new(&buildr_base, &required("BUILDR_API_KEY")?)?;
        identity = match client.whoami().await {
            Ok(value) => {
                json!({"ok":true,"scopes":value["scopes"],"github_connected":value["github_connected"]})
            }
            Err(_) => {
                json!({"ok":false,"error":"whoami failed; check PAT validity, service URL and read scope"})
            }
        };
        plan = match client.execution_limits().await {
            Ok(value) => json!({"ok":true,"plan":value}),
            Err(_) => {
                json!({"ok":false,"error":"authenticated execution limits unavailable; check PAT and deploy the upgraded Buildr API"})
            }
        };
    }
    let mut missing = vec![];
    for key in [
        "BUILDR_API_KEY",
        "STARKBOT_URL",
        "STARKBOT_API_KEY",
        "STARKBOT_PROJECT_ID",
        "STARKBOT_EVAL_ISOLATED_PROJECT",
        "STARKBOT_EVAL_REPO",
    ] {
        if !present(key) {
            missing.push(key);
        }
    }
    let backend = if present("STARKBOT_URL") {
        public_probe(
            &http,
            format!(
                "{}/health/ready",
                required("STARKBOT_URL")?.trim_end_matches('/')
            ),
        )
        .await
    } else {
        json!({"ok":false,"error":"missing STARKBOT_URL; set the running backend HTTPS URL"})
    };
    let project = if present("STARKBOT_URL")
        && present("STARKBOT_API_KEY")
        && present("STARKBOT_PROJECT_ID")
    {
        match Uuid::parse_str(&required("STARKBOT_PROJECT_ID")?) {
            Ok(project_id) => match HttpApi::new(
                required("STARKBOT_URL")?,
                required("STARKBOT_API_KEY")?,
                project_id,
            )
            .await
            {
                Ok(api) => match api.request::<Value>("GET", "/integrations", None).await {
                    Ok(metadata) => {
                        json!({"ok":true,"project_id":project_id,"integration_count":metadata.as_array().map(Vec::len),"model_calls":0})
                    }
                    Err(_) => {
                        json!({"ok":false,"error":"Could not read project integration metadata; verify membership and scope"})
                    }
                },
                Err(_) => {
                    json!({"ok":false,"error":"Credential is not authorized to control selected project"})
                }
            },
            Err(_) => json!({"ok":false,"error":"STARKBOT_PROJECT_ID must be a UUID"}),
        }
    } else {
        json!({"ok":false,"error":"Missing project URL, key or identifier"})
    };
    let value = json!({"read_only":true,"paid_model_calls":0,"provisioned_workspaces":0,"buildr":{"health":health,"schema":schema,"whoami":identity,"plan":plan},"backend":backend,"project":project,"credentials_present":{"BUILDR_API_KEY":present("BUILDR_API_KEY"),"STARKBOT_API_KEY":present("STARKBOT_API_KEY")},"model_credentials_check":"Project integration metadata only; secrets remain server-side. No model request and no claim of provider availability.","missing_configuration":missing,"next":"Run remote-coding evals as JSON suites against a bot's Agent Chat: check <suite.json>, then suite <suite.json> --live. Device/session identity is never mocked."});
    println!("{}", serde_json::to_string_pretty(&value)?);
    if !missing.is_empty()
        || value["buildr"]["health"]["ok"] != true
        || value["buildr"]["schema"]["ok"] != true
        || value["buildr"]["whoami"]["ok"] != true
        || value["buildr"]["plan"]["ok"] != true
        || value["backend"]["ok"] != true
        || value["project"]["ok"] != true
    {
        bail!(
            "doctor found missing configuration or failed read-only checks; no credentials printed and no model/provision calls made"
        );
    }
    Ok(())
}
async fn acceptance(
    live: bool,
    allow_paid: bool,
    output: PathBuf,
    timeout: u64,
    build_timeout_secs: Option<u64>,
) -> Result<()> {
    if !live || !allow_paid {
        bail!(
            "acceptance requires BOTH --live and --allow-paid; it provisions real billed compute and clones/builds only STARKBOT_EVAL_REPO"
        );
    }
    let repo = repo()?;
    let command = required("STARKBOT_EVAL_BUILD_COMMAND")?;
    let client = BuildrClient::new(&base(), &required("BUILDR_API_KEY")?)?;
    client.whoami().await?;
    let limits = client.execution_limits().await?;
    let plan_timeout = limits["entitlement"]["build_timeout_secs"]
        .as_u64()
        .context("Buildr omitted authenticated build limit")?;
    let selected_timeout = build_timeout_secs.unwrap_or(plan_timeout);
    if selected_timeout == 0 || selected_timeout > plan_timeout {
        bail!("build_timeout_secs must fit the authenticated Buildr plan limit");
    }
    if timeout <= selected_timeout + 60 {
        bail!(
            "observation timeout must exceed the selected remote deadline by at least 60 seconds"
        );
    }
    private_directory(&output)?;
    write_json(
        output.join("acceptance.json"),
        &json!({"verified_live":false,"state":"authorized; not completed","repo":repo}),
    )?;
    let started = Instant::now();
    let name = format!("starkbot-accept-{}", Uuid::new_v4().simple());
    let workspace = client
        .request(
            "POST",
            "/api/v1/workspaces",
            Some(&json!({"name":name,"repo_full_name":repo})),
        )
        .await?;
    let id = workspace["id"]
        .as_str()
        .context("create workspace response missing ID; do not retry automatically")?
        .to_owned();
    write_json(
        output.join("owned-workspace.json"),
        &json!({"workspace_id":id,"repo":repo,"created_response":workspace,"cleanup":"Retained; no automatic deletion. Owner must explicitly review billing and remove/hibernate if desired."}),
    )?;
    loop {
        let ws = client
            .request("GET", &format!("/api/v1/workspaces/{id}"), None)
            .await?;
        if ws["status"] == "ready" {
            break;
        }
        if matches!(ws["status"].as_str(), Some("failed" | "deleted"))
            || started.elapsed() > Duration::from_secs(timeout)
        {
            bail!("provision did not become ready; owned workspace recorded, no retries/deletion");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    let clone = client
        .request(
            "POST",
            &format!("/api/v1/workspaces/{id}/clone"),
            Some(&json!({"repo_full_name":repo,"replace":false})),
        )
        .await?;
    write_json(output.join("clone.json"), &clone)?;
    if clone
        .get("exit_code")
        .and_then(Value::as_i64)
        .is_some_and(|code| code != 0)
    {
        bail!("real clone failed; inspect retained workspace");
    }
    let mut build = client
        .request(
            "POST",
            &format!("/api/v1/workspaces/{id}/build"),
            Some(&json!({"repo":repo,"cmd":command,"wait_secs":0,"timeout_secs":selected_timeout})),
        )
        .await?;
    write_json(output.join("build.json"), &build)?;
    loop {
        if starkbot_buildr::confirmed_not_started(&build) {
            bail!(
                "Buildr confirmed the remote command never started; no process exit was observed"
            );
        }
        if let Some(code) = starkbot_buildr::observed_exit_code(&build) {
            if code != 0 {
                bail!("real remote build failed with exit code {code}");
            }
            break;
        }
        if build["tracking_state"] == "stopped"
            || matches!(build["status"].as_str(), Some("succeeded" | "failed"))
        {
            bail!(
                "Buildr has no verified remote exit for this job; inspect the retained IDs, do not relaunch"
            );
        }
        if started.elapsed() > Duration::from_secs(timeout) {
            bail!(
                "acceptance timed out; remote build may still be running; inspect retained build/workspace IDs, do not resubmit blindly"
            );
        }
        let run_id = build
            .get("id")
            .and_then(Value::as_str)
            .context(
                "Buildr build has no exit code or resumable run ID; outcome unknown, not verified",
            )?
            .to_owned();
        tokio::time::sleep(Duration::from_secs(2)).await;
        build = client
            .request(
                "GET",
                &format!("/api/v1/workspaces/{id}/runs/{run_id}"),
                None,
            )
            .await?;
        write_json(output.join("build.json"), &build)?;
    }
    write_json(
        output.join("acceptance.json"),
        &json!({"verified_live":true,"workspace_id":id,"repo":repo,"build":build,"elapsed_seconds":started.elapsed().as_secs(),"provisioned":true,"deleted":false}),
    )?;
    Ok(())
}
#[tokio::main]
async fn main() {
    let result = match Cli::parse().command {
        Command::Doctor => doctor().await,
        Command::Collaboration { live, output } => collaboration::run(live, output).await,
        Command::Acceptance {
            live,
            allow_paid,
            output,
            timeout,
            build_timeout_secs,
        } => acceptance(live, allow_paid, output, timeout, build_timeout_secs).await,
        Command::Check { config } => suite::check(&config),
        Command::Suite {
            config,
            live,
            output,
            baseline,
            cases,
            no_upload,
        } => {
            suite::run(suite::SuiteArgs {
                config,
                output,
                baseline,
                live,
                cases,
                upload: !no_upload,
            })
            .await
        }
    };
    if let Err(error) = result {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn output_never_reuses_existing_directory() {
        let path = std::env::temp_dir();
        assert!(private_directory(&path).is_err());
    }
    #[test]
    fn fixtures_require_exact_project_authorization() {
        let project = Uuid::new_v4().to_string();
        assert_eq!(
            isolated_project(&project, &project).unwrap().to_string(),
            project
        );
        assert!(isolated_project(&project, &Uuid::new_v4().to_string()).is_err());
        assert!(isolated_project(&project, "").is_err());
        assert!(isolated_project("not-a-uuid", "not-a-uuid").is_err());
        assert!(isolated_project(&project, &format!(" {project}")).is_err());
    }
    #[test]
    fn collaboration_command_is_explicit_and_live_is_never_default() {
        let cli = Cli::try_parse_from([
            "starkbot-evals",
            "collaboration",
            "--output",
            "/tmp/test-only",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Collaboration { live: false, .. }
        ));
        let cli = Cli::try_parse_from([
            "starkbot-evals",
            "collaboration",
            "--live",
            "--output",
            "/tmp/test-only",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Collaboration { live: true, .. }
        ));
    }
}
