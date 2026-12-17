//! Build a deterministic CI repair task from a GitHub CI failure event or `CiFailure` input.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{check_expected_head, repo_slug, short_sha, slug_component, validate_head_sha, validate_repo};
use crate::core::prompts::truncate_chars;
use crate::core::task::{Task, TaskKind};
use crate::error::{AgentError, Result};

/// Maximum characters of failing CI log included in a task body and prompt.
pub const MAX_FAILURE_LOG_CHARS: usize = 12_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiFailure {
    /// Workflow name (or check-run name for `check_run` events).
    pub workflow: String,
    #[serde(default)]
    pub job: Option<String>,
    pub conclusion: String,
    pub head_sha: String,
    #[serde(default)]
    pub head_ref: Option<String>,
    #[serde(default)]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub pull_request: Option<u64>,
    #[serde(default)]
    pub run_id: Option<u64>,
    #[serde(default)]
    pub run_attempt: Option<u32>,
    #[serde(default)]
    pub html_url: Option<String>,
    #[serde(default)]
    pub failed_checks: Vec<String>,
    #[serde(default)]
    pub log_excerpt: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiTaskOptions {
    #[serde(default)]
    pub seed: u64,
    #[serde(default)]
    pub priority: Option<u8>,
    /// Reject the task when the failure head no longer matches this SHA.
    #[serde(default)]
    pub expected_head_sha: Option<String>,
    /// Reject the task when the event does not refer to this pull request.
    #[serde(default)]
    pub expected_pr_number: Option<u64>,
}

impl CiFailure {
    /// Parse a GitHub `workflow_run` or `check_run` event payload.
    pub fn from_event(event_name: &str, repo: &str, event: &Value) -> Result<Self> {
        match event_name {
            "workflow_run" => Self::from_workflow_run_event(repo, event),
            "check_run" => Self::from_check_run_event(repo, event),
            other => Err(AgentError::Contract(format!(
                "unsupported CI event `{other}`; expected `workflow_run` or `check_run`"
            ))),
        }
    }

    pub fn from_workflow_run_event(repo: &str, event: &Value) -> Result<Self> {
        validate_event_repo(repo, event)?;
        let run = event
            .get("workflow_run")
            .ok_or_else(|| AgentError::Contract("workflow_run event has no `workflow_run`".to_owned()))?;
        let workflow = required_string(run, "name")?;
        let conclusion = required_string(run, "conclusion")?;
        let head_sha = required_string(run, "head_sha")?;
        let pull_request = run
            .get("pull_requests")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(|item| item.get("number"))
            .and_then(Value::as_u64);
        Ok(Self {
            workflow,
            job: None,
            conclusion,
            head_sha,
            head_ref: optional_string(run, "head_branch"),
            base_ref: None,
            pull_request,
            run_id: run.get("id").and_then(Value::as_u64),
            run_attempt: run
                .get("run_attempt")
                .and_then(Value::as_u64)
                .and_then(|attempt| u32::try_from(attempt).ok()),
            html_url: optional_string(run, "html_url"),
            failed_checks: Vec::new(),
            log_excerpt: String::new(),
        })
    }

    pub fn from_check_run_event(repo: &str, event: &Value) -> Result<Self> {
        validate_event_repo(repo, event)?;
        let check = event
            .get("check_run")
            .ok_or_else(|| AgentError::Contract("check_run event has no `check_run`".to_owned()))?;
        let name = required_string(check, "name")?;
        let conclusion = required_string(check, "conclusion")?;
        let head_sha = required_string(check, "head_sha")?;
        let pull_request = check
            .get("pull_requests")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .and_then(|item| item.get("number"))
            .and_then(Value::as_u64);
        let head_ref = check
            .get("check_suite")
            .and_then(|suite| suite.get("head_branch"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(Self {
            workflow: name,
            job: optional_string(check, "name"),
            conclusion,
            head_sha,
            head_ref,
            base_ref: None,
            pull_request,
            run_id: check.get("id").and_then(Value::as_u64),
            run_attempt: None,
            html_url: optional_string(check, "html_url"),
            failed_checks: Vec::new(),
            log_excerpt: String::new(),
        })
    }

    /// Replace the failure log with the provided text (bounded when the task is built).
    #[must_use]
    pub fn with_log(mut self, log: &str) -> Self {
        log.clone_into(&mut self.log_excerpt);
        self
    }
}

fn validate_event_repo(repo: &str, event: &Value) -> Result<()> {
    if let Some(full_name) = event
        .get("repository")
        .and_then(|repository| repository.get("full_name"))
        .and_then(Value::as_str)
        && full_name != repo
    {
        return Err(AgentError::Contract(format!(
            "event repository `{full_name}` does not match requested repository `{repo}`"
        )));
    }
    Ok(())
}

fn required_string(value: &Value, field: &str) -> Result<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| AgentError::Contract(format!("event field `{field}` is missing or empty")))
}

fn optional_string(value: &Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Build a `ci_repair` task from a failed workflow run or check run.
#[allow(clippy::too_many_lines)]
pub fn build_ci_repair_task(repo: &str, failure: &CiFailure, options: &CiTaskOptions) -> Result<Task> {
    validate_repo(repo)?;
    validate_head_sha(&failure.head_sha)?;
    check_expected_head(
        &failure.head_sha,
        options.expected_head_sha.as_deref(),
        "CI failure head",
    )?;
    if let Some(expected_pr) = options.expected_pr_number
        && failure.pull_request != Some(expected_pr)
    {
        return Err(AgentError::Contract(format!(
            "CI failure does not belong to expected PR #{expected_pr} (event has {:?})",
            failure.pull_request
        )));
    }
    if failure.workflow.trim().is_empty() {
        return Err(AgentError::Contract(
            "CI failure workflow name must not be empty".to_owned(),
        ));
    }
    let conclusion = failure.conclusion.trim().to_ascii_lowercase();
    if !matches!(conclusion.as_str(), "failure" | "timed_out" | "startup_failure") {
        return Err(AgentError::Contract(format!(
            "CI conclusion `{}` is not repairable; expected failure, timed_out or startup_failure",
            failure.conclusion
        )));
    }
    if failure.pull_request == Some(0) {
        return Err(AgentError::Contract(
            "CI failure pull_request must be greater than zero".to_owned(),
        ));
    }
    let log_excerpt = truncate_chars(failure.log_excerpt.trim(), MAX_FAILURE_LOG_CHARS);
    let job_part = failure.job.as_deref().unwrap_or("workflow");
    let job_slug = slug_component(job_part, 24);
    let run_part = failure
        .run_id
        .map_or_else(|| "manual".to_owned(), |id| id.to_string());
    let id = format!(
        "ci-repair-{}-{}-{}-{}",
        repo_slug(repo),
        run_part,
        job_slug,
        short_sha(&failure.head_sha)
    );
    let failed_checks = failure.failed_checks.join(", ");
    let mut metadata = BTreeMap::from([
        ("repo".to_owned(), repo.to_owned()),
        ("workflow".to_owned(), failure.workflow.clone()),
        ("conclusion".to_owned(), conclusion.clone()),
        ("head_sha".to_owned(), failure.head_sha.clone()),
        ("source".to_owned(), "ci_failure".to_owned()),
    ]);
    if let Some(job) = &failure.job {
        metadata.insert("job".to_owned(), job.clone());
    }
    if let Some(head_ref) = &failure.head_ref {
        metadata.insert("head_ref".to_owned(), head_ref.clone());
    }
    if let Some(base_ref) = &failure.base_ref {
        metadata.insert("base_ref".to_owned(), base_ref.clone());
    }
    if let Some(pull_request) = failure.pull_request {
        metadata.insert("pr_number".to_owned(), pull_request.to_string());
    }
    if let Some(run_id) = failure.run_id {
        metadata.insert("run_id".to_owned(), run_id.to_string());
    }
    if let Some(run_attempt) = failure.run_attempt {
        metadata.insert("run_attempt".to_owned(), run_attempt.to_string());
    }
    if let Some(html_url) = &failure.html_url {
        metadata.insert("html_url".to_owned(), html_url.clone());
    }
    if !failed_checks.is_empty() {
        metadata.insert("failed_checks".to_owned(), failed_checks.clone());
    }
    let subject = failure.pull_request.map_or_else(
        || failure.run_id.map(|id| format!("run:{id}")),
        |number| Some(format!("pr:{number}")),
    );
    let title = format!(
        "CI repair: {} ({}) at {}",
        failure.workflow.trim(),
        job_part,
        short_sha(&failure.head_sha)
    );
    let body = format!(
        "Repository: {repo}\nWorkflow: {}\nJob: {}\nConclusion: {}\nRun: {}\nHead: {} @ {}\nBase: {}\nPull request: {}\nFailed checks: {}\nURL: {}\n\nFailure log excerpt (truncated):\n<failure_log>\n{}\n</failure_log>",
        failure.workflow.trim(),
        job_part,
        conclusion,
        failure
            .run_id
            .map_or_else(|| "(none)".to_owned(), |id| format!("#{id}")),
        failure.head_ref.as_deref().unwrap_or("(unknown)"),
        failure.head_sha,
        failure.base_ref.as_deref().unwrap_or("(unknown)"),
        failure
            .pull_request
            .map_or_else(|| "(none)".to_owned(), |number| format!("#{number}")),
        if failed_checks.is_empty() {
            "(unknown)"
        } else {
            failed_checks.as_str()
        },
        failure.html_url.as_deref().unwrap_or("(none)"),
        if log_excerpt.is_empty() {
            "(no log excerpt provided)"
        } else {
            log_excerpt.as_str()
        }
    );
    Ok(Task {
        id,
        kind: TaskKind::CiRepair,
        title,
        body,
        subject,
        priority: options.priority,
        metadata,
        seed: options.seed,
    })
}

#[cfg(test)]
mod tests {
    use super::{CiFailure, CiTaskOptions, MAX_FAILURE_LOG_CHARS, build_ci_repair_task};
    use crate::core::task::TaskKind;
    use serde_json::json;

    fn failure() -> CiFailure {
        CiFailure {
            workflow: "CI".to_owned(),
            job: Some("Lint / Clippy".to_owned()),
            conclusion: "failure".to_owned(),
            head_sha: "a".repeat(40),
            head_ref: Some("fix/engine".to_owned()),
            base_ref: Some("main".to_owned()),
            pull_request: Some(42),
            run_id: Some(9001),
            run_attempt: Some(2),
            html_url: Some("https://github.com/o/r/actions/runs/9001".to_owned()),
            failed_checks: vec!["clippy".to_owned(), "rustfmt".to_owned()],
            log_excerpt: "error: unused variable".to_owned(),
        }
    }

    #[test]
    fn builds_ci_repair_task_with_bounded_log_and_metadata() {
        let mut long = failure();
        long.log_excerpt = "e".repeat(MAX_FAILURE_LOG_CHARS + 500);
        let task = build_ci_repair_task(
            "fission-systems/Fission",
            &long,
            &CiTaskOptions {
                seed: 5,
                priority: Some(99),
                expected_head_sha: None,
                expected_pr_number: None,
            },
        )
        .expect("task");
        assert_eq!(task.kind, TaskKind::CiRepair);
        assert_eq!(
            task.id,
            format!(
                "ci-repair-fission-systems-fission-9001-lint-clippy-{}",
                "a".repeat(12)
            )
        );
        assert_eq!(task.subject.as_deref(), Some("pr:42"));
        assert_eq!(task.seed, 5);
        assert_eq!(task.priority, Some(99));
        assert_eq!(task.metadata["repo"], "fission-systems/Fission");
        assert_eq!(task.metadata["pr_number"], "42");
        assert_eq!(task.metadata["run_id"], "9001");
        assert_eq!(task.metadata["job"], "Lint / Clippy");
        assert_eq!(task.metadata["failed_checks"], "clippy, rustfmt");
        assert!(task.body.contains("output truncated"));
        assert!(task.body.chars().count() < 15_000);
        assert!(task.body.contains("<failure_log>"));
    }

    #[test]
    fn parses_workflow_run_and_check_run_events() {
        let event = json!({
            "repository": {"full_name": "o/r"},
            "workflow_run": {
                "id": 9001,
                "name": "CI",
                "conclusion": "failure",
                "head_sha": "a".repeat(40),
                "head_branch": "fix/engine",
                "run_attempt": 2,
                "html_url": "https://github.com/o/r/actions/runs/9001",
                "pull_requests": [{"number": 42}]
            }
        });
        let parsed = CiFailure::from_event("workflow_run", "o/r", &event).expect("workflow");
        assert_eq!(parsed.workflow, "CI");
        assert_eq!(parsed.pull_request, Some(42));
        assert_eq!(parsed.head_ref.as_deref(), Some("fix/engine"));
        assert_eq!(parsed.run_id, Some(9001));

        let check = json!({
            "repository": {"full_name": "o/r"},
            "check_run": {
                "id": 55,
                "name": "clippy",
                "conclusion": "timed_out",
                "head_sha": "b".repeat(40),
                "html_url": "https://github.com/o/r/runs/55",
                "check_suite": {"head_branch": "fix/lint"},
                "pull_requests": [{"number": 7}]
            }
        });
        let parsed = CiFailure::from_event("check_run", "o/r", &check).expect("check");
        assert_eq!(parsed.workflow, "clippy");
        assert_eq!(parsed.conclusion, "timed_out");
        assert_eq!(parsed.pull_request, Some(7));
        assert_eq!(parsed.head_ref.as_deref(), Some("fix/lint"));

        assert!(CiFailure::from_event("push", "o/r", &event).is_err());
        assert!(CiFailure::from_event("workflow_run", "other/repo", &event).is_err());
    }

    #[test]
    fn rejects_success_stale_and_missing_fields() {
        let mut success = failure();
        success.conclusion = "success".to_owned();
        let error = build_ci_repair_task("o/r", &success, &CiTaskOptions::default())
            .expect_err("success not repairable");
        assert!(error.to_string().contains("not repairable"));

        let stale = build_ci_repair_task(
            "o/r",
            &failure(),
            &CiTaskOptions {
                expected_head_sha: Some("f".repeat(40)),
                ..CiTaskOptions::default()
            },
        )
        .expect_err("stale");
        assert!(stale.to_string().contains("stale CI failure head"));

        let wrong_pr = build_ci_repair_task(
            "o/r",
            &failure(),
            &CiTaskOptions {
                expected_pr_number: Some(99),
                ..CiTaskOptions::default()
            },
        )
        .expect_err("wrong PR");
        assert!(wrong_pr.to_string().contains("expected PR #99"));

        let mut bad = failure();
        bad.head_sha = "short".to_owned();
        assert!(build_ci_repair_task("o/r", &bad, &CiTaskOptions::default()).is_err());

        let bad_event = json!({"repository": {"full_name": "o/r"}, "workflow_run": {"name": "CI"}});
        assert!(CiFailure::from_workflow_run_event("o/r", &bad_event).is_err());
    }
}
