//! Single-repository combined test execution: candidate-unit merging, conflict
//! rollback, test-command invocation, and failure bisection over a
//! [`RepoTestWorkspace`].

use std::collections::{BTreeMap, BTreeSet};

use crate::merge::plan::model::{
    ConflictEntry, MergePlan, PlannedPr, PlannedRepo, PrOutcome, PrRef, RepoTestResult,
    RepoTestStatus, TestedHead, Unit,
};

use super::bisect::{bisect_failing_units, budget_exhausted_failures};
use super::{
    MergeTrialOutcome, RepoTestWorkspace, STEP_BISECT, STEP_MERGE_CANDIDATES, STEP_TEST,
    TestRunnerConfig, TestRunnerError,
};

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::plan::model::UnitKind;
    use crate::merge::test_runner::test_support::{FakeWorkspace, planned_pr};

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
}
