use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};

use fission_agents::agents::AgentRegistry;
use fission_agents::contracts::patch::PatchArtifact;
use fission_agents::contracts::review::{ReviewAnalysis, ReviewReport};
use fission_agents::core::engine::{Engine, TaskReport};
use fission_agents::core::model_router::ModelRouter;
use fission_agents::core::policy::{Config, OutputContract};
use fission_agents::core::prompts::{PromptBuilder, PromptLibrary};
use fission_agents::core::scheduler::{QueueCounts, QueueEntry, SchedulerState};
use fission_agents::core::state::StateStore;
use fission_agents::core::task::{Task, TaskKind};
use fission_agents::core::telemetry::{self, Outcome};
use fission_agents::core::time::{Clock, SystemClock};
use fission_agents::error::{AgentError, Result};
use fission_agents::integrations::github::{
    DraftPullRequest, GhCli, GitHubReader, GitHubTarget, GitHubWriter,
};
use fission_agents::integrations::worktree::{Worktree, WorktreeManager, sanitize_task_id};
use fission_agents::providers::ProviderRegistry;
use fission_agents::tasks::ci::{CiFailure, CiTaskOptions, build_ci_repair_task};
use fission_agents::tasks::pr::{PrTaskOptions, build_pr_task};

#[derive(Parser)]
#[command(
    name = "fission-agents",
    version,
    about = "Shared free-model execution engine for Fission maintenance agents"
)]
struct Cli {
    /// Path to a policy/config JSON file; the embedded default is used when omitted.
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Root directory used to resolve prompt paths; defaults to the current directory.
    #[arg(long, global = true, value_name = "DIR")]
    prompt_root: Option<PathBuf>,
    /// Directory holding queue.json, router.json and metrics.jsonl.
    #[arg(
        long,
        global = true,
        value_name = "DIR",
        default_value = ".fission-agents-state"
    )]
    state_dir: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Validate the configuration and check that every prompt can be loaded.
    ValidateConfig,
    /// List the configured maintenance agents.
    ListAgents {
        #[arg(long)]
        json: bool,
    },
    /// Show routing policy, prompt path and model rotation order for one task kind.
    Route {
        #[arg(long)]
        kind: String,
        #[arg(long, default_value_t = 0)]
        seed: u64,
    },
    /// Add a task to the persistent queue (idempotent by task id).
    Enqueue {
        #[command(flatten)]
        task: TaskArgs,
    },
    /// Show queue counts and entries.
    QueueStatus {
        #[arg(long)]
        json: bool,
    },
    /// Reserve one task from the queue and print it as JSON.
    Reserve {
        #[arg(long, default_value = "manual")]
        worker: String,
    },
    /// Record a terminal outcome for a reserved task.
    Complete {
        #[arg(long)]
        id: String,
        #[arg(long)]
        outcome: String,
    },
    /// Put a failed, cancelled or completed task back in the queue.
    Requeue {
        #[arg(long)]
        id: String,
    },
    /// Cancel a task that is not currently running.
    Cancel {
        #[arg(long)]
        id: String,
    },
    /// Execute one task immediately in a clean checkout and print its report as JSON.
    Run {
        #[command(flatten)]
        task: TaskArgs,
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[command(flatten)]
        worktree: WorktreeArgs,
    },
    /// Reserve one queued task, execute it and record its outcome.
    Tick {
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[arg(long, default_value = "local-worker")]
        worker: String,
        /// Show the task that would be reserved without changing state.
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        worktree: WorktreeArgs,
    },
    /// Summarise telemetry as a Markdown table.
    Report {
        #[arg(long)]
        json: bool,
    },
    /// Read pull requests/issues and post comments or draft PRs via the GitHub adapter.
    #[command(name = "github")]
    GitHub {
        #[command(subcommand)]
        command: GitHubCommand,
    },
    /// Build task JSON from GitHub PR or CI failure inputs.
    #[command(name = "task")]
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },
    /// Verify or describe verified patch artifacts.
    #[command(name = "artifact")]
    Artifact {
        #[command(subcommand)]
        command: ArtifactCommand,
    },
    /// Add a task from a JSON file produced by `task` commands.
    #[command(name = "enqueue-task")]
    EnqueueTask {
        #[arg(long)]
        task_file: PathBuf,
    },
    /// Execute a task from a JSON file immediately (isolated worktree supported).
    #[command(name = "run-task")]
    RunTask {
        #[arg(long)]
        task_file: PathBuf,
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        #[command(flatten)]
        worktree: WorktreeArgs,
    },
}

#[derive(Subcommand)]
enum TaskCommand {
    /// Build a task from a PR fetched through the read-only GitHub adapter.
    Pr {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        number: u64,
        #[arg(long, default_value = "review")]
        kind: String,
        #[arg(long, default_value_t = 0)]
        seed: u64,
        /// Include draft PRs instead of skipping them.
        #[arg(long)]
        allow_draft: bool,
        /// Reject the task when the PR head no longer matches this SHA.
        #[arg(long)]
        expected_head_sha: Option<String>,
    },
    /// Build a CI repair task from a GitHub `workflow_run` or `check_run` event file.
    CiEvent {
        #[arg(long)]
        event_name: String,
        #[arg(long)]
        repo: String,
        #[arg(long)]
        event_file: PathBuf,
        /// Optional failing log text fetched by the caller; bounded when embedded.
        #[arg(long)]
        log_file: Option<PathBuf>,
        #[arg(long, default_value_t = 0)]
        seed: u64,
        #[arg(long)]
        priority: Option<u8>,
        #[arg(long)]
        expected_head_sha: Option<String>,
        #[arg(long)]
        expected_pr_number: Option<u64>,
    },
    /// Build a CI repair task directly from a `CiFailure` JSON file.
    CiFailure {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        input_file: PathBuf,
        #[arg(long)]
        log_file: Option<PathBuf>,
        #[arg(long, default_value_t = 0)]
        seed: u64,
        #[arg(long)]
        priority: Option<u8>,
        #[arg(long)]
        expected_head_sha: Option<String>,
        #[arg(long)]
        expected_pr_number: Option<u64>,
    },
}

#[derive(Subcommand)]
enum ArtifactCommand {
    /// Verify patch bytes and the current head SHA against a patch artifact.
    CheckPatch {
        #[arg(long)]
        artifact_file: PathBuf,
        #[arg(long)]
        patch_file: PathBuf,
        #[arg(long)]
        head_sha: String,
    },
    /// Print Markdown provenance notes for a verified patch artifact.
    DescribePatch {
        #[arg(long)]
        artifact_file: PathBuf,
    },
}

#[derive(Subcommand)]
enum GitHubCommand {
    /// Read a pull request (uses a read-only client; set `GH_TOKEN` to a read-only token).
    ViewPr {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        number: u64,
    },
    /// Read an issue (uses a read-only client; set `GH_TOKEN` to a read-only token).
    ViewIssue {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        number: u64,
    },
    /// Post a comment (write client; use only in a separate write-token job).
    PostComment {
        #[arg(long)]
        repo: String,
        /// Target such as `pr:123` or `issue:45`.
        #[arg(long)]
        target: String,
        #[arg(long)]
        body_file: PathBuf,
    },
    /// Open a draft pull request from an existing branch (write client; separate write job).
    CreateDraftPr {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        body_file: PathBuf,
        #[arg(long)]
        head: String,
        #[arg(long)]
        base: String,
    },
    /// Recheck the current PR head and post a structured review report (write client).
    PublishReview {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        report_file: PathBuf,
    },
}

#[derive(Args, Clone)]
struct WorktreeArgs {
    /// Create an isolated detached worktree under DIR instead of running in --repo itself.
    #[arg(long, value_name = "DIR")]
    worktree_root: Option<PathBuf>,
    /// Git commit-ish checked out for the isolated worktree.
    #[arg(long, default_value = "HEAD")]
    base: String,
    /// Keep the isolated worktree after the run instead of removing it.
    #[arg(long)]
    keep_worktree: bool,
}

#[derive(Args)]
struct TaskArgs {
    #[arg(long)]
    kind: String,
    #[arg(long)]
    id: String,
    #[arg(long, default_value = "")]
    title: String,
    #[arg(long, default_value = "")]
    body: String,
    #[arg(long)]
    body_file: Option<PathBuf>,
    #[arg(long)]
    subject: Option<String>,
    #[arg(long)]
    priority: Option<u8>,
    /// Extra prompt context as KEY=VALUE; may be repeated.
    #[arg(long = "meta", value_name = "KEY=VALUE")]
    metadata: Vec<String>,
    /// Rotates preferred model order, for example the GitHub run number.
    #[arg(long, default_value_t = 0)]
    seed: u64,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::from(1)
        }
    }
}

#[allow(clippy::too_many_lines)]
fn run(cli: Cli) -> Result<i32> {
    let config = load_config(cli.config.as_deref())?;
    let prompt_root = match cli.prompt_root {
        Some(root) => Some(root),
        None => std::env::current_dir().ok(),
    };
    let store = StateStore::new(cli.state_dir);
    let clock = SystemClock;

    match cli.command {
        Command::ValidateConfig => {
            let registry = AgentRegistry::new(&config)?;
            let library = PromptLibrary::new(prompt_root);
            for (_, agent) in registry.iter() {
                library.load(&agent.prompt)?;
            }
            library.load("prompts/_guardrails.md")?;
            println!(
                "config OK: {} agents, {} models, {} providers, {} verification profiles",
                registry.iter().count(),
                config.models.len(),
                config.providers.len(),
                config.verification_profiles.len()
            );
            Ok(0)
        }
        Command::ListAgents { json } => {
            let registry = AgentRegistry::new(&config)?;
            if json {
                let rows: Vec<_> = registry
                    .iter()
                    .map(|(kind, agent)| {
                        serde_json::json!({
                            "kind": kind.as_str(),
                            "name": agent.name,
                            "phase": kind.phase(),
                            "fission_specific": kind.is_fission_specific(),
                            "priority": agent.priority,
                            "model_tier": agent.model_tier,
                            "verification": agent.verification,
                            "requires_edits": agent.requires_edits,
                            "autonomy": agent.autonomy,
                            "prompt": agent.prompt,
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rows).map_err(|source| AgentError::Json {
                        path: PathBuf::from("<stdout>"),
                        source
                    })?
                );
            } else {
                println!(
                    "{:<27} {:<30} {:<4} {:<8} {:<5} {:<10} verification",
                    "kind", "agent", "prio", "tier", "phase", "edits"
                );
                for (kind, agent) in registry.iter() {
                    println!(
                        "{:<27} {:<30} {:<4} {:<8} {:<5} {:<10} {}",
                        kind.as_str(),
                        agent.name,
                        agent.priority,
                        format!("{:?}", agent.model_tier).to_lowercase(),
                        kind.phase(),
                        agent.requires_edits,
                        agent.verification
                    );
                }
            }
            Ok(0)
        }
        Command::Route { kind, seed } => {
            let kind = parse_kind(&kind)?;
            let agent = config.agent(kind)?;
            let router = ModelRouter::from_config(&config)?;
            let models: Vec<&str> = router
                .ordered_candidates(agent.model_tier, seed)
                .into_iter()
                .map(|model| model.id.as_str())
                .collect();
            let value = serde_json::json!({
                "kind": kind.as_str(),
                "agent": agent.name,
                "priority": agent.priority,
                "phase": kind.phase(),
                "fission_specific": kind.is_fission_specific(),
                "prompt": agent.prompt,
                "verification": agent.verification,
                "autonomy": agent.autonomy,
                "requires_edits": agent.requires_edits,
                "limits": {
                    "max_attempts": agent.max_attempts,
                    "max_invocations": agent.max_invocations,
                    "max_repair_rounds": agent.max_repair_rounds,
                    "max_llm_requests": agent.max_llm_requests,
                    "budget_seconds": agent.budget_seconds,
                    "timeout_seconds": agent.timeout_seconds,
                },
                "model_order": models,
            });
            println!(
                "{}",
                serde_json::to_string_pretty(&value).map_err(|source| AgentError::Json {
                    path: PathBuf::from("<stdout>"),
                    source
                })?
            );
            Ok(0)
        }
        Command::Enqueue { task } => {
            let task = build_task(task)?;
            let agent = config.agent(task.kind)?;
            let now = clock.now();
            let mut state = store.load_scheduler()?;
            let result = state.enqueue(task, agent.priority, now)?;
            if result == fission_agents::core::scheduler::EnqueueResult::Added {
                store.save_scheduler(&state)?;
            }
            let label = match result {
                fission_agents::core::scheduler::EnqueueResult::Added => "added",
                fission_agents::core::scheduler::EnqueueResult::Duplicate => "duplicate",
            };
            println!("{label}");
            eprintln!(
                "queue: {} queued, {} running, {} failed",
                state.counts().queued,
                state.counts().running,
                state.counts().failed
            );
            Ok(0)
        }
        Command::QueueStatus { json } => {
            let state = store.load_scheduler()?;
            let counts = state.counts();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "counts": counts,
                        "entries": state.entries.values().collect::<Vec<&QueueEntry>>(),
                    }))
                    .map_err(|source| AgentError::Json {
                        path: PathBuf::from("<stdout>"),
                        source
                    })?
                );
            } else {
                print_counts(counts, &state);
            }
            Ok(0)
        }
        Command::Reserve { worker } => {
            let mut state = store.load_scheduler()?;
            let reserved = state.reserve(&config.scheduler, &worker, clock.now());
            if reserved.is_some() {
                store.save_scheduler(&state)?;
            }
            println!(
                "{}",
                serde_json::to_string_pretty(&reserved).map_err(|source| AgentError::Json {
                    path: PathBuf::from("<stdout>"),
                    source
                })?
            );
            Ok(0)
        }
        Command::Complete { id, outcome } => {
            let outcome = Outcome::parse(&outcome)
                .ok_or_else(|| AgentError::State(format!("unknown outcome `{outcome}`")))?;
            let mut state = store.load_scheduler()?;
            state.complete(&id, outcome, clock.now())?;
            store.save_scheduler(&state)?;
            eprintln!(
                "task `{id}` -> {}",
                state.get(&id).map_or("unknown", |entry| {
                    match entry.status {
                        fission_agents::core::scheduler::QueueStatus::Queued => "queued",
                        fission_agents::core::scheduler::QueueStatus::Running => "running",
                        fission_agents::core::scheduler::QueueStatus::Completed => "completed",
                        fission_agents::core::scheduler::QueueStatus::Failed => "failed",
                        fission_agents::core::scheduler::QueueStatus::Cancelled => "cancelled",
                    }
                })
            );
            Ok(0)
        }
        Command::Requeue { id } => {
            let mut state = store.load_scheduler()?;
            state.requeue(&id, clock.now())?;
            store.save_scheduler(&state)?;
            eprintln!("task `{id}` requeued");
            Ok(0)
        }
        Command::Cancel { id } => {
            let mut state = store.load_scheduler()?;
            state.cancel(&id, clock.now())?;
            store.save_scheduler(&state)?;
            eprintln!("task `{id}` cancelled");
            Ok(0)
        }
        Command::Run { task, repo, worktree } => {
            let task = build_task(task)?;
            let engine = build_engine(&config, prompt_root.as_deref())?;
            metrics_root(&store)?;
            let report = execute_task(&engine, &store, &task, &repo, &worktree, &clock)?;
            record_report(&store, &report)?;
            print_report(&report)?;
            Ok(report.exit_code())
        }
        Command::Tick {
            repo,
            worker,
            dry_run,
            worktree,
        } => {
            let mut scheduler = store.load_scheduler()?;
            let now = clock.now();
            if dry_run {
                let mut preview = scheduler.clone();
                let reserved = preview.reserve(&config.scheduler, &worker, now);
                println!(
                    "{}",
                    serde_json::to_string_pretty(&reserved).map_err(|source| AgentError::Json {
                        path: PathBuf::from("<stdout>"),
                        source
                    })?
                );
                return Ok(0);
            }
            let Some(task) = scheduler.reserve(&config.scheduler, &worker, now) else {
                eprintln!(
                    "nothing reserved: {} queued, {} running (max_concurrent {}, daily cap {})",
                    scheduler.counts().queued,
                    scheduler.counts().running,
                    config.scheduler.max_concurrent,
                    config.scheduler.max_daily_tasks
                );
                println!("null");
                return Ok(0);
            };
            store.save_scheduler(&scheduler)?;
            let engine = build_engine(&config, prompt_root.as_deref())?;
            let result = execute_task(&engine, &store, &task, &repo, &worktree, &clock);
            let report = match result {
                Ok(report) => report,
                Err(error) => {
                    let _ = scheduler.fail(&task.id, error.to_string(), clock.now());
                    let _ = store.save_scheduler(&scheduler);
                    return Err(error);
                }
            };
            record_report(&store, &report)?;
            scheduler.complete(&task.id, report.outcome, clock.now())?;
            store.save_scheduler(&scheduler)?;
            print_report(&report)?;
            Ok(report.exit_code())
        }
        Command::Report { json } => {
            let records = telemetry::read_records(&store.metrics_path())?;
            let rows = telemetry::summarize(&records);
            if json {
                println!("{}", pretty_json(&rows)?);
            } else {
                print!("{}", telemetry::render_summary(&rows));
            }
            Ok(0)
        }
        Command::Task { command } => match command {
            TaskCommand::Pr {
                repo,
                number,
                kind,
                seed,
                allow_draft,
                expected_head_sha,
            } => {
                let kind = parse_kind(&kind)?;
                let gh = GhCli::read_only();
                let pr = gh.get_pull_request(&repo, number)?;
                let task = build_pr_task(
                    &repo,
                    kind,
                    &pr,
                    &PrTaskOptions {
                        seed,
                        priority: None,
                        allow_draft,
                        expected_head_sha,
                    },
                )?;
                println!("{}", pretty_json(&task)?);
                Ok(0)
            }
            TaskCommand::CiEvent {
                event_name,
                repo,
                event_file,
                log_file,
                seed,
                priority,
                expected_head_sha,
                expected_pr_number,
            } => {
                let text = read_text_file(&event_file)?;
                let event: serde_json::Value =
                    serde_json::from_str(&text).map_err(|source| AgentError::Json {
                        path: event_file,
                        source,
                    })?;
                let mut failure = CiFailure::from_event(&event_name, &repo, &event)?;
                if let Some(log_file) = log_file {
                    failure = failure.with_log(&read_text_file(&log_file)?);
                }
                let task = build_ci_repair_task(
                    &repo,
                    &failure,
                    &CiTaskOptions {
                        seed,
                        priority,
                        expected_head_sha,
                        expected_pr_number,
                    },
                )?;
                println!("{}", pretty_json(&task)?);
                Ok(0)
            }
            TaskCommand::CiFailure {
                repo,
                input_file,
                log_file,
                seed,
                priority,
                expected_head_sha,
                expected_pr_number,
            } => {
                let text = read_text_file(&input_file)?;
                let mut failure: CiFailure =
                    serde_json::from_str(&text).map_err(|source| AgentError::Json {
                        path: input_file,
                        source,
                    })?;
                if let Some(log_file) = log_file {
                    failure = failure.with_log(&read_text_file(&log_file)?);
                }
                let task = build_ci_repair_task(
                    &repo,
                    &failure,
                    &CiTaskOptions {
                        seed,
                        priority,
                        expected_head_sha,
                        expected_pr_number,
                    },
                )?;
                println!("{}", pretty_json(&task)?);
                Ok(0)
            }
        },
        Command::Artifact { command } => match command {
            ArtifactCommand::CheckPatch {
                artifact_file,
                patch_file,
                head_sha,
            } => {
                let artifact = PatchArtifact::load(&artifact_file)?;
                let patch = std::fs::read(&patch_file).map_err(|source| AgentError::Io {
                    path: patch_file,
                    source,
                })?;
                artifact.verify_patch(&patch, &head_sha)?;
                println!(
                    "{}",
                    pretty_json(&serde_json::json!({
                        "verified": true,
                        "task_id": artifact.task_id,
                        "kind": artifact.kind,
                        "source_head_sha": artifact.source_head_sha,
                        "patch_sha256": artifact.patch_sha256,
                        "checks": artifact.checks.len(),
                    }))?
                );
                Ok(0)
            }
            ArtifactCommand::DescribePatch { artifact_file } => {
                let artifact = PatchArtifact::load(&artifact_file)?;
                println!("{}", artifact.render_markdown());
                Ok(0)
            }
        },
        Command::EnqueueTask { task_file } => {
            let task = load_task_file(&task_file)?;
            let agent = config.agent(task.kind)?;
            let now = clock.now();
            let mut state = store.load_scheduler()?;
            let result = state.enqueue(task, agent.priority, now)?;
            if result == fission_agents::core::scheduler::EnqueueResult::Added {
                store.save_scheduler(&state)?;
            }
            let label = match result {
                fission_agents::core::scheduler::EnqueueResult::Added => "added",
                fission_agents::core::scheduler::EnqueueResult::Duplicate => "duplicate",
            };
            println!("{label}");
            Ok(0)
        }
        Command::RunTask {
            task_file,
            repo,
            worktree,
        } => {
            let task = load_task_file(&task_file)?;
            let engine = build_engine(&config, prompt_root.as_deref())?;
            metrics_root(&store)?;
            let report = execute_task(&engine, &store, &task, &repo, &worktree, &clock)?;
            record_report(&store, &report)?;
            print_report(&report)?;
            Ok(report.exit_code())
        }
        Command::GitHub { command } => match command {
            GitHubCommand::ViewPr { repo, number } => {
                let gh = GhCli::read_only();
                let pr = gh.get_pull_request(&repo, number)?;
                println!("{}", pretty_json(&pr)?);
                Ok(0)
            }
            GitHubCommand::ViewIssue { repo, number } => {
                let gh = GhCli::read_only();
                let issue = gh.get_issue(&repo, number)?;
                println!("{}", pretty_json(&issue)?);
                Ok(0)
            }
            GitHubCommand::PostComment {
                repo,
                target,
                body_file,
            } => {
                let target = GitHubTarget::parse(&target).ok_or_else(|| {
                    AgentError::GitHub(format!("invalid target `{target}` (expected pr:N or issue:N)"))
                })?;
                let body = read_text_file(&body_file)?;
                let gh = GhCli::read_write();
                let url = gh.post_comment(&repo, target, &body)?;
                println!("{}", pretty_json(&serde_json::json!({ "url": url }))?);
                Ok(0)
            }
            GitHubCommand::CreateDraftPr {
                repo,
                title,
                body_file,
                head,
                base,
            } => {
                let body = read_text_file(&body_file)?;
                let gh = GhCli::read_write();
                let created = gh.create_draft_pull_request(
                    &repo,
                    &DraftPullRequest {
                        title,
                        body,
                        head,
                        base,
                    },
                )?;
                println!("{}", pretty_json(&created)?);
                Ok(0)
            }
            GitHubCommand::PublishReview { repo, report_file } => {
                let report = ReviewReport::load(&report_file)?;
                if report.repo != repo {
                    return Err(AgentError::Contract(format!(
                        "review report repo `{}` does not match `{repo}`",
                        report.repo
                    )));
                }
                let gh = GhCli::read_write();
                let pr = gh.get_pull_request(&repo, report.pr_number)?;
                report.verify_pr_head(&pr)?;
                let markdown = report.render_markdown();
                let url = gh.post_comment(&repo, GitHubTarget::PullRequest(report.pr_number), &markdown)?;
                println!(
                    "{}",
                    pretty_json(&serde_json::json!({
                        "url": url,
                        "pr_number": report.pr_number,
                        "head_sha": report.head_sha,
                    }))?
                );
                Ok(0)
            }
        },
    }
}

fn execute_task(
    engine: &Engine<'_>,
    store: &StateStore,
    task: &Task,
    repo: &Path,
    worktree_args: &WorktreeArgs,
    clock: &dyn Clock,
) -> Result<TaskReport> {
    let mut router_state = store.load_router()?;
    let agent = engine.config().agent(task.kind)?;
    let review_json = agent.output_contract == OutputContract::ReviewJson;
    if review_json {
        let review_path = review_report_path(store, &task.id);
        if review_path.exists() {
            let _ = std::fs::remove_file(&review_path);
        }
    }
    match &worktree_args.worktree_root {
        None => {
            let result = engine.run_task(task, repo, &mut router_state, clock);
            let _ = store.save_router(&router_state);
            let report = result?;
            write_run_artifacts(store, task, &report, None, review_json, clock.now())?;
            Ok(report)
        }
        Some(root) => {
            let manager = WorktreeManager::new(repo, root)?;
            let worktree = manager.create(&task.id, &worktree_args.base)?;
            eprintln!(
                "worktree: {} (base {})",
                worktree.path().display(),
                worktree.base_sha()
            );
            let safe_id = sanitize_task_id(&task.id);
            let patch_path = store.dir().join("patches").join(format!("{safe_id}.patch"));
            let artifact_path = store.dir().join("patches").join(format!("{safe_id}.json"));
            for path in [&patch_path, &artifact_path] {
                if path.exists() {
                    let _ = std::fs::remove_file(path);
                }
            }
            let result = engine.run_task(task, worktree.path(), &mut router_state, clock);
            let _ = store.save_router(&router_state);
            let report = result?;
            write_run_artifacts(store, task, &report, Some(&worktree), review_json, clock.now())?;
            if worktree_args.keep_worktree {
                let path = worktree.keep();
                eprintln!("kept worktree: {}", path.display());
            } else {
                worktree.remove()?;
            }
            Ok(report)
        }
    }
}

fn write_run_artifacts(
    store: &StateStore,
    task: &Task,
    report: &TaskReport,
    worktree: Option<&Worktree>,
    review_json: bool,
    created_at: u64,
) -> Result<()> {
    if review_json && report.outcome == Outcome::Completed {
        let output = report.output.as_deref().ok_or_else(|| {
            AgentError::Contract(
                "accepted review response has no output for the review_json contract".to_owned(),
            )
        })?;
        let analysis = ReviewAnalysis::parse_model_output(output)?;
        let review = ReviewReport::from_task(task, analysis, created_at)?;
        let path = review_report_path(store, &task.id);
        review.save(&path)?;
        eprintln!("review report: {}", path.display());
    }
    if let Some(worktree) = worktree
        && report.outcome == Outcome::Completed
    {
        let patch = worktree.staged_patch()?;
        if !patch.is_empty() {
            let safe_id = sanitize_task_id(&task.id);
            let directory = store.dir().join("patches");
            std::fs::create_dir_all(&directory).map_err(|source| AgentError::Io {
                path: directory.clone(),
                source,
            })?;
            let patch_path = directory.join(format!("{safe_id}.patch"));
            let artifact_path = directory.join(format!("{safe_id}.json"));
            std::fs::write(&patch_path, &patch).map_err(|source| AgentError::Io {
                path: patch_path.clone(),
                source,
            })?;
            let artifact = PatchArtifact::from_report(task, report, worktree, patch.as_bytes(), created_at)?;
            artifact.save(&artifact_path)?;
            eprintln!("patch: {}", patch_path.display());
            eprintln!("patch artifact: {}", artifact_path.display());
        }
    }
    Ok(())
}

fn review_report_path(store: &StateStore, task_id: &str) -> PathBuf {
    store
        .dir()
        .join("reviews")
        .join(format!("{}.json", sanitize_task_id(task_id)))
}

fn load_task_file(path: &Path) -> Result<Task> {
    let text = read_text_file(path)?;
    let task: Task = serde_json::from_str(&text).map_err(|source| AgentError::Json {
        path: path.to_path_buf(),
        source,
    })?;
    if task.id.trim().is_empty() {
        return Err(AgentError::State("task id must not be empty".to_owned()));
    }
    Ok(task)
}

fn read_text_file(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).map_err(|source| AgentError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn pretty_json<T: serde::Serialize>(value: &T) -> Result<String> {
    serde_json::to_string_pretty(value).map_err(|source| AgentError::Json {
        path: PathBuf::from("<stdout>"),
        source,
    })
}

fn load_config(path: Option<&Path>) -> Result<Config> {
    match path {
        Some(path) => Config::load(path),
        None => Config::embedded(),
    }
}

fn build_engine<'a>(config: &'a Config, prompt_root: Option<&Path>) -> Result<Engine<'a>> {
    let providers = ProviderRegistry::from_config(config)?;
    let prompts = PromptBuilder::new(PromptLibrary::new(prompt_root.map(Path::to_path_buf)));
    Engine::new(config, providers, prompts)
}

fn parse_kind(value: &str) -> Result<TaskKind> {
    TaskKind::parse(value).ok_or_else(|| AgentError::UnknownKind(value.to_owned()))
}

fn build_task(args: TaskArgs) -> Result<Task> {
    let kind = parse_kind(&args.kind)?;
    if args.id.trim().is_empty() {
        return Err(AgentError::State("task id must not be empty".to_owned()));
    }
    let body = match args.body_file {
        Some(path) => std::fs::read_to_string(&path).map_err(|source| AgentError::Io { path, source })?,
        None => args.body,
    };
    let mut metadata = BTreeMap::new();
    for item in args.metadata {
        let Some((key, value)) = item.split_once('=') else {
            return Err(AgentError::State(format!(
                "metadata `{item}` must be in KEY=VALUE form"
            )));
        };
        if key.trim().is_empty() {
            return Err(AgentError::State(format!("metadata `{item}` has an empty key")));
        }
        metadata.insert(key.trim().to_owned(), value.to_owned());
    }
    Ok(Task {
        id: args.id,
        kind,
        title: args.title,
        body,
        subject: args.subject,
        priority: args.priority,
        metadata,
        seed: args.seed,
    })
}

fn print_counts(counts: QueueCounts, state: &SchedulerState) {
    println!(
        "queued={} running={} completed={} failed={} cancelled={}",
        counts.queued, counts.running, counts.completed, counts.failed, counts.cancelled
    );
    for entry in state.entries.values() {
        println!(
            "  {} [{}] priority={} attempts={} requeues={} status={:?}{}",
            entry.task.id,
            entry.task.kind,
            entry.priority,
            entry.attempts,
            entry.requeues,
            entry.status,
            entry
                .outcome
                .map_or_else(String::new, |outcome| format!(" outcome={}", outcome.as_str()))
        );
    }
}

fn metrics_root(store: &StateStore) -> Result<()> {
    std::fs::create_dir_all(store.dir()).map_err(|source| AgentError::Io {
        path: store.dir().to_path_buf(),
        source,
    })
}

fn record_report(store: &StateStore, report: &TaskReport) -> Result<()> {
    telemetry::append_record(&store.metrics_path(), &report.metrics())
}

fn print_report(report: &TaskReport) -> Result<()> {
    println!(
        "{}",
        serde_json::to_string_pretty(report).map_err(|source| AgentError::Json {
            path: PathBuf::from("<stdout>"),
            source
        })?
    );
    Ok(())
}
