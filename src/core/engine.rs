//! The shared execution engine: route a task, enforce budgets, rotate free models, verify edits
//! deterministically and record safe telemetry.

use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::budget::{Budget, BudgetLimits};
use super::model_router::{ModelRouter, RouterState};
use super::policy::{AgentConfig, Config, OutputContract, VerificationProfile};
use super::prompts::PromptBuilder;
use super::task::{Task, TaskKind};
use super::telemetry::{AttemptRecord, FailureClass, Outcome, Stage, TaskMetrics, Usage};
use super::time::Clock;
use crate::contracts::review::ReviewAnalysis;
use crate::error::{AgentError, Result};
use crate::integrations::verification::{CheckResult, run_verification};
use crate::integrations::workspace;
use crate::providers::{ModelRequest, ModelResponse, ProviderRegistry};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskReport {
    pub task_id: String,
    pub kind: TaskKind,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub started_at: u64,
    pub finished_at: u64,
    pub duration_seconds: u64,
    pub attempts: Vec<AttemptRecord>,
    #[serde(default)]
    pub checks: Vec<CheckResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Accepted model text for structured-output tasks. Never included in telemetry or serialized
    /// CLI reports; CLI writers persist structured artifacts separately.
    #[serde(skip)]
    pub output: Option<String>,
}

impl TaskReport {
    #[must_use]
    pub fn metrics(&self) -> TaskMetrics {
        TaskMetrics {
            task_id: self.task_id.clone(),
            kind: self.kind,
            outcome: self.outcome,
            model: self.model.clone(),
            started_at: self.started_at,
            finished_at: self.finished_at,
            duration_seconds: self.duration_seconds,
            attempts: self.attempts.clone(),
            checks: self.checks.iter().map(CheckResult::summary).collect(),
        }
    }

    #[must_use]
    pub fn exit_code(&self) -> i32 {
        self.outcome.exit_code()
    }
}

/// Shared execution engine for every maintenance agent.
pub struct Engine<'a> {
    config: &'a Config,
    router: ModelRouter,
    providers: ProviderRegistry,
    prompts: PromptBuilder,
}

impl<'a> Engine<'a> {
    pub fn new(config: &'a Config, providers: ProviderRegistry, prompts: PromptBuilder) -> Result<Self> {
        let router = ModelRouter::from_config(config)?;
        Ok(Self {
            config,
            router,
            providers,
            prompts,
        })
    }

    #[must_use]
    pub fn router(&self) -> &ModelRouter {
        &self.router
    }

    #[must_use]
    pub fn config(&self) -> &Config {
        self.config
    }

    /// Execute one task in `workspace`, updating `router_state` in place.
    ///
    /// The caller persists `router_state` and appends `report.metrics()` to telemetry.
    #[allow(clippy::too_many_lines)]
    pub fn run_task(
        &self,
        task: &Task,
        workspace_dir: &Path,
        router_state: &mut RouterState,
        clock: &dyn Clock,
    ) -> Result<TaskReport> {
        let started_at = clock.now();
        let agent = self.config.agent(task.kind)?;
        let profile = self.config.profile(agent)?;
        workspace::ensure_clean_checkout(workspace_dir)?;
        let base_prompt = self.prompts.build(task, agent)?;

        let limits = BudgetLimits {
            max_invocations: agent.max_invocations,
            max_llm_requests: agent.max_llm_requests,
            max_wall_seconds: agent.budget_seconds,
            max_repair_rounds: agent.max_repair_rounds,
            min_call_seconds: agent.timeout_seconds.clamp(1, 120),
        };
        let mut budget = Budget::new(limits, started_at);
        let deadline = started_at.saturating_add(agent.budget_seconds);

        let mut attempts: Vec<AttemptRecord> = Vec::new();
        let mut final_checks: Vec<CheckResult> = Vec::new();
        let mut tried: Vec<String> = Vec::new();
        let mut final_model: Option<String> = None;
        let mut final_output: Option<String> = None;
        let outcome: Outcome;
        let mut error: Option<String> = None;
        let mut last_failure_class: Option<FailureClass> = None;

        'outer: loop {
            if tried.len() >= agent.max_attempts as usize {
                outcome = outcome_from_last(last_failure_class, !tried.is_empty());
                break;
            }
            let now = clock.now();
            let Some(model) = self
                .router
                .select_next(agent.model_tier, task.seed, router_state, now, &tried)
                .cloned()
            else {
                if tried.is_empty() {
                    outcome = Outcome::NoModelAvailable;
                    error = Some(
                        "no enabled model is available (all candidates are cooling down or rate-limited)"
                            .to_owned(),
                    );
                } else {
                    outcome = outcome_from_last(last_failure_class, true);
                }
                break;
            };
            tried.push(model.id.clone());
            let mut prompt = base_prompt.clone();
            let mut stage = Stage::Draft;
            let mut repairs_for_model: u32 = 0;

            'model: loop {
                let now = clock.now();
                let timeout = match budget.begin_invocation(agent.timeout_seconds, now) {
                    Ok(timeout) => timeout,
                    Err(exhaustion) => {
                        outcome = Outcome::BudgetExhausted;
                        error = Some(exhaustion.to_string());
                        break 'outer;
                    }
                };
                let Some(provider) = self.providers.get(&model.provider) else {
                    return Err(AgentError::Config(format!(
                        "provider `{}` for model `{}` is not registered",
                        model.provider, model.id
                    )));
                };
                self.router.record_call(router_state, &model, now);
                let timer = Instant::now();
                let result = provider.invoke(&ModelRequest {
                    model: model.id.clone(),
                    prompt: prompt.clone(),
                    cwd: workspace_dir.to_path_buf(),
                    timeout_seconds: timeout,
                });
                let seconds = timer.elapsed().as_secs();
                let attempt_number = u32::try_from(attempts.len() + 1).unwrap_or(u32::MAX);

                match result {
                    Ok(response) => {
                        let step = self.handle_response(
                            task,
                            workspace_dir,
                            agent,
                            profile,
                            &mut budget,
                            deadline,
                            clock,
                            repairs_for_model,
                            &response,
                            &mut final_checks,
                            &mut error,
                            &mut prompt,
                        )?;
                        let (class, usage) = step.attempt;
                        attempts.push(AttemptRecord {
                            n: attempt_number,
                            model: model.id.clone(),
                            stage,
                            seconds,
                            class,
                            usage,
                            status_codes: response.status_codes.clone(),
                            retry_after: response.retry_after_seconds,
                        });
                        match step.action {
                            NextAction::Accept => {
                                self.router.record_success(router_state, &model.id);
                                final_model = Some(model.id.clone());
                                final_output = Some(response.text.clone());
                                outcome = Outcome::Completed;
                                error = None;
                                break 'outer;
                            }
                            NextAction::Repair => {
                                self.router.record_failure(
                                    router_state,
                                    &model,
                                    FailureClass::VerificationFailed,
                                    clock.now(),
                                    None,
                                );
                                stage = Stage::Repair;
                                repairs_for_model = repairs_for_model.saturating_add(1);
                            }
                            NextAction::NextModel => {
                                self.router.record_failure(
                                    router_state,
                                    &model,
                                    class,
                                    clock.now(),
                                    response.retry_after_seconds,
                                );
                                last_failure_class = Some(class);
                                if error.is_none() {
                                    error =
                                        Some(format!("model `{}` ended with {}", model.id, class.as_str()));
                                }
                                reset_if_changed(workspace_dir)?;
                                break 'model;
                            }
                            NextAction::Stop => {
                                self.router.record_failure(
                                    router_state,
                                    &model,
                                    class,
                                    clock.now(),
                                    response.retry_after_seconds,
                                );
                                outcome = Outcome::BudgetExhausted;
                                break 'outer;
                            }
                        }
                    }
                    Err(failure) => {
                        let budget_error = budget.record_llm_requests(failure.usage.llm_requests).err();
                        attempts.push(AttemptRecord {
                            n: attempt_number,
                            model: model.id.clone(),
                            stage,
                            seconds,
                            class: failure.class,
                            usage: failure.usage,
                            status_codes: failure.status_codes.clone(),
                            retry_after: failure.retry_after_seconds,
                        });
                        self.router.record_failure(
                            router_state,
                            &model,
                            failure.class,
                            clock.now(),
                            failure.retry_after_seconds,
                        );
                        if let Some(exhaustion) = budget_error {
                            outcome = Outcome::BudgetExhausted;
                            error = Some(exhaustion.to_string());
                            break 'outer;
                        }
                        last_failure_class = Some(failure.class);
                        error = Some(failure.message);
                        if failure.class.stops_task() {
                            outcome = outcome_from_last(Some(failure.class), true);
                            break 'outer;
                        }
                        reset_if_changed(workspace_dir)?;
                        break 'model;
                    }
                }
            }
        }

        if outcome != Outcome::Completed {
            reset_if_changed(workspace_dir)?;
        }

        let finished_at = clock.now();
        Ok(TaskReport {
            task_id: task.id.clone(),
            kind: task.kind,
            outcome,
            model: final_model,
            started_at,
            finished_at,
            duration_seconds: finished_at.saturating_sub(started_at),
            attempts,
            checks: final_checks,
            error,
            output: final_output,
        })
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn handle_response(
        &self,
        task: &Task,
        workspace_dir: &Path,
        agent: &AgentConfig,
        profile: &VerificationProfile,
        budget: &mut Budget,
        deadline: u64,
        clock: &dyn Clock,
        repairs_for_model: u32,
        response: &ModelResponse,
        final_checks: &mut Vec<CheckResult>,
        error: &mut Option<String>,
        prompt: &mut String,
    ) -> Result<ResponseStep> {
        let mut class = FailureClass::Ok;
        let action: NextAction;
        let usage = response.usage;

        if let Err(exhaustion) = budget.record_llm_requests(usage.llm_requests) {
            *error = Some(exhaustion.to_string());
            return Ok(ResponseStep {
                attempt: (FailureClass::BudgetExhausted, usage),
                action: NextAction::Stop,
            });
        }

        let changed = workspace::workspace_changed(workspace_dir)?;
        if agent.requires_edits {
            if changed {
                let diff = workspace::inspect_changes(workspace_dir)?;
                let problems = workspace::check_edit_policy(&diff, &agent.edit_policy);
                if problems.is_empty() {
                    let verification = run_verification(profile, workspace_dir, Some(deadline), clock);
                    final_checks.clone_from(&verification.checks);
                    let validation_failure = if verification.passed {
                        validate_response_contract(agent.output_contract, response)
                            .err()
                            .map(|message| {
                                (
                                    format!("Output contract violation:\n{message}"),
                                    format!("output contract failed: {message}"),
                                )
                            })
                    } else {
                        Some((verification.diagnostics.clone(), "verification failed".to_owned()))
                    };
                    if let Some((diagnostics, summary)) = validation_failure {
                        class = FailureClass::VerificationFailed;
                        if repairs_for_model < agent.max_repair_rounds {
                            match budget.begin_repair() {
                                Ok(()) => {
                                    *prompt = self.prompts.build_repair(
                                        task,
                                        agent,
                                        &diagnostics,
                                        Some(&diff.render()),
                                    )?;
                                    action = NextAction::Repair;
                                }
                                Err(exhaustion) => {
                                    *error = Some(exhaustion.to_string());
                                    action = NextAction::Stop;
                                }
                            }
                        } else {
                            *error = Some(format!("{summary} after {repairs_for_model} repair round(s)"));
                            action = NextAction::NextModel;
                        }
                    } else {
                        class = FailureClass::Ok;
                        action = NextAction::Accept;
                    }
                } else {
                    class = FailureClass::PolicyViolation;
                    *error = Some(format!("edits refused: {}", problems.join("; ")));
                    action = NextAction::NextModel;
                }
            } else {
                class = if response.status_codes.contains(&429) {
                    FailureClass::RateLimited
                } else {
                    FailureClass::NoChanges
                };
                action = NextAction::NextModel;
            }
        } else if changed {
            class = FailureClass::PolicyViolation;
            *error = Some("report-only agent modified the workspace".to_owned());
            action = NextAction::NextModel;
        } else {
            let verification = run_verification(profile, workspace_dir, Some(deadline), clock);
            final_checks.clone_from(&verification.checks);
            if verification.passed {
                match validate_response_contract(agent.output_contract, response) {
                    Ok(()) => {
                        action = NextAction::Accept;
                    }
                    Err(message) => {
                        class = FailureClass::VerificationFailed;
                        if repairs_for_model < agent.max_repair_rounds {
                            match budget.begin_repair() {
                                Ok(()) => {
                                    *prompt = self.prompts.build_repair(
                                        task,
                                        agent,
                                        &format!("Output contract violation:\n{message}"),
                                        None,
                                    )?;
                                    action = NextAction::Repair;
                                }
                                Err(exhaustion) => {
                                    *error = Some(exhaustion.to_string());
                                    action = NextAction::Stop;
                                }
                            }
                        } else {
                            *error = Some(format!(
                                "output contract failed after {repairs_for_model} repair round(s): {message}"
                            ));
                            action = NextAction::NextModel;
                        }
                    }
                }
            } else {
                class = FailureClass::VerificationFailed;
                *error = Some("verification failed".to_owned());
                action = NextAction::NextModel;
            }
        }

        Ok(ResponseStep {
            attempt: (class, usage),
            action,
        })
    }
}

struct ResponseStep {
    attempt: (FailureClass, Usage),
    action: NextAction,
}

enum NextAction {
    Accept,
    Repair,
    NextModel,
    Stop,
}

fn outcome_from_last(class: Option<FailureClass>, tried_any: bool) -> Outcome {
    if !tried_any {
        return Outcome::NoModelAvailable;
    }
    match class {
        Some(FailureClass::RateLimited) => Outcome::RateLimited,
        Some(FailureClass::ProviderUnavailable) => Outcome::ProviderUnavailable,
        Some(FailureClass::InfraFailure) => Outcome::InfraFailure,
        Some(FailureClass::BudgetExhausted) => Outcome::BudgetExhausted,
        Some(FailureClass::NoChanges) => Outcome::NoChanges,
        Some(FailureClass::PolicyViolation) => Outcome::PolicyViolation,
        Some(FailureClass::VerificationFailed | FailureClass::CompilationError) => {
            Outcome::VerificationFailed
        }
        Some(
            FailureClass::ModelUnavailable | FailureClass::Timeout | FailureClass::Other | FailureClass::Ok,
        )
        | None => Outcome::Failed,
    }
}

fn validate_response_contract(
    contract: OutputContract,
    response: &ModelResponse,
) -> std::result::Result<(), String> {
    match contract {
        OutputContract::None => Ok(()),
        OutputContract::ReviewJson => ReviewAnalysis::parse_model_output(&response.text)
            .map(|_| ())
            .map_err(|error| error.to_string()),
    }
}

fn reset_if_changed(workspace_dir: &Path) -> Result<()> {
    if workspace::workspace_changed(workspace_dir)? {
        workspace::reset_to_head(workspace_dir)?;
    }
    Ok(())
}
