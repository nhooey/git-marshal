//! Top-level pull request sync orchestration combining rendering, conflict
//! planning, remote push guards, forge mutations, read-back verification, and
//! draft-state transitions.

use git_marshal_core::forge::{CreatePullRequest, Forge, RepoId, UpdatePullRequest};
use git_marshal_core::stack::PrNumber;

use super::plan::{
    LiveBodyStatus, RenderedPr, SavedBodyBackup, SyncAction, format_refusal, plan_sync,
    save_command,
};
use super::policy::{RangeCommit, SingleCommitPolicy};
use super::reconcile::{resolve_target_pr, verify_read_back};
use super::remote::{
    AssumeRemotePushed, DraftAction, RemoteBranchEdge, SyncError, apply_draft_transition,
};
use super::render::{RenderOptions, render_commits};

/// Result of syncing a pull request against its commit range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncOutcome {
    Created {
        pr_number: PrNumber,
        html_url: String,
    },
    Synced {
        pr_number: PrNumber,
        html_url: String,
        status: LiveBodyStatus,
    },
    AlreadyInSync {
        pr_number: PrNumber,
        html_url: String,
    },
    Refused {
        pr_number: PrNumber,
        status: LiveBodyStatus,
        message: String,
    },
}

/// Inputs for [`sync_pull_request`].
#[derive(Debug, Clone)]
pub struct SyncRequest<'a> {
    pub repo: &'a RepoId,
    pub head_ref: &'a str,
    pub base_ref: &'a str,
    pub explicit_pr: Option<PrNumber>,
    pub commits: &'a [RangeCommit],
    pub render_opts: &'a RenderOptions,
    pub single_commit_policy: &'a SingleCommitPolicy,
    pub draft: bool,
    pub saved_backup_path: Option<&'a str>,
    pub saved_backup_text: Option<&'a str>,
    pub force: bool,
}

/// Renders the commit range and creates or updates the pull request on `forge`,
/// verifying read-back after mutation.
///
/// # Errors
///
/// Returns [`SyncError`] on invalid commit range, policy refusal, read-back
/// mismatch, or forge API failure.
pub fn sync_pull_request<F: Forge>(
    forge: &mut F,
    request: &SyncRequest<'_>,
) -> Result<(SyncOutcome, Vec<String>), SyncError> {
    let mut remote_edge = AssumeRemotePushed;
    sync_pull_request_with_remote(forge, &mut remote_edge, request, false, DraftAction::Keep)
}

/// Renders the commit range and creates or updates the pull request on `forge`,
/// enforcing the pre-push 422 guard via `remote_edge` and applying
/// `draft_action` transitions (`--draft`, `--ready`, `--require-green`).
///
/// # Errors
///
/// Returns [`SyncError`] on invalid commit range, policy refusal, unpushed head
/// branch, non-green checks on `--ready --require-green`, read-back mismatch,
/// or forge API failure.
pub fn sync_pull_request_with_remote<F: Forge, R: RemoteBranchEdge>(
    forge: &mut F,
    remote_edge: &mut R,
    request: &SyncRequest<'_>,
    auto_push: bool,
    draft_action: DraftAction,
) -> Result<(SyncOutcome, Vec<String>), SyncError> {
    let (rendered, warnings) = render_commits(
        request.commits,
        request.repo,
        request.base_ref,
        request.render_opts,
        request.single_commit_policy,
    )?;

    let existing = resolve_target_pr(forge, request.repo, request.head_ref, request.explicit_pr)?;
    let live_snapshot = existing.as_ref().map(|pr| RenderedPr {
        title: pr.title.clone(),
        body: pr.body.clone(),
    });

    let backup = match (
        &existing,
        request.saved_backup_path,
        request.saved_backup_text,
    ) {
        (Some(pr), Some(path), Some(text)) => Some(SavedBodyBackup {
            path: path.to_owned(),
            text: text.to_owned(),
            number: pr.number,
        }),
        _ => None,
    };

    let action = plan_sync(
        live_snapshot.as_ref(),
        &rendered,
        request.commits,
        backup.as_ref(),
        request.force,
    );

    match action {
        SyncAction::Create => {
            if !remote_edge
                .remote_branch_exists("origin", request.head_ref)
                .unwrap_or(true)
            {
                if auto_push {
                    remote_edge
                        .push_branch("origin", request.head_ref)
                        .map_err(|detail| SyncError::AutoPushFailed {
                            branch: request.head_ref.to_owned(),
                            remote: "origin".to_owned(),
                            detail,
                        })?;
                } else {
                    return Err(SyncError::HeadBranchNotPushed {
                        branch: request.head_ref.to_owned(),
                        remote: "origin".to_owned(),
                    });
                }
            }
            let is_draft = request.draft || matches!(draft_action, DraftAction::Draft);
            let created = forge.create_pull_request(
                request.repo,
                &CreatePullRequest {
                    title: rendered.title.clone(),
                    body: rendered.body.clone(),
                    head_ref: request.head_ref.to_owned(),
                    base_ref: request.base_ref.to_owned(),
                    is_draft,
                },
            )?;
            verify_read_back(forge, request.repo, created.number, &rendered)?;
            Ok((
                SyncOutcome::Created {
                    pr_number: created.number,
                    html_url: created.html_url,
                },
                warnings,
            ))
        }
        SyncAction::None => {
            let pr = existing.ok_or(SyncError::ReadBackMismatch)?;
            let transitioned =
                apply_draft_transition(forge, request.repo, &pr, draft_action, false)?;
            if transitioned {
                Ok((
                    SyncOutcome::Synced {
                        pr_number: pr.number,
                        html_url: pr.html_url,
                        status: LiveBodyStatus::Untouched,
                    },
                    warnings,
                ))
            } else {
                Ok((
                    SyncOutcome::AlreadyInSync {
                        pr_number: pr.number,
                        html_url: pr.html_url,
                    },
                    warnings,
                ))
            }
        }
        SyncAction::Patch(status) => {
            let pr = existing.ok_or(SyncError::ReadBackMismatch)?;
            let updated = forge.update_pull_request(
                request.repo,
                pr.number,
                &UpdatePullRequest {
                    title: Some(rendered.title.clone()),
                    body: Some(rendered.body.clone()),
                    ..UpdatePullRequest::default()
                },
            )?;
            verify_read_back(forge, request.repo, updated.number, &rendered)?;
            let _ = apply_draft_transition(forge, request.repo, &updated, draft_action, true)?;
            Ok((
                SyncOutcome::Synced {
                    pr_number: updated.number,
                    html_url: updated.html_url,
                    status,
                },
                warnings,
            ))
        }
        SyncAction::Refuse(status) => {
            let pr = existing.ok_or(SyncError::ReadBackMismatch)?;
            let live = live_snapshot.ok_or(SyncError::ReadBackMismatch)?;
            let label = format!("{} {}", request.repo, pr.number);
            let save_cmd = save_command(request.repo, pr.number);
            let message = format_refusal(
                &label,
                &live,
                &rendered,
                status,
                &save_cmd,
                request.saved_backup_path,
            );
            Ok((
                SyncOutcome::Refused {
                    pr_number: pr.number,
                    status,
                    message,
                },
                warnings,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeSet;

    use git_marshal_core::forge::auth::{PrivacyConfig, PrivacyVisibility};
    use git_marshal_core::forge::{FakeForge, ForgeError, PullRequest, RepoVisibility};

    use super::*;
    use crate::privacy::resolve_forge_public_privacy_with;
    use crate::sync::reconcile::{CheckOutcome, CheckRequest, check_pull_request};
    use crate::sync::test_support::one_commit;

    #[test]
    fn sync_creates_then_reports_in_sync_then_refuses_hand_edit()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let mut forge = FakeForge::new();
        let commits = vec![one_commit(
            "abcdef1234567",
            "Add sync subcommand",
            "Explain sync in `crates/git-marshal/src/sync/mod.rs:1`.",
        )];
        let opts = RenderOptions::default();
        let policy = SingleCommitPolicy::default();

        let (created, _) = sync_pull_request(
            &mut forge,
            &SyncRequest {
                repo: &repo,
                head_ref: "add-sync",
                base_ref: "master",
                explicit_pr: None,
                commits: &commits,
                render_opts: &opts,
                single_commit_policy: &policy,
                draft: false,
                saved_backup_path: None,
                saved_backup_text: None,
                force: false,
            },
        )?;
        let SyncOutcome::Created { pr_number, .. } = created else {
            return Err(format!("expected Created, got {created:?}").into());
        };

        let (check_ok, _) = check_pull_request(
            &forge,
            &CheckRequest {
                repo: &repo,
                head_ref: "add-sync",
                base_ref: "master",
                explicit_pr: Some(pr_number),
                commits: &commits,
                render_opts: &opts,
                single_commit_policy: &policy,
            },
        )?;
        assert!(matches!(check_ok, CheckOutcome::InSync { .. }));

        // Simulate someone editing the PR body directly on GitHub.
        forge.update_pull_request(
            &repo,
            pr_number,
            &UpdatePullRequest {
                body: Some("Unfolded note added in browser.".to_owned()),
                ..UpdatePullRequest::default()
            },
        )?;

        let (refused, _) = sync_pull_request(
            &mut forge,
            &SyncRequest {
                repo: &repo,
                head_ref: "add-sync",
                base_ref: "master",
                explicit_pr: Some(pr_number),
                commits: &commits,
                render_opts: &opts,
                single_commit_policy: &policy,
                draft: false,
                saved_backup_path: None,
                saved_backup_text: None,
                force: false,
            },
        )?;
        assert!(matches!(refused, SyncOutcome::Refused { .. }));

        // With --dropped-text-saved holding the live body, sync succeeds.
        let (synced, _) = sync_pull_request(
            &mut forge,
            &SyncRequest {
                repo: &repo,
                head_ref: "add-sync",
                base_ref: "master",
                explicit_pr: Some(pr_number),
                commits: &commits,
                render_opts: &opts,
                single_commit_policy: &policy,
                draft: false,
                saved_backup_path: Some("backup.txt"),
                saved_backup_text: Some("Unfolded note added in browser."),
                force: false,
            },
        )?;
        assert!(matches!(
            synced,
            SyncOutcome::Synced {
                status: LiveBodyStatus::Saved,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn sync_blocks_public_privacy_leak_before_push_and_exempts_confirmed_private_repo()
    -> Result<(), Box<dyn std::error::Error>> {
        struct RecordingRemote {
            exists: bool,
            pushed: Vec<String>,
        }
        impl RemoteBranchEdge for RecordingRemote {
            fn remote_branch_exists(&self, _remote: &str, _branch: &str) -> Result<bool, String> {
                Ok(self.exists)
            }
            fn push_branch(&mut self, _remote: &str, branch: &str) -> Result<(), String> {
                self.pushed.push(branch.to_owned());
                self.exists = true;
                Ok(())
            }
        }

        struct VisibilityErrorForge {
            inner: FakeForge,
            visibility_calls: Cell<usize>,
        }
        impl Forge for VisibilityErrorForge {
            fn get_pull_request(
                &self,
                repo: &RepoId,
                number: PrNumber,
            ) -> Result<PullRequest, ForgeError> {
                self.inner.get_pull_request(repo, number)
            }
            fn list_open_pull_requests(
                &self,
                repo: &RepoId,
            ) -> Result<Vec<PullRequest>, ForgeError> {
                self.inner.list_open_pull_requests(repo)
            }
            fn has_pull_request_history(&self, repo: &RepoId) -> Result<bool, ForgeError> {
                self.inner.has_pull_request_history(repo)
            }
            fn get_repository_visibility(
                &self,
                _repo: &RepoId,
            ) -> Result<RepoVisibility, ForgeError> {
                self.visibility_calls.set(self.visibility_calls.get() + 1);
                Err(ForgeError::Api("HTTP 503: Service Unavailable".to_owned()))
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
                repo: &RepoId,
                number: PrNumber,
                is_draft: bool,
            ) -> Result<PullRequest, ForgeError> {
                self.inner.set_pull_request_draft(repo, number, is_draft)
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

        let cache_dir = tempfile::tempdir()?;
        let cache_path = cache_dir.path().join("repo-visibility.json");
        let no_extra = BTreeSet::new();

        let public_repo = RepoId::parse("acme/public-cli")?;
        let private_repo = RepoId::parse("acme/acme-private-ops")?;
        let staged_repo = RepoId::parse("acme/staged-public-tool")?;

        let privacy_cfg = PrivacyConfig {
            private_repositories: vec![
                "acme-private-ops".to_owned(),
                "acme/secret-infra".to_owned(),
                "acme/staged-public-tool".to_owned(),
                "staged-public-tool".to_owned(),
            ],
            staged_public_repositories: vec!["acme/staged-public-tool".to_owned()],
            ..PrivacyConfig::default()
        };

        let leaky_commits = vec![one_commit(
            "abcdef1234567",
            "Sync helper with acme-private-ops",
            "Tested under `/Users/alice/code/repo`.",
        )];

        // 1. Public repo blocks before pushing or mutating the forge.
        let mut public_forge =
            FakeForge::new().with_repo_visibility(public_repo.clone(), RepoVisibility::Public);
        let mut remote = RecordingRemote {
            exists: false,
            pushed: Vec::new(),
        };
        let public_opts = RenderOptions {
            public_privacy: resolve_forge_public_privacy_with(
                &public_forge,
                &public_repo,
                &privacy_cfg,
                None,
                Some(&cache_path),
                &no_extra,
                None,
            ),
            ..RenderOptions::default()
        };
        let err = sync_pull_request_with_remote(
            &mut public_forge,
            &mut remote,
            &SyncRequest {
                repo: &public_repo,
                head_ref: "feat-leak",
                base_ref: "master",
                explicit_pr: None,
                commits: &leaky_commits,
                render_opts: &public_opts,
                single_commit_policy: &SingleCommitPolicy::default(),
                draft: false,
                saved_backup_path: None,
                saved_backup_text: None,
                force: false,
            },
            true,
            DraftAction::Keep,
        )
        .err()
        .ok_or("expected SyncError::PublicPrivacyLeak for public repo")?;
        assert!(matches!(err, SyncError::PublicPrivacyLeak(_)));
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("acme-private-ops"));
        assert!(err.to_string().contains("/Users/alice"));
        assert!(remote.pushed.is_empty());
        assert!(public_forge.recorded_actions().is_empty());

        // 2. Confirmed private repo exempts cross-private-repo references.
        let mut private_forge =
            FakeForge::new().with_repo_visibility(private_repo.clone(), RepoVisibility::Private);
        let private_opts = RenderOptions {
            public_privacy: resolve_forge_public_privacy_with(
                &private_forge,
                &private_repo,
                &privacy_cfg,
                None,
                Some(&cache_path),
                &no_extra,
                None,
            ),
            ..RenderOptions::default()
        };
        assert_eq!(private_opts.public_privacy, None);
        let (created, _) = sync_pull_request(
            &mut private_forge,
            &SyncRequest {
                repo: &private_repo,
                head_ref: "feat-private",
                base_ref: "master",
                explicit_pr: None,
                commits: &leaky_commits,
                render_opts: &private_opts,
                single_commit_policy: &SingleCommitPolicy::default(),
                draft: false,
                saved_backup_path: None,
                saved_backup_text: None,
                force: false,
            },
        )?;
        assert!(matches!(created, SyncOutcome::Created { .. }));

        // 3. Staged-public repo stays public-clean even when forge reports Private,
        // allows self-references and auto-linkified `path:line` blob URLs, and
        // still blocks *other* private repos.
        let staged_forge =
            FakeForge::new().with_repo_visibility(staged_repo.clone(), RepoVisibility::Private);
        let staged_privacy = resolve_forge_public_privacy_with(
            &staged_forge,
            &staged_repo,
            &privacy_cfg,
            None,
            Some(&cache_path),
            &no_extra,
            None,
        );
        assert!(staged_privacy.is_some());
        let staged_opts = RenderOptions {
            public_privacy: staged_privacy,
            ..RenderOptions::default()
        };
        let self_ref_commits = vec![one_commit(
            "abcdef1234567",
            "Tighten staged-public-tool parser",
            "Document `src/lib.rs:42` in `staged-public-tool`.",
        )];
        let (rendered, _) = render_commits(
            &self_ref_commits,
            &staged_repo,
            "master",
            &staged_opts,
            &SingleCommitPolicy::default(),
        )?;
        assert!(rendered.body.contains(
            "https://github.com/acme/staged-public-tool/blob/abcdef1234567/src/lib.rs#L42"
        ));
        let other_private_commits = vec![one_commit(
            "abcdef1234567",
            "Reference acme-private-ops helper",
            "Still blocks other private repositories.",
        )];
        assert!(matches!(
            render_commits(
                &other_private_commits,
                &staged_repo,
                "master",
                &staged_opts,
                &SingleCommitPolicy::default(),
            ),
            Err(SyncError::PublicPrivacyLeak(_))
        ));

        // 4. Forge visibility lookup failure fails closed.
        let err_forge = VisibilityErrorForge {
            inner: FakeForge::new(),
            visibility_calls: Cell::new(0),
        };
        assert!(
            resolve_forge_public_privacy_with(
                &err_forge,
                &public_repo,
                &privacy_cfg,
                None,
                Some(&cache_path),
                &no_extra,
                None,
            )
            .is_some()
        );
        assert_eq!(err_forge.visibility_calls.get(), 1);

        // 5. `PrivacyVisibility::Off` short-circuits before querying the forge.
        let off_cfg = PrivacyConfig {
            visibility: PrivacyVisibility::Off,
            ..privacy_cfg
        };
        assert_eq!(
            resolve_forge_public_privacy_with(
                &err_forge,
                &public_repo,
                &off_cfg,
                None,
                Some(&cache_path),
                &no_extra,
                None,
            ),
            None
        );
        assert_eq!(err_forge.visibility_calls.get(), 1);
        Ok(())
    }
}
