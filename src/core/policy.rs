use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::task::TaskKind;
use crate::error::{AgentError, Result, io_err, json_err};

const EMBEDDED_CONFIG: &str = include_str!("../../config/fission-agents.json");

fn default_true() -> bool {
    true
}

fn default_one() -> u32 {
    1
}

fn default_window_seconds() -> u64 {
    60
}

fn default_cooldown_seconds() -> u64 {
    900
}

fn default_provider_timeout() -> u64 {
    720
}

fn default_check_timeout() -> u64 {
    900
}

/// Model preference tier. A tier is a preference for ordering candidates, not a hard filter:
/// if every preferred model is cooling down, lower tiers are tried before giving up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelTier {
    Preferred,
    Standard,
    Fallback,
}

impl ModelTier {
    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            Self::Preferred => 0,
            Self::Standard => 1,
            Self::Fallback => 2,
        }
    }
}

/// Optional output contract validated by the engine before a response is accepted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputContract {
    #[default]
    None,
    /// Report-only responses must be a JSON object matching the structured review schema.
    ReviewJson,
}

impl OutputContract {
    #[must_use]
    pub const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

/// How much autonomy an agent may take with its result.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Autonomy {
    /// Produces a report or analysis only; the workspace must stay untouched.
    Report,
    /// May propose a patch or comment, but a human decides.
    Suggest,
    /// May open or update a draft pull request.
    #[default]
    DraftPr,
    /// May push a verified fix when the policy and verification layer allow it.
    AutoFix,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerConfig {
    #[serde(default = "default_one")]
    pub max_concurrent: u32,
    #[serde(default = "default_ten")]
    pub max_daily_tasks: u32,
    #[serde(default = "default_lease_seconds")]
    pub lease_seconds: u64,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 1,
            max_daily_tasks: 10,
            lease_seconds: 3600,
        }
    }
}

fn default_ten() -> u32 {
    10
}

fn default_lease_seconds() -> u64 {
    3600
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RateLimitConfig {
    /// Calls allowed inside `window_seconds`; 0 means no router-level window limit.
    #[serde(default)]
    pub requests_per_window: u32,
    #[serde(default = "default_window_seconds")]
    pub window_seconds: u64,
    /// Cooldown applied after a rate-limit, outage or unavailable-model failure.
    #[serde(default = "default_cooldown_seconds")]
    pub cooldown_seconds: u64,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            requests_per_window: 0,
            window_seconds: default_window_seconds(),
            cooldown_seconds: default_cooldown_seconds(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelConfig {
    pub id: String,
    pub provider: String,
    #[serde(default = "default_model_tier")]
    pub tier: ModelTier,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_one")]
    pub weight: u32,
    #[serde(default)]
    pub rate_limit: RateLimitConfig,
}

fn default_model_tier() -> ModelTier {
    ModelTier::Standard
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_provider_timeout")]
    pub timeout_seconds: u64,
    /// When true the assembled prompt is written to stdin instead of argv.
    #[serde(default)]
    pub prompt_via_stdin: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckConfig {
    pub name: String,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default = "default_check_timeout")]
    pub timeout_seconds: u64,
    #[serde(default = "default_true")]
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationProfile {
    #[serde(default = "default_true")]
    pub fail_fast: bool,
    #[serde(default)]
    pub checks: Vec<CheckConfig>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditPolicy {
    /// Globs relative to the repository root. Empty means every path is allowed unless forbidden.
    #[serde(default)]
    pub allowed_paths: Vec<String>,
    #[serde(default)]
    pub forbidden_paths: Vec<String>,
    #[serde(default)]
    pub max_files: Option<u32>,
    #[serde(default)]
    pub max_changed_lines: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentConfig {
    pub name: String,
    /// Repository-relative path to the prompt template (for example `prompts/ci-repair.md`).
    pub prompt: String,
    pub priority: u8,
    pub model_tier: ModelTier,
    /// How many distinct models may be tried for one task.
    pub max_attempts: u32,
    /// Total provider invocations for one task, shared by draft, repair and failover calls.
    pub max_invocations: u32,
    /// Maximum verification-driven repair rounds per model.
    #[serde(default)]
    pub max_repair_rounds: u32,
    /// Total LLM requests reported by provider events for one task.
    pub max_llm_requests: u32,
    /// Wall-clock budget for the whole task.
    pub budget_seconds: u64,
    /// Per-invocation timeout (shortened when the task budget is lower).
    pub timeout_seconds: u64,
    /// Verification profile name from `verification_profiles`.
    pub verification: String,
    /// Whether a successful model call must leave edits in the workspace.
    #[serde(default)]
    pub requires_edits: bool,
    #[serde(default)]
    pub autonomy: Autonomy,
    #[serde(default)]
    pub edit_policy: EditPolicy,
    /// Optional structured output contract validated before accepting a response.
    #[serde(default, skip_serializing_if = "OutputContract::is_none")]
    pub output_contract: OutputContract,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub version: u32,
    #[serde(default)]
    pub scheduler: SchedulerConfig,
    pub models: Vec<ModelConfig>,
    pub providers: BTreeMap<String, ProviderConfig>,
    #[serde(default)]
    pub verification_profiles: BTreeMap<String, VerificationProfile>,
    /// Agent configurations keyed by task kind (`ci_repair`, `semantic_regression`, ...).
    pub agents: BTreeMap<String, AgentConfig>,
}

impl Config {
    pub fn embedded() -> Result<Self> {
        let config: Self = serde_json::from_str(EMBEDDED_CONFIG)
            .map_err(|source| json_err("config/fission-agents.json", source))?;
        config.validate()?;
        Ok(config)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|source| io_err(path, source))?;
        let config: Self = serde_json::from_str(&text).map_err(|source| json_err(path, source))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != 1 {
            return Err(AgentError::Config(format!(
                "unsupported config version {}; expected 1",
                self.version
            )));
        }
        if self.scheduler.max_concurrent == 0 {
            return Err(AgentError::Config(
                "scheduler.max_concurrent must be at least 1".to_owned(),
            ));
        }
        if self.scheduler.lease_seconds == 0 {
            return Err(AgentError::Config(
                "scheduler.lease_seconds must be at least 1".to_owned(),
            ));
        }
        self.validate_providers()?;
        self.validate_models()?;
        self.validate_verifications()?;
        self.validate_agents()
    }

    fn validate_providers(&self) -> Result<()> {
        if self.providers.is_empty() {
            return Err(AgentError::Config(
                "at least one provider must be configured".to_owned(),
            ));
        }
        for (name, provider) in &self.providers {
            if name.trim().is_empty() {
                return Err(AgentError::Config("provider name must not be empty".to_owned()));
            }
            if provider.command.trim().is_empty() {
                return Err(AgentError::Config(format!(
                    "provider `{name}` has an empty command"
                )));
            }
            if provider.timeout_seconds == 0 {
                return Err(AgentError::Config(format!(
                    "provider `{name}` timeout_seconds must be at least 1"
                )));
            }
        }
        Ok(())
    }

    fn validate_models(&self) -> Result<()> {
        if self.models.is_empty() {
            return Err(AgentError::Config(
                "at least one model must be configured".to_owned(),
            ));
        }
        let mut seen = BTreeSet::new();
        for model in &self.models {
            if !valid_model_id(&model.id) {
                return Err(AgentError::Config(format!(
                    "model id `{}` must match [A-Za-z0-9][A-Za-z0-9._/:+-]{{0,79}}",
                    model.id
                )));
            }
            if !seen.insert(model.id.as_str()) {
                return Err(AgentError::Config(format!("duplicate model id `{}`", model.id)));
            }
            if !self.providers.contains_key(&model.provider) {
                return Err(AgentError::Config(format!(
                    "model `{}` references unknown provider `{}`",
                    model.id, model.provider
                )));
            }
            if model.weight == 0 {
                return Err(AgentError::Config(format!(
                    "model `{}` weight must be at least 1",
                    model.id
                )));
            }
            if model.rate_limit.requests_per_window > 0 && model.rate_limit.window_seconds == 0 {
                return Err(AgentError::Config(format!(
                    "model `{}` rate_limit.window_seconds must be at least 1",
                    model.id
                )));
            }
        }
        if !self.models.iter().any(|model| model.enabled) {
            return Err(AgentError::Config(
                "at least one model must be enabled".to_owned(),
            ));
        }
        Ok(())
    }

    fn validate_verifications(&self) -> Result<()> {
        for (name, profile) in &self.verification_profiles {
            let mut check_names = BTreeSet::new();
            for check in &profile.checks {
                if check.name.trim().is_empty() {
                    return Err(AgentError::Config(format!(
                        "verification profile `{name}` has a check with an empty name"
                    )));
                }
                if !check_names.insert(check.name.as_str()) {
                    return Err(AgentError::Config(format!(
                        "verification profile `{name}` has duplicate check `{}`",
                        check.name
                    )));
                }
                if check.program.trim().is_empty() {
                    return Err(AgentError::Config(format!(
                        "verification profile `{name}` check `{}` has an empty program",
                        check.name
                    )));
                }
                if check.timeout_seconds == 0 {
                    return Err(AgentError::Config(format!(
                        "verification profile `{name}` check `{}` timeout_seconds must be at least 1",
                        check.name
                    )));
                }
            }
        }
        Ok(())
    }

    fn validate_agents(&self) -> Result<()> {
        if self.agents.is_empty() {
            return Err(AgentError::Config(
                "at least one agent must be configured".to_owned(),
            ));
        }
        for (key, agent) in &self.agents {
            let Some(kind) = TaskKind::parse(key) else {
                return Err(AgentError::Config(format!(
                    "agent key `{key}` is not a known task kind"
                )));
            };
            if key != kind.as_str() {
                return Err(AgentError::Config(format!(
                    "agent key `{key}` must use the canonical form `{}`",
                    kind.as_str()
                )));
            }
            if agent.name.trim().is_empty() {
                return Err(AgentError::Config(format!("agent `{key}` has an empty name")));
            }
            if agent.prompt.trim().is_empty() {
                return Err(AgentError::Config(format!(
                    "agent `{key}` has an empty prompt path"
                )));
            }
            if agent.priority > 100 {
                return Err(AgentError::Config(format!(
                    "agent `{key}` priority must be between 0 and 100"
                )));
            }
            if agent.max_attempts == 0 {
                return Err(AgentError::Config(format!(
                    "agent `{key}` max_attempts must be at least 1"
                )));
            }
            if agent.max_invocations == 0 {
                return Err(AgentError::Config(format!(
                    "agent `{key}` max_invocations must be at least 1"
                )));
            }
            if agent.max_llm_requests == 0 {
                return Err(AgentError::Config(format!(
                    "agent `{key}` max_llm_requests must be at least 1"
                )));
            }
            if agent.budget_seconds == 0 || agent.timeout_seconds == 0 {
                return Err(AgentError::Config(format!(
                    "agent `{key}` budget_seconds and timeout_seconds must be at least 1"
                )));
            }
            if !self.verification_profiles.contains_key(&agent.verification) {
                return Err(AgentError::Config(format!(
                    "agent `{key}` references unknown verification profile `{}`",
                    agent.verification
                )));
            }
            if agent.output_contract == OutputContract::ReviewJson && agent.requires_edits {
                return Err(AgentError::Config(format!(
                    "agent `{key}` uses the `review_json` output contract but requires edits"
                )));
            }
            if let Some(max_files) = agent.edit_policy.max_files
                && max_files == 0
            {
                return Err(AgentError::Config(format!(
                    "agent `{key}` edit_policy.max_files must be at least 1"
                )));
            }
        }
        for kind in TaskKind::ALL {
            if !self.agents.contains_key(kind.as_str()) {
                return Err(AgentError::Config(format!(
                    "missing agent configuration for task kind `{kind}`"
                )));
            }
        }
        Ok(())
    }

    pub fn agent(&self, kind: TaskKind) -> Result<&AgentConfig> {
        self.agents
            .get(kind.as_str())
            .ok_or_else(|| AgentError::Config(format!("no agent configured for task kind `{kind}`")))
    }

    pub fn profile(&self, agent: &AgentConfig) -> Result<&VerificationProfile> {
        self.verification_profiles
            .get(&agent.verification)
            .ok_or_else(|| {
                AgentError::Config(format!(
                    "agent `{}` references unknown verification profile `{}`",
                    agent.name, agent.verification
                ))
            })
    }
}

fn valid_model_id(id: &str) -> bool {
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    let len = id.chars().count();
    len <= 80 && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | ':' | '+' | '-'))
}

#[cfg(test)]
mod tests {
    use super::{Config, ModelTier, OutputContract};

    #[test]
    fn embedded_config_is_valid_and_covers_every_kind() {
        let config = Config::embedded().expect("embedded config");
        assert_eq!(config.agents.len(), super::TaskKind::ALL.len());
        for kind in super::TaskKind::ALL {
            let agent = config.agent(kind).expect("agent for every kind");
            assert!(config.profile(agent).is_ok());
            assert!(agent.prompt.starts_with("prompts/"));
        }
    }

    #[test]
    fn rejects_unknown_provider_and_missing_kind() {
        let mut config = Config::embedded().expect("embedded config");
        config.models[0].provider = "missing".to_owned();
        assert!(config.validate().is_err());

        let mut config = Config::embedded().expect("embedded config");
        config.agents.remove("review");
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_duplicate_model_ids_and_zero_weights() {
        let mut config = Config::embedded().expect("embedded config");
        let duplicate = config.models[0].clone();
        config.models.push(duplicate);
        assert!(config.validate().is_err());

        let mut config = Config::embedded().expect("embedded config");
        config.models[0].weight = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn tier_order_is_preferred_before_fallback() {
        assert!(ModelTier::Preferred.rank() < ModelTier::Standard.rank());
        assert!(ModelTier::Standard.rank() < ModelTier::Fallback.rank());
    }

    #[test]
    fn rejects_review_contract_on_editing_agent() {
        let mut config = Config::embedded().expect("embedded config");
        config
            .agents
            .get_mut("ci_repair")
            .expect("ci_repair")
            .output_contract = OutputContract::ReviewJson;
        assert!(config.validate().is_err());
    }
}
