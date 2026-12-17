//! Provider abstraction and registry.
//!
#![allow(clippy::result_large_err)]

//! The engine never shells out itself: it asks a named provider to invoke a model. New
//! providers only need to implement [`ModelProvider`].

pub mod command;
pub mod local;
pub mod opencode;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::core::policy::Config;
use crate::core::telemetry::{FailureClass, Usage};
use crate::error::Result;

#[derive(Debug, Clone)]
pub struct ModelRequest {
    pub model: String,
    pub prompt: String,
    pub cwd: PathBuf,
    pub timeout_seconds: u64,
}

#[derive(Debug, Clone)]
pub struct ModelResponse {
    /// Model text output when the provider exposes it. It is never written to telemetry.
    pub text: String,
    pub usage: Usage,
    pub status_codes: Vec<u16>,
    pub retry_after_seconds: Option<u64>,
    pub exit_code: i32,
}

#[derive(Debug, Clone)]
pub struct ProviderFailure {
    pub class: FailureClass,
    pub message: String,
    pub usage: Usage,
    pub status_codes: Vec<u16>,
    pub retry_after_seconds: Option<u64>,
    pub exit_code: Option<i32>,
}

pub type ProviderResult = std::result::Result<ModelResponse, ProviderFailure>;

/// Anything that can run one model invocation in a working directory.
pub trait ModelProvider: Send + Sync {
    fn invoke(&self, request: &ModelRequest) -> ProviderResult;
}

#[derive(Default)]
pub struct ProviderRegistry {
    providers: BTreeMap<String, Arc<dyn ModelProvider>>,
}

impl ProviderRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_config(config: &Config) -> Result<Self> {
        let mut registry = Self::new();
        for (name, provider) in &config.providers {
            let implementation: Arc<dyn ModelProvider> =
                if name == "opencode" || provider.command.to_ascii_lowercase().contains("opencode") {
                    Arc::new(opencode::OpencodeProvider::new(name.clone(), provider.clone()))
                } else {
                    Arc::new(local::LocalProvider::new(name.clone(), provider.clone()))
                };
            registry.insert(name.clone(), implementation);
        }
        Ok(registry)
    }

    pub fn insert(&mut self, name: impl Into<String>, provider: Arc<dyn ModelProvider>) {
        self.providers.insert(name.into(), provider);
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn ModelProvider>> {
        self.providers.get(name).cloned()
    }
}

/// Classify a failed plain-text provider result.
pub(crate) fn classify_text(text: &str) -> FailureClass {
    let lower = text.to_ascii_lowercase();
    if contains_any(
        &lower,
        &[
            "rate limit",
            "rate_limit",
            "rate-limit",
            "too many requests",
            "quota",
        ],
    ) {
        return FailureClass::RateLimited;
    }
    if contains_any(
        &lower,
        &[
            "connection refused",
            "econnrefused",
            "econnreset",
            "enotfound",
            "getaddrinfo",
            "could not resolve host",
            "network is unreachable",
            "service unavailable",
            "bad gateway",
            "gateway timeout",
            "overloaded",
        ],
    ) {
        return FailureClass::ProviderUnavailable;
    }
    FailureClass::Other
}

pub(crate) fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}
