//! Forge domain model, effect trait boundary, in-memory fake, and GitHub
//! client implementation.

pub mod auth;
pub mod github;

use std::collections::BTreeMap;
use std::fmt;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::stack::PrNumber;

/// Owner and repository name on a GitHub-style forge.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RepoId {
    pub owner: String,
    pub name: String,
}

impl RepoId {
    /// Parses an `owner/name` repository slug.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::InvalidRepoId`] if `slug` is not a single
    /// `owner/name` pair.
    pub fn parse(slug: &str) -> Result<Self, ForgeError> {
        let Some((owner, name)) = slug.split_once('/') else {
            return Err(ForgeError::InvalidRepoId(slug.to_owned()));
        };
        if owner.is_empty() || name.is_empty() || name.contains('/') {
            return Err(ForgeError::InvalidRepoId(slug.to_owned()));
        }
        Ok(Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }
}

impl fmt::Display for RepoId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}/{}", self.owner, self.name)
    }
}

/// Repository visibility reported by a forge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepoVisibility {
    Public,
    Private,
}

/// Lifecycle state of a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PullRequestState {
    Open,
    Closed,
    Merged,
}

/// Mergeability reported by the forge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MergeableState {
    Mergeable,
    Conflicting,
    Unknown,
}

/// Aggregated review decision for a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
}

/// Conclusion of an individual check run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CheckConclusion {
    Success,
    Failure,
    Neutral,
    Cancelled,
    TimedOut,
    ActionRequired,
    Skipped,
    Stale,
    Pending,
}

/// A single CI check run associated with a pull request head commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRun {
    pub name: String,
    pub conclusion: CheckConclusion,
    pub details_url: Option<String>,
}

/// A top-level issue/pull-request comment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssueComment {
    pub id: u64,
    pub author: String,
    pub body: String,
    pub created_at: Timestamp,
}

/// A single comment within a pull request review thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewThreadComment {
    pub id: u64,
    pub author: String,
    pub body: String,
}

/// A review thread on a pull request diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewThread {
    pub id: String,
    pub is_resolved: bool,
    pub path: Option<String>,
    pub line: Option<u32>,
    #[serde(default)]
    pub comments: Vec<ReviewThreadComment>,
}

/// Snapshot of a pull request returned by a [`Forge`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub repo: RepoId,
    pub number: PrNumber,
    pub title: String,
    pub body: String,
    pub state: PullRequestState,
    pub is_draft: bool,
    pub head_ref: String,
    pub head_sha: String,
    pub base_ref: String,
    pub mergeable: MergeableState,
    pub review_decision: Option<ReviewDecision>,
    pub html_url: String,
    pub checks: Vec<CheckRun>,
    pub comments: Vec<IssueComment>,
    pub review_threads: Vec<ReviewThread>,
}

/// Parameters for creating a new pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatePullRequest {
    pub title: String,
    pub body: String,
    pub head_ref: String,
    pub base_ref: String,
    pub is_draft: bool,
}

/// Partial update applied to an existing pull request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatePullRequest {
    pub title: Option<String>,
    pub body: Option<String>,
    pub base_ref: Option<String>,
    pub state: Option<PullRequestState>,
}

/// Errors returned across the [`Forge`] boundary.
#[derive(Debug, Error)]
pub enum ForgeError {
    #[error("invalid repository slug `{0}` (expected owner/name)")]
    InvalidRepoId(String),
    #[error("pull request {repo} {number} not found")]
    NotFound { repo: RepoId, number: PrNumber },
    #[error("GitHub authentication/authorization error: {0}")]
    Auth(String),
    #[error("GitHub API error: {0}")]
    Api(String),
    #[error("GraphQL errors: {0}")]
    GraphQl(String),
    #[error("invalid response from forge: {0}")]
    InvalidResponse(String),
}

impl ForgeError {
    /// Returns `true` when this error is likely transient (such as a network
    /// blip, HTTP 5xx, rate limit, or transient GraphQL backend failure) and
    /// safe for a polling loop to retry with bounded backoff.
    ///
    /// Permanent errors such as invalid repository slugs, missing pull
    /// requests, authentication/authorization failures, and GraphQL resolution
    /// failures return `false`.
    #[must_use]
    pub fn is_transient(&self) -> bool {
        match self {
            Self::InvalidRepoId(_) | Self::NotFound { .. } | Self::Auth(_) => false,
            Self::Api(message) => !is_permanent_api_message(message),
            Self::GraphQl(message) => !is_permanent_graphql_message(message),
            Self::InvalidResponse(_) => true,
        }
    }
}

fn is_permanent_api_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    if lower.contains("rate limit") || lower.contains("abuse") {
        return false;
    }
    lower.contains("bad credentials")
        || lower.contains("unauthorized")
        || lower.contains("http 401")
        || lower.contains("http 403")
        || lower.contains("http 404")
        || lower.contains("http 422")
        || lower.contains("resource not accessible")
        || lower.contains("requires authentication")
        || lower.contains("must have admin rights")
        || lower.contains("failed to parse uri")
        || lower.contains("invalid header value")
}

fn is_permanent_graphql_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    if lower.contains("rate limit") || lower.contains("abuse") {
        return false;
    }
    lower.contains("could not resolve to a pullrequest")
        || lower.contains("could not resolve to a repository")
        || lower.contains("bad credentials")
        || lower.contains("unauthorized")
        || lower.contains("forbidden")
        || lower.contains("resource not accessible")
        || lower.contains("requires authentication")
        || lower.contains("not_found")
}

/// Effect trait isolating all forge reads (`&self`) and mutations (`&mut self`)
/// from the pure functional core.
pub trait Forge {
    /// Fetches a single pull request by repository and number.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::NotFound`] or a transport/API error.
    fn get_pull_request(&self, repo: &RepoId, number: PrNumber) -> Result<PullRequest, ForgeError>;

    /// Lists open pull requests for a repository in deterministic number order.
    ///
    /// # Errors
    ///
    /// Returns a [`ForgeError`] on transport or API failure.
    fn list_open_pull_requests(&self, repo: &RepoId) -> Result<Vec<PullRequest>, ForgeError>;

    /// Returns `true` if `repo` has at least one pull request in any state
    /// (open, closed, or merged).
    ///
    /// # Errors
    ///
    /// Returns a [`ForgeError`] on transport or API failure.
    fn has_pull_request_history(&self, repo: &RepoId) -> Result<bool, ForgeError>;

    /// Returns whether `repo` is public or private on the forge.
    ///
    /// # Errors
    ///
    /// Returns a [`ForgeError`] on transport or API failure.
    fn get_repository_visibility(&self, repo: &RepoId) -> Result<RepoVisibility, ForgeError>;

    /// Creates a new pull request.
    ///
    /// # Errors
    ///
    /// Returns a [`ForgeError`] on transport or API failure.
    fn create_pull_request(
        &mut self,
        repo: &RepoId,
        request: &CreatePullRequest,
    ) -> Result<PullRequest, ForgeError>;

    /// Updates an existing pull request's title, body, base branch, or state.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::NotFound`] or an API error.
    fn update_pull_request(
        &mut self,
        repo: &RepoId,
        number: PrNumber,
        update: &UpdatePullRequest,
    ) -> Result<PullRequest, ForgeError>;

    /// Transitions an open pull request between draft (`is_draft = true`) and
    /// ready-for-review (`is_draft = false`).
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::NotFound`] or an API/GraphQL error.
    fn set_pull_request_draft(
        &mut self,
        repo: &RepoId,
        number: PrNumber,
        is_draft: bool,
    ) -> Result<PullRequest, ForgeError>;

    /// Posts a comment on a pull request.
    ///
    /// # Errors
    ///
    /// Returns [`ForgeError::NotFound`] or an API error.
    fn add_comment(
        &mut self,
        repo: &RepoId,
        number: PrNumber,
        body: &str,
    ) -> Result<IssueComment, ForgeError>;
}

/// Recorded mutation performed against a [`FakeForge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedAction {
    CreatePullRequest {
        repo: RepoId,
        request: CreatePullRequest,
    },
    UpdatePullRequest {
        repo: RepoId,
        number: PrNumber,
        update: UpdatePullRequest,
    },
    SetPullRequestDraft {
        repo: RepoId,
        number: PrNumber,
        is_draft: bool,
    },
    AddComment {
        repo: RepoId,
        number: PrNumber,
        body: String,
    },
}

/// Deterministic in-memory [`Forge`] implementation for offline unit tests.
#[derive(Debug, Clone, Default)]
pub struct FakeForge {
    pull_requests: BTreeMap<(RepoId, PrNumber), PullRequest>,
    repo_visibility: BTreeMap<RepoId, RepoVisibility>,
    next_number: BTreeMap<RepoId, u64>,
    next_comment_id: u64,
    actions: Vec<RecordedAction>,
}

impl FakeForge {
    /// Creates an empty [`FakeForge`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            pull_requests: BTreeMap::new(),
            repo_visibility: BTreeMap::new(),
            next_number: BTreeMap::new(),
            next_comment_id: 1,
            actions: Vec::new(),
        }
    }

    /// Returns a new [`FakeForge`] seeded with `pull_requests`.
    #[must_use]
    pub fn with_pull_requests(pull_requests: impl IntoIterator<Item = PullRequest>) -> Self {
        pull_requests
            .into_iter()
            .fold(Self::new(), |mut forge, pr| {
                let next = forge.next_number.entry(pr.repo.clone()).or_insert(1);
                if pr.number.get() >= *next {
                    *next = pr.number.get() + 1;
                }
                forge.pull_requests.insert((pr.repo.clone(), pr.number), pr);
                forge
            })
    }

    /// Records `visibility` for `repo` (defaults to [`RepoVisibility::Public`]
    /// when unset).
    #[must_use]
    pub fn with_repo_visibility(mut self, repo: RepoId, visibility: RepoVisibility) -> Self {
        self.repo_visibility.insert(repo, visibility);
        self
    }

    /// Returns all mutations recorded against this fake in order.
    #[must_use]
    pub fn recorded_actions(&self) -> &[RecordedAction] {
        &self.actions
    }
}

impl Forge for FakeForge {
    fn get_pull_request(&self, repo: &RepoId, number: PrNumber) -> Result<PullRequest, ForgeError> {
        self.pull_requests
            .get(&(repo.clone(), number))
            .cloned()
            .ok_or_else(|| ForgeError::NotFound {
                repo: repo.clone(),
                number,
            })
    }

    fn list_open_pull_requests(&self, repo: &RepoId) -> Result<Vec<PullRequest>, ForgeError> {
        let open = self
            .pull_requests
            .iter()
            .filter(|((pr_repo, _), pr)| pr_repo == repo && pr.state == PullRequestState::Open)
            .map(|(_, pr)| pr.clone())
            .collect();
        Ok(open)
    }

    fn has_pull_request_history(&self, repo: &RepoId) -> Result<bool, ForgeError> {
        Ok(self
            .pull_requests
            .keys()
            .any(|(pr_repo, _)| pr_repo == repo))
    }

    fn get_repository_visibility(&self, repo: &RepoId) -> Result<RepoVisibility, ForgeError> {
        Ok(self
            .repo_visibility
            .get(repo)
            .copied()
            .unwrap_or(RepoVisibility::Public))
    }

    fn create_pull_request(
        &mut self,
        repo: &RepoId,
        request: &CreatePullRequest,
    ) -> Result<PullRequest, ForgeError> {
        let raw_number = {
            let entry = self.next_number.entry(repo.clone()).or_insert(1);
            let assigned = *entry;
            *entry += 1;
            assigned
        };
        let number = PrNumber::new(raw_number)
            .map_err(|err| ForgeError::InvalidResponse(err.to_string()))?;

        let pr = PullRequest {
            repo: repo.clone(),
            number,
            title: request.title.clone(),
            body: request.body.clone(),
            state: PullRequestState::Open,
            is_draft: request.is_draft,
            head_ref: request.head_ref.clone(),
            head_sha: "0000000000000000000000000000000000000000".to_owned(),
            base_ref: request.base_ref.clone(),
            mergeable: MergeableState::Mergeable,
            review_decision: None,
            html_url: format!("https://github.com/{repo}/pull/{raw_number}"),
            checks: Vec::new(),
            comments: Vec::new(),
            review_threads: Vec::new(),
        };

        self.pull_requests
            .insert((repo.clone(), number), pr.clone());
        self.actions.push(RecordedAction::CreatePullRequest {
            repo: repo.clone(),
            request: request.clone(),
        });
        Ok(pr)
    }

    fn update_pull_request(
        &mut self,
        repo: &RepoId,
        number: PrNumber,
        update: &UpdatePullRequest,
    ) -> Result<PullRequest, ForgeError> {
        let existing = self.get_pull_request(repo, number)?;
        let updated = PullRequest {
            title: update.title.clone().unwrap_or(existing.title),
            body: update.body.clone().unwrap_or(existing.body),
            base_ref: update.base_ref.clone().unwrap_or(existing.base_ref),
            state: update.state.unwrap_or(existing.state),
            ..existing
        };

        self.pull_requests
            .insert((repo.clone(), number), updated.clone());
        self.actions.push(RecordedAction::UpdatePullRequest {
            repo: repo.clone(),
            number,
            update: update.clone(),
        });
        Ok(updated)
    }

    fn set_pull_request_draft(
        &mut self,
        repo: &RepoId,
        number: PrNumber,
        is_draft: bool,
    ) -> Result<PullRequest, ForgeError> {
        let existing = self.get_pull_request(repo, number)?;
        let updated = PullRequest {
            is_draft,
            ..existing
        };
        self.pull_requests
            .insert((repo.clone(), number), updated.clone());
        self.actions.push(RecordedAction::SetPullRequestDraft {
            repo: repo.clone(),
            number,
            is_draft,
        });
        Ok(updated)
    }

    fn add_comment(
        &mut self,
        repo: &RepoId,
        number: PrNumber,
        body: &str,
    ) -> Result<IssueComment, ForgeError> {
        let mut pr = self.get_pull_request(repo, number)?;
        let comment = IssueComment {
            id: self.next_comment_id,
            author: "fake-user".to_owned(),
            body: body.to_owned(),
            created_at: Timestamp::UNIX_EPOCH,
        };
        self.next_comment_id += 1;
        pr.comments.push(comment.clone());
        self.pull_requests.insert((repo.clone(), number), pr);
        self.actions.push(RecordedAction::AddComment {
            repo: repo.clone(),
            number,
            body: body.to_owned(),
        });
        Ok(comment)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_repo_id_and_rejects_malformed_slugs() -> Result<(), ForgeError> {
        let parsed = RepoId::parse("nhooey/git-marshal")?;
        assert_eq!(parsed.owner, "nhooey");
        assert_eq!(parsed.name, "git-marshal");
        assert!(matches!(
            RepoId::parse("no-slash"),
            Err(ForgeError::InvalidRepoId(_))
        ));
        assert!(matches!(
            RepoId::parse("a/b/c"),
            Err(ForgeError::InvalidRepoId(_))
        ));
        Ok(())
    }

    #[test]
    fn fake_forge_creates_updates_comments_and_records_actions() -> Result<(), ForgeError> {
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let mut forge = FakeForge::new();

        let created = forge.create_pull_request(
            &repo,
            &CreatePullRequest {
                title: "Add core crate".to_owned(),
                body: "Initial core.".to_owned(),
                head_ref: "core".to_owned(),
                base_ref: "master".to_owned(),
                is_draft: false,
            },
        )?;
        assert_eq!(created.number.get(), 1);
        assert_eq!(forge.list_open_pull_requests(&repo)?.len(), 1);

        let updated = forge.update_pull_request(
            &repo,
            created.number,
            &UpdatePullRequest {
                title: Some("Add git-marshal-core".to_owned()),
                state: Some(PullRequestState::Closed),
                ..UpdatePullRequest::default()
            },
        )?;
        assert_eq!(updated.title, "Add git-marshal-core");
        assert_eq!(updated.state, PullRequestState::Closed);
        assert!(forge.list_open_pull_requests(&repo)?.is_empty());

        let comment = forge.add_comment(&repo, created.number, "Superseded")?;
        assert_eq!(comment.body, "Superseded");
        assert_eq!(forge.recorded_actions().len(), 3);
        Ok(())
    }

    #[test]
    fn classifies_transient_and_permanent_forge_errors() -> Result<(), ForgeError> {
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let number =
            PrNumber::new(1).map_err(|err| ForgeError::InvalidResponse(err.to_string()))?;

        // Transient errors safe to retry with backoff.
        assert!(
            ForgeError::GraphQl(
                "A query attribute must be specified and must be a string.".to_owned()
            )
            .is_transient()
        );
        assert!(
            ForgeError::GraphQl("Something went wrong while executing your query.".to_owned())
                .is_transient()
        );
        assert!(ForgeError::Api("HTTP 502: Bad Gateway".to_owned()).is_transient());
        assert!(ForgeError::Api("HTTP 403: API rate limit exceeded".to_owned()).is_transient());
        assert!(
            ForgeError::Api("Hyper Error: connection closed before message completed".to_owned())
                .is_transient()
        );
        assert!(
            ForgeError::InvalidResponse(
                "GraphQL response contained neither data nor errors".into()
            )
            .is_transient()
        );

        // Permanent errors that must fail fast.
        assert!(!ForgeError::InvalidRepoId("bad".to_owned()).is_transient());
        assert!(!ForgeError::NotFound { repo, number }.is_transient());
        assert!(!ForgeError::Auth("HTTP 401: Bad credentials".to_owned()).is_transient());
        assert!(!ForgeError::Api("HTTP 401: Bad credentials".to_owned()).is_transient());
        assert!(
            !ForgeError::Api("HTTP 403: Resource not accessible by personal access token".into())
                .is_transient()
        );
        assert!(
            !ForgeError::GraphQl(
                "Could not resolve to a PullRequest with the number of 999.".into()
            )
            .is_transient()
        );
        assert!(
            !ForgeError::GraphQl("Resource not accessible by personal access token".into())
                .is_transient()
        );
        Ok(())
    }
}
