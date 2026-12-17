# ADR 0002: Isolated per-task worktrees and separate GitHub read/write clients

- Date: 2026-12-17
- Status: Accepted

## Context

The engine originally required a clean checkout passed directly as `--repo` and reset failed model
attempts with `git reset --hard HEAD`. That is safe only when the checkout is clean and exclusively
owned by the task. It does not support parallel tasks, leaves accepted edits mixed into the caller's
tree, and cannot safely start from a checkout that already has uncommitted state. There was also no
GitHub API path: only pure helpers for targets, mention defusing, comment arguments and report
Markdown existed, so existing review and CI-fix workflows could not migrate onto the engine.

Fission workflows separate model execution from repository write credentials. The existing
free-model dashboard keeps model invocations free of secrets and performs comments and PR creation
in a separate job. The shared engine should make that separation structural rather than a
convention that is easy to forget.

## Decision

1. **Detached worktree per task.** `WorktreeManager` resolves a base commit-ish in a repository and
   creates a detached `git worktree` under an external root (`--worktree-root`). The source checkout
   is never modified and may be dirty; only committed objects are checked out. `Worktree` records the
   base SHA, can report cleanliness, exports staged changes as a binary-capable patch
   (`staged_patch`), removes itself on drop unless kept, and supports explicit `remove` / `keep`.
   The CLI saves accepted edits to `<state-dir>/patches/<task-id>.patch` and removes the worktree
   unless `--keep-worktree` is passed.
2. **Compile-time GitHub access split.** `GhCli<ReadOnly>` implements only `GitHubReader`
   (`get_pull_request`, `get_issue`). Only `GhCli<ReadWrite>` implements `GitHubWriter`
   (`post_comment`, `create_draft_pull_request`). A compile-fail doctest proves a read-only client
   cannot post. The CLI exposes read commands using the read-only client and write commands using
   the write client, with documentation that write commands run in a separate write-token job with
   no model/provider invocation.
3. **Defusal at the posting boundary.** `post_comment` and `create_draft_pull_request` apply
   `defuse_mentions` to model-generated text before passing argv to `gh`, so callers cannot forget
   the guard. All `gh` calls use argv arrays through the bounded command runner, never a shell, and
   failures surface exit status plus bounded stderr.
4. **Fake-`gh` contract tests.** Adapter tests use an executable fake `gh` script that logs exact
   argument boundaries and returns fixture JSON/URLs, covering PR/issue parsing, mention defusing,
   draft-PR creation, command failures and invalid JSON. CLI tests cover isolated worktree run/patch
   export/keep/cleanup and GitHub view/comment/create commands through a fake `gh` on `PATH`.

## Consequences

### Positive

- Parallel tasks and dirty source checkouts no longer require the caller to prepare a clean copy;
  the engine's reset-to-HEAD behavior operates inside a disposable worktree.
- Accepted changes are a reviewable patch artifact that a separate write job can apply and push,
  keeping credentials and side effects outside the model job.
- Attempting to call a GitHub write operation with a read-only client fails to compile, reducing
  the chance of coupling model execution to write tokens.
- The adapter is usable now for migrating review and CI-fix workflows without adding a token to
  prompts or engines.

### Costs and limitations

- Worktree roots must be outside the repository and need sufficient disk space; cleanup must handle
  an externally removed directory (it prunes git metadata as a fallback).
- Opening a draft PR still expects the patch to be applied and the head branch pushed by the
  workflow/write job. The adapter does not push branches, manage check runs or maintain duplicate
  guards yet.
- `gh` CLI authentication is still environment/credential-store based. Access separation is
  enforced by types and job/token layout; the adapter does not inspect or validate token scopes.
- A merge-conflict task still needs a prepared merge state or explicit base/apply step inside the
  worktree; creating a clean detached worktree alone does not populate conflict markers.
