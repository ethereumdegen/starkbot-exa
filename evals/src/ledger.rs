//! Per-attempt evidence shared by the bot agent adapter and the Jev judge.
//! Spice keeps only the last attempt of a case; the ledger keeps every one,
//! with session links and structured Jev answers, for `results.json`.
use serde::Serialize;
use serde_json::Value;
use spice_framework::Usage;
use std::{collections::BTreeMap, sync::Mutex};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize)]
pub struct RunRecord {
    pub run_id: Uuid,
    pub status: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct QuestionGrade {
    pub id: String,
    pub kind: &'static str,
    /// Measured value in 0..=1: yes-probability, mass on passing options, or normalized level.
    pub value: f64,
    /// Human-readable pass rule, e.g. `>= 0.70`.
    pub requirement: String,
    pub passed: bool,
    /// The answer exactly as Jev returned it (choice, probabilities, legend, confidence).
    pub answer: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct Judgment {
    pub model: String,
    pub passed: bool,
    /// Fraction of questions passed.
    pub score: f64,
    pub questions: Vec<QuestionGrade>,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AttemptRecord {
    pub attempt: usize,
    pub session_id: Option<Uuid>,
    pub session_url: Option<String>,
    pub runs: Vec<RunRecord>,
    pub final_text: String,
    pub error: Option<String>,
    pub tools_called: Vec<String>,
    pub approvals: Vec<Value>,
    pub usage: Option<Usage>,
    pub duration_ms: u128,
    pub notes: Vec<String>,
    pub judgment: Option<Judgment>,
    pub judge_error: Option<String>,
}

#[derive(Default)]
pub struct Ledger {
    attempts: Mutex<BTreeMap<String, Vec<AttemptRecord>>>,
}

impl Ledger {
    /// Next 1-based attempt number for a case. Attempts of one case run sequentially.
    pub fn next_attempt(&self, case: &str) -> usize {
        let attempts = self.attempts.lock().unwrap_or_else(|e| e.into_inner());
        attempts.get(case).map_or(0, Vec::len) + 1
    }
    pub fn record(&self, case: &str, record: AttemptRecord) {
        let mut attempts = self.attempts.lock().unwrap_or_else(|e| e.into_inner());
        attempts.entry(case.to_owned()).or_default().push(record);
    }
    /// Attach a judge outcome to the case's latest attempt: Spice judges an
    /// attempt's output before starting that case's next attempt.
    pub fn judge(&self, case: &str, outcome: Result<Judgment, String>) {
        let mut attempts = self.attempts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = attempts.get_mut(case).and_then(|list| list.last_mut()) {
            match outcome {
                Ok(judgment) => last.judgment = Some(judgment),
                Err(error) => last.judge_error = Some(error),
            }
        }
    }
    pub fn take(&self, case: &str) -> Vec<AttemptRecord> {
        let mut attempts = self.attempts.lock().unwrap_or_else(|e| e.into_inner());
        attempts.remove(case).unwrap_or_default()
    }
}
