//! `starkbot-evals check|suite`: JSON-configured Spice suites against a bot's
//! Agent Chat, graded by deterministic assertions and Jev questions.
use crate::{
    bot_agent::BotAgent,
    http::{HttpApi, LiveRuns},
    jev_judge::{self, JevJudge},
    ledger::{AttemptRecord, Ledger},
    reporter::{Reporter, Signals},
    suite_config::{Reference, ResolvedCase, Setup, SuiteConfig},
    target::{self, BOT_ENV, URL_ENV},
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
    match (&config.target.url, &config.target.bot) {
        (None, None) => println!(
            "  target: none in the file; suite --live takes --url/--bot or {URL_ENV}/{BOT_ENV}"
        ),
        (url, bot) => println!(
            "  target in the file: url {}, bot {} (--url/--bot and {URL_ENV}/{BOT_ENV} take precedence)",
            url.as_deref().unwrap_or("(unset)"),
            bot.as_deref().unwrap_or("(unset)")
        ),
    }
    for (name, set) in &config.env {
        let state = if *set {
            "set"
        } else {
            "UNSET (suite --live needs it)"
        };
        println!("  env {name}: {state}");
    }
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
    /// Upload progress and results to the target bot's evals API (bot Evals page).
    pub upload: bool,
    /// `--url`/`--bot`; they beat the environment and the suite's `target`.
    pub target: target::Overrides,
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

pub(crate) fn spice_case(case: &ResolvedCase) -> TestCase {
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
/// Upper bound for a case's setup command; the case timeout may cut it shorter.
pub const SETUP_TIMEOUT: Duration = Duration::from_secs(300);
const STDERR_TAIL: usize = 2_000;

/// Run a suite-defined command (argv, no shell) and return its stdout. A timeout,
/// spawn failure or non-zero exit is an error naming the command and quoting the
/// tail of its stderr.
async fn run_command(kind: &str, argv: &[String], timeout: Duration) -> Result<String> {
    let (program, args) = argv
        .split_first()
        .with_context(|| format!("{kind} command is empty"))?;
    let output = tokio::time::timeout(
        timeout,
        tokio::process::Command::new(program)
            .args(args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| anyhow::anyhow!("{kind} command {argv:?} timed out after {timeout:?}"))?
    .with_context(|| format!("run {kind} command {program}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        let skip = stderr.chars().count().saturating_sub(STDERR_TAIL);
        bail!(
            "{kind} command {argv:?} failed ({}): {}",
            output.status,
            stderr.chars().skip(skip).collect::<String>()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Resolve a case's ground truth: static text plus the trimmed stdout of its
/// command (argv, no shell). Any failure aborts before the agent is charged
/// (or, for `after_attempt` references, fails that attempt's grading).
pub async fn gather_reference(reference: &Reference) -> Result<String> {
    let mut parts = vec![];
    if let Some(text) = &reference.text {
        parts.push(text.trim().to_owned());
    }
    if !reference.command.is_empty() {
        let stdout = run_command("reference", &reference.command, REFERENCE_TIMEOUT).await?;
        if stdout.trim().is_empty() {
            bail!("reference command {:?} printed nothing", reference.command);
        }
        parts.push(stdout.trim().chars().take(REFERENCE_LIMIT).collect());
    }
    Ok(parts.join("\n\n"))
}

/// Run a case's setup command before an attempt; its trimmed stdout becomes
/// `facts.setup` and the source of `{{setup.KEY}}` values.
pub async fn run_setup(setup: &Setup, timeout: Duration) -> Result<String> {
    let stdout = run_command("setup", &setup.command, timeout).await?;
    Ok(stdout.trim().chars().take(REFERENCE_LIMIT).collect())
}

pub async fn run(args: SuiteArgs) -> Result<()> {
    if !args.live {
        bail!(
            "suite requires --live: it sends real, billed model turns to the target bot and, when questions exist, Jev requests"
        );
    }
    let config = SuiteConfig::load(&args.config)?;
    config.require_env()?;
    let selected = target::select(&args.target, &config.target, |name| {
        std::env::var(name).ok()
    })?;
    let mut cases = select(&config, &args.cases)?;
    for case in &mut cases {
        if let Some(reference) = case.reference.as_ref().filter(|r| !r.after_attempt) {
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
    let api = HttpApi::new(selected.url.value.clone(), key)
        .await
        .with_context(|| {
            format!(
                "connect to {} (from {})",
                selected.url.value, selected.url.source
            )
        })?;
    let resolved = selected.resolve(&api).await?;
    println!("target: {}", resolved.describe());
    let bot = resolved.bot.id;
    let target = resolved.json();
    private_directory(&args.output)?;
    fs::create_dir(args.output.join("traces"))?;
    write_json(
        args.output.join("config.json"),
        &json!({"suite": config.name, "source": args.config, "target": target, "jev": {"model": config.jev.model, "endpoint": config.jev.endpoint}, "cases": cases}),
    )?;

    let ledger = Arc::new(Ledger::default());
    let progress = {
        let (suite, target, cases, ledger) =
            (config.name.clone(), target.clone(), cases.clone(), ledger.clone());
        move || progress(&suite, &target, &cases, &ledger)
    };
    let reporter = if args.upload {
        Reporter::start(api.clone(), bot, &config.name, &progress())
            .await
            .map(Arc::new)
    } else {
        None
    };
    if let Some(reporter) = &reporter {
        println!(
            "live results: {}/bots/{bot}/evals/{}",
            resolved.origin(),
            reporter.id()
        );
    }
    let live = Arc::new(LiveRuns::new(api.clone(), bot));
    let agent = Arc::new(BotAgent {
        api,
        bot_id: bot,
        suite: config.name.clone(),
        cases: cases
            .iter()
            .map(|case| (case.id.clone(), case.clone()))
            .collect::<HashMap<_, _>>(),
        ledger: ledger.clone(),
        live: live.clone(),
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
    let mut verdict = None;
    let work = async {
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
        let results = results(&config, &cases, &target, &report, &ledger, diff.as_ref());
        write_json(args.output.join("results.json"), &results)?;
        println!("results: {}", args.output.join("results.json").display());
        if report.failed > 0 || regressions {
            verdict = Some(format!(
                "{} of {} cases failed{}; see {}",
                report.failed,
                report.total,
                if regressions {
                    " (baseline regression)"
                } else {
                    ""
                },
                args.output.join("results.json").display()
            ));
        }
        Ok((results, report.failed > 0 || regressions))
    };
    // From here on SIGINT/SIGTERM end the run as `error` with partial results, after
    // cancelling the bot runs the eval has live (spice's case tasks outlive `work`).
    let signals = Signals::install()?;
    let interrupted = live.stop_after(signals.first());
    Reporter::track(reporter, ledger.clone(), progress, work, interrupted).await?;
    if let Some(verdict) = verdict {
        bail!(verdict);
    }
    Ok(())
}

fn case_entry(case: &ResolvedCase, attempts: &[AttemptRecord]) -> Value {
    json!({
        "id": case.id,
        "prompt": case.prompt,
        "reference": case.reference_facts,
        "consensus": {"runs": case.consensus.runs, "required": case.consensus.required},
        "attempts": attempts,
    })
}

fn jev_usage(attempts: &[AttemptRecord], input: &mut u64, output: &mut u64) {
    for judgment in attempts.iter().filter_map(|a| a.judgment.as_ref()) {
        *input += judgment.input_tokens;
        *output += judgment.output_tokens;
    }
}

/// The results document while cases still run: every attempt recorded so far,
/// no verdicts yet (`passed`/`score` stay null until Spice decides).
fn progress(suite: &str, target: &Value, cases: &[ResolvedCase], ledger: &Ledger) -> Value {
    let (mut judge_input, mut judge_output) = (0, 0);
    let (mut agent_input, mut agent_output) = (0, 0);
    let mut recorded = 0;
    let case_results: Vec<Value> = cases
        .iter()
        .map(|case| {
            let attempts = ledger.snapshot(&case.id);
            recorded += attempts.len();
            jev_usage(&attempts, &mut judge_input, &mut judge_output);
            for usage in attempts.iter().filter_map(|a| a.usage.as_ref()) {
                agent_input += usage.input_tokens.unwrap_or(0);
                agent_output += usage.output_tokens.unwrap_or(0);
            }
            let mut entry = case_entry(case, &attempts);
            entry["passed"] = Value::Null;
            entry["score"] = Value::Null;
            entry["error"] = Value::Null;
            entry["failed_assertions"] = json!([]);
            entry
        })
        .collect();
    json!({
        "suite": suite,
        "target": target,
        "totals": {"cases": cases.len(), "passed": 0, "failed": 0, "pass_rate": null, "score": null, "attempts": recorded, "planned_attempts": cases.iter().map(|case| case.consensus.runs).sum::<usize>()},
        "agent_usage": {"input_tokens": agent_input, "output_tokens": agent_output, "total_tokens": agent_input + agent_output},
        "jev_usage": {"input_tokens": judge_input, "output_tokens": judge_output},
        "baseline": null,
        "cases": case_results,
    })
}

/// One document an outer improvement loop can read without joining files:
/// per-case verdicts, every attempt with session link, transcript summary and
/// structured Jev answers.
fn results(
    config: &SuiteConfig,
    cases: &[ResolvedCase],
    target: &Value,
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
            let attempts = ledger.snapshot(&test.test_id);
            jev_usage(&attempts, &mut judge_input, &mut judge_output);
            let mut entry = match cases.iter().find(|case| case.id == test.test_id) {
                Some(case) => case_entry(case, &attempts),
                None => json!({"id": test.test_id, "attempts": attempts}),
            };
            entry["passed"] = json!(test.passed);
            entry["score"] = json!(test.score);
            entry["consensus"] = json!(test.consensus);
            entry["error"] = json!(test.error);
            entry["failed_assertions"] = test.assertion_results.iter().filter(|a| !a.passed).map(|a| json!({"description": a.description, "message": a.message})).collect();
            entry
        })
        .collect();
    json!({
        "suite": config.name,
        "timestamp": report.timestamp,
        "target": target,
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
            after_attempt: false,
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

    /// Runs `reset.sh args` with a fake `gh` (logging every call to `gh.log`; the
    /// repositories exist with `description`; cloning fails, ending the run) and its
    /// own TMPDIR. Returns (exit code, stderr, gh calls).
    fn reset(dir: &Path, description: &str, args: &[&str]) -> (i32, String, String) {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let gh = bin.join("gh");
        fs::write(
            &gh,
            format!(
                "#!/bin/sh\necho \"$*\" >>\"{log}\"\ncase \"$*\" in\n*description*) [ \"$1\" = repo ] && [ \"$2\" = view ] && echo '{description}' ;;\n\"repo clone\"*) exit 1 ;;\nesac\nexit 0\n",
                log = dir.join("gh.log").display()
            ),
        )
        .unwrap();
        fs::set_permissions(&gh, fs::Permissions::from_mode(0o755)).unwrap();
        let output = std::process::Command::new("sh")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/reset.sh"))
            .args(args)
            .env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()))
            .env("TMPDIR", dir)
            .env("STARKBOT_EVAL_FIXTURE_OWNER", "owner")
            .env("STARKBOT_EVAL_RESET_LOCK_WAIT", "2")
            .output()
            .unwrap();
        let calls = fs::read_to_string(dir.join("gh.log")).unwrap_or_default();
        let _ = fs::remove_file(dir.join("gh.log"));
        (output.status.code().unwrap_or(-1), String::from_utf8_lossy(&output.stderr).into_owned(), calls)
    }
    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("reset-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn reset_refuses_repositories_that_are_not_fixtures_unless_adopted() {
        let dir = scratch();
        let (code, stderr, calls) = reset(&dir, "my real project", &[]);
        assert_eq!(code, 1, "{stderr}");
        assert!(stderr.contains("not a starkbot eval fixture"), "{stderr}");
        assert!(!calls.contains("repo edit") && !calls.contains("clone") && !calls.contains("pr "), "nothing touched: {calls}");

        let (_, stderr, calls) = reset(&dir, "my real project", &["--adopt"]);
        assert!(calls.contains("repo edit owner/starkbot-eval-lib --description starkbot eval fixture"), "{stderr}\n{calls}");

        let (_, _, calls) = reset(&dir, "starkbot eval fixture; main is reset", &[]);
        assert!(calls.contains("repo clone owner/starkbot-eval-lib"), "a marked fixture is reset: {calls}");
        assert!(!dir.join("starkbot-eval-reset-owner.lock").exists(), "the lock is released on exit");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_resets_for_one_owner_wait_for_the_lock() {
        let dir = scratch();
        let lock = dir.join("starkbot-eval-reset-owner.lock");
        fs::create_dir(&lock).unwrap();
        fs::write(lock.join("pid"), std::process::id().to_string()).unwrap();
        let (code, stderr, calls) = reset(&dir, "starkbot eval fixture", &[]);
        assert_eq!(code, 1);
        assert!(stderr.contains("still holds"), "{stderr}");
        assert!(calls.is_empty(), "nothing runs while another reset holds the lock: {calls}");
        assert!(lock.exists(), "the holder's lock is left alone");

        // A lock left by an exited reset is stale and taken over.
        fs::write(lock.join("pid"), "999999").unwrap();
        let (_, stderr, calls) = reset(&dir, "starkbot eval fixture", &[]);
        assert!(stderr.contains("stale lock"), "{stderr}");
        assert!(calls.contains("repo clone"), "{calls}");
        fs::remove_dir_all(dir).unwrap();
    }
}
