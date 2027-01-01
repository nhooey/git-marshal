//! Remote-branch pre-push guard, draft/ready state transitions, check-status
//! verification, and typed [`SyncError`] conflict/refusal diagnostics.

use std::path::{Path, PathBuf};
use std::process::Command;

use git_marshal_core::forge::{CheckConclusion, CheckRun, Forge, ForgeError, PullRequest, RepoId};
use git_marshal_core::stack::PrNumber;
use thiserror::Error;

/// Draft-state transition requested during `git-marshal sync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DraftAction {
    /// Preserve the existing PR's draft state (or open non-draft unless `draft: true`).
    #[default]
    Keep,
    /// Open a new PR as draft, or convert an existing open PR to draft (WIP push).
    Draft,
    /// Mark an existing draft PR ready for review.
    Ready,
    /// Mark an existing draft PR ready for review only when all checks are green.
    ReadyIfGreen,
}

/// Effect boundary for verifying or pushing the head branch on a git remote
/// before creating a pull request (preventing raw HTTP 422 errors).
pub trait RemoteBranchEdge {
    /// Returns `true` when `refs/heads/<branch>` exists on `remote`.
    ///
    /// # Errors
    ///
    /// Returns an error string when the remote cannot be queried.
    fn remote_branch_exists(&self, remote: &str, branch: &str) -> Result<bool, String>;

    /// Pushes `branch` to `remote` with `--set-upstream`.
    ///
    /// # Errors
    ///
    /// Returns an error string when `git push` fails.
    fn push_branch(&mut self, remote: &str, branch: &str) -> Result<(), String>;
}

/// Production [`RemoteBranchEdge`] invoking `git ls-remote` and `git push`.
#[derive(Debug, Clone)]
pub struct GitRemoteBranchEdge {
    repo_dir: PathBuf,
}

impl GitRemoteBranchEdge {
    /// Creates a [`GitRemoteBranchEdge`] operating in `repo_dir`.
    #[must_use]
    pub fn new(repo_dir: &Path) -> Self {
        Self {
            repo_dir: repo_dir.to_path_buf(),
        }
    }
}

impl RemoteBranchEdge for GitRemoteBranchEdge {
    fn remote_branch_exists(&self, remote: &str, branch: &str) -> Result<bool, String> {
        let ref_pattern = format!("refs/heads/{branch}");
        let output = Command::new("git")
            .current_dir(&self.repo_dir)
            .args(["ls-remote", "--heads", remote, &ref_pattern])
            .output()
            .map_err(|err| format!("failed to run `git ls-remote`: {err}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(format!("`git ls-remote {remote}` failed: {stderr}"));
        }
        Ok(!String::from_utf8_lossy(&output.stdout).trim().is_empty())
    }

    fn push_branch(&mut self, remote: &str, branch: &str) -> Result<(), String> {
        let output = Command::new("git")
            .current_dir(&self.repo_dir)
            .args(["push", "--set-upstream", remote, branch])
            .output()
            .map_err(|err| format!("failed to run `git push`: {err}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(format!(
                "`git push --set-upstream {remote} {branch}` failed: {stderr}"
            ));
        }
        Ok(())
    }
}

/// No-op [`RemoteBranchEdge`] assuming the remote branch already exists.
#[derive(Debug, Clone, Copy, Default)]
pub struct AssumeRemotePushed;

impl RemoteBranchEdge for AssumeRemotePushed {
    fn remote_branch_exists(&self, _remote: &str, _branch: &str) -> Result<bool, String> {
        Ok(true)
    }

    fn push_branch(&mut self, _remote: &str, _branch: &str) -> Result<(), String> {
        Ok(())
    }
}

/// Returns `Ok(())` if every check run in `checks` is green (`Success`,
/// `Neutral`, or `Skipped`), or a human-readable summary of pending/failing
/// checks otherwise.
///
/// # Errors
///
/// Returns a summary of non-green checks when any check has not passed.
pub fn verify_checks_green(checks: &[CheckRun]) -> Result<(), String> {
    let blocking: Vec<String> = checks
        .iter()
        .filter(|check| {
            !matches!(
                check.conclusion,
                CheckConclusion::Success | CheckConclusion::Neutral | CheckConclusion::Skipped
            )
        })
        .map(|check| format!("{} ({:?})", check.name, check.conclusion))
        .collect();
    if blocking.is_empty() {
        Ok(())
    } else {
        Err(format!("non-green checks: {}", blocking.join(", ")))
    }
}

/// Typed errors for `render`, `check`, and `sync`.
#[derive(Debug, Error)]
pub enum SyncError {
    #[error("commit range is empty")]
    EmptyRange,
    #[error("refused commit range:\n{0}")]
    InvalidRange(String),
    #[error("refused public-repository privacy leak(s):\n{0}")]
    PublicPrivacyLeak(String),
    #[error("{0}")]
    SingleCommitRefused(String),
    #[error(
        "head branch `{branch}` is not pushed to `{remote}` (creating a PR would fail with HTTP 422); \
         push with `git push --set-upstream {remote} {branch}` or re-run `git-marshal sync --push`"
    )]
    HeadBranchNotPushed { branch: String, remote: String },
    #[error("failed to auto-push `{branch}` to `{remote}`: {detail}")]
    AutoPushFailed {
        branch: String,
        remote: String,
        detail: String,
    },
    #[error("refused to mark {pr_number} ready for review: {detail}")]
    ChecksNotGreen { pr_number: PrNumber, detail: String },
    #[error(
        "{}",
        format_draft_permission_denied(repo, *pr_number, *target_draft, *body_synced, detail)
    )]
    DraftTransitionPermissionDenied {
        repo: RepoId,
        pr_number: PrNumber,
        target_draft: bool,
        body_synced: bool,
        detail: String,
    },
    #[error("pull request did not read back as sent after sync")]
    ReadBackMismatch,
    #[error(transparent)]
    Forge(#[from] ForgeError),
}

impl SyncError {
    /// Canonical CLI exit code matching the contract in `02 Commit-mirrored pull request sync.md`.
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::ReadBackMismatch
            | Self::AutoPushFailed { .. }
            | Self::ChecksNotGreen { .. }
            | Self::DraftTransitionPermissionDenied { .. }
            | Self::Forge(_) => 1,
            Self::EmptyRange
            | Self::InvalidRange(_)
            | Self::PublicPrivacyLeak(_)
            | Self::HeadBranchNotPushed { .. } => 2,
            Self::SingleCommitRefused(_) => 4,
        }
    }
}

fn format_draft_permission_denied(
    repo: &RepoId,
    pr_number: PrNumber,
    target_draft: bool,
    body_synced: bool,
    detail: &str,
) -> String {
    let (action, flag) = if target_draft {
        ("convert to draft", "--draft")
    } else {
        ("mark ready for review", "--ready")
    };
    let synced_note = if body_synced {
        " Pull request title and body were already synced."
    } else {
        ""
    };
    format!(
        "failed to {action} for {repo} {pr_number}: GitHub's GraphQL draft/ready mutations \
         require `Contents: write` on fine-grained PATs, which standard tokens intentionally omit \
         ({detail}).{synced_note} Toggle draft status in the GitHub UI, or run interactively with \
         `git-marshal auth exec --scope merge -- git-marshal sync {flag}`."
    )
}

fn is_draft_permission_error(err: &ForgeError) -> bool {
    match err {
        ForgeError::Auth(_) => true,
        ForgeError::GraphQl(message) | ForgeError::Api(message) => {
            let lower = message.to_ascii_lowercase();
            lower.contains("resource not accessible")
                || lower.contains("forbidden")
                || lower.contains("http 403")
                || lower.contains("does not have permission")
        }
        ForgeError::InvalidRepoId(_)
        | ForgeError::NotFound { .. }
        | ForgeError::InvalidResponse(_) => false,
    }
}

pub(super) fn apply_draft_transition<F: Forge>(
    forge: &mut F,
    repo: &RepoId,
    pr: &PullRequest,
    draft_action: DraftAction,
    body_synced: bool,
) -> Result<bool, SyncError> {
    let target_draft = match draft_action {
        DraftAction::Keep => return Ok(false),
        DraftAction::Draft => {
            if pr.is_draft {
                return Ok(false);
            }
            true
        }
        DraftAction::Ready => {
            if !pr.is_draft {
                return Ok(false);
            }
            false
        }
        DraftAction::ReadyIfGreen => {
            if !pr.is_draft {
                return Ok(false);
            }
            verify_checks_green(&pr.checks).map_err(|detail| SyncError::ChecksNotGreen {
                pr_number: pr.number,
                detail,
            })?;
            false
        }
    };

    forge
        .set_pull_request_draft(repo, pr.number, target_draft)
        .map_err(|err| {
            if is_draft_permission_error(&err) {
                SyncError::DraftTransitionPermissionDenied {
                    repo: repo.clone(),
                    pr_number: pr.number,
                    target_draft,
                    body_synced,
                    detail: err.to_string(),
                }
            } else {
                SyncError::Forge(err)
            }
        })?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use git_marshal_core::forge::{CreatePullRequest, FakeForge, UpdatePullRequest};

    use super::*;
    use crate::sync::orchestrate::{SyncOutcome, SyncRequest, sync_pull_request_with_remote};
    use crate::sync::policy::SingleCommitPolicy;
    use crate::sync::render::RenderOptions;
    use crate::sync::test_support::one_commit;

    struct DraftDeniedForge {
        inner: FakeForge,
    }

    impl Forge for DraftDeniedForge {
        fn get_pull_request(
            &self,
            repo: &RepoId,
            number: PrNumber,
        ) -> Result<PullRequest, ForgeError> {
            self.inner.get_pull_request(repo, number)
        }

        fn list_open_pull_requests(&self, repo: &RepoId) -> Result<Vec<PullRequest>, ForgeError> {
            self.inner.list_open_pull_requests(repo)
        }

        fn has_pull_request_history(&self, repo: &RepoId) -> Result<bool, ForgeError> {
            self.inner.has_pull_request_history(repo)
        }

        fn get_repository_visibility(
            &self,
            repo: &RepoId,
        ) -> Result<git_marshal_core::forge::RepoVisibility, ForgeError> {
            self.inner.get_repository_visibility(repo)
        }

        fn create_pull_request(
            &mut self,
            repo: &RepoId,
            request: &CreatePullRequest,
        ) -> Result<PullRequest, ForgeError> {
            self.inner.create_pull_request(repo, request)
        }

        fn update_pull_request(
            &mut self,
            repo: &RepoId,
            number: PrNumber,
            update: &UpdatePullRequest,
        ) -> Result<PullRequest, ForgeError> {
            self.inner.update_pull_request(repo, number, update)
        }

        fn set_pull_request_draft(
            &mut self,
            _repo: &RepoId,
            _number: PrNumber,
            _is_draft: bool,
        ) -> Result<PullRequest, ForgeError> {
            Err(ForgeError::GraphQl(
                "Resource not accessible by personal access token".to_owned(),
            ))
        }

        fn add_comment(
            &mut self,
            repo: &RepoId,
            number: PrNumber,
            body: &str,
        ) -> Result<git_marshal_core::forge::IssueComment, ForgeError> {
            self.inner.add_comment(repo, number, body)
        }
    }

    #[test]
    fn sync_reports_actionable_permission_error_when_draft_mutation_is_denied()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let commits = vec![one_commit("abcdef1234567", "Add feature", "Explain why.")];
        let opts = RenderOptions::default();
        let policy = SingleCommitPolicy::default();

        let mut forge = DraftDeniedForge {
            inner: FakeForge::new(),
        };
        let mut remote = AssumeRemotePushed;
        let request = SyncRequest {
            repo: &repo,
            head_ref: "draft-perm-test",
            base_ref: "master",
            explicit_pr: None,
            commits: &commits,
            render_opts: &opts,
            single_commit_policy: &policy,
            draft: true,
            saved_backup_path: None,
            saved_backup_text: None,
            force: false,
        };

        // Creating a new PR as draft uses REST POST and succeeds without GraphQL mutations.
        let (created, _) = sync_pull_request_with_remote(
            &mut forge,
            &mut remote,
            &request,
            false,
            DraftAction::Draft,
        )?;
        assert!(matches!(created, SyncOutcome::Created { .. }));

        // Re-syncing an already-draft PR with --draft is a no-op (never calls GraphQL mutation).
        let (noop, _) = sync_pull_request_with_remote(
            &mut forge,
            &mut remote,
            &request,
            false,
            DraftAction::Draft,
        )?;
        assert!(matches!(noop, SyncOutcome::AlreadyInSync { .. }));

        // Transitioning draft -> ready with a standard token surfaces a typed actionable error.
        let ready_request = SyncRequest {
            draft: false,
            ..request
        };
        let err = sync_pull_request_with_remote(
            &mut forge,
            &mut remote,
            &ready_request,
            false,
            DraftAction::Ready,
        )
        .err()
        .ok_or("expected DraftTransitionPermissionDenied")?;
        assert!(matches!(
            err,
            SyncError::DraftTransitionPermissionDenied {
                target_draft: false,
                body_synced: false,
                ..
            }
        ));
        let msg = err.to_string();
        assert!(msg.contains("Contents: write"));
        assert!(msg.contains("git-marshal auth exec --scope merge -- git-marshal sync --ready"));
        assert!(!msg.contains("already synced"));

        // When title/body also patched before the failed transition, message notes body was synced.
        let updated_commits = vec![one_commit(
            "fedcba7654321",
            "Add feature updated",
            "Updated body.",
        )];
        let patch_request = SyncRequest {
            commits: &updated_commits,
            ..ready_request
        };
        let patch_err = sync_pull_request_with_remote(
            &mut forge,
            &mut remote,
            &patch_request,
            false,
            DraftAction::Ready,
        )
        .err()
        .ok_or("expected DraftTransitionPermissionDenied after patch")?;
        assert!(matches!(
            patch_err,
            SyncError::DraftTransitionPermissionDenied {
                target_draft: false,
                body_synced: true,
                ..
            }
        ));
        assert!(
            patch_err
                .to_string()
                .contains("title and body were already synced")
        );
        Ok(())
    }
}
