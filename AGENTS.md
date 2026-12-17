# Agent and contributor guide

This repository uses English for code, comments, documentation, prompts, error messages and commit
messages. Keep technical terms consistent with the core types (`TaskKind`, `Engine`, `ModelRouter`,
`SchedulerState`, `Budget`, `TaskReport`).

## Commands

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

Use `--offline` only when the local Cargo cache already contains the locked dependencies.

## Rules

- No `unsafe` code (`unsafe_code = "forbid"`). Prefer explicit errors over panics outside tests.
- Keep the engine deterministic: pass time through `Clock` rather than reading the wall clock in
  core logic; use fixed seeds for model rotation and tests.
- Verification commands are argv lists run without a shell by the engine; never move them into
  provider/model calls or prompts that ask the model to execute them.
- The model never gets repository write tokens or secrets. Side effects such as comments, draft PRs
  and checks belong in the workflow/API layer; defuse `@-mentions` before posting model text.
  `GhCli<ReadOnly>` implements only `GitHubReader`; `GhCli<ReadWrite>` is for separate write-token
  jobs that do not invoke models. Keep GitHub CLI commands argv-based, never shell-interpolated.
- Editing agents must stay inside `edit_policy`; report-only agents must leave the workspace
  untouched. The engine requires a clean committed checkout and resets failed attempts to `HEAD`.
  Prefer isolated worktrees (`--worktree-root` outside the repository) for CLI/CI runs; exported
  patches are the handoff artifact for the write job.
- Telemetry (`metrics.jsonl`) must contain only ids, classes, counts and timings. Never write
  prompts, issue text, model output or repository contents into telemetry.
- Task builders (`src/tasks`) take provenance from trusted GitHub inputs and must reject stale
  expected head SHAs/PR numbers; never let model output set repo/PR/head metadata.
- Output contracts (`contracts::review`) and patch artifacts (`contracts::patch`) must stay strict:
  schema version, field limits, relative paths, head-SHA match, patch SHA-256/bytes and passing
  checks. Publishers must call the contract verification before posting or applying anything.
- Reusable workflows keep model jobs read-only and secret-free; only a separate write-token
  publisher job may comment, push or open a draft PR, and it rechecks the live PR head first.
- Every configured task kind needs a prompt that includes the shared guardrails and a verification
  profile. Update `config/fission-agents.json`, embedded prompt mapping and tests together when
  adding a kind.
- Every fixed defect gets a regression test. Engine behavior changes need coverage in
  `tests/engine.rs`; CLI behavior changes need coverage in `tests/cli.rs`.
- Do not claim performance improvements or verifier results without reproducible evidence.
