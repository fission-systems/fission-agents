//! Per-task resource accounting shared by model failover, repair rounds and verification.
//!
//! Every provider invocation, every reported LLM request and every verification-driven repair
//! round is charged against the same task budget, so switching models cannot restart the clock.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetLimits {
    pub max_invocations: u32,
    pub max_llm_requests: u32,
    pub max_wall_seconds: u64,
    pub max_repair_rounds: u32,
    /// A call is not started when less than this many seconds remain on the wall clock.
    pub min_call_seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exhaustion {
    Invocations,
    LlmRequests,
    WallClock,
    RepairRounds,
}

impl fmt::Display for Exhaustion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::Invocations => "provider invocation budget spent",
            Self::LlmRequests => "LLM request budget spent",
            Self::WallClock => "wall-clock budget spent",
            Self::RepairRounds => "repair-round budget spent",
        };
        f.write_str(text)
    }
}

impl std::error::Error for Exhaustion {}

#[derive(Debug, Clone)]
pub struct Budget {
    limits: BudgetLimits,
    started_at: u64,
    invocations_used: u32,
    llm_requests_used: u32,
    repair_rounds_used: u32,
}

impl Budget {
    #[must_use]
    pub fn new(limits: BudgetLimits, started_at: u64) -> Self {
        Self {
            limits,
            started_at,
            invocations_used: 0,
            llm_requests_used: 0,
            repair_rounds_used: 0,
        }
    }

    #[must_use]
    pub fn limits(&self) -> BudgetLimits {
        self.limits
    }

    #[must_use]
    pub fn invocations_used(&self) -> u32 {
        self.invocations_used
    }

    #[must_use]
    pub fn llm_requests_used(&self) -> u32 {
        self.llm_requests_used
    }

    #[must_use]
    pub fn repair_rounds_used(&self) -> u32 {
        self.repair_rounds_used
    }

    #[must_use]
    pub fn remaining_seconds(&self, now: u64) -> u64 {
        self.limits
            .max_wall_seconds
            .saturating_sub(now.saturating_sub(self.started_at))
    }

    /// Charge one provider invocation and return the timeout to use for it.
    ///
    /// The returned timeout is shortened to the time left on the task wall clock. When the task
    /// has no time left to make a meaningful call, nothing is charged and `WallClock` is returned.
    pub fn begin_invocation(&mut self, requested_seconds: u64, now: u64) -> Result<u64, Exhaustion> {
        if self.invocations_used >= self.limits.max_invocations {
            return Err(Exhaustion::Invocations);
        }
        let remaining = self.remaining_seconds(now);
        let minimum = self.limits.min_call_seconds.max(1);
        if remaining < minimum {
            return Err(Exhaustion::WallClock);
        }
        self.invocations_used += 1;
        Ok(requested_seconds.min(remaining).max(1))
    }

    /// Record the LLM requests an invocation actually issued.
    pub fn record_llm_requests(&mut self, requests: u32) -> Result<(), Exhaustion> {
        self.llm_requests_used = self.llm_requests_used.saturating_add(requests);
        if self.llm_requests_used > self.limits.max_llm_requests {
            return Err(Exhaustion::LlmRequests);
        }
        Ok(())
    }

    /// Charge one verification-driven repair round.
    pub fn begin_repair(&mut self) -> Result<(), Exhaustion> {
        if self.repair_rounds_used >= self.limits.max_repair_rounds {
            return Err(Exhaustion::RepairRounds);
        }
        self.repair_rounds_used += 1;
        Ok(())
    }

    #[must_use]
    pub fn has_invocations_left(&self) -> bool {
        self.invocations_used < self.limits.max_invocations
    }
}

#[cfg(test)]
mod tests {
    use super::{Budget, BudgetLimits, Exhaustion};

    fn limits() -> BudgetLimits {
        BudgetLimits {
            max_invocations: 3,
            max_llm_requests: 10,
            max_wall_seconds: 600,
            max_repair_rounds: 2,
            min_call_seconds: 120,
        }
    }

    #[test]
    fn invocation_timeout_is_shortened_to_remaining_wall_clock() {
        let mut budget = Budget::new(limits(), 1_000);
        assert_eq!(budget.begin_invocation(720, 1_000).expect("first call"), 600);
        assert_eq!(budget.begin_invocation(300, 1_100).expect("second call"), 300);
        assert_eq!(budget.invocations_used(), 2);
    }

    #[test]
    fn stops_when_less_than_minimum_time_remains() {
        let mut budget = Budget::new(limits(), 1_000);
        assert_eq!(budget.begin_invocation(720, 1_480).expect("call"), 120);
        assert_eq!(budget.begin_invocation(720, 1_481), Err(Exhaustion::WallClock));
        assert_eq!(budget.invocations_used(), 1);
    }

    #[test]
    fn enforces_invocation_and_request_limits() {
        let mut budget = Budget::new(limits(), 0);
        for _ in 0..3 {
            budget.begin_invocation(60, 0).expect("within limit");
        }
        assert_eq!(budget.begin_invocation(60, 0), Err(Exhaustion::Invocations));
        assert!(budget.record_llm_requests(7).is_ok());
        assert_eq!(budget.record_llm_requests(4), Err(Exhaustion::LlmRequests));
        assert_eq!(budget.llm_requests_used(), 11);
    }

    #[test]
    fn enforces_repair_round_limit() {
        let mut budget = Budget::new(limits(), 0);
        budget.begin_repair().expect("first");
        budget.begin_repair().expect("second");
        assert_eq!(budget.begin_repair(), Err(Exhaustion::RepairRounds));
    }
}
