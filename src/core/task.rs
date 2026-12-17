use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{AgentError, Result};

/// The maintenance task kinds handled by the shared engine.
///
/// The first group is useful across the organisation; the second group encodes
/// Fission-specific knowledge (`P-code`/`NIR`/`HIR`, `FreshBench`, knowledge databases and
/// crate boundaries).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Review,
    CiRepair,
    Regression,
    MergeConflict,
    TestCoverage,
    Benchmark,
    Architecture,
    PrClassification,
    Documentation,
    DependencyUpdate,
    IssueTriage,
    Release,
    DeadCode,
    SemanticRegression,
    ArchitectureCoverage,
    #[serde(rename = "freshbench_analysis")]
    FreshBenchAnalysis,
    KnowledgeBaseValidation,
    CrateBoundary,
}

impl TaskKind {
    pub const ALL: [Self; 18] = [
        Self::Review,
        Self::CiRepair,
        Self::Regression,
        Self::MergeConflict,
        Self::TestCoverage,
        Self::Benchmark,
        Self::Architecture,
        Self::PrClassification,
        Self::Documentation,
        Self::DependencyUpdate,
        Self::IssueTriage,
        Self::Release,
        Self::DeadCode,
        Self::SemanticRegression,
        Self::ArchitectureCoverage,
        Self::FreshBenchAnalysis,
        Self::KnowledgeBaseValidation,
        Self::CrateBoundary,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Review => "review",
            Self::CiRepair => "ci_repair",
            Self::Regression => "regression",
            Self::MergeConflict => "merge_conflict",
            Self::TestCoverage => "test_coverage",
            Self::Benchmark => "benchmark",
            Self::Architecture => "architecture",
            Self::PrClassification => "pr_classification",
            Self::Documentation => "documentation",
            Self::DependencyUpdate => "dependency_update",
            Self::IssueTriage => "issue_triage",
            Self::Release => "release",
            Self::DeadCode => "dead_code",
            Self::SemanticRegression => "semantic_regression",
            Self::ArchitectureCoverage => "architecture_coverage",
            Self::FreshBenchAnalysis => "freshbench_analysis",
            Self::KnowledgeBaseValidation => "knowledge_base_validation",
            Self::CrateBoundary => "crate_boundary",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let normalized = value.replace('-', "_");
        Self::ALL.into_iter().find(|kind| kind.as_str() == normalized)
    }

    /// Whether the task needs Fission-specific verifiers, formats or benchmark data.
    #[must_use]
    pub const fn is_fission_specific(self) -> bool {
        matches!(
            self,
            Self::SemanticRegression
                | Self::ArchitectureCoverage
                | Self::FreshBenchAnalysis
                | Self::KnowledgeBaseValidation
                | Self::CrateBoundary
        )
    }

    /// Default implementation phase from the maintenance roadmap.
    #[must_use]
    pub const fn phase(self) -> &'static str {
        match self {
            Self::CiRepair
            | Self::Regression
            | Self::MergeConflict
            | Self::TestCoverage
            | Self::SemanticRegression
            | Self::ArchitectureCoverage
            | Self::FreshBenchAnalysis
            | Self::KnowledgeBaseValidation
            | Self::CrateBoundary => "P0",
            Self::Review
            | Self::Benchmark
            | Self::Architecture
            | Self::PrClassification
            | Self::Documentation
            | Self::DependencyUpdate => "P1",
            Self::IssueTriage | Self::Release | Self::DeadCode => "P2",
        }
    }
}

impl std::fmt::Display for TaskKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for TaskKind {
    type Err = AgentError;

    fn from_str(value: &str) -> Result<Self> {
        Self::parse(value).ok_or_else(|| AgentError::UnknownKind(value.to_owned()))
    }
}

/// A unit of maintenance work accepted by the engine and the scheduler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub kind: TaskKind,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// Free-form reference such as `pr:1234`, `issue:77`, or a commit SHA.
    #[serde(default)]
    pub subject: Option<String>,
    /// Higher runs first. Defaults to the routed agent's priority.
    #[serde(default)]
    pub priority: Option<u8>,
    /// Context passed verbatim to the prompt (branch names, check names, paths, ...).
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
    /// Rotates the preferred model order (for example the GitHub run number).
    #[serde(default)]
    pub seed: u64,
}

impl Task {
    #[must_use]
    pub fn new(kind: TaskKind, id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            kind,
            title: title.into(),
            body: String::new(),
            subject: None,
            priority: None,
            metadata: BTreeMap::new(),
            seed: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TaskKind;

    #[test]
    fn round_trips_every_kind_through_serde_and_parse() {
        for kind in TaskKind::ALL {
            let json = serde_json::to_string(&kind).expect("serialize");
            assert_eq!(json, format!("\"{}\"", kind.as_str()));
            let back: TaskKind = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back, kind);
            assert_eq!(TaskKind::parse(kind.as_str()), Some(kind));
        }
    }

    #[test]
    fn accepts_hyphenated_cli_aliases() {
        assert_eq!(TaskKind::parse("ci-repair"), Some(TaskKind::CiRepair));
        assert_eq!(
            TaskKind::parse("semantic-regression"),
            Some(TaskKind::SemanticRegression)
        );
        assert_eq!(TaskKind::parse("nope"), None);
    }

    #[test]
    fn fission_specific_kinds_are_marked() {
        assert!(TaskKind::SemanticRegression.is_fission_specific());
        assert!(TaskKind::CrateBoundary.is_fission_specific());
        assert!(!TaskKind::Review.is_fission_specific());
    }
}
