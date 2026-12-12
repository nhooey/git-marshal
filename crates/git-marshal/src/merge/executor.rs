//! Single-elevation merge executor, pending merge UUID resumption, and
//! clean-checkout post-merge fast-forward sync.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use git_marshal_core::forge::auth::{
    AuthEnv, AuthError, AuthRequest, AuthRuntime, CommandSpec, ElevatedSession, EnvDelta,
    GitMarshalAuthError, Mechanism, OsProbe, Plan, Probe, ProcessEffects, Reason, Scope,
    collect_auth_env, command_from_spec, load_config_xdg,
};
use jiff::Timestamp;
use thiserror::Error;

use crate::merge::journal::{TrainJournal, TrainJournalEvent, TrainJournalState};
use crate::merge::plan::model::{MergePlan, PrOutcome, PrRef, PrState, UnitKind};

/// How a unit is merged on GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMethod {
    /// Standalone pull request landed with an explicit merge commit.
    MergeCommit,
    /// Top pull request of a linked GitHub stack (merges the stack asynchronously).
    LinkedStackTop { stack_id: u64 },
}

/// One ordered landing step derived purely from a decided [`MergePlan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandingStep {
    pub pull_request: PrRef,
    pub expected_head_sha: String,
    pub method: MergeMethod,
}

/// Pure decision for one [`LandingStep`] given replayed journal state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepAction {
    SkipAlreadyCompleted,
    PollPending { merge_uuid: String },
    VerifyAndMerge,
}

/// Outcome returned when submitting a merge to GitHub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeSubmitResult {
    MergedImmediately,
    AsyncPending { merge_uuid: String },
}

/// Status returned when polling an asynchronous stack merge UUID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingMergeStatus {
    StillPending,
    Merged,
    Failed { detail: String },
}

/// Outcome of syncing one local checkout after merges land.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostMergeSyncOutcome {
    FastForwarded { branch: String, to_sha: String },
    AlreadyUpToDate { branch: String },
    SkippedNotOnDefaultBranch { current_branch: String },
    SkippedDirtyWorkingTree,
    SkippedNotFastForward,
}

/// Summary of one executed merge-train run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionSummary {
    pub merged: Vec<PrRef>,
    pub pending: Vec<(PrRef, String)>,
    pub skipped: Vec<PrRef>,
    pub post_merge_syncs: Vec<(String, PostMergeSyncOutcome)>,
}

/// Errors produced by the merge executor.
#[derive(Debug, Error)]
pub enum ExecutorError {
    #[error("secretspec.toml not found in `{0}`; required for non-dry-run merge execution")]
    MissingSecretSpec(String),
    #[error("pull request {pull_request} is {state:?}, expected Open")]
    PullRequestNotOpen { pull_request: PrRef, state: PrState },
    #[error("head SHA mismatch for {pull_request}: expected {expected}, live is {actual}")]
    HeadShaMismatch {
        pull_request: PrRef,
        expected: String,
        actual: String,
    },
    #[error("merge failed for {pull_request}: {detail}")]
    MergeFailed { pull_request: PrRef, detail: String },
    #[error("post-merge sync failed in {checkout}: {detail}")]
    PostMergeSync { checkout: String, detail: String },
    #[error("journal error: {0}")]
    Journal(String),
    #[error("authentication configuration error: {0}")]
    Auth(String),
}

/// Effect trait isolating GitHub merge calls, `secretspec` elevation, and git
/// post-merge sync from the pure execution state machine.
pub trait MergeExecutorEdge {
    /// Reads the live lifecycle state (`Open`, `Merged`, or `Closed`) of `pr`
    /// before submitting a merge.
    ///
    /// # Errors
    ///
    /// Returns [`ExecutorError`] on API failure.
    fn live_pr_state(&self, _pr: &PrRef) -> Result<PrState, ExecutorError> {
        Ok(PrState::Open)
    }

    /// Reads the live head SHA of `pr` before submitting a merge.
    ///
    /// # Errors
    ///
    /// Returns [`ExecutorError`] on API failure.
    fn live_head_sha(&self, pr: &PrRef) -> Result<String, ExecutorError>;

    /// Submits a merge for `step` under elevated merge credentials.
    ///
    /// # Errors
    ///
    /// Returns [`ExecutorError::MergeFailed`] on failure.
    fn submit_merge(&mut self, step: &LandingStep) -> Result<MergeSubmitResult, ExecutorError>;

    /// Polls an asynchronous merge UUID previously recorded in the journal.
    ///
    /// # Errors
    ///
    /// Returns [`ExecutorError`] on API failure.
    fn poll_pending_merge(
        &self,
        pr: &PrRef,
        merge_uuid: &str,
    ) -> Result<PendingMergeStatus, ExecutorError>;

    /// Fetches `origin` and fast-forwards `default_branch` in `checkout` only
    /// when the checkout is clean and on `default_branch`.
    ///
    /// # Errors
    ///
    /// Returns [`ExecutorError::PostMergeSync`] if `git fetch` fails.
    fn sync_checkout(
        &mut self,
        checkout: &Path,
        default_branch: &str,
    ) -> Result<PostMergeSyncOutcome, ExecutorError>;
}

/// Enforces the pre-test `secretspec.toml` workspace check when `dry_run` is
/// false.
///
/// # Errors
///
/// Returns [`ExecutorError::MissingSecretSpec`] when `dry_run` is false and no
/// `secretspec.toml` exists in `workspace_dir`.
pub fn check_secretspec_preflight(
    workspace_dir: &Path,
    dry_run: bool,
) -> Result<(), ExecutorError> {
    if dry_run || workspace_dir.join("secretspec.toml").is_file() {
        Ok(())
    } else {
        Err(ExecutorError::MissingSecretSpec(
            workspace_dir.display().to_string(),
        ))
    }
}

/// Pure auth planning for read-only merge-train operations (`Scope::Standard`,
/// routed through the shared `http-transport` capability chain).
///
/// # Errors
///
/// Returns [`GitMarshalAuthError`] if configuration or planning fails.
pub fn plan_read_auth(
    runtime: &AuthRuntime,
    reason: &str,
    env: &AuthEnv,
    probe: &dyn Probe,
) -> Result<Plan, GitMarshalAuthError> {
    let req = AuthRequest {
        scope: Scope::Standard,
        reason: Reason::new(reason)?,
    };
    runtime.plan_http_transport(&req, env, probe)
}

/// Pure auth planning for elevated merge operations (`Scope::Merge`, routed
/// through the shared `command-elevator` capability chain; never accepts env tokens).
///
/// # Errors
///
/// Returns [`GitMarshalAuthError`] if configuration or planning fails.
pub fn plan_merge_auth(
    runtime: &AuthRuntime,
    reason: &str,
    env: &AuthEnv,
    probe: &dyn Probe,
) -> Result<Plan, GitMarshalAuthError> {
    let req = AuthRequest {
        scope: Scope::Merge,
        reason: Reason::new(reason)?,
    };
    runtime.plan_command_elevation(&req, env, probe)
}

/// Opens an [`ElevatedSession`] for merge operations through the shared
/// `command-elevator` capability chain.
///
/// # Errors
///
/// Returns [`GitMarshalAuthError`] if configuration, planning, or SecretSpec
/// elevation fails.
pub fn open_merge_elevation(
    workspace_dir: &Path,
    reason: &str,
    quiet: bool,
    cli_sets: &[String],
    merge_profile_from_cli: bool,
) -> Result<ElevatedSession, GitMarshalAuthError> {
    let loaded = load_config_xdg(None, Some(workspace_dir), cli_sets)?;
    let runtime = AuthRuntime::from_config(&loaded.value, merge_profile_from_cli)?;
    let env = collect_auth_env(Some(workspace_dir));
    let req = AuthRequest {
        scope: Scope::Merge,
        reason: Reason::new(reason)?,
    };
    let mut fx = ProcessEffects::new(quiet);
    runtime.open_command_elevation(&req, &env, &mut fx)
}

/// Enforces pre-test merge-elevation preflight when `dry_run` is false by
/// loading and validating YAML config, evaluating [`plan_merge_auth`], and
/// verifying that the resolved SecretSpec manifest exists.
///
/// # Errors
///
/// Returns [`ExecutorError::MissingSecretSpec`] when `dry_run` is false and no
/// valid SecretSpec manifest can be resolved, or [`ExecutorError::Auth`] if
/// configuration is invalid.
pub fn check_merge_auth_preflight(
    workspace_dir: &Path,
    dry_run: bool,
    cli_sets: &[String],
    merge_profile_from_cli: bool,
) -> Result<(), ExecutorError> {
    if dry_run {
        return Ok(());
    }
    let loaded = load_config_xdg(None, Some(workspace_dir), cli_sets)
        .map_err(|err| ExecutorError::Auth(err.to_string()))?;
    let runtime = AuthRuntime::from_config(&loaded.value, merge_profile_from_cli)
        .map_err(|err| ExecutorError::Auth(err.to_string()))?;
    let env = collect_auth_env(Some(workspace_dir));
    validate_merge_auth_preflight(workspace_dir, &runtime, &env, &OsProbe)
}

fn validate_merge_auth_preflight(
    workspace_dir: &Path,
    runtime: &AuthRuntime,
    env: &AuthEnv,
    probe: &dyn Probe,
) -> Result<(), ExecutorError> {
    match plan_merge_auth(runtime, "git-marshal merge preflight", env, probe) {
        Ok(plan) => match plan.mechanism {
            Mechanism::SecretSpecGet { file, .. } | Mechanism::SecretSpecRun { file, .. } => {
                if probe.is_file(&file) {
                    Ok(())
                } else {
                    Err(ExecutorError::MissingSecretSpec(
                        workspace_dir.display().to_string(),
                    ))
                }
            }
            Mechanism::UnixSocketProxy { .. } => Ok(()),
            Mechanism::EnvVar { .. } | Mechanism::Anonymous { .. } => Err(
                ExecutorError::MissingSecretSpec(workspace_dir.display().to_string()),
            ),
        },
        Err(GitMarshalAuthError::Auth(AuthError::NoProvider { .. })) => Err(
            ExecutorError::MissingSecretSpec(workspace_dir.display().to_string()),
        ),
        Err(err) => Err(ExecutorError::Auth(err.to_string())),
    }
}

/// Pure derivation of ordered [`LandingStep`]s from a decided [`MergePlan`].
/// Linked stacks collapse to a single top-of-stack step; standalone PRs and
/// unstacked chains emit one merge-commit step per `PrOutcome::Merges` PR.
#[must_use]
pub fn plan_landing_steps(decided: &MergePlan) -> Vec<LandingStep> {
    let merging_prs: BTreeSet<&PrRef> = decided
        .pull_requests
        .iter()
        .filter(|pr| pr.outcome == PrOutcome::Merges)
        .map(|pr| &pr.pull_request)
        .collect();

    decided
        .units
        .iter()
        .flat_map(|unit| match (unit.kind, unit.stack_id) {
            (UnitKind::LinkedStack, Some(stack_id)) => {
                let top_merging = unit
                    .below_cut
                    .iter()
                    .rev()
                    .find(|pr_ref| merging_prs.contains(pr_ref))
                    .and_then(|pr_ref| {
                        decided
                            .pull_requests
                            .iter()
                            .find(|pr| &pr.pull_request == pr_ref)
                    });
                top_merging
                    .map(|pr| LandingStep {
                        pull_request: pr.pull_request.clone(),
                        expected_head_sha: pr.head_commit.clone(),
                        method: MergeMethod::LinkedStackTop { stack_id },
                    })
                    .into_iter()
                    .collect::<Vec<_>>()
            }
            _ => unit
                .below_cut
                .iter()
                .filter(|pr_ref| merging_prs.contains(pr_ref))
                .filter_map(|pr_ref| {
                    decided
                        .pull_requests
                        .iter()
                        .find(|pr| &pr.pull_request == pr_ref)
                })
                .map(|pr| LandingStep {
                    pull_request: pr.pull_request.clone(),
                    expected_head_sha: pr.head_commit.clone(),
                    method: MergeMethod::MergeCommit,
                })
                .collect::<Vec<_>>(),
        })
        .collect()
}

/// Pure classification of how `step` should be handled given `journal_state`,
/// ensuring pending async merge UUIDs are polled rather than double-submitted.
#[must_use]
pub fn classify_step_action(step: &LandingStep, journal_state: &TrainJournalState) -> StepAction {
    if journal_state
        .completed_merges
        .get(&step.pull_request)
        .copied()
        == Some(true)
    {
        return StepAction::SkipAlreadyCompleted;
    }

    if let Some(uuid) = journal_state.pending_merges.get(&step.pull_request) {
        return StepAction::PollPending {
            merge_uuid: uuid.clone(),
        };
    }

    StepAction::VerifyAndMerge
}

/// Executes all planned landing steps against `edge`, recording pending and
/// completed merges in `journal` and running clean-checkout post-merge sync on
/// every repository that landed at least one PR.
///
/// # Errors
///
/// Returns [`ExecutorError`] on SHA mismatch, merge failure, or journal I/O
/// failure.
pub fn execute_merge_train<E: MergeExecutorEdge>(
    decided: &MergePlan,
    journal_state: &TrainJournalState,
    journal: &mut TrainJournal,
    edge: &mut E,
    now: Timestamp,
) -> Result<ExecutionSummary, ExecutorError> {
    let steps = plan_landing_steps(decided);

    let (merged, pending, skipped) = steps.iter().try_fold(
        (Vec::new(), Vec::new(), Vec::new()),
        |(merged, pending, skipped), step| match classify_step_action(step, journal_state) {
            StepAction::SkipAlreadyCompleted => {
                let next_skipped = skipped
                    .into_iter()
                    .chain(std::iter::once(step.pull_request.clone()))
                    .collect();
                Ok((merged, pending, next_skipped))
            }
            StepAction::PollPending { merge_uuid } => {
                match edge.poll_pending_merge(&step.pull_request, &merge_uuid)? {
                    PendingMergeStatus::Merged => {
                        journal
                            .append(&TrainJournalEvent::MergeCompleted {
                                pull_request: step.pull_request.clone(),
                                merge_uuid,
                                merged: true,
                                detail: None,
                                recorded_at: now,
                            })
                            .map_err(|err| ExecutorError::Journal(err.to_string()))?;
                        let next_merged = merged
                            .into_iter()
                            .chain(std::iter::once(step.pull_request.clone()))
                            .collect();
                        Ok((next_merged, pending, skipped))
                    }
                    PendingMergeStatus::StillPending => {
                        let next_pending = pending
                            .into_iter()
                            .chain(std::iter::once((step.pull_request.clone(), merge_uuid)))
                            .collect();
                        Ok((merged, next_pending, skipped))
                    }
                    PendingMergeStatus::Failed { detail } => {
                        journal
                            .append(&TrainJournalEvent::MergeCompleted {
                                pull_request: step.pull_request.clone(),
                                merge_uuid,
                                merged: false,
                                detail: Some(detail.clone()),
                                recorded_at: now,
                            })
                            .map_err(|err| ExecutorError::Journal(err.to_string()))?;
                        Err(ExecutorError::MergeFailed {
                            pull_request: step.pull_request.clone(),
                            detail,
                        })
                    }
                }
            }
            StepAction::VerifyAndMerge => match edge.live_pr_state(&step.pull_request)? {
                PrState::Merged => {
                    journal
                        .append(&TrainJournalEvent::MergeCompleted {
                            pull_request: step.pull_request.clone(),
                            merge_uuid: "already-merged".to_owned(),
                            merged: true,
                            detail: Some("already merged on GitHub".to_owned()),
                            recorded_at: now,
                        })
                        .map_err(|err| ExecutorError::Journal(err.to_string()))?;
                    let next_skipped = skipped
                        .into_iter()
                        .chain(std::iter::once(step.pull_request.clone()))
                        .collect();
                    Ok((merged, pending, next_skipped))
                }
                PrState::Closed => Err(ExecutorError::PullRequestNotOpen {
                    pull_request: step.pull_request.clone(),
                    state: PrState::Closed,
                }),
                PrState::Open => {
                    let actual_sha = edge.live_head_sha(&step.pull_request)?;
                    if actual_sha != step.expected_head_sha {
                        return Err(ExecutorError::HeadShaMismatch {
                            pull_request: step.pull_request.clone(),
                            expected: step.expected_head_sha.clone(),
                            actual: actual_sha,
                        });
                    }

                    match edge.submit_merge(step)? {
                        MergeSubmitResult::MergedImmediately => {
                            journal
                                .append(&TrainJournalEvent::MergeCompleted {
                                    pull_request: step.pull_request.clone(),
                                    merge_uuid: "immediate".to_owned(),
                                    merged: true,
                                    detail: None,
                                    recorded_at: now,
                                })
                                .map_err(|err| ExecutorError::Journal(err.to_string()))?;
                            let next_merged = merged
                                .into_iter()
                                .chain(std::iter::once(step.pull_request.clone()))
                                .collect();
                            Ok((next_merged, pending, skipped))
                        }
                        MergeSubmitResult::AsyncPending { merge_uuid } => {
                            journal
                                .append(&TrainJournalEvent::MergePending {
                                    pull_request: step.pull_request.clone(),
                                    merge_uuid: merge_uuid.clone(),
                                    recorded_at: now,
                                })
                                .map_err(|err| ExecutorError::Journal(err.to_string()))?;
                            let next_pending = pending
                                .into_iter()
                                .chain(std::iter::once((step.pull_request.clone(), merge_uuid)))
                                .collect();
                            Ok((merged, next_pending, skipped))
                        }
                    }
                }
            },
        },
    )?;

    let merged_repos: BTreeSet<&str> = merged.iter().map(|pr| pr.repository.as_str()).collect();
    let post_merge_syncs: Vec<(String, PostMergeSyncOutcome)> = decided
        .repositories
        .iter()
        .filter(|repo| merged_repos.contains(repo.repository.as_str()))
        .filter_map(|repo| {
            let checkout = repo.checkout.as_deref()?;
            let default_branch = repo.default_branch.as_deref()?;
            Some((
                repo.repository.clone(),
                PathBuf::from(checkout),
                default_branch,
            ))
        })
        .map(|(repo_name, checkout, default_branch)| {
            edge.sync_checkout(&checkout, default_branch)
                .map(|outcome| (repo_name, outcome))
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(ExecutionSummary {
        merged,
        pending,
        skipped,
        post_merge_syncs,
    })
}

/// Outcome of a non-interactive `gh pr merge` invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GhMergeOutcome {
    /// The pull request was `OPEN` and `gh pr merge` succeeded.
    Merged,
    /// The pull request was already `MERGED` before invoking `gh pr merge`.
    AlreadyMerged,
}

/// Pure argument list for a non-interactive `gh pr merge` invocation.
#[must_use]
pub fn gh_pr_merge_args(step: &LandingStep) -> Vec<String> {
    vec![
        "pr".to_owned(),
        "merge".to_owned(),
        step.pull_request.number.to_string(),
        "--repo".to_owned(),
        step.pull_request.repository.clone(),
        "--merge".to_owned(),
        "--match-head-commit".to_owned(),
        step.expected_head_sha.clone(),
    ]
}

/// Builds a non-interactive `gh pr merge` [`Command`] wrapped by an
/// [`ElevatedSession`] with `stdin` bound to [`Stdio::null()`] so `gh` can
/// never block on interactive prompts such as `Delete the branch locally? (y/N)`.
#[must_use]
pub fn build_gh_pr_merge_command(step: &LandingStep, session: &ElevatedSession) -> Command {
    let spec = CommandSpec {
        program: OsString::from("gh"),
        args: gh_pr_merge_args(step)
            .into_iter()
            .map(OsString::from)
            .collect(),
        env: EnvDelta::default(),
        cwd: None,
    };
    let wrapped = session.wrap(spec);
    let mut cmd = command_from_spec(&wrapped);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// Verifies `live_state` is [`PrState::Open`] before invoking `gh pr merge`
/// non-interactively (`stdin` bound to [`Stdio::null()`]) under `session`.
///
/// # Errors
///
/// Returns [`ExecutorError::PullRequestNotOpen`] when `live_state` is
/// [`PrState::Closed`], or [`ExecutorError::MergeFailed`] if `gh` fails to
/// spawn or exits non-zero.
pub fn run_gh_pr_merge(
    step: &LandingStep,
    live_state: PrState,
    session: &ElevatedSession,
) -> Result<GhMergeOutcome, ExecutorError> {
    run_gh_pr_merge_with_command(step, live_state, || {
        build_gh_pr_merge_command(step, session)
    })
}

fn run_gh_pr_merge_with_command(
    step: &LandingStep,
    live_state: PrState,
    make_command: impl FnOnce() -> Command,
) -> Result<GhMergeOutcome, ExecutorError> {
    match live_state {
        PrState::Merged => Ok(GhMergeOutcome::AlreadyMerged),
        PrState::Closed => Err(ExecutorError::PullRequestNotOpen {
            pull_request: step.pull_request.clone(),
            state: PrState::Closed,
        }),
        PrState::Open => {
            let output = make_command()
                .stdin(Stdio::null())
                .output()
                .map_err(|err| ExecutorError::MergeFailed {
                    pull_request: step.pull_request.clone(),
                    detail: err.to_string(),
                })?;
            if output.status.success() {
                Ok(GhMergeOutcome::Merged)
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                let detail = if stderr.is_empty() {
                    format!("gh pr merge exited with {}", output.status)
                } else {
                    stderr
                };
                Err(ExecutorError::MergeFailed {
                    pull_request: step.pull_request.clone(),
                    detail,
                })
            }
        }
    }
}

/// Fetches `origin` in `checkout` and fast-forwards `default_branch` to
/// `origin/<default_branch>` ONLY when the checkout is clean and currently on
/// `default_branch`, leaving dirty or diverged checkouts untouched.
///
/// # Errors
///
/// Returns [`ExecutorError::PostMergeSync`] if `git fetch` or status inspection
/// fails.
pub fn post_merge_sync_checkout(
    checkout: &Path,
    default_branch: &str,
) -> Result<PostMergeSyncOutcome, ExecutorError> {
    let checkout_label = checkout.display().to_string();
    let _ = run_git(checkout, &["fetch", "origin", "--prune"]).map_err(|detail| {
        ExecutorError::PostMergeSync {
            checkout: checkout_label.clone(),
            detail,
        }
    })?;

    let current_branch = run_git(checkout, &["symbolic-ref", "--quiet", "--short", "HEAD"])
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|_| "HEAD".to_owned());

    if current_branch != default_branch {
        return Ok(PostMergeSyncOutcome::SkippedNotOnDefaultBranch { current_branch });
    }

    let status = run_git(checkout, &["status", "--porcelain"]).map_err(|detail| {
        ExecutorError::PostMergeSync {
            checkout: checkout_label.clone(),
            detail,
        }
    })?;
    if !status.trim().is_empty() {
        return Ok(PostMergeSyncOutcome::SkippedDirtyWorkingTree);
    }

    let local_sha = run_git(checkout, &["rev-parse", "HEAD"])
        .map(|s| s.trim().to_owned())
        .map_err(|detail| ExecutorError::PostMergeSync {
            checkout: checkout_label.clone(),
            detail,
        })?;
    let remote_ref = format!("origin/{default_branch}");
    let remote_sha = run_git(checkout, &["rev-parse", &remote_ref])
        .map(|s| s.trim().to_owned())
        .map_err(|detail| ExecutorError::PostMergeSync {
            checkout: checkout_label.clone(),
            detail,
        })?;

    if local_sha == remote_sha {
        return Ok(PostMergeSyncOutcome::AlreadyUpToDate {
            branch: default_branch.to_owned(),
        });
    }

    let is_ancestor = Command::new("git")
        .current_dir(checkout)
        .args(["merge-base", "--is-ancestor", &local_sha, &remote_sha])
        .stdin(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !is_ancestor {
        return Ok(PostMergeSyncOutcome::SkippedNotFastForward);
    }

    let _ = run_git(checkout, &["merge", "--ff-only", &remote_ref]).map_err(|detail| {
        ExecutorError::PostMergeSync {
            checkout: checkout_label,
            detail,
        }
    })?;

    Ok(PostMergeSyncOutcome::FastForwarded {
        branch: default_branch.to_owned(),
        to_sha: remote_sha,
    })
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| err.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::journal::replay_events;
    use crate::merge::plan::model::{PlannedPr, PlannedRepo, PrState, StackInfo, Unit};

    struct FakeEdge {
        live_states: std::collections::BTreeMap<PrRef, PrState>,
        live_shas: std::collections::BTreeMap<PrRef, String>,
        polled: std::collections::BTreeMap<String, PendingMergeStatus>,
        submitted: Vec<PrRef>,
    }

    impl MergeExecutorEdge for FakeEdge {
        fn live_pr_state(&self, pr: &PrRef) -> Result<PrState, ExecutorError> {
            Ok(self.live_states.get(pr).copied().unwrap_or(PrState::Open))
        }

        fn live_head_sha(&self, pr: &PrRef) -> Result<String, ExecutorError> {
            self.live_shas
                .get(pr)
                .cloned()
                .ok_or_else(|| ExecutorError::MergeFailed {
                    pull_request: pr.clone(),
                    detail: "missing sha".to_owned(),
                })
        }

        fn submit_merge(&mut self, step: &LandingStep) -> Result<MergeSubmitResult, ExecutorError> {
            self.submitted.push(step.pull_request.clone());
            Ok(MergeSubmitResult::MergedImmediately)
        }

        fn poll_pending_merge(
            &self,
            _pr: &PrRef,
            merge_uuid: &str,
        ) -> Result<PendingMergeStatus, ExecutorError> {
            Ok(self
                .polled
                .get(merge_uuid)
                .cloned()
                .unwrap_or(PendingMergeStatus::StillPending))
        }

        fn sync_checkout(
            &mut self,
            _checkout: &Path,
            default_branch: &str,
        ) -> Result<PostMergeSyncOutcome, ExecutorError> {
            Ok(PostMergeSyncOutcome::AlreadyUpToDate {
                branch: default_branch.to_owned(),
            })
        }
    }

    #[test]
    fn enforces_secretspec_preflight_only_when_not_dry_run()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        assert!(check_secretspec_preflight(dir.path(), true).is_ok());
        assert!(matches!(
            check_secretspec_preflight(dir.path(), false),
            Err(ExecutorError::MissingSecretSpec(_))
        ));
        std::fs::write(
            dir.path().join("secretspec.toml"),
            "[profiles.pull-request-merge]\n",
        )?;
        assert!(check_secretspec_preflight(dir.path(), false).is_ok());
        Ok(())
    }

    struct FakeProbe {
        files: std::collections::BTreeMap<PathBuf, String>,
    }

    impl Probe for FakeProbe {
        fn read_to_string(&self, path: &Path) -> Option<String> {
            self.files.get(path).cloned()
        }

        fn is_file(&self, path: &Path) -> bool {
            self.files.contains_key(path)
        }

        fn is_socket(&self, _path: &Path) -> bool {
            false
        }

        fn command_on_path(&self, _program: &str) -> bool {
            true
        }
    }

    #[test]
    fn merge_train_auth_separates_read_and_elevated_merge_profiles()
    -> Result<(), Box<dyn std::error::Error>> {
        use git_marshal_core::forge::auth::{GitMarshalConfig, ManifestSource};

        let runtime = AuthRuntime::from_config(&GitMarshalConfig::default(), false)?;
        let home = PathBuf::from("/example/home");
        let user_file = home.join(".config/secretspec/github.toml");
        let probe = FakeProbe {
            files: std::collections::BTreeMap::from([(
                user_file.clone(),
                "[profiles.pull-request-merge]\nGITHUB_TOKEN = {}\n[profiles.custom-merge]\nGITHUB_TOKEN = {}\n"
                    .to_owned(),
            )]),
        };
        let env = AuthEnv {
            vars: std::collections::BTreeMap::from([(
                "GH_TOKEN".to_owned(),
                "read-env-token".to_owned(),
            )]),
            home: Some(home.clone()),
            xdg_config_home: None,
            project_root: None,
        };

        let read_plan = plan_read_auth(&runtime, "git-marshal merge plan", &env, &probe)?;
        assert_eq!(
            read_plan.mechanism,
            Mechanism::EnvVar {
                name: "GH_TOKEN".to_owned()
            }
        );

        let merge_plan = plan_merge_auth(&runtime, "git-marshal merge", &env, &probe)?;
        assert_eq!(
            merge_plan.mechanism,
            Mechanism::SecretSpecGet {
                file: user_file.clone(),
                profile: "pull-request-merge".to_owned(),
                secret: "GITHUB_TOKEN".to_owned(),
                reason: Reason::new("git-marshal merge")?,
                source: ManifestSource::UserDiscovery,
            }
        );

        let mut env_with_profile = env;
        env_with_profile
            .vars
            .insert("SECRETSPEC_PROFILE".to_owned(), "custom-merge".to_owned());
        let env_merge_plan =
            plan_merge_auth(&runtime, "git-marshal merge", &env_with_profile, &probe)?;
        assert_eq!(
            env_merge_plan.mechanism,
            Mechanism::SecretSpecGet {
                file: user_file,
                profile: "custom-merge".to_owned(),
                secret: "GITHUB_TOKEN".to_owned(),
                reason: Reason::new("git-marshal merge")?,
                source: ManifestSource::UserDiscovery,
            }
        );
        Ok(())
    }

    #[test]
    fn merge_auth_preflight_accepts_explicit_secretspec_file()
    -> Result<(), Box<dyn std::error::Error>> {
        use git_marshal_core::forge::auth::{
            APP_NAME, LoadSpec, SHIPPED_DEFAULTS_YAML, load_config_from,
        };

        let dir = tempfile::tempdir()?;
        let explicit_file = dir.path().join("custom-secretspec.toml");
        std::fs::write(
            &explicit_file,
            "[profiles.pull-request-merge]\nGITHUB_TOKEN = {}\n",
        )?;

        let empty_env = std::collections::BTreeMap::new();
        let explicit_set = vec![format!(
            "plugins.secretspec.file={}",
            serde_json::to_string(&explicit_file.display().to_string())?
        )];
        let loaded = load_config_from(&LoadSpec::new(
            APP_NAME,
            SHIPPED_DEFAULTS_YAML,
            &empty_env,
            &explicit_set,
        ))?;
        let runtime = AuthRuntime::from_config(&loaded.value, false)?;
        let env = AuthEnv {
            project_root: Some(dir.path().to_path_buf()),
            ..AuthEnv::default()
        };
        assert!(validate_merge_auth_preflight(dir.path(), &runtime, &env, &OsProbe).is_ok());

        let missing_file = dir.path().join("does-not-exist.toml");
        let missing_set = vec![format!(
            "plugins.secretspec.file={}",
            serde_json::to_string(&missing_file.display().to_string())?
        )];
        let missing_loaded = load_config_from(&LoadSpec::new(
            APP_NAME,
            SHIPPED_DEFAULTS_YAML,
            &empty_env,
            &missing_set,
        ))?;
        let missing_runtime = AuthRuntime::from_config(&missing_loaded.value, false)?;
        assert!(matches!(
            validate_merge_auth_preflight(dir.path(), &missing_runtime, &env, &OsProbe),
            Err(ExecutorError::MissingSecretSpec(_))
        ));
        Ok(())
    }

    #[test]
    fn merge_auth_preflight_rejects_unrelated_secretspec_and_malformed_project_config()
    -> Result<(), Box<dyn std::error::Error>> {
        use git_marshal_core::forge::auth::GitMarshalConfig;

        let dir = tempfile::tempdir()?;
        let runtime = AuthRuntime::from_config(&GitMarshalConfig::default(), false)?;

        // Unrelated project secretspec.toml (omits merge profile / GITHUB_TOKEN) must fail.
        let unrelated_probe = FakeProbe {
            files: std::collections::BTreeMap::from([(
                dir.path().join("secretspec.toml"),
                "[profiles.default]\nDATABASE_URL = {}\n".to_owned(),
            )]),
        };
        let unrelated_env = AuthEnv {
            project_root: Some(dir.path().to_path_buf()),
            ..AuthEnv::default()
        };
        assert!(matches!(
            validate_merge_auth_preflight(dir.path(), &runtime, &unrelated_env, &unrelated_probe),
            Err(ExecutorError::MissingSecretSpec(_))
        ));

        // Auto-discovered user manifest that omits `[profiles.pull-request-merge].GITHUB_TOKEN` must fail.
        let home = PathBuf::from("/example/home");
        let user_manifest = home.join(".config/secretspec/github.toml");
        let missing_merge_probe = FakeProbe {
            files: std::collections::BTreeMap::from([(
                user_manifest,
                "[profiles.default]\nGITHUB_TOKEN = {}\n".to_owned(),
            )]),
        };
        let user_env = AuthEnv {
            home: Some(home),
            ..AuthEnv::default()
        };
        assert!(matches!(
            validate_merge_auth_preflight(dir.path(), &runtime, &user_env, &missing_merge_probe),
            Err(ExecutorError::MissingSecretSpec(_))
        ));

        // Malformed `.git-marshal.yaml` must fail fast with `ExecutorError::Auth` even when
        // `secretspec.toml` exists in the workspace.
        std::fs::write(
            dir.path().join("secretspec.toml"),
            "[profiles.pull-request-merge]\nGITHUB_TOKEN = {}\n",
        )?;
        std::fs::write(dir.path().join(".git-marshal.yaml"), "unknown-key: oops\n")?;
        assert!(matches!(
            check_merge_auth_preflight(dir.path(), false, &[], false),
            Err(ExecutorError::Auth(_))
        ));
        Ok(())
    }

    #[test]
    fn polls_pending_uuid_without_double_submitting_on_resumed_run()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let pr1 = PrRef::parse("nhooey/repo#1")?;
        let pr2 = PrRef::parse("nhooey/repo#2")?;

        let plan = MergePlan {
            owner: "nhooey".to_owned(),
            repositories: vec![PlannedRepo {
                repository: "nhooey/repo".to_owned(),
                default_branch: Some("master".to_owned()),
                default_tip: Some("0000000".to_owned()),
                checkout: None,
                checkout_error: None,
                units: vec![pr1.clone()],
            }],
            units: vec![Unit {
                unit: pr1.clone(),
                kind: UnitKind::LinkedStack,
                repository: "nhooey/repo".to_owned(),
                stack_id: Some(7),
                pull_requests: vec![pr1.clone(), pr2.clone()],
                cut_at: None,
                below_cut: vec![pr1.clone(), pr2.clone()],
            }],
            edges: Vec::new(),
            pull_requests: vec![
                PlannedPr {
                    pull_request: pr1.clone(),
                    repository: "nhooey/repo".to_owned(),
                    number: 1,
                    title: "Bottom".to_owned(),
                    state: PrState::Open,
                    head_branch: "b1".to_owned(),
                    head_commit: "111".to_owned(),
                    base_branch: "master".to_owned(),
                    stack: Some(StackInfo {
                        id: 7,
                        position: 1,
                        size: 2,
                    }),
                    unit: Some(pr1.clone()),
                    gates: Vec::new(),
                    outcome: PrOutcome::Merges,
                    waits_on: Vec::new(),
                },
                PlannedPr {
                    pull_request: pr2.clone(),
                    repository: "nhooey/repo".to_owned(),
                    number: 2,
                    title: "Top".to_owned(),
                    state: PrState::Open,
                    head_branch: "b2".to_owned(),
                    head_commit: "222".to_owned(),
                    base_branch: "b1".to_owned(),
                    stack: Some(StackInfo {
                        id: 7,
                        position: 2,
                        size: 2,
                    }),
                    unit: Some(pr1),
                    gates: Vec::new(),
                    outcome: PrOutcome::Merges,
                    waits_on: Vec::new(),
                },
            ],
            unlisted_pull_requests: Vec::new(),
        };

        let prior = replay_events(&[TrainJournalEvent::MergePending {
            pull_request: pr2.clone(),
            merge_uuid: "stack-uuid-42".to_owned(),
            recorded_at: Timestamp::UNIX_EPOCH,
        }]);

        let mut journal = TrainJournal::new(dir.path().join("journal.jsonl"));
        let mut edge = FakeEdge {
            live_states: std::collections::BTreeMap::new(),
            live_shas: [(pr2.clone(), "222".to_owned())].into_iter().collect(),
            polled: [("stack-uuid-42".to_owned(), PendingMergeStatus::Merged)]
                .into_iter()
                .collect(),
            submitted: Vec::new(),
        };

        let summary = execute_merge_train(
            &plan,
            &prior,
            &mut journal,
            &mut edge,
            Timestamp::UNIX_EPOCH,
        )?;
        assert_eq!(summary.merged, vec![pr2]);
        assert!(edge.submitted.is_empty());
        Ok(())
    }

    #[test]
    fn fast_forwards_clean_default_branch_and_skips_dirty_checkout()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let bare = dir.path().join("remote.git");
        let clone_a = dir.path().join("clone-a");
        let clone_b = dir.path().join("clone-b");

        let git = |cwd: &Path, args: &[&str]| -> Result<(), Box<dyn std::error::Error>> {
            let status = Command::new("git")
                .current_dir(cwd)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .args(args)
                .status()?;
            if !status.success() {
                return Err(format!("git {args:?} failed").into());
            }
            Ok(())
        };

        git(
            dir.path(),
            &[
                "init",
                "--bare",
                "-b",
                "master",
                &bare.display().to_string(),
            ],
        )?;
        git(
            dir.path(),
            &[
                "clone",
                &bare.display().to_string(),
                &clone_a.display().to_string(),
            ],
        )?;
        std::fs::write(clone_a.join("f.txt"), "v1\n")?;
        git(&clone_a, &["add", "f.txt"])?;
        git(&clone_a, &["commit", "-m", "v1"])?;
        git(&clone_a, &["push", "-u", "origin", "master"])?;

        git(
            dir.path(),
            &[
                "clone",
                &bare.display().to_string(),
                &clone_b.display().to_string(),
            ],
        )?;

        // Advance remote from clone_a.
        std::fs::write(clone_a.join("f.txt"), "v2\n")?;
        git(&clone_a, &["add", "f.txt"])?;
        git(&clone_a, &["commit", "-m", "v2"])?;
        git(&clone_a, &["push", "origin", "master"])?;

        // Clean clone_b on master fast-forwards cleanly.
        let clean_outcome = post_merge_sync_checkout(&clone_b, "master")?;
        assert!(matches!(
            clean_outcome,
            PostMergeSyncOutcome::FastForwarded { .. }
        ));

        // Advance remote again, but make clone_b dirty: must be skipped untouched.
        std::fs::write(clone_a.join("f.txt"), "v3\n")?;
        git(&clone_a, &["add", "f.txt"])?;
        git(&clone_a, &["commit", "-m", "v3"])?;
        git(&clone_a, &["push", "origin", "master"])?;
        std::fs::write(clone_b.join("f.txt"), "dirty local edit\n")?;

        let dirty_outcome = post_merge_sync_checkout(&clone_b, "master")?;
        assert_eq!(dirty_outcome, PostMergeSyncOutcome::SkippedDirtyWorkingTree);
        assert_eq!(
            std::fs::read_to_string(clone_b.join("f.txt"))?,
            "dirty local edit\n"
        );
        Ok(())
    }

    fn single_pr_plan(pr: &PrRef, head_sha: &str) -> MergePlan {
        MergePlan {
            owner: "nhooey".to_owned(),
            repositories: vec![PlannedRepo {
                repository: pr.repository.clone(),
                default_branch: Some("master".to_owned()),
                default_tip: Some("0000000".to_owned()),
                checkout: None,
                checkout_error: None,
                units: vec![pr.clone()],
            }],
            units: vec![Unit {
                unit: pr.clone(),
                kind: UnitKind::Single,
                repository: pr.repository.clone(),
                stack_id: None,
                pull_requests: vec![pr.clone()],
                cut_at: None,
                below_cut: vec![pr.clone()],
            }],
            edges: Vec::new(),
            pull_requests: vec![PlannedPr {
                pull_request: pr.clone(),
                repository: pr.repository.clone(),
                number: pr.number,
                title: "Standalone PR".to_owned(),
                state: PrState::Open,
                head_branch: "feature".to_owned(),
                head_commit: head_sha.to_owned(),
                base_branch: "master".to_owned(),
                stack: None,
                unit: Some(pr.clone()),
                gates: Vec::new(),
                outcome: PrOutcome::Merges,
                waits_on: Vec::new(),
            }],
            unlisted_pull_requests: Vec::new(),
        }
    }

    #[test]
    fn verifies_open_state_and_handles_already_merged_and_closed_prs()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let pr_open = PrRef::parse("nhooey/repo#10")?;
        let pr_merged = PrRef::parse("nhooey/repo#11")?;
        let pr_closed = PrRef::parse("nhooey/repo#12")?;

        // OPEN PR proceeds to submit_merge after SHA verification.
        let mut open_journal = TrainJournal::new(dir.path().join("open.jsonl"));
        let mut open_edge = FakeEdge {
            live_states: [(pr_open.clone(), PrState::Open)].into_iter().collect(),
            live_shas: [(pr_open.clone(), "aaa1111".to_owned())]
                .into_iter()
                .collect(),
            polled: std::collections::BTreeMap::new(),
            submitted: Vec::new(),
        };
        let open_summary = execute_merge_train(
            &single_pr_plan(&pr_open, "aaa1111"),
            &TrainJournalState::default(),
            &mut open_journal,
            &mut open_edge,
            Timestamp::UNIX_EPOCH,
        )?;
        assert_eq!(open_summary.merged, vec![pr_open.clone()]);
        assert_eq!(open_edge.submitted, vec![pr_open]);

        // Already MERGED PR skips submit_merge and records completion in journal.
        let mut merged_journal = TrainJournal::new(dir.path().join("merged.jsonl"));
        let mut merged_edge = FakeEdge {
            live_states: [(pr_merged.clone(), PrState::Merged)].into_iter().collect(),
            live_shas: std::collections::BTreeMap::new(),
            polled: std::collections::BTreeMap::new(),
            submitted: Vec::new(),
        };
        let merged_summary = execute_merge_train(
            &single_pr_plan(&pr_merged, "bbb2222"),
            &TrainJournalState::default(),
            &mut merged_journal,
            &mut merged_edge,
            Timestamp::UNIX_EPOCH,
        )?;
        assert!(merged_summary.merged.is_empty());
        assert_eq!(merged_summary.skipped, vec![pr_merged.clone()]);
        assert!(merged_edge.submitted.is_empty());
        let (replayed, _) = merged_journal.load()?;
        assert_eq!(replayed.completed_merges.get(&pr_merged), Some(&true));

        // CLOSED PR fails with PullRequestNotOpen without submitting a merge.
        let mut closed_journal = TrainJournal::new(dir.path().join("closed.jsonl"));
        let mut closed_edge = FakeEdge {
            live_states: [(pr_closed.clone(), PrState::Closed)].into_iter().collect(),
            live_shas: std::collections::BTreeMap::new(),
            polled: std::collections::BTreeMap::new(),
            submitted: Vec::new(),
        };
        let closed_err = execute_merge_train(
            &single_pr_plan(&pr_closed, "ccc3333"),
            &TrainJournalState::default(),
            &mut closed_journal,
            &mut closed_edge,
            Timestamp::UNIX_EPOCH,
        );
        assert!(matches!(
            closed_err,
            Err(ExecutorError::PullRequestNotOpen {
                state: PrState::Closed,
                ..
            })
        ));
        assert!(closed_edge.submitted.is_empty());
        Ok(())
    }

    #[test]
    fn gh_pr_merge_helper_checks_state_and_binds_stdin_to_null()
    -> Result<(), Box<dyn std::error::Error>> {
        let step = LandingStep {
            pull_request: PrRef::parse("nhooey/repo#42")?,
            expected_head_sha: "deadbeef1234".to_owned(),
            method: MergeMethod::MergeCommit,
        };

        assert_eq!(
            gh_pr_merge_args(&step),
            vec![
                "pr",
                "merge",
                "42",
                "--repo",
                "nhooey/repo",
                "--merge",
                "--match-head-commit",
                "deadbeef1234",
            ]
        );

        let session = ElevatedSession::new(
            git_marshal_core::forge::auth::SecretSpecPlugin::ID,
            EnvDelta::default(),
            Vec::new(),
        );
        let cmd = build_gh_pr_merge_command(&step, &session);
        assert_eq!(cmd.get_program(), "gh");

        // Already-merged PR returns AlreadyMerged without spawning any subprocess.
        let merged = run_gh_pr_merge_with_command(&step, PrState::Merged, || {
            Command::new("/example/never-executed")
        })?;
        assert_eq!(merged, GhMergeOutcome::AlreadyMerged);

        // Closed PR fails with PullRequestNotOpen without spawning any subprocess.
        let closed = run_gh_pr_merge_with_command(&step, PrState::Closed, || {
            Command::new("/example/never-executed")
        });
        assert!(matches!(
            closed,
            Err(ExecutorError::PullRequestNotOpen {
                state: PrState::Closed,
                ..
            })
        ));

        // OPEN PR spawns with stdin bound to Stdio::null(), so a child reading
        // stdin (like `Delete the branch locally? (y/N)`) receives immediate EOF
        // instead of hanging.
        let outcome = run_gh_pr_merge_with_command(&step, PrState::Open, || {
            let mut probe = Command::new("sh");
            probe.args(["-c", "if read -r _prompt; then exit 1; else exit 0; fi"]);
            probe
        })?;
        assert_eq!(outcome, GhMergeOutcome::Merged);
        Ok(())
    }
}
