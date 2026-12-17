//! Small GitHub-facing helpers: target parsing, mention defusing and report rendering.
//!
//! Network calls stay in the workflow layer (`gh ...`); these pure functions keep the engine
//! deterministic and testable.

use std::fmt::Write as _;

use crate::core::telemetry::TaskMetrics;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitHubTarget {
    PullRequest(u64),
    Issue(u64),
}

impl GitHubTarget {
    /// Parse a task subject such as `pr:1234`, `pull/1234`, `issue:77` or `issue#77`.
    #[must_use]
    pub fn parse(subject: &str) -> Option<Self> {
        let trimmed = subject.trim();
        let lower = trimmed.to_ascii_lowercase();
        for prefix in ["pr:", "pr/", "pr#", "pull:", "pull/", "pull#"] {
            if let Some(rest) = lower.strip_prefix(prefix) {
                return rest.parse::<u64>().ok().filter(|n| *n > 0).map(Self::PullRequest);
            }
        }
        for prefix in ["issue:", "issue/", "issue#"] {
            if let Some(rest) = lower.strip_prefix(prefix) {
                return rest.parse::<u64>().ok().filter(|n| *n > 0).map(Self::Issue);
            }
        }
        None
    }

    /// Arguments for `gh` (without the program name) that post `body` to this target.
    #[must_use]
    pub fn comment_args(self, body: &str) -> Vec<String> {
        let (kind, number) = match self {
            Self::PullRequest(number) => ("pr", number),
            Self::Issue(number) => ("issue", number),
        };
        vec![
            kind.to_owned(),
            "comment".to_owned(),
            number.to_string(),
            "--body".to_owned(),
            body.to_owned(),
        ]
    }
}

/// Break `@-mentions` in model-generated text so posting it cannot ping users or teams.
#[must_use]
pub fn defuse_mentions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut previous: Option<char> = None;
    while let Some(c) = chars.next() {
        out.push(c);
        let mention_start = previous.is_none_or(|prev| !prev.is_ascii_alphanumeric());
        if c == '@'
            && mention_start
            && chars
                .peek()
                .is_some_and(|next| next.is_ascii_alphanumeric() || *next == '_' || *next == '-')
        {
            out.push('\u{200b}');
        }
        previous = Some(c);
    }
    out
}

/// Render a compact Markdown summary of safe telemetry fields for a job summary or PR comment.
#[must_use]
pub fn render_report_markdown(metrics: &TaskMetrics) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "### Fission agent task `{}` — `{}`\n",
        metrics.task_id,
        metrics.outcome.as_str()
    );
    let _ = writeln!(
        out,
        "- Kind: `{}`\n- Final model: `{}`\n- Duration: {}s\n",
        metrics.kind,
        metrics.model.as_deref().unwrap_or("none"),
        metrics.duration_seconds
    );
    if !metrics.attempts.is_empty() {
        out.push_str("| # | model | stage | seconds | class | LLM requests |\n|---|---|---|---|---|---|\n");
        for attempt in &metrics.attempts {
            let _ = writeln!(
                out,
                "| {} | `{}` | {} | {} | {} | {} |",
                attempt.n,
                attempt.model,
                attempt.stage.as_str(),
                attempt.seconds,
                attempt.class.as_str(),
                attempt.usage.llm_requests
            );
        }
        out.push('\n');
    }
    if !metrics.checks.is_empty() {
        out.push_str("| check | passed | exit | timed out | seconds |\n|---|---|---|---|---|\n");
        for check in &metrics.checks {
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {} | {} |",
                check.name,
                check.passed,
                check
                    .exit_code
                    .map_or_else(|| "-".to_owned(), |code| code.to_string()),
                check.timed_out,
                check.duration_seconds
            );
        }
    }
    defuse_mentions(out.trim_end())
}

#[cfg(test)]
mod tests {
    use super::{GitHubTarget, defuse_mentions};
    use crate::core::task::TaskKind;
    use crate::core::telemetry::{Outcome, TaskMetrics};

    #[test]
    fn parses_subjects() {
        assert_eq!(
            GitHubTarget::parse("pr:123"),
            Some(GitHubTarget::PullRequest(123))
        );
        assert_eq!(GitHubTarget::parse("pull/9"), Some(GitHubTarget::PullRequest(9)));
        assert_eq!(GitHubTarget::parse("issue:77"), Some(GitHubTarget::Issue(77)));
        assert_eq!(GitHubTarget::parse("pr:0"), None);
        assert_eq!(GitHubTarget::parse("commit:abc"), None);
    }

    #[test]
    fn builds_comment_args() {
        assert_eq!(
            GitHubTarget::PullRequest(5).comment_args("hi"),
            vec!["pr", "comment", "5", "--body", "hi"]
        );
        assert_eq!(
            GitHubTarget::Issue(6).comment_args("hi"),
            vec!["issue", "comment", "6", "--body", "hi"]
        );
    }

    #[test]
    fn defuses_mentions_but_not_email_punctuation() {
        assert_eq!(
            defuse_mentions("ping @sjkim1127 now"),
            "ping @\u{200b}sjkim1127 now"
        );
        assert_eq!(defuse_mentions("a@b"), "a@b");
        assert_eq!(defuse_mentions("email @."), "email @.");
    }

    #[test]
    fn renders_safe_report_markdown() {
        let metrics = TaskMetrics {
            task_id: "ci-1".to_owned(),
            kind: TaskKind::CiRepair,
            outcome: Outcome::Completed,
            model: Some("deepseek-v4.1-flash-free".to_owned()),
            started_at: 0,
            finished_at: 10,
            duration_seconds: 10,
            attempts: Vec::new(),
            checks: Vec::new(),
        };
        let markdown = super::render_report_markdown(&metrics);
        assert!(markdown.contains("`ci-1`"));
        assert!(markdown.contains("COMPLETED"));
        assert!(markdown.contains("`ci_repair`"));
    }
}
