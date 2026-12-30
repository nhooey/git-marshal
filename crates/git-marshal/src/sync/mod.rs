//! Commit-mirrored pull request rendering, drift checking, and syncing.

pub mod fold;
pub mod footer;
pub mod plan;
pub mod policy;

use std::path::{Path, PathBuf};
use std::process::Command;

use git_marshal_core::attribution;
use git_marshal_core::commit::{PublicPrivacyConfig, lint_public_privacy};
use git_marshal_core::forge::{
    CheckConclusion, CheckRun, CreatePullRequest, Forge, ForgeError, PullRequest, RepoId,
    UpdatePullRequest,
};
use git_marshal_core::gfm;
use git_marshal_core::stack::PrNumber;
use thiserror::Error;

use crate::sync::plan::{
    LiveBodyStatus, RenderedPr, SavedBodyBackup, SyncAction, classify_live_body,
    format_drift_report, format_refusal, is_in_sync, plan_sync, save_command,
};
use crate::sync::policy::{
    MultiCommitVerdict, RangeCommit, SingleCommitPolicy, TrailerPolicy, kept_trailers, lead_commit,
    multi_commit_verdict, range_problems_with_options,
};

/// How the pull request attribution footer line is chosen.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AttributionPolicy {
    /// Inherit from `Assisted-by:` trailers across the commit range, omitting
    /// the line when no commit carries one.
    #[default]
    InheritFromCommits,
    /// Use an explicit custom attribution line (`--footer <text>`).
    Custom(String),
    /// Omit the attribution line (`--no-footer`).
    None,
}

/// Options controlling how a commit range is rendered into a pull request title
/// and body.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RenderOptions {
    pub lead_prefix: Option<String>,
    pub trailers: TrailerPolicy,
    pub attribution: AttributionPolicy,
    pub verbatim: bool,
    pub allow_merge_commits: bool,
    pub public_privacy: Option<PublicPrivacyConfig>,
}

/// Result of checking an open pull request against its commit range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    InSync {
        pr_number: PrNumber,
        html_url: String,
    },
    Drifted {
        pr_number: PrNumber,
        status: LiveBodyStatus,
        report: String,
    },
    NoOpenPullRequest {
        head_ref: String,
    },
}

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

/// Validates a commit range and renders its pull request title and body.
///
/// # Errors
///
/// Returns [`SyncError::EmptyRange`], [`SyncError::InvalidRange`], or
/// [`SyncError::SingleCommitRefused`].
pub fn render_commits(
    commits: &[RangeCommit],
    repo: &RepoId,
    base_branch: &str,
    render_opts: &RenderOptions,
    single_commit_policy: &SingleCommitPolicy,
) -> Result<(RenderedPr, Vec<String>), SyncError> {
    if commits.is_empty() {
        return Err(SyncError::EmptyRange);
    }

    let problems = range_problems_with_options(commits, render_opts.allow_merge_commits);
    if !problems.is_empty() {
        return Err(SyncError::InvalidRange(problems.join("\n")));
    }

    if let Some(ref privacy) = render_opts.public_privacy {
        let leak_messages = collect_commit_range_privacy_leaks(commits, privacy);
        if !leak_messages.is_empty() {
            return Err(SyncError::PublicPrivacyLeak(leak_messages.join("\n")));
        }
    }

    let warnings = match multi_commit_verdict(commits, single_commit_policy, base_branch) {
        MultiCommitVerdict::Ok => Vec::new(),
        MultiCommitVerdict::Warn(warning) => vec![warning],
        MultiCommitVerdict::Refuse(message) => return Err(SyncError::SingleCommitRefused(message)),
    };

    let lead =
        lead_commit(commits, render_opts.lead_prefix.as_deref()).ok_or(SyncError::EmptyRange)?;
    let head = commits.last().ok_or(SyncError::EmptyRange)?;

    let body_section = lead
        .body
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| {
            let processed = if render_opts.verbatim {
                text.to_owned()
            } else {
                gfm::unwrap_paragraphs(text)
            };
            gfm::linkify_code_references(&processed, repo, &lead.sha)
                .trim()
                .to_owned()
        });

    let trailer_lines = kept_trailers(commits, render_opts.trailers);
    let trailer_section = (!trailer_lines.is_empty()).then(|| trailer_lines.join("\n"));

    let above = match (body_section, trailer_section) {
        (Some(body), Some(trailers)) => format!("{body}\n\n{trailers}"),
        (Some(body), None) => body,
        (None, Some(trailers)) => trailers,
        (None, None) => String::new(),
    };

    let attribution_line = match &render_opts.attribution {
        AttributionPolicy::None => None,
        AttributionPolicy::Custom(text) => Some(text.clone()),
        AttributionPolicy::InheritFromCommits => {
            let ordered_trailers: Vec<_> = std::iter::once(lead)
                .chain(commits.iter().filter(|commit| commit.sha != lead.sha))
                .flat_map(|commit| commit.trailers.iter().cloned())
                .collect();
            let inherited = attribution::extract_from_trailers(&ordered_trailers);
            attribution::format_pr_footer(&inherited)
        }
    };

    let full_body = footer::assemble(&above, &head.sha, attribution_line.as_deref());

    if let Some(ref privacy) = render_opts.public_privacy {
        let rendered_text = format!("{}\n\n{full_body}", lead.subject);
        let rendered_leaks: Vec<String> = lint_public_privacy(&rendered_text, privacy)
            .into_iter()
            .map(|violation| violation.format_skill_message())
            .collect();
        if !rendered_leaks.is_empty() {
            return Err(SyncError::PublicPrivacyLeak(rendered_leaks.join("\n")));
        }
    }

    Ok((
        RenderedPr {
            title: lead.subject.clone(),
            body: full_body,
        },
        warnings,
    ))
}

fn collect_commit_range_privacy_leaks(
    commits: &[RangeCommit],
    privacy: &PublicPrivacyConfig,
) -> Vec<String> {
    commits
        .iter()
        .flat_map(|commit| {
            let short_sha = commit.sha.get(..7).unwrap_or(&commit.sha);
            let full_message = reconstruct_commit_text(commit);
            lint_public_privacy(&full_message, privacy)
                .into_iter()
                .map(move |violation| violation.format_skill_message_for_commit(short_sha))
        })
        .collect()
}

fn reconstruct_commit_text(commit: &RangeCommit) -> String {
    let body = if !commit.raw_body.trim().is_empty() {
        Some(commit.raw_body.as_str())
    } else {
        commit.body.as_deref()
    };
    let trailer_block = (!commit.trailers.is_empty()).then(|| {
        commit
            .trailers
            .iter()
            .map(|trailer| format!("{}: {}", trailer.key, trailer.value))
            .collect::<Vec<_>>()
            .join("\n")
    });

    match (body, trailer_block) {
        (Some(body_text), Some(trailers)) if !body_text.contains(&trailers) => {
            format!("{}\n\n{body_text}\n\n{trailers}", commit.subject)
        }
        (Some(body_text), _) => format!("{}\n\n{body_text}", commit.subject),
        (None, Some(trailers)) => format!("{}\n\n{trailers}", commit.subject),
        (None, None) => commit.subject.clone(),
    }
}

/// Inputs for [`check_pull_request`].
#[derive(Debug, Clone)]
pub struct CheckRequest<'a> {
    pub repo: &'a RepoId,
    pub head_ref: &'a str,
    pub base_ref: &'a str,
    pub explicit_pr: Option<PrNumber>,
    pub commits: &'a [RangeCommit],
    pub render_opts: &'a RenderOptions,
    pub single_commit_policy: &'a SingleCommitPolicy,
}

/// Checks an open pull request against the rendered commit range without
/// mutating the forge.
///
/// # Errors
///
/// Returns [`SyncError`] on invalid commit range, policy refusal, or forge
/// read failure.
pub fn check_pull_request<F: Forge>(
    forge: &F,
    request: &CheckRequest<'_>,
) -> Result<(CheckOutcome, Vec<String>), SyncError> {
    let (rendered, warnings) = render_commits(
        request.commits,
        request.repo,
        request.base_ref,
        request.render_opts,
        request.single_commit_policy,
    )?;

    let live_pr = resolve_target_pr(forge, request.repo, request.head_ref, request.explicit_pr)?;
    let Some(pr) = live_pr else {
        return Ok((
            CheckOutcome::NoOpenPullRequest {
                head_ref: request.head_ref.to_owned(),
            },
            warnings,
        ));
    };

    let live = RenderedPr {
        title: pr.title.clone(),
        body: pr.body.clone(),
    };

    // When `check` runs with default `InheritFromCommits` (neither `--footer`
    // nor `--no-footer` was explicitly requested) against a PR whose live body
    // carries a `pr-body` marker with no attribution line (created with
    // `--no-footer`), honor the marker's no-footer attribution mode so
    // non-Claude / no-footer PRs do not emit false body-drift warnings.
    let effective_rendered = if request.render_opts.attribution
        == AttributionPolicy::InheritFromCommits
        && footer::parse(&live.body).is_some_and(|marker| marker.attribution.is_none())
    {
        let no_footer_opts = RenderOptions {
            attribution: AttributionPolicy::None,
            ..request.render_opts.clone()
        };
        render_commits(
            request.commits,
            request.repo,
            request.base_ref,
            &no_footer_opts,
            request.single_commit_policy,
        )?
        .0
    } else {
        rendered
    };

    if is_in_sync(&live, &effective_rendered) {
        return Ok((
            CheckOutcome::InSync {
                pr_number: pr.number,
                html_url: pr.html_url,
            },
            warnings,
        ));
    }

    let status = classify_live_body(&live.body, request.commits, &effective_rendered.body);
    let label = format!("{} {}", request.repo, pr.number);
    let save_cmd = save_command(request.repo, pr.number);
    let report = format_drift_report(&label, &live, &effective_rendered, status, &save_cmd);

    Ok((
        CheckOutcome::Drifted {
            pr_number: pr.number,
            status,
            report,
        },
        warnings,
    ))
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

fn apply_draft_transition<F: Forge>(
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

fn resolve_target_pr<F: Forge>(
    forge: &F,
    repo: &RepoId,
    head_ref: &str,
    explicit_pr: Option<PrNumber>,
) -> Result<Option<PullRequest>, ForgeError> {
    match explicit_pr {
        Some(number) => forge.get_pull_request(repo, number).map(Some),
        None => {
            let open = forge.list_open_pull_requests(repo)?;
            Ok(open.into_iter().find(|pr| pr.head_ref == head_ref))
        }
    }
}

fn verify_read_back<F: Forge>(
    forge: &F,
    repo: &RepoId,
    number: PrNumber,
    expected: &RenderedPr,
) -> Result<(), SyncError> {
    let fetched = forge.get_pull_request(repo, number)?;
    let live = RenderedPr {
        title: fetched.title,
        body: fetched.body,
    };
    if is_in_sync(&live, expected) {
        Ok(())
    } else {
        Err(SyncError::ReadBackMismatch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use git_marshal_core::forge::FakeForge;

    fn one_commit(sha: &str, subject: &str, body: &str) -> RangeCommit {
        RangeCommit {
            sha: sha.to_owned(),
            parents: vec!["0000000".to_owned()],
            subject: subject.to_owned(),
            body: Some(body.to_owned()),
            raw_body: body.to_owned(),
            trailers: Vec::new(),
        }
    }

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

    fn commit_with_trailers(
        sha: &str,
        subject: &str,
        body: &str,
        trailers: Vec<(&str, &str)>,
    ) -> RangeCommit {
        RangeCommit {
            sha: sha.to_owned(),
            parents: vec!["0000000".to_owned()],
            subject: subject.to_owned(),
            body: Some(body.to_owned()),
            raw_body: body.to_owned(),
            trailers: trailers
                .into_iter()
                .map(|(key, value)| git_marshal_core::commit::Trailer {
                    key: key.to_owned(),
                    value: value.to_owned(),
                })
                .collect(),
        }
    }

    #[test]
    fn render_and_sync_omit_attribution_footer_when_commits_lack_assisted_by()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let commits = vec![one_commit(
            "abcdef1234567",
            "Human commit",
            "Plain rationale.",
        )];
        let opts = RenderOptions::default();
        let policy = SingleCommitPolicy::default();

        let (rendered, _) = render_commits(&commits, &repo, "master", &opts, &policy)?;
        let expected_marker =
            footer::format_marker("abcdef1234567", &footer::sha256_hex("Plain rationale."));
        assert_eq!(
            rendered.body,
            format!("Plain rationale.\n\n{expected_marker}")
        );
        assert!(!rendered.body.contains("Assisted by"));
        assert!(!rendered.body.contains("Claude Code"));

        let mut forge = FakeForge::new();
        let (created, _) = sync_pull_request(
            &mut forge,
            &SyncRequest {
                repo: &repo,
                head_ref: "human-commit",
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
        let (checked, _) = check_pull_request(
            &forge,
            &CheckRequest {
                repo: &repo,
                head_ref: "human-commit",
                base_ref: "master",
                explicit_pr: Some(pr_number),
                commits: &commits,
                render_opts: &opts,
                single_commit_policy: &policy,
            },
        )?;
        assert!(matches!(checked, CheckOutcome::InSync { .. }));
        Ok(())
    }

    #[test]
    fn render_and_sync_inherit_attributions_in_lead_first_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let policy = SingleCommitPolicy::default();
        let opts = RenderOptions::default();

        // Single commit with multiple Assisted-by trailers preserves share order.
        let single = vec![commit_with_trailers(
            "abcdef1234567",
            "Add attribution",
            "Inherit attribution from commits.",
            vec![
                ("Assisted-by", "claude-code:claude-opus-4-6"),
                ("Assisted-by", "claude-code:claude-sonnet-4-6"),
            ],
        )];
        let (rendered_single, _) = render_commits(&single, &repo, "master", &opts, &policy)?;
        assert!(
            rendered_single.body.ends_with(
                "\nAssisted by claude-code:claude-opus-4-6, claude-code:claude-sonnet-4-6"
            )
        );
        assert!(!rendered_single.body.contains("Assisted-by:"));

        // Multi-commit range whose commits credit different models merges in
        // first-seen order from the lead commit (deduplicated).
        let multi = vec![
            commit_with_trailers(
                "1111111111111",
                "Refactor core",
                "Extract helper before adding feature.",
                vec![
                    ("Assisted-by", "claude-code:claude-haiku-4-5"),
                    ("Assisted-by", "claude-code:claude-opus-4-6"),
                ],
            ),
            commit_with_trailers(
                "2222222222222",
                "Implement feature",
                "Build on extracted helper.",
                vec![
                    ("Multi-commit", "refactor-split"),
                    ("Assisted-by", "claude-code:claude-opus-4-6"),
                    ("Assisted-by", "claude-code:claude-sonnet-4-6"),
                ],
            ),
        ];
        let (rendered_multi, _) = render_commits(&multi, &repo, "master", &opts, &policy)?;
        assert!(rendered_multi.body.ends_with(
            "\nAssisted by claude-code:claude-opus-4-6, claude-code:claude-sonnet-4-6, claude-code:claude-haiku-4-5"
        ));

        // Explicit --no-footer omits the inherited line; --footer overrides it.
        let no_footer_opts = RenderOptions {
            attribution: AttributionPolicy::None,
            ..RenderOptions::default()
        };
        let (rendered_none, _) =
            render_commits(&single, &repo, "master", &no_footer_opts, &policy)?;
        assert!(!rendered_none.body.contains("Assisted by"));

        let custom_opts = RenderOptions {
            attribution: AttributionPolicy::Custom("Custom footer".to_owned()),
            ..RenderOptions::default()
        };
        let (rendered_custom, _) = render_commits(&single, &repo, "master", &custom_opts, &policy)?;
        assert!(rendered_custom.body.ends_with("\nCustom footer"));
        Ok(())
    }

    #[test]
    fn render_and_sync_unwrap_72_column_wrapped_prose_and_bullets()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let mut forge = FakeForge::new();
        let commits = vec![one_commit(
            "abcdef1234567",
            "Wrap commit body at 72 columns",
            "\
This paragraph is wrapped at seventy-two columns
across two lines without ending a sentence.

- First bullet wraps onto
  a second indented line.
- Second bullet stays separate.",
        )];
        let opts = RenderOptions::default();
        let policy = SingleCommitPolicy::default();

        let (rendered, _) = render_commits(&commits, &repo, "master", &opts, &policy)?;
        assert!(rendered.body.contains(
            "This paragraph is wrapped at seventy-two columns across two lines without ending a sentence."
        ));
        assert!(rendered.body.contains(
            "- First bullet wraps onto a second indented line.\n- Second bullet stays separate."
        ));

        let (created, _) = sync_pull_request(
            &mut forge,
            &SyncRequest {
                repo: &repo,
                head_ref: "wrapped-branch",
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

        let (checked, _) = check_pull_request(
            &forge,
            &CheckRequest {
                repo: &repo,
                head_ref: "wrapped-branch",
                base_ref: "master",
                explicit_pr: Some(pr_number),
                commits: &commits,
                render_opts: &opts,
                single_commit_policy: &policy,
            },
        )?;
        assert!(matches!(checked, CheckOutcome::InSync { .. }));

        Ok(())
    }

    #[test]
    fn check_respects_no_footer_marker_and_non_claude_attribution()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let policy = SingleCommitPolicy::default();
        let commits = vec![commit_with_trailers(
            "abcdef1234567",
            "Add Antigravity change",
            "Explain the change cleanly.",
            vec![("Assisted-by", "antigravity:gemini-4-neon")],
        )];

        // 1. PR synced with default InheritFromCommits carries Antigravity footer
        //    and passes `check` without drift.
        let mut forge = FakeForge::new();
        let default_opts = RenderOptions::default();
        let (created_attr, _) = sync_pull_request(
            &mut forge,
            &SyncRequest {
                repo: &repo,
                head_ref: "ag-branch",
                base_ref: "master",
                explicit_pr: None,
                commits: &commits,
                render_opts: &default_opts,
                single_commit_policy: &policy,
                draft: false,
                saved_backup_path: None,
                saved_backup_text: None,
                force: false,
            },
        )?;
        let SyncOutcome::Created {
            pr_number: attr_pr, ..
        } = created_attr
        else {
            return Err(format!("expected Created, got {created_attr:?}").into());
        };
        let (checked_attr, _) = check_pull_request(
            &forge,
            &CheckRequest {
                repo: &repo,
                head_ref: "ag-branch",
                base_ref: "master",
                explicit_pr: Some(attr_pr),
                commits: &commits,
                render_opts: &default_opts,
                single_commit_policy: &policy,
            },
        )?;
        assert!(matches!(checked_attr, CheckOutcome::InSync { .. }));

        // 2. PR synced with `--no-footer` passes `check` both with `--no-footer`
        //    AND with default `InheritFromCommits` (respecting the marker's
        //    no-footer attribution mode).
        let no_footer_opts = RenderOptions {
            attribution: AttributionPolicy::None,
            ..RenderOptions::default()
        };
        let (created_nf, _) = sync_pull_request(
            &mut forge,
            &SyncRequest {
                repo: &repo,
                head_ref: "nf-branch",
                base_ref: "master",
                explicit_pr: None,
                commits: &commits,
                render_opts: &no_footer_opts,
                single_commit_policy: &policy,
                draft: false,
                saved_backup_path: None,
                saved_backup_text: None,
                force: false,
            },
        )?;
        let SyncOutcome::Created {
            pr_number: nf_pr, ..
        } = created_nf
        else {
            return Err(format!("expected Created, got {created_nf:?}").into());
        };
        let (checked_nf_explicit, _) = check_pull_request(
            &forge,
            &CheckRequest {
                repo: &repo,
                head_ref: "nf-branch",
                base_ref: "master",
                explicit_pr: Some(nf_pr),
                commits: &commits,
                render_opts: &no_footer_opts,
                single_commit_policy: &policy,
            },
        )?;
        assert!(matches!(checked_nf_explicit, CheckOutcome::InSync { .. }));

        let (checked_nf_default, _) = check_pull_request(
            &forge,
            &CheckRequest {
                repo: &repo,
                head_ref: "nf-branch",
                base_ref: "master",
                explicit_pr: Some(nf_pr),
                commits: &commits,
                render_opts: &default_opts,
                single_commit_policy: &policy,
            },
        )?;
        assert!(matches!(checked_nf_default, CheckOutcome::InSync { .. }));

        // 3. Explicit `--footer` still detects drift when live PR omitted it.
        let custom_opts = RenderOptions {
            attribution: AttributionPolicy::Custom("Explicit footer".to_owned()),
            ..RenderOptions::default()
        };
        let (checked_custom, _) = check_pull_request(
            &forge,
            &CheckRequest {
                repo: &repo,
                head_ref: "nf-branch",
                base_ref: "master",
                explicit_pr: Some(nf_pr),
                commits: &commits,
                render_opts: &custom_opts,
                single_commit_policy: &policy,
            },
        )?;
        assert!(matches!(checked_custom, CheckOutcome::Drifted { .. }));
        Ok(())
    }

    #[test]
    fn render_and_sync_allow_unrelated_history_subtree_imports_and_explicit_merge_opt_in()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let policy = SingleCommitPolicy::default();

        let imported_root = RangeCommit {
            parents: Vec::new(),
            ..one_commit("1000000", "Initial upstream commit", "Upstream history.")
        };
        let subtree_merge = RangeCommit {
            parents: vec!["0000000".to_owned(), "1000000".to_owned()],
            ..commit_with_trailers(
                "2000000",
                "Import external subtree",
                "Merge external repository with unrelated histories.",
                vec![("Multi-commit", "subtree-import")],
            )
        };
        let subtree_range = vec![imported_root, subtree_merge];

        let mut forge = FakeForge::new();
        let (created, _) = sync_pull_request(
            &mut forge,
            &SyncRequest {
                repo: &repo,
                head_ref: "subtree-import",
                base_ref: "master",
                explicit_pr: None,
                commits: &subtree_range,
                render_opts: &RenderOptions::default(),
                single_commit_policy: &policy,
                draft: false,
                saved_backup_path: None,
                saved_backup_text: None,
                force: false,
            },
        )?;
        assert!(matches!(created, SyncOutcome::Created { .. }));

        // Ordinary merge commit is rejected by default, allowed with allow_merge_commits.
        let ordinary_merge = vec![RangeCommit {
            parents: vec!["aaaaaaa".to_owned(), "bbbbbbb".to_owned()],
            ..one_commit("ccccccc", "Merge main into feature", "Keep merge commit.")
        }];
        assert!(matches!(
            render_commits(
                &ordinary_merge,
                &repo,
                "master",
                &RenderOptions::default(),
                &policy
            ),
            Err(SyncError::InvalidRange(_))
        ));
        let opt_in = RenderOptions {
            allow_merge_commits: true,
            ..RenderOptions::default()
        };
        assert!(render_commits(&ordinary_merge, &repo, "master", &opt_in, &policy).is_ok());
        Ok(())
    }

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

    #[test]
    fn sync_blocks_public_privacy_leak_before_push_and_exempts_confirmed_private_repo()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::cell::Cell;
        use std::collections::BTreeSet;

        use crate::privacy::resolve_forge_public_privacy_with;
        use git_marshal_core::forge::RepoVisibility;
        use git_marshal_core::forge::auth::{PrivacyConfig, PrivacyVisibility};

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
