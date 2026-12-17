//! GitHub-facing helpers and a least-privilege `gh` CLI adapter.
//!
//! Read and write access are separate types: [`GhCli<ReadOnly>`] only implements [`GitHubReader`],
//! while [`GhCli<ReadWrite>`] adds [`GitHubWriter`]. The intended workflow keeps model execution in
//! a read-only job and runs comment/draft-PR creation in a separate write job with its own token.
//! Command helpers are pure and tested, and model-generated text is mention-defused before posting.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::marker::PhantomData;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::core::telemetry::TaskMetrics;
use crate::error::{AgentError, Result};
use crate::providers::command::run_command;

/// Timeout for one `gh` subprocess.
pub const GH_TIMEOUT_SECONDS: u64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitHubTarget {
    PullRequest(u64),
    Issue(u64),
}

impl GitHubTarget {
    /// Parse a task subject such as `pr:1234`, `pull/1234`, `issue:77` or `issue#77`.
    #[must_use]
    pub fn parse(subject: &str) -> Option<Self> {
        let trimmed = subject.trim();
        let lower = trimmed.to_ascii_lowercase();
        for prefix in ["pr:", "pr/", "pr#", "pull:", "pull/", "pull#"] {
            if let Some(rest) = lower.strip_prefix(prefix) {
                return rest.parse::<u64>().ok().filter(|n| *n > 0).map(Self::PullRequest);
            }
        }
        for suffix in ["issue:", "issue/", "issue#"] {
            if let Some(rest) = lower.strip_prefix(suffix) {
                return rest.parse::<u64>().ok().filter(|n| *n > 0).map(Self::Issue);
            }
        }
        None
    }

    /// Arguments for `gh` (without the program name) that post `body` to this target.
    #[must_use]
    pub fn comment_args(self, body: &str) -> Vec<String> {
        let (kind, number) = match self {
            Self::PullRequest(number) => ("pr", number),
            Self::Issue(number) => ("issue", number),
        };
        vec![
            kind.to_owned(),
            "comment".to_owned(),
            number.to_string(),
            "--body".to_owned(),
            body.to_owned(),
        ]
    }
}

/// Break `@-mentions` in model-generated text so posting it cannot ping users or teams.
#[must_use]
pub fn defuse_mentions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut previous: Option<char> = None;
    while let Some(c) = chars.next() {
        out.push(c);
        let mention_start = previous.is_none_or(|prev| !prev.is_ascii_alphanumeric());
        if c == '@'
            && mention_start
            && chars
                .peek()
                .is_some_and(|next| next.is_ascii_alphanumeric() || *next == '_' || *next == '-')
        {
            out.push('\u{200b}');
        }
        previous = Some(c);
    }
    out
}

/// Render a compact Markdown summary of safe telemetry fields for a job summary or PR comment.
#[must_use]
pub fn render_report_markdown(metrics: &TaskMetrics) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "### Fission agent task `{}` — `{}`\n",
        metrics.task_id,
        metrics.outcome.as_str()
    );
    let _ = writeln!(
        out,
        "- Kind: `{}`\n- Final model: `{}`\n- Duration: {}s\n",
        metrics.kind,
        metrics.model.as_deref().unwrap_or("none"),
        metrics.duration_seconds
    );
    if !metrics.attempts.is_empty() {
        out.push_str("| # | model | stage | seconds | class | LLM requests |\n|---|---|---|---|---|---|\n");
        for attempt in &metrics.attempts {
            let _ = writeln!(
                out,
                "| {} | `{}` | {} | {} | {} | {} |",
                attempt.n,
                attempt.model,
                attempt.stage.as_str(),
                attempt.seconds,
                attempt.class.as_str(),
                attempt.usage.llm_requests
            );
        }
        out.push('\n');
    }
    if !metrics.checks.is_empty() {
        out.push_str("| check | passed | exit | timed out | seconds |\n|---|---|---|---|---|\n");
        for check in &metrics.checks {
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {} | {} |",
                check.name,
                check.passed,
                check
                    .exit_code
                    .map_or_else(|| "-".to_owned(), |code| code.to_string()),
                check.timed_out,
                check.duration_seconds
            );
        }
    }
    defuse_mentions(out.trim_end())
}

fn gh_error(message: impl Into<String>) -> AgentError {
    AgentError::GitHub(message.into())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub state: String,
    #[serde(default)]
    pub is_draft: bool,
    #[serde(default)]
    pub head_ref_name: String,
    #[serde(default)]
    pub head_sha: String,
    #[serde(default)]
    pub base_ref_name: String,
    #[serde(default)]
    pub base_sha: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mergeable: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    #[serde(default)]
    pub body: String,
    pub state: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftPullRequest {
    pub title: String,
    pub body: String,
    pub head: String,
    pub base: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedPullRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<u64>,
    pub url: String,
}

/// Read operations available with either read-only or read-write access.
pub trait GitHubReader {
    fn get_pull_request(&self, repo: &str, number: u64) -> Result<PullRequest>;
    fn get_issue(&self, repo: &str, number: u64) -> Result<Issue>;
}

/// Mutating operations implemented only by a [`ReadWrite`] client.
pub trait GitHubWriter {
    fn post_comment(&self, repo: &str, target: GitHubTarget, body: &str) -> Result<String>;
    fn create_draft_pull_request(&self, repo: &str, request: &DraftPullRequest)
    -> Result<CreatedPullRequest>;
}

/// Access marker for a client that may only read.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadOnly;

/// Access marker for a client allowed to post comments and open draft pull requests.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadWrite;

/// `gh` CLI adapter parameterized by access marker.
///
/// A read-only client cannot call write methods at runtime or compile time:
///
/// ```compile_fail
/// use fission_agents::integrations::github::{GhCli, GitHubTarget, GitHubWriter};
/// let gh = GhCli::read_only();
/// let _ = gh.post_comment("fission-systems/Fission", GitHubTarget::Issue(1), "hi");
/// ```
#[derive(Debug, Clone)]
pub struct GhCli<Access> {
    program: String,
    _access: PhantomData<Access>,
}

impl GhCli<ReadOnly> {
    #[must_use]
    pub fn read_only() -> Self {
        Self {
            program: "gh".to_owned(),
            _access: PhantomData,
        }
    }

    #[must_use]
    pub fn with_program_read_only(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            _access: PhantomData,
        }
    }
}

impl GhCli<ReadWrite> {
    #[must_use]
    pub fn read_write() -> Self {
        Self {
            program: "gh".to_owned(),
            _access: PhantomData,
        }
    }

    #[must_use]
    pub fn with_program(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            _access: PhantomData,
        }
    }
}

impl<Access> GhCli<Access> {
    fn run_gh(&self, args: &[String]) -> Result<String> {
        let output = run_command(
            &self.program,
            args,
            &BTreeMap::new(),
            Path::new("."),
            None,
            GH_TIMEOUT_SECONDS,
        )
        .map_err(|error| gh_error(format!("failed to start `{}`: {error}", self.program)))?;
        if !output.success {
            let detail = if output.stderr.trim().is_empty() {
                output.stdout.trim()
            } else {
                output.stderr.trim()
            };
            let detail: String = detail.chars().take(500).collect();
            let code = output
                .exit_code
                .map_or_else(|| "timeout".to_owned(), |code| code.to_string());
            let command = args
                .iter()
                .take(2)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            return Err(gh_error(format!(
                "`{} {command}` failed (exit code {code}): {detail}",
                self.program,
            )));
        }
        Ok(output.stdout)
    }
}

impl<Access> GitHubReader for GhCli<Access> {
    fn get_pull_request(&self, repo: &str, number: u64) -> Result<PullRequest> {
        let args = vec![
            "pr".to_owned(),
            "view".to_owned(),
            number.to_string(),
            "--repo".to_owned(),
            repo.to_owned(),
            "--json".to_owned(),
            "number,title,body,state,isDraft,headRefName,headRefOid,baseRefName,baseRefOid,author,labels,mergeable"
                .to_owned(),
        ];
        let stdout = self.run_gh(&args)?;
        let raw: RawPullRequest = serde_json::from_str(&stdout)
            .map_err(|error| gh_error(format!("invalid `gh pr view` JSON: {error}")))?;
        Ok(raw.into())
    }

    fn get_issue(&self, repo: &str, number: u64) -> Result<Issue> {
        let args = vec![
            "issue".to_owned(),
            "view".to_owned(),
            number.to_string(),
            "--repo".to_owned(),
            repo.to_owned(),
            "--json".to_owned(),
            "number,title,body,state,author,labels".to_owned(),
        ];
        let stdout = self.run_gh(&args)?;
        let raw: RawIssue = serde_json::from_str(&stdout)
            .map_err(|error| gh_error(format!("invalid `gh issue view` JSON: {error}")))?;
        Ok(raw.into())
    }
}

impl GitHubWriter for GhCli<ReadWrite> {
    fn post_comment(&self, repo: &str, target: GitHubTarget, body: &str) -> Result<String> {
        let safe_body = defuse_mentions(body);
        let mut args = target.comment_args(&safe_body);
        args.push("--repo".to_owned());
        args.push(repo.to_owned());
        let stdout = self.run_gh(&args)?;
        Ok(stdout.trim().to_owned())
    }

    fn create_draft_pull_request(
        &self,
        repo: &str,
        request: &DraftPullRequest,
    ) -> Result<CreatedPullRequest> {
        let safe_title = defuse_mentions(&request.title);
        let safe_body = defuse_mentions(&request.body);
        let args = vec![
            "pr".to_owned(),
            "create".to_owned(),
            "--repo".to_owned(),
            repo.to_owned(),
            "--draft".to_owned(),
            "--title".to_owned(),
            safe_title,
            "--body".to_owned(),
            safe_body,
            "--head".to_owned(),
            request.head.clone(),
            "--base".to_owned(),
            request.base.clone(),
        ];
        let stdout = self.run_gh(&args)?;
        let url = stdout.trim().to_owned();
        Ok(CreatedPullRequest {
            number: parse_pr_number(&url),
            url,
        })
    }
}

fn parse_pr_number(url: &str) -> Option<u64> {
    url.trim_end_matches('/')
        .rsplit('/')
        .next()
        .and_then(|part| part.parse::<u64>().ok())
}

#[derive(Deserialize)]
struct RawAuthor {
    #[serde(default)]
    login: String,
}

#[derive(Deserialize)]
struct RawLabel {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct RawPullRequest {
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    state: String,
    #[serde(rename = "isDraft", default)]
    is_draft: bool,
    #[serde(rename = "headRefName", default)]
    head_ref_name: String,
    #[serde(rename = "headRefOid", default)]
    head_sha: String,
    #[serde(rename = "baseRefName", default)]
    base_ref_name: String,
    #[serde(rename = "baseRefOid", default)]
    base_sha: String,
    #[serde(default)]
    author: Option<RawAuthor>,
    #[serde(default)]
    labels: Vec<RawLabel>,
    #[serde(default)]
    mergeable: Option<String>,
}

impl From<RawPullRequest> for PullRequest {
    fn from(raw: RawPullRequest) -> Self {
        Self {
            number: raw.number,
            title: raw.title,
            body: raw.body.unwrap_or_default(),
            state: raw.state,
            is_draft: raw.is_draft,
            head_ref_name: raw.head_ref_name,
            head_sha: raw.head_sha,
            base_ref_name: raw.base_ref_name,
            base_sha: raw.base_sha,
            author: raw.author.map_or_else(String::new, |author| author.login),
            labels: raw.labels.into_iter().map(|label| label.name).collect(),
            mergeable: raw.mergeable,
        }
    }
}

#[derive(Deserialize)]
struct RawIssue {
    number: u64,
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    state: String,
    #[serde(default)]
    author: Option<RawAuthor>,
    #[serde(default)]
    labels: Vec<RawLabel>,
}

impl From<RawIssue> for Issue {
    fn from(raw: RawIssue) -> Self {
        Self {
            number: raw.number,
            title: raw.title,
            body: raw.body.unwrap_or_default(),
            state: raw.state,
            author: raw.author.map_or_else(String::new, |author| author.login),
            labels: raw.labels.into_iter().map(|label| label.name).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{DraftPullRequest, GhCli, GitHubReader, GitHubTarget, GitHubWriter, defuse_mentions};
    use crate::core::task::TaskKind;
    use crate::core::telemetry::{Outcome, TaskMetrics};

    #[test]
    fn parses_subjects() {
        assert_eq!(
            GitHubTarget::parse("pr:123"),
            Some(GitHubTarget::PullRequest(123))
        );
        assert_eq!(GitHubTarget::parse("pull/9"), Some(GitHubTarget::PullRequest(9)));
        assert_eq!(GitHubTarget::parse("issue:77"), Some(GitHubTarget::Issue(77)));
        assert_eq!(GitHubTarget::parse("pr:0"), None);
        assert_eq!(GitHubTarget::parse("commit:abc"), None);
    }

    #[test]
    fn builds_comment_args() {
        assert_eq!(
            GitHubTarget::PullRequest(5).comment_args("hi"),
            vec!["pr", "comment", "5", "--body", "hi"]
        );
        assert_eq!(
            GitHubTarget::Issue(6).comment_args("hi"),
            vec!["issue", "comment", "6", "--body", "hi"]
        );
    }

    #[test]
    fn defuses_mentions_but_not_email_punctuation() {
        assert_eq!(
            defuse_mentions("ping @sjkim1127 now"),
            "ping @\u{200b}sjkim1127 now"
        );
        assert_eq!(defuse_mentions("a@b"), "a@b");
        assert_eq!(defuse_mentions("email @."), "email @.");
    }

    #[test]
    fn renders_safe_report_markdown() {
        let metrics = TaskMetrics {
            task_id: "ci-1".to_owned(),
            kind: TaskKind::CiRepair,
            outcome: Outcome::Completed,
            model: Some("deepseek-v4.1-flash-free".to_owned()),
            started_at: 0,
            finished_at: 10,
            duration_seconds: 10,
            attempts: Vec::new(),
            checks: Vec::new(),
        };
        let markdown = super::render_report_markdown(&metrics);
        assert!(markdown.contains("`ci-1`"));
        assert!(markdown.contains("COMPLETED"));
        assert!(markdown.contains("`ci_repair`"));
    }

    #[cfg(unix)]
    fn fake_gh(dir: &Path, script_body: &str) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        let script = dir.join("gh");
        let log = dir.join("gh.log");
        std::fs::write(&script, script_body.replace("{LOG}", &log.to_string_lossy())).expect("write fake gh");
        let mut permissions = std::fs::metadata(&script).expect("metadata").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).expect("chmod");
        (script, log)
    }

    #[cfg(unix)]
    fn pr_json() -> &'static str {
        r#"{"number":42,"title":"Repair engine","body":"Fixes #7","state":"OPEN","isDraft":false,"headRefName":"fix/pr","headRefOid":"abc123","baseRefName":"main","author":{"login":"sjkim1127"},"labels":[{"name":"agent:free"},{"name":"area:ci"}],"mergeable":"MERGEABLE"}"#
    }

    #[cfg(unix)]
    #[test]
    fn read_only_client_reads_pull_request_and_issue() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (script, log) = fake_gh(
            dir.path(),
            &format!(
                r#"#!/bin/sh
for arg in "$@"; do printf '<%s>' "$arg"; done >> '{log}'
printf '\n' >> '{log}'
case "$1 $2" in
  "pr view") printf '%s' '{pr}' ;;
  "issue view") printf '%s' '{{"number":77,"title":"Triage","body":null,"state":"OPEN","author":{{"login":"someone"}},"labels":[{{"name":"bug"}}]}}' ;;
  *) echo "unexpected args: $*" >&2; exit 64 ;;
esac
"#,
                log = "{LOG}",
                pr = pr_json()
            ),
        );
        let gh = GhCli::with_program_read_only(script.to_string_lossy());
        let pr = gh.get_pull_request("fission-systems/Fission", 42).expect("pr");
        assert_eq!(pr.number, 42);
        assert_eq!(pr.title, "Repair engine");
        assert_eq!(pr.body, "Fixes #7");
        assert_eq!(pr.author, "sjkim1127");
        assert_eq!(pr.head_ref_name, "fix/pr");
        assert_eq!(pr.head_sha, "abc123");
        assert_eq!(pr.base_ref_name, "main");
        assert_eq!(pr.labels, vec!["agent:free", "area:ci"]);
        assert_eq!(pr.mergeable.as_deref(), Some("MERGEABLE"));

        let issue = gh.get_issue("fission-systems/Fission", 77).expect("issue");
        assert_eq!(issue.title, "Triage");
        assert_eq!(issue.body, "");
        assert_eq!(issue.author, "someone");
        assert_eq!(issue.labels, vec!["bug"]);

        let logged = std::fs::read_to_string(log).expect("log");
        assert!(logged.contains("<pr><view><42><--repo><fission-systems/Fission>"));
        assert!(logged.contains("<issue><view><77><--repo><fission-systems/Fission>"));
    }

    #[cfg(unix)]
    #[test]
    fn write_client_defuses_mentions_and_creates_draft_pr() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (script, log) = fake_gh(
            dir.path(),
            r#"#!/bin/sh
for arg in "$@"; do printf '<%s>' "$arg"; done >> '{LOG}'
printf '\n' >> '{LOG}'
case "$1 $2" in
  "pr comment"|"issue comment") printf '%s' 'https://github.com/o/r/pull/1#issuecomment-9' ;;
  "pr create") printf '%s' 'https://github.com/o/r/pull/123' ;;
  *) echo "unexpected args: $*" >&2; exit 64 ;;
esac
"#,
        );
        let gh = GhCli::with_program(script.to_string_lossy());
        let url = gh
            .post_comment("o/r", GitHubTarget::Issue(5), "fixed by @sjkim1127 (not a@b.com)")
            .expect("comment");
        assert!(url.contains("issuecomment-9"));
        let created = gh
            .create_draft_pull_request(
                "o/r",
                &DraftPullRequest {
                    title: "Fix @team issue".to_owned(),
                    body: "Ping @reviewer".to_owned(),
                    head: "agent/fix-5".to_owned(),
                    base: "main".to_owned(),
                },
            )
            .expect("create draft pr");
        assert_eq!(created.number, Some(123));
        assert_eq!(created.url, "https://github.com/o/r/pull/123");

        let logged = std::fs::read_to_string(log).expect("log");
        assert!(
            logged.contains(
                "<issue><comment><5><--body><fixed by @\u{200b}sjkim1127 (not a@b.com)><--repo><o/r>"
            )
        );
        assert!(logged.contains("<pr><create><--repo><o/r><--draft><--title><Fix @\u{200b}team issue>"));
        assert!(logged.contains("<--body><Ping @\u{200b}reviewer><--head><agent/fix-5><--base><main>"));
    }

    #[cfg(unix)]
    #[test]
    fn gh_failure_and_invalid_json_are_reported() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (script, _log) = fake_gh(
            dir.path(),
            r"#!/bin/sh
echo 'boom from gh' >&2
exit 3
",
        );
        let gh = GhCli::with_program_read_only(script.to_string_lossy());
        let error = gh
            .get_pull_request("o/r", 1)
            .expect_err("failing gh must error")
            .to_string();
        assert!(error.contains("exit code 3"));
        assert!(error.contains("boom from gh"));

        let bad_dir = tempfile::tempdir().expect("tempdir");
        let (bad_script, _bad_log) = fake_gh(bad_dir.path(), "#!/bin/sh\nprintf 'not-json'\n");
        let gh = GhCli::with_program_read_only(bad_script.to_string_lossy());
        let error = gh.get_issue("o/r", 1).expect_err("bad json").to_string();
        assert!(error.contains("invalid `gh issue view` JSON"));
    }
}
