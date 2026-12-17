//! Plain local-command provider.
//!
//! The configured command receives the prompt on stdin (when `prompt_via_stdin` is true) or in
//! argv and prints the model's answer to stdout. It needs no API key or network access, which
//! makes it suitable for a self-hosted model or a deterministic test double.

use super::command::run_provider_command;
use super::{ModelProvider, ModelRequest, ModelResponse, ProviderFailure, ProviderResult, classify_text};
use crate::core::policy::ProviderConfig;
use crate::core::telemetry::{FailureClass, Usage};

#[derive(Debug, Clone)]
pub struct LocalProvider {
    name: String,
    config: ProviderConfig,
}

impl LocalProvider {
    #[must_use]
    pub fn new(name: String, config: ProviderConfig) -> Self {
        Self { name, config }
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl ModelProvider for LocalProvider {
    fn invoke(&self, request: &ModelRequest) -> ProviderResult {
        let timeout = request
            .timeout_seconds
            .min(self.config.timeout_seconds.max(1))
            .max(1);
        let output = match run_provider_command(
            &self.config,
            &request.model,
            &request.prompt,
            &request.cwd,
            timeout,
        ) {
            Ok(output) => output,
            Err(error) => {
                return Err(ProviderFailure {
                    class: FailureClass::InfraFailure,
                    message: error.to_string(),
                    usage: Usage::default(),
                    status_codes: Vec::new(),
                    retry_after_seconds: None,
                    exit_code: None,
                });
            }
        };
        if output.timed_out {
            return Err(ProviderFailure {
                class: FailureClass::Timeout,
                message: "local provider invocation timed out".to_owned(),
                usage: Usage::default(),
                status_codes: Vec::new(),
                retry_after_seconds: None,
                exit_code: output.exit_code,
            });
        }
        if output.success {
            return Ok(ModelResponse {
                text: output.stdout,
                usage: Usage::default(),
                status_codes: Vec::new(),
                retry_after_seconds: None,
                exit_code: output.exit_code.unwrap_or(0),
            });
        }
        let text = format!("{}\n{}", output.stderr, output.stdout);
        Err(ProviderFailure {
            class: classify_text(&text),
            message: output.stderr.chars().take(500).collect(),
            usage: Usage::default(),
            status_codes: Vec::new(),
            retry_after_seconds: None,
            exit_code: output.exit_code,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use super::LocalProvider;
    use crate::core::policy::ProviderConfig;
    use crate::core::telemetry::FailureClass;
    use crate::providers::{ModelProvider, ModelRequest};

    fn request() -> ModelRequest {
        ModelRequest {
            model: "local/test".to_owned(),
            prompt: "hello local".to_owned(),
            cwd: PathBuf::from("."),
            timeout_seconds: 5,
        }
    }

    #[test]
    fn local_provider_pipes_prompt_on_stdin() {
        let provider = LocalProvider::new(
            "local".to_owned(),
            ProviderConfig {
                command: "sh".to_owned(),
                args: vec!["-c".to_owned(), "printf 'echo:'; cat".to_owned()],
                env: BTreeMap::new(),
                timeout_seconds: 5,
                prompt_via_stdin: true,
            },
        );
        let response = provider.invoke(&request()).expect("success");
        assert_eq!(response.text, "echo:hello local");
    }

    #[test]
    fn local_provider_classifies_rate_limit_text() {
        let provider = LocalProvider::new(
            "local".to_owned(),
            ProviderConfig {
                command: "sh".to_owned(),
                args: vec![
                    "-c".to_owned(),
                    "echo 'rate limit exceeded' >&2; exit 1".to_owned(),
                ],
                env: BTreeMap::new(),
                timeout_seconds: 5,
                prompt_via_stdin: true,
            },
        );
        let failure = provider.invoke(&request()).expect_err("failure");
        assert_eq!(failure.class, FailureClass::RateLimited);
    }
}
