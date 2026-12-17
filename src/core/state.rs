//! File-backed state directory used by the CLI and workflow entrypoints.
//!
//! ```text
//! state/
//!   queue.json     SchedulerState
//!   router.json    RouterState (cooldowns and rate windows)
//!   metrics.jsonl  append-only telemetry, one TaskMetrics per line
//! ```

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde::de::DeserializeOwned;

use super::model_router::RouterState;
use super::scheduler::SchedulerState;
use crate::error::{Result, io_err, json_err};

#[derive(Debug, Clone)]
pub struct StateStore {
    dir: PathBuf,
}

impl StateStore {
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    #[must_use]
    pub fn queue_path(&self) -> PathBuf {
        self.dir.join("queue.json")
    }

    #[must_use]
    pub fn router_path(&self) -> PathBuf {
        self.dir.join("router.json")
    }

    #[must_use]
    pub fn metrics_path(&self) -> PathBuf {
        self.dir.join("metrics.jsonl")
    }

    pub fn load_scheduler(&self) -> Result<SchedulerState> {
        read_json_or_default(&self.queue_path())
    }

    pub fn save_scheduler(&self, state: &SchedulerState) -> Result<()> {
        write_json_atomic(&self.queue_path(), state)
    }

    pub fn load_router(&self) -> Result<RouterState> {
        read_json_or_default(&self.router_path())
    }

    pub fn save_router(&self, state: &RouterState) -> Result<()> {
        write_json_atomic(&self.router_path(), state)
    }
}

fn read_json_or_default<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            if text.trim().is_empty() {
                return Ok(T::default());
            }
            serde_json::from_str(&text).map_err(|source| json_err(path, source))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(source) => Err(io_err(path, source)),
    }
}

pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| io_err(parent, source))?;
    }
    let text = serde_json::to_string_pretty(value).map_err(|source| json_err(path, source))?;
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&tmp, format!("{text}\n")).map_err(|source| io_err(&tmp, source))?;
    std::fs::rename(&tmp, path).map_err(|source| io_err(path, source))
}

#[cfg(test)]
mod tests {
    use super::StateStore;
    use crate::core::model_router::RouterState;
    use crate::core::scheduler::SchedulerState;

    #[test]
    fn missing_state_files_load_as_defaults() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = StateStore::new(dir.path());
        assert_eq!(
            store.load_scheduler().expect("scheduler"),
            SchedulerState::default()
        );
        assert_eq!(store.load_router().expect("router"), RouterState::default());
    }

    #[test]
    fn round_trips_scheduler_and_router_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = StateStore::new(dir.path());
        let mut scheduler = SchedulerState::default();
        scheduler.entries.insert(
            "x".to_owned(),
            crate::core::scheduler::QueueEntry {
                task: crate::core::task::Task::new(crate::core::task::TaskKind::Review, "x", "title"),
                priority: 10,
                status: crate::core::scheduler::QueueStatus::Queued,
                created_at: 1,
                updated_at: 1,
                started_at: None,
                finished_at: None,
                lease: None,
                attempts: 0,
                requeues: 0,
                outcome: None,
                error: None,
            },
        );
        store.save_scheduler(&scheduler).expect("save scheduler");
        assert_eq!(store.load_scheduler().expect("load scheduler"), scheduler);
        let mut router = RouterState::default();
        router.providers.insert("opencode".to_owned(), 500);
        store.save_router(&router).expect("save router");
        assert_eq!(store.load_router().expect("load router"), router);
        assert!(store.metrics_path().ends_with("metrics.jsonl"));
    }
}
