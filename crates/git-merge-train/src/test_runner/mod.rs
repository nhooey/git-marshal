//! Throwaway-branch combined test runner with conflict exclusion and bisection.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use thiserror::Error;

use crate::plan::model::{
    ConflictEntry, MergePlan, PlannedPr, PlannedRepo, PrOutcome, PrRef, RepoTestResult,
    RepoTestStatus, TestResults, TestedHead, Unit, UnitFailure,
};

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
            failing_units: Vec::new(),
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
            failing_units: Vec::new(),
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
    let base_ref = repo
        .default_branch
        .as_deref()
        .map_or_else(|| "origin/master".to_owned(), |b| format!("origin/{b}"));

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
        let _ = workspace.cleanup();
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

    let initial_passed =
        workspace.run_test_command(&config.test_command, config.caller_path.as_deref())?;

    let (test_status, test_failed) = if initial_passed {
        (RepoTestStatus::Passed, Vec::new())
    } else {
        let remaining_budget = config.max_tests.saturating_sub(1);
        let bisect = bisect_failing_units(&combined_units, remaining_budget, &mut |subset| {
            let _ = workspace.reset_throwaway(&base_ref)?;
            let subset_prs: Vec<&PlannedPr> = subset
                .iter()
                .filter_map(|uid| units_by_id.get(uid).copied())
                .flat_map(|unit| unit.below_cut.iter())
                .filter(|pr_ref| !excluded_prs.contains(*pr_ref))
                .filter_map(|pr_ref| prs_by_ref.get(pr_ref).copied())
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
        (RepoTestStatus::Failed, bisect.failing_units)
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

fn merge_unit_prs<W: RepoTestWorkspace>(
    ready_prs: &[&PlannedPr],
    unit_id: &PrRef,
    prior_tested_refs: &[PrRef],
    starting_tip: &str,
    workspace: &mut W,
) -> Result<(Vec<TestedHead>, Option<ConflictEntry>, String), TestRunnerError> {
    ready_prs.iter().try_fold(
        (Vec::new(), None, starting_tip.to_owned()),
        |(heads, conflict, tip), pr| {
            if conflict.is_some() {
                return Ok((heads, conflict, tip));
            }
            match workspace.try_merge_commit(&pr.head_commit)? {
                MergeTrialOutcome::Merged { commit } => {
                    let next_heads = heads
                        .into_iter()
                        .chain(std::iter::once(TestedHead {
                            pull_request: pr.pull_request.clone(),
                            head_commit: pr.head_commit.clone(),
                        }))
                        .collect();
                    Ok((next_heads, None, commit))
                }
                MergeTrialOutcome::Conflicted { files } => {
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
                    Ok((heads, Some(entry), tip))
                }
            }
        },
    )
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
    mut open_workspace: F,
) -> Result<TestResults, TestRunnerError>
where
    F: FnMut(&PlannedRepo) -> Result<W, TestRunnerError>,
    W: RepoTestWorkspace,
{
    let (repo_results, _) = plan.repositories.iter().try_fold(
        (Vec::new(), BTreeSet::<PrRef>::new()),
        |(results, excluded), repo| {
            if repo.checkout.is_none() {
                return Ok((results, excluded));
            }

            let expanded_excluded = expand_excluded_dependents(plan, &excluded);
            let mut workspace = open_workspace(repo)?;
            let repo_res = run_repository_combined_test(
                repo,
                plan,
                &expanded_excluded,
                config,
                &mut workspace,
            )?;

            let newly_failed: BTreeSet<PrRef> = repo_res
                .conflicts
                .iter()
                .map(|c| c.pull_request.clone())
                .chain(repo_res.test_failed.iter().flat_map(|f| {
                    plan.units
                        .iter()
                        .filter(|u| u.unit == f.unit)
                        .flat_map(|u| u.pull_requests.iter().cloned())
                }))
                .collect();

            let next_excluded: BTreeSet<PrRef> =
                expanded_excluded.into_iter().chain(newly_failed).collect();
            let next_results: Vec<RepoTestResult> = results
                .into_iter()
                .chain(std::iter::once(repo_res))
                .collect();
            Ok((next_results, next_excluded))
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
    worktree_dir: PathBuf,
}

impl GitWorktreeWorkspace {
    /// Creates a workspace handle for `checkout` using a fresh temporary
    /// worktree path under `temp_root`.
    #[must_use]
    pub fn new(checkout: impl Into<PathBuf>, temp_root: &Path, label: &str) -> Self {
        let safe_label: String = label
            .chars()
            .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
            .collect();
        Self {
            checkout: checkout.into(),
            worktree_dir: temp_root.join(format!("train-wt-{safe_label}")),
        }
    }
}

impl RepoTestWorkspace for GitWorktreeWorkspace {
    fn reset_throwaway(&mut self, base_ref: &str) -> Result<String, TestRunnerError> {
        let _ = self.cleanup();
        run_git(
            &self.checkout,
            &[
                "worktree",
                "add",
                "--detach",
                &self.worktree_dir.display().to_string(),
                base_ref,
            ],
        )?;
        let tip = run_git(&self.worktree_dir, &["rev-parse", "HEAD"])?;
        Ok(tip.trim().to_owned())
    }

    fn try_merge_commit(&mut self, commit: &str) -> Result<MergeTrialOutcome, TestRunnerError> {
        let output = Command::new("git")
            .current_dir(&self.worktree_dir)
            .env("GIT_AUTHOR_NAME", "git-merge-train")
            .env("GIT_AUTHOR_EMAIL", "git-merge-train@local")
            .env("GIT_COMMITTER_NAME", "git-merge-train")
            .env("GIT_COMMITTER_EMAIL", "git-merge-train@local")
            .args(["merge", "--no-ff", "--no-edit", commit])
            .output()
            .map_err(|err| TestRunnerError::GitCommand {
                command: format!("git merge {commit}"),
                detail: err.to_string(),
            })?;

        if output.status.success() {
            let sha = run_git(&self.worktree_dir, &["rev-parse", "HEAD"])?;
            return Ok(MergeTrialOutcome::Merged {
                commit: sha.trim().to_owned(),
            });
        }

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
        let _ = run_git(&self.worktree_dir, &["merge", "--abort"]);
        Ok(MergeTrialOutcome::Conflicted { files })
    }

    fn run_test_command(
        &self,
        command: &str,
        caller_path: Option<&str>,
    ) -> Result<bool, TestRunnerError> {
        let mut cmd = Command::new("sh");
        cmd.current_dir(&self.worktree_dir).args(["-c", command]);
        if let Some(path) = caller_path {
            cmd.env("PATH", path);
        }
        let status = cmd
            .status()
            .map_err(|err| TestRunnerError::TestSpawn(err.to_string()))?;
        Ok(status.success())
    }

    fn cleanup(&mut self) -> Result<(), TestRunnerError> {
        if self.worktree_dir.exists() {
            let _ = run_git(
                &self.checkout,
                &[
                    "worktree",
                    "remove",
                    "--force",
                    &self.worktree_dir.display().to_string(),
                ],
            );
        }
        Ok(())
    }
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String, TestRunnerError> {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|err| TestRunnerError::GitCommand {
            command: format!("git {}", args.join(" ")),
            detail: err.to_string(),
        })?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(TestRunnerError::GitCommand {
            command: format!("git {}", args.join(" ")),
            detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        Ok(())
    }
}
