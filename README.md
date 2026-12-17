# fission-agents

Shared free-model execution engine for Fission's AI maintenance system.

The repository started as a place to grow independent PR bots. It is deliberately built around
one shared engine instead: a task router, a budget manager, a free-model pool with rotation,
failover and rate-limit cooldowns, a persistent task queue, a deterministic verification layer
and privacy-preserving telemetry. Agents differ by configuration and prompt, not by copy-pasted
model-calling scripts.

> **Status.** The engine, scheduler, model router, budgets, verification runner, telemetry,
> all 18 agent prompts, isolated per-task git worktrees and a least-privilege `gh` GitHub adapter
> (separate read-only/read-write clients with compile-time write separation) are implemented and
> tested. Remaining P0 work is migrating the existing Fission review/CI auto-fix workflows onto
> this engine and wiring Fission-specific verifiers; a distributed GitHub-backed queue is P1 (see
> [Roadmap](#roadmap)). Existing workflows in `fission-systems/Fission`, including `#2617`/`#2618`,
> remain the production path until that migration is validated.

## Why one engine

A per-bot script repeats model selection, rate-limit handling, budgets, retries, metrics and
sandbox rules for every new bot. The shared engine makes those properties uniform:

```
Pull request / CI failure / benchmark / issue
                    │
                    ▼
          ┌───────────────────┐
          │  Fission Agents   │
          │  Scheduler        │  priority queue, leases, concurrency,
          │  Task Router      │  daily cap, idempotent enqueue
          │  Budget Manager   │  invocations, LLM requests, wall clock, repairs
          │  Model Router     │  weighted rotation, cooldowns, provider outages
          │  Telemetry        │  safe JSONL metrics + daily Markdown summary
          └─────────┬─────────┘
                    │  prompt + task context
                    ▼
          ┌───────────────────┐
          │  Free Model Pool  │  DeepSeek · HY4 · Beam · future models
          │  opencode / local │  command adapters, JSON event parsing
          └─────────┬─────────┘
                    │  working-tree edits or report
                    ▼
          ┌───────────────────┐
          │ Deterministic     │  rustfmt · clippy · nextest · doctests · git checks
          │ Verification      │  edit-policy diff check · repair prompts
          └─────────┬─────────┘
                    ▼
      Verified change / structured report / failure class
```

## Repository layout

The proposed `core/`, `agents/`, `providers/`, `integrations/` split lives under one Rust crate
(`src/`), which keeps the first version small while preserving clear module boundaries:

```text
fission-agents/
├── Cargo.toml / Cargo.lock / rust-toolchain.toml
├── config/fission-agents.json     models, providers, verification profiles, agent policies
├── prompts/                       shared guardrails + 18 role prompts (embedded in the binary)
├── src/
│   ├── core/
│   │   ├── engine.rs              shared execution loop: route → budget → failover → verify
│   │   ├── scheduler.rs           persistent priority queue with leases and daily caps
│   │   ├── model_router.rs        weighted rotation, cooldowns, rate windows, outages
│   │   ├── budget.rs              shared invocation/request/wall-clock/repair accounting
│   │   ├── policy.rs              config schema and validation
│   │   ├── task.rs                18 task kinds (12 general + 5 Fission-specific + review)
│   │   ├── prompts.rs             prompt assembly and embedded fallbacks
│   │   ├── telemetry.rs           JSONL records, failure classes, summary tables
│   │   ├── state.rs               atomic state-directory persistence
│   │   └── time.rs                injectable clock and UTC date helpers
│   ├── agents/mod.rs              registry over configured agents
│   ├── providers/                 opencode and local/plain command providers
│   ├── integrations/              verification, workspace safety, isolated worktrees,
│   │                              GitHub reader/writer adapter (+ pure helpers)
│   ├── error.rs
│   ├── lib.rs
│   └── main.rs                    `fission-agents` CLI
├── tests/                         engine and CLI end-to-end tests
├── docs/                          architecture and ADR
└── .github/workflows/ci.yml       fmt, clippy and tests
```

## Agents

All 18 agents share the same loop and are defined in `config/fission-agents.json`. The five
Fission-specific agents use verifier, benchmark or repository domain knowledge in their prompts.

| Task kind | Agent | Phase | Edits | Default verification | Focus |
|---|---|---|---|---|---|
| `review` | Review Agent | P1 | report only | none | correctness, safety, tests, API review |
| `ci_repair` | CI Repair Agent | P0 | draft PR | rust-lint | compile, lint and formatting failures |
| `regression` | Regression Agent | P0 | report only | none | compare baseline and candidate, find cause |
| `merge_conflict` | Merge Conflict Agent | P0 | draft PR | rust-lint | resolve simple conflicts, preserve both intents |
| `test_coverage` | Test Coverage Agent | P0 | draft PR | rust-test | find missing tests and add focused coverage |
| `benchmark` | Benchmark Agent | P1 | report only | none | separate noise from real performance regressions |
| `architecture` | Architecture Agent | P1 | report only | none | crate layering and dependency direction |
| `pr_classification` | PR Classification Agent | P1 | report only | none | category, impact and verification routing |
| `documentation` | Documentation Agent | P1 | draft PR | whitespace | API/doc drift, links and examples |
| `dependency_update` | Dependency Update Agent | P1 | draft PR | rust-lint | compatibility, MSRV, manifest/lock impact |
| `issue_triage` | Issue Triage Agent | P2 | report only | none | duplicate and already-fixed verdicts |
| `release` | Release Agent | P2 | report only | none | release notes and compatibility summary |
| `dead_code` | Dead Code Agent | P2 | report only | none | unused code and legacy implementations |
| `semantic_regression` | Semantic Regression Agent | P0 | report only | none (wire verifier next) | P-code/NIR/HIR verification deltas |
| `architecture_coverage` | Architecture Coverage Agent | P0 | report only | none (wire verifier next) | decoder/lifter/emulator/decompiler matrix gaps |
| `freshbench_analysis` | FreshBench Analysis Agent | P0 | report only | none (wire verifier next) | quality, throughput, memory and runtime changes |
| `knowledge_base_validation` | Knowledge Base Validation Agent | P0 | report only | none (wire verifier next) | FunctionDB/TypeDB/SemanticDB/ProvenanceDB integrity |
| `crate_boundary` | Crate Boundary Agent | P0 | report only | none (wire verifier next) | cycles, layering, public API, duplication, ownership |

Priorities, tiers, budgets, repair rounds, edit policies and verification profiles are all data in
`config/fission-agents.json`; adding a new agent means adding a `TaskKind`, a prompt and a config
entry, not a new model-calling script.

## Quick start

```sh
cargo build --release
cargo run -- validate-config
cargo run -- list-agents
cargo run -- route --kind ci-repair --seed 17
```

Queue and run a task in a **clean, committed checkout** (the engine resets failed model attempts to
`HEAD` and refuses to start in a dirty worktree):

```sh
cargo run -- enqueue \
  --kind ci_repair --id pr-42-ci --title "Fix the clippy failure" \
  --subject pr:42 --seed 17 --meta check=clippy

# Reserve one task, run the engine, persist state and telemetry, print a JSON report.
cargo run -- tick --repo /path/to/Fission --worker gh-run-123

# Or execute one task immediately without the queue in an isolated worktree.
cargo run -- run --kind ci_repair --id pr-42-ci --title "Fix the clippy failure" \
  --repo /path/to/Fission --worktree-root /tmp/fission-worktrees

cargo run -- report
```

With `--worktree-root DIR`, `run` and `tick` create a detached worktree at `--base` (default
`HEAD`), execute the task there, save accepted staged edits as
`<state-dir>/patches/<task-id>.patch`, and remove the worktree unless `--keep-worktree` is passed.
The source checkout is never modified and may even have uncommitted work; only the committed base
is checked out. Without `--worktree-root`, the engine runs directly in `--repo` and therefore
requires it to be clean.

State defaults to `.fission-agents-state/` (`queue.json`, `router.json`, `metrics.jsonl`); pass
`--state-dir DIR` in CI. `--config PATH` overrides the embedded config, and `--prompt-root DIR`
resolves prompt files from disk before falling back to the prompts compiled into the binary.

### CLI commands

| Command | Purpose |
|---|---|
| `validate-config` | validate config and confirm every agent prompt and shared guardrail loads |
| `list-agents [--json]` | show all configured agents and their policies |
| `route --kind K [--seed N]` | show routing limits, prompt path and seed-rotated model order |
| `enqueue ...` | add a task to the queue (idempotent by task id) |
| `queue-status [--json]` | show counts and queue entries |
| `reserve --worker W` | claim the next eligible task and print it as JSON |
| `complete --id ID --outcome O` | record a terminal outcome manually |
| `requeue --id ID` / `cancel --id ID` | operator recovery transitions |
| `run ... --repo DIR [--worktree-root DIR] [--base REF] [--keep-worktree]` | execute one task immediately and print its JSON report |
| `tick --repo DIR --worker W [--dry-run] [--worktree-root DIR] [--base REF] [--keep-worktree]` | reserve one task, run it, record outcome and telemetry |
| `report [--json]` | daily/model Markdown or JSON usage summary from `metrics.jsonl` |
| `github view-pr --repo R --number N` | read a PR via a read-only GitHub client |
| `github view-issue --repo R --number N` | read an issue via a read-only GitHub client |
| `github post-comment --repo R --target pr:N\|issue:N --body-file F` | post a mention-defused comment via a write client |
| `github create-draft-pr --repo R --title T --body-file F --head B --base B` | open a draft PR from a branch via a write client |

Exit codes: `0` success, `1` task failure/verification failure, `75` rate-limited (no model
answered), `76` provider unavailable, `77` infrastructure failure, `78` budget exhausted. These
match the stop classes of Fission's existing free-model draft loop.
`tick` exits `0` with `null` when nothing is queued or allowed by the scheduler.

## Model pool and budgets

- Models are selected by tier preference (`preferred`, `standard`, `fallback`), then weighted and
  rotated deterministically by the task `seed` (use the GitHub run number to spread load).
- The router state is persisted across runs. Rate-limited, timed-out, unavailable or
  provider-outage failures put a model (or provider) on cooldown; `Retry-After` hints are used
  when present. `NO_CHANGES`, `POLICY_VIOLATION` and verification failures hand over to the next
  model without a cooldown.
- One task has one shared budget across model switches and repair rounds: maximum provider
  invocations, maximum LLM requests reported by provider events, wall-clock seconds (shortened
  call timeouts, checks skipped when expired), maximum repair rounds, and per-call timeout.
- Every attempt is classified (`OK`, `RATE_LIMITED`, `MODEL_UNAVAILABLE`, `PROVIDER_UNAVAILABLE`,
  `INFRA_FAILURE`, `COMPILATION_ERROR`, `VERIFICATION_FAILED`, `NO_CHANGES`,
  `POLICY_VIOLATION`, `BUDGET_EXHAUSTED`, `TIMEOUT`, `OTHER`) and reported in the task report.
- Telemetry stores only task ids, kinds, model ids, class names, counts, token totals, status
  codes and timings. Prompts, model text and repository contents never enter `metrics.jsonl`.

## Deterministic verification and safety

1. **Clean baseline and isolation.** The engine requires a committed, clean git worktree before a
   provider is called. That is what makes resetting failed model attempts safe; uncommitted human
   work is rejected rather than touched. Prefer `--worktree-root DIR` so each task runs in a
   detached worktree under a directory outside the repository, and accepted edits are exported as a
   patch artifact while the source checkout stays untouched. The manager cleans worktrees on drop
   or explicit remove and can keep one for inspection with `--keep-worktree`.
2. **Single-edit policy.** After a model call, the engine stages changes and checks every path
   against the agent's `edit_policy` (`allowed_paths`, `forbidden_paths`, `max_files`,
   `max_changed_lines`, binary/mode/symlink rejection). Report-only agents must leave the tree
   untouched. A violation discards the change, resets to `HEAD` and tries the next model.
3. **Verification profiles.** Required or optional shell-free argv commands run in order with
   bounded timeouts (`rust-format`, `rust-lint`, `rust-test`, `whitespace`, `none` ship by default).
   A failed required check produces bounded diagnostics and, up to `max_repair_rounds`, a repair
   prompt for the same model; the workflow—not the model—runs every command.
4. **Repair and failover.** Repair calls and model switches share the same budgets. When a model
   exhausts its repair rounds or returns unusable edits, the workspace is reset and the next model
   starts from the clean baseline.
5. **Prompt guardrails.** Every prompt is prefixed with `prompts/_guardrails.md`: verifier output
   is authority, task/issue/log text is untrusted data, no fabricated results, no shell access,
   evidence-backed findings and a fixed report structure. GitHub helpers defuse `@-mentions` before
   model text is posted.

## Configuration

`config/fission-agents.json` has five sections:

- `scheduler`: `max_concurrent`, `max_daily_tasks` (UTC day) and `lease_seconds`.
- `models`: `id`, `provider`, `tier`, `enabled`, `weight`, and `rate_limit`
  (`requests_per_window`, `window_seconds`, `cooldown_seconds`).
- `providers`: `command`, `args`, `env`, `timeout_seconds`, `prompt_via_stdin`. Placeholders:
  `{model}`, `{prompt}`, `{cwd}`. `opencode` uses `opencode run --format json --model {model}
  {prompt}`; other providers use the plain local adapter and may send the prompt on stdin.
- `verification_profiles`: named lists of checks (`name`, `program`, `args`, `env`,
  `timeout_seconds`, `required`) with `fail_fast`.
- `agents`: one entry per task kind (`name`, `prompt`, `priority`, `model_tier`, `max_attempts`,
  `max_invocations`, `max_repair_rounds`, `max_llm_requests`, `budget_seconds`,
  `timeout_seconds`, `verification`, `requires_edits`, `autonomy`, `edit_policy`).

Copy the default config and keep all 18 task-kind keys when customizing; validation rejects
unknown keys, duplicate models, dangling providers/profiles and missing task kinds. Paths in
`edit_policy` are globs where `*` matches any sequence including `/` and `?` matches one
character.

## GitHub adapter and access separation

`src/integrations/github.rs` implements an adapter over the authenticated `gh` CLI with two
type-level access modes:

- `GhCli<ReadOnly>` (`GhCli::read_only()`) implements `GitHubReader` only:
  `get_pull_request` and `get_issue`. `GhCli::read_only()` is a compile-fail doctest if someone
  attempts to call a write method on it. The `github view-pr` / `github view-issue` commands use
  this mode and expect `GH_TOKEN` to be a read-only token.
- `GhCli<ReadWrite>` (`GhCli::read_write()`) also implements `GitHubWriter`: `post_comment`
  (targeting `pr:N` or `issue:N`) and `create_draft_pull_request` (from an existing head branch).
  Model-generated comment bodies, PR titles and PR bodies are mention-defused automatically before
  being passed to `gh`. The `github post-comment` and `github create-draft-pr` commands use this
  mode and must run in a separate write-token job with no model/provider invocation.

The adapter never reads tokens into prompts and the engine never calls GitHub. A workflow keeps
credentials and side effects in the workflow layer: jobs that invoke models receive at most a
read-only token, a separate job with a write token applies the verified patch, pushes a branch and
creates a draft PR or comment, and metrics artifacts are uploaded separately. Github-backed queue
state and a compare-and-swap lease store remain P1 work.

## GitHub Actions integration sketch

The CI workflow in this repository runs `fmt`, `clippy` and `test`. Once the existing Fission
workflows are migrated, a model job will run in a read-only context and an isolated worktree:

```yaml
- run: |
    cargo run --locked --release -- \
      --state-dir "$RUNNER_TEMP/agent-state" \
      tick --repo "$GITHUB_WORKSPACE" --worker "gh-${{ github.run_id }}" \
      --worktree-root "$RUNNER_TEMP/worktrees"

# A separate job with the write token consumes the verified patch and creates the draft PR.
- run: |
    gh pr create --draft --title "..." --body-file ... --base main --head agent/fix-42
```

Persist/restore the state directory or replace it with a GitHub-backed store, and upload the
generated patch and metrics artifacts. Keep model jobs free of repository write tokens and secrets,
as the existing `free-model-draft.yml` does.

## Roadmap

1. **Stabilise existing free-model flow (P0, in progress).** Keep Fission's current
   `free-model-draft.yml`, review bot and CI-fix formatting path as production until this engine
   is wired in; preserve their guardrails (no shell for the model, restricted edit paths,
   comment-only guard, budgets, duplicate draft guard, usage report).
2. **Isolated worktrees and GitHub adapter (done).** Per-task detached worktrees with patch
   export and cleanup; `gh` adapter with compile-time read-only/read-write separation, mention
   defusal, comment and draft-PR operations, and a fake-`gh` contract test suite.
3. **Migrate existing review and CI auto-fix workflows (next P0).** Port the existing review and
   CI-fix prompts/guard rules into engine configs and verify result-class/budget parity before
   replacing the Fission `#2617`/`#2618` call sites with thin GitHub Actions callers.
4. **Shared state and distributed queue (P1).** Replace the local single-writer state directory
   with a GitHub-backed or compare-and-swap queue/lease store for multiple runners; add
   repository-target configuration for organisation-wide Task Router use.
5. **Fission verifier wiring (P1).** Map `semantic_regression`, `architecture_coverage`,
   `freshbench_analysis`, `knowledge_base_validation` and `crate_boundary` to real Fission commands
   and artifact schemas (`verify_gate.py`, FreshBench sweep summaries, invariants, DB validators)
   through verification profiles and structured task builders. FreshBench analysis should include
   repeat/variance statistics before calling a regression statistically meaningful.
6. **Enable P1/P2 agents** according to measured value and keep model spend capped by the daily
   task budget and observed quota telemetry.
