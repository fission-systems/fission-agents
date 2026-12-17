//! Verified patch artifact contract.
//!
//! A patch artifact binds a non-empty patch to the commit it was verified on, the task, the model
//! and every deterministic verification check. The trusted publisher must verify the artifact
//! against the current PR head SHA before applying or pushing it so stale results are never merged.

use std::fmt::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::core::engine::TaskReport;
use crate::core::state::write_json_atomic;
use crate::core::task::{Task, TaskKind};
use crate::core::telemetry::{CheckSummary, Outcome};
use crate::error::{AgentError, Result, io_err, json_err};
use crate::integrations::github::defuse_mentions;
use crate::integrations::verification::CheckResult;
use crate::integrations::worktree::Worktree;

pub const PATCH_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchArtifact {
    pub schema_version: u32,
    pub task_id: String,
    pub kind: TaskKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<u64>,
    /// Commit that the patch applies to (the worktree base).
    pub base_sha: String,
    /// PR head SHA the verification is bound to; equal to `base_sha` for PR tasks.
    pub source_head_sha: String,
    pub patch_sha256: String,
    pub patch_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub checks: Vec<CheckSummary>,
    pub created_at: u64,
}

impl PatchArtifact {
    /// Build a verified patch artifact from a completed run. Refuses tasks that did not run
    /// verification checks, did not complete, produced an empty patch, or ran against a worktree
    /// base that disagrees with the task's expected `head_sha`.
    pub fn from_report(
        task: &Task,
        report: &TaskReport,
        worktree: &Worktree,
        patch: &[u8],
        created_at: u64,
    ) -> Result<Self> {
        if report.outcome != Outcome::Completed {
            return Err(AgentError::Contract(format!(
                "cannot create patch artifact for outcome `{}`",
                report.outcome.as_str()
            )));
        }
        if patch.is_empty() {
            return Err(AgentError::Contract(
                "cannot create patch artifact from an empty patch".to_owned(),
            ));
        }
        if report.checks.is_empty() {
            return Err(AgentError::Contract(
                "cannot create a verified patch artifact without verification checks".to_owned(),
            ));
        }
        if let Some(failed) = report.checks.iter().find(|check| !check.passed) {
            return Err(AgentError::Contract(format!(
                "cannot create patch artifact: check `{}` did not pass",
                failed.name
            )));
        }
        let base_sha = worktree.base_sha().to_owned();
        let source_head_sha = match task.metadata.get("head_sha") {
            Some(head) if head != &base_sha => {
                return Err(AgentError::Contract(format!(
                    "stale checkout: worktree base is {base_sha}, task head_sha is {head}"
                )));
            }
            Some(head) => head.clone(),
            None => base_sha.clone(),
        };
        let pr_number =
            match task.metadata.get("pr_number") {
                Some(value) => Some(value.parse::<u64>().map_err(|_| {
                    AgentError::Contract("task metadata pr_number is not a number".to_owned())
                })?),
                None => None,
            };
        let artifact = Self {
            schema_version: PATCH_SCHEMA_VERSION,
            task_id: task.id.clone(),
            kind: task.kind,
            repo: task.metadata.get("repo").cloned(),
            pr_number,
            base_sha,
            source_head_sha,
            patch_sha256: sha256_hex(patch),
            patch_bytes: u64::try_from(patch.len()).unwrap_or(u64::MAX),
            model: report.model.clone(),
            checks: report.checks.iter().map(CheckResult::summary).collect(),
            created_at,
        };
        artifact.validate()?;
        Ok(artifact)
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != PATCH_SCHEMA_VERSION {
            return Err(AgentError::Contract(format!(
                "unsupported patch artifact schema version {}",
                self.schema_version
            )));
        }
        if self.task_id.trim().is_empty() {
            return Err(AgentError::Contract(
                "patch artifact task_id must not be empty".to_owned(),
            ));
        }
        if self.base_sha.trim().is_empty() || self.source_head_sha.trim().is_empty() {
            return Err(AgentError::Contract(
                "patch artifact base_sha and source_head_sha must not be empty".to_owned(),
            ));
        }
        if self.base_sha != self.source_head_sha {
            return Err(AgentError::Contract(format!(
                "patch artifact base_sha {} differs from source_head_sha {}",
                self.base_sha, self.source_head_sha
            )));
        }
        if self.patch_sha256.len() != 64
            || !self
                .patch_sha256
                .chars()
                .all(|character| character.is_ascii_hexdigit())
        {
            return Err(AgentError::Contract(
                "patch artifact patch_sha256 must be 64 hex characters".to_owned(),
            ));
        }
        if self.patch_bytes == 0 {
            return Err(AgentError::Contract(
                "patch artifact patch_bytes must be greater than zero".to_owned(),
            ));
        }
        if self.checks.is_empty() || self.checks.iter().any(|check| !check.passed) {
            return Err(AgentError::Contract(
                "patch artifact requires at least one passing verification check".to_owned(),
            ));
        }
        if let Some(pr_number) = self.pr_number
            && pr_number == 0
        {
            return Err(AgentError::Contract(
                "patch artifact pr_number must be greater than zero".to_owned(),
            ));
        }
        Ok(())
    }

    /// Verify that the patch bytes and the current head SHA still match the artifact.
    pub fn verify_patch(&self, patch: &[u8], current_head_sha: &str) -> Result<()> {
        self.validate()?;
        if current_head_sha != self.source_head_sha || current_head_sha != self.base_sha {
            return Err(AgentError::Contract(format!(
                "stale patch artifact: current head is {current_head_sha}, artifact was verified on {} (base {})",
                self.source_head_sha, self.base_sha
            )));
        }
        let actual_sha = sha256_hex(patch);
        if actual_sha != self.patch_sha256
            || u64::try_from(patch.len()).unwrap_or(u64::MAX) != self.patch_bytes
        {
            return Err(AgentError::Contract(format!(
                "patch bytes do not match artifact: expected sha256 {}, {} bytes; got sha256 {actual_sha}, {} bytes",
                self.patch_sha256,
                self.patch_bytes,
                patch.len()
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
        let artifact: Self = serde_json::from_str(&text).map_err(|source| json_err(path, source))?;
        artifact.validate()?;
        Ok(artifact)
    }

    #[must_use]
    pub fn render_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "## Fission verified patch\n\n- Task: `{}` ({})",
            self.task_id, self.kind
        );
        if let Some(repo) = &self.repo {
            let _ = writeln!(out, "- Repository: `{repo}`");
        }
        if let Some(pr_number) = self.pr_number {
            let _ = writeln!(out, "- Source PR: #{pr_number}");
        }
        let _ = writeln!(out, "- Verified on: `{}`", self.base_sha);
        if let Some(model) = &self.model {
            let _ = writeln!(out, "- Model: `{model}`");
        }
        let _ = writeln!(
            out,
            "- Patch: {} bytes, sha256 `{}`\n",
            self.patch_bytes, self.patch_sha256
        );
        out.push_str(
            "### Deterministic verification\n\n| check | passed | exit | seconds |\n|---|---|---|---|\n",
        );
        for check in &self.checks {
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {} |",
                check.name,
                check.passed,
                check
                    .exit_code
                    .map_or_else(|| "-".to_owned(), |code| code.to_string()),
                check.duration_seconds
            );
        }
        out.push_str(
            "\nThe publisher rechecks the current PR head SHA and patch digest before applying this patch.\n",
        );
        defuse_mentions(out.trim_end())
    }
}

#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
mod tests {
    use super::PatchArtifact;
    use crate::core::engine::TaskReport;
    use crate::core::task::{Task, TaskKind};
    use crate::core::telemetry::{AttemptRecord, Outcome};
    use crate::integrations::verification::CheckResult;
    use crate::integrations::worktree::WorktreeManager;
    use crate::providers::command::run_command;
    use std::collections::BTreeMap;
    use std::path::Path;

    fn git(dir: &Path, args: &[&str]) -> String {
        let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let output = run_command("git", &owned, &BTreeMap::new(), dir, None, 30).expect("git");
        assert!(output.success, "git failed: {}", output.stderr);
        output.stdout
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["config", "user.email", "tests@example.com"]);
        git(dir.path(), &["config", "user.name", "Tests"]);
        std::fs::write(dir.path().join("README.md"), "hello\n").expect("write");
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-q", "-m", "initial"]);
        dir
    }

    fn report(outcome: Outcome, passed: bool) -> TaskReport {
        TaskReport {
            task_id: "task-1".to_owned(),
            kind: TaskKind::CiRepair,
            outcome,
            model: Some("deepseek-v4.1-flash-free".to_owned()),
            started_at: 0,
            finished_at: 10,
            duration_seconds: 10,
            attempts: Vec::<AttemptRecord>::new(),
            checks: vec![CheckResult {
                name: "rustfmt".to_owned(),
                command: "cargo fmt".to_owned(),
                passed,
                exit_code: Some(i32::from(!passed)),
                timed_out: false,
                duration_seconds: 1,
                output_excerpt: String::new(),
            }],
            error: None,
            output: None,
        }
    }

    fn task(head_sha: Option<String>) -> Task {
        let mut task = Task::new(TaskKind::CiRepair, "task-1", "Fix CI");
        let mut metadata = BTreeMap::from([
            ("repo".to_owned(), "fission-systems/Fission".to_owned()),
            ("pr_number".to_owned(), "42".to_owned()),
        ]);
        if let Some(head) = head_sha {
            metadata.insert("head_sha".to_owned(), head);
        }
        task.metadata = metadata;
        task
    }

    #[test]
    fn binds_patch_to_head_and_checks_digest_and_bytes() {
        let repo = repo();
        let root = tempfile::tempdir().expect("root");
        let manager = WorktreeManager::new(repo.path(), root.path()).expect("manager");
        let worktree = manager.create("task-1", "HEAD").expect("worktree");
        let task = task(Some(worktree.base_sha().to_owned()));
        let patch_content = b"diff --git a/x b/x\n";
        let artifact = PatchArtifact::from_report(
            &task,
            &report(Outcome::Completed, true),
            &worktree,
            patch_content,
            100,
        )
        .expect("artifact");
        assert_eq!(artifact.source_head_sha, worktree.base_sha());
        artifact
            .verify_patch(patch_content, worktree.base_sha())
            .expect("fresh patch");
        let stale = artifact
            .verify_patch(patch_content, &"0".repeat(40))
            .expect_err("stale head");
        assert!(stale.to_string().contains("stale patch artifact"));
        let tampered = artifact
            .verify_patch(b"different patch", worktree.base_sha())
            .expect_err("tampered patch");
        assert!(tampered.to_string().contains("patch bytes do not match"));

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("patch.json");
        artifact.save(&path).expect("save");
        assert_eq!(PatchArtifact::load(&path).expect("load"), artifact);
        let markdown = artifact.render_markdown();
        assert!(markdown.contains("`rustfmt`"));
        assert!(markdown.contains("Verified on"));
    }

    #[test]
    fn refuses_failed_empty_or_stale_inputs() {
        let repo = repo();
        let root = tempfile::tempdir().expect("root");
        let manager = WorktreeManager::new(repo.path(), root.path()).expect("manager");
        let worktree = manager.create("task-1", "HEAD").expect("worktree");
        let matching = task(Some(worktree.base_sha().to_owned()));
        assert!(
            PatchArtifact::from_report(
                &matching,
                &report(Outcome::VerificationFailed, true),
                &worktree,
                b"patch",
                1
            )
            .is_err()
        );
        assert!(
            PatchArtifact::from_report(
                &matching,
                &report(Outcome::Completed, false),
                &worktree,
                b"patch",
                1
            )
            .is_err()
        );
        assert!(
            PatchArtifact::from_report(&matching, &report(Outcome::Completed, true), &worktree, b"", 1)
                .is_err()
        );
        let stale = task(Some("f".repeat(40)));
        let error =
            PatchArtifact::from_report(&stale, &report(Outcome::Completed, true), &worktree, b"patch", 1)
                .expect_err("stale task head");
        assert!(error.to_string().contains("stale checkout"));
        let no_checks = TaskReport {
            checks: Vec::new(),
            ..report(Outcome::Completed, true)
        };
        assert!(PatchArtifact::from_report(&matching, &no_checks, &worktree, b"patch", 1).is_err());
    }
}
