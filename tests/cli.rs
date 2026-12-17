mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::repo;
use fission_agents::core::policy::{
    CheckConfig, Config, ModelConfig, ModelTier, OutputContract, ProviderConfig, RateLimitConfig,
    VerificationProfile,
};

fn cli(args: &[String]) -> Output {
    cli_env(args, &[])
}

fn cli_env(args: &[String], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_fission-agents"));
    command.args(args);
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("run fission-agents")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_success(output: &Output) -> String {
    assert!(
        output.status.success(),
        "command failed with {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(output),
        stderr(output)
    );
    stdout(output)
}

fn arg(value: impl Into<String>) -> String {
    value.into()
}

/// Write a single-model config whose fake provider runs `script` with the prompt appended.
fn write_config(dir: &Path, script: &str, edit_notes: bool) -> PathBuf {
    let mut config = Config::embedded().expect("embedded config");
    config.providers = BTreeMap::from([(
        "fake".to_owned(),
        ProviderConfig {
            command: "sh".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
            env: BTreeMap::new(),
            timeout_seconds: 10,
            prompt_via_stdin: false,
        },
    )]);
    config.models = vec![ModelConfig {
        id: "fake-model".to_owned(),
        provider: "fake".to_owned(),
        tier: ModelTier::Preferred,
        enabled: true,
        weight: 1,
        rate_limit: RateLimitConfig::default(),
    }];
    config.verification_profiles.insert(
        "cli-check".to_owned(),
        VerificationProfile {
            fail_fast: true,
            checks: vec![CheckConfig {
                name: "notes".to_owned(),
                program: "sh".to_owned(),
                args: vec!["-c".to_owned(), "test \"$(cat notes.txt)\" = fixed".to_owned()],
                env: BTreeMap::new(),
                timeout_seconds: 10,
                required: true,
            }],
        },
    );
    config.verification_profiles.insert(
        "none".to_owned(),
        VerificationProfile {
            fail_fast: true,
            checks: Vec::new(),
        },
    );
    if edit_notes {
        let agent = config.agents.get_mut("ci_repair").expect("ci_repair");
        agent.verification = "cli-check".to_owned();
        agent.requires_edits = true;
        agent.max_attempts = 2;
        agent.max_invocations = 3;
        agent.max_repair_rounds = 1;
        agent.edit_policy.allowed_paths = vec!["notes.txt".to_owned()];
        agent.edit_policy.forbidden_paths = Vec::new();
        agent.edit_policy.max_files = Some(1);
        agent.edit_policy.max_changed_lines = Some(10);
    } else {
        let agent = config.agents.get_mut("review").expect("review");
        agent.verification = "none".to_owned();
        agent.output_contract = OutputContract::None;
        agent.max_attempts = 1;
        agent.max_invocations = 1;
    }
    config.validate().expect("test config valid");
    let path = dir.join("config.json");
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&config).expect("serialize config"),
    )
    .expect("write config");
    path
}

/// Write a review config whose fake provider returns `script` and enforces the review JSON contract.
fn write_review_config(dir: &Path, script: &str) -> PathBuf {
    let mut config = Config::embedded().expect("embedded config");
    config.providers = BTreeMap::from([(
        "fake".to_owned(),
        ProviderConfig {
            command: "sh".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
            env: BTreeMap::new(),
            timeout_seconds: 10,
            prompt_via_stdin: false,
        },
    )]);
    config.models = vec![ModelConfig {
        id: "fake-model".to_owned(),
        provider: "fake".to_owned(),
        tier: ModelTier::Preferred,
        enabled: true,
        weight: 1,
        rate_limit: RateLimitConfig::default(),
    }];
    let agent = config.agents.get_mut("review").expect("review");
    agent.verification = "none".to_owned();
    agent.output_contract = OutputContract::ReviewJson;
    agent.requires_edits = false;
    agent.max_attempts = 1;
    agent.max_invocations = 2;
    agent.max_repair_rounds = 1;
    config.validate().expect("test config valid");
    let path = dir.join("review-config.json");
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&config).expect("serialize config"),
    )
    .expect("write config");
    path
}

#[test]
fn validate_list_and_route_commands_work() {
    let manifest = env!("CARGO_MANIFEST_DIR");
    let validate = cli(&[arg("--prompt-root"), arg(manifest), arg("validate-config")]);
    let output = assert_success(&validate);
    assert!(output.contains("18 agents"));
    assert!(output.contains("3 models"));

    let listed = assert_success(&cli(&[
        arg("--prompt-root"),
        arg(manifest),
        arg("list-agents"),
        arg("--json"),
    ]));
    let rows: serde_json::Value = serde_json::from_str(&listed).expect("json");
    let rows = rows.as_array().expect("array");
    assert_eq!(rows.len(), 18);
    let ci = rows
        .iter()
        .find(|row| row["kind"] == "ci_repair")
        .expect("ci_repair row");
    assert_eq!(ci["phase"], "P0");
    assert_eq!(ci["fission_specific"], false);
    let semantic = rows
        .iter()
        .find(|row| row["kind"] == "semantic_regression")
        .expect("semantic row");
    assert_eq!(semantic["fission_specific"], true);

    let route = assert_success(&cli(&[
        arg("--prompt-root"),
        arg(manifest),
        arg("route"),
        arg("--kind"),
        arg("ci-repair"),
        arg("--seed"),
        arg("0"),
    ]));
    let route: serde_json::Value = serde_json::from_str(&route).expect("route json");
    assert_eq!(route["kind"], "ci_repair");
    assert_eq!(route["agent"], "CI Repair Agent");
    assert_eq!(route["model_order"].as_array().expect("models").len(), 3);
}

#[test]
#[allow(clippy::too_many_lines)]
fn enqueue_tick_and_report_end_to_end() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_dir = temp.path().join("state");
    let config = write_config(temp.path(), "printf 'fixed\\n' > notes.txt", true);
    let repo = repo();
    let state = arg(state_dir.to_string_lossy());
    let config_arg = arg(config.to_string_lossy());
    let prompt_root = arg(env!("CARGO_MANIFEST_DIR"));

    let enqueue_args = |id: &str| -> Vec<String> {
        vec![
            arg("--config"),
            config_arg.clone(),
            arg("--prompt-root"),
            prompt_root.clone(),
            arg("--state-dir"),
            state.clone(),
            arg("enqueue"),
            arg("--kind"),
            arg("ci_repair"),
            arg("--id"),
            arg(id),
            arg("--title"),
            arg("Repair the lint failure"),
            arg("--subject"),
            arg("pr:42"),
            arg("--seed"),
            arg("7"),
        ]
    };
    let first = assert_success(&cli(&enqueue_args("task-1")));
    assert_eq!(first.trim(), "added");
    let duplicate = assert_success(&cli(&enqueue_args("task-1")));
    assert_eq!(duplicate.trim(), "duplicate");

    let status = assert_success(&cli(&[
        arg("--state-dir"),
        state.clone(),
        arg("queue-status"),
        arg("--json"),
    ]));
    let status: serde_json::Value = serde_json::from_str(&status).expect("status json");
    assert_eq!(status["counts"]["queued"], 1);
    assert_eq!(status["entries"].as_array().expect("entries").len(), 1);

    let tick = cli(&[
        arg("--config"),
        config_arg.clone(),
        arg("--prompt-root"),
        prompt_root.clone(),
        arg("--state-dir"),
        state.clone(),
        arg("tick"),
        arg("--repo"),
        arg(repo.path().to_string_lossy()),
        arg("--worker"),
        arg("test-worker"),
    ]);
    let report = assert_success(&tick);
    let report: serde_json::Value = serde_json::from_str(&report).expect("report json");
    assert_eq!(report["task_id"], "task-1");
    assert_eq!(report["outcome"], "COMPLETED");
    assert_eq!(report["model"], "fake-model");
    assert_eq!(report["attempts"].as_array().expect("attempts").len(), 1);
    assert_eq!(report["checks"][0]["passed"], true);
    assert_eq!(
        std::fs::read_to_string(repo.path().join("notes.txt")).expect("notes"),
        "fixed\n"
    );

    let status = assert_success(&cli(&[
        arg("--state-dir"),
        state.clone(),
        arg("queue-status"),
        arg("--json"),
    ]));
    let status: serde_json::Value = serde_json::from_str(&status).expect("status json");
    assert_eq!(status["counts"]["completed"], 1);
    assert_eq!(status["entries"][0]["status"], "completed");
    assert_eq!(status["entries"][0]["outcome"], "COMPLETED");

    let report_json = assert_success(&cli(&[
        arg("--state-dir"),
        state.clone(),
        arg("report"),
        arg("--json"),
    ]));
    let rows: serde_json::Value = serde_json::from_str(&report_json).expect("report rows");
    assert_eq!(rows[0]["model"], "fake-model");
    assert_eq!(rows[0]["invocations"], 1);
    assert_eq!(rows[0]["accepted"], 1);
    let report_markdown = assert_success(&cli(&[arg("--state-dir"), state.clone(), arg("report")]));
    assert!(report_markdown.contains("| day | model |"));
    assert!(report_markdown.contains("`fake-model`"));

    // No queued task: tick is a successful no-op.
    let noop = assert_success(&cli(&[
        arg("--config"),
        config_arg.clone(),
        arg("--state-dir"),
        state.clone(),
        arg("tick"),
        arg("--repo"),
        arg(repo.path().to_string_lossy()),
    ]));
    assert_eq!(noop.trim(), "null");

    // Dry run previews a reservation without consuming the task.
    assert_eq!(assert_success(&cli(&enqueue_args("task-2"))).trim(), "added");
    let preview = assert_success(&cli(&[
        arg("--config"),
        config_arg.clone(),
        arg("--state-dir"),
        state.clone(),
        arg("tick"),
        arg("--repo"),
        arg(repo.path().to_string_lossy()),
        arg("--dry-run"),
    ]));
    let preview: serde_json::Value = serde_json::from_str(&preview).expect("preview json");
    assert_eq!(preview["id"], "task-2");
    let status = assert_success(&cli(&[
        arg("--state-dir"),
        state.clone(),
        arg("queue-status"),
        arg("--json"),
    ]));
    let status: serde_json::Value = serde_json::from_str(&status).expect("status json");
    assert_eq!(status["counts"]["queued"], 1);
    assert_eq!(status["counts"]["running"], 0);
}

#[test]
fn run_command_returns_report_and_maps_failure_exit_codes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_dir = temp.path().join("state");
    let config = write_config(temp.path(), "printf ok", false);
    let repo = repo();
    let output = cli(&[
        arg("--config"),
        arg(config.to_string_lossy()),
        arg("--prompt-root"),
        arg(env!("CARGO_MANIFEST_DIR")),
        arg("--state-dir"),
        arg(state_dir.to_string_lossy()),
        arg("run"),
        arg("--kind"),
        arg("review"),
        arg("--id"),
        arg("review-1"),
        arg("--title"),
        arg("Review PR 7"),
        arg("--repo"),
        arg(repo.path().to_string_lossy()),
    ]);
    let report = assert_success(&output);
    let report: serde_json::Value = serde_json::from_str(&report).expect("report json");
    assert_eq!(report["outcome"], "COMPLETED");
    assert_eq!(report["model"], "fake-model");

    // A provider that fails with a rate-limit message maps to exit code 75.
    let failing_config = write_config(temp.path(), "echo 'rate limit exceeded' >&2; exit 1", false);
    let failed = cli(&[
        arg("--config"),
        arg(failing_config.to_string_lossy()),
        arg("--prompt-root"),
        arg(env!("CARGO_MANIFEST_DIR")),
        arg("--state-dir"),
        arg(state_dir.to_string_lossy()),
        arg("run"),
        arg("--kind"),
        arg("review"),
        arg("--id"),
        arg("review-2"),
        arg("--title"),
        arg("Review PR 8"),
        arg("--repo"),
        arg(repo.path().to_string_lossy()),
    ]);
    assert_eq!(failed.status.code(), Some(75), "stderr: {}", stderr(&failed));
    let report: serde_json::Value = serde_json::from_slice(&failed.stdout).expect("report json");
    assert_eq!(report["outcome"], "RATE_LIMITED");
    assert_eq!(report["attempts"][0]["class"], "RATE_LIMITED");
}

#[test]
#[allow(clippy::too_many_lines)]
fn run_with_isolated_worktree_saves_patch_and_leaves_main_clean() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_dir = temp.path().join("state");
    let worktree_root = temp.path().join("worktrees");
    let config = write_config(temp.path(), "printf 'fixed\\n' > notes.txt", true);
    let repo = repo();
    // A dirty main checkout is left untouched; the worktree starts from committed HEAD only.
    std::fs::write(repo.path().join("dirty.txt"), "human work\n").expect("dirty main");

    let output = cli(&[
        arg("--config"),
        arg(config.to_string_lossy()),
        arg("--prompt-root"),
        arg(env!("CARGO_MANIFEST_DIR")),
        arg("--state-dir"),
        arg(state_dir.to_string_lossy()),
        arg("run"),
        arg("--kind"),
        arg("ci_repair"),
        arg("--id"),
        arg("task/1"),
        arg("--title"),
        arg("Repair in isolated worktree"),
        arg("--repo"),
        arg(repo.path().to_string_lossy()),
        arg("--worktree-root"),
        arg(worktree_root.to_string_lossy()),
    ]);
    let report = assert_success(&output);
    let report: serde_json::Value = serde_json::from_str(&report).expect("report json");
    assert_eq!(report["outcome"], "COMPLETED");
    let diagnostics = stderr(&output);
    assert!(diagnostics.contains("worktree:"));
    assert!(diagnostics.contains("patch:"));

    let patch_path = state_dir.join("patches").join("task-1.patch");
    let patch = std::fs::read_to_string(&patch_path).expect("saved patch");
    assert!(patch.contains("notes.txt"));
    assert!(patch.contains("+fixed"));
    assert!(diagnostics.contains("patch artifact:"));
    let artifact_path = state_dir.join("patches").join("task-1.json");
    let artifact: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&artifact_path).expect("artifact"))
            .expect("artifact json");
    assert_eq!(artifact["schema_version"], 1);
    assert_eq!(artifact["task_id"], "task/1");
    assert_eq!(artifact["kind"], "ci_repair");
    assert_eq!(artifact["base_sha"], artifact["source_head_sha"]);
    assert_eq!(artifact["checks"][0]["name"], "notes");
    assert_eq!(artifact["checks"][0]["passed"], true);
    assert_eq!(artifact["patch_sha256"].as_str().expect("sha").len(), 64);
    let base_sha = artifact["source_head_sha"].as_str().expect("head").to_owned();

    let checked = assert_success(&cli(&[
        arg("--state-dir"),
        arg(state_dir.to_string_lossy()),
        arg("artifact"),
        arg("check-patch"),
        arg("--artifact-file"),
        arg(artifact_path.to_string_lossy()),
        arg("--patch-file"),
        arg(patch_path.to_string_lossy()),
        arg("--head-sha"),
        arg(base_sha.clone()),
    ]));
    let checked: serde_json::Value = serde_json::from_str(&checked).expect("checked json");
    assert_eq!(checked["verified"], true);
    assert_eq!(checked["task_id"], "task/1");
    assert_eq!(checked["source_head_sha"], base_sha);

    let stale_check = cli(&[
        arg("artifact"),
        arg("check-patch"),
        arg("--artifact-file"),
        arg(artifact_path.to_string_lossy()),
        arg("--patch-file"),
        arg(patch_path.to_string_lossy()),
        arg("--head-sha"),
        arg("f".repeat(40)),
    ]);
    assert_eq!(stale_check.status.code(), Some(1));
    assert!(stderr(&stale_check).contains("stale patch artifact"));

    let tampered_patch = state_dir.join("tampered.patch");
    std::fs::write(&tampered_patch, "different patch").expect("tampered");
    let tampered_check = cli(&[
        arg("artifact"),
        arg("check-patch"),
        arg("--artifact-file"),
        arg(artifact_path.to_string_lossy()),
        arg("--patch-file"),
        arg(tampered_patch.to_string_lossy()),
        arg("--head-sha"),
        arg(base_sha.clone()),
    ]);
    assert_eq!(tampered_check.status.code(), Some(1));
    assert!(stderr(&tampered_check).contains("patch bytes do not match"));

    let described = assert_success(&cli(&[
        arg("artifact"),
        arg("describe-patch"),
        arg("--artifact-file"),
        arg(artifact_path.to_string_lossy()),
    ]));
    assert!(described.contains("Fission verified patch"));
    assert!(described.contains("`notes`"));
    assert!(!repo.path().join("notes.txt").exists());
    assert_eq!(
        std::fs::read_to_string(repo.path().join("dirty.txt")).expect("dirty preserved"),
        "human work\n"
    );
    let list = common::git(repo.path(), &["worktree", "list", "--porcelain"]);
    assert_eq!(
        list.lines().filter(|line| line.starts_with("worktree ")).count(),
        1
    );
    assert_eq!(std::fs::read_dir(&worktree_root).expect("root").count(), 0);

    // --keep-worktree leaves the isolated checkout registered for inspection.
    let kept = cli(&[
        arg("--config"),
        arg(config.to_string_lossy()),
        arg("--prompt-root"),
        arg(env!("CARGO_MANIFEST_DIR")),
        arg("--state-dir"),
        arg(state_dir.to_string_lossy()),
        arg("run"),
        arg("--kind"),
        arg("ci_repair"),
        arg("--id"),
        arg("task-2"),
        arg("--title"),
        arg("Repair and keep worktree"),
        arg("--repo"),
        arg(repo.path().to_string_lossy()),
        arg("--worktree-root"),
        arg(worktree_root.to_string_lossy()),
        arg("--keep-worktree"),
    ]);
    let report = assert_success(&kept);
    let report: serde_json::Value = serde_json::from_str(&report).expect("report json");
    assert_eq!(report["outcome"], "COMPLETED");
    assert!(stderr(&kept).contains("kept worktree:"));
    assert_eq!(std::fs::read_dir(&worktree_root).expect("root").count(), 1);
    let list = common::git(repo.path(), &["worktree", "list", "--porcelain"]);
    assert_eq!(
        list.lines().filter(|line| line.starts_with("worktree ")).count(),
        2
    );
}

#[cfg(unix)]
#[test]
fn github_commands_use_separated_clients_with_fake_gh() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let bin = temp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let log = temp.path().join("gh.log");
    let log_display = log.display();
    let script = bin.join("gh");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
for arg in "$@"; do printf '<%s>' "$arg"; done >> '{log_display}'
printf '\n' >> '{log_display}'
case "$1 $2" in
  "pr view") printf '%s' '{{"number":42,"title":"Repair engine","body":"Fixes #7","state":"OPEN","isDraft":false,"headRefName":"fix/pr","headRefOid":"abc123","baseRefName":"main","author":{{"login":"sjkim1127"}},"labels":[{{"name":"agent:free"}}],"mergeable":"MERGEABLE"}}' ;;
  "issue comment") printf '%s' 'https://github.com/o/r/issues/5#issuecomment-1' ;;
  "pr create") printf '%s' 'https://github.com/o/r/pull/9' ;;
  *) echo "unexpected args: $*" >&2; exit 64 ;;
esac
"#,
        ),
    )
    .expect("write fake gh");
    let mut permissions = std::fs::metadata(&script).expect("metadata").permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script, permissions).expect("chmod");

    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let envs = [("PATH", path.as_str())];

    let viewed = cli_env(
        &[
            arg("github"),
            arg("view-pr"),
            arg("--repo"),
            arg("o/r"),
            arg("--number"),
            arg("42"),
        ],
        &envs,
    );
    let pr: serde_json::Value = serde_json::from_str(&assert_success(&viewed)).expect("pr json");
    assert_eq!(pr["title"], "Repair engine");
    assert_eq!(pr["author"], "sjkim1127");
    assert_eq!(pr["labels"][0], "agent:free");

    let body_file = temp.path().join("body.txt");
    std::fs::write(&body_file, "ping @team\n").expect("body");
    let commented = cli_env(
        &[
            arg("github"),
            arg("post-comment"),
            arg("--repo"),
            arg("o/r"),
            arg("--target"),
            arg("issue:5"),
            arg("--body-file"),
            arg(body_file.to_string_lossy()),
        ],
        &envs,
    );
    let comment: serde_json::Value = serde_json::from_str(&assert_success(&commented)).expect("comment json");
    assert_eq!(comment["url"], "https://github.com/o/r/issues/5#issuecomment-1");

    let created = cli_env(
        &[
            arg("github"),
            arg("create-draft-pr"),
            arg("--repo"),
            arg("o/r"),
            arg("--title"),
            arg("Draft @team"),
            arg("--body-file"),
            arg(body_file.to_string_lossy()),
            arg("--head"),
            arg("agent/fix"),
            arg("--base"),
            arg("main"),
        ],
        &envs,
    );
    let created: serde_json::Value = serde_json::from_str(&assert_success(&created)).expect("created json");
    assert_eq!(created["number"], 9);
    assert_eq!(created["url"], "https://github.com/o/r/pull/9");

    let logged = std::fs::read_to_string(&log).expect("gh log");
    assert!(logged.contains("<pr><view><42><--repo><o/r>"));
    assert!(logged.contains("<issue><comment><5><--body><ping @\u{200b}team\n><--repo><o/r>"));
    assert!(logged.contains("<pr><create><--repo><o/r><--draft><--title><Draft @\u{200b}team>"));
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn task_commands_build_pr_and_ci_tasks() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let bin = temp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let script = bin.join("gh");
    let head_sha = "a".repeat(40);
    let base_sha = "b".repeat(40);
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
case "$1 $2" in
  "pr view") printf '%s' '{{"number":42,"title":"Repair engine","body":"Fixes #7","state":"OPEN","isDraft":false,"headRefName":"fix/pr","headRefOid":"{head_sha}","baseRefName":"main","baseRefOid":"{base_sha}","author":{{"login":"sjkim1127"}},"labels":[{{"name":"agent:free"}}],"mergeable":"MERGEABLE"}}' ;;
  *) echo "unexpected args: $*" >&2; exit 64 ;;
esac
"#,
        ),
    )
    .expect("write fake gh");
    let mut permissions = std::fs::metadata(&script).expect("metadata").permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script, permissions).expect("chmod");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    let envs = [("PATH", path.as_str())];

    let pr_task = assert_success(&cli_env(
        &[
            arg("task"),
            arg("pr"),
            arg("--repo"),
            arg("o/r"),
            arg("--number"),
            arg("42"),
            arg("--seed"),
            arg("9"),
            arg("--expected-head-sha"),
            arg(head_sha.clone()),
        ],
        &envs,
    ));
    let pr_task: serde_json::Value = serde_json::from_str(&pr_task).expect("task json");
    assert_eq!(pr_task["kind"], "review");
    assert_eq!(pr_task["id"], format!("pr-review-o-r-42-{}", "a".repeat(12)));
    assert_eq!(pr_task["metadata"]["repo"], "o/r");
    assert_eq!(pr_task["metadata"]["pr_number"], "42");
    assert_eq!(pr_task["metadata"]["head_sha"], head_sha);
    assert_eq!(pr_task["metadata"]["base_sha"], base_sha);
    assert_eq!(pr_task["subject"], "pr:42");
    let task_file = temp.path().join("pr-task.json");
    std::fs::write(&task_file, serde_json::to_string_pretty(&pr_task).expect("task")).expect("save");

    let state_dir = temp.path().join("state");
    let enqueue_args = || -> Output {
        cli_env(
            &[
                arg("--state-dir"),
                arg(state_dir.to_string_lossy()),
                arg("enqueue-task"),
                arg("--task-file"),
                arg(task_file.to_string_lossy()),
            ],
            &envs,
        )
    };
    assert_eq!(assert_success(&enqueue_args()).trim(), "added");
    assert_eq!(assert_success(&enqueue_args()).trim(), "duplicate");
    let _ = path;

    let event_file = temp.path().join("workflow_run.json");
    std::fs::write(
        &event_file,
        serde_json::json!({
            "repository": {"full_name": "o/r"},
            "workflow_run": {
                "id": 9001,
                "name": "CI",
                "conclusion": "failure",
                "head_sha": head_sha,
                "head_branch": "fix/pr",
                "run_attempt": 2,
                "html_url": "https://github.com/o/r/actions/runs/9001",
                "pull_requests": [{"number": 42}]
            }
        })
        .to_string(),
    )
    .expect("event");
    let log_file = temp.path().join("failure.log");
    std::fs::write(&log_file, "error: clippy failed\n").expect("log");
    let ci_task = assert_success(&cli(&[
        arg("task"),
        arg("ci-event"),
        arg("--event-name"),
        arg("workflow_run"),
        arg("--repo"),
        arg("o/r"),
        arg("--event-file"),
        arg(event_file.to_string_lossy()),
        arg("--log-file"),
        arg(log_file.to_string_lossy()),
        arg("--seed"),
        arg("3"),
        arg("--priority"),
        arg("91"),
        arg("--expected-head-sha"),
        arg("a".repeat(40)),
    ]));
    let ci_task: serde_json::Value = serde_json::from_str(&ci_task).expect("ci task json");
    assert_eq!(ci_task["kind"], "ci_repair");
    assert_eq!(
        ci_task["id"],
        format!("ci-repair-o-r-9001-workflow-{}", "a".repeat(12))
    );
    assert_eq!(ci_task["metadata"]["run_id"], "9001");
    assert_eq!(ci_task["metadata"]["pr_number"], "42");
    assert_eq!(ci_task["priority"], 91);
    assert_eq!(ci_task["seed"], 3);
    assert!(
        ci_task["body"]
            .as_str()
            .expect("body")
            .contains("error: clippy failed")
    );
    let stale = cli(&[
        arg("task"),
        arg("ci-event"),
        arg("--event-name"),
        arg("workflow_run"),
        arg("--repo"),
        arg("o/r"),
        arg("--event-file"),
        arg(event_file.to_string_lossy()),
        arg("--expected-head-sha"),
        arg("f".repeat(40)),
    ]);
    assert_eq!(stale.status.code(), Some(1));
    assert!(stderr(&stale).contains("stale CI failure head"));

    let failure_file = temp.path().join("failure.json");
    std::fs::write(
        &failure_file,
        serde_json::json!({
            "workflow": "CI",
            "job": "Test",
            "conclusion": "timed_out",
            "head_sha": head_sha,
            "pull_request": 42,
            "log_excerpt": "timeout"
        })
        .to_string(),
    )
    .expect("failure json");
    let direct = assert_success(&cli(&[
        arg("task"),
        arg("ci-failure"),
        arg("--repo"),
        arg("o/r"),
        arg("--input-file"),
        arg(failure_file.to_string_lossy()),
    ]));
    let direct: serde_json::Value = serde_json::from_str(&direct).expect("failure task");
    assert_eq!(direct["kind"], "ci_repair");
    assert_eq!(direct["metadata"]["job"], "Test");
    assert_eq!(direct["metadata"]["conclusion"], "timed_out");
}

#[cfg(unix)]
#[test]
#[allow(clippy::too_many_lines)]
fn structured_review_report_is_saved_and_published_only_for_current_head() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let state_dir = temp.path().join("state");
    let worktree_root = temp.path().join("worktrees");
    let head_sha = "a".repeat(40);
    let base_sha = "b".repeat(40);
    let repo = repo();

    let provider_script = r#"printf '%s' '{"summary":"Looks good for @team","verdict":"comment","findings":[{"severity":"low","title":"Note","file":"src/lib.rs","line":1,"description":"Minor note"}]}'"#;
    let config = write_review_config(temp.path(), provider_script);

    // Fake gh supports reading the PR (head controlled by FAKE_HEAD) and posting comments.
    let bin = temp.path().join("bin");
    std::fs::create_dir_all(&bin).expect("bin");
    let log = temp.path().join("gh.log");
    let log_display = log.display();
    let script = bin.join("gh");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
for arg in "$@"; do printf '<%s>' "$arg"; done >> '{log_display}'
printf '\n' >> '{log_display}'
case "$1 $2" in
  "pr view")
    head='{{FAKE_HEAD}}'
    if [ -n "$FAKE_HEAD" ]; then head="$FAKE_HEAD"; fi
    printf '%s' "{{\"number\":42,\"title\":\"Repair engine\",\"body\":\"Fixes #7\",\"state\":\"OPEN\",\"isDraft\":false,\"headRefName\":\"fix/pr\",\"headRefOid\":\"$head\",\"baseRefName\":\"main\",\"baseRefOid\":\"{base_sha}\"}}"
    ;;
  "pr comment") printf '%s' 'https://github.com/o/r/pull/42#issuecomment-1' ;;
  *) echo "unexpected args: $*" >&2; exit 64 ;;
esac
"#,
        ),
    )
    .expect("write fake gh");
    let mut permissions = std::fs::metadata(&script).expect("metadata").permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&script, permissions).expect("chmod");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());

    // Build the PR review task using a separate fake gh (read-only command).
    let task_bin = temp.path().join("task-bin");
    std::fs::create_dir_all(&task_bin).expect("task-bin");
    let task_script = task_bin.join("gh");
    std::fs::write(
        &task_script,
        format!(
            r#"#!/bin/sh
printf '%s' '{{"number":42,"title":"Repair engine","body":"Fixes #7","state":"OPEN","isDraft":false,"headRefName":"fix/pr","headRefOid":"{head_sha}","baseRefName":"main","baseRefOid":"{base_sha}","author":{{"login":"sjkim1127"}},"labels":[],"mergeable":"MERGEABLE"}}'
"#,
        ),
    )
    .expect("write task gh");
    let mut permissions = std::fs::metadata(&task_script).expect("metadata").permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&task_script, permissions).expect("chmod");
    let task_path = format!(
        "{}:{}",
        task_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let task_json = assert_success(&cli_env(
        &[
            arg("task"),
            arg("pr"),
            arg("--repo"),
            arg("o/r"),
            arg("--number"),
            arg("42"),
            arg("--seed"),
            arg("1"),
        ],
        &[("PATH", task_path.as_str())],
    ));
    let task_file = temp.path().join("task.json");
    std::fs::write(&task_file, task_json).expect("save task");

    let run = cli(&[
        arg("--config"),
        arg(config.to_string_lossy()),
        arg("--prompt-root"),
        arg(env!("CARGO_MANIFEST_DIR")),
        arg("--state-dir"),
        arg(state_dir.to_string_lossy()),
        arg("run-task"),
        arg("--task-file"),
        arg(task_file.to_string_lossy()),
        arg("--repo"),
        arg(repo.path().to_string_lossy()),
        arg("--worktree-root"),
        arg(worktree_root.to_string_lossy()),
        arg("--base"),
        arg("HEAD"),
    ]);
    let report = assert_success(&run);
    let report: serde_json::Value = serde_json::from_str(&report).expect("report json");
    assert_eq!(report["outcome"], "COMPLETED");
    assert!(report.get("output").is_none());
    assert!(stderr(&run).contains("review report:"));
    let report_path = state_dir
        .join("reviews")
        .join(format!("pr-review-o-r-42-{}.json", "a".repeat(12)));
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&report_path).expect("review report"))
            .expect("review report json");
    assert_eq!(saved["schema_version"], 1);
    assert_eq!(saved["repo"], "o/r");
    assert_eq!(saved["pr_number"], 42);
    assert_eq!(saved["head_sha"], head_sha);
    assert_eq!(saved["analysis"]["verdict"], "comment");
    assert_eq!(
        saved["analysis"]["findings"].as_array().expect("findings").len(),
        1
    );
    assert!(
        saved["analysis"]["summary"]
            .as_str()
            .expect("summary")
            .contains("@team")
    );

    let publish = cli_env(
        &[
            arg("--state-dir"),
            arg(state_dir.to_string_lossy()),
            arg("github"),
            arg("publish-review"),
            arg("--repo"),
            arg("o/r"),
            arg("--report-file"),
            arg(report_path.to_string_lossy()),
        ],
        &[("PATH", path.as_str()), ("FAKE_HEAD", head_sha.as_str())],
    );
    let published = assert_success(&publish);
    let published: serde_json::Value = serde_json::from_str(&published).expect("published json");
    assert_eq!(published["pr_number"], 42);
    assert_eq!(published["head_sha"], head_sha);
    let logged = std::fs::read_to_string(&log).expect("gh log");
    assert!(logged.contains("<pr><view><42><--repo><o/r>"));
    assert!(logged.contains("<pr><comment><42><--body><## Fission review"));
    assert!(logged.contains("@\u{200b}team"));

    // A new PR head makes the saved report stale; the publisher must not post.
    let before_len = logged.len();
    let stale = cli_env(
        &[
            arg("--state-dir"),
            arg(state_dir.to_string_lossy()),
            arg("github"),
            arg("publish-review"),
            arg("--repo"),
            arg("o/r"),
            arg("--report-file"),
            arg(report_path.to_string_lossy()),
        ],
        &[("PATH", path.as_str()), ("FAKE_HEAD", "b".repeat(40).as_str())],
    );
    assert_eq!(stale.status.code(), Some(1));
    assert!(stderr(&stale).contains("stale review report"));
    let logged_after = std::fs::read_to_string(&log).expect("gh log");
    assert!(!logged_after[before_len..].contains("<pr><comment>"));
}
