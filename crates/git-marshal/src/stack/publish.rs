//! Stack publisher (`git-marshal stack publish`): rewrites numbered layers via
//! the in-process `rewrite` engine, opens PRs for unnumbered layers via
//! `sync`, and links the stack bottom-to-top.

use std::path::{Path, PathBuf};
use std::process::Command;

use git_marshal_core::forge::auth::{EnvDelta, apply_env_delta};
use git_marshal_core::forge::{Forge, RepoId};
use git_marshal_core::journal::{JournalError, JournalFile};
use git_marshal_core::stack::PrNumber;
use jiff::Timestamp;
use thiserror::Error;

use crate::rewrite::{RewriteEdge, RewriteError, RewriteOutcome, RewriteRequest, execute_rewrite};
use crate::stack::model::{
    PublishedLayerRecord, StackJournalEvent, StackJournalState, StackPlanFile,
};
use crate::sync::policy::{RangeCommit, SingleCommitPolicy};
use crate::sync::{
    RenderOptions, SyncError, SyncOutcome, SyncRequest, render_commits, sync_pull_request,
};

/// Errors produced by `git-marshal stack publish`.
#[derive(Debug, Error)]
pub enum StackPublishError {
    #[error("layer `{0}` has not been built yet; run `git-marshal stack build` first")]
    LayerNotBuilt(String),
    #[error("invalid PR number {0}")]
    InvalidPrNumber(u64),
    #[error("failed to push new branch `{branch}`: {detail}")]
    PushNewBranch { branch: String, detail: String },
    #[error("failed to link stack: {0}")]
    LinkStack(String),
    #[error("sync refused for layer `{layer_id}`:\n{message}")]
    SyncRefused { layer_id: String, message: String },
    #[error(transparent)]
    Rewrite(#[from] RewriteError),
    #[error(transparent)]
    Sync(#[from] SyncError),
    #[error(transparent)]
    Journal(#[from] JournalError),
}

/// Effect trait isolating new-branch pushing and `gh stack link` from the
/// publish orchestrator.
pub trait StackPublishEdge: RewriteEdge {
    /// Pushes a newly created branch for an unnumbered layer.
    ///
    /// # Errors
    ///
    /// Returns [`StackPublishError::PushNewBranch`] on push failure.
    fn push_new_branch(&mut self, branch: &str) -> Result<(), StackPublishError>;

    /// Links the ordered chain of branches bottom-to-top on GitHub (`gh stack
    /// link`).
    ///
    /// # Errors
    ///
    /// Returns [`StackPublishError::LinkStack`] if linking fails.
    fn link_stack(&mut self, branches: &[String]) -> Result<(), StackPublishError>;
}

/// Real [`StackPublishEdge`] delegating rewrite archiving/lease-pushing to
/// [`crate::rewrite::CliRewriteEdge`], new-branch pushing to `git push`, and
/// stack linking to `gh stack link`.
#[derive(Debug, Clone)]
pub struct CliStackPublishEdge {
    repo_dir: PathBuf,
    rewrite: crate::rewrite::CliRewriteEdge,
    child_env: EnvDelta,
}

impl CliStackPublishEdge {
    /// Creates an edge operating inside `repo_dir`.
    #[must_use]
    pub fn new(repo_dir: impl Into<PathBuf>) -> Self {
        Self::with_child_env(repo_dir, EnvDelta::default())
    }

    /// Creates an edge operating inside `repo_dir` with capability-resolved
    /// child credentials applied to `gh stack link`.
    #[must_use]
    pub fn with_child_env(repo_dir: impl Into<PathBuf>, child_env: EnvDelta) -> Self {
        let dir = repo_dir.into();
        Self {
            rewrite: crate::rewrite::CliRewriteEdge::new(&dir),
            repo_dir: dir,
            child_env,
        }
    }
}

impl RewriteEdge for CliStackPublishEdge {
    fn archive_branch(&mut self, branch: &str) -> Result<String, RewriteError> {
        self.rewrite.archive_branch(branch)
    }

    fn force_push_with_lease(
        &mut self,
        branch: &str,
        expected_remote_oid: &str,
    ) -> Result<(), RewriteError> {
        self.rewrite
            .force_push_with_lease(branch, expected_remote_oid)
    }
}

impl StackPublishEdge for CliStackPublishEdge {
    fn push_new_branch(&mut self, branch: &str) -> Result<(), StackPublishError> {
        let output = Command::new("git")
            .current_dir(&self.repo_dir)
            .args(["push", "-u", "origin", branch])
            .output()
            .map_err(|err| StackPublishError::PushNewBranch {
                branch: branch.to_owned(),
                detail: err.to_string(),
            })?;
        if output.status.success() {
            Ok(())
        } else {
            Err(StackPublishError::PushNewBranch {
                branch: branch.to_owned(),
                detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            })
        }
    }

    fn link_stack(&mut self, branches: &[String]) -> Result<(), StackPublishError> {
        if branches.len() < 2 {
            return Ok(());
        }
        let mut cmd = Command::new("gh");
        cmd.current_dir(&self.repo_dir)
            .args(["stack", "link"])
            .args(branches);
        apply_env_delta(&mut cmd, &self.child_env);
        let output = cmd
            .output()
            .map_err(|err| StackPublishError::LinkStack(err.to_string()))?;
        if output.status.success() {
            Ok(())
        } else {
            Err(StackPublishError::LinkStack(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ))
        }
    }
}

/// Inputs for [`publish_stack`].
#[derive(Debug, Clone)]
pub struct StackPublishRequest<'a> {
    pub repo: &'a RepoId,
    pub plan: &'a StackPlanFile,
    pub prior_state: &'a StackJournalState,
    pub backup_dir: &'a Path,
    pub render_opts: &'a RenderOptions,
    pub single_commit_policy: &'a SingleCommitPolicy,
    pub draft_new: bool,
    pub dry_run: bool,
}

/// Publishes every built layer in `request.plan` bottom-to-top: rewrites
/// numbered layers via `rewrite::execute_rewrite`, opens PRs for unnumbered
/// layers via `sync::sync_pull_request`, and links the stack on GitHub.
///
/// # Errors
///
/// Returns [`StackPublishError`] if a layer is unbuilt or any publish step
/// fails.
pub fn publish_stack<F, E, C>(
    forge: &mut F,
    edge: &mut E,
    journal: &mut JournalFile<StackJournalEvent>,
    request: &StackPublishRequest<'_>,
    mut read_layer_commit: C,
    now: Timestamp,
) -> Result<Vec<PublishedLayerRecord>, StackPublishError>
where
    F: Forge,
    E: StackPublishEdge,
    C: FnMut(&str, &str) -> Result<RangeCommit, StackPublishError>,
{
    let published: Vec<PublishedLayerRecord> = request
        .plan
        .layers
        .iter()
        .enumerate()
        .map(|(idx, layer)| {
            if let Some(existing) = request.prior_state.published_layers.get(&layer.id) {
                return Ok(existing.clone());
            }

            let built = request
                .prior_state
                .built_layers
                .get(&layer.id)
                .ok_or_else(|| StackPublishError::LayerNotBuilt(layer.id.clone()))?;

            let base_branch = if idx == 0 {
                request.plan.base_branch.as_str()
            } else {
                request.plan.layers[idx - 1].branch.as_str()
            };

            let commit = read_layer_commit(base_branch, &built.commit_oid)?;
            let commits = vec![commit];

            let record = match layer.pr_number {
                Some(raw_num) => {
                    let pr_number = PrNumber::new(raw_num)
                        .map_err(|_| StackPublishError::InvalidPrNumber(raw_num))?;
                    let backup_path = request.backup_dir.join(format!("pr-{raw_num}.json"));
                    let outcome = execute_rewrite(
                        forge,
                        edge,
                        &RewriteRequest {
                            repo: request.repo,
                            pr_number,
                            new_head_oid: &built.commit_oid,
                            commits: &commits,
                            render_opts: request.render_opts,
                            single_commit_policy: request.single_commit_policy,
                            backup_path: &backup_path,
                            diff_out: None,
                            replace_unrecognised_body: false,
                            dry_run: request.dry_run,
                        },
                    )?;
                    let html_url = match outcome {
                        RewriteOutcome::Rewritten { html_url, .. } => html_url,
                        RewriteOutcome::AlreadySynced { .. } | RewriteOutcome::DryRun { .. } => {
                            format!("https://github.com/{}/pull/{raw_num}", request.repo)
                        }
                    };
                    PublishedLayerRecord {
                        layer_id: layer.id.clone(),
                        pr_number: raw_num,
                        html_url,
                    }
                }
                None => {
                    // Validate commit range and public-privacy policy BEFORE pushing
                    // the new branch so leaky commits never reach the remote.
                    let _ = render_commits(
                        &commits,
                        request.repo,
                        base_branch,
                        request.render_opts,
                        request.single_commit_policy,
                    )?;
                    if !request.dry_run {
                        edge.push_new_branch(&layer.branch)?;
                    }
                    let (outcome, _) = sync_pull_request(
                        forge,
                        &SyncRequest {
                            repo: request.repo,
                            head_ref: &layer.branch,
                            base_ref: base_branch,
                            explicit_pr: None,
                            commits: &commits,
                            render_opts: request.render_opts,
                            single_commit_policy: request.single_commit_policy,
                            draft: request.draft_new,
                            saved_backup_path: None,
                            saved_backup_text: None,
                            force: false,
                        },
                    )?;
                    match outcome {
                        SyncOutcome::Created {
                            pr_number,
                            html_url,
                        }
                        | SyncOutcome::Synced {
                            pr_number,
                            html_url,
                            ..
                        }
                        | SyncOutcome::AlreadyInSync {
                            pr_number,
                            html_url,
                        } => PublishedLayerRecord {
                            layer_id: layer.id.clone(),
                            pr_number: pr_number.get(),
                            html_url,
                        },
                        SyncOutcome::Refused { message, .. } => {
                            return Err(StackPublishError::SyncRefused {
                                layer_id: layer.id.clone(),
                                message,
                            });
                        }
                    }
                }
            };

            if !request.dry_run {
                journal.append(&StackJournalEvent::LayerPublished {
                    layer_id: record.layer_id.clone(),
                    pr_number: record.pr_number,
                    html_url: record.html_url.clone(),
                    recorded_at: now,
                })?;
            }

            Ok(record)
        })
        .collect::<Result<Vec<_>, StackPublishError>>()?;

    if !request.dry_run && request.plan.layers.len() >= 2 {
        let branches: Vec<String> = request
            .plan
            .layers
            .iter()
            .map(|layer| layer.branch.clone())
            .collect();
        edge.link_stack(&branches)?;
    }

    Ok(published)
}
