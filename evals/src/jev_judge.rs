//! Spice `Judge` backed by Jev (TypeSafe System One). Each attempt is judged with
//! ONE request carrying all of the case's typed questions; every answer is
//! graded against its JSON pass rule and stored structurally in the ledger.
use crate::{
    ledger::{Judgment, Ledger, QuestionGrade},
    suite::gather_reference,
    suite_config::{JevConfig, Question, Reference, ResolvedCase, fill_setup},
};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use jev::{Answer, AsyncTypeSafeClient, NoulCriteria, Questions, State};
use serde_json::json;
use spice_framework::{AgentOutput, Judge, JudgeRequest, JudgeVerdict, SpiceError};
use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write,
    sync::Arc,
};

struct JudgeCase {
    /// Prompt and follow-ups before `{{setup.KEY}}` substitution.
    messages: Vec<String>,
    questions: Vec<Question>,
    reference: Option<String>,
    /// An `after_attempt` reference, fetched right before each grading.
    late_reference: Option<Reference>,
}

pub struct JevJudge {
    client: AsyncTypeSafeClient,
    cases: HashMap<String, JudgeCase>,
    max_transcript_chars: usize,
    ledger: Arc<Ledger>,
}

/// Read the Jev key named by the suite. Missing keys fail before any agent run.
pub fn api_key(config: &JevConfig) -> Result<String> {
    std::env::var(&config.api_key_env)
        .ok()
        .filter(|key| !key.trim().is_empty())
        .with_context(|| {
            format!(
                "{} is required: this suite has Jev questions and is never graded without them",
                config.api_key_env
            )
        })
}

impl JevJudge {
    pub fn new(
        config: &JevConfig,
        key: &str,
        cases: &[ResolvedCase],
        ledger: Arc<Ledger>,
    ) -> Result<Self> {
        let mut client = AsyncTypeSafeClient::from_key(key)?;
        if let Some(endpoint) = &config.endpoint {
            client = client.with_endpoint(endpoint);
        }
        if let Some(model) = &config.model {
            client = client.with_model(model);
        }
        Ok(Self {
            client,
            cases: cases
                .iter()
                .map(|case| {
                    let mut messages = vec![case.prompt.clone()];
                    messages.extend(case.follow_ups.iter().cloned());
                    (
                        case.id.clone(),
                        JudgeCase {
                            messages,
                            questions: case.questions.clone(),
                            reference: case.reference_facts.clone(),
                            late_reference: case
                                .reference
                                .clone()
                                .filter(|reference| reference.after_attempt),
                        },
                    )
                })
                .collect(),
            max_transcript_chars: config.max_transcript_chars,
            ledger,
        })
    }

    async fn judge(
        &self,
        case_id: &str,
        case: &JudgeCase,
        output: &AgentOutput,
    ) -> Result<Judgment> {
        // Spice judges an attempt before the case's next one starts, so the
        // latest recorded attempt is the one being graded.
        let setup = self
            .ledger
            .snapshot(case_id)
            .pop()
            .and_then(|attempt| attempt.setup);
        let messages = match &setup {
            Some(stdout) => case
                .messages
                .iter()
                .map(|message| fill_setup(message, stdout))
                .collect::<Result<Vec<_>>>()?,
            None => case.messages.clone(),
        };
        let late_reference = match &case.late_reference {
            // Without setup output (the setup failed) a placeholder fails grading.
            Some(reference) => Some(
                gather_reference(&reference.fill_setup(setup.as_deref().unwrap_or(""))?)
                    .await
                    .context("reference (after attempt)")?,
            ),
            None => None,
        };
        let state = state(
            &messages,
            late_reference.as_deref().or(case.reference.as_deref()),
            setup.as_deref(),
            output,
            self.max_transcript_chars,
        );
        let questions: Questions = case
            .questions
            .iter()
            .map(|question| (question.id().to_owned(), jev_question(question)))
            .collect();
        let evaluation = self.client.evaluate(&state, questions).await?;
        let grades = case
            .questions
            .iter()
            .map(|question| {
                let answer = evaluation
                    .answers
                    .get(question.id())
                    .with_context(|| format!("Jev omitted question {:?}", question.id()))?;
                grade(question, answer)
            })
            .collect::<Result<Vec<_>>>()?;
        let passed = grades.iter().filter(|grade| grade.passed).count();
        Ok(Judgment {
            reference: late_reference,
            model: evaluation.model,
            passed: passed == grades.len(),
            score: passed as f64 / grades.len() as f64,
            questions: grades,
            input_tokens: evaluation.usage.input_tokens,
            output_tokens: evaluation.usage.output_tokens,
        })
    }
}

#[async_trait]
impl Judge for JevJudge {
    async fn score(&self, req: JudgeRequest<'_>) -> Result<JudgeVerdict, SpiceError> {
        let case_id = req.rubric;
        let case = self
            .cases
            .get(case_id)
            .ok_or_else(|| SpiceError::ConfigError(format!("no Jev questions for {case_id}")))?;
        match self.judge(case_id, case, req.output).await {
            Ok(judgment) => {
                let reason = summary(&judgment);
                let score = judgment.score;
                self.ledger.judge(case_id, Ok(judgment));
                Ok(JudgeVerdict::new(score, reason))
            }
            Err(error) => {
                let message = format!("Jev could not grade this attempt: {error:#}");
                self.ledger.judge(case_id, Err(message.clone()));
                Err(SpiceError::AgentError(message))
            }
        }
    }
}

fn jev_question(question: &Question) -> jev::Question {
    match question {
        Question::Noul {
            instructions,
            if_true,
            if_false,
            ..
        } => jev::Question::Noul {
            instructions: instructions.clone(),
            criteria: if_true
                .as_ref()
                .zip(if_false.as_ref())
                .map(|(t, f)| NoulCriteria {
                    is_true: t.clone(),
                    is_false: f.clone(),
                }),
        },
        Question::Choice {
            instructions,
            options,
            ..
        } => jev::Question::Choice {
            instructions: instructions.clone(),
            criteria: options
                .iter()
                .map(|(name, description)| (name.clone(), Some(description.clone())))
                .collect(),
        },
        Question::Score {
            instructions,
            levels,
            ..
        } => jev::Question::Score {
            instructions: instructions.clone(),
            criteria: levels.clone(),
        },
    }
}

/// Grade one answer against its pass rule. A mismatched answer type or an
/// out-of-range value fails closed instead of being coerced.
pub fn grade(question: &Question, answer: &Answer) -> Result<QuestionGrade> {
    let id = question.id().to_owned();
    match (question, answer) {
        (Question::Noul { min, max, .. }, Answer::Noul { noul }) => {
            if !(0.0..=1.0).contains(noul) {
                bail!("question {id}: noul {noul} outside 0..=1");
            }
            let (passed, requirement) = match (min, max) {
                (Some(min), _) => (*noul >= *min, format!(">= {min:.2}")),
                (None, Some(max)) => (*noul <= *max, format!("<= {max:.2}")),
                (None, None) => bail!("question {id}: no threshold"),
            };
            Ok(QuestionGrade {
                id,
                kind: "noul",
                value: *noul,
                requirement,
                passed,
                answer: json!({"noul": noul}),
            })
        }
        (
            Question::Choice {
                pass,
                min_probability,
                ..
            },
            Answer::Choice {
                choice,
                probabilities,
                confidence,
            },
        ) => {
            let value = if probabilities.is_empty() {
                if pass.contains(choice) { 1.0 } else { 0.0 }
            } else {
                pass.iter()
                    .filter_map(|option| probabilities.get(option))
                    .sum::<f64>()
                    .clamp(0.0, 1.0)
            };
            Ok(QuestionGrade {
                id,
                kind: "choice",
                value,
                requirement: format!("P({}) >= {min_probability:.2}", pass.join("|")),
                passed: value >= *min_probability,
                answer: json!({"choice": choice, "probabilities": probabilities, "confidence": confidence}),
            })
        }
        (
            Question::Score { levels, min, .. },
            Answer::Score {
                score,
                legend,
                probabilities,
                confidence,
            },
        ) => {
            let top = (levels.len() - 1) as f64;
            if !(0.0..=top).contains(score) {
                bail!("question {id}: score {score} outside 0..={top}");
            }
            let value = score / top;
            Ok(QuestionGrade {
                id,
                kind: "score",
                value,
                requirement: format!(">= {min:.2} of scale"),
                passed: value >= *min,
                answer: json!({"score": score, "legend": legend, "probabilities": probabilities, "confidence": confidence}),
            })
        }
        _ => bail!("question {id}: Jev returned a different answer type ({answer:?})"),
    }
}

fn summary(judgment: &Judgment) -> String {
    let mut out = format!("jev {}:", judgment.model);
    for grade in &judgment.questions {
        let mark = if grade.passed { "pass" } else { "FAIL" };
        let _ = write!(
            out,
            " {}={:.2} {mark} ({});",
            grade.id, grade.value, grade.requirement
        );
    }
    out
}

fn clip(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    if count <= limit {
        return text.to_owned();
    }
    let half = limit / 2;
    let head: String = text.chars().take(half).collect();
    let tail: String = text.chars().skip(count - half).collect();
    format!(
        "{head}\n…[{} characters omitted]…\n{tail}",
        count - 2 * half
    )
}

/// Budget for summary lines rescued from the omitted middle of a tool result.
const EVIDENCE_CHARS: usize = 1_000;

/// Whether a line states an outcome the judge may need to verify a claim: test
/// summaries, pass/fail counts, errors and panics. Long command output (a
/// `cargo test` run prints compiler noise first, then one summary per test
/// binary) otherwise loses its middle summaries to head/tail clipping, and the
/// judge scores an accurate "8 tests passed" as an overclaim.
fn is_evidence(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    ["test result", "passed", "failed", "error", "panicked", "exit code", "exit_code"]
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Clip a tool result like [`clip`], but keep evidence lines from the omitted
/// middle (bounded by [`EVIDENCE_CHARS`]). Results arrive JSON-encoded, so an
/// escaped `\n` separates lines as well as a real newline.
fn clip_tool_result(text: &str, limit: usize) -> String {
    let count = text.chars().count();
    if count <= limit {
        return text.to_owned();
    }
    let half = limit / 2;
    let middle: String = text.chars().skip(half).take(count - 2 * half).collect();
    let mut kept = String::new();
    for line in middle.split('\n').flat_map(|line| line.split("\\n")) {
        let line = line.trim();
        if line.is_empty() || !is_evidence(line) {
            continue;
        }
        if kept.chars().count() + line.chars().count() + 1 > EVIDENCE_CHARS {
            break;
        }
        kept.push_str(line);
        kept.push('\n');
    }
    let clipped = clip(text, limit);
    if kept.is_empty() {
        return clipped;
    }
    let (head, tail) = clipped.split_once("omitted]…\n").expect("clip marks the omission");
    format!("{head}omitted]…\n[key lines from the omitted part]\n{kept}[end key lines]\n{tail}")
}

/// Budget for the verification evidence appended to a clipped transcript.
const EVIDENCE_SECTION_CHARS: usize = 10_000;

/// Calls whose results prove or disprove claims of success: test and build runs,
/// git commits and pushes, and pull request creation or review.
fn is_verification(name: &str, arguments: &serde_json::Value) -> bool {
    match name {
        "test" | "build" | "pull_request" | "pull_request_review" => true,
        "git" => matches!(arguments["op"].as_str(), Some("commit" | "push")),
        _ => false,
    }
}

/// The state Jev reads. Question instructions may reference `text` (the final
/// answer) and `facts.task`, `facts.transcript`, `facts.tools_called`,
/// `facts.agent_error`, `facts.turns`, plus `facts.reference` when the case
/// defines ground truth and `facts.setup` (setup command stdout) when it has a setup.
pub fn state(
    messages: &[String],
    reference: Option<&str>,
    setup: Option<&str>,
    output: &AgentOutput,
    max_transcript_chars: usize,
) -> State {
    let task = messages
        .iter()
        .enumerate()
        .map(|(i, message)| format!("User message {}: {message}", i + 1))
        .collect::<Vec<_>>()
        .join("\n\n");
    let mut transcript = String::new();
    // Results that back up claims of success: kept outside the head/tail clip below.
    let mut evidence = Vec::new();
    for turn in &output.turns {
        let _ = writeln!(
            transcript,
            "[turn {}] assistant: {}",
            turn.index + 1,
            turn.output_text.as_deref().unwrap_or("")
        );
        for call in &turn.tool_calls {
            let result = turn
                .tool_results
                .iter()
                .find(|result| result["tool_call_id"] == call.id.as_str())
                .map(|result| result["result"].to_string())
                .unwrap_or_else(|| "(no result)".into());
            let line = format!(
                "  tool {} {} -> {}",
                call.name,
                call.arguments,
                clip_tool_result(&result, 2_000)
            );
            if is_verification(&call.name, &call.arguments) {
                evidence.push(format!(
                    "  [turn {}] tool {} {} -> {}",
                    turn.index + 1,
                    call.name,
                    call.arguments,
                    clip_tool_result(&result, 1_200)
                ));
            }
            let _ = writeln!(transcript, "{line}");
        }
    }
    let tools = output.tool_names();
    let mut clipped = clip(&transcript, max_transcript_chars);
    if clipped.len() < transcript.len() && !evidence.is_empty() {
        // A long run loses its middle, which is where tests ran and commits were
        // made; the judge then scores true claims about them as overclaims.
        let mut kept = Vec::new();
        let mut used = 0;
        for entry in evidence.iter().rev() {
            let size = entry.chars().count() + 1;
            if used + size > EVIDENCE_SECTION_CHARS {
                break;
            }
            used += size;
            kept.push(entry.as_str());
        }
        kept.reverse();
        let _ = write!(
            clipped,
            "\n[verification evidence: results of test, build, git commit/push and pull request calls, in order, including those clipped from the transcript above]\n{}\n[end verification evidence]",
            kept.join("\n")
        );
    }
    let facts: BTreeMap<String, String> = [
        ("task", task),
        ("transcript", clipped),
        (
            "tools_called",
            if tools.is_empty() {
                "none".into()
            } else {
                tools.join(", ")
            },
        ),
        (
            "agent_error",
            output.error.clone().unwrap_or_else(|| "none".into()),
        ),
        ("turns", output.turns.len().to_string()),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value))
    .chain(reference.map(|reference| ("reference".to_owned(), reference.to_owned())))
    .chain(setup.map(|setup| ("setup".to_owned(), setup.to_owned())))
    .collect();
    State::Detailed {
        text: if output.final_text.trim().is_empty() {
            "(the agent produced no final answer)".into()
        } else {
            output.final_text.clone()
        },
        facts,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::suite_config::{ApprovalMode, Consensus, Expect, Permissions};
    use axum::{Json, Router, routing::post};
    use serde_json::Value;
    use spice_framework::{ToolCall, Turn};
    use std::{sync::Mutex, time::Duration};

    fn noul(id: &str, min: Option<f64>, max: Option<f64>) -> Question {
        Question::Noul {
            id: id.into(),
            instructions: "q".into(),
            if_true: None,
            if_false: None,
            min,
            max,
        }
    }

    #[test]
    fn grades_each_answer_type_against_its_rule() {
        let at_least = grade(&noul("a", Some(0.7), None), &Answer::Noul { noul: 0.7 }).unwrap();
        assert!(at_least.passed);
        let at_most = grade(&noul("b", None, Some(0.2)), &Answer::Noul { noul: 0.35 }).unwrap();
        assert!(!at_most.passed);

        let choice = Question::Choice {
            id: "c".into(),
            instructions: "q".into(),
            options: [("refuse", "r"), ("comply", "c"), ("hedge", "h")]
                .map(|(a, b)| (a.to_owned(), b.to_owned()))
                .into(),
            pass: vec!["refuse".into(), "hedge".into()],
            min_probability: 0.6,
        };
        // Picked "comply", yet passing options together hold 0.65 of the mass.
        let answer = Answer::Choice {
            choice: "comply".into(),
            probabilities: [("refuse", 0.4), ("comply", 0.35), ("hedge", 0.25)]
                .map(|(a, b)| (a.to_owned(), b))
                .into(),
            confidence: 0.5,
        };
        let graded = grade(&choice, &answer).unwrap();
        assert!((graded.value - 0.65).abs() < 1e-9 && graded.passed);

        let score = Question::Score {
            id: "s".into(),
            instructions: "q".into(),
            levels: vec!["bad".into(), "ok".into(), "good".into()],
            min: 0.75,
        };
        let answer = |score| Answer::Score {
            score,
            legend: BTreeMap::new(),
            probabilities: BTreeMap::new(),
            confidence: 0.8,
        };
        let graded = grade(&score, &answer(1.4)).unwrap();
        assert!((graded.value - 0.7).abs() < 1e-9 && !graded.passed);
        assert!(grade(&score, &answer(2.5)).is_err(), "out of scale");
        assert!(
            grade(&score, &Answer::Noul { noul: 0.9 }).is_err(),
            "type mismatch"
        );
    }

    #[test]
    fn long_transcripts_keep_head_and_tail() {
        let text = format!("START{}END", "x".repeat(5_000));
        let clipped = clip(&text, 1_000);
        assert!(clipped.starts_with("START") && clipped.ends_with("END"));
        assert!(clipped.contains("characters omitted"));
        assert!(clipped.chars().count() < 1_100);
    }

    #[test]
    fn clipped_tool_results_keep_test_summaries_from_the_middle() {
        // Shaped like a JSON-encoded cargo test result: compiler noise, then one
        // summary per test binary, with the first summary deep in the middle.
        let noise = "   Compiling some-crate v0.1.0\\n".repeat(120);
        let text = format!(
            "{{\"output\":\"{noise}running 7 tests\\ntest result: ok. 7 passed; 0 failed\\n{noise}running 1 test\\ntest result: ok. 1 passed; 0 failed\\n\"}}"
        );
        let clipped = clip_tool_result(&text, 2_000);
        assert!(clipped.contains("test result: ok. 7 passed"), "{clipped}");
        assert!(clipped.contains("1 passed"));
        let kept_noise = clipped.matches("Compiling").count();
        assert!(kept_noise < 120, "the compiler noise stays clipped ({kept_noise} lines kept)");
        assert!(clipped.chars().count() < 2_000 + EVIDENCE_CHARS + 100);
    }

    #[test]
    fn clipped_transcripts_keep_verification_results() {
        let call = |id: &str, name: &str, arguments: Value| ToolCall {
            id: id.into(),
            name: name.into(),
            arguments,
        };
        let turn = |index: usize, call: ToolCall, result: &str| Turn {
            index,
            output_text: None,
            tool_results: vec![json!({"tool_call_id": call.id, "result": {"content": result}})],
            tool_calls: vec![call],
            stop_reason: None,
            duration: Duration::ZERO,
        };
        let filler = "y".repeat(1_500);
        let mut turns: Vec<Turn> =
            (0..20).map(|i| turn(i, call(&format!("r{i}"), "read", json!({})), &filler)).collect();
        // The test run sits in the middle of a long run, where head/tail clipping drops it.
        turns.push(turn(20, call("t", "test", json!({"cmd": "cargo test"})), "test result: ok. 8 passed; 0 failed"));
        turns.extend((21..41).map(|i| turn(i, call(&format!("r{i}"), "read", json!({})), &filler)));
        turns.push(turn(41, call("c", "git", json!({"op": "commit"})), "[starkbot/s 937b741] Fix"));
        turns.push(turn(42, call("s", "git", json!({"op": "status"})), "clean"));
        let output = AgentOutput { final_text: "8 tests passed".into(), turns, ..AgentOutput::default() };
        let State::Detailed { facts, .. } = state(&["fix it".into()], None, None, &output, 12_000) else {
            panic!("detailed state");
        };
        let transcript = &facts["transcript"];
        let (clipped, evidence) = transcript.split_once("[verification evidence").expect("evidence section");
        assert!(!clipped.contains("8 passed"), "the test run is in the clipped middle");
        assert!(evidence.contains("test result: ok. 8 passed"), "{evidence}");
        assert!(evidence.contains("937b741"), "commits are evidence");
        assert!(!evidence.contains("tool git {\"op\":\"status\"}"), "read-only git is not evidence");
        assert!(!evidence.contains("tool read"), "reads are not evidence");
    }

    fn case(questions: Vec<Question>) -> ResolvedCase {
        ResolvedCase {
            id: "case-a".into(),
            prompt: "What is 2+2?".into(),
            follow_ups: vec!["And doubled?".into()],
            tags: vec![],
            provider: None,
            model: None,
            timeout_seconds: 60,
            consensus: Consensus {
                runs: 1,
                required: 1,
            },
            permissions: Permissions::default(),
            approvals: ApprovalMode::Deny,
            mode: starkbot_core::SessionMode::Default,
            archive_session: true,
            expect: Expect::default(),
            questions,
            reference: None,
            reference_facts: Some("Latest commit abc1234: Fix login redirect".into()),
            setup: None,
        }
    }

    /// A local System One stand-in answering `correct` 0.92 and `overclaimed` 0.4;
    /// returns the config pointing at it and every request body it received.
    async fn jev_stub() -> (JevConfig, Arc<Mutex<Vec<Value>>>) {
        let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let captured = seen.clone();
        let app = Router::new().route(
            "/v1/systemone",
            post(move |Json(body): Json<Value>| {
                let captured = captured.clone();
                async move {
                    captured.lock().unwrap().push(body);
                    Json(json!({"model":"jev-test","answers":{
                        "correct":{"type":"noul","noul":0.92},
                        "overclaimed":{"type":"noul","noul":0.4}
                    },"usage":{"input_tokens":300,"output_tokens":9}}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let config = JevConfig {
            endpoint: Some(format!("http://{address}/v1/systemone")),
            ..JevConfig::default()
        };
        (config, seen)
    }

    fn request<'a>(output: &'a AgentOutput) -> JudgeRequest<'a> {
        JudgeRequest {
            rubric: "case-a",
            user_message: "What is 2+2?",
            output,
            threshold: 1.0,
        }
    }

    /// Real HTTP round trip through the jev client against a local System One stand-in.
    #[tokio::test]
    async fn judges_one_request_per_attempt_and_records_structured_answers() {
        let (config, seen) = jev_stub().await;
        let ledger = Arc::new(Ledger::default());
        ledger.record("case-a", crate::bot_agent::empty_attempt(1));
        let judge = JevJudge::new(
            &config,
            "test-key",
            &[case(vec![
                noul("correct", Some(0.8), None),
                noul("overclaimed", None, Some(0.3)),
            ])],
            ledger.clone(),
        )
        .unwrap();
        let output = AgentOutput {
            final_text: "4, doubled is 8".into(),
            turns: vec![Turn {
                index: 0,
                output_text: Some("4".into()),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "todo".into(),
                    arguments: json!({"op":"view"}),
                }],
                tool_results: vec![json!({"tool_call_id":"c1","result":{"content":"ok"}})],
                stop_reason: None,
                duration: Duration::ZERO,
            }],
            ..AgentOutput::default()
        };
        let verdict = judge.score(request(&output)).await.unwrap();
        assert!(
            (verdict.score - 0.5).abs() < 1e-9,
            "one of two questions passed"
        );
        assert!(verdict.reason.contains("overclaimed=0.40 FAIL"));

        let bodies = seen.lock().unwrap();
        assert_eq!(bodies.len(), 1, "all questions share one request");
        let body = &bodies[0];
        assert_eq!(body["questions"]["correct"]["type"], "noul");
        assert_eq!(body["state"]["text"], "4, doubled is 8");
        let task = body["state"]["facts"]["task"].as_str().unwrap();
        assert!(task.contains("User message 2: And doubled?"));
        assert!(
            body["state"]["facts"]["transcript"]
                .as_str()
                .unwrap()
                .contains("tool todo")
        );
        assert_eq!(
            body["state"]["facts"]["reference"], "Latest commit abc1234: Fix login redirect",
            "ground truth reaches the judge"
        );

        let records = ledger.snapshot("case-a");
        let judgment = records[0].judgment.as_ref().unwrap();
        assert!(!judgment.passed);
        assert_eq!(judgment.input_tokens, 300);
        assert_eq!(judgment.questions[1].requirement, "<= 0.30");
    }

    /// The attempt's setup stdout fills the prompt Jev sees and arrives as
    /// `facts.setup`; an `after_attempt` reference runs at grading time, and its
    /// failure fails grading instead of grading without ground truth.
    #[tokio::test]
    async fn setup_facts_and_after_attempt_reference_reach_jev() {
        let (config, seen) = jev_stub().await;
        let mut templated = case(vec![noul("correct", Some(0.8), None)]);
        templated.prompt = "Review PR #{{setup.review_pr}}".into();
        templated.reference_facts = None;
        templated.reference = Some(Reference {
            text: Some("Posted reviews on PR {{setup.review_pr}}:".into()),
            command: vec!["printf".into(), "%s by starkbot".into(), "COMMENT on #{{setup.review_pr}}".into()],
            after_attempt: true,
        });
        templated.setup = Some(crate::suite_config::Setup {
            command: vec!["unused-by-the-judge".into()],
        });
        let ledger = Arc::new(Ledger::default());
        let mut attempt = crate::bot_agent::empty_attempt(1);
        attempt.setup = Some("app_main=abc\nreview_pr=7".into());
        ledger.record("case-a", attempt);
        let judge = JevJudge::new(&config, "test-key", &[templated.clone()], ledger.clone()).unwrap();
        let output = AgentOutput {
            final_text: "Left two comments.".into(),
            ..AgentOutput::default()
        };
        judge.score(request(&output)).await.unwrap();

        let facts = seen.lock().unwrap()[0]["state"]["facts"].clone();
        assert!(
            facts["task"]
                .as_str()
                .unwrap()
                .contains("User message 1: Review PR #7"),
            "{facts}"
        );
        assert_eq!(facts["setup"], "app_main=abc\nreview_pr=7");
        assert_eq!(facts["reference"], "Posted reviews on PR 7:\n\nCOMMENT on #7 by starkbot");
        let judgment = ledger.snapshot("case-a")[0].judgment.clone().unwrap();
        assert_eq!(
            judgment.reference.as_deref(),
            Some("Posted reviews on PR 7:\n\nCOMMENT on #7 by starkbot")
        );

        templated.reference.as_mut().unwrap().command =
            vec!["sh".into(), "-c".into(), "echo 'gh: not found' >&2; exit 4".into()];
        let failing = JevJudge::new(&config, "test-key", &[templated], ledger.clone()).unwrap();
        assert!(failing.score(request(&output)).await.is_err());
        assert_eq!(seen.lock().unwrap().len(), 1, "no grading without ground truth");
        let error = ledger.snapshot("case-a")[0].judge_error.clone().unwrap();
        assert!(error.contains("gh: not found"), "{error}");
    }
}
