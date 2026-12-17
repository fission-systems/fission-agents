# ADR 0003: Deterministic task builders, typed artifacts and trusted publishers

- Date: 2026-12-17
- Status: Accepted

## Context

Before migrating the existing Fission PR review and CI auto-fix flows, the engine needed a safe
contract between GitHub inputs, model output and GitHub side effects. Free-form model text could
not be posted or turned into a patch without provenance, stale-head checks or a strict schema; a
new commit on a PR must never receive a result produced against an older head. Reusable workflows
also needed a clear separation between read-only model jobs and jobs holding repository write
credentials.

## Decision

1. **Deterministic task builders.** `src/tasks/pr.rs` converts a `PullRequest` fetched through the
   read-only adapter into a task whose id includes the short head SHA. `src/tasks/ci.rs` parses
   `workflow_run`/`check_run` events or `CiFailure` JSON into bounded `ci_repair` tasks (12,000
   character log excerpt). Both reject invalid repo/head/conclusion values, drafts (unless allowed)
   and expected-head/PR mismatches. Task bodies embed PR text/logs inside explicit untrusted-data
   tags.
2. **Strict structured review output.** The review agent declares `output_contract: review_json`.
   The engine accepts only a JSON `ReviewAnalysis` matching the schema (unknown fields rejected,
   field limits, relative file paths, verdict/finding consistency); contract failures feed the same
   bounded repair/failover loop as verification failures. The CLI wraps accepted analysis in a
   `ReviewReport` with trusted provenance from the original task (task id, repo, PR number, head
   SHA, generated time).
3. **Verified patch artifact.** Editing worktree runs export both `<id>.patch` and `<id>.json`
   `PatchArtifact`; creation requires `Completed`, a non-empty patch, at least one passing
   verification check, and a worktree base matching the task's expected head SHA. The artifact
   records schema version, task/kind, optional repo/PR, base/source head SHA, patch SHA-256/bytes,
   final model and check summaries. Verification rechecks schema, all checks passed, exact current
   head SHA equals base/source head SHA, and patch digest/size.
4. **Trusted publishers in separate jobs.** Reusable workflows (`reusable-pr-review.yml`,
   `reusable-ci-repair.yml`) build fission-agents from a ref, run the task builder in the read-only
   job, and invoke the engine through `run-task` in an isolated worktree. The model job gets no
   write token. A separate write-token publisher rechecks the live PR head (via
   `verify_pr_head`/`github publish-review` or `artifact check-patch`) and only then comments,
   applies the patch, pushes a branch and opens a draft PR.
5. **Model output never carries provenance or telemetry.** Telemetry excludes model text; CLI task
   reports skip raw output; structured artifacts are derived from trusted task metadata plus
   validated analysis/patch bytes.

## Consequences

### Positive

- Review comments and patches cannot be applied to a moved PR head: stale reports and patch
  artifacts fail closed before any write.
- Model output is schema-checked and self-contained in artifacts; publishers and operators can
  audit provenance, model/checks and patch digests without reading prompts.
- Reusable workflows make the read-only model job and write publisher separation explicit and keep
  secrets out of model invocation environments.

### Costs and limitations

- Worktrees provide git-state isolation, not an OS sandbox; filesystem/process/network isolation
  still relies on the runner/job/container. Token scope separation is enforced by job credentials
  and types, not by inspecting token permissions.
- Reusable workflows currently assume same-repository PRs and branch/tag `agent_ref`; fork support
  and commit-SHA `agent_ref` pinning need further workflow handling.
- Local file queue state remains single-writer until the distributed P1 queue store lands.
- Verification commands/profiles and governance paths (workflows, scripts, manifests, build
  scripts) cannot be edited by model output, but inline test code remains in editable source paths
  for editing agents; draft PR human review and future test-immutability rules cover that gap.
