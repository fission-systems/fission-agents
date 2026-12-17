//! Per-task isolated git worktrees.
//!
//! A task runs in a detached worktree created from a committed base. The main checkout is never
//! modified, a dirty main checkout is left alone, and failed attempts can be reset or discarded by
//! removing the worktree instead of touching a human's working tree.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{AgentError, Result, io_err};
use crate::integrations::workspace::{run_git, run_git_ok, workspace_changed};

static WORKTREE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct WorktreeManager {
    repo: PathBuf,
    root: PathBuf,
}

impl WorktreeManager {
    /// Prepare a manager for `repo`. Worktrees are created under `root`, which must be outside the
    /// repository. The repository may be dirty; only committed objects are checked out.
    pub fn new(repo: impl Into<PathBuf>, root: impl Into<PathBuf>) -> Result<Self> {
        let repo = repo.into();
        let root = root.into();
        if !repo.is_dir() {
            return Err(AgentError::Workspace(format!(
                "repository `{}` is not a directory",
                repo.display()
            )));
        }
        let repo = std::fs::canonicalize(&repo).map_err(|source| io_err(&repo, source))?;
        let inside = run_git_ok(&repo, &["rev-parse", "--is-inside-work-tree"])?;
        if inside.trim() != "true" {
            return Err(AgentError::Workspace(format!(
                "`{}` is not a git work tree",
                repo.display()
            )));
        }
        let root = resolve_root(&root)?;
        if root.starts_with(&repo) {
            return Err(AgentError::Workspace(format!(
                "worktree root `{}` must be outside the repository `{}`",
                root.display(),
                repo.display()
            )));
        }
        std::fs::create_dir_all(&root).map_err(|source| io_err(&root, source))?;
        Ok(Self { repo, root })
    }

    #[must_use]
    pub fn repo(&self) -> &Path {
        &self.repo
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Create a new detached worktree for `task_id` at `base` (a commit-ish such as `HEAD` or a SHA).
    pub fn create(&self, task_id: &str, base: &str) -> Result<Worktree> {
        let base = base.trim();
        if base.is_empty() || base.starts_with('-') {
            return Err(AgentError::Workspace(format!("invalid worktree base `{base}`")));
        }
        let base_sha = run_git_ok(
            &self.repo,
            &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
        )
        .map_err(|error| AgentError::Workspace(format!("cannot resolve worktree base `{base}`: {error}")))?;
        let base_sha = base_sha.trim().to_owned();
        if base_sha.is_empty() {
            return Err(AgentError::Workspace(format!(
                "base `{base}` resolved to an empty commit id"
            )));
        }
        let slug = sanitize_task_id(task_id);
        let path = loop {
            let counter = WORKTREE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = self.root.join(format!("{slug}-{}-{counter}", std::process::id()));
            if !candidate.exists() {
                break candidate;
            }
        };
        let path_text = path.to_string_lossy().into_owned();
        run_git_ok(
            &self.repo,
            &["worktree", "add", "--detach", &path_text, &base_sha],
        )
        .map_err(|error| {
            AgentError::Workspace(format!("failed to create worktree `{}`: {error}", path.display()))
        })?;
        Ok(Worktree {
            repo: self.repo.clone(),
            path,
            base_sha,
            task_id: task_id.to_owned(),
            removed: false,
        })
    }
}

fn resolve_root(root: &Path) -> Result<PathBuf> {
    if root.exists() {
        return std::fs::canonicalize(root).map_err(|source| io_err(root, source));
    }
    let parent = root
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|source| io_err(parent, source))?;
    let parent = std::fs::canonicalize(parent).map_err(|source| io_err(parent, source))?;
    let name = root
        .file_name()
        .ok_or_else(|| AgentError::Workspace(format!("invalid worktree root `{}`", root.display())))?;
    Ok(parent.join(name))
}

#[derive(Debug)]
pub struct Worktree {
    repo: PathBuf,
    path: PathBuf,
    base_sha: String,
    task_id: String,
    removed: bool,
}

impl Worktree {
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn repo(&self) -> &Path {
        &self.repo
    }

    #[must_use]
    pub fn base_sha(&self) -> &str {
        &self.base_sha
    }

    #[must_use]
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    pub fn is_clean(&self) -> Result<bool> {
        Ok(!workspace_changed(&self.path)?)
    }

    /// Patch of staged changes (the engine stages accepted edits before verification). Binary
    /// diffs are included so an operator can inspect any unexpected content.
    pub fn staged_patch(&self) -> Result<String> {
        run_git_ok(&self.path, &["diff", "--cached", "--binary"])
    }

    /// Remove the worktree and prune git metadata. Idempotent with [`Drop`].
    pub fn remove(mut self) -> Result<()> {
        let result = self.cleanup();
        self.removed = true;
        result
    }

    /// Keep the worktree on disk and return its path, bypassing automatic cleanup on drop.
    pub fn keep(mut self) -> PathBuf {
        self.removed = true;
        self.path.clone()
    }

    fn cleanup(&self) -> Result<()> {
        if !self.path.exists() {
            let _ = run_git(&self.repo, &["worktree", "prune"]);
            return Ok(());
        }
        let path_text = self.path.to_string_lossy().into_owned();
        let result = run_git_ok(&self.repo, &["worktree", "remove", "--force", &path_text]);
        if result.is_err() && self.path.exists() {
            std::fs::remove_dir_all(&self.path).map_err(|source| io_err(&self.path, source))?;
        }
        let _ = run_git(&self.repo, &["worktree", "prune"]);
        if self.path.exists() {
            return result.map(|_| ());
        }
        Ok(())
    }
}

impl Drop for Worktree {
    fn drop(&mut self) {
        if !self.removed {
            let _ = self.cleanup();
            self.removed = true;
        }
    }
}

/// Turn a task id into a safe, bounded filename/path component.
#[must_use]
pub fn sanitize_task_id(task_id: &str) -> String {
    let mut slug = String::new();
    for ch in task_id.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            slug.push(ch);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-').to_owned();
    let slug = if slug.is_empty() { "task".to_owned() } else { slug };
    slug.chars().take(48).collect()
}

#[cfg(test)]
mod tests {
    use super::{WorktreeManager, sanitize_task_id};
    use crate::integrations::workspace::{ensure_clean_checkout, inspect_changes};
    use crate::providers::command::run_command;
    use std::collections::BTreeMap;
    use std::path::Path;

    fn git(dir: &Path, args: &[&str]) -> String {
        let owned: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        let output = run_command("git", &owned, &BTreeMap::new(), dir, None, 30).expect("git");
        assert!(output.success, "git {} failed: {}", args.join(" "), output.stderr);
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

    #[test]
    fn creates_detached_worktree_and_cleans_up_without_touching_main() {
        let repo = repo();
        // The main checkout may be dirty; the worktree only checks out committed objects.
        std::fs::write(repo.path().join("dirty.txt"), "human work\n").expect("write dirty");
        let root = tempfile::tempdir().expect("root");
        let manager = WorktreeManager::new(repo.path(), root.path()).expect("manager");
        let worktree = manager.create("task:one/with spaces", "HEAD").expect("worktree");

        assert!(worktree.path().is_dir());
        assert_eq!(worktree.base_sha().len(), 40);
        assert_eq!(worktree.task_id(), "task:one/with spaces");
        assert!(worktree.is_clean().expect("clean"));
        ensure_clean_checkout(worktree.path()).expect("clean checkout");
        assert!(!worktree.path().join("dirty.txt").exists());

        std::fs::write(worktree.path().join("notes.txt"), "new\n").expect("write notes");
        assert!(!worktree.is_clean().expect("dirty"));
        inspect_changes(worktree.path()).expect("inspect");
        let patch = worktree.staged_patch().expect("patch");
        assert!(patch.contains("notes.txt"));
        assert!(patch.contains("+new"));

        let worktree_path = worktree.path().to_path_buf();
        worktree.remove().expect("remove");
        assert!(!worktree_path.exists());
        assert!(repo.path().join("dirty.txt").exists());
        let list = git(repo.path(), &["worktree", "list", "--porcelain"]);
        assert_eq!(
            list.lines().filter(|line| line.starts_with("worktree ")).count(),
            1
        );
    }

    #[test]
    fn produces_distinct_paths_and_keeps_or_drops_on_request() {
        let repo = repo();
        let root = tempfile::tempdir().expect("root");
        let manager = WorktreeManager::new(repo.path(), root.path()).expect("manager");
        let first = manager.create("same-task", "HEAD").expect("first");
        let second = manager.create("same-task", "HEAD").expect("second");
        assert_ne!(first.path(), second.path());
        let first_path = first.path().to_path_buf();
        drop(first);
        assert!(!first_path.exists(), "dropping removes an unkept worktree");
        let kept_path = second.keep();
        assert!(kept_path.exists());
        git(
            repo.path(),
            &["worktree", "remove", "--force", &kept_path.to_string_lossy()],
        );
    }

    #[test]
    fn rejects_invalid_base_non_repo_and_root_inside_repo() {
        let repo = repo();
        let root = tempfile::tempdir().expect("root");
        let manager = WorktreeManager::new(repo.path(), root.path()).expect("manager");
        assert!(manager.create("t", "no-such-ref").is_err());
        assert!(manager.create("t", "--detach").is_err());
        assert!(
            WorktreeManager::new(repo.path(), repo.path().join("nested"))
                .expect_err("root inside repo")
                .to_string()
                .contains("outside the repository")
        );
        let plain = tempfile::tempdir().expect("plain");
        assert!(WorktreeManager::new(plain.path(), root.path()).is_err());
    }

    #[test]
    fn sanitizes_task_ids_for_paths() {
        assert_eq!(sanitize_task_id("pr/42:ci repair"), "pr-42-ci-repair");
        assert_eq!(sanitize_task_id("***"), "task");
        assert_eq!(sanitize_task_id(""), "task");
        assert!(sanitize_task_id(&"a".repeat(100)).chars().count() <= 48);
    }
}
