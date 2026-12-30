//! Resumable pull request rewrite engine (`git-marshal rewrite`).

use std::path::{Path, PathBuf};
use std::process::Command;

use git_marshal_core::forge::{Forge, ForgeError, PullRequest, PullRequestState, RepoId};
use git_marshal_core::stack::PrNumber;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::sync::policy::{RangeCommit, SingleCommitPolicy};
use crate::sync::{
    RenderOptions, SyncError, SyncOutcome, SyncRequest, render_commits, sync_pull_request,
};

/// Backup JSON written before rewriting a pull request, enabling idempotent
/// resumption after an interrupted run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewriteBackup {
    pub url: String,
    pub number: u64,
    pub title: String,
    pub body: String,
    pub head_ref_name: String,
    pub head_ref_oid: String,
    pub base_ref_name: String,
    pub new_head: String,
    pub replace_unrecognised_body: bool,
}

/// Pure resume phase derived from existing backup and marker files on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewritePhase {
    /// Already synced (`<backup>.synced` exists): idempotent no-op.
    AlreadySynced,
    /// Backup exists and head already matches `new_head`: skip archive and push,
    /// proceed directly to in-process PR sync.
    ResumeSyncOnly,
    /// Fresh run: write backup, archive old head, force-push with lease, sync.
    Fresh,
}

/// Outcome of a `git-marshal rewrite` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RewriteOutcome {
    DryRun {
        pr_number: PrNumber,
        old_head: String,
        new_head: String,
    },
    AlreadySynced {
        pr_number: PrNumber,
    },
    Rewritten {
        pr_number: PrNumber,
        archive_ref: Option<String>,
        pushed: bool,
        replaced_unrecognised_body: bool,
        html_url: String,
    },
}

/// Errors produced by `git-marshal rewrite`.
#[derive(Debug, Error)]
pub enum RewriteError {
    #[error("pull request {repo} {number} is not open")]
    NotOpen { repo: RepoId, number: PrNumber },
    #[error("live pull request body changed since backup; refusing --replace-unrecognised-body")]
    LiveBodyChangedSinceBackup,
    #[error("sync refused to overwrite pull request body:\n{0}")]
    SyncRefused(String),
    #[error("archive failed: {0}")]
    Archive(String),
    #[error("force-push with lease failed: {0}")]
    Push(String),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid backup JSON at {path}: {detail}")]
    InvalidBackup { path: PathBuf, detail: String },
    #[error(transparent)]
    Forge(#[from] ForgeError),
    #[error(transparent)]
    Sync(#[from] SyncError),
}

/// Effect trait isolating local archive creation (`git-worktree-manager archive
/// write`) and lease-checked force-pushing from the rewrite state machine.
pub trait RewriteEdge {
    /// Archives `branch` via `git-worktree-manager archive write --format json`
    /// and returns the written archive ref name.
    ///
    /// # Errors
    ///
    /// Returns [`RewriteError::Archive`] if archiving fails.
    fn archive_branch(&mut self, branch: &str) -> Result<String, RewriteError>;

    /// Force-pushes `branch` to `origin` with `--force-with-lease`.
    ///
    /// # Errors
    ///
    /// Returns [`RewriteError::Push`] if the lease check or push fails.
    fn force_push_with_lease(
        &mut self,
        branch: &str,
        expected_remote_oid: &str,
    ) -> Result<(), RewriteError>;
}

/// Inputs for [`execute_rewrite`].
#[derive(Debug, Clone)]
pub struct RewriteRequest<'a> {
    pub repo: &'a RepoId,
    pub pr_number: PrNumber,
    pub new_head_oid: &'a str,
    pub commits: &'a [RangeCommit],
    pub render_opts: &'a RenderOptions,
    pub single_commit_policy: &'a SingleCommitPolicy,
    pub backup_path: &'a Path,
    pub diff_out: Option<&'a Path>,
    pub replace_unrecognised_body: bool,
    pub dry_run: bool,
}

/// Pure determination of the rewrite phase from marker existence and live vs
/// backed-up head commit.
#[must_use]
pub fn plan_rewrite_phase(
    synced_marker_exists: bool,
    existing_backup: Option<&RewriteBackup>,
    live_head_oid: &str,
    new_head_oid: &str,
) -> RewritePhase {
    if synced_marker_exists {
        return RewritePhase::AlreadySynced;
    }
    if let Some(backup) = existing_backup
        && backup.new_head == new_head_oid
        && live_head_oid == new_head_oid
    {
        return RewritePhase::ResumeSyncOnly;
    }
    RewritePhase::Fresh
}

/// Pure construction of a [`RewriteBackup`] snapshot from a live [`PullRequest`].
#[must_use]
pub fn build_backup(
    pr: &PullRequest,
    new_head: &str,
    replace_unrecognised_body: bool,
) -> RewriteBackup {
    RewriteBackup {
        url: pr.html_url.clone(),
        number: pr.number.get(),
        title: pr.title.clone(),
        body: pr.body.clone(),
        head_ref_name: pr.head_ref.clone(),
        head_ref_oid: pr.head_sha.clone(),
        base_ref_name: pr.base_ref.clone(),
        new_head: new_head.to_owned(),
        replace_unrecognised_body,
    }
}

/// Executes a resumable pull request rewrite against `forge` and `edge`.
///
/// # Errors
///
/// Returns [`RewriteError`] if the PR is not open, archiving or pushing fails,
/// `--replace-unrecognised-body` detects a concurrent live-body edit, or sync
/// refuses to overwrite unfolded text.
pub fn execute_rewrite<F: Forge, E: RewriteEdge>(
    forge: &mut F,
    edge: &mut E,
    request: &RewriteRequest<'_>,
) -> Result<RewriteOutcome, RewriteError> {
    let live_pr = forge.get_pull_request(request.repo, request.pr_number)?;
    if live_pr.state != PullRequestState::Open {
        return Err(RewriteError::NotOpen {
            repo: request.repo.clone(),
            number: request.pr_number,
        });
    }

    let _ = render_commits(
        request.commits,
        request.repo,
        &live_pr.base_ref,
        request.render_opts,
        request.single_commit_policy,
    )?;

    if request.dry_run {
        return Ok(RewriteOutcome::DryRun {
            pr_number: request.pr_number,
            old_head: live_pr.head_sha,
            new_head: request.new_head_oid.to_owned(),
        });
    }

    let synced_marker = marker_path(request.backup_path, "synced");
    let replaced_marker = marker_path(request.backup_path, "replaced");

    let existing_backup = if request.backup_path.is_file() {
        Some(read_backup(request.backup_path)?)
    } else {
        None
    };

    let phase = plan_rewrite_phase(
        synced_marker.is_file(),
        existing_backup.as_ref(),
        &live_pr.head_sha,
        request.new_head_oid,
    );

    if phase == RewritePhase::AlreadySynced {
        return Ok(RewriteOutcome::AlreadySynced {
            pr_number: request.pr_number,
        });
    }

    let backup = match existing_backup {
        Some(existing) if phase == RewritePhase::ResumeSyncOnly => existing,
        _ => {
            let fresh = build_backup(
                &live_pr,
                request.new_head_oid,
                request.replace_unrecognised_body,
            );
            write_backup(request.backup_path, &fresh)?;
            fresh
        }
    };

    let (archive_ref, pushed) = match phase {
        RewritePhase::Fresh => {
            let archived = edge.archive_branch(&live_pr.head_ref)?;
            edge.force_push_with_lease(&live_pr.head_ref, &live_pr.head_sha)?;
            (Some(archived), true)
        }
        RewritePhase::ResumeSyncOnly | RewritePhase::AlreadySynced => (None, false),
    };

    let allow_replace = request.replace_unrecognised_body || backup.replace_unrecognised_body;
    if allow_replace && normalize_crlf(&live_pr.body) != normalize_crlf(&backup.body) {
        return Err(RewriteError::LiveBodyChangedSinceBackup);
    }

    let backup_json =
        serde_json::to_string_pretty(&backup).map_err(|err| RewriteError::InvalidBackup {
            path: request.backup_path.to_path_buf(),
            detail: err.to_string(),
        })?;
    let backup_path_str = request.backup_path.display().to_string();

    let (sync_outcome, _) = sync_pull_request(
        forge,
        &SyncRequest {
            repo: request.repo,
            head_ref: &live_pr.head_ref,
            base_ref: &live_pr.base_ref,
            explicit_pr: Some(request.pr_number),
            commits: request.commits,
            render_opts: request.render_opts,
            single_commit_policy: request.single_commit_policy,
            draft: live_pr.is_draft,
            saved_backup_path: allow_replace.then_some(backup_path_str.as_str()),
            saved_backup_text: allow_replace.then_some(backup_json.as_str()),
            force: false,
        },
    )?;

    let html_url = match sync_outcome {
        SyncOutcome::Created { html_url, .. }
        | SyncOutcome::Synced { html_url, .. }
        | SyncOutcome::AlreadyInSync { html_url, .. } => html_url,
        SyncOutcome::Refused { message, .. } => return Err(RewriteError::SyncRefused(message)),
    };

    if let Some(diff_path) = request.diff_out {
        let refreshed = forge.get_pull_request(request.repo, request.pr_number)?;
        let summary = format!(
            "--- backup title: {}\n+++ synced title: {}\n",
            backup.title, refreshed.title
        );
        write_text(diff_path, &summary)?;
    }

    if allow_replace {
        write_text(&replaced_marker, "replaced\n")?;
    }
    write_text(&synced_marker, "synced\n")?;

    Ok(RewriteOutcome::Rewritten {
        pr_number: request.pr_number,
        archive_ref,
        pushed,
        replaced_unrecognised_body: allow_replace,
        html_url,
    })
}

/// Real [`RewriteEdge`] invoking `git-worktree-manager archive write --format
/// json` and `git push --force-with-lease`.
#[derive(Debug, Clone)]
pub struct CliRewriteEdge {
    repo_dir: PathBuf,
}

impl CliRewriteEdge {
    /// Creates an edge operating inside `repo_dir`.
    #[must_use]
    pub fn new(repo_dir: impl Into<PathBuf>) -> Self {
        Self {
            repo_dir: repo_dir.into(),
        }
    }
}

impl RewriteEdge for CliRewriteEdge {
    fn archive_branch(&mut self, branch: &str) -> Result<String, RewriteError> {
        archive_branch_via_worktree_manager(&self.repo_dir, branch).map_err(RewriteError::Archive)
    }

    fn force_push_with_lease(
        &mut self,
        branch: &str,
        expected_remote_oid: &str,
    ) -> Result<(), RewriteError> {
        let lease_arg = format!("--force-with-lease=refs/heads/{branch}:{expected_remote_oid}");
        let output = Command::new("git")
            .current_dir(&self.repo_dir)
            .args(["push", &lease_arg, "origin", branch])
            .output()
            .map_err(|err| RewriteError::Push(err.to_string()))?;

        if output.status.success() {
            Ok(())
        } else {
            Err(RewriteError::Push(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ))
        }
    }
}

/// Invokes `git-worktree-manager archive write --format json <branch>` and
/// returns the written archive ref (or `"archived"` if none was needed).
///
/// # Errors
///
/// Returns an error string when `git-worktree-manager` fails or exits non-zero.
pub fn archive_branch_via_worktree_manager(
    repo_dir: &Path,
    branch: &str,
) -> Result<String, String> {
    let output = Command::new("git-worktree-manager")
        .current_dir(repo_dir)
        .args(["archive", "write", "--format", "json", branch])
        .output()
        .map_err(|err| format!("failed to invoke git-worktree-manager: {err}"))?;

    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let archive_ref = serde_json::from_str::<serde_json::Value>(&stdout)
        .ok()
        .and_then(|val| {
            val.get("repositories")
                .and_then(serde_json::Value::as_array)
                .and_then(|repos| repos.first())
                .and_then(|repo| repo.get("branches"))
                .and_then(serde_json::Value::as_array)
                .and_then(|branches| branches.first())
                .and_then(|b| b.get("archive"))
                .and_then(|a| a.get("ref"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| format!("refs/archive/{branch}"));

    Ok(archive_ref)
}

fn marker_path(backup_path: &Path, suffix: &str) -> PathBuf {
    PathBuf::from(format!("{}.{suffix}", backup_path.display()))
}

fn read_backup(path: &Path) -> Result<RewriteBackup, RewriteError> {
    let text = std::fs::read_to_string(path).map_err(|source| RewriteError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    serde_json::from_str(&text).map_err(|err| RewriteError::InvalidBackup {
        path: path.to_path_buf(),
        detail: err.to_string(),
    })
}

fn write_backup(path: &Path, backup: &RewriteBackup) -> Result<(), RewriteError> {
    let text = serde_json::to_string_pretty(backup).map_err(|err| RewriteError::InvalidBackup {
        path: path.to_path_buf(),
        detail: err.to_string(),
    })?;
    write_text(path, &format!("{text}\n"))
}

fn write_text(path: &Path, content: &str) -> Result<(), RewriteError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|source| RewriteError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    std::fs::write(path, content).map_err(|source| RewriteError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn normalize_crlf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use git_marshal_core::forge::{CreatePullRequest, FakeForge};

    struct FakeRewriteEdge {
        archived: Vec<String>,
        pushed: Vec<(String, String)>,
    }

    impl RewriteEdge for FakeRewriteEdge {
        fn archive_branch(&mut self, branch: &str) -> Result<String, RewriteError> {
            self.archived.push(branch.to_owned());
            Ok(format!("refs/archive/{branch}/2026-12-04T000000Z"))
        }

        fn force_push_with_lease(
            &mut self,
            branch: &str,
            expected_remote_oid: &str,
        ) -> Result<(), RewriteError> {
            self.pushed
                .push((branch.to_owned(), expected_remote_oid.to_owned()));
            Ok(())
        }
    }

    #[test]
    fn rewrites_writes_markers_and_resumes_idempotently() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let mut forge = FakeForge::new();
        let pr = forge.create_pull_request(
            &repo,
            &CreatePullRequest {
                title: "Old title".to_owned(),
                body: "Hand-edited body.".to_owned(),
                head_ref: "feat".to_owned(),
                base_ref: "master".to_owned(),
                is_draft: false,
            },
        )?;

        let commits = vec![RangeCommit {
            sha: "11111112222222".to_owned(),
            parents: vec!["0000000".to_owned()],
            subject: "New title".to_owned(),
            body: Some("Updated commit rationale.".to_owned()),
            raw_body: "Updated commit rationale.".to_owned(),
            trailers: Vec::new(),
        }];

        let backup_path = dir.path().join("pr-1.json");
        let diff_out = dir.path().join("pr-1.diff");
        let opts = RenderOptions::default();
        let policy = SingleCommitPolicy::default();
        let mut edge = FakeRewriteEdge {
            archived: Vec::new(),
            pushed: Vec::new(),
        };

        // Without --replace-unrecognised-body, hand-edited body is refused after
        // backup/archive/push, leaving backup on disk for safe resumption.
        let refused = execute_rewrite(
            &mut forge,
            &mut edge,
            &RewriteRequest {
                repo: &repo,
                pr_number: pr.number,
                new_head_oid: "11111112222222",
                commits: &commits,
                render_opts: &opts,
                single_commit_policy: &policy,
                backup_path: &backup_path,
                diff_out: Some(&diff_out),
                replace_unrecognised_body: false,
                dry_run: false,
            },
        );
        assert!(matches!(refused, Err(RewriteError::SyncRefused(_))));
        assert!(backup_path.is_file());
        assert_eq!(edge.archived.len(), 1);
        assert_eq!(edge.pushed.len(), 1);

        // With --replace-unrecognised-body, rewrite succeeds and writes markers.
        let outcome = execute_rewrite(
            &mut forge,
            &mut edge,
            &RewriteRequest {
                repo: &repo,
                pr_number: pr.number,
                new_head_oid: "11111112222222",
                commits: &commits,
                render_opts: &opts,
                single_commit_policy: &policy,
                backup_path: &backup_path,
                diff_out: Some(&diff_out),
                replace_unrecognised_body: true,
                dry_run: false,
            },
        )?;
        assert!(matches!(
            outcome,
            RewriteOutcome::Rewritten {
                replaced_unrecognised_body: true,
                ..
            }
        ));
        assert!(marker_path(&backup_path, "synced").is_file());
        assert!(marker_path(&backup_path, "replaced").is_file());
        assert!(diff_out.is_file());

        // Rerunning is an idempotent no-op.
        let rerun = execute_rewrite(
            &mut forge,
            &mut edge,
            &RewriteRequest {
                repo: &repo,
                pr_number: pr.number,
                new_head_oid: "11111112222222",
                commits: &commits,
                render_opts: &opts,
                single_commit_policy: &policy,
                backup_path: &backup_path,
                diff_out: None,
                replace_unrecognised_body: true,
                dry_run: false,
            },
        )?;
        assert_eq!(
            rerun,
            RewriteOutcome::AlreadySynced {
                pr_number: pr.number
            }
        );
        Ok(())
    }
}
