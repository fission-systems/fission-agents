//! Deterministic verification layer: commands run by the engine, never by the model.

use std::path::Path;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::core::policy::VerificationProfile;
use crate::core::prompts::{MAX_DIAGNOSTICS_CHARS, truncate_chars};
use crate::core::telemetry::CheckSummary;
use crate::core::time::Clock;
use crate::providers::command::run_command;

pub const MAX_CHECK_OUTPUT_CHARS: usize = 6_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub name: String,
    pub command: String,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_seconds: u64,
    pub output_excerpt: String,
}

impl CheckResult {
    #[must_use]
    pub fn summary(&self) -> CheckSummary {
        CheckSummary {
            name: self.name.clone(),
            passed: self.passed,
            exit_code: self.exit_code,
            timed_out: self.timed_out,
            duration_seconds: self.duration_seconds,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationReport {
    pub checks: Vec<CheckResult>,
    /// True when every required check passed (also true for an empty profile).
    pub passed: bool,
    /// Human-readable diagnostics for a repair prompt.
    pub diagnostics: String,
}

/// Run the profile's checks in order. Every command runs in `cwd` with a bounded timeout; when a
/// deadline is supplied, timeouts are shortened so a check never runs past the task's wall clock.
pub fn run_verification(
    profile: &VerificationProfile,
    cwd: &Path,
    deadline: Option<u64>,
    clock: &dyn Clock,
) -> VerificationReport {
    let mut checks = Vec::new();
    let mut failures = Vec::new();
    for check in &profile.checks {
        let timeout = match deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_sub(clock.now());
                if remaining == 0 {
                    let result = CheckResult {
                        name: check.name.clone(),
                        command: format_command(&check.program, &check.args),
                        passed: false,
                        exit_code: None,
                        timed_out: true,
                        duration_seconds: 0,
                        output_excerpt: "wall-clock budget exhausted before the check started".to_owned(),
                    };
                    let required_failed = check.required;
                    if required_failed {
                        failures.push(format_check_failure(&result));
                    }
                    checks.push(result);
                    if profile.fail_fast && required_failed {
                        break;
                    }
                    continue;
                }
                check.timeout_seconds.min(remaining).max(1)
            }
            None => check.timeout_seconds.max(1),
        };
        let started = Instant::now();
        let result = match run_command(&check.program, &check.args, &check.env, cwd, None, timeout) {
            Ok(output) => CheckResult {
                name: check.name.clone(),
                command: format_command(&check.program, &check.args),
                passed: output.success && !output.timed_out,
                exit_code: output.exit_code,
                timed_out: output.timed_out,
                duration_seconds: started.elapsed().as_secs(),
                output_excerpt: truncate_chars(
                    &combine_output(&output.stdout, &output.stderr),
                    MAX_CHECK_OUTPUT_CHARS,
                ),
            },
            Err(error) => CheckResult {
                name: check.name.clone(),
                command: format_command(&check.program, &check.args),
                passed: false,
                exit_code: None,
                timed_out: false,
                duration_seconds: started.elapsed().as_secs(),
                output_excerpt: format!("failed to start check: {error}"),
            },
        };
        let required_failed = !result.passed && check.required;
        if required_failed {
            failures.push(format_check_failure(&result));
        }
        checks.push(result);
        if profile.fail_fast && required_failed {
            break;
        }
    }
    let passed = failures.is_empty();
    let diagnostics = truncate_chars(&failures.join("\n\n"), MAX_DIAGNOSTICS_CHARS);
    VerificationReport {
        checks,
        passed,
        diagnostics,
    }
}

fn format_command(program: &str, args: &[String]) -> String {
    if args.is_empty() {
        program.to_owned()
    } else {
        format!("{program} {}", args.join(" "))
    }
}

fn combine_output(stdout: &str, stderr: &str) -> String {
    match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (true, true) => String::new(),
        (true, false) => stderr.trim().to_owned(),
        (false, true) => stdout.trim().to_owned(),
        (false, false) => format!("{}\n{}", stdout.trim(), stderr.trim()),
    }
}

fn format_check_failure(result: &CheckResult) -> String {
    let status = if result.timed_out {
        "timed out".to_owned()
    } else if let Some(code) = result.exit_code {
        format!("exit code {code}")
    } else {
        "did not start".to_owned()
    };
    format!(
        "### check `{}` failed ({status})\ncommand: `{}`\n{}",
        result.name,
        result.command,
        result.output_excerpt.trim()
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::run_verification;
    use crate::core::policy::{CheckConfig, VerificationProfile};
    use crate::core::time::Clock;

    struct FixedClock(u64);
    impl Clock for FixedClock {
        fn now(&self) -> u64 {
            self.0
        }
    }

    fn check(name: &str, script: &str, required: bool) -> CheckConfig {
        CheckConfig {
            name: name.to_owned(),
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), script.to_owned()],
            env: BTreeMap::new(),
            timeout_seconds: 5,
            required,
        }
    }

    #[test]
    fn passes_when_all_required_checks_pass() {
        let profile = VerificationProfile {
            fail_fast: true,
            checks: vec![check("ok", "echo fine", true)],
        };
        let report = run_verification(&profile, std::path::Path::new("."), None, &FixedClock(0));
        assert!(report.passed);
        assert_eq!(report.checks.len(), 1);
        assert!(report.checks[0].passed);
        assert_eq!(report.diagnostics, "");
    }

    #[test]
    fn fail_fast_stops_after_first_required_failure() {
        let profile = VerificationProfile {
            fail_fast: true,
            checks: vec![
                check("first", "echo broken >&2; exit 2", true),
                check("second", "echo should-not-run", true),
            ],
        };
        let report = run_verification(&profile, std::path::Path::new("."), None, &FixedClock(0));
        assert!(!report.passed);
        assert_eq!(report.checks.len(), 1);
        assert_eq!(report.checks[0].exit_code, Some(2));
        assert!(report.diagnostics.contains("broken"));
        assert!(report.diagnostics.contains("exit code 2"));
    }

    #[test]
    fn optional_check_failure_is_reported_but_does_not_fail_profile() {
        let profile = VerificationProfile {
            fail_fast: false,
            checks: vec![
                check("optional", "exit 1", false),
                check("required", "true", true),
            ],
        };
        let report = run_verification(&profile, std::path::Path::new("."), None, &FixedClock(0));
        assert!(report.passed);
        assert_eq!(report.checks.len(), 2);
        assert!(!report.checks[0].passed);
        assert!(report.checks[1].passed);
        assert_eq!(report.diagnostics, "");
    }

    #[test]
    fn expired_deadline_skips_checks() {
        let profile = VerificationProfile {
            fail_fast: true,
            checks: vec![check("never", "true", true)],
        };
        let clock = FixedClock(100);
        let report = run_verification(&profile, std::path::Path::new("."), Some(100), &clock);
        assert!(!report.passed);
        assert!(report.checks[0].timed_out);
        assert!(report.diagnostics.contains("budget exhausted"));
    }

    #[test]
    fn missing_program_is_a_failed_check() {
        let profile = VerificationProfile {
            fail_fast: true,
            checks: vec![CheckConfig {
                name: "missing".to_owned(),
                program: "/definitely/not/a/real/binary".to_owned(),
                args: Vec::new(),
                env: BTreeMap::new(),
                timeout_seconds: 5,
                required: true,
            }],
        };
        let report = run_verification(&profile, std::path::Path::new("."), None, &FixedClock(0));
        assert!(!report.passed);
        assert!(report.checks[0].output_excerpt.contains("failed to start"));
    }
}
