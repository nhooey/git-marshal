//! Safe pull request closing with archive delegation and stack/base-branch
//! refusal invariants (`git-marshal close`).

use std::path::PathBuf;

use git_marshal_core::forge::{
    Forge, ForgeError, PullRequest, PullRequestState, RepoId, UpdatePullRequest,
};
use git_marshal_core::stack::PrNumber;
use thiserror::Error;

use crate::rewrite::archive_branch_via_worktree_manager;

/// Outcome of a `git-marshal close` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseOutcome {
    DryRun {
        pr_number: PrNumber,
        branch: String,
        comment_preview: String,
    },
    Closed {
        pr_number: PrNumber,
        archive_ref: String,
        html_url: String,
    },
}

/// Errors and safety refusals for `git-marshal close`.
#[derive(Debug, Error)]
pub enum CloseError {
    #[error("pull request {repo} {number} is already closed or merged")]
    NotOpen { repo: RepoId, number: PrNumber },
    #[error(
        "refusing to close {repo} {number}: its head branch `{head_ref}` is the base branch of open pull request(s): {dependents}"
    )]
    IsBaseOfOpenPullRequest {
        repo: RepoId,
        number: PrNumber,
        head_ref: String,
        dependents: String,
    },
    #[error("refusing to close {repo} {number}: it belongs to an open linked stack")]
    InOpenLinkedStack { repo: RepoId, number: PrNumber },
    #[error("archive failed: {0}")]
    Archive(String),
    #[error(transparent)]
    Forge(#[from] ForgeError),
}

/// Effect trait isolating local archive delegation (`git-worktree-manager
/// archive write --format json`).
pub trait CloseArchiveEdge {
    /// Archives `branch` locally before closing its pull request.
    ///
    /// # Errors
    ///
    /// Returns [`CloseError::Archive`] if archiving fails.
    fn archive_branch(&mut self, branch: &str) -> Result<String, CloseError>;
}

/// Real [`CloseArchiveEdge`] delegating to `git-worktree-manager`.
#[derive(Debug, Clone)]
pub struct CliCloseArchiveEdge {
    repo_dir: PathBuf,
}

impl CliCloseArchiveEdge {
    /// Creates an archive edge operating inside `repo_dir`.
    #[must_use]
    pub fn new(repo_dir: impl Into<PathBuf>) -> Self {
        Self {
            repo_dir: repo_dir.into(),
        }
    }
}

impl CloseArchiveEdge for CliCloseArchiveEdge {
    fn archive_branch(&mut self, branch: &str) -> Result<String, CloseError> {
        archive_branch_via_worktree_manager(&self.repo_dir, branch).map_err(CloseError::Archive)
    }
}

/// Inputs for [`execute_close`].
#[derive(Debug, Clone)]
pub struct CloseRequest<'a> {
    pub repo: &'a RepoId,
    pub pr_number: PrNumber,
    pub reason: &'a str,
    pub superseded_by: Option<&'a str>,
    pub in_linked_stack: bool,
    pub dry_run: bool,
}

/// Pure validation of close refusal invariants: PR must be open, must not be
/// in an open linked stack, and must not serve as another open PR's base.
///
/// # Errors
///
/// Returns [`CloseError`] if any refusal invariant is violated.
pub fn validate_close_allowed(
    target: &PullRequest,
    open_prs: &[PullRequest],
    in_linked_stack: bool,
) -> Result<(), CloseError> {
    if target.state != PullRequestState::Open {
        return Err(CloseError::NotOpen {
            repo: target.repo.clone(),
            number: target.number,
        });
    }

    if in_linked_stack {
        return Err(CloseError::InOpenLinkedStack {
            repo: target.repo.clone(),
            number: target.number,
        });
    }

    let dependents: Vec<String> = open_prs
        .iter()
        .filter(|other| other.number != target.number && other.base_ref == target.head_ref)
        .map(|other| other.number.to_string())
        .collect();

    if !dependents.is_empty() {
        return Err(CloseError::IsBaseOfOpenPullRequest {
            repo: target.repo.clone(),
            number: target.number,
            head_ref: target.head_ref.clone(),
            dependents: dependents.join(", "),
        });
    }

    Ok(())
}

/// Pure formatting of the closing comment with reason, optional superseding
/// label, and archive reference.
#[must_use]
pub fn format_close_comment(
    reason: &str,
    superseded_by: Option<&str>,
    archive_ref: &str,
) -> String {
    let superseded_line = superseded_by
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(|label| format!("Superseded by: {label}"));

    std::iter::once(format!("Closing: {}", reason.trim()))
        .chain(superseded_line)
        .chain(std::iter::once(format!("Archived at: `{archive_ref}`")))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Validates refusal invariants, delegates archiving, posts the closing
/// comment, and closes the pull request (or previews without mutations under
/// `--dry-run`).
///
/// # Errors
///
/// Returns [`CloseError`] on refusal invariant failure, archive failure, or
/// forge API failure.
pub fn execute_close<F: Forge, A: CloseArchiveEdge>(
    forge: &mut F,
    archive: &mut A,
    request: &CloseRequest<'_>,
) -> Result<CloseOutcome, CloseError> {
    let target = forge.get_pull_request(request.repo, request.pr_number)?;
    let open_prs = forge.list_open_pull_requests(request.repo)?;
    validate_close_allowed(&target, &open_prs, request.in_linked_stack)?;

    if request.dry_run {
        let preview = format_close_comment(
            request.reason,
            request.superseded_by,
            &format!("refs/archive/{}", target.head_ref),
        );
        return Ok(CloseOutcome::DryRun {
            pr_number: request.pr_number,
            branch: target.head_ref,
            comment_preview: preview,
        });
    }

    let archive_ref = archive.archive_branch(&target.head_ref)?;
    let comment = format_close_comment(request.reason, request.superseded_by, &archive_ref);
    let _ = forge.add_comment(request.repo, request.pr_number, &comment)?;
    let closed = forge.update_pull_request(
        request.repo,
        request.pr_number,
        &UpdatePullRequest {
            state: Some(PullRequestState::Closed),
            ..UpdatePullRequest::default()
        },
    )?;

    Ok(CloseOutcome::Closed {
        pr_number: closed.number,
        archive_ref,
        html_url: closed.html_url,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use git_marshal_core::forge::{CreatePullRequest, FakeForge};

    struct FakeCloseArchive {
        archived: Vec<String>,
    }

    impl CloseArchiveEdge for FakeCloseArchive {
        fn archive_branch(&mut self, branch: &str) -> Result<String, CloseError> {
            self.archived.push(branch.to_owned());
            Ok(format!("refs/archive/{branch}/2026-12-04T000000Z"))
        }
    }

    #[test]
    fn refuses_closing_pr_that_is_base_of_another_open_pr() -> Result<(), Box<dyn std::error::Error>>
    {
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let mut forge = FakeForge::new();

        let base_pr = forge.create_pull_request(
            &repo,
            &CreatePullRequest {
                title: "Base".to_owned(),
                body: String::new(),
                head_ref: "feat-base".to_owned(),
                base_ref: "master".to_owned(),
                is_draft: false,
            },
        )?;
        let _child_pr = forge.create_pull_request(
            &repo,
            &CreatePullRequest {
                title: "Child".to_owned(),
                body: String::new(),
                head_ref: "feat-child".to_owned(),
                base_ref: "feat-base".to_owned(),
                is_draft: false,
            },
        )?;

        let mut archive = FakeCloseArchive {
            archived: Vec::new(),
        };
        let err = execute_close(
            &mut forge,
            &mut archive,
            &CloseRequest {
                repo: &repo,
                pr_number: base_pr.number,
                reason: "obsolete",
                superseded_by: None,
                in_linked_stack: false,
                dry_run: false,
            },
        );
        assert!(matches!(
            err,
            Err(CloseError::IsBaseOfOpenPullRequest { .. })
        ));
        assert!(archive.archived.is_empty());
        Ok(())
    }

    #[test]
    fn archives_comments_and_closes_standalone_pr() -> Result<(), Box<dyn std::error::Error>> {
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let mut forge = FakeForge::new();
        let pr = forge.create_pull_request(
            &repo,
            &CreatePullRequest {
                title: "Standalone".to_owned(),
                body: String::new(),
                head_ref: "feat-standalone".to_owned(),
                base_ref: "master".to_owned(),
                is_draft: false,
            },
        )?;

        let mut archive = FakeCloseArchive {
            archived: Vec::new(),
        };
        let outcome = execute_close(
            &mut forge,
            &mut archive,
            &CloseRequest {
                repo: &repo,
                pr_number: pr.number,
                reason: "replaced by cleaner implementation",
                superseded_by: Some("nhooey/git-marshal#9"),
                in_linked_stack: false,
                dry_run: false,
            },
        )?;

        assert!(matches!(outcome, CloseOutcome::Closed { .. }));
        assert_eq!(archive.archived, vec!["feat-standalone".to_owned()]);
        let refreshed = forge.get_pull_request(&repo, pr.number)?;
        assert_eq!(refreshed.state, PullRequestState::Closed);
        assert_eq!(refreshed.comments.len(), 1);
        assert!(refreshed.comments[0].body.contains("nhooey/git-marshal#9"));
        Ok(())
    }
}
