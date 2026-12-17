# Architecture

## Goals

1. **One execution engine for every maintenance agent.** Task kind selects policy, prompt,
   verification profile and edit rules; it does not select a separate model-calling script.
2. **Predictable free-model usage.** Rotation, failover, per-model cooldowns, rate windows and
   shared task budgets are engine invariants, not per-agent code.
3. **Deterministic verification is the authority.** The model proposes edits or a report; trusted
   commands run by the engine decide whether edits pass and provide diagnostics for repair rounds.
4. **Safe by construction.** The engine refuses dirty checkouts, enforces per-agent edit policies,
   resets rejected attempts, keeps report-only agents read-only and treats task text as untrusted
   data in prompts.
5. **Safe telemetry.** Metrics contain ids, classes, counts and timings, never prompts, model text
   or repository contents.

## Component map

| Module | Responsibility | Key types |
|---|---|---|
| `core::task` | Stable task kinds and task payload | `TaskKind`, `Task` |
| `core::policy` | JSON config schema, defaults and validation | `Config`, `AgentConfig`, `ModelConfig`, `VerificationProfile`, `EditPolicy` |
| `core::scheduler` | Persistent priority queue, idempotent enqueue, leases, concurrency and daily caps | `SchedulerState`, `QueueEntry`, `Lease` |
| `core::model_router` | Deterministic weighted rotation by tier/seed, availability, cooldowns, provider outages, rate windows | `ModelRouter`, `RouterState`, `Availability` |
| `core::budget` | Per-task accounting shared across failover and repairs | `Budget`, `BudgetLimits`, `Exhaustion` |
| `core::engine` | Orchestrates route → budget → provider call → edit check → verification → repair/failover → report | `Engine`, `TaskReport` |
| `core::prompts` | Loads agent prompt and shared guardrails from disk or embedded sources, builds task/repair prompts with bounded diagnostics | `PromptLibrary`, `PromptBuilder` |
| `core::telemetry` | Attempt records, failure classes, task metrics, UTC-day summaries and Markdown rendering | `FailureClass`, `Outcome`, `TaskMetrics`, `SummaryRow` |
| `core::state` | Atomic JSON persistence in a state directory | `StateStore` |
| `core::time` | Injectable `Clock` and UTC date helper | `Clock`, `SystemClock`, `utc_date` |
| `agents` | Registry connecting every `TaskKind` to its configured agent | `AgentRegistry` |
| `providers` | Provider trait, OpenCode JSON-event adapter, plain local-command adapter, bounded command runner | `ModelProvider`, `ProviderRegistry`, `OpencodeProvider`, `LocalProvider` |
| `integrations::verification` | Runs verification profiles with deadlines, fail-fast, required/optional checks and bounded diagnostics | `run_verification`, `CheckResult`, `VerificationReport` |
| `integrations::workspace` | Clean-checkout guard, staged diff summary, glob-based edit policy checks, reset | `ensure_clean_checkout`, `inspect_changes`, `check_edit_policy`, `reset_to_head` |
| `integrations::worktree` | Detached per-task worktrees, base SHA tracking, staged patch export, cleanup/keep | `WorktreeManager`, `Worktree`, `sanitize_task_id` |
| `integrations::github` | `gh` CLI adapter with compile-time read/write access split, plus pure target, mention-defusing, comment-args and report-Markdown helpers | `GhCli<ReadOnly>`, `GhCli<ReadWrite>`, `GitHubReader`, `GitHubWriter`, `PullRequest`, `Issue`, `GitHubTarget`, `defuse_mentions`, `render_report_markdown` |

## Execution flow

`Engine::run_task(task, workspace, router_state, clock)` performs:

1. Look up the agent and verification profile for `task.kind`; require a clean, committed git
   worktree; build the base prompt (agent prompt + shared guardrails + task data block).
2. Create a `Budget` from the agent limits. All invocations, reported LLM requests, repair rounds
   and wall-clock checks are charged to this one budget for the whole task.
3. Outer loop, bounded by `max_attempts` distinct models:
   - `ModelRouter::select_next` picks the first untried enabled model in tier/seed order that is
     not cooling down, provider-cooled or window-limited.
   - `Budget::begin_invocation` charges an invocation and returns the timeout shortened to the
     remaining wall clock. If the budget is exhausted, the task stops with `BUDGET_EXHAUSTED`.
   - `ModelRouter::record_call` updates the model's rate window before the provider runs.
   - The provider is invoked with the prompt and working directory. Wall time is measured; the
     model has no engine-managed shell.
4. Response handling:
   - Reported LLM requests are charged. Exceeding the request budget stops the task immediately.
   - For editing agents, workspace changes are staged and inspected:
     - No change: classify `NO_CHANGES` (or `RATE_LIMITED` when a 429 event was present), try next
       model, no cooldown.
     - Edit-policy violation: classify `POLICY_VIOLATION`, reset the workspace, try next model, no
       cooldown.
     - Allowed change: run the verification profile with the task deadline. Pass → accept and
       complete. Fail → classify `VERIFICATION_FAILED`; if repair rounds remain for this model,
       charge a repair round, build a repair prompt containing bounded check diagnostics and the
       diff summary, and invoke the same model again. Otherwise reset the workspace and try the
       next model.
   - For report-only agents, any working-tree change is a policy violation; unchanged tree runs the
     profile (if any) and either completes or fails over.
5. Provider failures:
   - `RATE_LIMITED`, `MODEL_UNAVAILABLE`, `PROVIDER_UNAVAILABLE` and `TIMEOUT` update cooldown state
     (provider-wide for provider outages, using `Retry-After` when reported) and hand over to the
     next model.
   - `INFRA_FAILURE` and `BUDGET_EXHAUSTED` stop the task; they are not blamed on a model.
   - `NO_CHANGES`, `POLICY_VIOLATION` and verification failures do not cool the model down.
6. On any non-successful end, if the workspace changed it is reset to `HEAD`. On accepted editing
   tasks, the staged change remains for the workflow to turn into a draft PR; the engine does not
   push or open PRs itself.
7. The CLI can wrap the engine in an isolated detached worktree (`--worktree-root DIR --base REF`)
   created under a root outside the repository. The source checkout is untouched (even if dirty),
   accepted staged edits are exported to `<state-dir>/patches/<task-id>.patch`, and the worktree is
   removed automatically unless `--keep-worktree` is set. Direct `--repo` runs still require a clean
   checkout.
8. Return a `TaskReport` with outcome, final model, attempts, check results and an error message.
   The caller persists router state and appends `report.metrics()` to telemetry.

## Failure classes and exit codes

| Outcome | CLI exit code | Typical cause |
|---|---|---|
| `COMPLETED` | 0 | accepted response plus all required checks passed |
| `VERIFICATION_FAILED` | 1 | no model produced edits passing the verification profile |
| `NO_CHANGES` | 1 | editing agent produced no accepted change |
| `POLICY_VIOLATION` | 1 | edit-policy or report-only rule rejected changes |
| `NO_MODEL_AVAILABLE` | 1 | all candidates cooling down/window-limited before any attempt |
| `FAILED` | 1 | model unavailable/timeout/other provider error with no successful handover |
| `RATE_LIMITED` | 75 | rate limit left no model able to answer |
| `PROVIDER_UNAVAILABLE` | 76 | provider outage affected the pool |
| `INFRA_FAILURE` | 77 | provider binary could not start or similar infrastructure error |
| `BUDGET_EXHAUSTED` | 78 | invocation, LLM-request or wall-clock budget spent |

## State and concurrency

`StateStore` keeps three files in `--state-dir`:

- `queue.json`: `SchedulerState` with entries, statuses, leases, attempt/requeue counts and
  `runs_by_day` for the daily cap.
- `router.json`: `RouterState` with per-model cooldown timestamps, recent call timestamps,
  consecutive failure counters and per-provider cooldown timestamps.
- `metrics.jsonl`: append-only `TaskMetrics`, one JSON object per completed run.

Writes use a temporary file and atomic rename. The scheduler supports leases (`reserve` sets
`expires_at`; `reap_expired` requeues stale running entries) and enforces `max_concurrent` and
`max_daily_tasks`. The local file store is a single-writer reference: multi-runner deployments need
a compare-and-swap/GitHub-backed store, which is the next roadmap step.

## Extension points

- **New provider:** implement `ModelProvider`, register it in `ProviderRegistry::from_config` (or
  inject it in tests). Command-based providers already support argv/stdin prompts, environment
  overrides and bounded timeouts.
- **New agent:** add a `TaskKind` variant, a prompt file in `prompts/`, an agent entry and a
  verification profile in `config/fission-agents.json`, and add the prompt to the embedded map in
  `core::prompts` (or run with `--prompt-root` pointing at the files).
- **New verifier:** add a `verification_profiles` entry with argv-based checks; no engine change is
  required. Keep diagnostics concise enough for the existing 6,000-character prompt bound.
- **GitHub access:** `GhCli<ReadOnly>` implements only `GitHubReader`; `GhCli<ReadWrite>` adds
  `GitHubWriter` for comment posting and draft-PR creation. Workflow jobs using a read-only token
  never construct a write client, and write-token jobs do not invoke models. Comment bodies and PR
  titles/bodies pass through `defuse_mentions` before `gh` is called. A compile-fail doctest guards
  that a read-only client cannot call a write method.
- **Isolated worktrees:** use `WorktreeManager::create(task_id, base)` for per-task checkouts;
  drop removes an unkept worktree, `remove()` prunes metadata, `keep()` disarms cleanup, and
  `staged_patch()` exports accepted edits. Worktree roots must be outside the repository.

## Testing strategy

- Unit tests next to each module cover policy validation, budget exhaustion paths, queue
  transitions/leases/caps, router rotation/cooldowns/windows, OpenCode event parsing and failure
  classification, telemetry aggregation, prompt assembly/truncation, verification profiles, edit
  policy globs, workspace reset, isolated worktree lifecycle/cleanup/patch export, and the GitHub
  adapter against a fake `gh` executable (read operations, mention-defused comment/draft-PR
  creation, failures, invalid JSON, plus a compile-fail doctest for read-only clients).
- `tests/engine.rs` drives the full engine with a scripted fake provider and real temporary git
  repositories: failover on rate limits, repair rounds with diagnostics, repair exhaustion
  handover, no-change and policy-violation handling, report-only protection, invocation and
  LLM-request budget exhaustion, cooled-down pools and dirty-checkout rejection.
- `tests/cli.rs` exercises the compiled binary end to end with a temporary config, fake provider
  command, queue state and metrics: validate/list/route, enqueue idempotency, tick dry-run and real
  tick, report rendering, report-only run and failure exit-code mapping, isolated worktree run with
  patch export and keep/cleanup behavior, and GitHub view/comment/draft-PR commands through a fake
  `gh` on `PATH`.
