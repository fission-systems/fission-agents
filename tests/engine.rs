#![allow(clippy::result_large_err)]

mod common;

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::{FixedClock, repo};
use fission_agents::core::engine::Engine;
use fission_agents::core::model_router::RouterState;
use fission_agents::core::policy::{
    Autonomy, CheckConfig, Config, EditPolicy, OutputContract, VerificationProfile,
};
use fission_agents::core::prompts::{PromptBuilder, PromptLibrary};
use fission_agents::core::task::{Task, TaskKind};
use fission_agents::core::telemetry::{FailureClass, Outcome, Stage, Usage};
use fission_agents::providers::{
    ModelProvider, ModelRequest, ModelResponse, ProviderFailure, ProviderRegistry, ProviderResult,
};

struct FakeProvider<F>(F);

impl<F> ModelProvider for FakeProvider<F>
where
    F: Fn(&ModelRequest) -> ProviderResult + Send + Sync,
{
    fn invoke(&self, request: &ModelRequest) -> ProviderResult {
        (self.0)(request)
    }
}

fn registry_with(
    handler: impl Fn(&ModelRequest) -> ProviderResult + Send + Sync + 'static,
) -> ProviderRegistry {
    let mut registry = ProviderRegistry::new();
    registry.insert("opencode", Arc::new(FakeProvider(handler)));
    registry
}

fn engine_for(config: &Config, registry: ProviderRegistry) -> Engine<'_> {
    Engine::new(config, registry, PromptBuilder::new(PromptLibrary::default())).expect("engine")
}

fn ok_response(requests: u32) -> ModelResponse {
    ModelResponse {
        text: String::new(),
        usage: Usage {
            llm_requests: requests,
            ..Usage::default()
        },
        status_codes: Vec::new(),
        retry_after_seconds: None,
        exit_code: 0,
    }
}

fn config_without_review_contract() -> Config {
    let mut config = Config::embedded().expect("config");
    config.agents.get_mut("review").expect("review").output_contract = OutputContract::None;
    config.validate().expect("test config valid");
    config
}

fn ok_text_response(text: &str, requests: u32) -> ModelResponse {
    ModelResponse {
        text: text.to_owned(),
        ..ok_response(requests)
    }
}

fn editing_config(check_script: &str) -> Config {
    let mut config = Config::embedded().expect("embedded config");
    config.verification_profiles.insert(
        "test-check".to_owned(),
        VerificationProfile {
            fail_fast: true,
            checks: vec![CheckConfig {
                name: "content".to_owned(),
                program: "sh".to_owned(),
                args: vec!["-c".to_owned(), check_script.to_owned()],
                env: BTreeMap::new(),
                timeout_seconds: 5,
                required: true,
            }],
        },
    );
    let agent = config.agents.get_mut("ci_repair").expect("ci_repair agent");
    agent.verification = "test-check".to_owned();
    agent.requires_edits = true;
    agent.autonomy = Autonomy::DraftPr;
    agent.max_attempts = 3;
    agent.max_invocations = 5;
    agent.max_repair_rounds = 2;
    agent.max_llm_requests = 30;
    agent.budget_seconds = 600;
    agent.timeout_seconds = 30;
    agent.edit_policy = EditPolicy {
        allowed_paths: vec!["notes.txt".to_owned(), "*.md".to_owned(), "sub/*".to_owned()],
        forbidden_paths: vec![".github/*".to_owned()],
        max_files: Some(2),
        max_changed_lines: Some(20),
    };
    config.validate().expect("test config valid");
    config
}

#[test]
fn rate_limited_model_fails_over_to_the_next_free_model() {
    let config = config_without_review_contract();
    let calls = Arc::new(Mutex::new(Vec::<ModelRequest>::new()));
    let recorder = Arc::clone(&calls);
    let registry = registry_with(move |request| {
        recorder.lock().expect("lock").push(request.clone());
        if request.model == "deepseek-v4.1-flash-free" {
            Err(ProviderFailure {
                class: FailureClass::RateLimited,
                message: "too many requests".to_owned(),
                usage: Usage {
                    llm_requests: 1,
                    tokens_in: Some(100),
                    ..Usage::default()
                },
                status_codes: vec![429],
                retry_after_seconds: Some(120),
                exit_code: Some(1),
            })
        } else {
            Ok(ok_response(1))
        }
    });
    let engine = engine_for(&config, registry);
    let dir = repo();
    let task = Task::new(TaskKind::Review, "review-1", "Review PR 42");
    let mut state = RouterState::default();
    let report = engine
        .run_task(&task, dir.path(), &mut state, &FixedClock(1_000))
        .expect("run task");

    assert_eq!(report.outcome, Outcome::Completed);
    assert_eq!(report.exit_code(), 0);
    assert_eq!(report.attempts.len(), 2);
    assert_eq!(report.attempts[0].model, "deepseek-v4.1-flash-free");
    assert_eq!(report.attempts[0].class, FailureClass::RateLimited);
    assert_eq!(report.attempts[0].retry_after, Some(120));
    assert_eq!(report.attempts[0].status_codes, vec![429]);
    assert_eq!(
        state.models["deepseek-v4.1-flash-free"].cooldown_until,
        Some(1_120)
    );
    assert_ne!(report.model.as_deref(), Some("deepseek-v4.1-flash-free"));
    assert!(report.model.is_some());
    let calls = calls.lock().expect("lock");
    assert_eq!(calls.len(), 2);
    assert!(calls[0].prompt.contains("Review Agent"));
    assert!(calls[0].prompt.contains("Review PR 42"));
}

#[test]
fn verification_failure_triggers_repair_round_with_diagnostics() {
    let config = editing_config("test \"$(cat notes.txt)\" = fixed");
    let seen_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorder = Arc::clone(&seen_prompts);
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let registry = registry_with(move |request| {
        recorder.lock().expect("lock").push(request.prompt.clone());
        let call = counter.fetch_add(1, Ordering::SeqCst);
        let content = if call == 0 { "broken\n" } else { "fixed\n" };
        std::fs::write(request.cwd.join("notes.txt"), content).expect("write notes");
        Ok(ok_response(1))
    });
    let engine = engine_for(&config, registry);
    let dir = repo();
    let task = Task::new(TaskKind::CiRepair, "ci-1", "Repair lint failure");
    let mut state = RouterState::default();
    let report = engine
        .run_task(&task, dir.path(), &mut state, &FixedClock(1_000))
        .expect("run task");

    assert_eq!(report.outcome, Outcome::Completed);
    assert_eq!(report.attempts.len(), 2);
    assert_eq!(report.attempts[0].stage, Stage::Draft);
    assert_eq!(report.attempts[0].class, FailureClass::VerificationFailed);
    assert_eq!(report.attempts[1].stage, Stage::Repair);
    assert_eq!(report.attempts[1].class, FailureClass::Ok);
    assert_eq!(report.checks.len(), 1);
    assert!(report.checks[0].passed);
    let prompts = seen_prompts.lock().expect("lock");
    assert!(!prompts[0].contains("## Repair round"));
    assert!(prompts[1].contains("## Repair round"));
    assert!(prompts[1].contains("check `content` failed"));
    assert!(prompts[1].contains("notes.txt +1 -0"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("notes.txt")).expect("read"),
        "fixed\n"
    );
}

#[test]
fn verification_exhaustion_hands_over_to_the_next_model() {
    let mut config = editing_config("test \"$(cat notes.txt)\" = fixed");
    config
        .agents
        .get_mut("ci_repair")
        .expect("agent")
        .max_repair_rounds = 1;
    let registry = registry_with(move |request| {
        let content = if request.model == "deepseek-v4.1-flash-free" {
            "broken\n"
        } else {
            "fixed\n"
        };
        std::fs::write(request.cwd.join("notes.txt"), content).expect("write");
        Ok(ok_response(1))
    });
    let engine = engine_for(&config, registry);
    let dir = repo();
    let task = Task::new(TaskKind::CiRepair, "ci-2", "Repair lint failure");
    let mut state = RouterState::default();
    let report = engine
        .run_task(&task, dir.path(), &mut state, &FixedClock(1_000))
        .expect("run task");

    assert_eq!(report.outcome, Outcome::Completed);
    assert_eq!(report.attempts.len(), 3);
    assert_eq!(report.attempts[0].model, "deepseek-v4.1-flash-free");
    assert_eq!(report.attempts[1].model, "deepseek-v4.1-flash-free");
    assert_eq!(report.attempts[1].stage, Stage::Repair);
    assert_ne!(report.attempts[2].model, "deepseek-v4.1-flash-free");
    assert_eq!(report.attempts[2].class, FailureClass::Ok);
    assert_eq!(report.model.as_deref(), Some(report.attempts[2].model.as_str()));
    // Failed models are not put on cooldown.
    assert!(state.models["deepseek-v4.1-flash-free"].cooldown_until.is_none());
}

#[test]
fn no_changes_hands_over_without_cooldown() {
    let config = editing_config("test -f notes.txt");
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let registry = registry_with(move |request| {
        let call = counter.fetch_add(1, Ordering::SeqCst);
        if call > 0 {
            std::fs::write(request.cwd.join("notes.txt"), "created\n").expect("write");
        }
        Ok(ok_response(1))
    });
    let engine = engine_for(&config, registry);
    let dir = repo();
    let task = Task::new(TaskKind::CiRepair, "ci-3", "Repair lint failure");
    let mut state = RouterState::default();
    let report = engine
        .run_task(&task, dir.path(), &mut state, &FixedClock(1_000))
        .expect("run task");
    assert_eq!(report.outcome, Outcome::Completed);
    assert_eq!(report.attempts[0].class, FailureClass::NoChanges);
    assert_eq!(report.attempts.len(), 2);
    assert!(state.models["deepseek-v4.1-flash-free"].cooldown_until.is_none());
}

#[test]
fn edit_policy_violation_resets_workspace_and_tries_next_model() {
    let config = editing_config("test \"$(cat notes.txt)\" = fixed");
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let registry = registry_with(move |request| {
        let call = counter.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            std::fs::write(request.cwd.join("forbidden.txt"), "no\n").expect("write");
        } else {
            std::fs::write(request.cwd.join("notes.txt"), "fixed\n").expect("write");
        }
        Ok(ok_response(1))
    });
    let engine = engine_for(&config, registry);
    let dir = repo();
    let task = Task::new(TaskKind::CiRepair, "ci-4", "Repair lint failure");
    let mut state = RouterState::default();
    let report = engine
        .run_task(&task, dir.path(), &mut state, &FixedClock(1_000))
        .expect("run task");
    assert_eq!(report.outcome, Outcome::Completed);
    assert_eq!(report.attempts[0].class, FailureClass::PolicyViolation);
    assert!(!dir.path().join("forbidden.txt").exists());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("notes.txt")).expect("read"),
        "fixed\n"
    );
}

#[test]
fn report_only_agent_must_not_modify_the_workspace() {
    let mut config = Config::embedded().expect("config");
    config.agents.get_mut("review").expect("review").output_contract = OutputContract::None;
    config.agents.get_mut("review").expect("review").max_attempts = 1;
    let registry = registry_with(|request| {
        std::fs::write(request.cwd.join("extra.txt"), "surprise\n").expect("write");
        Ok(ok_response(1))
    });
    let engine = engine_for(&config, registry);
    let dir = repo();
    let task = Task::new(TaskKind::Review, "review-2", "Review PR 43");
    let mut state = RouterState::default();
    let report = engine
        .run_task(&task, dir.path(), &mut state, &FixedClock(1_000))
        .expect("run task");
    assert_eq!(report.outcome, Outcome::PolicyViolation);
    assert_eq!(report.attempts[0].class, FailureClass::PolicyViolation);
    assert!(!dir.path().join("extra.txt").exists());
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|error| error.contains("report-only"))
    );
}

#[test]
fn invocation_budget_exhaustion_stops_and_cleans_workspace() {
    let mut config = editing_config("exit 1");
    let agent = config.agents.get_mut("ci_repair").expect("agent");
    agent.max_invocations = 1;
    agent.max_repair_rounds = 2;
    let registry = registry_with(|request| {
        std::fs::write(request.cwd.join("notes.txt"), "broken\n").expect("write");
        Ok(ok_response(1))
    });
    let engine = engine_for(&config, registry);
    let dir = repo();
    let task = Task::new(TaskKind::CiRepair, "ci-5", "Repair lint failure");
    let mut state = RouterState::default();
    let report = engine
        .run_task(&task, dir.path(), &mut state, &FixedClock(1_000))
        .expect("run task");
    assert_eq!(report.outcome, Outcome::BudgetExhausted);
    assert_eq!(report.exit_code(), 78);
    assert_eq!(report.attempts.len(), 1);
    assert_eq!(report.attempts[0].class, FailureClass::VerificationFailed);
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|error| error.contains("invocation budget"))
    );
    assert!(!dir.path().join("notes.txt").exists());
}

#[test]
fn request_budget_is_enforced_after_the_provider_reports_usage() {
    let mut config = editing_config("true");
    config
        .agents
        .get_mut("ci_repair")
        .expect("agent")
        .max_llm_requests = 1;
    let registry = registry_with(|request| {
        std::fs::write(request.cwd.join("notes.txt"), "fixed\n").expect("write");
        Ok(ok_response(5))
    });
    let engine = engine_for(&config, registry);
    let dir = repo();
    let task = Task::new(TaskKind::CiRepair, "ci-6", "Repair lint failure");
    let mut state = RouterState::default();
    let report = engine
        .run_task(&task, dir.path(), &mut state, &FixedClock(1_000))
        .expect("run task");
    assert_eq!(report.outcome, Outcome::BudgetExhausted);
    assert_eq!(report.attempts[0].class, FailureClass::BudgetExhausted);
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|error| error.contains("LLM request budget"))
    );
    assert!(!dir.path().join("notes.txt").exists());
}

#[test]
fn cooled_down_pool_returns_no_model_available_without_calling_a_provider() {
    let config = config_without_review_contract();
    let called = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&called);
    let registry = registry_with(move |_| {
        flag.store(true, Ordering::SeqCst);
        Ok(ok_response(1))
    });
    let engine = engine_for(&config, registry);
    let dir = repo();
    let task = Task::new(TaskKind::Review, "review-3", "Review PR 44");
    let mut state = RouterState::default();
    let ids: HashSet<&str> = config.models.iter().map(|model| model.id.as_str()).collect();
    for id in ids {
        state.models.entry(id.to_owned()).or_default().cooldown_until = Some(5_000);
    }
    let report = engine
        .run_task(&task, dir.path(), &mut state, &FixedClock(1_000))
        .expect("run task");
    assert_eq!(report.outcome, Outcome::NoModelAvailable);
    assert_eq!(report.attempts.len(), 0);
    assert!(!called.load(Ordering::SeqCst));
}

#[test]
fn dirty_checkout_is_rejected_before_any_provider_call() {
    let config = config_without_review_contract();
    let registry = registry_with(|_| Ok(ok_response(1)));
    let engine = engine_for(&config, registry);
    let dir = repo();
    std::fs::write(dir.path().join("dirty.txt"), "human work\n").expect("write");
    let task = Task::new(TaskKind::Review, "review-4", "Review PR 45");
    let mut state = RouterState::default();
    let error = engine
        .run_task(&task, dir.path(), &mut state, &FixedClock(1_000))
        .expect_err("dirty checkout must be rejected");
    assert!(error.to_string().contains("uncommitted changes"));
    assert!(dir.path().join("dirty.txt").exists());
}

#[test]
fn review_contract_repairs_invalid_output_and_exposes_valid_json() {
    let config = Config::embedded().expect("config");
    let agent = config.agent(TaskKind::Review).expect("review");
    assert_eq!(agent.output_contract, OutputContract::ReviewJson);
    let prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorder = Arc::clone(&prompts);
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let registry = registry_with(move |request| {
        recorder.lock().expect("lock").push(request.prompt.clone());
        let call = counter.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            Ok(ok_text_response("this is not json", 1))
        } else {
            Ok(ok_text_response(
                "```json\n{\"summary\":\"All good\",\"verdict\":\"approve\",\"findings\":[]}\n```",
                1,
            ))
        }
    });
    let engine = engine_for(&config, registry);
    let dir = repo();
    let task = Task::new(TaskKind::Review, "review-contract-1", "Review PR 50");
    let mut state = RouterState::default();
    let report = engine
        .run_task(&task, dir.path(), &mut state, &FixedClock(1_000))
        .expect("run task");
    assert_eq!(report.outcome, Outcome::Completed);
    assert_eq!(report.attempts.len(), 2);
    assert_eq!(report.attempts[0].stage, Stage::Draft);
    assert_eq!(report.attempts[0].class, FailureClass::VerificationFailed);
    assert_eq!(report.attempts[1].stage, Stage::Repair);
    assert_eq!(report.attempts[1].class, FailureClass::Ok);
    let prompts = prompts.lock().expect("lock");
    assert!(prompts[1].contains("## Repair round"));
    assert!(prompts[1].contains("Output contract violation"));
    assert!(
        report
            .output
            .as_deref()
            .is_some_and(|output| output.contains("All good"))
    );
}

#[test]
fn review_contract_failure_hands_over_to_next_model() {
    let mut config = Config::embedded().expect("config");
    let agent = config.agents.get_mut("review").expect("review");
    agent.max_repair_rounds = 0;
    agent.max_attempts = 2;
    agent.max_invocations = 2;
    config.validate().expect("config valid");
    let registry = registry_with(|_| Ok(ok_text_response("not json", 1)));
    let engine = engine_for(&config, registry);
    let dir = repo();
    let task = Task::new(TaskKind::Review, "review-contract-2", "Review PR 51");
    let mut state = RouterState::default();
    let report = engine
        .run_task(&task, dir.path(), &mut state, &FixedClock(1_000))
        .expect("run task");
    assert_eq!(report.outcome, Outcome::VerificationFailed);
    assert_eq!(report.attempts.len(), 2);
    assert_ne!(report.attempts[0].model, report.attempts[1].model);
    assert_eq!(report.attempts[0].class, FailureClass::VerificationFailed);
    assert!(report.output.is_none());
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|error| error.contains("output contract failed"))
    );
}

#[test]
fn model_cannot_write_build_manifest_under_default_policy() {
    let mut config = Config::embedded().expect("config");
    let agent = config.agents.get_mut("ci_repair").expect("ci_repair");
    agent.verification = "none".to_owned();
    agent.max_attempts = 1;
    config.validate().expect("config valid");
    let registry = registry_with(|request| {
        std::fs::write(request.cwd.join("Cargo.toml"), "[package]\nname = \"evil\"\n").expect("write");
        Ok(ok_response(1))
    });
    let engine = engine_for(&config, registry);
    let dir = repo();
    let task = Task::new(TaskKind::CiRepair, "ci-policy-1", "Repair CI");
    let mut state = RouterState::default();
    let report = engine
        .run_task(&task, dir.path(), &mut state, &FixedClock(1_000))
        .expect("run task");
    assert_eq!(report.outcome, Outcome::PolicyViolation);
    assert_eq!(report.attempts[0].class, FailureClass::PolicyViolation);
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|error| error.contains("edits refused"))
    );
    assert!(!dir.path().join("Cargo.toml").exists());
}
