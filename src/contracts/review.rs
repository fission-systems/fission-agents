//! Structured review report contract.
//!
//! The model produces only [`ReviewAnalysis`] (summary, verdict and findings). Provenance fields
//! in [`ReviewReport`] come from the trusted task and are checked against the current PR head by
//! the publisher before any comment is posted.

use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::core::state::write_json_atomic;
use crate::core::task::{Task, TaskKind};
use crate::error::{AgentError, Result, io_err, json_err};
use crate::integrations::github::{PullRequest, defuse_mentions};

pub const REVIEW_SCHEMA_VERSION: u32 = 1;
pub const MAX_FINDINGS: usize = 100;
pub const MAX_SUMMARY_CHARS: usize = 8_000;
pub const MAX_FIELD_CHARS: usize = 4_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    High,
    Medium,
    Low,
}

impl Severity {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewVerdict {
    Approve,
    Comment,
    RequestChanges,
}

impl ReviewVerdict {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Comment => "comment",
            Self::RequestChanges => "request_changes",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    pub severity: Severity,
    pub title: String,
    pub file: String,
    #[serde(default)]
    pub line: Option<u64>,
    pub description: String,
    #[serde(default)]
    pub suggestion: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewAnalysis {
    pub summary: String,
    pub verdict: ReviewVerdict,
    #[serde(default)]
    pub findings: Vec<Finding>,
}

impl ReviewAnalysis {
    /// Parse the model's JSON output, accepting either a raw object or a fenced code block.
    pub fn parse_model_output(text: &str) -> Result<Self> {
        let candidates = json_candidates(text);
        if candidates.is_empty() {
            return Err(AgentError::Contract(
                "review output must contain a JSON object matching the review schema".to_owned(),
            ));
        }
        let mut last_error = None;
        for candidate in candidates {
            match serde_json::from_str::<Self>(&candidate) {
                Ok(analysis) => {
                    analysis.validate()?;
                    return Ok(analysis);
                }
                Err(error) => last_error = Some(error.to_string()),
            }
        }
        Err(AgentError::Contract(format!(
            "model output is not valid review JSON: {}",
            last_error.unwrap_or_else(|| "no JSON object found".to_owned())
        )))
    }

    pub fn validate(&self) -> Result<()> {
        validate_text_field("summary", &self.summary, MAX_SUMMARY_CHARS)?;
        if self.findings.len() > MAX_FINDINGS {
            return Err(AgentError::Contract(format!(
                "review has {} findings (at most {MAX_FINDINGS})",
                self.findings.len()
            )));
        }
        if self.verdict == ReviewVerdict::Approve && !self.findings.is_empty() {
            return Err(AgentError::Contract(
                "verdict `approve` requires no findings".to_owned(),
            ));
        }
        if self.verdict == ReviewVerdict::RequestChanges && self.findings.is_empty() {
            return Err(AgentError::Contract(
                "verdict `request_changes` requires at least one finding".to_owned(),
            ));
        }
        for (index, finding) in self.findings.iter().enumerate() {
            let label = format!("findings[{index}]");
            validate_text_field(&format!("{label}.title"), &finding.title, MAX_FIELD_CHARS)?;
            validate_text_field(
                &format!("{label}.description"),
                &finding.description,
                MAX_FIELD_CHARS,
            )?;
            validate_relative_path(&finding.file)?;
            if finding.line == Some(0) {
                return Err(AgentError::Contract(format!("{label}.line must be at least 1")));
            }
            if let Some(suggestion) = &finding.suggestion {
                validate_text_field(&format!("{label}.suggestion"), suggestion, MAX_FIELD_CHARS)?;
            }
        }
        Ok(())
    }
}

fn validate_text_field(name: &str, value: &str, max_chars: usize) -> Result<()> {
    if value.trim().is_empty() {
        return Err(AgentError::Contract(format!("{name} must not be empty")));
    }
    let count = value.chars().count();
    if count > max_chars {
        return Err(AgentError::Contract(format!(
            "{name} is {count} characters (at most {max_chars})"
        )));
    }
    Ok(())
}

fn validate_relative_path(path: &str) -> Result<()> {
    if path.trim().is_empty() {
        return Err(AgentError::Contract("finding file must not be empty".to_owned()));
    }
    let candidate = Path::new(path);
    if candidate.is_absolute()
        || path.starts_with('\\')
        || candidate
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(AgentError::Contract(format!(
            "finding file `{path}` must be a repository-relative path without `..`"
        )));
    }
    Ok(())
}

fn json_candidates(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    let mut candidates = Vec::new();
    if trimmed.starts_with('{') {
        candidates.push(trimmed.to_owned());
    }
    let mut in_fence = false;
    let mut fenced = String::new();
    for line in text.lines() {
        let line_trimmed = line.trim();
        if line_trimmed.starts_with("```") {
            if in_fence {
                let block = fenced.trim().to_owned();
                if block.starts_with('{') {
                    candidates.push(block);
                }
                fenced.clear();
                in_fence = false;
            } else {
                in_fence = true;
            }
            continue;
        }
        if in_fence {
            fenced.push_str(line);
            fenced.push('\n');
        }
    }
    if candidates.is_empty()
        && let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}'))
        && start < end
    {
        candidates.push(trimmed[start..=end].to_owned());
    }
    candidates
}

/// Trusted report envelope bound to one PR head SHA.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewReport {
    pub schema_version: u32,
    pub task_id: String,
    pub repo: String,
    pub pr_number: u64,
    pub head_sha: String,
    pub generated_at: u64,
    pub analysis: ReviewAnalysis,
}

impl ReviewReport {
    pub fn from_task(task: &Task, analysis: ReviewAnalysis, generated_at: u64) -> Result<Self> {
        if task.kind != TaskKind::Review {
            return Err(AgentError::Contract(format!(
                "review reports require a `review` task, got `{}`",
                task.kind
            )));
        }
        analysis.validate()?;
        let repo = required_metadata(task, "repo")?;
        let pr_number = required_metadata(task, "pr_number")?
            .parse::<u64>()
            .map_err(|_| AgentError::Contract("task metadata pr_number is not a number".to_owned()))?;
        if pr_number == 0 {
            return Err(AgentError::Contract(
                "task metadata pr_number must be greater than zero".to_owned(),
            ));
        }
        let head_sha = required_metadata(task, "head_sha")?;
        let report = Self {
            schema_version: REVIEW_SCHEMA_VERSION,
            task_id: task.id.clone(),
            repo,
            pr_number,
            head_sha,
            generated_at,
            analysis,
        };
        report.validate()?;
        Ok(report)
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != REVIEW_SCHEMA_VERSION {
            return Err(AgentError::Contract(format!(
                "unsupported review report schema version {}",
                self.schema_version
            )));
        }
        validate_text_field("task_id", &self.task_id, MAX_FIELD_CHARS)?;
        validate_text_field("repo", &self.repo, MAX_FIELD_CHARS)?;
        if self.pr_number == 0 {
            return Err(AgentError::Contract(
                "review report pr_number must be greater than zero".to_owned(),
            ));
        }
        validate_text_field("head_sha", &self.head_sha, 128)?;
        self.analysis.validate()
    }

    /// Refuse a report whose PR number or head SHA no longer matches the current PR.
    pub fn verify_pr_head(&self, pr: &PullRequest) -> Result<()> {
        self.validate()?;
        if pr.number != self.pr_number {
            return Err(AgentError::Contract(format!(
                "stale review report: report is for PR #{}, current target is PR #{}",
                self.pr_number, pr.number
            )));
        }
        if pr.head_sha != self.head_sha {
            return Err(AgentError::Contract(format!(
                "stale review report: PR #{} head is {}, report was generated for {}",
                pr.number, pr.head_sha, self.head_sha
            )));
        }
        Ok(())
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        write_json_atomic(path, self)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|source| io_err(path, source))?;
        let report: Self = serde_json::from_str(&text).map_err(|source| json_err(path, source))?;
        report.validate()?;
        Ok(report)
    }

    #[must_use]
    pub fn render_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "## Fission review — PR #{} ({})\n",
            self.pr_number,
            &self.head_sha[..self.head_sha.len().min(12)]
        );
        let _ = writeln!(out, "- Verdict: **{}**", self.analysis.verdict.as_str());
        let _ = writeln!(out, "- Task: `{}`", self.task_id);
        let _ = writeln!(out, "- Head: `{}`\n", self.head_sha);
        let _ = writeln!(out, "### Summary\n\n{}\n", self.analysis.summary.trim());
        if self.analysis.findings.is_empty() {
            out.push_str("### Findings\n\nNo actionable findings were reported.\n");
        } else {
            out.push_str("### Findings\n");
            for (index, finding) in self.analysis.findings.iter().enumerate() {
                let location = finding.line.map_or_else(
                    || format!("`{}`", finding.file),
                    |line| format!("`{}:{line}`", finding.file),
                );
                let _ = writeln!(
                    out,
                    "\n{}. **{} ({})** — {}\n\n{}\n",
                    index + 1,
                    finding.title.trim(),
                    finding.severity.as_str(),
                    location,
                    finding.description.trim()
                );
                if let Some(suggestion) = &finding.suggestion {
                    let _ = writeln!(out, "Suggestion: {}\n", suggestion.trim());
                }
            }
        }
        out.push_str(
            "\n_Advisory report generated from model output; deterministic checks remain authoritative._\n",
        );
        defuse_mentions(out.trim_end())
    }
}

fn required_metadata(task: &Task, key: &str) -> Result<String> {
    task.metadata
        .get(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AgentError::Contract(format!("review task `{}` is missing metadata `{key}`", task.id)))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{Finding, REVIEW_SCHEMA_VERSION, ReviewAnalysis, ReviewReport, ReviewVerdict, Severity};
    use crate::core::task::{Task, TaskKind};
    use crate::integrations::github::PullRequest;

    fn analysis(verdict: ReviewVerdict, findings: Vec<Finding>) -> ReviewAnalysis {
        ReviewAnalysis {
            summary: "Summary".to_owned(),
            verdict,
            findings,
        }
    }

    fn finding() -> Finding {
        Finding {
            severity: Severity::High,
            title: "Bug".to_owned(),
            file: "src/lib.rs".to_owned(),
            line: Some(10),
            description: "It fails".to_owned(),
            suggestion: Some("Fix it".to_owned()),
        }
    }

    fn pr(number: u64, head_sha: &str) -> PullRequest {
        PullRequest {
            number,
            title: "PR".to_owned(),
            body: String::new(),
            state: "OPEN".to_owned(),
            is_draft: false,
            head_ref_name: "branch".to_owned(),
            head_sha: head_sha.to_owned(),
            base_ref_name: "main".to_owned(),
            base_sha: String::new(),
            author: "author".to_owned(),
            labels: Vec::new(),
            mergeable: None,
        }
    }

    #[test]
    fn parses_raw_and_fenced_json() {
        let raw = r#"{"summary":"Looks fine","verdict":"approve","findings":[]}"#;
        let parsed = ReviewAnalysis::parse_model_output(raw).expect("raw");
        assert_eq!(parsed.verdict, ReviewVerdict::Approve);
        let fenced = format!("Here is the report:\n```json\n{raw}\n```\nDone.");
        let parsed = ReviewAnalysis::parse_model_output(&fenced).expect("fenced");
        assert_eq!(parsed.summary, "Looks fine");
        let prose = format!("prefix {raw} suffix");
        assert!(ReviewAnalysis::parse_model_output(&prose).is_ok());
    }

    #[test]
    fn rejects_invalid_schema_and_semantics() {
        assert!(ReviewAnalysis::parse_model_output("not json").is_err());
        assert!(
            ReviewAnalysis::parse_model_output(r#"{"summary":"x","verdict":"approve","extra":1}"#).is_err()
        );
        let bad_path = analysis(
            ReviewVerdict::Comment,
            vec![Finding {
                file: "../secret".to_owned(),
                ..finding()
            }],
        );
        assert!(bad_path.validate().is_err());
        assert!(
            analysis(ReviewVerdict::Approve, vec![finding()])
                .validate()
                .is_err()
        );
        assert!(
            analysis(ReviewVerdict::RequestChanges, Vec::new())
                .validate()
                .is_err()
        );
        assert!(
            analysis(ReviewVerdict::Comment, vec![finding()])
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn report_binds_trusted_provenance_and_checks_head() {
        let mut task = Task::new(TaskKind::Review, "pr-review-1", "title");
        task.metadata = BTreeMap::from([
            ("repo".to_owned(), "fission-systems/Fission".to_owned()),
            ("pr_number".to_owned(), "42".to_owned()),
            ("head_sha".to_owned(), "a".repeat(40)),
        ]);
        let report = ReviewReport::from_task(&task, analysis(ReviewVerdict::Comment, vec![finding()]), 100)
            .expect("report");
        assert_eq!(report.schema_version, REVIEW_SCHEMA_VERSION);
        assert_eq!(report.pr_number, 42);
        report.verify_pr_head(&pr(42, &"a".repeat(40))).expect("fresh");
        let stale = report
            .verify_pr_head(&pr(42, &"b".repeat(40)))
            .expect_err("stale");
        assert!(stale.to_string().contains("stale review report"));
        let wrong_pr = report
            .verify_pr_head(&pr(43, &"a".repeat(40)))
            .expect_err("wrong pr");
        assert!(wrong_pr.to_string().contains("stale review report"));
    }

    #[test]
    fn rejects_missing_metadata_and_wrong_kind() {
        let task = Task::new(TaskKind::Review, "t", "title");
        assert!(ReviewReport::from_task(&task, analysis(ReviewVerdict::Approve, Vec::new()), 0).is_err());
        let wrong = Task::new(TaskKind::CiRepair, "t", "title");
        assert!(ReviewReport::from_task(&wrong, analysis(ReviewVerdict::Approve, Vec::new()), 0).is_err());
    }

    #[test]
    fn markdown_defuses_mentions_and_round_trips_file() {
        let mut task = Task::new(TaskKind::Review, "pr-review-1", "title");
        task.metadata = BTreeMap::from([
            ("repo".to_owned(), "o/r".to_owned()),
            ("pr_number".to_owned(), "42".to_owned()),
            ("head_sha".to_owned(), "a".repeat(40)),
        ]);
        let report = ReviewReport::from_task(
            &task,
            analysis(
                ReviewVerdict::RequestChanges,
                vec![Finding {
                    title: "Ping @maintainer".to_owned(),
                    ..finding()
                }],
            ),
            100,
        )
        .expect("report");
        let markdown = report.render_markdown();
        assert!(markdown.contains("@\u{200b}maintainer"));
        assert!(markdown.contains("src/lib.rs:10"));
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("review.json");
        report.save(&path).expect("save");
        assert_eq!(ReviewReport::load(&path).expect("load"), report);
    }
}
