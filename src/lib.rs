//! Fission Agents: shared execution engine for free-model maintenance automation.
//!
//! The crate is organised around one engine rather than per-bot scripts:
//! - [`core`]: task routing, policy, model pool, budgets, scheduler, telemetry and prompts;
//! - [`agents`]: registry connecting task kinds to configured agents;
//! - [`providers`]: `OpenCode` and local-command model providers;
//! - [`integrations`]: deterministic verification, git workspace safety and GitHub helpers.

pub mod agents;
pub mod contracts;
pub mod core;
pub mod error;
pub mod integrations;
pub mod providers;
pub mod tasks;
