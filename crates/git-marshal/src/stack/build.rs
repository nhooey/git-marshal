//! Offline single-commit stack builder (`git-marshal stack build`) with
//! dedicated `rerere` worktree, commit-message linting, pluggable
//! `--on-lock-file` hook, bisection, and resumable JSONL journaling.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use git_marshal_core::commit::{
    CommitLintPolicy, PublicPrivacyConfig, lint_commit_message, parse_commit_message,
};
use git_marshal_core::journal::{JournalError, JournalFile};
use git_marshal_core::stack::StackError;
use jiff::Timestamp;
use tempfile::TempDir;
use thiserror::Error;

use crate::stack::model::{
    BuiltLayerRecord, PlannedLayer, StackJournalEvent, StackJournalState, StackPlanFile, StackStop,
    StopReason, validate_plan_graph,
};

/// Configuration for `git-marshal stack build`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackBuildConfig {
    /// Optional test command executed at the stack tip and during bisection.
    pub test_command: Option<String>,
    /// Maximum number of test invocations during bisection.
    pub max_tests: usize,
    /// Optional ecosystem-agnostic lock-file reconciliation command.
    pub on_lock_file: Option<String>,
    /// Public-repository privacy policy applied when linting layer commits
    /// (`None` exempts confirmed private repositories).
    pub public_privacy: Option<PublicPrivacyConfig>,
}

impl Default for StackBuildConfig {
    fn default() -> Self {
        Self {
            test_command: None,
            max_tests: 0,
            on_lock_file: None,
            public_privacy: Some(PublicPrivacyConfig::default()),
        }
    }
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
    #[error("I/O error: {0}")]
    Io(String),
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

    let lint_policy = CommitLintPolicy::skill().with_public_privacy(config.public_privacy.clone());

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
/// `rerere` enabled per cherry-pick invocation.
#[derive(Debug)]
pub struct GitStackWorktreeEdge {
    repo_dir: PathBuf,
    _temp_dir: Option<TempDir>,
    worktree_dir: PathBuf,
    task_epoch_ms: u64,
}

impl GitStackWorktreeEdge {
    /// Creates an edge targeting `repo_dir` with a dedicated worktree at
    /// `worktree_dir`.
    #[must_use]
    pub fn new(repo_dir: impl Into<PathBuf>, worktree_dir: impl Into<PathBuf>) -> Self {
        Self {
            repo_dir: repo_dir.into(),
            _temp_dir: None,
            worktree_dir: worktree_dir.into(),
            task_epoch_ms: crate::resource_gate::resolve_run_task_epoch_ms(),
        }
    }

    /// Creates an edge targeting `repo_dir` with an isolated temporary
    /// worktree under the system temporary directory.
    ///
    /// # Errors
    ///
    /// Returns [`StackBuildError::Io`] if the temporary directory cannot be created.
    pub fn new_temp(repo_dir: impl Into<PathBuf>) -> Result<Self, StackBuildError> {
        let temp_dir = tempfile::Builder::new()
            .prefix("git-marshal-stack-")
            .tempdir()
            .map_err(|err| StackBuildError::Io(err.to_string()))?;
        let worktree_dir = temp_dir.path().join("wt");
        Ok(Self {
            repo_dir: repo_dir.into(),
            _temp_dir: Some(temp_dir),
            worktree_dir,
            task_epoch_ms: crate::resource_gate::resolve_run_task_epoch_ms(),
        })
    }

    /// Creates an edge targeting `repo_dir` with an isolated temporary
    /// worktree under `temp_root`.
    ///
    /// # Errors
    ///
    /// Returns [`StackBuildError::Io`] if the temporary directory cannot be created.
    pub fn new_temp_in(
        repo_dir: impl Into<PathBuf>,
        temp_root: &Path,
    ) -> Result<Self, StackBuildError> {
        let temp_dir = tempfile::Builder::new()
            .prefix("git-marshal-stack-")
            .tempdir_in(temp_root)
            .map_err(|err| StackBuildError::Io(err.to_string()))?;
        let worktree_dir = temp_dir.path().join("wt");
        Ok(Self {
            repo_dir: repo_dir.into(),
            _temp_dir: Some(temp_dir),
            worktree_dir,
            task_epoch_ms: crate::resource_gate::resolve_run_task_epoch_ms(),
        })
    }

    /// Returns the path of the dedicated build worktree.
    #[must_use]
    pub fn worktree_dir(&self) -> &Path {
        &self.worktree_dir
    }

    /// Removes the dedicated build worktree from git and disk.
    ///
    /// # Errors
    ///
    /// Returns [`StackBuildError::Git`] if `git worktree remove --force` fails.
    pub fn cleanup(&mut self) -> Result<(), StackBuildError> {
        if self.worktree_dir.exists() {
            let _ = run_git_os(
                &self.repo_dir,
                &[
                    OsStr::new("worktree"),
                    OsStr::new("remove"),
                    OsStr::new("--force"),
                    self.worktree_dir.as_os_str(),
                ],
            )?;
        }
        Ok(())
    }
}

impl Drop for GitStackWorktreeEdge {
    fn drop(&mut self) {
        if self.worktree_dir.exists() {
            let _ = run_git_os(
                &self.repo_dir,
                &[
                    OsStr::new("worktree"),
                    OsStr::new("remove"),
                    OsStr::new("--force"),
                    self.worktree_dir.as_os_str(),
                ],
            );
        }
    }
}

impl StackWorktreeEdge for GitStackWorktreeEdge {
    fn prepare_worktree(&mut self, base_ref: &str) -> Result<String, StackBuildError> {
        self.cleanup()?;
        let _ = run_git_os(
            &self.repo_dir,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--detach"),
                self.worktree_dir.as_os_str(),
                OsStr::new(base_ref),
            ],
        )?;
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
            .args(["-c", "rerere.enabled=true", "cherry-pick", source_ref])
            .output()
            .map_err(|err| StackBuildError::Git {
                command: format!("git -c rerere.enabled=true cherry-pick {source_ref}"),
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
        let has_cherry_pick_head = has_git_ref(&self.worktree_dir, "CHERRY_PICK_HEAD")?;
        if stderr.contains("previous cherry-pick is now empty") {
            if has_cherry_pick_head {
                let _ = run_git(&self.worktree_dir, &["cherry-pick", "--abort"])?;
            }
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

        if !has_cherry_pick_head && files.is_empty() {
            let trimmed_stderr = stderr.trim().to_owned();
            let detail = if trimmed_stderr.is_empty() {
                String::from_utf8_lossy(&output.stdout).trim().to_owned()
            } else {
                trimmed_stderr
            };
            return Err(StackBuildError::Git {
                command: format!("git -c rerere.enabled=true cherry-pick {source_ref}"),
                detail,
            });
        }

        if has_cherry_pick_head {
            let _ = run_git(&self.worktree_dir, &["cherry-pick", "--abort"])?;
        } else {
            let _ = run_git(&self.worktree_dir, &["cherry-pick", "--abort"]);
        }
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
        let status = run_git(
            &self.worktree_dir,
            &["status", "--porcelain", "--untracked-files=no"],
        )?;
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
        let status = crate::resource_gate::build_test_command_with_epoch(
            command,
            &self.worktree_dir,
            None,
            self.task_epoch_ms,
        )
        .status()
        .map_err(|err| StackBuildError::HookSpawn(err.to_string()))?;
        Ok(status.success())
    }
}

fn has_git_ref(dir: &Path, git_ref: &str) -> Result<bool, StackBuildError> {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "-q", "--verify", git_ref])
        .output()
        .map_err(|err| StackBuildError::Git {
            command: format!("git rev-parse -q --verify {git_ref}"),
            detail: err.to_string(),
        })?;
    Ok(output.status.success())
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String, StackBuildError> {
    let os_args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    run_git_os(dir, &os_args)
}

fn run_git_os(dir: &Path, args: &[&OsStr]) -> Result<String, StackBuildError> {
    let display_cmd = args
        .iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|err| StackBuildError::Git {
            command: format!("git {display_cmd}"),
            detail: err.to_string(),
        })?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(StackBuildError::Git {
            command: format!("git {display_cmd}"),
            detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_real_git_repo(dir: &Path) -> Result<String, Box<dyn std::error::Error>> {
        let _ = run_git(dir, &["init", "-b", "master"])?;
        let _ = run_git(dir, &["config", "user.name", "git-marshal-test"])?;
        let _ = run_git(dir, &["config", "user.email", "test@local"])?;
        std::fs::write(dir.join("tracked.txt"), "initial\n")?;
        let _ = run_git(dir, &["add", "tracked.txt"])?;
        let _ = run_git(dir, &["commit", "-m", "chore: initial commit"])?;
        let sha = run_git(dir, &["rev-parse", "HEAD"])?;
        Ok(sha.trim().to_owned())
    }

    #[test]
    fn git_stack_worktree_edge_isolates_repos_and_cleans_up_on_drop()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo_a = tempfile::tempdir()?;
        let repo_b = tempfile::tempdir()?;
        let temp_root = tempfile::tempdir()?;
        let base_a = init_real_git_repo(repo_a.path())?;
        let base_b = init_real_git_repo(repo_b.path())?;

        {
            let mut edge_a = GitStackWorktreeEdge::new_temp_in(repo_a.path(), temp_root.path())?;
            let mut edge_b = GitStackWorktreeEdge::new_temp_in(repo_b.path(), temp_root.path())?;
            assert_ne!(edge_a.worktree_dir(), edge_b.worktree_dir());

            let oid_a = edge_a.prepare_worktree("master")?;
            let oid_b = edge_b.prepare_worktree("master")?;
            assert_eq!(oid_a, base_a);
            assert_eq!(oid_b, base_b);
            assert!(edge_a.worktree_dir().exists());
            assert!(edge_b.worktree_dir().exists());
            // Drop both edges without explicit cleanup().
        }

        for repo in [repo_a.path(), repo_b.path()] {
            let worktrees = run_git(repo, &["worktree", "list", "--porcelain"])?;
            let count = worktrees
                .lines()
                .filter(|line| line.starts_with("worktree "))
                .count();
            assert_eq!(count, 1, "expected only main worktree after drop");
        }
        Ok(())
    }

    #[test]
    fn git_stack_worktree_edge_invalid_ref_errors_without_mutating_rerere_config()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = tempfile::tempdir()?;
        let temp_root = tempfile::tempdir()?;
        let _ = init_real_git_repo(repo.path())?;

        let mut edge = GitStackWorktreeEdge::new_temp_in(repo.path(), temp_root.path())?;
        let _ = edge.prepare_worktree("master")?;

        // Main repo's .git/config must not have rerere.enabled mutated.
        let rerere_cfg = Command::new("git")
            .current_dir(repo.path())
            .args(["config", "--local", "--get", "rerere.enabled"])
            .output()?;
        assert!(
            !rerere_cfg.status.success(),
            "prepare_worktree must not mutate local rerere.enabled"
        );

        // Invalid ref must return Err(StackBuildError::Git), not Ok(Conflict).
        let err = edge.cherry_pick_single("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
        assert!(
            matches!(err, Err(StackBuildError::Git { .. })),
            "expected Git error for invalid ref, got {err:?}"
        );

        edge.cleanup()?;
        Ok(())
    }

    #[test]
    fn git_stack_worktree_edge_on_lock_file_ignores_untracked_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = tempfile::tempdir()?;
        let temp_root = tempfile::tempdir()?;
        let base_sha = init_real_git_repo(repo.path())?;

        let mut edge = GitStackWorktreeEdge::new_temp_in(repo.path(), temp_root.path())?;
        let _ = edge.prepare_worktree("master")?;

        // Hook creates only an untracked file -> commit must not be amended.
        let oid_after_untracked = edge
            .run_on_lock_file("echo scratch > untracked.tmp")?
            .map_err(|msg| format!("unexpected hook error: {msg}"))?;
        assert_eq!(oid_after_untracked, base_sha);

        // Hook modifies a tracked file -> commit IS amended with the new content.
        let oid_after_tracked = edge
            .run_on_lock_file("echo updated > tracked.txt")?
            .map_err(|msg| format!("unexpected hook error: {msg}"))?;
        assert_ne!(oid_after_tracked, base_sha);

        edge.cleanup()?;
        Ok(())
    }
}
