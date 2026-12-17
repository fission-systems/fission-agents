//! Bounded external command execution with prompt substitution and timeout handling.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::core::policy::ProviderConfig;
use crate::error::Result;

#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub success: bool,
}

/// Run `provider.command` with placeholders substituted.
///
/// Supported placeholders in args and env values: `{model}`, `{prompt}`, `{cwd}`. When
/// `prompt_via_stdin` is false and no argument contains `{prompt}`, the prompt is appended as the
/// final argument. Prompt text is passed as one argv element or on stdin, never through a shell.
pub fn run_provider_command(
    provider: &ProviderConfig,
    model: &str,
    prompt: &str,
    cwd: &Path,
    timeout_seconds: u64,
) -> Result<CommandOutput> {
    let cwd_text = cwd.to_string_lossy();
    let substitute = |input: &str| {
        input
            .replace("{model}", model)
            .replace("{prompt}", prompt)
            .replace("{cwd}", &cwd_text)
    };
    let mut args: Vec<String> = provider.args.iter().map(|arg| substitute(arg)).collect();
    let prompt_in_args = provider.args.iter().any(|arg| arg.contains("{prompt}"));
    if !provider.prompt_via_stdin && !prompt_in_args {
        args.push(prompt.to_owned());
    }
    let stdin_data = provider.prompt_via_stdin.then_some(prompt);
    let env: BTreeMap<String, String> = provider
        .env
        .iter()
        .map(|(key, value)| (key.clone(), substitute(value)))
        .collect();
    run_command(&provider.command, &args, &env, cwd, stdin_data, timeout_seconds)
}

pub fn run_command(
    program: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: &Path,
    stdin_data: Option<&str>,
    timeout_seconds: u64,
) -> Result<CommandOutput> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .envs(env)
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|source| crate::error::AgentError::Io {
        path: cwd.join(program),
        source,
    })?;

    let stdin_writer = stdin_data.map(|data| {
        let mut stdin = child.stdin.take();
        let text = data.to_owned();
        std::thread::spawn(move || {
            if let Some(stdin) = stdin.as_mut() {
                let _ = stdin.write_all(text.as_bytes());
                let _ = stdin.flush();
            }
        })
    });
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || read_all(stdout_pipe));
    let stderr_reader = std::thread::spawn(move || read_all(stderr_pipe));

    let started = Instant::now();
    let deadline = Duration::from_secs(timeout_seconds.max(1));
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if started.elapsed() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => break None,
        }
    };
    if let Some(handle) = stdin_writer {
        let _ = handle.join();
    }
    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    let exit_code = status.as_ref().and_then(std::process::ExitStatus::code);
    let success = status.as_ref().is_some_and(std::process::ExitStatus::success) && !timed_out;
    Ok(CommandOutput {
        exit_code,
        stdout,
        stderr,
        timed_out,
        success,
    })
}

fn read_all(mut pipe: Option<impl Read>) -> String {
    let Some(pipe) = pipe.as_mut() else {
        return String::new();
    };
    let mut bytes = Vec::new();
    if pipe.read_to_end(&mut bytes).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::run_command;
    use std::collections::BTreeMap;
    use std::path::Path;

    #[test]
    fn captures_stdout_stderr_and_exit_code() {
        let output = run_command(
            "sh",
            &["-c".to_owned(), "printf out; printf err >&2; exit 3".to_owned()],
            &BTreeMap::new(),
            Path::new("."),
            None,
            5,
        )
        .expect("run");
        assert_eq!(output.stdout, "out");
        assert_eq!(output.stderr, "err");
        assert_eq!(output.exit_code, Some(3));
        assert!(!output.success);
        assert!(!output.timed_out);
    }

    #[test]
    fn passes_stdin_and_enforces_timeout() {
        let output = run_command(
            "sh",
            &["-c".to_owned(), "cat; sleep 5".to_owned()],
            &BTreeMap::new(),
            Path::new("."),
            Some("hello"),
            1,
        )
        .expect("run");
        // `cat` gets EOF after the writer drops stdin; the sleep is killed at the timeout.
        assert_eq!(output.stdout, "hello");
        assert!(output.timed_out);
        assert!(!output.success);
    }
}
