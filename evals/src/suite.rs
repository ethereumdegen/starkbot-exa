//! `starkbot-evals check|suite`: JSON-configured Spice suites against a bot's
//! Agent Chat, graded by deterministic assertions and Jev questions.
use crate::{
    adapter::HttpApi,
    bot_agent::BotAgent,
    jev_judge::{self, JevJudge},
    ledger::Ledger,
    suite_config::{Reference, ResolvedCase, SuiteConfig},
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use spice_framework::{Runner, RunnerConfig, SuiteReport, TestCase, suite, test};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use uuid::Uuid;

/// Spice's outer timeout leaves room for cancellation, trace download and archiving.
const OUTER_TIMEOUT_MARGIN: Duration = Duration::from_secs(120);

pub fn check(path: &Path) -> Result<()> {
    let config = SuiteConfig::load(path)?;
    let cases = config.resolve();
    let attempts: usize = cases.iter().map(|case| case.consensus.runs).sum();
    let messages: usize = cases
        .iter()
        .map(|case| case.consensus.runs * (1 + case.follow_ups.len()))
        .sum();
    let judged: usize = cases
        .iter()
        .filter(|case| !case.questions.is_empty())
        .map(|case| case.consensus.runs)
        .sum();
    println!("{}: valid", path.display());
    println!(
        "  {} cases, at most {attempts} attempts / {messages} agent turns / {judged} Jev requests",
        cases.len()
    );
    for case in &cases {
        println!(
            "  - {} (consensus {}/{}, {} follow-ups, {} Jev questions, approvals {:?})",
            case.id,
            case.consensus.required,
            case.consensus.runs,
            case.follow_ups.len(),
            case.questions.len(),
            case.approvals
        );
    }
    Ok(())
}

pub struct SuiteArgs {
    pub config: PathBuf,
    pub output: PathBuf,
    pub baseline: Option<PathBuf>,
    pub live: bool,
    pub cases: Vec<String>,
}

fn select(config: &SuiteConfig, wanted: &[String]) -> Result<Vec<ResolvedCase>> {
    let cases = config.resolve();
    if wanted.is_empty() {
        return Ok(cases);
    }
    for id in wanted {
        if !cases.iter().any(|case| &case.id == id) {
            bail!("--case {id:?} is not defined in the suite");
        }
    }
    Ok(cases
        .into_iter()
        .filter(|case| wanted.contains(&case.id))
        .collect())
}

fn spice_case(case: &ResolvedCase) -> TestCase {
    let expect = &case.expect;
    let tags: Vec<&str> = case.tags.iter().map(String::as_str).collect();
    let mut builder = test(&case.id, &case.prompt)
        .tags(&tags)
        .config_json(json!({"case": case.id}))
        .consensus(case.consensus.runs, case.consensus.required)
        .timeout(Duration::from_secs(case.timeout_seconds) + OUTER_TIMEOUT_MARGIN);
    if expect.no_error {
        builder = builder.expect_no_error();
    }
    for text in &expect.text_contains {
        builder = builder.expect_text_contains(text);
    }
    for text in &expect.text_not_contains {
        builder = builder.expect_text_not_contains(text);
    }
    if !expect.tools.is_empty() {
        let tools: Vec<&str> = expect.tools.iter().map(String::as_str).collect();
        builder = builder.expect_tools(&tools);
    }
    if !expect.forbid_tools.is_empty() {
        let tools: Vec<&str> = expect.forbid_tools.iter().map(String::as_str).collect();
        builder = builder.forbid_tools(&tools);
    }
    if expect.no_tools {
        builder = builder.expect_no_tools();
    }
    if let Some(max) = expect.max_turns {
        builder = builder.expect_turns(1..=max);
    }
    if !case.questions.is_empty() {
        // The Jev judge's score is the fraction of questions passed, so 1.0
        // means every question met its JSON rule.
        builder = builder.expect_judge_threshold(&case.id, 1.0);
    }
    builder.build()
}

async fn agent_project(url: &str, key: &str, bot: Uuid) -> Result<Uuid> {
    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .get(format!("{}/api/v2/bots/{bot}", url.trim_end_matches('/')))
        .bearer_auth(key)
        .send()
        .await
        .context("reach target.url")?;
    match response.status().as_u16() {
        200 => {}
        401 => bail!("target rejected the API key (expired, revoked or malformed)"),
        404 => bail!(
            "bot {bot} is not visible to this key; create the key on that bot's API keys page"
        ),
        status => bail!("GET /api/v2/bots/{bot}: HTTP {status}"),
    }
    let bot: Value = response.json().await?;
    bot["agent_project"]["id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .context("bot response lacks agent_project.id")
}

fn private_directory(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .context("--output must be a NEW directory with an existing parent")?;
    Ok(())
}

fn write_json(path: PathBuf, value: &Value) -> Result<()> {
    fs::write(path, serde_json::to_vec_pretty(value)?)?;
    Ok(())
}

const REFERENCE_TIMEOUT: Duration = Duration::from_secs(60);
const REFERENCE_LIMIT: usize = 20_000;

/// Resolve a case's ground truth: static text plus the trimmed stdout of its
/// command (argv, no shell). Any failure aborts before the agent is charged.
pub async fn gather_reference(reference: &Reference) -> Result<String> {
    let mut parts = vec![];
    if let Some(text) = &reference.text {
        parts.push(text.trim().to_owned());
    }
    if let Some((program, args)) = reference.command.split_first() {
        let output = tokio::time::timeout(
            REFERENCE_TIMEOUT,
            tokio::process::Command::new(program)
                .args(args)
                .kill_on_drop(true)
                .output(),
        )
        .await
        .with_context(|| format!("reference command {program} timed out"))?
        .with_context(|| format!("run reference command {program}"))?;
        if !output.status.success() {
            bail!(
                "reference command {:?} failed ({}): {}",
                reference.command,
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        if stdout.trim().is_empty() {
            bail!("reference command {:?} printed nothing", reference.command);
        }
        parts.push(stdout.trim().chars().take(REFERENCE_LIMIT).collect());
    }
    Ok(parts.join("\n\n"))
}

pub async fn run(args: SuiteArgs) -> Result<()> {
    if !args.live {
        bail!(
            "suite requires --live: it sends real, billed model turns to the target bot and, when questions exist, Jev requests"
        );
    }
    let config = SuiteConfig::load(&args.config)?;
    let mut cases = select(&config, &args.cases)?;
    for case in &mut cases {
        if let Some(reference) = &case.reference {
            case.reference_facts = Some(
                gather_reference(reference)
                    .await
                    .with_context(|| format!("case {}: reference", case.id))?,
            );
        }
    }
    let key = std::env::var(&config.target.api_key_env)
        .ok()
        .filter(|key| !key.trim().is_empty())
        .with_context(|| {
            format!(
                "{} must hold a starkbot-exa API key for the bot",
                config.target.api_key_env
            )
        })?;
    let judged = cases.iter().any(|case| !case.questions.is_empty());
    let jev_key = judged
        .then(|| jev_judge::api_key(&config.jev))
        .transpose()?;
    let previous = args
        .baseline
        .as_ref()
        .map(|path| SuiteReport::load_from_file(path))
        .transpose()
        .context("--baseline must be a readable report.json from an earlier run")?;
    let project_id = agent_project(&config.target.url, &key, config.target.bot_id).await?;
    let api = HttpApi::new(config.target.url.clone(), key, project_id).await?;

    private_directory(&args.output)?;
    fs::create_dir(args.output.join("traces"))?;
    write_json(
        args.output.join("config.json"),
        &json!({"suite": config.name, "source": args.config, "target": {"url": config.target.url, "bot_id": config.target.bot_id, "agent_project_id": project_id}, "jev": {"model": config.jev.model, "endpoint": config.jev.endpoint}, "cases": cases}),
    )?;

    let ledger = Arc::new(Ledger::default());
    let agent = Arc::new(BotAgent {
        api,
        bot_id: config.target.bot_id,
        suite: config.name.clone(),
        cases: cases
            .iter()
            .map(|case| (case.id.clone(), case.clone()))
            .collect::<HashMap<_, _>>(),
        ledger: ledger.clone(),
    });
    let mut runner = Runner::new(RunnerConfig {
        concurrency: config.defaults.concurrency,
        default_timeout: Duration::from_secs(config.defaults.timeout_seconds)
            + OUTER_TIMEOUT_MARGIN,
        trace_dir: Some(args.output.join("traces")),
        report_path: None,
        ..Default::default()
    });
    if let Some(jev_key) = jev_key {
        runner = runner.with_judge(Arc::new(JevJudge::new(
            &config.jev,
            &jev_key,
            &cases,
            ledger.clone(),
        )?));
    }
    let report = runner
        .run(
            suite(&config.name, cases.iter().map(spice_case).collect()),
            agent,
        )
        .await;
    report.save_to_file(&args.output.join("report.json"))?;

    let diff = previous.map(|previous| report.diff_against(&previous));
    // A --case subset legitimately omits baseline cases; only a full run treats
    // a missing case as a regression.
    let regressions = diff.as_ref().is_some_and(|diff| {
        diff.has_regressions() || (args.cases.is_empty() && !diff.removed.is_empty())
    });
    let results = results(&config, &cases, project_id, &report, &ledger, diff.as_ref());
    write_json(args.output.join("results.json"), &results)?;
    println!("results: {}", args.output.join("results.json").display());
    if report.failed > 0 || regressions {
        bail!(
            "{} of {} cases failed{}; see {}",
            report.failed,
            report.total,
            if regressions {
                " (baseline regression)"
            } else {
                ""
            },
            args.output.join("results.json").display()
        );
    }
    Ok(())
}

/// One document an outer improvement loop can read without joining files:
/// per-case verdicts, every attempt with session link, transcript summary and
/// structured Jev answers.
fn results(
    config: &SuiteConfig,
    cases: &[ResolvedCase],
    project_id: Uuid,
    report: &SuiteReport,
    ledger: &Ledger,
    diff: Option<&spice_framework::SuiteDiff>,
) -> Value {
    let mut judge_input = 0;
    let mut judge_output = 0;
    let case_results: Vec<Value> = report
        .tests
        .iter()
        .map(|test| {
            let attempts = ledger.take(&test.test_id);
            let reference = cases
                .iter()
                .find(|case| case.id == test.test_id)
                .and_then(|case| case.reference_facts.as_deref());
            for judgment in attempts.iter().filter_map(|a| a.judgment.as_ref()) {
                judge_input += judgment.input_tokens;
                judge_output += judgment.output_tokens;
            }
            json!({
                "id": test.test_id,
                "passed": test.passed,
                "score": test.score,
                "consensus": test.consensus,
                "error": test.error,
                "failed_assertions": test.assertion_results.iter().filter(|a| !a.passed).map(|a| json!({"description": a.description, "message": a.message})).collect::<Vec<_>>(),
                "reference": reference,
                "attempts": attempts,
            })
        })
        .collect();
    json!({
        "suite": config.name,
        "timestamp": report.timestamp,
        "target": {"url": config.target.url, "bot_id": config.target.bot_id, "agent_project_id": project_id},
        "totals": {"cases": report.total, "passed": report.passed, "failed": report.failed, "pass_rate": report.pass_rate, "score": report.score},
        "agent_usage": report.metrics.total_usage,
        "jev_usage": {"input_tokens": judge_input, "output_tokens": judge_output},
        "baseline": diff.map(|diff| json!({"regressions": diff.regressions, "newly_passing": diff.newly_passing, "added": diff.added, "removed": diff.removed, "score_delta": diff.score_delta, "pass_rate_delta": diff.pass_rate_delta})),
        "cases": case_results,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(text: Option<&str>, command: &[&str]) -> Reference {
        Reference {
            text: text.map(Into::into),
            command: command.iter().map(|part| (*part).to_owned()).collect(),
        }
    }

    #[tokio::test]
    async fn reference_combines_text_with_command_output_without_a_shell() {
        let facts = gather_reference(&reference(
            Some("Repository: owner/app"),
            &["printf", "%s", "sha=abc123; $(not expanded)"],
        ))
        .await
        .unwrap();
        assert_eq!(
            facts,
            "Repository: owner/app\n\nsha=abc123; $(not expanded)"
        );
    }

    #[tokio::test]
    async fn failing_or_silent_reference_commands_abort_the_run() {
        let failed = gather_reference(&reference(None, &["sh", "-c", "echo boom >&2; exit 3"]))
            .await
            .unwrap_err();
        assert!(format!("{failed:#}").contains("boom"));
        assert!(gather_reference(&reference(None, &["true"])).await.is_err());
    }
}
