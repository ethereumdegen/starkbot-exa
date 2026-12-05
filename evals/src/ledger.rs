//! Per-attempt evidence shared by the bot agent adapter and the Jev judge.
//! Spice keeps only the last attempt of a case; the ledger keeps every one,
//! with session links and structured Jev answers, for `results.json` and the
//! live eval-run upload.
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
    /// Ground truth fetched for this attempt by an `after_attempt` reference.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AttemptRecord {
    pub attempt: usize,
    /// Stdout of the case's setup command for this attempt (`facts.setup`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setup: Option<String>,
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
    /// Signalled after every recorded attempt and judge outcome (live uploads).
    changed: tokio::sync::Notify,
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
        drop(attempts);
        self.changed.notify_one();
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
        drop(attempts);
        self.changed.notify_one();
    }
    /// Every attempt of a case so far; the ledger keeps them.
    pub fn snapshot(&self, case: &str) -> Vec<AttemptRecord> {
        let attempts = self.attempts.lock().unwrap_or_else(|e| e.into_inner());
        attempts.get(case).cloned().unwrap_or_default()
    }
    /// Resolves after the next change; changes made while nobody waits are
    /// coalesced into one wake-up.
    pub async fn changed(&self) {
        self.changed.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn snapshots_keep_attempts_and_changes_wake_waiters() {
        let ledger = Ledger::default();
        ledger.record("a", crate::bot_agent::empty_attempt(1));
        ledger.judge("a", Err("jev down".into()));
        // Both changes happened without a waiter: one coalesced wake-up.
        tokio::time::timeout(std::time::Duration::from_secs(1), ledger.changed())
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), ledger.changed())
                .await
                .is_err()
        );
        for _ in 0..2 {
            let attempts = ledger.snapshot("a");
            assert_eq!(attempts.len(), 1);
            assert_eq!(attempts[0].judge_error.as_deref(), Some("jev down"));
        }
        assert_eq!(ledger.next_attempt("a"), 2, "snapshots do not drain the ledger");
        assert!(ledger.snapshot("missing").is_empty());
    }
}
