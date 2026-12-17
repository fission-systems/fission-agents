//! `OpenCode` CLI adapter.
//!
//! `opencode run --format json` emits one JSON object per line. This module reads token usage,
//! status codes and `Retry-After` hints from those events and classifies provider-side failures
//! without letting model text trigger a false rate-limit classification.

use std::collections::BTreeSet;

use serde_json::Value;

use super::command::{CommandOutput, run_provider_command};
use super::{
    ModelProvider, ModelRequest, ModelResponse, ProviderFailure, ProviderResult, classify_text, contains_any,
};
use crate::core::policy::ProviderConfig;
use crate::core::telemetry::{FailureClass, Usage};
use crate::error::AgentError;

#[derive(Debug, Clone)]
pub struct OpencodeProvider {
    name: String,
    config: ProviderConfig,
}

impl OpencodeProvider {
    #[must_use]
    pub fn new(name: String, config: ProviderConfig) -> Self {
        Self { name, config }
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl ModelProvider for OpencodeProvider {
    fn invoke(&self, request: &ModelRequest) -> ProviderResult {
        let timeout = request
            .timeout_seconds
            .min(self.config.timeout_seconds.max(1))
            .max(1);
        let output = run_provider_command(
            &self.config,
            &request.model,
            &request.prompt,
            &request.cwd,
            timeout,
        )
        .map_err(|error| start_failure(&error))?;
        classify_output(&output).into_result()
    }
}

fn start_failure(error: &AgentError) -> ProviderFailure {
    ProviderFailure {
        class: FailureClass::InfraFailure,
        message: error.to_string(),
        usage: Usage::default(),
        status_codes: Vec::new(),
        retry_after_seconds: None,
        exit_code: None,
    }
}

struct Classified {
    response: ProviderResult,
}

impl Classified {
    fn into_result(self) -> ProviderResult {
        self.response
    }
}

#[derive(Debug, Default)]
struct EventSummary {
    usage: Usage,
    status_codes: BTreeSet<u16>,
    retry_after: Option<u64>,
    saw_429_event: bool,
    saw_5xx_error_event: bool,
    structured_error_text: Vec<String>,
}

fn classify_output(output: &CommandOutput) -> Classified {
    let events = parse_events(&output.stdout);
    let stderr_events = parse_events(&output.stderr);
    let mut summary = EventSummary::default();
    for event in events.iter().chain(stderr_events.iter()) {
        absorb_event(event, &mut summary);
    }
    let status_codes: Vec<u16> = summary.status_codes.iter().copied().collect();
    let retry_after = summary
        .retry_after
        .or_else(|| parse_retry_after(&output.stdout, &output.stderr));

    if output.timed_out {
        return Classified {
            response: Err(ProviderFailure {
                class: FailureClass::Timeout,
                message: format!(
                    "opencode invocation timed out after {}s",
                    output_timeout_note(output)
                ),
                usage: summary.usage,
                status_codes,
                retry_after_seconds: retry_after,
                exit_code: output.exit_code,
            }),
        };
    }

    if output.success {
        let text = extract_text(&events);
        return Classified {
            response: Ok(ModelResponse {
                text,
                usage: summary.usage,
                status_codes,
                retry_after_seconds: retry_after,
                exit_code: output.exit_code.unwrap_or(0),
            }),
        };
    }

    let scannable = scannable_text(&output.stdout, &output.stderr);
    let class = if summary.saw_429_event {
        FailureClass::RateLimited
    } else if summary.saw_5xx_error_event {
        FailureClass::ProviderUnavailable
    } else {
        classify_scannable(&scannable)
    };
    let detail = summary.structured_error_text.first().cloned().unwrap_or_else(|| {
        let stderr = output.stderr.trim();
        if stderr.is_empty() {
            format!("provider exited with status {:?}", output.exit_code)
        } else {
            stderr.chars().take(500).collect()
        }
    });
    Classified {
        response: Err(ProviderFailure {
            class,
            message: detail,
            usage: summary.usage,
            status_codes,
            retry_after_seconds: retry_after,
            exit_code: output.exit_code,
        }),
    }
}

/// The timeout is enforced by [`run_provider_command`]; this only produces a readable message.
fn output_timeout_note(_output: &CommandOutput) -> &'static str {
    "the configured timeout"
}

fn parse_events(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if !trimmed.starts_with('{') {
                return None;
            }
            let value: Value = serde_json::from_str(trimmed).ok()?;
            value.get("type").and_then(Value::as_str)?;
            Some(value)
        })
        .collect()
}

fn absorb_event(event: &Value, summary: &mut EventSummary) {
    let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "step_finish" => {
            summary.usage.llm_requests = summary.usage.llm_requests.saturating_add(1);
            let tokens = event
                .get("part")
                .and_then(|part| part.get("tokens"))
                .and_then(Value::as_object);
            if let Some(tokens) = tokens {
                let cache_read = tokens
                    .get("cache")
                    .and_then(|cache| cache.get("read"))
                    .and_then(Value::as_u64);
                summary.usage.tokens_in = add_token(
                    summary.usage.tokens_in,
                    tokens.get("input").and_then(Value::as_u64),
                );
                summary.usage.tokens_out = add_token(
                    summary.usage.tokens_out,
                    tokens.get("output").and_then(Value::as_u64),
                );
                summary.usage.tokens_reasoning = add_token(
                    summary.usage.tokens_reasoning,
                    tokens.get("reasoning").and_then(Value::as_u64),
                );
                summary.usage.cache_read = add_token(summary.usage.cache_read, cache_read);
            }
        }
        "error" | "retry" => {
            let error = event.get("error").unwrap_or(event);
            let status = event_status(error);
            let retry = event_retry_after(error);
            if let Some(status) = status {
                summary.status_codes.insert(status);
                if status == 429 {
                    summary.saw_429_event = true;
                } else if status >= 500 && kind == "error" {
                    summary.saw_5xx_error_event = true;
                }
            }
            if summary.retry_after.is_none() {
                summary.retry_after = retry;
            }
            if kind == "error" {
                summary.structured_error_text.push(error.to_string());
            }
        }
        _ => {}
    }
}

fn add_token(total: Option<u64>, value: Option<u64>) -> Option<u64> {
    let value = value?;
    Some(total.map_or(value, |current| current.saturating_add(value)))
}

fn event_status(error: &Value) -> Option<u16> {
    let data = error.get("data");
    for source in [data, Some(error)].into_iter().flatten() {
        for key in ["statusCode", "status_code", "status"] {
            if let Some(code) = source.get(key).and_then(Value::as_u64)
                && (100..=599).contains(&code)
            {
                return u16::try_from(code).ok();
            }
        }
    }
    None
}

fn event_retry_after(error: &Value) -> Option<u64> {
    let data = error.get("data");
    for source in [data, Some(error)].into_iter().flatten() {
        for key in ["responseHeaders", "headers"] {
            if let Some(headers) = source.get(key).and_then(Value::as_object) {
                for (name, value) in headers {
                    if name.eq_ignore_ascii_case("retry-after") {
                        return value
                            .as_str()
                            .and_then(|text| text.trim().parse::<u64>().ok())
                            .or_else(|| value.as_u64());
                    }
                }
            }
        }
    }
    None
}

fn extract_text(events: &[Value]) -> String {
    let mut out = String::new();
    for event in events {
        if event.get("type").and_then(Value::as_str) == Some("text")
            && let Some(text) = event
                .get("part")
                .and_then(|part| part.get("text"))
                .and_then(Value::as_str)
        {
            out.push_str(text);
        }
    }
    out
}

/// Text a failure pattern may inspect: non-JSON lines plus error/retry events, never the model's
/// own `text` or `tool_use` events.
fn scannable_text(stdout: &str, stderr: &str) -> String {
    let mut kept = Vec::new();
    for output in [stdout, stderr] {
        for line in output.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('{') {
                if let Ok(value) = serde_json::from_str::<Value>(trimmed)
                    && matches!(value.get("type").and_then(Value::as_str), Some("error" | "retry"))
                {
                    kept.push(value.get("error").unwrap_or(&value).to_string());
                }
            } else if !trimmed.is_empty() {
                kept.push(trimmed.to_owned());
            }
        }
    }
    kept.join("\n")
}

fn classify_scannable(text: &str) -> FailureClass {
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
    ) || contains_http_status(&lower, 429)
    {
        return FailureClass::RateLimited;
    }
    if looks_like_model_unavailable(&lower) {
        return FailureClass::ModelUnavailable;
    }
    if contains_any(
        &lower,
        &[
            "connection refused",
            "econnrefused",
            "econnreset",
            "enotfound",
            "getaddrinfo",
            "name resolution",
            "could not resolve host",
            "etimedout",
            "socket hang up",
            "network is unreachable",
            "service unavailable",
            "bad gateway",
            "gateway timeout",
            "overloaded",
        ],
    ) || contains_http_5xx(&lower)
    {
        return FailureClass::ProviderUnavailable;
    }
    classify_text(text)
}

fn looks_like_model_unavailable(lower: &str) -> bool {
    if contains_any(
        lower,
        &[
            "model not found",
            "model_not_found",
            "unknown model",
            "no such model",
            "providermodelnotfound",
        ],
    ) {
        return true;
    }
    let Some(position) = lower.find("model") else {
        return false;
    };
    let tail = &lower[position..lower.len().min(position + 100)];
    contains_any(
        tail,
        &[
            "not found",
            "not available",
            "not supported",
            "unavailable",
            "deprecated",
            "removed",
            "discontinued",
        ],
    )
}

fn contains_http_status(lower: &str, status: u16) -> bool {
    let marker = format!("{status}");
    let markers = ["http", "status", "code", "error"];
    lower.match_indices(&marker).any(|(position, _)| {
        let before = &lower[..position];
        let tail = &lower[position + marker.len()..];
        let boundary_ok = !before.ends_with(|c: char| c.is_ascii_digit())
            && (tail.is_empty() || !tail.starts_with(|c: char| c.is_ascii_digit()));
        let near_marker = markers
            .iter()
            .any(|prefix| before.rfind(prefix).is_some_and(|at| position - at <= 20));
        boundary_ok && near_marker
    })
}

fn contains_http_5xx(lower: &str) -> bool {
    (500..=599).any(|status| contains_http_status(lower, status))
}

/// Parse `"retry after 30"`, `"retry-after: 30"`, or `"try again in 2 minutes"` style hints.
fn parse_retry_after(stdout: &str, stderr: &str) -> Option<u64> {
    let text = scannable_text(stdout, stderr);
    let lower = text.to_ascii_lowercase();
    for needle in ["retry-after", "retry_after", "retry after", "try again in"] {
        if let Some(position) = lower.find(needle) {
            let tail = &lower[position + needle.len()..];
            if let Some(seconds) = first_duration(tail) {
                return Some(seconds);
            }
        }
    }
    None
}

fn first_duration(tail: &str) -> Option<u64> {
    let trimmed = tail.trim_start_matches(|c: char| c == ':' || c == '=' || c.is_whitespace());
    let digits: String = trimmed.chars().take_while(char::is_ascii_digit).collect();
    let amount = digits.parse::<u64>().ok()?;
    let rest = trimmed[digits.len()..].trim_start();
    let unit: String = rest
        .chars()
        .take_while(char::is_ascii_alphabetic)
        .take(10)
        .collect::<String>()
        .to_ascii_lowercase();
    let seconds = if unit.starts_with("ms") {
        amount.div_ceil(1_000).max(1)
    } else if unit.starts_with('m') {
        amount.saturating_mul(60)
    } else {
        amount
    };
    Some(seconds)
}

#[cfg(test)]
mod tests {
    use super::{classify_scannable, parse_events, parse_retry_after, scannable_text};
    use crate::core::telemetry::FailureClass;

    #[test]
    fn parses_token_usage_and_errors_from_opencode_events() {
        let output = concat!(
            "{\"type\":\"step_finish\",\"part\":{\"tokens\":{\"input\":10,\"output\":4,\"reasoning\":2,\"cache\":{\"read\":7}}}}\n",
            "{\"type\":\"text\",\"part\":{\"text\":\"rate limit mention in model text\"}}\n",
            "{\"type\":\"error\",\"error\":{\"data\":{\"statusCode\":429,\"responseHeaders\":{\"Retry-After\":\"45\"}},\"message\":\"limited\"}}\n",
        );
        let parsed = super::classify_output(&super::CommandOutput {
            exit_code: Some(1),
            stdout: output.to_owned(),
            stderr: String::new(),
            timed_out: false,
            success: false,
        })
        .into_result();
        let failure = parsed.expect_err("429 should fail");
        assert_eq!(failure.class, FailureClass::RateLimited);
        assert_eq!(failure.retry_after_seconds, Some(45));
        assert_eq!(failure.status_codes, vec![429]);
        assert_eq!(failure.usage.llm_requests, 1);
        assert_eq!(failure.usage.tokens_in, Some(10));
        assert_eq!(failure.usage.tokens_out, Some(4));
        assert_eq!(failure.usage.tokens_reasoning, Some(2));
        assert_eq!(failure.usage.cache_read, Some(7));
    }

    #[test]
    fn successful_output_returns_usage_without_classifying() {
        let output = "{\"type\":\"step_finish\",\"part\":{\"tokens\":{\"input\":5,\"output\":2}}}\n";
        let result = super::classify_output(&super::CommandOutput {
            exit_code: Some(0),
            stdout: output.to_owned(),
            stderr: String::new(),
            timed_out: false,
            success: true,
        })
        .into_result();
        let response = result.expect("success");
        assert_eq!(response.usage.llm_requests, 1);
        assert_eq!(response.usage.tokens_in, Some(5));
        assert_eq!(parse_events(output).len(), 1);
    }

    #[test]
    fn model_text_does_not_trigger_failure_classification() {
        let stdout = "{\"type\":\"text\",\"part\":{\"text\":\"rate limit too many requests 429\"}}\n";
        let scannable = scannable_text(stdout, "");
        assert_eq!(scannable, "");
        assert_eq!(classify_scannable(&scannable), FailureClass::Other);
    }

    #[test]
    fn classifies_text_patterns_and_retry_after() {
        assert_eq!(
            classify_scannable("HTTP error 503 Service Unavailable"),
            FailureClass::ProviderUnavailable
        );
        assert_eq!(
            classify_scannable("model gpt-x is not available"),
            FailureClass::ModelUnavailable
        );
        assert_eq!(classify_scannable("quota exceeded"), FailureClass::RateLimited);
        assert_eq!(classify_scannable("something odd"), FailureClass::Other);
        assert_eq!(
            parse_retry_after("", "too many requests; retry-after: 90"),
            Some(90)
        );
        assert_eq!(parse_retry_after("please try again in 2 minutes", ""), Some(120));
        assert_eq!(parse_retry_after("", "no hint"), None);
    }

    #[test]
    fn timed_out_output_is_timeout_class() {
        let result = super::classify_output(&super::CommandOutput {
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            timed_out: true,
            success: false,
        })
        .into_result();
        assert_eq!(result.expect_err("timeout").class, FailureClass::Timeout);
    }
}
