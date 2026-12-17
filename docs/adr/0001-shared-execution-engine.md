# ADR 0001: One shared engine for Fission maintenance agents

- Date: 2026-12-17
- Status: Accepted

## Context

Fission already has a working free-model draft flow (Python scheduler, shell model loop, metrics
and report scripts in `fission-systems/Fission`) and a Claude-based PR review bot. The proposed
expansion adds up to 12 general maintenance bots (CI repair, regression analysis, merge conflicts,
test coverage, benchmark analysis, architecture checks, PR classification, documentation,
dependency updates, issue triage, release notes, dead code) plus 5 Fission-specific bots
(semantic regression, architecture coverage, FreshBench analysis, knowledge-base validation and
crate boundaries).

Copying the model loop, rate-limit handling, budgets, verification and metrics into each bot would
duplicate the most failure-prone code and make usage limits inconsistent. Several bots also share
the same deterministic requirements: bounded time, restricted edit paths, no shell for the model,
verifier-driven repair and safe telemetry.

## Decision

1. **One configurable execution engine.** A single engine routes a task kind to policy, prompt,
   model tier, verification profile and edit policy. Agents are configuration and prompt entries,
   not separate orchestration scripts.
2. **One normalized task model and task kinds.** The 12 general kinds, 5 Fission-specific kinds
   and the existing review role share a `Task` shape and report/telemetry vocabulary.
3. **Shared free-model pool.** Model rotation is deterministic by tier and seed; cooldowns,
   provider outages, rate windows and `Retry-After` hints live in a persisted router state.
   Failover and repair calls are charged to one per-task budget.
4. **Deterministic verification layer.** The engine—not the model—runs verification commands after
   checking edits against an edit policy. Failed checks feed a bounded repair prompt for the same
   model; exhaustion resets the workspace and hands over to the next model.
5. **Rust single crate at the repository root.** Fission's codebase and contributor tooling are
   Rust-first, and a single crate provides strong typing, a testable library surface, a CLI binary
   and a simple build without prematurely splitting crates. Module boundaries (`core`, `agents`,
   `providers`, `integrations`) preserve the proposed structure so crates can be split later only
   if a real independent release or dependency need appears.
6. **File-backed state for the first milestone.** Queue, router state and metrics live in a state
   directory with atomic JSON writes for now. A GitHub-backed or compare-and-swap store can replace
   the persistence layer behind the same scheduler/router APIs; it is not baked into the engine.
7. **Workflows own credentials and side effects.** The engine only returns reports and leaves
   accepted edits in the clean checkout. Posting comments, opening draft PRs, dispatching checks and
   uploading artifacts remain in the workflow layer, matching existing Fission guardrails that keep
   repository write tokens away from model invocations.

## Consequences

### Positive

- Adding a bot is adding a task kind, prompt and config entry with shared budgets and safety.
- Usage limits, failure classes, repair loops and metrics behave identically across repositories
  (Fission, FreshBench, fission-data, fission-python).
- Deterministic tests can inject fake providers and clocks; the engine's failure paths and repair
  loop are covered without network access.
- Safe telemetry is automatic because the engine writes the only metrics record.

### Costs and limitations

- The engine requires a clean, committed checkout so it can reset failed attempts safely. Merge
  conflict flows and multi-task CI runs need an isolated worktree per task (next milestone).
- The local state directory is a single-writer reference; concurrent runners need a shared queue
  store with atomic claim semantics before scaling beyond one worker per state.
- No GitHub API client or Fission verifier command mapping is implemented yet; current Fission
  workflows remain production until those integrations are added and validated.
- A new task kind must be added to the Rust enum and prompt map in addition to configuration;
  this is deliberate so task routing and reporting stay exhaustive and type-checked.
