//! Immutable domain types for multi-repository merge-train planning,
//! decisions, and conflict work-files.

use std::fmt;

use git_marshal_core::forge::RepoVisibility;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;

/// Canonical pull request reference (`owner/name#N`), sorted deterministically
/// by repository then pull request number.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PrRef {
    pub repository: String,
    pub number: u64,
}

impl PrRef {
    /// Parses either `owner/name#N` or `https://github.com/owner/name/pull/N`.
    ///
    /// # Errors
    ///
    /// Returns [`PlanError::InvalidPrRef`] on malformed input.
    pub fn parse(raw: &str) -> Result<Self, PlanError> {
        let trimmed = raw.trim();
        if let Some(rest) = trimmed
            .strip_prefix("https://github.com/")
            .or_else(|| trimmed.strip_prefix("http://github.com/"))
        {
            let parts: Vec<&str> = rest.trim_end_matches('/').split('/').collect();
            if parts.len() == 4 && parts[2] == "pull" {
                let repo = format!("{}/{}", parts[0], parts[1]);
                return Self::from_parts(&repo, parts[3], trimmed);
            }
            return Err(PlanError::InvalidPrRef(trimmed.to_owned()));
        }

        let Some((repo, num_str)) = trimmed.split_once('#') else {
            return Err(PlanError::InvalidPrRef(trimmed.to_owned()));
        };
        Self::from_parts(repo, num_str, trimmed)
    }

    fn from_parts(repo: &str, num_str: &str, original: &str) -> Result<Self, PlanError> {
        let Some((owner, name)) = repo.split_once('/') else {
            return Err(PlanError::InvalidPrRef(original.to_owned()));
        };
        if !is_valid_repo_segment(owner) || !is_valid_repo_segment(name) {
            return Err(PlanError::InvalidPrRef(original.to_owned()));
        }
        if num_str.is_empty()
            || num_str.len() > 18
            || num_str.starts_with('0')
            || !num_str.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(PlanError::InvalidPrRef(original.to_owned()));
        }
        let number = num_str
            .parse::<u64>()
            .map_err(|_| PlanError::InvalidPrRef(original.to_owned()))?;
        Ok(Self {
            repository: format!("{owner}/{name}"),
            number,
        })
    }
}

fn is_valid_repo_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

impl fmt::Display for PrRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}#{}", self.repository, self.number)
    }
}

impl Serialize for PrRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for PrRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Errors produced by merge-train planning and conflict work-file generation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PlanError {
    #[error("invalid pull request reference `{0}` (expected owner/name#N or GitHub PR URL)")]
    InvalidPrRef(String),
    #[error("dependency cycle detected: {0}")]
    Cycle(String),
    #[error("closed pull request(s) refused (not recorded in prior journal run): {0}")]
    ClosedPullRequestsRefused(String),
    #[error("conflict entry {pull_request} does not belong to repository {repository}")]
    ConflictRepoMismatch {
        pull_request: PrRef,
        repository: String,
    },
    #[error("duplicate conflict entry for {0}")]
    DuplicateConflict(PrRef),
    #[error("plan is missing conflicting pull request {0}")]
    MissingPlannedPr(PrRef),
}

/// Explicit `--after A=B` ordering constraint (A merges after B).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AfterEdge {
    pub pull_request: PrRef,
    pub after: PrRef,
}

/// Per-repository facts gathered before pure planning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoFacts {
    pub repository: String,
    pub default_branch: String,
    pub default_tip: String,
    pub checkout: Option<String>,
    #[serde(default)]
    pub checkout_error: Option<String>,
    /// Optional explicit forge visibility (`public` or `private`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<RepoVisibility>,
    /// Optional boolean forge privacy flag (`is_private` / `isPrivate`).
    #[serde(default, alias = "isPrivate", skip_serializing_if = "Option::is_none")]
    pub is_private: Option<bool>,
}

impl RepoFacts {
    /// Returns the explicit forge visibility recorded in facts, if present.
    #[must_use]
    pub const fn resolved_visibility(&self) -> Option<RepoVisibility> {
        match (self.visibility, self.is_private) {
            (Some(vis), _) => Some(vis),
            (None, Some(true)) => Some(RepoVisibility::Private),
            (None, Some(false)) => Some(RepoVisibility::Public),
            (None, None) => None,
        }
    }
}

/// Pull request lifecycle state in facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PrState {
    Open,
    Merged,
    Closed,
}

/// Mergeability state reported by GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mergeable {
    Mergeable,
    Conflicting,
    Unknown,
}

/// Aggregated CI check status for a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Passing,
    Failing,
    Pending,
    None,
}

/// Linked GitHub stack metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackInfo {
    pub id: u64,
    pub position: u64,
    pub size: u64,
}

/// Locked flake input pointing at another repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockedInput {
    pub name: String,
    pub repository: String,
    #[serde(default)]
    pub r#ref: Option<String>,
    pub revision: String,
}

/// One commit on a pull request branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitInfo {
    pub commit: String,
    pub message: String,
}

/// Facts for one pull request (selected or referenced).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrFacts {
    pub repository: String,
    pub number: u64,
    pub title: String,
    pub selected: bool,
    pub state: PrState,
    #[serde(default)]
    pub draft: bool,
    pub head_branch: String,
    pub head_commit: String,
    pub base_branch: String,
    #[serde(default)]
    pub stack: Option<StackInfo>,
    pub mergeable: Mergeable,
    pub checks: CheckStatus,
    #[serde(default)]
    pub depends_on: Vec<PrRef>,
    #[serde(default)]
    pub changed_files: Vec<String>,
    #[serde(default)]
    pub locked_inputs: Vec<LockedInput>,
    #[serde(default)]
    pub commits: Vec<CommitInfo>,
}

impl PrFacts {
    /// Returns the canonical [`PrRef`] for this pull request.
    #[must_use]
    pub fn pr_ref(&self) -> PrRef {
        PrRef {
            repository: self.repository.clone(),
            number: self.number,
        }
    }
}

/// Complete input facts document for `git-marshal merge plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactsDocument {
    pub owner: String,
    #[serde(default)]
    pub after: Vec<AfterEdge>,
    #[serde(default)]
    pub repositories: Vec<RepoFacts>,
    #[serde(default)]
    pub pull_requests: Vec<PrFacts>,
}

/// Provenance of a dependency edge between two pull requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EdgeSource {
    BaseBranch,
    LockFile,
    DependsOn,
    After,
    Unit,
}

/// Classification of the target of a dependency edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EdgeTarget {
    Listed,
    NotListed,
    Merged,
    Closed,
    Missing,
}

/// A directed dependency edge (`pull_request` depends on `depends_on`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Edge {
    pub pull_request: PrRef,
    pub depends_on: PrRef,
    pub source: EdgeSource,
    pub detail: Option<String>,
    pub target: EdgeTarget,
}

/// Grouping kind of a merge unit within a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UnitKind {
    LinkedStack,
    Chain,
    Single,
}

/// A unit of one or more ordered pull requests in a repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unit {
    pub unit: PrRef,
    pub kind: UnitKind,
    pub repository: String,
    pub stack_id: Option<u64>,
    pub pull_requests: Vec<PrRef>,
    pub cut_at: Option<PrRef>,
    pub below_cut: Vec<PrRef>,
}

/// Planned repository entry in topological merge order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedRepo {
    pub repository: String,
    pub default_branch: Option<String>,
    pub default_tip: Option<String>,
    pub checkout: Option<String>,
    pub checkout_error: Option<String>,
    pub units: Vec<PrRef>,
}

/// Gate names evaluated for every selected pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GateName {
    Open,
    Mergeable,
    Checks,
    MessageFormat,
    Dependencies,
    CombinedTest,
}

/// Outcome of a single gate check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GateResult {
    Pass,
    Fail,
    Waits,
    NotRun,
}

/// One commit-message format offence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageOffence {
    pub problem: String,
    pub commit: Option<String>,
    pub detail: String,
}

/// Evaluation of one gate on a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateRow {
    pub gate: GateName,
    pub result: GateResult,
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub offences: Vec<MessageOffence>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts_with: Vec<PrRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_by: Vec<PrRef>,
}

/// Final outcome for a pull request in a plan or decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PrOutcome {
    Ready,
    Merges,
    Waits,
    AlreadyMerged,
}

/// One blocking reason explaining why a pull request waits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitsOn {
    pub gate: GateName,
    pub pull_request: Option<PrRef>,
    pub sources: Vec<EdgeSource>,
    pub reason: String,
}

/// Planned status of one selected pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedPr {
    pub pull_request: PrRef,
    pub repository: String,
    pub number: u64,
    pub title: String,
    pub state: PrState,
    pub head_branch: String,
    pub head_commit: String,
    pub base_branch: String,
    pub stack: Option<StackInfo>,
    pub unit: Option<PrRef>,
    pub gates: Vec<GateRow>,
    pub outcome: PrOutcome,
    pub waits_on: Vec<WaitsOn>,
}

/// Summary of an unselected pull request present in facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnlistedPr {
    pub pull_request: PrRef,
    pub title: String,
    pub state: PrState,
}

/// Deterministic merge plan output of `git-marshal merge plan` and `decide`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergePlan {
    pub owner: String,
    pub repositories: Vec<PlannedRepo>,
    pub units: Vec<Unit>,
    pub edges: Vec<Edge>,
    pub pull_requests: Vec<PlannedPr>,
    pub unlisted_pull_requests: Vec<UnlistedPr>,
}

/// Test-stage conflict entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictEntry {
    pub pull_request: PrRef,
    #[serde(default)]
    pub unit: Option<PrRef>,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub conflicts_with: Vec<PrRef>,
}

/// Unit found failing during combined test bisection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitFailure {
    pub unit: PrRef,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Pull request head included in a repository's tested combination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestedHead {
    pub pull_request: PrRef,
    pub head_commit: String,
}

/// Combined test outcome for a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepoTestStatus {
    Passed,
    Failed,
    NotRun,
}

/// Test results for one repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoTestResult {
    pub repository: String,
    #[serde(default)]
    pub default_tip: Option<String>,
    #[serde(default)]
    pub combined: Vec<PrRef>,
    #[serde(default)]
    pub combined_commit: Option<String>,
    #[serde(default = "default_not_run")]
    pub test: RepoTestStatus,
    #[serde(default)]
    pub test_failed: Vec<UnitFailure>,
    #[serde(default)]
    pub conflicts: Vec<ConflictEntry>,
    #[serde(default)]
    pub tested_heads: Vec<TestedHead>,
}

const fn default_not_run() -> RepoTestStatus {
    RepoTestStatus::NotRun
}

/// Input test results document for `decide` and `conflicts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestResults {
    pub repositories: Vec<RepoTestResult>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_short_refs_and_github_urls() -> Result<(), PlanError> {
        let short = PrRef::parse("nhooey/git-marshal#42")?;
        let url = PrRef::parse("https://github.com/nhooey/git-marshal/pull/42")?;
        assert_eq!(short, url);
        assert_eq!(short.to_string(), "nhooey/git-marshal#42");
        assert!(PrRef::parse("nhooey/git-marshal#0").is_err());
        assert!(PrRef::parse("not-a-ref").is_err());
        Ok(())
    }
}
