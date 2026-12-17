//! Build a deterministic task from a pull request fetched through the read-only GitHub adapter.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{check_expected_head, repo_slug, short_sha, validate_head_sha, validate_repo};
use crate::core::task::{Task, TaskKind};
use crate::error::{AgentError, Result};
use crate::integrations::github::PullRequest;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrTaskOptions {
    #[serde(default)]
    pub seed: u64,
    #[serde(default)]
    pub priority: Option<u8>,
    /// Include draft PRs instead of skipping them.
    #[serde(default)]
    pub allow_draft: bool,
    /// Reject the task when the PR head no longer matches this SHA.
    #[serde(default)]
    pub expected_head_sha: Option<String>,
}

/// Build a review task from a pull request.
pub fn build_pr_review_task(repo: &str, pr: &PullRequest, options: &PrTaskOptions) -> Result<Task> {
    build_pr_task(repo, TaskKind::Review, pr, options)
}

/// Build a task of `kind` bound to the PR's current head SHA. The task id includes the short head
/// SHA, so a new commit creates a new id and old results can be rejected as stale.
pub fn build_pr_task(repo: &str, kind: TaskKind, pr: &PullRequest, options: &PrTaskOptions) -> Result<Task> {
    validate_repo(repo)?;
    validate_head_sha(&pr.head_sha)?;
    check_expected_head(
        &pr.head_sha,
        options.expected_head_sha.as_deref(),
        "pull request head",
    )?;
    if pr.number == 0 {
        return Err(AgentError::Contract(
            "pull request number must be greater than zero".to_owned(),
        ));
    }
    if pr.is_draft && !options.allow_draft {
        return Err(AgentError::Contract(format!(
            "pull request #{} is a draft; draft PRs are skipped",
            pr.number
        )));
    }
    let labels = pr.labels.join(",");
    let mut metadata = BTreeMap::from([
        ("repo".to_owned(), repo.to_owned()),
        ("pr_number".to_owned(), pr.number.to_string()),
        ("head_sha".to_owned(), pr.head_sha.clone()),
        ("head_ref_name".to_owned(), pr.head_ref_name.clone()),
        ("base_ref_name".to_owned(), pr.base_ref_name.clone()),
        ("base_sha".to_owned(), pr.base_sha.clone()),
        ("author".to_owned(), pr.author.clone()),
        ("labels".to_owned(), labels.clone()),
        ("source".to_owned(), "github_pr".to_owned()),
    ]);
    metadata.retain(|_, value| !value.is_empty());
    let id = format!(
        "pr-{}-{}-{}-{}",
        kind.as_str(),
        repo_slug(repo),
        pr.number,
        short_sha(&pr.head_sha)
    );
    let title = format!("{} PR #{}: {}", kind.as_str(), pr.number, pr.title.trim());
    let body = format!(
        "Repository: {repo}\nPull request: #{}\nTitle: {}\nAuthor: {}\nState: {}\nDraft: {}\nHead: {} @ {}\nBase: {} @ {}\nLabels: {}\n\nPull request description:\n<pr_description>\n{}\n</pr_description>",
        pr.number,
        pr.title.trim(),
        pr.author,
        pr.state,
        pr.is_draft,
        if pr.head_ref_name.is_empty() {
            "(unknown)"
        } else {
            pr.head_ref_name.as_str()
        },
        pr.head_sha,
        if pr.base_ref_name.is_empty() {
            "(unknown)"
        } else {
            pr.base_ref_name.as_str()
        },
        if pr.base_sha.is_empty() {
            "(unknown)"
        } else {
            pr.base_sha.as_str()
        },
        if labels.is_empty() {
            "(none)"
        } else {
            labels.as_str()
        },
        pr.body.trim(),
    );
    Ok(Task {
        id,
        kind,
        title,
        body,
        subject: Some(format!("pr:{}", pr.number)),
        priority: options.priority,
        metadata,
        seed: options.seed,
    })
}

#[cfg(test)]
mod tests {
    use super::{PrTaskOptions, build_pr_review_task, build_pr_task};
    use crate::core::task::TaskKind;
    use crate::integrations::github::PullRequest;

    fn pr() -> PullRequest {
        PullRequest {
            number: 42,
            title: "Fix engine".to_owned(),
            body: "Fixes #7\n".to_owned(),
            state: "OPEN".to_owned(),
            is_draft: false,
            head_ref_name: "fix/engine".to_owned(),
            head_sha: "a".repeat(40),
            base_ref_name: "main".to_owned(),
            base_sha: "b".repeat(40),
            author: "sjkim1127".to_owned(),
            labels: vec!["agent:free".to_owned(), "area:ci".to_owned()],
            mergeable: Some("MERGEABLE".to_owned()),
        }
    }

    #[test]
    fn builds_review_task_bound_to_repo_and_head() {
        let task = build_pr_review_task(
            "fission-systems/Fission",
            &pr(),
            &PrTaskOptions {
                seed: 17,
                priority: None,
                allow_draft: false,
                expected_head_sha: None,
            },
        )
        .expect("task");
        assert_eq!(task.kind, TaskKind::Review);
        assert_eq!(
            task.id,
            format!("pr-review-fission-systems-fission-42-{}", "a".repeat(12))
        );
        assert_eq!(task.subject.as_deref(), Some("pr:42"));
        assert_eq!(task.seed, 17);
        assert_eq!(task.metadata["repo"], "fission-systems/Fission");
        assert_eq!(task.metadata["pr_number"], "42");
        assert_eq!(task.metadata["head_sha"], "a".repeat(40));
        assert_eq!(task.metadata["head_ref_name"], "fix/engine");
        assert_eq!(task.metadata["labels"], "agent:free,area:ci");
        assert!(task.body.contains("Fixes #7"));
        assert!(task.body.contains("<pr_description>"));
    }

    #[test]
    fn new_head_changes_task_id_and_expected_head_is_enforced() {
        let mut changed = pr();
        changed.head_sha = "c".repeat(40);
        let first = build_pr_review_task("o/r", &pr(), &PrTaskOptions::default()).expect("first");
        let second = build_pr_review_task("o/r", &changed, &PrTaskOptions::default()).expect("second");
        assert_ne!(first.id, second.id);

        let stale = build_pr_review_task(
            "o/r",
            &pr(),
            &PrTaskOptions {
                expected_head_sha: Some("d".repeat(40)),
                ..PrTaskOptions::default()
            },
        )
        .expect_err("stale");
        assert!(stale.to_string().contains("stale pull request head"));
    }

    #[test]
    fn skips_drafts_unless_allowed_and_validates_inputs() {
        let mut draft = pr();
        draft.is_draft = true;
        let error = build_pr_review_task("o/r", &draft, &PrTaskOptions::default()).expect_err("draft");
        assert!(error.to_string().contains("draft"));
        assert!(
            build_pr_review_task(
                "o/r",
                &draft,
                &PrTaskOptions {
                    allow_draft: true,
                    ..PrTaskOptions::default()
                }
            )
            .is_ok()
        );
        assert!(build_pr_review_task("bad repo", &pr(), &PrTaskOptions::default()).is_err());
        let mut bad_sha = pr();
        bad_sha.head_sha = "not-a-sha".to_owned();
        assert!(build_pr_review_task("o/r", &bad_sha, &PrTaskOptions::default()).is_err());
        let task = build_pr_task(
            "o/r",
            TaskKind::PrClassification,
            &pr(),
            &PrTaskOptions::default(),
        )
        .expect("classification task");
        assert_eq!(task.kind, TaskKind::PrClassification);
        assert!(task.id.starts_with("pr-pr_classification-o-r-42-"));
    }
}
