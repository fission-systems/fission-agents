# fission-agents

Shared free-model execution engine for Fission's AI maintenance system.

The repository started as a place to grow independent PR bots. It is deliberately built around
one shared engine instead: a task router, a budget manager, a free-model pool with rotation,
failover and rate-limit cooldowns, a persistent task queue, a deterministic verification layer
and privacy-preserving telemetry. Agents differ by configuration and prompt, not by copy-pasted
model-calling scripts.

> **Status.** The engine, scheduler, model router, budgets, verification runner, telemetry,
> all 18 agent prompts, isolated per-task git worktrees, a least-privilege `gh` GitHub adapter,
> PR/CI task builders, structured review reports, verified patch artifacts and reusable
> review/CI-repair workflows are implemented and tested. Remaining P0 work is migrating the
> existing Fission review/CI auto-fix callers (`#2617`/`#2618`) and validating the reusable
> workflows on a real GitHub run; a distributed GitHub-backed queue is P1 (see
> [Roadmap](#roadmap)). Existing Fission workflows remain the production path until that migration
> is validated.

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
│   ├── contracts/
│   │   ├── review.rs              structured ReviewReport schema + provenance/head checks
│   │   └── patch.rs               verified PatchArtifact schema + SHA-256/head checks
│   ├── tasks/
│   │   ├── pr.rs                  GitHub PullRequest -> deterministic Task
│   │   └── ci.rs                  CI failure / workflow_run / check_run -> ci_repair Task
│   ├── integrations/              verification, workspace safety, isolated worktrees,
│   │                              GitHub reader/writer adapter (+ pure helpers)
│   ├── error.rs
│   ├── lib.rs
│   └── main.rs                    `fission-agents` CLI
├── tests/                         engine and CLI end-to-end tests
├── docs/                          architecture and ADRs
└── .github/workflows/
    ├── ci.yml                     fmt, clippy and tests
    ├── reusable-pr-review.yml     read-only review job + trusted write publisher
    └── reusable-ci-repair.yml     read-only repair job + verified patch publisher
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
| `task pr --repo R --number N [--kind review] [--seed N] [--expected-head-sha SHA]` | build deterministic JSON task from a PR via the read-only client |
| `task ci-event --event-name workflow_run\|check_run --repo R --event-file F [--log-file F] [--seed N] [--expected-head-sha SHA] [--expected-pr-number N]` | build a `ci_repair` task from a GitHub event payload |
| `task ci-failure --repo R --input-file F [--log-file F]` | build a `ci_repair` task from a `CiFailure` JSON file |
| `enqueue-task --task-file F` | add a builder-produced task JSON to the queue |
| `run ... --repo DIR [--worktree-root DIR] [--base REF] [--keep-worktree]` | execute one task immediately and print its JSON report |
| `run-task --task-file F --repo DIR [--worktree-root DIR] [--base REF] [--keep-worktree]` | execute a builder-produced task immediately (isolated worktree supported) |
| `tick --repo DIR --worker W [--dry-run] [--worktree-root DIR] [--base REF] [--keep-worktree]` | reserve one task, run it, record outcome and telemetry |
| `report [--json]` | daily/model Markdown or JSON usage summary from `metrics.jsonl` |
| `artifact check-patch --artifact-file F --patch-file F --head-sha SHA` | verify patch digest and current head SHA against a patch artifact |
| `artifact describe-patch --artifact-file F` | print Markdown provenance notes for a verified patch |
| `github view-pr --repo R --number N` | read a PR via a read-only GitHub client |
| `github view-issue --repo R --number N` | read an issue via a read-only GitHub client |
| `github post-comment --repo R --target pr:N\|issue:N --body-file F` | post a mention-defused comment via a write client |
| `github create-draft-pr --repo R --title T --body-file F --head B --base B` | open a draft PR from a branch via a write client |
| `github publish-review --repo R --report-file F` | recheck current PR head and post a structured review report via a write client |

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

## Task builders and structured review report

Two deterministic builders translate GitHub inputs into engine tasks without involving a model:

- `src/tasks/pr.rs` builds tasks bound to `repo`, `pr_number` and `head_sha` (task id includes the
  short head SHA, so a new commit creates a new id). Draft PRs are skipped unless `--allow-draft`.
  `--expected-head-sha` rejects a stale PR before a model runs. The PR body is embedded inside an
  explicit untrusted-data block.
- `src/tasks/ci.rs` parses `workflow_run` or `check_run` event payloads (or a `CiFailure` JSON),
  validates failure conclusions, checks `--expected-head-sha` / `--expected-pr-number`, and embeds
  a bounded failure log excerpt (`12,000` characters max) plus structured metadata.

Review uses a strict JSON output contract (`output_contract: review_json`). The model returns only
`ReviewAnalysis` (`summary`, `verdict`, `findings[]` with `severity`, `title`, `file`, optional
`line`, `description`, optional `suggestion`). Unknown fields, invalid paths, oversized fields and
contradictory verdict/finding combinations are rejected; the engine treats contract violations like
verification failures, which triggers a bounded repair prompt or model handover. On success the CLI
wraps the analysis into a `ReviewReport` with trusted provenance (`task_id`, `repo`, `pr_number`,
`head_sha`, `generated_at`) and writes `<state-dir>/reviews/<task-id>.json`. The publisher loads the
report, fetches the current PR, and refuses to post if the PR number or head SHA no longer matches.
Model output is never serialized into telemetry or the CLI task report.

## Verified patch artifact contract

When an editing task completes in an isolated worktree, the CLI writes both the patch and
`<state-dir>/patches/<task-id>.json` (`PatchArtifact`). The artifact records the task kind, optional
repo/PR, `base_sha` and `source_head_sha` (worktree base must equal the task's expected `head_sha`),
patch SHA-256 and byte size, final model, and every passing verification check. Creation fails if
the outcome is not `Completed`, the patch is empty, no verification checks ran, any check failed, or
the worktree base disagrees with the task head. `artifact check-patch` (and `verify_patch` in the
library) rechecks the current head SHA, artifact schema, check evidence, SHA-256 and byte length;
tampering or a moved PR head is rejected before the publisher applies or pushes anything.

## Trust boundaries and current limitations

- **Worktrees are isolation for git state, not a sandbox.** Filesystem, process and network
  isolation must come from the runner/job/container. The model provider runs as a bounded
  subprocess and has no repository write token in the model job; do not expose other secrets to
  that job. Strong OS-level sandboxing remains future work.
- **`GhCli<ReadOnly>` is a compile-time API boundary.** The actual GitHub token must also be
  read-only. Model jobs receive no write token; the write publisher is a separate job. Token scope
  is enforced by workflow configuration and credential choice, not inspected by the adapter.
- **Local queue state is single-writer.** `queue.json`/`router.json` use atomic file replacement
  and leases, but multi-runner atomic claim/compare-and-swap semantics require the planned
  distributed queue store (P1).
- **Head SHA freshness is bound through multiple layers.** Task ids include the short head SHA,
  PR/CI builders reject expected-head mismatches, `ReviewReport` and `PatchArtifact` carry the head
  SHA, and publishers recheck the live PR head before posting/applying.
- **Verification commands cannot be changed by model output.** Profiles, commands and budgets come
  from the trusted engine config (embedded or operator-supplied); edit policies forbid workflows,
  scripts, `Cargo.toml`/`Cargo.lock`, build scripts, `.cargo`, `xtask` and vendored paths. Model
  output is only a candidate response/patch checked by those commands. Within allowed source paths
  a model could still modify inline tests or test code; editing agents open draft PRs for human
  review, and stricter test-file immutability rules are a candidate follow-up.

## Reusable GitHub workflows

Two `workflow_call` entrypoints implement the split read-only model job / trusted write publisher
pattern. Both build a pinned `fission-agents` binary from `agent_ref`, create deterministic tasks
with expected head checks, run the engine in an isolated worktree, upload only typed artifacts and
let a separate job with write credentials post/apply after rechecking the live PR head.

- `.github/workflows/reusable-pr-review.yml`: inputs `repo`, `pr_number`, `head_sha`, optional
  `seed`, `agent_ref`; optional secrets `READ_TOKEN`, `WRITE_TOKEN`. The read-only `review` job
  builds the PR task, runs OpenCode in an isolated worktree and uploads
  `fission-review-report`. The `publish-review` job rechecks the current PR head through
  `github publish-review` and posts the structured report.
- `.github/workflows/reusable-ci-repair.yml`: inputs `repo`, `pr_number`, `head_sha`, optional
  `event_name` (`workflow_run` default or `check_run`), `seed`, `agent_ref`; optional secrets
  `READ_TOKEN`, `WRITE_TOKEN`. The read-only `repair` job builds the CI task from the caller's event
  payload (fetching failed logs for `workflow_run`), runs the agent in a worktree and uploads
  `fission-verified-patch`. The `publish-fix` job verifies the artifact against the current PR head,
  applies the patch at that exact commit, pushes a branch and opens a draft PR through
  `github create-draft-pr`.

Example caller in the target repository (pin `@main` to a commit SHA once the workflow is proven):

```yaml
name: Agent PR review
on:
  pull_request:
    types: [opened, ready_for_review]
permissions:
  contents: read
  pull-requests: write
  issues: write
jobs:
  review:
    if: >-
      !github.event.pull_request.draft
      && github.event.pull_request.head.repo.full_name == github.repository
    uses: fission-systems/fission-agents/.github/workflows/reusable-pr-review.yml@main
    with:
      repo: ${{ github.repository }}
      pr_number: ${{ github.event.pull_request.number }}
      head_sha: ${{ github.event.pull_request.head.sha }}
      seed: ${{ github.run_number }}
    # Optional: pass READ_TOKEN / WRITE_TOKEN instead of upgrading github.token scope.
```

```yaml
name: Agent CI repair
on:
  workflow_run:
    workflows: ["CI"]
    types: [completed]
permissions:
  contents: write
  pull-requests: write
  issues: write
  actions: read
jobs:
  repair:
    if: >-
      github.event.workflow_run.conclusion == 'failure'
      && github.event.workflow_run.pull_requests[0].number != null
    uses: fission-systems/fission-agents/.github/workflows/reusable-ci-repair.yml@main
    with:
      repo: ${{ github.repository }}
      pr_number: ${{ github.event.workflow_run.pull_requests[0].number }}
      head_sha: ${{ github.event.workflow_run.head_sha }}
      event_name: workflow_run
      seed: ${{ github.run_number }}
```

Notes: the model job receives only a read-only GitHub token and no write secret; callers should
keep secrets out of `pull_request` events from forks and restrict triggers like the existing review
bot. Cross-repository callers need a token that can read the target repository and push the repair
branch. The current reusable workflows are validated locally with `actionlint` and contract tests;
P0.9 is a real GitHub end-to-end run before replacing the legacy callers.

## Roadmap

1. **Stabilise existing free-model flow (P0, in progress).** Keep Fission's current
   `free-model-draft.yml`, review bot and CI-fix formatting path as production until this engine
   is wired in; preserve their guardrails (no shell for the model, restricted edit paths,
   comment-only guard, budgets, duplicate draft guard, usage report).
2. **Isolated worktrees and GitHub adapter (done).** Per-task detached worktrees with patch
   export and cleanup; `gh` adapter with compile-time read-only/read-write separation, mention
   defusal, comment and draft-PR operations, and a fake-`gh` contract test suite.
3. **Task builders, output/patch contracts and reusable workflows (done).** PR/CI task builders
   with expected-head/PR checks, strict structured review report schema, verified patch artifact
   contract (head SHA, SHA-256, checks) and read-only/trusted-publisher reusable workflows for
   review and CI repair.
4. **Migrate existing review and CI auto-fix workflows (next P0).** Port the existing review and
   CI-fix prompts/guard rules into engine configs and verify result-class/budget parity before
   replacing the Fission `#2617`/`#2618` call sites with thin GitHub Actions callers; then run a
   real GitHub integration validation and remove legacy automation last.
5. **Shared state and distributed queue (P1).** Replace the local single-writer state directory
   with a GitHub-backed or compare-and-swap queue/lease store for multiple runners; add
   repository-target configuration for organisation-wide Task Router use.
6. **Fission verifier wiring (P1).** Map `semantic_regression`, `architecture_coverage`,
   `freshbench_analysis`, `knowledge_base_validation` and `crate_boundary` to real Fission commands
   and artifact schemas (`verify_gate.py`, FreshBench sweep summaries, invariants, DB validators)
   through verification profiles and structured task builders. FreshBench analysis should include
   repeat/variance statistics before calling a regression statistically meaningful.
7. **Enable P1/P2 agents** according to measured value and keep model spend capped by the daily
   task budget and observed quota telemetry.
