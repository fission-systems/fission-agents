//! Deterministic task builders translating GitHub events and API objects into engine tasks.

pub mod ci;
pub mod pr;

pub use ci::{CiFailure, CiTaskOptions, build_ci_repair_task};
pub use pr::{PrTaskOptions, build_pr_review_task, build_pr_task};

use crate::error::{AgentError, Result};

pub(crate) fn validate_repo(repo: &str) -> Result<()> {
    let trimmed = repo.trim();
    let mut parts = trimmed.split('/');
    let owner = parts.next().unwrap_or("");
    let name = parts.next().unwrap_or("");
    if owner.is_empty()
        || name.is_empty()
        || parts.next().is_some()
        || repo != trimmed
        || repo.chars().any(char::is_whitespace)
        || repo.len() > 200
    {
        return Err(AgentError::Contract(format!(
            "invalid repository `{repo}`; expected `owner/name`"
        )));
    }
    Ok(())
}

pub(crate) fn validate_head_sha(sha: &str) -> Result<()> {
    let trimmed = sha.trim();
    let len = trimmed.len();
    if sha != trimmed
        || !(7..=64).contains(&len)
        || !trimmed.chars().all(|character| character.is_ascii_hexdigit())
    {
        return Err(AgentError::Contract(format!(
            "invalid head SHA `{sha}`; expected a 7-64 character hex commit id"
        )));
    }
    Ok(())
}

pub(crate) fn check_expected_head(actual: &str, expected: Option<&str>, label: &str) -> Result<()> {
    if let Some(expected) = expected
        && actual != expected
    {
        return Err(AgentError::Contract(format!(
            "stale {label}: current head is {actual}, expected {expected}"
        )));
    }
    Ok(())
}

pub(crate) fn repo_slug(repo: &str) -> String {
    repo.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect()
}

pub(crate) fn short_sha(sha: &str) -> String {
    sha.chars().take(12).collect()
}

pub(crate) fn slug_component(value: &str, max_chars: usize) -> String {
    let mut slug = String::new();
    for character in value.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        return "job".to_owned();
    }
    slug.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::{repo_slug, short_sha, slug_component, validate_head_sha, validate_repo};

    #[test]
    fn helpers_normalize_and_validate_inputs() {
        assert!(validate_repo("fission-systems/Fission").is_ok());
        assert!(validate_repo("fission-systems/Fission/extra").is_err());
        assert!(validate_repo("no-slash").is_err());
        assert!(validate_repo("bad owner/repo").is_err());
        assert!(validate_head_sha(&"a".repeat(40)).is_ok());
        assert!(validate_head_sha("abc123").is_err());
        assert!(validate_head_sha("xyz1234").is_err());
        assert_eq!(repo_slug("fission-systems/Fission"), "fission-systems-fission");
        assert_eq!(short_sha(&"a".repeat(40)), "a".repeat(12));
        assert_eq!(slug_component("CI / Lint (linux)", 24), "ci-lint-linux");
        assert_eq!(slug_component("***", 24), "job");
    }
}
