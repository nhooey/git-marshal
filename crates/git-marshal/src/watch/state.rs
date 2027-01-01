//! Pull request watch target parsing, terminal-state classification, and
//! immutable snapshot state persistence across poll cycles.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use git_marshal_core::forge::{
    CheckConclusion, MergeableState, PullRequest, PullRequestState, RepoId, ReviewDecision,
};
use git_marshal_core::stack::PrNumber;
use thiserror::Error;

/// A resolved pull request target (`owner/name#number`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WatchTarget {
    pub repo: RepoId,
    pub number: PrNumber,
}

impl fmt::Display for WatchTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}#{}", self.repo, self.number.get())
    }
}

/// Errors returned when parsing a `--pr` watch target specification.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WatchTargetError {
    #[error(
        "invalid pull request target `{0}`: expected `<num>`, `<owner>/<repo>#<num>`, or `https://github.com/<owner>/<repo>/pull/<num>`"
    )]
    InvalidFormat(String),
    #[error(
        "pull request target `{0}` requires `--repo <owner/name>` or a git checkout with an `origin` remote"
    )]
    MissingRepo(String),
    #[error("invalid repository in pull request target `{raw}`: {detail}")]
    InvalidRepo { raw: String, detail: String },
    #[error("invalid pull request number in target `{raw}`: {detail}")]
    InvalidNumber { raw: String, detail: String },
}

/// Parses one `--pr` target specification in any of three forms:
/// - `<num>` (uses `default_repo`)
/// - `<owner>/<repo>#<num>`
/// - `https://github.com/<owner>/<repo>/pull/<num>`
///
/// # Errors
///
/// Returns [`WatchTargetError`] if the specification is malformed, has an
/// invalid repository or PR number, or omits the repository when `default_repo`
/// is `None`.
pub fn parse_watch_target(
    raw: &str,
    default_repo: Option<&RepoId>,
) -> Result<WatchTarget, WatchTargetError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(WatchTargetError::InvalidFormat(raw.to_owned()));
    }

    if let Some(rest) = trimmed.strip_prefix("https://github.com/") {
        let mut segments = rest.trim_end_matches('/').split('/');
        let (Some(owner), Some(name), Some("pull"), Some(num_str), None) = (
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
        ) else {
            return Err(WatchTargetError::InvalidFormat(raw.to_owned()));
        };
        if owner.chars().any(char::is_whitespace) || name.chars().any(char::is_whitespace) {
            return Err(WatchTargetError::InvalidRepo {
                raw: raw.to_owned(),
                detail: format!("invalid repository slug `{owner}/{name}`"),
            });
        }
        let repo = RepoId::parse(&format!("{owner}/{name}")).map_err(|err| {
            WatchTargetError::InvalidRepo {
                raw: raw.to_owned(),
                detail: err.to_string(),
            }
        })?;
        let number = parse_pr_number(raw, num_str)?;
        return Ok(WatchTarget { repo, number });
    }

    if trimmed.contains("://") {
        return Err(WatchTargetError::InvalidFormat(raw.to_owned()));
    }

    if let Some((repo_part, num_part)) = trimmed.split_once('#') {
        if repo_part.chars().any(char::is_whitespace) {
            return Err(WatchTargetError::InvalidRepo {
                raw: raw.to_owned(),
                detail: format!("invalid repository slug `{repo_part}`"),
            });
        }
        let repo = RepoId::parse(repo_part).map_err(|err| WatchTargetError::InvalidRepo {
            raw: raw.to_owned(),
            detail: err.to_string(),
        })?;
        let number = parse_pr_number(raw, num_part)?;
        return Ok(WatchTarget { repo, number });
    }

    if trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        let number = parse_pr_number(raw, trimmed)?;
        let repo = default_repo
            .cloned()
            .ok_or_else(|| WatchTargetError::MissingRepo(raw.to_owned()))?;
        return Ok(WatchTarget { repo, number });
    }

    Err(WatchTargetError::InvalidFormat(raw.to_owned()))
}

/// Parses and deduplicates a list of `--pr` target specifications while
/// preserving first-seen order.
///
/// # Errors
///
/// Returns the first [`WatchTargetError`] encountered.
pub fn parse_watch_targets<S: AsRef<str>>(
    raw_targets: &[S],
    default_repo: Option<&RepoId>,
) -> Result<Vec<WatchTarget>, WatchTargetError> {
    let mut seen = BTreeSet::new();
    let mut resolved = Vec::with_capacity(raw_targets.len());
    for raw in raw_targets {
        let target = parse_watch_target(raw.as_ref(), default_repo)?;
        if seen.insert(target.clone()) {
            resolved.push(target);
        }
    }
    Ok(resolved)
}

fn parse_pr_number(raw: &str, digits: &str) -> Result<PrNumber, WatchTargetError> {
    if digits.is_empty() || !digits.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(WatchTargetError::InvalidNumber {
            raw: raw.to_owned(),
            detail: format!("expected positive integer, got `{digits}`"),
        });
    }
    let parsed = digits
        .parse::<u64>()
        .map_err(|err| WatchTargetError::InvalidNumber {
            raw: raw.to_owned(),
            detail: err.to_string(),
        })?;
    PrNumber::new(parsed).map_err(|err| WatchTargetError::InvalidNumber {
        raw: raw.to_owned(),
        detail: err.to_string(),
    })
}

/// Returns `true` if `state` is terminal (`Merged` or `Closed`).
#[must_use]
pub const fn is_terminal_state(state: PullRequestState) -> bool {
    match state {
        PullRequestState::Merged | PullRequestState::Closed => true,
        PullRequestState::Open => false,
    }
}

/// Immutable snapshot of a single review thread's watchable fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewThreadSnapshot {
    pub is_resolved: bool,
    pub path: Option<String>,
    pub line: Option<u32>,
    pub comments: BTreeMap<u64, (String, String)>,
}

/// Immutable snapshot of a pull request's watchable fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchSnapshot {
    pub state: PullRequestState,
    pub is_draft: bool,
    pub head_sha: String,
    pub base_ref: String,
    pub mergeable: MergeableState,
    pub review_decision: Option<ReviewDecision>,
    pub checks: BTreeMap<String, CheckConclusion>,
    pub comments: BTreeMap<u64, (String, String)>,
    pub review_threads: BTreeMap<String, ReviewThreadSnapshot>,
}

impl WatchSnapshot {
    /// Extracts a deterministic [`WatchSnapshot`] from a [`PullRequest`].
    #[must_use]
    pub fn from_pr(pr: &PullRequest) -> Self {
        let checks = pr
            .checks
            .iter()
            .map(|c| (c.name.clone(), c.conclusion))
            .collect();
        let comments = pr
            .comments
            .iter()
            .map(|c| (c.id, (c.author.clone(), c.body.clone())))
            .collect();
        let review_threads = pr
            .review_threads
            .iter()
            .map(|t| {
                let thread_comments = t
                    .comments
                    .iter()
                    .map(|c| (c.id, (c.author.clone(), c.body.clone())))
                    .collect();
                (
                    t.id.clone(),
                    ReviewThreadSnapshot {
                        is_resolved: t.is_resolved,
                        path: t.path.clone(),
                        line: t.line,
                        comments: thread_comments,
                    },
                )
            })
            .collect();

        Self {
            state: pr.state,
            is_draft: pr.is_draft,
            head_sha: pr.head_sha.clone(),
            base_ref: pr.base_ref.clone(),
            mergeable: pr.mergeable,
            review_decision: pr.review_decision,
            checks,
            comments,
            review_threads,
        }
    }

    /// Carries forward settled transient fields (such as `mergeable`) from
    /// `prev` when the latest forge response reports an unsettled value
    /// (`MergeableState::Unknown`).
    #[must_use]
    pub fn with_previous(&self, prev: Option<&Self>) -> Self {
        let mergeable = match self.mergeable {
            MergeableState::Unknown => prev.map_or(MergeableState::Unknown, |p| p.mergeable),
            MergeableState::Mergeable => MergeableState::Mergeable,
            MergeableState::Conflicting => MergeableState::Conflicting,
        };
        Self {
            mergeable,
            ..self.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::test_support::TestResult;

    #[test]
    fn parse_watch_target_supports_number_slug_and_url() -> TestResult {
        let default_repo = RepoId::parse("octocat/alpha")?;
        let other_repo = RepoId::parse("octocat/beta")?;

        let bare = parse_watch_target("42", Some(&default_repo))?;
        assert_eq!(
            bare,
            WatchTarget {
                repo: default_repo.clone(),
                number: PrNumber::new(42)?,
            }
        );

        let slug = parse_watch_target("octocat/beta#7", Some(&default_repo))?;
        assert_eq!(
            slug,
            WatchTarget {
                repo: other_repo.clone(),
                number: PrNumber::new(7)?,
            }
        );

        let url = parse_watch_target("https://github.com/octocat/beta/pull/99", None)?;
        assert_eq!(
            url,
            WatchTarget {
                repo: other_repo.clone(),
                number: PrNumber::new(99)?,
            }
        );

        let url_trailing = parse_watch_target("https://github.com/octocat/beta/pull/99/", None)?;
        assert_eq!(url_trailing, url);

        // Deduplication preserves first-seen order.
        let targets = parse_watch_targets(
            &[
                "42",
                "octocat/beta#7",
                "https://github.com/octocat/alpha/pull/42",
            ],
            Some(&default_repo),
        )?;
        assert_eq!(targets, vec![bare, slug]);
        Ok(())
    }

    #[test]
    fn parse_watch_target_rejects_invalid_formats() -> TestResult {
        let default_repo = RepoId::parse("octocat/alpha")?;

        assert!(matches!(
            parse_watch_target("42", None),
            Err(WatchTargetError::MissingRepo(_))
        ));
        assert!(matches!(
            parse_watch_target("", Some(&default_repo)),
            Err(WatchTargetError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_watch_target("not-a-pr", Some(&default_repo)),
            Err(WatchTargetError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_watch_target("0", Some(&default_repo)),
            Err(WatchTargetError::InvalidNumber { .. })
        ));
        assert!(matches!(
            parse_watch_target("octocat#12", None),
            Err(WatchTargetError::InvalidRepo { .. })
        ));
        assert!(matches!(
            parse_watch_target("octocat/alpha#0", None),
            Err(WatchTargetError::InvalidNumber { .. })
        ));
        assert!(matches!(
            parse_watch_target("octocat/alpha#abc", None),
            Err(WatchTargetError::InvalidNumber { .. })
        ));
        assert!(matches!(
            parse_watch_target("https://github.com/octocat/alpha/issues/12", None),
            Err(WatchTargetError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_watch_target("https://github.com/octocat/alpha/pull/12/files", None),
            Err(WatchTargetError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_watch_target("https://example.com/octocat/alpha/pull/12", None),
            Err(WatchTargetError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_watch_target("https://github.com/octocat/alpha/pull/0", None),
            Err(WatchTargetError::InvalidNumber { .. })
        ));
        Ok(())
    }
}
