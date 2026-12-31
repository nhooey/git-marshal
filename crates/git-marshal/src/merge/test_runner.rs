//! Throwaway-branch combined test runner with conflict exclusion and bisection.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;
use thiserror::Error;

use crate::merge::plan::model::{
    ConflictEntry, MergePlan, PlannedPr, PlannedRepo, PrOutcome, PrRef, RepoTestResult,
    RepoTestStatus, TestResults, TestedHead, Unit, UnitFailure,
};

/// Step name emitted while preparing the throwaway branch and merging candidate units.
pub const STEP_MERGE_CANDIDATES: &str = "merge-candidates";

/// Step name emitted while running the combined repository test command.
pub const STEP_TEST: &str = "test";

/// Step name emitted while bisecting a failing combined test result.
pub const STEP_BISECT: &str = "bisect";

/// Step name emitted once a repository finishes combined testing.
pub const STEP_COMPLETE: &str = "complete";

/// Progress update emitted during multi-repository combined testing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestProgress<'a> {
    /// Active repository slug (`owner/repo`).
    pub repo: &'a str,
    /// Active step name (`"merge-candidates"`, `"test"`, `"bisect"`, or `"complete"`).
    pub step: &'a str,
    /// Number of testable repositories completed so far.
    pub completed: usize,
    /// Total number of testable repositories in the run.
    pub total: usize,
}

/// Configuration for running combined repository tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestRunnerConfig {
    /// Shell command executed to test each combined repository tree.
    pub test_command: String,
    /// Upper bound on total test invocations during bisection.
    pub max_tests: usize,
    /// Caller's original `PATH` preserved when invoking `test_command`.
    pub caller_path: Option<String>,
}

/// Outcome of attempting to merge one commit onto the throwaway branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeTrialOutcome {
    Merged { commit: String },
    Conflicted { files: Vec<String> },
}

/// Result of bisecting a failing combination of units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BisectOutcome {
    pub failing_units: Vec<UnitFailure>,
    pub tests_run: usize,
    pub budget_exhausted: bool,
}

/// Errors produced by the combined test runner.
#[derive(Debug, Error)]
pub enum TestRunnerError {
    #[error("repository `{0}` has no local checkout")]
    MissingCheckout(String),
    #[error("git command `{command}` failed: {detail}")]
    GitCommand { command: String, detail: String },
    #[error("test command failed to spawn: {0}")]
    TestSpawn(String),
    #[error("I/O error: {0}")]
    Io(String),
}

/// Effect trait isolating git worktree mutations and test-command execution
/// from the pure combined-test and bisection algorithms.
pub trait RepoTestWorkspace {
    /// Resets/creates a fresh throwaway branch at `base_ref` and returns its
    /// starting commit SHA.
    ///
    /// # Errors
    ///
    /// Returns [`TestRunnerError`] if the throwaway branch cannot be prepared.
    fn reset_throwaway(&mut self, base_ref: &str) -> Result<String, TestRunnerError>;

    /// Resets the throwaway worktree `HEAD` and working tree back to `commit`
    /// (for example, rolling back a partially merged multi-PR unit after a
    /// later PR in the unit conflicts).
    ///
    /// # Errors
    ///
    /// Returns [`TestRunnerError`] if the reset fails.
    fn reset_to_commit(&mut self, commit: &str) -> Result<(), TestRunnerError>;

    /// Attempts to merge `commit` into the throwaway branch, aborting the merge
    /// cleanly on conflict and returning sorted conflicting file paths.
    ///
    /// # Errors
    ///
    /// Returns [`TestRunnerError`] on unexpected git failure.
    fn try_merge_commit(&mut self, commit: &str) -> Result<MergeTrialOutcome, TestRunnerError>;

    /// Runs `command` in the throwaway worktree with `caller_path` preserved,
    /// returning `true` when the command exits 0.
    ///
    /// # Errors
    ///
    /// Returns [`TestRunnerError::TestSpawn`] if the shell cannot be spawned.
    fn run_test_command(
        &self,
        command: &str,
        caller_path: Option<&str>,
    ) -> Result<bool, TestRunnerError>;

    /// Removes the throwaway worktree and branch.
    ///
    /// # Errors
    ///
    /// Returns [`TestRunnerError`] if cleanup fails.
    fn cleanup(&mut self) -> Result<(), TestRunnerError>;
}

/// Pure binary split of `units` into left and right halves for bisection.
#[must_use]
pub fn split_for_bisect(units: &[PrRef]) -> (Vec<PrRef>, Vec<PrRef>) {
    let mid = units.len() / 2;
    (units[..mid].to_vec(), units[mid..].to_vec())
}

/// Pure budget-bounded bisection that isolates failing units from a failing
/// combination, calling `test_subset` (`true` = pass, `false` = fail) at most
/// `max_tests` times.
///
/// # Errors
///
/// Propagates any [`TestRunnerError`] returned by `test_subset`.
pub fn bisect_failing_units<F>(
    units: &[PrRef],
    max_tests: usize,
    test_subset: &mut F,
) -> Result<BisectOutcome, TestRunnerError>
where
    F: FnMut(&[PrRef]) -> Result<bool, TestRunnerError>,
{
    if units.is_empty() {
        return Ok(BisectOutcome {
            failing_units: Vec::new(),
            tests_run: 0,
            budget_exhausted: false,
        });
    }

    if units.len() == 1 {
        return Ok(BisectOutcome {
            failing_units: vec![UnitFailure {
                unit: units[0].clone(),
                reason: Some("sole unit in failing combination".to_owned()),
            }],
            tests_run: 0,
            budget_exhausted: false,
        });
    }

    bisect_recursive(units, max_tests, 0, test_subset)
}

fn bisect_recursive<F>(
    units: &[PrRef],
    budget: usize,
    tests_so_far: usize,
    test_subset: &mut F,
) -> Result<BisectOutcome, TestRunnerError>
where
    F: FnMut(&[PrRef]) -> Result<bool, TestRunnerError>,
{
    if units.len() == 1 {
        return Ok(BisectOutcome {
            failing_units: vec![UnitFailure {
                unit: units[0].clone(),
                reason: Some("isolated by combined-test bisection".to_owned()),
            }],
            tests_run: tests_so_far,
            budget_exhausted: false,
        });
    }

    if tests_so_far >= budget {
        return Ok(BisectOutcome {
            failing_units: budget_exhausted_failures(units),
            tests_run: tests_so_far,
            budget_exhausted: true,
        });
    }

    let (left, right) = split_for_bisect(units);
    let left_passed = test_subset(&left)?;
    let after_left = tests_so_far + 1;

    if !left_passed {
        return bisect_recursive(&left, budget, after_left, test_subset);
    }

    if after_left >= budget {
        return Ok(BisectOutcome {
            failing_units: budget_exhausted_failures(units),
            tests_run: after_left,
            budget_exhausted: true,
        });
    }

    let right_passed = test_subset(&right)?;
    let after_right = after_left + 1;

    if !right_passed {
        return bisect_recursive(&right, budget, after_right, test_subset);
    }

    // Both halves pass independently -> interaction failure across units.
    Ok(BisectOutcome {
        failing_units: units
            .iter()
            .map(|unit| UnitFailure {
                unit: unit.clone(),
                reason: Some("interaction failure between passing halves".to_owned()),
            })
            .collect(),
        tests_run: after_right,
        budget_exhausted: false,
    })
}

/// Runs combined testing for a single repository over `workspace`, merging
/// ready units in plan order onto a throwaway branch, excluding conflicts, and
/// bisecting failures within `config.max_tests`.
///
/// # Errors
///
/// Returns [`TestRunnerError`] on git or test-spawn failure.
pub fn run_repository_combined_test<W: RepoTestWorkspace>(
    repo: &PlannedRepo,
    plan: &MergePlan,
    excluded_prs: &BTreeSet<PrRef>,
    config: &TestRunnerConfig,
    workspace: &mut W,
) -> Result<RepoTestResult, TestRunnerError> {
    run_repository_combined_test_with_progress(repo, plan, excluded_prs, config, workspace, |_| {})
}

/// Runs combined testing for a single repository over `workspace`, invoking
/// `on_step` before each phase (`"merge-candidates"`, `"test"`, and `"bisect"`
/// when initial combined tests fail and bisection runs).
///
/// # Errors
///
/// Returns [`TestRunnerError`] on git or test-spawn failure.
pub fn run_repository_combined_test_with_progress<W, P>(
    repo: &PlannedRepo,
    plan: &MergePlan,
    excluded_prs: &BTreeSet<PrRef>,
    config: &TestRunnerConfig,
    workspace: &mut W,
    mut on_step: P,
) -> Result<RepoTestResult, TestRunnerError>
where
    W: RepoTestWorkspace,
    P: FnMut(&str),
{
    let base_ref = repo
        .default_branch
        .as_deref()
        .map_or_else(|| "origin/master".to_owned(), |b| format!("origin/{b}"));

    on_step(STEP_MERGE_CANDIDATES);
    let default_tip = workspace.reset_throwaway(&base_ref)?;
    let units_by_id: BTreeMap<&PrRef, &Unit> = plan.units.iter().map(|u| (&u.unit, u)).collect();
    let prs_by_ref: BTreeMap<&PrRef, &PlannedPr> = plan
        .pull_requests
        .iter()
        .map(|pr| (&pr.pull_request, pr))
        .collect();

    let (combined_units, tested_heads, conflicts, combined_commit) = merge_candidate_units(
        &repo.units,
        &units_by_id,
        &prs_by_ref,
        excluded_prs,
        &default_tip,
        workspace,
    )?;

    if tested_heads.is_empty() {
        workspace.cleanup()?;
        return Ok(RepoTestResult {
            repository: repo.repository.clone(),
            default_tip: Some(default_tip),
            combined: combined_units,
            combined_commit: None,
            test: RepoTestStatus::NotRun,
            test_failed: Vec::new(),
            conflicts,
            tested_heads,
        });
    }

    on_step(STEP_TEST);
    let initial_passed =
        workspace.run_test_command(&config.test_command, config.caller_path.as_deref())?;

    let (test_status, test_failed) = if initial_passed {
        (RepoTestStatus::Passed, Vec::new())
    } else {
        let remaining_budget = config.max_tests.saturating_sub(1);
        if combined_units.len() > 1 && remaining_budget > 0 {
            on_step(STEP_BISECT);
        }
        let bisect = bisect_failing_units(&combined_units, remaining_budget, &mut |subset| {
            let _ = workspace.reset_throwaway(&base_ref)?;
            let subset_prs: Vec<&PlannedPr> = subset
                .iter()
                .filter_map(|uid| units_by_id.get(uid).copied())
                .flat_map(|unit| unit.below_cut.iter())
                .filter(|pr_ref| !excluded_prs.contains(*pr_ref))
                .filter_map(|pr_ref| prs_by_ref.get(pr_ref).copied())
                .filter(|pr| pr.outcome == PrOutcome::Ready)
                .collect();

            let merged_ok = subset_prs.iter().try_fold(true, |ok, pr| {
                if !ok {
                    return Ok(false);
                }
                match workspace.try_merge_commit(&pr.head_commit)? {
                    MergeTrialOutcome::Merged { .. } => Ok(true),
                    MergeTrialOutcome::Conflicted { .. } => Ok(false),
                }
            })?;

            if !merged_ok {
                return Ok(false);
            }
            workspace.run_test_command(&config.test_command, config.caller_path.as_deref())
        })?;
        let failing = if bisect.failing_units.is_empty() {
            budget_exhausted_failures(&combined_units)
        } else {
            bisect.failing_units
        };
        (RepoTestStatus::Failed, failing)
    };

    workspace.cleanup()?;

    Ok(RepoTestResult {
        repository: repo.repository.clone(),
        default_tip: Some(default_tip),
        combined: combined_units,
        combined_commit: Some(combined_commit),
        test: test_status,
        test_failed,
        conflicts,
        tested_heads,
    })
}

type MergeAccum = (Vec<PrRef>, Vec<TestedHead>, Vec<ConflictEntry>, String);

fn merge_candidate_units<W: RepoTestWorkspace>(
    unit_ids: &[PrRef],
    units_by_id: &BTreeMap<&PrRef, &Unit>,
    prs_by_ref: &BTreeMap<&PrRef, &PlannedPr>,
    excluded_prs: &BTreeSet<PrRef>,
    starting_commit: &str,
    workspace: &mut W,
) -> Result<MergeAccum, TestRunnerError> {
    unit_ids.iter().try_fold(
        (
            Vec::new(),
            Vec::new(),
            Vec::new(),
            starting_commit.to_owned(),
        ),
        |(combined_units, tested_heads, conflicts, tip), unit_id| {
            let Some(unit) = units_by_id.get(unit_id).copied() else {
                return Ok((combined_units, tested_heads, conflicts, tip));
            };

            let ready_prs: Vec<&PlannedPr> = unit
                .below_cut
                .iter()
                .filter(|pr_ref| !excluded_prs.contains(*pr_ref))
                .filter_map(|pr_ref| prs_by_ref.get(pr_ref).copied())
                .filter(|pr| pr.outcome == PrOutcome::Ready)
                .collect();

            if ready_prs.is_empty() {
                return Ok((combined_units, tested_heads, conflicts, tip));
            }

            let prior_tested_refs: Vec<PrRef> = tested_heads
                .iter()
                .map(|head: &TestedHead| head.pull_request.clone())
                .collect();

            let (unit_heads, unit_conflict, next_tip) =
                merge_unit_prs(&ready_prs, unit_id, &prior_tested_refs, &tip, workspace)?;

            let next_units = if unit_heads.is_empty() {
                combined_units
            } else {
                combined_units
                    .into_iter()
                    .chain(std::iter::once(unit_id.clone()))
                    .collect()
            };

            let next_heads: Vec<TestedHead> = tested_heads.into_iter().chain(unit_heads).collect();
            let next_conflicts: Vec<ConflictEntry> =
                conflicts.into_iter().chain(unit_conflict).collect();

            Ok((next_units, next_heads, next_conflicts, next_tip))
        },
    )
}

fn budget_exhausted_failures(units: &[PrRef]) -> Vec<UnitFailure> {
    units
        .iter()
        .map(|unit| UnitFailure {
            unit: unit.clone(),
            reason: Some("bisection budget exhausted".to_owned()),
        })
        .collect()
}

fn merge_unit_prs<W: RepoTestWorkspace>(
    ready_prs: &[&PlannedPr],
    unit_id: &PrRef,
    prior_tested_refs: &[PrRef],
    starting_tip: &str,
    workspace: &mut W,
) -> Result<(Vec<TestedHead>, Option<ConflictEntry>, String), TestRunnerError> {
    let mut heads = Vec::new();
    let mut tip = starting_tip.to_owned();

    for pr in ready_prs {
        match workspace.try_merge_commit(&pr.head_commit)? {
            MergeTrialOutcome::Merged { commit } => {
                heads.push(TestedHead {
                    pull_request: pr.pull_request.clone(),
                    head_commit: pr.head_commit.clone(),
                });
                tip = commit;
            }
            MergeTrialOutcome::Conflicted { files } => {
                if !heads.is_empty() {
                    workspace.reset_to_commit(starting_tip)?;
                }
                let sorted_files: Vec<String> = files
                    .into_iter()
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let entry = ConflictEntry {
                    pull_request: pr.pull_request.clone(),
                    unit: Some(unit_id.clone()),
                    files: sorted_files,
                    conflicts_with: prior_tested_refs.to_vec(),
                };
                return Ok((Vec::new(), Some(entry), starting_tip.to_owned()));
            }
        }
    }

    Ok((heads, None, tip))
}

/// Runs combined testing across every repository in `plan` in topological order,
/// propagating conflicted or failed units as exclusions to downstream
/// dependent pull requests.
///
/// # Errors
///
/// Returns [`TestRunnerError`] if workspace creation, git merge, or test
/// execution fails.
pub fn run_plan_combined_tests<F, W>(
    plan: &MergePlan,
    config: &TestRunnerConfig,
    open_workspace: F,
) -> Result<TestResults, TestRunnerError>
where
    F: FnMut(&PlannedRepo) -> Result<W, TestRunnerError>,
    W: RepoTestWorkspace,
{
    run_plan_combined_tests_with_progress(plan, config, open_workspace, |_| {})
}

/// Runs combined testing across every repository in `plan` in topological order,
/// propagating conflicted or failed units as exclusions to downstream
/// dependent pull requests and emitting [`TestProgress`] updates via
/// `on_progress`.
///
/// # Errors
///
/// Returns [`TestRunnerError`] if workspace creation, git merge, or test
/// execution fails.
pub fn run_plan_combined_tests_with_progress<F, W, P>(
    plan: &MergePlan,
    config: &TestRunnerConfig,
    mut open_workspace: F,
    mut on_progress: P,
) -> Result<TestResults, TestRunnerError>
where
    F: FnMut(&PlannedRepo) -> Result<W, TestRunnerError>,
    W: RepoTestWorkspace,
    P: FnMut(&TestProgress<'_>),
{
    let total = plan
        .repositories
        .iter()
        .filter(|repo| repo.checkout.is_some())
        .count();

    let (repo_results, _, _) = plan.repositories.iter().try_fold(
        (Vec::new(), BTreeSet::<PrRef>::new(), 0usize),
        |(results, excluded, completed), repo| {
            if repo.checkout.is_none() {
                return Ok((results, excluded, completed));
            }

            let expanded_excluded = expand_excluded_dependents(plan, &excluded);
            let mut workspace = open_workspace(repo)?;
            let repo_res = run_repository_combined_test_with_progress(
                repo,
                plan,
                &expanded_excluded,
                config,
                &mut workspace,
                |step| {
                    on_progress(&TestProgress {
                        repo: &repo.repository,
                        step,
                        completed,
                        total,
                    });
                },
            )?;

            let next_completed = completed + 1;
            on_progress(&TestProgress {
                repo: &repo.repository,
                step: STEP_COMPLETE,
                completed: next_completed,
                total,
            });

            let failed_unit_ids: BTreeSet<&PrRef> =
                if repo_res.test == RepoTestStatus::Failed && repo_res.test_failed.is_empty() {
                    repo_res.combined.iter().collect()
                } else {
                    repo_res.test_failed.iter().map(|f| &f.unit).collect()
                };

            let newly_failed: BTreeSet<PrRef> = repo_res
                .conflicts
                .iter()
                .flat_map(|c| {
                    let unit_prs = c.unit.iter().flat_map(|unit_id| {
                        plan.units
                            .iter()
                            .filter(move |u| &u.unit == unit_id)
                            .flat_map(|u| u.pull_requests.iter().cloned())
                    });
                    std::iter::once(c.pull_request.clone()).chain(unit_prs)
                })
                .chain(failed_unit_ids.into_iter().flat_map(|unit_id| {
                    plan.units
                        .iter()
                        .filter(move |u| &u.unit == unit_id)
                        .flat_map(|u| u.pull_requests.iter().cloned())
                }))
                .collect();

            let next_excluded: BTreeSet<PrRef> =
                expanded_excluded.into_iter().chain(newly_failed).collect();
            let next_results: Vec<RepoTestResult> = results
                .into_iter()
                .chain(std::iter::once(repo_res))
                .collect();
            Ok((next_results, next_excluded, next_completed))
        },
    )?;

    Ok(TestResults {
        repositories: repo_results,
    })
}

/// Pure transitive closure of pull requests that depend on any PR in
/// `initial_excluded`.
#[must_use]
pub fn expand_excluded_dependents(
    plan: &MergePlan,
    initial_excluded: &BTreeSet<PrRef>,
) -> BTreeSet<PrRef> {
    let max_rounds = plan.pull_requests.len() + 1;
    (0..max_rounds)
        .try_fold(initial_excluded.clone(), |current, _| {
            let added: BTreeSet<PrRef> = plan
                .edges
                .iter()
                .filter(|edge| current.contains(&edge.depends_on))
                .map(|edge| edge.pull_request.clone())
                .collect();
            let next: BTreeSet<PrRef> = current.iter().cloned().chain(added).collect();
            if next == current { Err(next) } else { Ok(next) }
        })
        .unwrap_or_else(|converged| converged)
}

/// Thin real [`RepoTestWorkspace`] backed by a detached temporary git worktree
/// so the user's checkout is never modified.
#[derive(Debug)]
pub struct GitWorktreeWorkspace {
    checkout: PathBuf,
    _temp_dir: TempDir,
    worktree_dir: PathBuf,
    task_epoch_ms: u64,
}

impl GitWorktreeWorkspace {
    /// Creates a workspace handle for `checkout` using a fresh unique temporary
    /// worktree directory under `temp_root`.
    ///
    /// # Errors
    ///
    /// Returns [`TestRunnerError::Io`] if the temporary directory cannot be created.
    pub fn new(
        checkout: impl Into<PathBuf>,
        temp_root: &Path,
        label: &str,
    ) -> Result<Self, TestRunnerError> {
        let safe_label: String = label
            .chars()
            .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
            .collect();
        let temp_dir = tempfile::Builder::new()
            .prefix(&format!("train-wt-{safe_label}-"))
            .tempdir_in(temp_root)
            .map_err(|err| TestRunnerError::Io(err.to_string()))?;
        let worktree_dir = temp_dir.path().join("wt");
        let task_epoch_ms = crate::resource_gate::resolve_run_task_epoch_ms();
        Ok(Self {
            checkout: checkout.into(),
            _temp_dir: temp_dir,
            worktree_dir,
            task_epoch_ms,
        })
    }

    /// Returns the path of the temporary worktree directory.
    #[must_use]
    pub fn worktree_dir(&self) -> &Path {
        &self.worktree_dir
    }
}

impl Drop for GitWorktreeWorkspace {
    fn drop(&mut self) {
        if self.worktree_dir.exists() {
            let _ = run_git_os(
                &self.checkout,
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

impl RepoTestWorkspace for GitWorktreeWorkspace {
    fn reset_throwaway(&mut self, base_ref: &str) -> Result<String, TestRunnerError> {
        self.cleanup()?;
        let _ = run_git_os(
            &self.checkout,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--detach"),
                self.worktree_dir.as_os_str(),
                OsStr::new(base_ref),
            ],
        )?;
        let tip = run_git(&self.worktree_dir, &["rev-parse", "HEAD"])?;
        Ok(tip.trim().to_owned())
    }

    fn reset_to_commit(&mut self, commit: &str) -> Result<(), TestRunnerError> {
        let _ = run_git(&self.worktree_dir, &["reset", "--hard", commit])?;
        Ok(())
    }

    fn try_merge_commit(&mut self, commit: &str) -> Result<MergeTrialOutcome, TestRunnerError> {
        let output = Command::new("git")
            .current_dir(&self.worktree_dir)
            .env("GIT_AUTHOR_NAME", "git-marshal")
            .env("GIT_AUTHOR_EMAIL", "git-marshal@local")
            .env("GIT_COMMITTER_NAME", "git-marshal")
            .env("GIT_COMMITTER_EMAIL", "git-marshal@local")
            .args(["merge", "--no-ff", "--no-edit", commit])
            .output()
            .map_err(|err| TestRunnerError::GitCommand {
                command: format!("git merge --no-ff --no-edit {commit}"),
                detail: err.to_string(),
            })?;

        if output.status.success() {
            let sha = run_git(&self.worktree_dir, &["rev-parse", "HEAD"])?;
            return Ok(MergeTrialOutcome::Merged {
                commit: sha.trim().to_owned(),
            });
        }

        let has_merge_head = has_git_ref(&self.worktree_dir, "MERGE_HEAD")?;
        let unmerged = run_git(
            &self.worktree_dir,
            &["diff", "--name-only", "--diff-filter=U"],
        )
        .unwrap_or_default();
        let files: Vec<String> = unmerged
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect();

        if !has_merge_head && files.is_empty() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let detail = if stderr.is_empty() {
                String::from_utf8_lossy(&output.stdout).trim().to_owned()
            } else {
                stderr
            };
            return Err(TestRunnerError::GitCommand {
                command: format!("git merge --no-ff --no-edit {commit}"),
                detail,
            });
        }

        if has_merge_head {
            let _ = run_git(&self.worktree_dir, &["merge", "--abort"])?;
        } else {
            let _ = run_git(&self.worktree_dir, &["merge", "--abort"]);
        }
        Ok(MergeTrialOutcome::Conflicted { files })
    }

    fn run_test_command(
        &self,
        command: &str,
        caller_path: Option<&str>,
    ) -> Result<bool, TestRunnerError> {
        let status = crate::resource_gate::build_test_command_with_epoch(
            command,
            &self.worktree_dir,
            caller_path,
            self.task_epoch_ms,
        )
        .status()
        .map_err(|err| TestRunnerError::TestSpawn(err.to_string()))?;
        Ok(status.success())
    }

    fn cleanup(&mut self) -> Result<(), TestRunnerError> {
        if self.worktree_dir.exists() {
            let _ = run_git_os(
                &self.checkout,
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

fn has_git_ref(dir: &Path, git_ref: &str) -> Result<bool, TestRunnerError> {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "-q", "--verify", git_ref])
        .output()
        .map_err(|err| TestRunnerError::GitCommand {
            command: format!("git rev-parse -q --verify {git_ref}"),
            detail: err.to_string(),
        })?;
    Ok(output.status.success())
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String, TestRunnerError> {
    let os_args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    run_git_os(dir, &os_args)
}

fn run_git_os(dir: &Path, args: &[&OsStr]) -> Result<String, TestRunnerError> {
    let display_cmd = args
        .iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|err| TestRunnerError::GitCommand {
            command: format!("git {display_cmd}"),
            detail: err.to_string(),
        })?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(TestRunnerError::GitCommand {
            command: format!("git {display_cmd}"),
            detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::plan::model::{Edge, EdgeSource, EdgeTarget, PrState, UnitKind};

    #[derive(Debug, Default)]
    struct FakeWorkspace {
        base_tip: String,
        current_tip: String,
        merged_commits: Vec<String>,
        all_merge_attempts: Vec<String>,
        reset_to_commits: Vec<String>,
        conflict_commits: BTreeSet<String>,
        failing_commit_sets: Vec<BTreeSet<String>>,
        fail_all_tests: bool,
        cleaned_up: bool,
    }

    impl FakeWorkspace {
        fn new(base_tip: &str) -> Self {
            Self {
                base_tip: base_tip.to_owned(),
                current_tip: base_tip.to_owned(),
                ..Self::default()
            }
        }
    }

    impl RepoTestWorkspace for FakeWorkspace {
        fn reset_throwaway(&mut self, _base_ref: &str) -> Result<String, TestRunnerError> {
            self.current_tip.clone_from(&self.base_tip);
            self.merged_commits.clear();
            Ok(self.base_tip.clone())
        }

        fn reset_to_commit(&mut self, commit: &str) -> Result<(), TestRunnerError> {
            self.reset_to_commits.push(commit.to_owned());
            self.current_tip = commit.to_owned();
            if commit == self.base_tip {
                self.merged_commits.clear();
            } else if let Some(pos) = self.merged_commits.iter().position(|c| c == commit) {
                self.merged_commits.truncate(pos + 1);
            }
            Ok(())
        }

        fn try_merge_commit(&mut self, commit: &str) -> Result<MergeTrialOutcome, TestRunnerError> {
            self.all_merge_attempts.push(commit.to_owned());
            if self.conflict_commits.contains(commit) {
                return Ok(MergeTrialOutcome::Conflicted {
                    files: vec!["shared.txt".to_owned()],
                });
            }
            self.merged_commits.push(commit.to_owned());
            self.current_tip = commit.to_owned();
            Ok(MergeTrialOutcome::Merged {
                commit: commit.to_owned(),
            })
        }

        fn run_test_command(
            &self,
            _command: &str,
            _caller_path: Option<&str>,
        ) -> Result<bool, TestRunnerError> {
            if self.fail_all_tests {
                return Ok(false);
            }
            let active: BTreeSet<String> = self.merged_commits.iter().cloned().collect();
            let failed = self
                .failing_commit_sets
                .iter()
                .any(|bad| bad.is_subset(&active));
            Ok(!failed)
        }

        fn cleanup(&mut self) -> Result<(), TestRunnerError> {
            self.cleaned_up = true;
            Ok(())
        }
    }

    fn planned_pr(
        repo: &str,
        number: u64,
        head_commit: &str,
        unit: &PrRef,
        outcome: PrOutcome,
    ) -> PlannedPr {
        PlannedPr {
            pull_request: PrRef {
                repository: repo.to_owned(),
                number,
            },
            repository: repo.to_owned(),
            number,
            title: format!("PR #{number}"),
            state: PrState::Open,
            head_branch: format!("feat-{number}"),
            head_commit: head_commit.to_owned(),
            base_branch: "master".to_owned(),
            stack: None,
            unit: Some(unit.clone()),
            gates: Vec::new(),
            outcome,
            waits_on: Vec::new(),
        }
    }

    fn init_real_git_repo(dir: &Path) -> Result<String, Box<dyn std::error::Error>> {
        let _ = run_git(dir, &["init", "-b", "master"])?;
        let _ = run_git(dir, &["config", "user.name", "git-marshal-test"])?;
        let _ = run_git(dir, &["config", "user.email", "test@local"])?;
        std::fs::write(dir.join("conflict.txt"), "base\n")?;
        let _ = run_git(dir, &["add", "conflict.txt"])?;
        let _ = run_git(dir, &["commit", "-m", "chore: initial commit"])?;
        let sha = run_git(dir, &["rev-parse", "HEAD"])?;
        Ok(sha.trim().to_owned())
    }

    #[test]
    fn bisects_failing_unit_within_budget() -> Result<(), Box<dyn std::error::Error>> {
        let units = vec![
            PrRef::parse("nhooey/repo#1")?,
            PrRef::parse("nhooey/repo#2")?,
            PrRef::parse("nhooey/repo#3")?,
            PrRef::parse("nhooey/repo#4")?,
        ];
        let bad = PrRef::parse("nhooey/repo#3")?;

        let outcome = bisect_failing_units(&units, 6, &mut |subset| Ok(!subset.contains(&bad)))?;
        assert!(!outcome.budget_exhausted);
        assert_eq!(outcome.failing_units.len(), 1);
        assert_eq!(outcome.failing_units[0].unit, bad);
        Ok(())
    }

    #[test]
    fn stops_bisection_cleanly_when_budget_exhausted() -> Result<(), Box<dyn std::error::Error>> {
        let units = vec![
            PrRef::parse("nhooey/repo#1")?,
            PrRef::parse("nhooey/repo#2")?,
            PrRef::parse("nhooey/repo#3")?,
            PrRef::parse("nhooey/repo#4")?,
        ];
        let outcome = bisect_failing_units(&units, 1, &mut |_| Ok(false))?;
        assert!(outcome.budget_exhausted);
        assert_eq!(outcome.tests_run, 1);
        assert_eq!(outcome.failing_units.len(), 2);
        assert!(outcome.failing_units.iter().all(|f| {
            f.reason
                .as_deref()
                .is_some_and(|r| r.contains("budget exhausted"))
        }));
        Ok(())
    }

    #[test]
    fn bisects_interaction_failure_between_passing_halves() -> Result<(), Box<dyn std::error::Error>>
    {
        let units = vec![
            PrRef::parse("nhooey/repo#1")?,
            PrRef::parse("nhooey/repo#2")?,
        ];
        let outcome = bisect_failing_units(&units, 4, &mut |subset| Ok(subset.len() < 2))?;
        assert!(!outcome.budget_exhausted);
        assert_eq!(outcome.tests_run, 2);
        assert_eq!(outcome.failing_units.len(), 2);
        assert!(outcome.failing_units.iter().all(|f| {
            f.reason
                .as_deref()
                .is_some_and(|r| r.contains("interaction failure"))
        }));
        Ok(())
    }

    #[test]
    fn budget_exhausted_excludes_downstream_repo_dependents()
    -> Result<(), Box<dyn std::error::Error>> {
        let pr_a1 = PrRef::parse("owner/repo-a#1")?;
        let pr_a2 = PrRef::parse("owner/repo-a#2")?;
        let pr_b1 = PrRef::parse("owner/repo-b#1")?;

        let plan = MergePlan {
            owner: "owner".to_owned(),
            repositories: vec![
                PlannedRepo {
                    repository: "owner/repo-a".to_owned(),
                    default_branch: Some("master".to_owned()),
                    default_tip: Some("base-a".to_owned()),
                    checkout: Some("/tmp/repo-a".to_owned()),
                    checkout_error: None,
                    units: vec![pr_a1.clone(), pr_a2.clone()],
                },
                PlannedRepo {
                    repository: "owner/repo-b".to_owned(),
                    default_branch: Some("master".to_owned()),
                    default_tip: Some("base-b".to_owned()),
                    checkout: Some("/tmp/repo-b".to_owned()),
                    checkout_error: None,
                    units: vec![pr_b1.clone()],
                },
            ],
            units: vec![
                Unit {
                    unit: pr_a1.clone(),
                    kind: UnitKind::Single,
                    repository: "owner/repo-a".to_owned(),
                    stack_id: None,
                    pull_requests: vec![pr_a1.clone()],
                    cut_at: None,
                    below_cut: vec![pr_a1.clone()],
                },
                Unit {
                    unit: pr_a2.clone(),
                    kind: UnitKind::Single,
                    repository: "owner/repo-a".to_owned(),
                    stack_id: None,
                    pull_requests: vec![pr_a2.clone()],
                    cut_at: None,
                    below_cut: vec![pr_a2.clone()],
                },
                Unit {
                    unit: pr_b1.clone(),
                    kind: UnitKind::Single,
                    repository: "owner/repo-b".to_owned(),
                    stack_id: None,
                    pull_requests: vec![pr_b1.clone()],
                    cut_at: None,
                    below_cut: vec![pr_b1.clone()],
                },
            ],
            edges: vec![Edge {
                pull_request: pr_b1.clone(),
                depends_on: pr_a1.clone(),
                source: EdgeSource::DependsOn,
                detail: None,
                target: EdgeTarget::Listed,
            }],
            pull_requests: vec![
                planned_pr("owner/repo-a", 1, "sha-a1", &pr_a1, PrOutcome::Ready),
                planned_pr("owner/repo-a", 2, "sha-a2", &pr_a2, PrOutcome::Ready),
                planned_pr("owner/repo-b", 1, "sha-b1", &pr_b1, PrOutcome::Ready),
            ],
            unlisted_pull_requests: Vec::new(),
        };

        let config = TestRunnerConfig {
            test_command: "true".to_owned(),
            max_tests: 1,
            caller_path: None,
        };

        let results = run_plan_combined_tests(&plan, &config, |repo| {
            let mut ws = FakeWorkspace::new("base");
            if repo.repository == "owner/repo-a" {
                ws.fail_all_tests = true;
            }
            Ok(ws)
        })?;

        assert_eq!(results.repositories.len(), 2);
        let res_a = &results.repositories[0];
        let res_b = &results.repositories[1];
        assert_eq!(res_a.test, RepoTestStatus::Failed);
        assert_eq!(res_a.test_failed.len(), 2);
        assert_eq!(res_b.test, RepoTestStatus::NotRun);
        assert!(res_b.tested_heads.is_empty());
        assert!(res_b.combined.is_empty());
        Ok(())
    }

    struct ChainAndSingleFixture {
        pr1: PrRef,
        pr2: PrRef,
        pr3: PrRef,
        repo: PlannedRepo,
        plan: MergePlan,
    }

    fn chain_and_single_plan(
        pr2_sha: &str,
        pr2_outcome: PrOutcome,
    ) -> Result<ChainAndSingleFixture, Box<dyn std::error::Error>> {
        let pr1 = PrRef::parse("owner/repo#1")?;
        let pr2 = PrRef::parse("owner/repo#2")?;
        let pr3 = PrRef::parse("owner/repo#3")?;

        let repo = PlannedRepo {
            repository: "owner/repo".to_owned(),
            default_branch: Some("master".to_owned()),
            default_tip: Some("base".to_owned()),
            checkout: Some("/tmp/repo".to_owned()),
            checkout_error: None,
            units: vec![pr1.clone(), pr3.clone()],
        };
        let plan = MergePlan {
            owner: "owner".to_owned(),
            repositories: vec![repo.clone()],
            units: vec![
                Unit {
                    unit: pr1.clone(),
                    kind: UnitKind::Chain,
                    repository: "owner/repo".to_owned(),
                    stack_id: None,
                    pull_requests: vec![pr1.clone(), pr2.clone()],
                    cut_at: None,
                    below_cut: vec![pr1.clone(), pr2.clone()],
                },
                Unit {
                    unit: pr3.clone(),
                    kind: UnitKind::Single,
                    repository: "owner/repo".to_owned(),
                    stack_id: None,
                    pull_requests: vec![pr3.clone()],
                    cut_at: None,
                    below_cut: vec![pr3.clone()],
                },
            ],
            edges: Vec::new(),
            pull_requests: vec![
                planned_pr("owner/repo", 1, "sha-1", &pr1, PrOutcome::Ready),
                planned_pr("owner/repo", 2, pr2_sha, &pr1, pr2_outcome),
                planned_pr("owner/repo", 3, "sha-3", &pr3, PrOutcome::Ready),
            ],
            unlisted_pull_requests: Vec::new(),
        };
        Ok(ChainAndSingleFixture {
            pr1,
            pr2,
            pr3,
            repo,
            plan,
        })
    }

    #[test]
    fn multi_pr_unit_conflict_rolls_back_earlier_pr_and_excludes_unit()
    -> Result<(), Box<dyn std::error::Error>> {
        let fx = chain_and_single_plan("sha-2", PrOutcome::Ready)?;

        let mut ws = FakeWorkspace::new("base");
        ws.conflict_commits.insert("sha-2".to_owned());

        let config = TestRunnerConfig {
            test_command: "true".to_owned(),
            max_tests: 4,
            caller_path: None,
        };
        let result =
            run_repository_combined_test(&fx.repo, &fx.plan, &BTreeSet::new(), &config, &mut ws)?;

        assert_eq!(ws.reset_to_commits, vec!["base".to_owned()]);
        assert_eq!(ws.merged_commits, vec!["sha-3".to_owned()]);
        assert_eq!(result.test, RepoTestStatus::Passed);
        assert_eq!(result.combined, vec![fx.pr3.clone()]);
        assert_eq!(result.tested_heads.len(), 1);
        assert_eq!(result.tested_heads[0].pull_request, fx.pr3);
        assert_eq!(result.conflicts.len(), 1);
        assert_eq!(result.conflicts[0].pull_request, fx.pr2);
        assert_eq!(result.conflicts[0].unit, Some(fx.pr1));
        Ok(())
    }

    #[test]
    fn bisection_skips_non_ready_prs_in_below_cut() -> Result<(), Box<dyn std::error::Error>> {
        let fx = chain_and_single_plan("sha-waits", PrOutcome::Waits)?;

        let mut ws = FakeWorkspace::new("base");
        ws.failing_commit_sets
            .push(["sha-3".to_owned()].into_iter().collect());

        let config = TestRunnerConfig {
            test_command: "true".to_owned(),
            max_tests: 4,
            caller_path: None,
        };
        let result =
            run_repository_combined_test(&fx.repo, &fx.plan, &BTreeSet::new(), &config, &mut ws)?;

        assert_eq!(result.test, RepoTestStatus::Failed);
        assert_eq!(result.test_failed.len(), 1);
        assert_eq!(result.test_failed[0].unit, fx.pr3);
        assert!(
            !ws.all_merge_attempts.iter().any(|sha| sha == "sha-waits"),
            "bisection must not attempt to merge non-Ready PRs"
        );
        Ok(())
    }

    #[test]
    fn git_worktree_workspace_missing_commit_errors_and_conflict_aborts()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo_dir = tempfile::tempdir()?;
        let temp_root = tempfile::tempdir()?;
        let base_sha = init_real_git_repo(repo_dir.path())?;

        // Branch 1 modifies conflict.txt.
        let _ = run_git(repo_dir.path(), &["checkout", "-b", "branch-a"])?;
        std::fs::write(repo_dir.path().join("conflict.txt"), "branch-a\n")?;
        let _ = run_git(repo_dir.path(), &["commit", "-am", "feat: branch a"])?;
        let sha_a = run_git(repo_dir.path(), &["rev-parse", "HEAD"])?
            .trim()
            .to_owned();

        // Branch 2 modifies conflict.txt differently from base.
        let _ = run_git(repo_dir.path(), &["checkout", "-b", "branch-b", &base_sha])?;
        std::fs::write(repo_dir.path().join("conflict.txt"), "branch-b\n")?;
        let _ = run_git(repo_dir.path(), &["commit", "-am", "feat: branch b"])?;
        let sha_b = run_git(repo_dir.path(), &["rev-parse", "HEAD"])?
            .trim()
            .to_owned();
        let _ = run_git(repo_dir.path(), &["checkout", "master"])?;

        let mut ws = GitWorktreeWorkspace::new(repo_dir.path(), temp_root.path(), "owner/repo")?;
        let _ = ws.reset_throwaway(&base_sha)?;

        // Missing commit SHA must return Err(GitCommand), NOT Ok(Conflicted).
        let missing = ws.try_merge_commit("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
        assert!(
            matches!(missing, Err(TestRunnerError::GitCommand { .. })),
            "expected GitCommand error for missing SHA, got {missing:?}"
        );

        // Merging branch-a succeeds, then branch-b conflicts and aborts cleanly.
        let first = ws.try_merge_commit(&sha_a)?;
        assert!(matches!(first, MergeTrialOutcome::Merged { .. }));

        let second = ws.try_merge_commit(&sha_b)?;
        assert_eq!(
            second,
            MergeTrialOutcome::Conflicted {
                files: vec!["conflict.txt".to_owned()]
            }
        );
        assert!(!has_git_ref(ws.worktree_dir(), "MERGE_HEAD")?);

        ws.cleanup()?;
        Ok(())
    }

    #[test]
    fn git_worktree_workspace_isolates_colliding_labels_and_cleans_up_on_drop()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo_dir = tempfile::tempdir()?;
        let temp_root = tempfile::tempdir()?;
        let base_sha = init_real_git_repo(repo_dir.path())?;

        {
            let mut ws1 =
                GitWorktreeWorkspace::new(repo_dir.path(), temp_root.path(), "owner/a-b")?;
            let mut ws2 =
                GitWorktreeWorkspace::new(repo_dir.path(), temp_root.path(), "owner/a_b")?;
            assert_ne!(ws1.worktree_dir(), ws2.worktree_dir());

            let _ = ws1.reset_throwaway(&base_sha)?;
            let _ = ws2.reset_throwaway(&base_sha)?;
            assert!(ws1.worktree_dir().exists());
            assert!(ws2.worktree_dir().exists());
            // Intentionally drop without calling cleanup().
        }

        let worktrees = run_git(repo_dir.path(), &["worktree", "list", "--porcelain"])?;
        let count = worktrees
            .lines()
            .filter(|line| line.starts_with("worktree "))
            .count();
        assert_eq!(count, 1, "expected only main worktree after drop");
        Ok(())
    }

    #[test]
    fn emits_progress_sequence_across_bisecting_and_passing_repos()
    -> Result<(), Box<dyn std::error::Error>> {
        let pr_a1 = PrRef::parse("owner/repo-a#1")?;
        let pr_a2 = PrRef::parse("owner/repo-a#2")?;
        let pr_b1 = PrRef::parse("owner/repo-b#1")?;

        let plan = MergePlan {
            owner: "owner".to_owned(),
            repositories: vec![
                PlannedRepo {
                    repository: "owner/repo-a".to_owned(),
                    default_branch: Some("master".to_owned()),
                    default_tip: Some("base-a".to_owned()),
                    checkout: Some("/tmp/repo-a".to_owned()),
                    checkout_error: None,
                    units: vec![pr_a1.clone(), pr_a2.clone()],
                },
                PlannedRepo {
                    repository: "owner/repo-missing".to_owned(),
                    default_branch: Some("master".to_owned()),
                    default_tip: None,
                    checkout: None,
                    checkout_error: Some("not cloned".to_owned()),
                    units: Vec::new(),
                },
                PlannedRepo {
                    repository: "owner/repo-b".to_owned(),
                    default_branch: Some("master".to_owned()),
                    default_tip: Some("base-b".to_owned()),
                    checkout: Some("/tmp/repo-b".to_owned()),
                    checkout_error: None,
                    units: vec![pr_b1.clone()],
                },
            ],
            units: vec![
                Unit {
                    unit: pr_a1.clone(),
                    kind: UnitKind::Single,
                    repository: "owner/repo-a".to_owned(),
                    stack_id: None,
                    pull_requests: vec![pr_a1.clone()],
                    cut_at: None,
                    below_cut: vec![pr_a1.clone()],
                },
                Unit {
                    unit: pr_a2.clone(),
                    kind: UnitKind::Single,
                    repository: "owner/repo-a".to_owned(),
                    stack_id: None,
                    pull_requests: vec![pr_a2.clone()],
                    cut_at: None,
                    below_cut: vec![pr_a2.clone()],
                },
                Unit {
                    unit: pr_b1.clone(),
                    kind: UnitKind::Single,
                    repository: "owner/repo-b".to_owned(),
                    stack_id: None,
                    pull_requests: vec![pr_b1.clone()],
                    cut_at: None,
                    below_cut: vec![pr_b1.clone()],
                },
            ],
            edges: Vec::new(),
            pull_requests: vec![
                planned_pr("owner/repo-a", 1, "sha-a1", &pr_a1, PrOutcome::Ready),
                planned_pr("owner/repo-a", 2, "sha-a2", &pr_a2, PrOutcome::Ready),
                planned_pr("owner/repo-b", 1, "sha-b1", &pr_b1, PrOutcome::Ready),
            ],
            unlisted_pull_requests: Vec::new(),
        };

        let config = TestRunnerConfig {
            test_command: "true".to_owned(),
            max_tests: 4,
            caller_path: None,
        };

        let mut events: Vec<(String, String, usize, usize)> = Vec::new();
        let results = run_plan_combined_tests_with_progress(
            &plan,
            &config,
            |repo| {
                let mut ws = FakeWorkspace::new("base");
                if repo.repository == "owner/repo-a" {
                    ws.failing_commit_sets
                        .push(["sha-a2".to_owned()].into_iter().collect());
                }
                Ok(ws)
            },
            |progress| {
                events.push((
                    progress.repo.to_owned(),
                    progress.step.to_owned(),
                    progress.completed,
                    progress.total,
                ));
            },
        )?;

        assert_eq!(results.repositories.len(), 2);
        assert_eq!(results.repositories[0].test, RepoTestStatus::Failed);
        assert_eq!(results.repositories[0].test_failed.len(), 1);
        assert_eq!(results.repositories[0].test_failed[0].unit, pr_a2);
        assert_eq!(results.repositories[1].test, RepoTestStatus::Passed);

        assert_eq!(
            events,
            vec![
                (
                    "owner/repo-a".to_owned(),
                    STEP_MERGE_CANDIDATES.to_owned(),
                    0,
                    2,
                ),
                ("owner/repo-a".to_owned(), STEP_TEST.to_owned(), 0, 2),
                ("owner/repo-a".to_owned(), STEP_BISECT.to_owned(), 0, 2),
                ("owner/repo-a".to_owned(), STEP_COMPLETE.to_owned(), 1, 2),
                (
                    "owner/repo-b".to_owned(),
                    STEP_MERGE_CANDIDATES.to_owned(),
                    1,
                    2,
                ),
                ("owner/repo-b".to_owned(), STEP_TEST.to_owned(), 1, 2),
                ("owner/repo-b".to_owned(), STEP_COMPLETE.to_owned(), 2, 2),
            ]
        );
        Ok(())
    }
}
