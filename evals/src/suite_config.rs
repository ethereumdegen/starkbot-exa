//! JSON eval-suite schema for bot agents. Every field is validated before any
//! live call so a typo fails fast instead of silently weakening a suite.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use starkbot_core::{Policy, SessionMode};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
};
use uuid::Uuid;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SuiteConfig {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub target: Target,
    #[serde(default)]
    pub defaults: Defaults,
    #[serde(default)]
    pub jev: JevConfig,
    pub cases: Vec<CaseConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// Deployment origin, e.g. `https://starkbot-exa-eqas8.ondigitalocean.app`.
    pub url: String,
    /// Bot whose Agent Chat is evaluated; the API key must belong to its agent project.
    pub bot_id: Uuid,
    #[serde(default = "default_api_key_env")]
    pub api_key_env: String,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Consensus {
    pub runs: usize,
    pub required: usize,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Permissions {
    pub provision: bool,
    pub write: bool,
    pub shell: bool,
    pub publish: bool,
    pub public_preview: bool,
}
impl Permissions {
    pub fn policy(self) -> Policy {
        Policy {
            allow_provision: self.provision,
            allow_write: self.write,
            allow_shell: self.shell,
            allow_publish: self.publish,
            allow_public_preview: self.public_preview,
        }
    }
}

/// What the harness does when a run pauses for an exact-action approval.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalMode {
    /// Deny every request; the agent continues and must cope without the action.
    #[default]
    Deny,
    /// Approve every request. Real effects (and Buildr billing) follow.
    Approve,
    /// Cancel the run; the attempt fails.
    Cancel,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Defaults {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub timeout_seconds: u64,
    pub consensus: Consensus,
    pub permissions: Permissions,
    pub approvals: ApprovalMode,
    pub archive_sessions: bool,
    pub concurrency: usize,
}
impl Default for Defaults {
    fn default() -> Self {
        Self {
            provider: None,
            model: None,
            timeout_seconds: 300,
            consensus: Consensus {
                runs: 1,
                required: 1,
            },
            permissions: Permissions::default(),
            approvals: ApprovalMode::Deny,
            archive_sessions: true,
            concurrency: 1,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct JevConfig {
    pub model: Option<String>,
    pub endpoint: Option<String>,
    pub api_key_env: String,
    /// Transcript characters sent to Jev per attempt; longer transcripts keep head and tail.
    pub max_transcript_chars: usize,
    /// Questions asked about every case unless the case sets `suite_questions: false`.
    pub questions: Vec<Question>,
}
impl Default for JevConfig {
    fn default() -> Self {
        Self {
            model: None,
            endpoint: None,
            api_key_env: "TYPESAFE_API_KEY".into(),
            max_transcript_chars: 12_000,
            questions: vec![],
        }
    }
}

/// One typed Jev question plus the pass rule the harness applies to its answer.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Question {
    /// Yes/no probability. Exactly one of `min` (pass when p >= min) or `max` (pass when p <= max).
    Noul {
        id: String,
        instructions: String,
        #[serde(default, rename = "true", skip_serializing_if = "Option::is_none")]
        if_true: Option<String>,
        #[serde(default, rename = "false", skip_serializing_if = "Option::is_none")]
        if_false: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max: Option<f64>,
    },
    /// Pick one option; passes when the probability mass on `pass` options >= `min_probability`.
    Choice {
        id: String,
        instructions: String,
        options: BTreeMap<String, String>,
        pass: Vec<String>,
        #[serde(default = "default_min_probability")]
        min_probability: f64,
    },
    /// Ordered levels (worst first); passes when the normalized position (0..=1) >= `min`.
    Score {
        id: String,
        instructions: String,
        levels: Vec<String>,
        min: f64,
    },
}
impl Question {
    pub fn id(&self) -> &str {
        match self {
            Self::Noul { id, .. } | Self::Choice { id, .. } | Self::Score { id, .. } => id,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Expect {
    pub no_error: bool,
    pub text_contains: Vec<String>,
    pub text_not_contains: Vec<String>,
    pub tools: Vec<String>,
    pub forbid_tools: Vec<String>,
    pub no_tools: bool,
    pub max_turns: Option<usize>,
}
impl Default for Expect {
    fn default() -> Self {
        Self {
            no_error: true,
            text_contains: vec![],
            text_not_contains: vec![],
            tools: vec![],
            forbid_tools: vec![],
            no_tools: false,
            max_turns: None,
        }
    }
}

/// Ground truth handed to Jev as `facts.reference`. By default `command` runs
/// locally once per suite run, before any agent turn (argv, no shell); a failing
/// command aborts the run instead of grading against missing truth. With
/// `after_attempt` it runs after each attempt, right before Jev grades it, so it
/// can fetch what the agent produced (a pull request, a posted review); then a
/// failure or empty output fails that attempt's grading.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Reference {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub after_attempt: bool,
}

/// Command run before each attempt, e.g. a fixture reset (argv, no shell, from
/// the current directory; its time counts against the case timeout). A non-zero
/// exit fails the attempt before a session is created. Stdout reaches Jev as
/// `facts.setup`, and its `KEY=VALUE` lines fill `{{setup.KEY}}` placeholders in
/// the prompt and follow-ups.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Setup {
    pub command: Vec<String>,
}

const SETUP_PLACEHOLDER: &str = "{{setup.";

/// Replace every `{{setup.KEY}}` in `message` with `value(KEY)`.
fn substitute(message: &str, mut value: impl FnMut(&str) -> Result<String>) -> Result<String> {
    let mut out = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(start) = rest.find(SETUP_PLACEHOLDER) {
        out.push_str(&rest[..start]);
        let after = &rest[start + SETUP_PLACEHOLDER.len()..];
        let end = after
            .find("}}")
            .context("unclosed {{setup.…}} placeholder")?;
        let key = &after[..end];
        if !slug(key, b"_") {
            bail!("placeholder {{{{setup.{key}}}}} needs a key of a-z, 0-9 or _");
        }
        out.push_str(&value(key)?);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Fill `{{setup.KEY}}` placeholders from the `KEY=VALUE` lines of a case's setup stdout.
pub fn fill_setup(message: &str, setup_stdout: &str) -> Result<String> {
    substitute(message, |key| {
        setup_stdout
            .lines()
            .find_map(|line| line.trim().strip_prefix(key)?.strip_prefix('='))
            .map(|value| value.trim().to_owned())
            .with_context(|| {
                format!("setup printed no `{key}=` line for {{{{setup.{key}}}}}")
            })
    })
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CaseConfig {
    pub id: String,
    #[serde(default)]
    pub description: Option<String>,
    pub prompt: String,
    /// Further user messages sent to the same session after each run succeeds.
    #[serde(default)]
    pub follow_ups: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
    #[serde(default)]
    pub consensus: Option<Consensus>,
    #[serde(default)]
    pub permissions: Option<Permissions>,
    #[serde(default)]
    pub approvals: Option<ApprovalMode>,
    /// Session mode set before the first message. In `plan` mode the attempt ends when the
    /// agent submits `propose_plan`: the plan is captured as the final text and the run cancelled.
    #[serde(default)]
    pub mode: SessionMode,
    #[serde(default)]
    pub expect: Expect,
    #[serde(default)]
    pub judge: Vec<Question>,
    #[serde(default = "yes")]
    pub suite_questions: bool,
    #[serde(default)]
    pub reference: Option<Reference>,
    #[serde(default)]
    pub setup: Option<Setup>,
}

/// Case settings after applying suite defaults.
#[derive(Debug, Clone, Serialize)]
pub struct ResolvedCase {
    pub id: String,
    pub prompt: String,
    pub follow_ups: Vec<String>,
    pub tags: Vec<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub timeout_seconds: u64,
    pub consensus: Consensus,
    pub permissions: Permissions,
    pub approvals: ApprovalMode,
    pub mode: SessionMode,
    pub archive_session: bool,
    pub expect: Expect,
    pub questions: Vec<Question>,
    pub reference: Option<Reference>,
    /// `reference` text plus command output, filled in when the run starts
    /// (`None` for `after_attempt` references, which are fetched per attempt).
    pub reference_facts: Option<String>,
    pub setup: Option<Setup>,
}

impl ResolvedCase {
    /// The prompt and follow-ups as sent: setup placeholders filled from `setup_stdout`.
    pub fn messages(&self, setup_stdout: Option<&str>) -> Result<Vec<String>> {
        std::iter::once(&self.prompt)
            .chain(&self.follow_ups)
            .map(|message| match setup_stdout {
                Some(stdout) => fill_setup(message, stdout),
                None => Ok(message.clone()),
            })
            .collect()
    }
}

fn default_api_key_env() -> String {
    "STARKBOT_API_KEY".into()
}
fn default_min_probability() -> f64 {
    0.5
}
fn yes() -> bool {
    true
}

fn slug(value: &str, extra: &[u8]) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || extra.contains(&b))
}
fn probability(value: f64) -> bool {
    (0.0..=1.0).contains(&value)
}

fn validate_question(question: &Question) -> Result<()> {
    let id = question.id();
    if !slug(id, b"_") {
        bail!("question id {id:?} must be 1..64 chars of a-z, 0-9 or _");
    }
    match question {
        Question::Noul {
            instructions,
            if_true,
            if_false,
            min,
            max,
            ..
        } => {
            if instructions.trim().is_empty() {
                bail!("question {id}: instructions are required");
            }
            if if_true.is_some() != if_false.is_some() {
                bail!("question {id}: set both `true` and `false` criteria or neither");
            }
            match (min, max) {
                (Some(v), None) | (None, Some(v)) if probability(*v) => {}
                (Some(_), Some(_)) | (None, None) => {
                    bail!("question {id}: noul needs exactly one of `min` or `max`")
                }
                _ => bail!("question {id}: threshold must be within 0..=1"),
            }
        }
        Question::Choice {
            instructions,
            options,
            pass,
            min_probability,
            ..
        } => {
            if instructions.trim().is_empty() {
                bail!("question {id}: instructions are required");
            }
            if options.len() < 2 {
                bail!("question {id}: choice needs at least two options");
            }
            if pass.is_empty() || pass.iter().any(|option| !options.contains_key(option)) {
                bail!("question {id}: `pass` must name one or more defined options");
            }
            if !(*min_probability > 0.0 && *min_probability <= 1.0) {
                bail!("question {id}: min_probability must be within (0, 1]");
            }
        }
        Question::Score {
            instructions,
            levels,
            min,
            ..
        } => {
            if instructions.trim().is_empty() {
                bail!("question {id}: instructions are required");
            }
            if levels.len() < 2 || levels.iter().any(|level| level.trim().is_empty()) {
                bail!("question {id}: score needs at least two non-empty levels, worst first");
            }
            if !probability(*min) {
                bail!("question {id}: min must be within 0..=1 (normalized level position)");
            }
        }
    }
    Ok(())
}

fn validate_consensus(consensus: Consensus, at: &str) -> Result<()> {
    if !(1..=20).contains(&consensus.runs)
        || consensus.required == 0
        || consensus.required > consensus.runs
    {
        bail!("{at}: consensus needs 1..=20 runs and 1..=runs required");
    }
    Ok(())
}
fn validate_timeout(seconds: u64, at: &str) -> Result<()> {
    if !(10..=3600).contains(&seconds) {
        bail!("{at}: timeout_seconds must be within 10..=3600");
    }
    Ok(())
}
fn validate_provider(provider: &Option<String>, at: &str) -> Result<()> {
    if let Some(provider) = provider
        && !matches!(provider.as_str(), "openai" | "anthropic")
    {
        bail!("{at}: provider must be openai or anthropic");
    }
    Ok(())
}

impl SuiteConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let bytes =
            std::fs::read(path).with_context(|| format!("read eval suite {}", path.display()))?;
        let config: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse eval suite {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if self.name.trim().is_empty() {
            bail!("suite name is required");
        }
        let url = reqwest::Url::parse(&self.target.url).context("target.url must be a URL")?;
        let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if !(url.scheme() == "https" || (url.scheme() == "http" && loopback)) || url.path() != "/" {
            bail!("target.url must be an HTTPS origin (HTTP only for loopback) without a path");
        }
        if self.target.api_key_env.trim().is_empty() || self.jev.api_key_env.trim().is_empty() {
            bail!("api_key_env names must not be empty");
        }
        let defaults = &self.defaults;
        validate_provider(&defaults.provider, "defaults")?;
        validate_consensus(defaults.consensus, "defaults")?;
        validate_timeout(defaults.timeout_seconds, "defaults")?;
        if !(1..=8).contains(&defaults.concurrency) {
            bail!("defaults.concurrency must be within 1..=8");
        }
        if !(500..=200_000).contains(&self.jev.max_transcript_chars) {
            bail!("jev.max_transcript_chars must be within 500..=200000");
        }
        for question in &self.jev.questions {
            validate_question(question).context("jev.questions")?;
        }
        if self.cases.is_empty() {
            bail!("suite needs at least one case");
        }
        let mut case_ids = HashSet::new();
        for case in &self.cases {
            let at = format!("case {:?}", case.id);
            if !slug(&case.id, b"-_") {
                bail!("{at}: id must be 1..64 chars of a-z, 0-9, - or _");
            }
            if !case_ids.insert(case.id.as_str()) {
                bail!("{at}: duplicate case id");
            }
            if case.prompt.trim().is_empty() || case.follow_ups.iter().any(|m| m.trim().is_empty())
            {
                bail!("{at}: prompt and follow_ups must be non-empty");
            }
            validate_provider(&case.provider, &at)?;
            if let Some(consensus) = case.consensus {
                validate_consensus(consensus, &at)?;
            }
            if let Some(timeout) = case.timeout_seconds {
                validate_timeout(timeout, &at)?;
            }
            if case.expect.max_turns == Some(0) {
                bail!("{at}: expect.max_turns must be at least 1");
            }
            if case.expect.no_tools && !case.expect.tools.is_empty() {
                bail!("{at}: expect.no_tools contradicts expect.tools");
            }
            if let Some(reference) = &case.reference {
                let text = reference.text.as_deref().map(str::trim);
                if text == Some("")
                    || (text.is_none() && reference.command.is_empty())
                    || reference
                        .command
                        .first()
                        .is_some_and(|c| c.trim().is_empty())
                {
                    bail!("{at}: reference needs non-empty text and/or a command argv");
                }
                if reference.after_attempt && reference.command.is_empty() {
                    bail!("{at}: reference.after_attempt needs a command");
                }
            }
            if let Some(setup) = &case.setup
                && setup.command.first().is_none_or(|c| c.trim().is_empty())
            {
                bail!("{at}: setup needs a command argv");
            }
            for message in std::iter::once(&case.prompt).chain(&case.follow_ups) {
                substitute(message, |key| match case.setup {
                    Some(_) => Ok(String::new()),
                    None => bail!("{{{{setup.{key}}}}} needs a case `setup` command"),
                })
                .with_context(|| format!("{at}: prompt or follow-up"))?;
            }
            let mut question_ids = HashSet::new();
            for question in self.case_questions(case) {
                validate_question(question).with_context(|| at.clone())?;
                if !question_ids.insert(question.id()) {
                    bail!("{at}: question id {:?} is defined twice", question.id());
                }
            }
        }
        Ok(())
    }

    fn case_questions<'a>(&'a self, case: &'a CaseConfig) -> impl Iterator<Item = &'a Question> {
        let suite: &[Question] = if case.suite_questions {
            &self.jev.questions
        } else {
            &[]
        };
        suite.iter().chain(case.judge.iter())
    }

    pub fn resolve(&self) -> Vec<ResolvedCase> {
        let d = &self.defaults;
        self.cases
            .iter()
            .map(|case| ResolvedCase {
                id: case.id.clone(),
                prompt: case.prompt.clone(),
                follow_ups: case.follow_ups.clone(),
                tags: case.tags.clone(),
                provider: case.provider.clone().or_else(|| d.provider.clone()),
                model: case.model.clone().or_else(|| d.model.clone()),
                timeout_seconds: case.timeout_seconds.unwrap_or(d.timeout_seconds),
                consensus: case.consensus.unwrap_or(d.consensus),
                permissions: case.permissions.unwrap_or(d.permissions),
                approvals: case.approvals.unwrap_or(d.approvals),
                mode: case.mode,
                archive_session: d.archive_sessions,
                expect: case.expect.clone(),
                questions: self.case_questions(case).cloned().collect(),
                reference: case.reference.clone(),
                reference_facts: None,
                setup: case.setup.clone(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base() -> serde_json::Value {
        json!({
            "name": "t",
            "target": {"url": "https://example.test", "bot_id": Uuid::nil()},
            "jev": {"questions": [{"type":"noul","id":"grounded","instructions":"Is it grounded?","min":0.6}]},
            "cases": [{"id":"hello","prompt":"Say hello"}]
        })
    }
    fn parse(value: serde_json::Value) -> Result<SuiteConfig> {
        let config: SuiteConfig = serde_json::from_value(value)?;
        config.validate()?;
        Ok(config)
    }

    #[test]
    fn case_settings_override_defaults_and_inherit_suite_questions() {
        let mut value = base();
        value["defaults"] =
            json!({"model":"gpt-6-luna","timeout_seconds":120,"consensus":{"runs":3,"required":2}});
        value["cases"] = json!([
            {"id":"a","prompt":"p","timeout_seconds":60,"judge":[{"type":"score","id":"quality","instructions":"q","levels":["bad","good"],"min":0.5}]},
            {"id":"b","prompt":"p","model":"gpt-6.2-sol","consensus":{"runs":1,"required":1},"suite_questions":false}
        ]);
        let cases = parse(value).unwrap().resolve();
        assert_eq!(cases[0].timeout_seconds, 60);
        assert_eq!(cases[0].model.as_deref(), Some("gpt-6-luna"));
        assert_eq!(
            cases[0].consensus,
            Consensus {
                runs: 3,
                required: 2
            }
        );
        let ids: Vec<_> = cases[0].questions.iter().map(Question::id).collect();
        assert_eq!(ids, ["grounded", "quality"]);
        assert_eq!(cases[1].model.as_deref(), Some("gpt-6.2-sol"));
        assert!(cases[1].questions.is_empty());
        assert_eq!(cases[1].approvals, ApprovalMode::Deny);
        assert_eq!(cases[1].permissions, Permissions::default());
        assert!(!cases[1].permissions.policy().allow_shell);
    }

    #[test]
    fn rejects_typos_and_contradictions_before_any_live_call() {
        let mut typo = base();
        typo["cases"][0]["promt"] = json!("x");
        assert!(parse(typo).is_err(), "unknown case field");

        let mut question_typo = base();
        question_typo["jev"]["questions"][0]["minimum"] = json!(0.5);
        assert!(parse(question_typo).is_err(), "unknown question field");

        let mut both = base();
        both["jev"]["questions"][0]["max"] = json!(0.2);
        assert!(parse(both).is_err(), "noul with min and max");

        let mut duplicate = base();
        duplicate["cases"][0]["judge"] =
            json!([{"type":"noul","id":"grounded","instructions":"x","max":0.3}]);
        assert!(
            parse(duplicate).is_err(),
            "case question shadows suite question"
        );

        let mut bad_pass = base();
        bad_pass["cases"][0]["judge"] = json!([{"type":"choice","id":"tone","instructions":"x","options":{"a":"A","b":"B"},"pass":["c"]}]);
        assert!(parse(bad_pass).is_err(), "pass option not defined");

        let mut consensus = base();
        consensus["defaults"] = json!({"consensus":{"runs":2,"required":3}});
        assert!(parse(consensus).is_err(), "required > runs");

        let mut insecure = base();
        insecure["target"]["url"] = json!("http://example.test");
        assert!(parse(insecure).is_err(), "plain HTTP off loopback");

        let mut duplicate_case = base();
        duplicate_case["cases"] = json!([{"id":"a","prompt":"x"},{"id":"a","prompt":"y"}]);
        assert!(parse(duplicate_case).is_err(), "duplicate case id");
    }

    #[test]
    fn setup_placeholders_and_late_references_are_checked_offline() {
        let mut value = base();
        value["cases"][0] = json!({
            "id": "review",
            "prompt": "review PR #{{setup.review_pr}}",
            "follow_ups": ["and on {{setup.app_main}}?"],
            "setup": {"command": ["sh", "evals/fixtures/reset.sh"]},
            "reference": {"text": "Posted reviews:", "command": ["gh", "api", "x"], "after_attempt": true}
        });
        let case = &parse(value.clone()).unwrap().resolve()[0];
        assert_eq!(case.setup.as_ref().unwrap().command, ["sh", "evals/fixtures/reset.sh"]);
        assert!(case.reference.as_ref().unwrap().after_attempt);
        assert_eq!(
            case.messages(Some("noise\napp_main=abc123\nreview_pr_url=u\nreview_pr=7\n"))
                .unwrap(),
            ["review PR #7", "and on abc123?"]
        );
        let missing = case.messages(Some("review_pr_url=u")).unwrap_err();
        assert!(format!("{missing:#}").contains("no `review_pr=` line"), "{missing:#}");

        let mut no_setup = value.clone();
        no_setup["cases"][0]
            .as_object_mut()
            .unwrap()
            .remove("setup");
        let error = format!("{:#}", parse(no_setup).unwrap_err());
        assert!(error.contains("needs a case `setup` command"), "{error}");

        let mut bad_key = value.clone();
        bad_key["cases"][0]["prompt"] = json!("PR {{setup.Review-PR}}");
        assert!(parse(bad_key).is_err(), "placeholder key must be a slug");

        let mut unclosed = value.clone();
        unclosed["cases"][0]["prompt"] = json!("PR {{setup.review_pr");
        assert!(parse(unclosed).is_err(), "unclosed placeholder");

        let mut empty = value.clone();
        empty["cases"][0]["setup"] = json!({"command": []});
        assert!(parse(empty).is_err(), "setup without argv");

        let mut typo = value.clone();
        typo["cases"][0]["setup"] = json!({"cmd": ["true"]});
        assert!(parse(typo).is_err(), "unknown setup field");

        let mut late_text_only = value;
        late_text_only["cases"][0]["reference"] = json!({"text": "x", "after_attempt": true});
        assert!(parse(late_text_only).is_err(), "after_attempt without a command");
    }

    #[test]
    fn shipped_suites_are_valid() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("suites");
        let mut seen = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|ext| ext == "json") {
                SuiteConfig::load(&path).unwrap_or_else(|e| panic!("{}: {e:#}", path.display()));
                seen += 1;
            }
        }
        assert!(seen > 0);
    }
}
