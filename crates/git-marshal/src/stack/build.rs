//! Offline single-commit stack builder (`git-marshal stack build`) with
//! dedicated `rerere` worktree, commit-message linting, pluggable
//! `--on-lock-file` hook, bisection, and resumable JSONL journaling.

use std::path::{Path, PathBuf};
use std::process::Command;

use git_marshal_core::commit::{CommitLintPolicy, lint_commit_message, parse_commit_message};
use git_marshal_core::journal::{JournalError, JournalFile};
use git_marshal_core::stack::StackError;
use jiff::Timestamp;
use thiserror::Error;

use crate::stack::model::{
    BuiltLayerRecord, PlannedLayer, StackJournalEvent, StackJournalState, StackPlanFile, StackStop,
    StopReason, validate_plan_graph,
};

/// Configuration for `git-marshal stack build`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StackBuildConfig {
    /// Optional test command executed at the stack tip and during bisection.
    pub test_command: Option<String>,
    /// Maximum number of test invocations during bisection.
    pub max_tests: usize,
    /// Optional ecosystem-agnostic lock-file reconciliation command.
    pub on_lock_file: Option<String>,
}

/// Outcome of cherry-picking a single layer commit onto the stack worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CherryPickOutcome {
    Applied { commit_oid: String, message: String },
    Conflict { files: Vec<String> },
    Empty,
}

/// Outcome of running `git-marshal stack build`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StackBuildOutcome {
    Built { layers: Vec<BuiltLayerRecord> },
    Stopped(StackStop),
}

/// Non-recoverable errors during stack building.
#[derive(Debug, Error)]
pub enum StackBuildError {
    #[error(transparent)]
    InvalidPlan(#[from] StackError),
    #[error(transparent)]
    Journal(#[from] JournalError),
    #[error("git command `{command}` failed: {detail}")]
    Git { command: String, detail: String },
    #[error("hook command failed to spawn: {0}")]
    HookSpawn(String),
}

/// Effect trait isolating worktree git operations, `rerere`, lock-file hooks,
/// and test execution from the pure stack build state machine.
pub trait StackWorktreeEdge {
    /// Creates or resets the dedicated build worktree at `base_ref` with
    /// `rerere.enabled = true`, returning the resolved base commit OID.
    ///
    /// # Errors
    ///
    /// Returns [`StackBuildError::Git`] on worktree failure.
    fn prepare_worktree(&mut self, base_ref: &str) -> Result<String, StackBuildError>;

    /// Counts commits in `base_ref..source_ref` and reports whether any commit
    /// in the range is a merge commit (`parents > 1`).
    ///
    /// # Errors
    ///
    /// Returns [`StackBuildError::Git`] if revisions cannot be inspected.
    fn inspect_source_range(
        &self,
        base_ref: &str,
        source_ref: &str,
    ) -> Result<(usize, bool), StackBuildError>;

    /// Cherry-picks `source_ref` onto the current worktree `HEAD`.
    ///
    /// # Errors
    ///
    /// Returns [`StackBuildError::Git`] on unexpected git failure.
    fn cherry_pick_single(
        &mut self,
        source_ref: &str,
    ) -> Result<CherryPickOutcome, StackBuildError>;

    /// Runs a layer's regenerate command in the worktree, returning
    /// `Ok(Ok((commit_oid, message)))` on success or `Ok(Err(detail))` on a
    /// recoverable regenerate stop.
    ///
    /// # Errors
    ///
    /// Returns [`StackBuildError::HookSpawn`] if the shell cannot be spawned.
    fn run_regenerate(
        &mut self,
        command: &str,
    ) -> Result<Result<(String, String), String>, StackBuildError>;

    /// Runs the pluggable `--on-lock-file <command>` hook in the worktree,
    /// returning `Ok(Ok(commit_oid))` on success (amending the layer commit if
    /// lock files changed) or `Ok(Err(detail))` on a recoverable lock stop.
    ///
    /// # Errors
    ///
    /// Returns [`StackBuildError::HookSpawn`] if the shell cannot be spawned.
    fn run_on_lock_file(
        &mut self,
        command: &str,
    ) -> Result<Result<String, String>, StackBuildError>;

    /// Points `branch` at `commit_oid`.
    ///
    /// # Errors
    ///
    /// Returns [`StackBuildError::Git`] on ref update failure.
    fn update_branch(&mut self, branch: &str, commit_oid: &str) -> Result<(), StackBuildError>;

    /// Checks out `commit_oid` detached in the worktree (used during
    /// bisection).
    ///
    /// # Errors
    ///
    /// Returns [`StackBuildError::Git`] on checkout failure.
    fn checkout_detached(&mut self, commit_oid: &str) -> Result<(), StackBuildError>;

    /// Runs `command` in the worktree, returning `true` when it exits 0.
    ///
    /// # Errors
    ///
    /// Returns [`StackBuildError::HookSpawn`] if the shell cannot be spawned.
    fn run_test_command(&self, command: &str) -> Result<bool, StackBuildError>;
}

/// Pure binary search over built layers `(layer_id, commit_oid)` bounded by
/// `max_tests`, returning the first failing layer ID when found.
///
/// # Errors
///
/// Propagates any [`StackBuildError`] from `test_oid`.
pub fn bisect_first_failing_layer<F>(
    layers: &[(String, String)],
    max_tests: usize,
    test_oid: &mut F,
) -> Result<Option<String>, StackBuildError>
where
    F: FnMut(&str) -> Result<bool, StackBuildError>,
{
    if layers.is_empty() {
        return Ok(None);
    }
    if layers.len() == 1 || max_tests == 0 {
        return Ok(Some(layers[0].0.clone()));
    }

    bisect_range(layers, 0, layers.len() - 1, max_tests, test_oid)
}

fn bisect_range<F>(
    layers: &[(String, String)],
    lo: usize,
    hi: usize,
    remaining_budget: usize,
    test_oid: &mut F,
) -> Result<Option<String>, StackBuildError>
where
    F: FnMut(&str) -> Result<bool, StackBuildError>,
{
    if lo >= hi || remaining_budget == 0 {
        return Ok(Some(layers[lo].0.clone()));
    }
    let mid = lo + (hi - lo) / 2;
    let passed = test_oid(&layers[mid].1)?;
    if passed {
        bisect_range(layers, mid + 1, hi, remaining_budget - 1, test_oid)
    } else {
        bisect_range(layers, lo, mid, remaining_budget - 1, test_oid)
    }
}

/// Builds a single-commit stack offline from `plan`, resuming from
/// `prior_state`, linting every built layer's commit message with
/// `git-marshal-core`, running optional `--on-lock-file` hooks, and bisecting
/// test failures within `config.max_tests`.
///
/// # Errors
///
/// Returns [`StackBuildError`] on invalid plan structure or non-recoverable
/// git/journal errors. Recoverable stops return
/// `Ok(StackBuildOutcome::Stopped(_))`.
pub fn build_stack<E: StackWorktreeEdge>(
    plan: &StackPlanFile,
    prior_state: &StackJournalState,
    journal: &mut JournalFile<StackJournalEvent>,
    edge: &mut E,
    config: &StackBuildConfig,
    now: Timestamp,
) -> Result<StackBuildOutcome, StackBuildError> {
    let _ = validate_plan_graph(plan)?;
    let base_oid = edge.prepare_worktree(&plan.base_branch)?;

    if prior_state.base_oid.is_none() {
        journal.append(&StackJournalEvent::RunStarted {
            base_branch: plan.base_branch.clone(),
            base_oid: base_oid.clone(),
            recorded_at: now,
        })?;
    }

    let lint_policy = CommitLintPolicy::default();

    enum FoldBreak {
        Error(StackBuildError),
        Stop(StackStop),
    }

    let built_or_stopped = plan.layers.iter().try_fold(
        (Vec::<BuiltLayerRecord>::new(), plan.base_branch.clone()),
        |(built, prev_ref), layer| {
            // Resume: skip already-built layers by checking out their recorded OID.
            if let Some(existing) = prior_state.built_layers.get(&layer.id) {
                edge.checkout_detached(&existing.commit_oid)
                    .map_err(FoldBreak::Error)?;
                let next_built = built
                    .into_iter()
                    .chain(std::iter::once(existing.clone()))
                    .collect();
                return Ok((next_built, layer.branch.clone()));
            }

            match build_one_layer(layer, &prev_ref, edge, config, &lint_policy)
                .map_err(FoldBreak::Error)?
            {
                Ok(record) => {
                    journal
                        .append(&StackJournalEvent::LayerBuilt {
                            layer_id: record.layer_id.clone(),
                            branch: record.branch.clone(),
                            commit_oid: record.commit_oid.clone(),
                            subject: record.subject.clone(),
                            recorded_at: now,
                        })
                        .map_err(|err| FoldBreak::Error(StackBuildError::Journal(err)))?;
                    let next_built = built.into_iter().chain(std::iter::once(record)).collect();
                    Ok((next_built, layer.branch.clone()))
                }
                Err(stop) => {
                    journal
                        .append(&StackJournalEvent::Stopped {
                            layer_id: stop.layer_id.clone(),
                            reason: stop.reason,
                            detail: stop.detail.clone(),
                            recorded_at: now,
                        })
                        .map_err(|err| FoldBreak::Error(StackBuildError::Journal(err)))?;
                    Err(FoldBreak::Stop(stop))
                }
            }
        },
    );

    let (built_layers, _) = match built_or_stopped {
        Ok(done) => done,
        Err(FoldBreak::Stop(stop)) => return Ok(StackBuildOutcome::Stopped(stop)),
        Err(FoldBreak::Error(err)) => return Err(err),
    };

    if let Some(test_cmd) = &config.test_command
        && let Some(tip) = built_layers.last()
    {
        edge.checkout_detached(&tip.commit_oid)?;
        let tip_passed = edge.run_test_command(test_cmd)?;
        if !tip_passed {
            let pairs: Vec<(String, String)> = built_layers
                .iter()
                .map(|r| (r.layer_id.clone(), r.commit_oid.clone()))
                .collect();
            let remaining = config.max_tests.saturating_sub(1);
            let failing_id = bisect_first_failing_layer(&pairs, remaining, &mut |oid| {
                edge.checkout_detached(oid)?;
                edge.run_test_command(test_cmd)
            })?
            .unwrap_or_else(|| tip.layer_id.clone());

            let stop = StackStop {
                layer_id: failing_id,
                reason: StopReason::Test,
                detail: format!("test command `{test_cmd}` failed"),
            };
            journal.append(&StackJournalEvent::Stopped {
                layer_id: stop.layer_id.clone(),
                reason: stop.reason,
                detail: stop.detail.clone(),
                recorded_at: now,
            })?;
            return Ok(StackBuildOutcome::Stopped(stop));
        }
    }

    Ok(StackBuildOutcome::Built {
        layers: built_layers,
    })
}

fn build_one_layer<E: StackWorktreeEdge>(
    layer: &PlannedLayer,
    prev_ref: &str,
    edge: &mut E,
    config: &StackBuildConfig,
    lint_policy: &CommitLintPolicy,
) -> Result<Result<BuiltLayerRecord, StackStop>, StackBuildError> {
    let (commit_oid, message) = if let Some(regen_cmd) = &layer.regenerate {
        match edge.run_regenerate(regen_cmd)? {
            Ok(pair) => pair,
            Err(detail) => {
                return Ok(Err(StackStop {
                    layer_id: layer.id.clone(),
                    reason: StopReason::Regenerate,
                    detail,
                }));
            }
        }
    } else {
        let (count, has_merge) = edge.inspect_source_range(prev_ref, &layer.source_ref)?;
        if has_merge {
            return Ok(Err(StackStop {
                layer_id: layer.id.clone(),
                reason: StopReason::MergeHead,
                detail: format!("`{}` contains a merge commit", layer.source_ref),
            }));
        }
        if count == 0 {
            return Ok(Err(StackStop {
                layer_id: layer.id.clone(),
                reason: StopReason::Empty,
                detail: format!("`{}` has no commits over `{prev_ref}`", layer.source_ref),
            }));
        }
        if count > 1 {
            return Ok(Err(StackStop {
                layer_id: layer.id.clone(),
                reason: StopReason::SeveralCommits,
                detail: format!(
                    "`{}` has {count} commits; squash to one commit first",
                    layer.source_ref
                ),
            }));
        }

        match edge.cherry_pick_single(&layer.source_ref)? {
            CherryPickOutcome::Applied {
                commit_oid,
                message,
            } => (commit_oid, message),
            CherryPickOutcome::Conflict { files } => {
                return Ok(Err(StackStop {
                    layer_id: layer.id.clone(),
                    reason: StopReason::Conflict,
                    detail: format!("merge conflict in: {}", files.join(", ")),
                }));
            }
            CherryPickOutcome::Empty => {
                return Ok(Err(StackStop {
                    layer_id: layer.id.clone(),
                    reason: StopReason::Empty,
                    detail: "cherry-pick produced an empty commit".to_owned(),
                }));
            }
        }
    };

    let final_oid = if let Some(lock_cmd) = &config.on_lock_file {
        match edge.run_on_lock_file(lock_cmd)? {
            Ok(oid) => oid,
            Err(detail) => {
                return Ok(Err(StackStop {
                    layer_id: layer.id.clone(),
                    reason: StopReason::Lock,
                    detail,
                }));
            }
        }
    } else {
        commit_oid
    };

    let violations = lint_commit_message(&message, lint_policy);
    if !violations.is_empty() {
        return Ok(Err(StackStop {
            layer_id: layer.id.clone(),
            reason: StopReason::Message,
            detail: format!("{} commit-message lint violation(s)", violations.len()),
        }));
    }

    edge.update_branch(&layer.branch, &final_oid)?;
    let subject = parse_commit_message(&message).subject;

    Ok(Ok(BuiltLayerRecord {
        layer_id: layer.id.clone(),
        branch: layer.branch.clone(),
        commit_oid: final_oid,
        subject,
    }))
}

/// Real [`StackWorktreeEdge`] operating in a dedicated git worktree with
/// `rerere` enabled.
#[derive(Debug, Clone)]
pub struct GitStackWorktreeEdge {
    repo_dir: PathBuf,
    worktree_dir: PathBuf,
}

impl GitStackWorktreeEdge {
    /// Creates an edge targeting `repo_dir` with a dedicated worktree at
    /// `worktree_dir`.
    #[must_use]
    pub fn new(repo_dir: impl Into<PathBuf>, worktree_dir: impl Into<PathBuf>) -> Self {
        Self {
            repo_dir: repo_dir.into(),
            worktree_dir: worktree_dir.into(),
        }
    }
}

impl StackWorktreeEdge for GitStackWorktreeEdge {
    fn prepare_worktree(&mut self, base_ref: &str) -> Result<String, StackBuildError> {
        if self.worktree_dir.exists() {
            let _ = run_git(
                &self.repo_dir,
                &[
                    "worktree",
                    "remove",
                    "--force",
                    &self.worktree_dir.display().to_string(),
                ],
            );
        }
        let _ = run_git(
            &self.repo_dir,
            &[
                "worktree",
                "add",
                "--detach",
                &self.worktree_dir.display().to_string(),
                base_ref,
            ],
        )?;
        let _ = run_git(&self.worktree_dir, &["config", "rerere.enabled", "true"])?;
        let oid = run_git(&self.worktree_dir, &["rev-parse", "HEAD"])?;
        Ok(oid.trim().to_owned())
    }

    fn inspect_source_range(
        &self,
        base_ref: &str,
        source_ref: &str,
    ) -> Result<(usize, bool), StackBuildError> {
        let range = format!("{base_ref}..{source_ref}");
        let rev_list = run_git(&self.repo_dir, &["rev-list", "--parents", &range])?;
        let lines: Vec<&str> = rev_list.lines().filter(|l| !l.trim().is_empty()).collect();
        let has_merge = lines.iter().any(|line| line.split_whitespace().count() > 2);
        Ok((lines.len(), has_merge))
    }

    fn cherry_pick_single(
        &mut self,
        source_ref: &str,
    ) -> Result<CherryPickOutcome, StackBuildError> {
        let output = Command::new("git")
            .current_dir(&self.worktree_dir)
            .args(["cherry-pick", source_ref])
            .output()
            .map_err(|err| StackBuildError::Git {
                command: format!("git cherry-pick {source_ref}"),
                detail: err.to_string(),
            })?;

        if output.status.success() {
            let oid = run_git(&self.worktree_dir, &["rev-parse", "HEAD"])?;
            let message = run_git(&self.worktree_dir, &["log", "-1", "--format=%B"])?;
            return Ok(CherryPickOutcome::Applied {
                commit_oid: oid.trim().to_owned(),
                message,
            });
        }

        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("previous cherry-pick is now empty") {
            let _ = run_git(&self.worktree_dir, &["cherry-pick", "--abort"]);
            return Ok(CherryPickOutcome::Empty);
        }

        let unmerged = run_git(
            &self.worktree_dir,
            &["diff", "--name-only", "--diff-filter=U"],
        )
        .unwrap_or_default();
        let files: Vec<String> = unmerged
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect();
        let _ = run_git(&self.worktree_dir, &["cherry-pick", "--abort"]);
        Ok(CherryPickOutcome::Conflict { files })
    }

    fn run_regenerate(
        &mut self,
        command: &str,
    ) -> Result<Result<(String, String), String>, StackBuildError> {
        let output = Command::new("sh")
            .current_dir(&self.worktree_dir)
            .args(["-c", command])
            .output()
            .map_err(|err| StackBuildError::HookSpawn(err.to_string()))?;

        if !output.status.success() {
            return Ok(Err(String::from_utf8_lossy(&output.stderr)
                .trim()
                .to_owned()));
        }
        let oid = run_git(&self.worktree_dir, &["rev-parse", "HEAD"])?;
        let message = run_git(&self.worktree_dir, &["log", "-1", "--format=%B"])?;
        Ok(Ok((oid.trim().to_owned(), message)))
    }

    fn run_on_lock_file(
        &mut self,
        command: &str,
    ) -> Result<Result<String, String>, StackBuildError> {
        let output = Command::new("sh")
            .current_dir(&self.worktree_dir)
            .args(["-c", command])
            .output()
            .map_err(|err| StackBuildError::HookSpawn(err.to_string()))?;

        if !output.status.success() {
            return Ok(Err(String::from_utf8_lossy(&output.stderr)
                .trim()
                .to_owned()));
        }
        let status = run_git(&self.worktree_dir, &["status", "--porcelain"])?;
        if !status.trim().is_empty() {
            let _ = run_git(&self.worktree_dir, &["add", "-u"])?;
            let _ = run_git(&self.worktree_dir, &["commit", "--amend", "--no-edit"])?;
        }
        let oid = run_git(&self.worktree_dir, &["rev-parse", "HEAD"])?;
        Ok(Ok(oid.trim().to_owned()))
    }

    fn update_branch(&mut self, branch: &str, commit_oid: &str) -> Result<(), StackBuildError> {
        let _ = run_git(
            &self.repo_dir,
            &["update-ref", &format!("refs/heads/{branch}"), commit_oid],
        )?;
        Ok(())
    }

    fn checkout_detached(&mut self, commit_oid: &str) -> Result<(), StackBuildError> {
        let _ = run_git(&self.worktree_dir, &["checkout", "--detach", commit_oid])?;
        Ok(())
    }

    fn run_test_command(&self, command: &str) -> Result<bool, StackBuildError> {
        let status = Command::new("sh")
            .current_dir(&self.worktree_dir)
            .args(["-c", command])
            .status()
            .map_err(|err| StackBuildError::HookSpawn(err.to_string()))?;
        Ok(status.success())
    }
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String, StackBuildError> {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|err| StackBuildError::Git {
            command: format!("git {}", args.join(" ")),
            detail: err.to_string(),
        })?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(StackBuildError::Git {
            command: format!("git {}", args.join(" ")),
            detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}
