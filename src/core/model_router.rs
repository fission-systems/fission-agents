//! Deterministic free-model rotation with failover, cooldowns and provider-level outages.
//!
//! Router state is serialisable so cooldowns and usage windows survive across workflow runs.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::policy::{Config, ModelConfig, ModelTier};
use super::telemetry::FailureClass;
use crate::error::{AgentError, Result};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRuntimeState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_until: Option<u64>,
    /// Timestamps of recent calls inside the rate-limit window.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub call_timestamps: Vec<u64>,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub total_calls: u64,
    #[serde(default)]
    pub total_failures: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure_class: Option<FailureClass>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouterState {
    #[serde(default)]
    pub models: BTreeMap<String, ModelRuntimeState>,
    /// Provider name -> epoch seconds until which its models are skipped.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub providers: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Available,
    Disabled,
    CoolingDown { until: u64 },
    WindowLimited { until: u64 },
    ProviderCooling { until: u64 },
}

impl Availability {
    #[must_use]
    pub const fn is_available(self) -> bool {
        matches!(self, Self::Available)
    }
}

#[derive(Debug, Clone)]
pub struct ModelRouter {
    models: Vec<ModelConfig>,
}

impl ModelRouter {
    pub fn from_config(config: &Config) -> Result<Self> {
        if config.models.is_empty() {
            return Err(AgentError::Config(
                "model router requires at least one model".to_owned(),
            ));
        }
        Ok(Self {
            models: config.models.clone(),
        })
    }

    #[must_use]
    pub fn models(&self) -> &[ModelConfig] {
        &self.models
    }

    #[must_use]
    pub fn model(&self, id: &str) -> Option<&ModelConfig> {
        self.models.iter().find(|model| model.id == id)
    }

    /// All enabled models ordered for a task: requested tier first, then the remaining tiers in
    /// preference order. Models inside one tier are weighted and rotated by `seed`.
    #[must_use]
    pub fn ordered_candidates(&self, tier: ModelTier, seed: u64) -> Vec<&ModelConfig> {
        let mut tiers = vec![tier];
        for candidate in [ModelTier::Preferred, ModelTier::Standard, ModelTier::Fallback] {
            if !tiers.contains(&candidate) {
                tiers.push(candidate);
            }
        }
        let mut ordered = Vec::new();
        for tier in tiers {
            let group: Vec<&ModelConfig> = self
                .models
                .iter()
                .filter(|model| model.enabled && model.tier == tier)
                .collect();
            for model in rotate_weighted(group, seed) {
                if !ordered
                    .iter()
                    .any(|existing: &&ModelConfig| existing.id == model.id)
                {
                    ordered.push(model);
                }
            }
        }
        ordered
    }

    /// First model in preference order that has not been tried for this task and is not cooling
    /// down or window-limited.
    #[must_use]
    pub fn select_next<'a>(
        &'a self,
        tier: ModelTier,
        seed: u64,
        state: &RouterState,
        now: u64,
        tried: &[String],
    ) -> Option<&'a ModelConfig> {
        self.ordered_candidates(tier, seed).into_iter().find(|model| {
            !tried.iter().any(|id| id == &model.id) && self.availability(model, state, now).is_available()
        })
    }

    #[must_use]
    pub fn availability(&self, model: &ModelConfig, state: &RouterState, now: u64) -> Availability {
        if !model.enabled {
            return Availability::Disabled;
        }
        if let Some(&until) = state.providers.get(&model.provider)
            && until > now
        {
            return Availability::ProviderCooling { until };
        }
        let runtime = state.models.get(&model.id);
        if let Some(runtime) = runtime {
            if let Some(until) = runtime.cooldown_until
                && until > now
            {
                return Availability::CoolingDown { until };
            }
            if model.rate_limit.requests_per_window > 0 {
                let window = model.rate_limit.window_seconds;
                let active: Vec<u64> = runtime
                    .call_timestamps
                    .iter()
                    .copied()
                    .filter(|&stamp| stamp.saturating_add(window) > now)
                    .collect();
                if u32::try_from(active.len()).unwrap_or(u32::MAX) >= model.rate_limit.requests_per_window {
                    let oldest = active.first().copied().unwrap_or(now);
                    return Availability::WindowLimited {
                        until: oldest.saturating_add(window),
                    };
                }
            }
        }
        Availability::Available
    }

    /// Charge one provider invocation before the call is made and enforce the window limit.
    pub fn record_call(&self, state: &mut RouterState, model: &ModelConfig, now: u64) {
        let runtime = state.models.entry(model.id.clone()).or_default();
        runtime.total_calls = runtime.total_calls.saturating_add(1);
        let window = model.rate_limit.window_seconds.max(1);
        runtime
            .call_timestamps
            .retain(|&stamp| stamp.saturating_add(window) > now);
        runtime.call_timestamps.push(now);
        let limit = model.rate_limit.requests_per_window;
        if limit > 0 {
            let Ok(limit) = usize::try_from(limit) else {
                return;
            };
            if runtime.call_timestamps.len() > limit {
                let overflow = runtime.call_timestamps.len() - limit;
                let until = runtime.call_timestamps[overflow - 1].saturating_add(window);
                runtime.cooldown_until = Some(runtime.cooldown_until.map_or(until, |cur| cur.max(until)));
            }
        }
    }

    pub fn record_success(&self, state: &mut RouterState, model_id: &str) {
        let runtime = state.models.entry(model_id.to_owned()).or_default();
        runtime.consecutive_failures = 0;
        runtime.last_failure_class = Some(FailureClass::Ok);
    }

    /// Update cooldown and failure counters after a failed attempt. `retry_after` is the server's
    /// hint when one was reported in provider output.
    pub fn record_failure(
        &self,
        state: &mut RouterState,
        model: &ModelConfig,
        class: FailureClass,
        now: u64,
        retry_after: Option<u64>,
    ) {
        let runtime = state.models.entry(model.id.clone()).or_default();
        runtime.consecutive_failures = runtime.consecutive_failures.saturating_add(1);
        runtime.total_failures = runtime.total_failures.saturating_add(1);
        runtime.last_failure_class = Some(class);
        if !class.cools_model() {
            return;
        }
        let configured = model.rate_limit.cooldown_seconds.max(1);
        let seconds = match class {
            FailureClass::RateLimited => retry_after.unwrap_or(configured).max(1),
            FailureClass::ModelUnavailable => retry_after.unwrap_or_else(|| configured.max(3_600)),
            FailureClass::ProviderUnavailable => retry_after.unwrap_or_else(|| configured.max(300)),
            FailureClass::Timeout => configured / 2,
            _ => configured,
        }
        .max(1);
        let until = now.saturating_add(seconds);
        runtime.cooldown_until = Some(runtime.cooldown_until.map_or(until, |cur| cur.max(until)));
        if class.affects_provider() {
            let provider_until =
                now.saturating_add(retry_after.unwrap_or_else(|| configured.max(300)).max(1));
            state.providers.insert(
                model.provider.clone(),
                state
                    .providers
                    .get(&model.provider)
                    .map_or(provider_until, |cur| *cur.max(&provider_until)),
            );
        }
    }
}

fn rotate_weighted(group: Vec<&ModelConfig>, seed: u64) -> Vec<&ModelConfig> {
    if group.is_empty() {
        return group;
    }
    let total: usize = group.iter().map(|model| model.weight as usize).sum();
    if total == 0 {
        return group;
    }
    let mut expanded = Vec::with_capacity(total);
    for model in &group {
        for _ in 0..model.weight {
            expanded.push(*model);
        }
    }
    let offset = usize::try_from(seed % total as u64).unwrap_or(0);
    let mut rotated = Vec::with_capacity(group.len());
    for model in expanded.iter().cycle().skip(offset).take(total) {
        if !rotated
            .iter()
            .any(|existing: &&ModelConfig| existing.id == model.id)
        {
            rotated.push(*model);
        }
    }
    rotated
}

#[cfg(test)]
mod tests {
    use super::{Availability, ModelRouter, RouterState};
    use crate::core::policy::{Config, ModelTier};
    use crate::core::telemetry::FailureClass;

    fn router() -> ModelRouter {
        ModelRouter::from_config(&Config::embedded().expect("embedded config")).expect("router")
    }

    #[test]
    fn seed_rotates_models_within_a_tier() {
        let router = router();
        let first: Vec<&str> = router
            .ordered_candidates(ModelTier::Preferred, 0)
            .into_iter()
            .map(|model| model.id.as_str())
            .collect();
        let second: Vec<&str> = router
            .ordered_candidates(ModelTier::Preferred, 3)
            .into_iter()
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(first.len(), 3);
        assert_ne!(first, second);
        let mut a = first.clone();
        let mut b = second.clone();
        a.sort_unstable();
        b.sort_unstable();
        assert_eq!(a, b);
    }

    #[test]
    fn rate_limited_model_cools_down_and_next_is_selected() {
        let router = router();
        let mut state = RouterState::default();
        let first = router
            .select_next(ModelTier::Preferred, 0, &state, 100, &[])
            .expect("first")
            .clone();
        router.record_call(&mut state, &first, 100);
        router.record_failure(&mut state, &first, FailureClass::RateLimited, 100, Some(120));
        assert_eq!(
            router.availability(&first, &state, 150),
            Availability::CoolingDown { until: 220 }
        );
        let tried = vec![first.id.clone()];
        let next = router
            .select_next(ModelTier::Preferred, 0, &state, 150, &tried)
            .expect("second")
            .clone();
        assert_ne!(next.id, first.id);
        assert_eq!(router.availability(&first, &state, 220), Availability::Available);
    }

    #[test]
    fn provider_outage_cools_every_model_of_that_provider() {
        let router = router();
        let mut state = RouterState::default();
        let model = router.model("deepseek-v4.1-flash-free").expect("model").clone();
        router.record_failure(&mut state, &model, FailureClass::ProviderUnavailable, 1_000, None);
        for candidate in router.models() {
            assert!(matches!(
                router.availability(candidate, &state, 1_100),
                Availability::ProviderCooling { .. }
            ));
        }
        assert!(
            router
                .select_next(ModelTier::Preferred, 0, &state, 1_100, &[])
                .is_none()
        );
    }

    #[test]
    fn window_limit_sets_cooldown_until_oldest_call_expires() {
        let router = router();
        let mut state = RouterState::default();
        let model = router.model("deepseek-v4.1-flash-free").expect("model").clone();
        let limit = model.rate_limit.requests_per_window;
        assert!(limit > 0);
        for _ in 0..limit {
            assert!(router.availability(&model, &state, 500).is_available());
            router.record_call(&mut state, &model, 500);
        }
        assert!(matches!(
            router.availability(&model, &state, 510),
            Availability::WindowLimited { .. }
        ));
        let window = model.rate_limit.window_seconds;
        assert!(router.availability(&model, &state, 500 + window).is_available());
    }

    #[test]
    fn success_resets_consecutive_failures() {
        let router = router();
        let mut state = RouterState::default();
        let model = router.model("deepseek-v4.1-flash-free").expect("model").clone();
        router.record_failure(&mut state, &model, FailureClass::NoChanges, 10, None);
        assert_eq!(state.models[&model.id].consecutive_failures, 1);
        router.record_success(&mut state, &model.id);
        assert_eq!(state.models[&model.id].consecutive_failures, 0);
        assert_eq!(state.models[&model.id].last_failure_class, Some(FailureClass::Ok));
    }
}
