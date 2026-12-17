//! Git workspace inspection, edit policy checks and clean-baseline management.
//!
//! The engine requires a clean, committed checkout. That lets it reset between failed models
//! without ever discarding a human's uncommitted work.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use crate::core::policy::EditPolicy;
use crate::error::{AgentError, Result};
use crate::providers::command::run_command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    /// `None` for binary files (`-` in `git diff --numstat`).
    pub added: Option<u32>,
    pub deleted: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffSummary {
    pub files: Vec<FileChange>,
    /// Raw `git diff --cached --summary` lines, checked for mode and symlink changes.
    pub summary_lines: Vec<String>,
}

impl DiffSummary {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    #[must_use]
    pub fn total_changed_lines(&self) -> u32 {
        self.files
            .iter()
            .map(|file| file.added.unwrap_or(0).saturating_add(file.deleted.unwrap_or(0)))
            .sum()
    }

    /// Compact text used in repair prompts and reports.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = String::new();
        for file in &self.files {
            match (file.added, file.deleted) {
                (Some(added), Some(deleted)) => {
                    let _ = writeln!(out, "{} +{added} -{deleted}", file.path);
                }
                _ => {
                    let _ = writeln!(out, "{} (binary)", file.path);
                }
            }
        }
        for line in &self.summary_lines {
            if line.contains("mode change") || line.contains("120000") || line.contains("100755") {
                let _ = writeln!(out, "{line}");
            }
        }
        out.trim_end().to_owned()
    }
}

pub(crate) fn run_git(cwd: &Path, args: &[&str]) -> Result<crate::providers::command::CommandOutput> {
    let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    run_command("git", &owned, &BTreeMap::new(), cwd, None, 120)
        .map_err(|error| AgentError::Workspace(error.to_string()))
}

pub(crate) fn run_git_ok(cwd: &Path, args: &[&str]) -> Result<String> {
    let output = run_git(cwd, args)?;
    if !output.success {
        return Err(AgentError::Workspace(format!(
            "`git {}` failed: {}",
            args.join(" "),
            output.stderr.trim()
        )));
    }
    Ok(output.stdout)
}

/// Verify that `cwd` is a git work tree with a HEAD commit and no tracked or untracked changes.
pub fn ensure_clean_checkout(cwd: &Path) -> Result<()> {
    if !cwd.is_dir() {
        return Err(AgentError::Workspace(format!(
            "workspace `{}` is not a directory",
            cwd.display()
        )));
    }
    let inside = run_git_ok(cwd, &["rev-parse", "--is-inside-work-tree"])?;
    if inside.trim() != "true" {
        return Err(AgentError::Workspace(format!(
            "`{}` is not a git work tree",
            cwd.display()
        )));
    }
    if !run_git(cwd, &["rev-parse", "--verify", "HEAD"])?.success {
        return Err(AgentError::Workspace(format!(
            "`{}` has no HEAD commit to reset to",
            cwd.display()
        )));
    }
    if workspace_changed(cwd)? {
        return Err(AgentError::Workspace(format!(
            "`{}` has uncommitted changes; run the engine in a clean, isolated checkout",
            cwd.display()
        )));
    }
    Ok(())
}

/// Whether the working tree has staged, unstaged or untracked changes.
pub fn workspace_changed(cwd: &Path) -> Result<bool> {
    let status = run_git_ok(cwd, &["status", "--porcelain", "--untracked-files=all"])?;
    Ok(!status.trim().is_empty())
}

/// Stage all changes and summarise them. Staging makes untracked model-created files visible to
/// the edit policy and makes resetting between models deterministic.
pub fn inspect_changes(cwd: &Path) -> Result<DiffSummary> {
    run_git_ok(cwd, &["add", "-A"])?;
    let numstat = run_git_ok(cwd, &["diff", "--cached", "--numstat"])?;
    let mut files = Vec::new();
    for line in numstat.lines().filter(|line| !line.trim().is_empty()) {
        let mut parts = line.splitn(3, '\t');
        let added = parts.next().unwrap_or("");
        let deleted = parts.next().unwrap_or("");
        let path = parts.next().unwrap_or("").to_owned();
        if path.is_empty() {
            continue;
        }
        let parse = |value: &str| -> Option<u32> {
            if value == "-" {
                None
            } else {
                value.parse::<u32>().ok()
            }
        };
        let parsed_added = parse(added);
        let parsed_deleted = parse(deleted);
        let binary = added == "-" || deleted == "-";
        files.push(FileChange {
            path,
            added: if binary { None } else { parsed_added },
            deleted: if binary { None } else { parsed_deleted },
        });
    }
    let summary = run_git_ok(cwd, &["diff", "--cached", "--summary"])?;
    let summary_lines = summary
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_owned)
        .collect();
    Ok(DiffSummary { files, summary_lines })
}

/// Check the staged diff against an agent's edit policy. Returns human-readable problems; an
/// empty vector means the diff is allowed.
#[must_use]
pub fn check_edit_policy(diff: &DiffSummary, policy: &EditPolicy) -> Vec<String> {
    let mut problems = Vec::new();
    if diff.files.is_empty() {
        problems.push("no change".to_owned());
        return problems;
    }
    if let Some(max_files) = policy.max_files
        && u32::try_from(diff.files.len()).unwrap_or(u32::MAX) > max_files
    {
        problems.push(format!(
            "{} files changed (at most {max_files})",
            diff.files.len()
        ));
    }
    if let Some(max_lines) = policy.max_changed_lines
        && diff.total_changed_lines() > max_lines
    {
        problems.push(format!(
            "{} lines changed (at most {max_lines})",
            diff.total_changed_lines()
        ));
    }
    for line in &diff.summary_lines {
        if line.contains("mode change") || line.contains("120000") || line.contains("100755") {
            problems.push(format!("mode or symlink change: {}", line.trim()));
        }
    }
    for file in &diff.files {
        if file.added.is_none() || file.deleted.is_none() {
            problems.push(format!("{}: binary file", file.path));
            continue;
        }
        if !policy.allowed_paths.is_empty()
            && !policy
                .allowed_paths
                .iter()
                .any(|pattern| glob_match(pattern, &file.path))
        {
            problems.push(format!("{}: outside the allowed paths", file.path));
        }
        if policy
            .forbidden_paths
            .iter()
            .any(|pattern| glob_match(pattern, &file.path))
        {
            problems.push(format!("{}: forbidden path", file.path));
        }
    }
    problems
}

/// Restore the checkout to its clean HEAD state between models.
pub fn reset_to_head(cwd: &Path) -> Result<()> {
    run_git_ok(cwd, &["reset", "--hard", "HEAD"])?;
    run_git_ok(cwd, &["clean", "-fd"])?;
    Ok(())
}

/// Glob matching where `*` matches any sequence (including `/`) and `?` matches one character.
#[must_use]
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut dp = vec![vec![false; text.len() + 1]; pattern.len() + 1];
    dp[0][0] = true;
    for (i, &p) in pattern.iter().enumerate() {
        if p == '*' {
            dp[i + 1][0] = dp[i][0];
        }
    }
    for (i, &p) in pattern.iter().enumerate() {
        for (j, &t) in text.iter().enumerate() {
            dp[i + 1][j + 1] = match p {
                '*' => dp[i][j + 1] || dp[i + 1][j],
                '?' => dp[i][j],
                other => dp[i][j] && other == t,
            };
        }
    }
    dp[pattern.len()][text.len()]
}

#[cfg(test)]
mod tests {
    use super::{check_edit_policy, ensure_clean_checkout, glob_match, inspect_changes, reset_to_head};
    use crate::core::policy::EditPolicy;
    use crate::providers::command::run_command;
    use std::collections::BTreeMap;
    use std::path::Path;

    fn git(dir: &Path, args: &[&str]) {
        let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let output = run_command("git", &owned, &BTreeMap::new(), dir, None, 30).expect("git");
        assert!(output.success, "git {} failed: {}", args.join(" "), output.stderr);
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

    #[test]
    fn clean_checkout_passes_and_dirty_checkout_is_rejected() {
        let dir = repo();
        ensure_clean_checkout(dir.path()).expect("clean");
        std::fs::write(dir.path().join("extra.txt"), "x").expect("write");
        assert!(ensure_clean_checkout(dir.path()).is_err());
    }

    #[test]
    fn inspect_changes_reports_files_and_lines() {
        let dir = repo();
        std::fs::write(dir.path().join("README.md"), "hello\nworld\n").expect("write");
        std::fs::write(dir.path().join("docs.txt"), "new\n").expect("write");
        let diff = inspect_changes(dir.path()).expect("diff");
        assert_eq!(diff.files.len(), 2);
        assert_eq!(diff.total_changed_lines(), 2);
        assert!(diff.render().contains("README.md +1 -0"));
    }

    #[test]
    fn edit_policy_enforces_paths_limits_and_globs() {
        assert!(glob_match("docs/*", "docs/guide.md"));
        assert!(glob_match("*build.rs", "crates/a/build.rs"));
        assert!(glob_match("crates/*.rs", "crates/fission-core/src/lib.rs"));
        assert!(!glob_match("*.md", "crates/lib.rs"));

        let dir = repo();
        std::fs::create_dir_all(dir.path().join(".github/workflows")).expect("mkdir");
        std::fs::write(dir.path().join(".github/workflows/ci.yml"), "x").expect("write");
        let diff = inspect_changes(dir.path()).expect("diff");
        let policy = EditPolicy {
            allowed_paths: vec!["docs/*".to_owned(), "*.md".to_owned()],
            forbidden_paths: vec![".github/*".to_owned()],
            max_files: Some(1),
            max_changed_lines: Some(10),
        };
        let problems = check_edit_policy(&diff, &policy);
        assert!(
            problems
                .iter()
                .any(|problem| problem.contains("outside the allowed paths"))
        );
        assert!(problems.iter().any(|problem| problem.contains("forbidden path")));
    }

    #[test]
    fn reset_restores_head_and_removes_untracked_files() {
        let dir = repo();
        std::fs::write(dir.path().join("new.txt"), "untracked").expect("write");
        reset_to_head(dir.path()).expect("reset");
        assert!(!dir.path().join("new.txt").exists());
        ensure_clean_checkout(dir.path()).expect("clean again");
    }
}
