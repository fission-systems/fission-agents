//! Persistent task queue with priorities, leases, concurrency and daily caps.
//!
//! State lives in one JSON file; every transition is explicit and time is passed in by the
//! caller so queue behaviour can be tested deterministically.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::policy::SchedulerConfig;
use super::task::Task;
use super::telemetry::Outcome;
use super::time::utc_date;
use crate::error::{AgentError, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    pub worker_id: String,
    pub claimed_at: u64,
    pub expires_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueEntry {
    pub task: Task,
    pub priority: u8,
    pub status: QueueStatus,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<Lease>,
    #[serde(default)]
    pub attempts: u32,
    #[serde(default)]
    pub requeues: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<Outcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerState {
    #[serde(default)]
    pub entries: BTreeMap<String, QueueEntry>,
    /// Started task count per UTC day, used for `max_daily_tasks`.
    #[serde(default)]
    pub runs_by_day: BTreeMap<String, u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueResult {
    Added,
    Duplicate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct QueueCounts {
    pub queued: usize,
    pub running: usize,
    pub completed: usize,
    pub failed: usize,
    pub cancelled: usize,
}

impl SchedulerState {
    /// Add a task. The task id is the idempotency key: enqueueing the same id twice is a no-op.
    pub fn enqueue(&mut self, task: Task, default_priority: u8, now: u64) -> Result<EnqueueResult> {
        if task.id.trim().is_empty() {
            return Err(AgentError::State("task id must not be empty".to_owned()));
        }
        let priority = task.priority.unwrap_or(default_priority);
        if priority > 100 {
            return Err(AgentError::State(format!(
                "task `{}` priority {priority} must be between 0 and 100",
                task.id
            )));
        }
        if self.entries.contains_key(&task.id) {
            return Ok(EnqueueResult::Duplicate);
        }
        let id = task.id.clone();
        self.entries.insert(
            id,
            QueueEntry {
                task,
                priority,
                status: QueueStatus::Queued,
                created_at: now,
                updated_at: now,
                started_at: None,
                finished_at: None,
                lease: None,
                attempts: 0,
                requeues: 0,
                outcome: None,
                error: None,
            },
        );
        Ok(EnqueueResult::Added)
    }

    /// Requeue running tasks whose lease expired and return how many were requeued.
    pub fn reap_expired(&mut self, now: u64) -> usize {
        let mut reaped = 0;
        for entry in self.entries.values_mut() {
            let expired = entry.lease.as_ref().is_some_and(|lease| lease.expires_at <= now);
            if entry.status == QueueStatus::Running && expired {
                entry.status = QueueStatus::Queued;
                entry.lease = None;
                entry.requeues = entry.requeues.saturating_add(1);
                entry.updated_at = now;
                reaped += 1;
            }
        }
        reaped
    }

    #[must_use]
    pub fn active_count(&self) -> usize {
        self.entries
            .values()
            .filter(|entry| entry.status == QueueStatus::Running)
            .count()
    }

    /// Claim the next eligible task. Returns `None` when concurrency or daily budget is reached,
    /// or when no queued task exists.
    pub fn reserve(&mut self, config: &SchedulerConfig, worker_id: &str, now: u64) -> Option<Task> {
        if worker_id.trim().is_empty() {
            return None;
        }
        self.reap_expired(now);
        if self.active_count() >= config.max_concurrent as usize {
            return None;
        }
        let today = utc_date(now);
        let runs_today = self.runs_by_day.get(&today).copied().unwrap_or(0);
        if runs_today >= config.max_daily_tasks {
            return None;
        }
        let next_id = self
            .entries
            .values()
            .filter(|entry| entry.status == QueueStatus::Queued)
            .min_by_key(|entry| (Reverse(entry.priority), entry.created_at, entry.task.id.clone()))
            .map(|entry| entry.task.id.clone())?;
        let entry = self.entries.get_mut(&next_id)?;
        entry.status = QueueStatus::Running;
        entry.lease = Some(Lease {
            worker_id: worker_id.to_owned(),
            claimed_at: now,
            expires_at: now.saturating_add(config.lease_seconds),
        });
        entry.attempts = entry.attempts.saturating_add(1);
        entry.started_at.get_or_insert(now);
        entry.updated_at = now;
        entry.finished_at = None;
        entry.outcome = None;
        entry.error = None;
        *self.runs_by_day.entry(today).or_insert(0) += 1;
        Some(entry.task.clone())
    }

    /// Record the terminal outcome of a run. A non-success outcome marks the entry `failed`; use
    /// [`Self::requeue`] when an operator wants to retry it.
    pub fn complete(&mut self, task_id: &str, outcome: Outcome, now: u64) -> Result<()> {
        let entry = self
            .entries
            .get_mut(task_id)
            .ok_or_else(|| AgentError::State(format!("unknown task `{task_id}`")))?;
        entry.status = if outcome.is_success() {
            QueueStatus::Completed
        } else {
            QueueStatus::Failed
        };
        entry.outcome = Some(outcome);
        entry.error = None;
        entry.lease = None;
        entry.finished_at = Some(now);
        entry.updated_at = now;
        Ok(())
    }

    /// Mark a task failed before or without a model outcome (for example a missing workspace).
    pub fn fail(&mut self, task_id: &str, message: impl Into<String>, now: u64) -> Result<()> {
        let entry = self
            .entries
            .get_mut(task_id)
            .ok_or_else(|| AgentError::State(format!("unknown task `{task_id}`")))?;
        entry.status = QueueStatus::Failed;
        entry.error = Some(message.into());
        entry.lease = None;
        entry.finished_at = Some(now);
        entry.updated_at = now;
        Ok(())
    }

    /// Put a failed, cancelled or completed task back in the queue.
    pub fn requeue(&mut self, task_id: &str, now: u64) -> Result<()> {
        let entry = self
            .entries
            .get_mut(task_id)
            .ok_or_else(|| AgentError::State(format!("unknown task `{task_id}`")))?;
        if entry.status == QueueStatus::Running {
            return Err(AgentError::State(format!(
                "task `{task_id}` is running; wait for its lease to expire or complete it first"
            )));
        }
        entry.status = QueueStatus::Queued;
        entry.lease = None;
        entry.finished_at = None;
        entry.outcome = None;
        entry.error = None;
        entry.requeues = entry.requeues.saturating_add(1);
        entry.updated_at = now;
        Ok(())
    }

    pub fn cancel(&mut self, task_id: &str, now: u64) -> Result<()> {
        let entry = self
            .entries
            .get_mut(task_id)
            .ok_or_else(|| AgentError::State(format!("unknown task `{task_id}`")))?;
        if entry.status == QueueStatus::Running {
            return Err(AgentError::State(format!(
                "task `{task_id}` is running; cancel is only allowed before or after a run"
            )));
        }
        entry.status = QueueStatus::Cancelled;
        entry.lease = None;
        entry.updated_at = now;
        Ok(())
    }

    #[must_use]
    pub fn get(&self, task_id: &str) -> Option<&QueueEntry> {
        self.entries.get(task_id)
    }

    #[must_use]
    pub fn counts(&self) -> QueueCounts {
        let mut counts = QueueCounts::default();
        for entry in self.entries.values() {
            match entry.status {
                QueueStatus::Queued => counts.queued += 1,
                QueueStatus::Running => counts.running += 1,
                QueueStatus::Completed => counts.completed += 1,
                QueueStatus::Failed => counts.failed += 1,
                QueueStatus::Cancelled => counts.cancelled += 1,
            }
        }
        counts
    }
}

#[cfg(test)]
mod tests {
    use super::{EnqueueResult, QueueStatus, SchedulerState};
    use crate::core::policy::SchedulerConfig;
    use crate::core::task::{Task, TaskKind};
    use crate::core::telemetry::Outcome;

    fn task(id: &str, priority: Option<u8>) -> Task {
        let mut task = Task::new(TaskKind::Review, id, id);
        task.priority = priority;
        task
    }

    #[test]
    fn enqueue_is_idempotent() {
        let mut state = SchedulerState::default();
        assert_eq!(
            state.enqueue(task("a", None), 50, 10).expect("enqueue"),
            EnqueueResult::Added
        );
        assert_eq!(
            state.enqueue(task("a", None), 50, 11).expect("enqueue again"),
            EnqueueResult::Duplicate
        );
        assert_eq!(state.entries.len(), 1);
        assert_eq!(state.entries["a"].priority, 50);
    }

    #[test]
    fn reserve_picks_highest_priority_then_oldest() {
        let mut state = SchedulerState::default();
        state.enqueue(task("low", Some(10)), 50, 1).expect("enqueue");
        state.enqueue(task("late", Some(90)), 50, 5).expect("enqueue");
        state.enqueue(task("early", Some(90)), 50, 2).expect("enqueue");
        let config = SchedulerConfig {
            max_concurrent: 1,
            max_daily_tasks: 10,
            lease_seconds: 60,
        };
        let first = state.reserve(&config, "worker-1", 100).expect("first task");
        assert_eq!(first.id, "early");
        assert!(state.reserve(&config, "worker-2", 101).is_none());
        assert_eq!(state.get("early").expect("entry").status, QueueStatus::Running);
    }

    #[test]
    fn daily_cap_and_concurrency_are_enforced() {
        let mut state = SchedulerState::default();
        state.enqueue(task("a", Some(10)), 50, 0).expect("enqueue");
        state.enqueue(task("b", Some(9)), 50, 0).expect("enqueue");
        let config = SchedulerConfig {
            max_concurrent: 2,
            max_daily_tasks: 1,
            lease_seconds: 60,
        };
        assert_eq!(state.reserve(&config, "w", 0).expect("first").id, "a");
        assert!(state.reserve(&config, "w", 1).is_none(), "daily cap reached");
        state.complete("a", Outcome::Completed, 2).expect("complete a");
        // Next day the cap resets and the second task starts.
        assert_eq!(state.reserve(&config, "w", 86_400).expect("next day").id, "b");
    }

    #[test]
    fn expired_lease_requeues_task() {
        let mut state = SchedulerState::default();
        state.enqueue(task("a", None), 50, 0).expect("enqueue");
        let config = SchedulerConfig {
            max_concurrent: 1,
            max_daily_tasks: 10,
            lease_seconds: 60,
        };
        state.reserve(&config, "worker-1", 0).expect("reserve");
        assert_eq!(state.reap_expired(59), 0);
        assert_eq!(state.reap_expired(60), 1);
        let entry = state.get("a").expect("entry");
        assert_eq!(entry.status, QueueStatus::Queued);
        assert_eq!(entry.requeues, 1);
        assert_eq!(entry.attempts, 1);
        let second = state.reserve(&config, "worker-2", 61).expect("reserve again");
        assert_eq!(second.id, "a");
        assert_eq!(state.get("a").expect("entry").attempts, 2);
    }

    #[test]
    fn complete_requeue_and_cancel_transitions() {
        let mut state = SchedulerState::default();
        state.enqueue(task("a", None), 50, 0).expect("enqueue");
        let config = SchedulerConfig::default();
        state.reserve(&config, "w", 10).expect("reserve");
        state
            .complete("a", Outcome::VerificationFailed, 20)
            .expect("complete");
        assert_eq!(state.get("a").expect("entry").status, QueueStatus::Failed);
        state.requeue("a", 30).expect("requeue");
        assert_eq!(state.get("a").expect("entry").status, QueueStatus::Queued);
        state.reserve(&config, "w", 40).expect("reserve again");
        state.complete("a", Outcome::Completed, 50).expect("complete");
        assert_eq!(state.get("a").expect("entry").status, QueueStatus::Completed);
        state.cancel("a", 60).expect("cancel");
        assert_eq!(state.get("a").expect("entry").status, QueueStatus::Cancelled);
        assert_eq!(state.counts().cancelled, 1);
    }

    #[test]
    fn rejects_empty_ids_and_invalid_priority() {
        let mut state = SchedulerState::default();
        assert!(state.enqueue(task("", None), 50, 0).is_err());
        assert!(state.enqueue(task("p", Some(101)), 50, 0).is_err());
    }
}
