//! Structured, privacy-preserving telemetry for task runs.
//!
//! A telemetry line holds task ids, model ids, class names, counts and timings only. Prompts,
//! model output and repository contents never enter the metrics file.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::task::TaskKind;
use super::time::utc_date;
use crate::error::{Result, io_err};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum FailureClass {
    Ok,
    RateLimited,
    ModelUnavailable,
    ProviderUnavailable,
    InfraFailure,
    CompilationError,
    VerificationFailed,
    NoChanges,
    PolicyViolation,
    BudgetExhausted,
    Timeout,
    Other,
}

impl FailureClass {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::RateLimited => "RATE_LIMITED",
            Self::ModelUnavailable => "MODEL_UNAVAILABLE",
            Self::ProviderUnavailable => "PROVIDER_UNAVAILABLE",
            Self::InfraFailure => "INFRA_FAILURE",
            Self::CompilationError => "COMPILATION_ERROR",
            Self::VerificationFailed => "VERIFICATION_FAILED",
            Self::NoChanges => "NO_CHANGES",
            Self::PolicyViolation => "POLICY_VIOLATION",
            Self::BudgetExhausted => "BUDGET_EXHAUSTED",
            Self::Timeout => "TIMEOUT",
            Self::Other => "OTHER",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [
            Self::Ok,
            Self::RateLimited,
            Self::ModelUnavailable,
            Self::ProviderUnavailable,
            Self::InfraFailure,
            Self::CompilationError,
            Self::VerificationFailed,
            Self::NoChanges,
            Self::PolicyViolation,
            Self::BudgetExhausted,
            Self::Timeout,
            Self::Other,
        ]
        .into_iter()
        .find(|class| class.as_str() == value.to_ascii_uppercase())
    }

    /// Task-stopping failure classes: infrastructure and shared budgets are never blamed on a model.
    #[must_use]
    pub const fn stops_task(self) -> bool {
        matches!(self, Self::InfraFailure | Self::BudgetExhausted)
    }

    /// Rate limits and provider outages exclude a model for this task and put it on cooldown,
    /// but another free model may still answer.
    #[must_use]
    pub const fn is_rate_or_outage(self) -> bool {
        matches!(self, Self::RateLimited | Self::ProviderUnavailable)
    }

    /// Failure classes that put the model on a router cooldown.
    #[must_use]
    pub const fn cools_model(self) -> bool {
        matches!(
            self,
            Self::RateLimited | Self::ModelUnavailable | Self::ProviderUnavailable | Self::Timeout
        )
    }

    /// Affects the whole provider rather than one model.
    #[must_use]
    pub const fn affects_provider(self) -> bool {
        matches!(self, Self::ProviderUnavailable | Self::InfraFailure)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Outcome {
    Completed,
    RateLimited,
    ProviderUnavailable,
    InfraFailure,
    BudgetExhausted,
    VerificationFailed,
    NoChanges,
    PolicyViolation,
    NoModelAvailable,
    Failed,
}

impl Outcome {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "COMPLETED",
            Self::RateLimited => "RATE_LIMITED",
            Self::ProviderUnavailable => "PROVIDER_UNAVAILABLE",
            Self::InfraFailure => "INFRA_FAILURE",
            Self::BudgetExhausted => "BUDGET_EXHAUSTED",
            Self::VerificationFailed => "VERIFICATION_FAILED",
            Self::NoChanges => "NO_CHANGES",
            Self::PolicyViolation => "POLICY_VIOLATION",
            Self::NoModelAvailable => "NO_MODEL_AVAILABLE",
            Self::Failed => "FAILED",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [
            Self::Completed,
            Self::RateLimited,
            Self::ProviderUnavailable,
            Self::InfraFailure,
            Self::BudgetExhausted,
            Self::VerificationFailed,
            Self::NoChanges,
            Self::PolicyViolation,
            Self::NoModelAvailable,
            Self::Failed,
        ]
        .into_iter()
        .find(|outcome| outcome.as_str() == value.to_ascii_uppercase())
    }

    #[must_use]
    pub const fn is_success(self) -> bool {
        matches!(self, Self::Completed)
    }

    /// Process exit status used by the CLI, mirroring Fission's existing free-model loop.
    #[must_use]
    pub const fn exit_code(self) -> i32 {
        match self {
            Self::Completed => 0,
            Self::RateLimited => 75,
            Self::ProviderUnavailable => 76,
            Self::InfraFailure => 77,
            Self::BudgetExhausted => 78,
            Self::VerificationFailed
            | Self::NoChanges
            | Self::PolicyViolation
            | Self::NoModelAvailable
            | Self::Failed => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Usage {
    #[serde(default)]
    pub llm_requests: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_in: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_out: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_reasoning: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<u64>,
}

impl Usage {
    pub fn merge(&mut self, other: Self) {
        self.llm_requests = self.llm_requests.saturating_add(other.llm_requests);
        self.tokens_in = add_optional(self.tokens_in, other.tokens_in);
        self.tokens_out = add_optional(self.tokens_out, other.tokens_out);
        self.tokens_reasoning = add_optional(self.tokens_reasoning, other.tokens_reasoning);
        self.cache_read = add_optional(self.cache_read, other.cache_read);
    }
}

fn add_optional(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Draft,
    Repair,
}

impl Stage {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Repair => "repair",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptRecord {
    pub n: u32,
    pub model: String,
    pub stage: Stage,
    pub seconds: u64,
    pub class: FailureClass,
    #[serde(flatten)]
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub status_codes: Vec<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSummary {
    pub name: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_seconds: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskMetrics {
    pub task_id: String,
    pub kind: TaskKind,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub started_at: u64,
    pub finished_at: u64,
    pub duration_seconds: u64,
    #[serde(default)]
    pub attempts: Vec<AttemptRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<CheckSummary>,
}

/// Append one telemetry record as a JSON line, creating parent directories as needed.
pub fn append_record(path: &Path, record: &TaskMetrics) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| io_err(parent, source))?;
    }
    let line = serde_json::to_string(record).map_err(|source| crate::error::json_err(path, source))?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|source| io_err(path, source))?;
    writeln!(file, "{line}").map_err(|source| io_err(path, source))
}

/// Read every valid telemetry line. Unknown or malformed lines are skipped so one bad record
/// never breaks a report; a missing file is an empty history.
pub fn read_records(path: &Path) -> Result<Vec<TaskMetrics>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(io_err(path, source)),
    };
    Ok(text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<TaskMetrics>(line).ok())
        .collect())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SummaryRow {
    pub day: String,
    pub model: String,
    pub runs: u32,
    pub invocations: u32,
    pub llm_requests: u32,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub tokens_reasoning: u64,
    pub cache_read: u64,
    pub rate_limited_attempts: u32,
    pub accepted: u32,
    pub mean_invocation_seconds: u64,
}

/// Aggregate records per UTC day and model. Missing token totals stay zero and never hide a
/// missing field on an individual attempt.
#[must_use]
pub fn summarize(records: &[TaskMetrics]) -> Vec<SummaryRow> {
    struct Acc {
        runs: u32,
        invocations: u32,
        llm_requests: u32,
        tokens_in: u64,
        tokens_out: u64,
        tokens_reasoning: u64,
        cache_read: u64,
        rate_limited: u32,
        accepted: u32,
        seconds: u64,
        seen_tasks: Vec<String>,
    }
    let mut rows: BTreeMap<(String, String), Acc> = BTreeMap::new();
    for record in records {
        let day = utc_date(record.finished_at);
        if record.attempts.is_empty() {
            let entry = rows.entry((day, "none".to_owned())).or_insert(Acc {
                runs: 0,
                invocations: 0,
                llm_requests: 0,
                tokens_in: 0,
                tokens_out: 0,
                tokens_reasoning: 0,
                cache_read: 0,
                rate_limited: 0,
                accepted: 0,
                seconds: 0,
                seen_tasks: Vec::new(),
            });
            if !entry.seen_tasks.contains(&record.task_id) {
                entry.runs += 1;
                entry.seen_tasks.push(record.task_id.clone());
            }
            continue;
        }
        for attempt in &record.attempts {
            let entry = rows.entry((day.clone(), attempt.model.clone())).or_insert(Acc {
                runs: 0,
                invocations: 0,
                llm_requests: 0,
                tokens_in: 0,
                tokens_out: 0,
                tokens_reasoning: 0,
                cache_read: 0,
                rate_limited: 0,
                accepted: 0,
                seconds: 0,
                seen_tasks: Vec::new(),
            });
            if !entry.seen_tasks.contains(&record.task_id) {
                entry.runs += 1;
                entry.seen_tasks.push(record.task_id.clone());
            }
            entry.invocations += 1;
            entry.llm_requests = entry.llm_requests.saturating_add(attempt.usage.llm_requests);
            entry.tokens_in = entry
                .tokens_in
                .saturating_add(attempt.usage.tokens_in.unwrap_or(0));
            entry.tokens_out = entry
                .tokens_out
                .saturating_add(attempt.usage.tokens_out.unwrap_or(0));
            entry.tokens_reasoning = entry
                .tokens_reasoning
                .saturating_add(attempt.usage.tokens_reasoning.unwrap_or(0));
            entry.cache_read = entry
                .cache_read
                .saturating_add(attempt.usage.cache_read.unwrap_or(0));
            entry.seconds = entry.seconds.saturating_add(attempt.seconds);
            if attempt.class == FailureClass::RateLimited {
                entry.rate_limited += 1;
            }
            if record.outcome.is_success() && record.model.as_deref() == Some(attempt.model.as_str()) {
                entry.accepted += 1;
            }
        }
    }
    rows.into_iter()
        .map(|((day, model), acc)| SummaryRow {
            day,
            model,
            runs: acc.runs,
            invocations: acc.invocations,
            llm_requests: acc.llm_requests,
            tokens_in: acc.tokens_in,
            tokens_out: acc.tokens_out,
            tokens_reasoning: acc.tokens_reasoning,
            cache_read: acc.cache_read,
            rate_limited_attempts: acc.rate_limited,
            accepted: acc.accepted,
            mean_invocation_seconds: if acc.invocations == 0 {
                0
            } else {
                acc.seconds / u64::from(acc.invocations)
            },
        })
        .collect()
}

/// Render a compact Markdown table for CLI output and job summaries.
#[must_use]
pub fn render_summary(rows: &[SummaryRow]) -> String {
    let mut out = String::from(
        "| day | model | runs | invocations | LLM requests | tokens in | out | reasoning | cache read | 429s | accepted | mean s/invocation |\n\
         |---|---|---|---|---|---|---|---|---|---|---|---|\n",
    );
    if rows.is_empty() {
        out.push_str("| - | none | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 |\n");
    }
    for row in rows {
        let _ = writeln!(
            out,
            "| {} | `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            row.day,
            row.model,
            row.runs,
            row.invocations,
            row.llm_requests,
            row.tokens_in,
            row.tokens_out,
            row.tokens_reasoning,
            row.cache_read,
            row.rate_limited_attempts,
            row.accepted,
            row.mean_invocation_seconds,
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::{
        AttemptRecord, CheckSummary, FailureClass, Outcome, Stage, TaskKind, TaskMetrics, Usage,
        render_summary, summarize,
    };

    fn record(task_id: &str, model: &str, outcome: Outcome, class: FailureClass) -> TaskMetrics {
        TaskMetrics {
            task_id: task_id.to_owned(),
            kind: TaskKind::CiRepair,
            outcome,
            model: Some(model.to_owned()),
            started_at: 0,
            finished_at: 0,
            duration_seconds: 10,
            attempts: vec![AttemptRecord {
                n: 1,
                model: model.to_owned(),
                stage: Stage::Draft,
                seconds: 10,
                class,
                usage: Usage {
                    llm_requests: 2,
                    tokens_in: Some(100),
                    tokens_out: Some(20),
                    tokens_reasoning: Some(5),
                    cache_read: Some(40),
                },
                status_codes: vec![429],
                retry_after: Some(30),
            }],
            checks: vec![CheckSummary {
                name: "fmt".to_owned(),
                passed: true,
                exit_code: Some(0),
                timed_out: false,
                duration_seconds: 1,
            }],
        }
    }

    #[test]
    fn class_and_outcome_wire_names_match_existing_metrics() {
        assert_eq!(FailureClass::RateLimited.as_str(), "RATE_LIMITED");
        assert_eq!(
            FailureClass::parse("RATE_LIMITED"),
            Some(FailureClass::RateLimited)
        );
        assert_eq!(Outcome::BudgetExhausted.exit_code(), 78);
        assert_eq!(Outcome::Completed.exit_code(), 0);
        assert!(FailureClass::RateLimited.is_rate_or_outage());
        assert!(!FailureClass::RateLimited.stops_task());
        assert!(FailureClass::InfraFailure.stops_task());
        assert!(FailureClass::RateLimited.cools_model());
        assert!(!FailureClass::NoChanges.cools_model());
        assert_eq!(
            Outcome::parse("VERIFICATION_FAILED"),
            Some(Outcome::VerificationFailed)
        );
    }

    #[test]
    fn summary_groups_by_day_and_model() {
        let records = vec![
            record("a", "deepseek", Outcome::Completed, FailureClass::Ok),
            record("b", "deepseek", Outcome::RateLimited, FailureClass::RateLimited),
            record("a", "deepseek", Outcome::Completed, FailureClass::Ok),
        ];
        let rows = summarize(&records);
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.day, "1970-01-01");
        assert_eq!(row.runs, 2);
        assert_eq!(row.invocations, 3);
        assert_eq!(row.llm_requests, 6);
        assert_eq!(row.tokens_in, 300);
        assert_eq!(row.rate_limited_attempts, 1);
        assert_eq!(row.accepted, 2);
        assert_eq!(row.mean_invocation_seconds, 10);
        assert!(render_summary(&rows).contains("`deepseek`"));
        assert!(render_summary(&[]).contains("| - | none |"));
    }

    #[test]
    fn telemetry_round_trip_skips_bad_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("metrics.jsonl");
        let metrics = record("a", "deepseek", Outcome::Completed, FailureClass::Ok);
        super::append_record(&path, &metrics).expect("append");
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open");
        writeln!(file, "not json").expect("write bad line");
        let loaded = super::read_records(&path).expect("read");
        assert_eq!(loaded, vec![metrics]);
        assert_eq!(
            super::read_records(&dir.path().join("missing.jsonl"))
                .expect("missing")
                .len(),
            0
        );
    }
}
