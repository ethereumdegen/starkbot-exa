//! Spice `Judge` backed by Jev (TypeSafe System One). Each attempt is judged with
//! ONE request carrying all of the case's typed questions; every answer is
//! graded against its JSON pass rule and stored structurally in the ledger.
use crate::{
    ledger::{Judgment, Ledger, QuestionGrade},
    suite_config::{JevConfig, Question, ResolvedCase},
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
    messages: Vec<String>,
    questions: Vec<Question>,
    reference: Option<String>,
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
                        },
                    )
                })
                .collect(),
            max_transcript_chars: config.max_transcript_chars,
            ledger,
        })
    }

    async fn judge(&self, case: &JudgeCase, output: &AgentOutput) -> Result<Judgment> {
        let state = state(
            &case.messages,
            case.reference.as_deref(),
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
        match self.judge(case, req.output).await {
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

/// The state Jev reads. Question instructions may reference `text` (the final
/// answer) and `facts.task`, `facts.transcript`, `facts.tools_called`,
/// `facts.agent_error`, `facts.turns`, plus `facts.reference` when the case
/// defines ground truth.
pub fn state(
    messages: &[String],
    reference: Option<&str>,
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
            let _ = writeln!(
                transcript,
                "  tool {} {} -> {}",
                call.name,
                call.arguments,
                clip(&result, 2_000)
            );
        }
    }
    let tools = output.tool_names();
    let facts: BTreeMap<String, String> = [
        ("task", task),
        ("transcript", clip(&transcript, max_transcript_chars)),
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
        }
    }

    /// Real HTTP round trip through the jev client against a local System One stand-in.
    #[tokio::test]
    async fn judges_one_request_per_attempt_and_records_structured_answers() {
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
        let verdict = judge
            .score(JudgeRequest {
                rubric: "case-a",
                user_message: "What is 2+2?",
                output: &output,
                threshold: 1.0,
            })
            .await
            .unwrap();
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
}
