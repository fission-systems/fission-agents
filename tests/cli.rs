mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::repo;
use fission_agents::core::policy::{
    CheckConfig, Config, ModelConfig, ModelTier, ProviderConfig, RateLimitConfig, VerificationProfile,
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
    let script = bin.join("gh");
    std::fs::write(
        &script,
        format!(
            r#"#!/bin/sh
for arg in "$@"; do printf '<%s>' "$arg"; done >> '{log}'
printf '\n' >> '{log}'
case "$1 $2" in
  "pr view") printf '%s' '{{"number":42,"title":"Repair engine","body":"Fixes #7","state":"OPEN","isDraft":false,"headRefName":"fix/pr","headRefOid":"abc123","baseRefName":"main","author":{{"login":"sjkim1127"}},"labels":[{{"name":"agent:free"}}],"mergeable":"MERGEABLE"}}' ;;
  "issue comment") printf '%s' 'https://github.com/o/r/issues/5#issuecomment-1' ;;
  "pr create") printf '%s' 'https://github.com/o/r/pull/9' ;;
  *) echo "unexpected args: $*" >&2; exit 64 ;;
esac
"#,
            log = log.display()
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
