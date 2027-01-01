//! Cross-repository combined-test orchestration, progress reporting,
//! transitive dependent exclusion, and result aggregation.

use std::collections::BTreeSet;

use crate::merge::plan::model::{
    MergePlan, PlannedRepo, PrRef, RepoTestResult, RepoTestStatus, TestResults,
};

use super::execute::run_repository_combined_test_with_progress;
use super::{RepoTestWorkspace, STEP_COMPLETE, TestRunnerConfig, TestRunnerError};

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
                    let unit_prs = c
                        .unit
                        .iter()
                        .flat_map(|unit_id| unit_pull_requests(plan, unit_id));
                    std::iter::once(c.pull_request.clone()).chain(unit_prs)
                })
                .chain(
                    failed_unit_ids
                        .into_iter()
                        .flat_map(|unit_id| unit_pull_requests(plan, unit_id)),
                )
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

fn unit_pull_requests<'a>(
    plan: &'a MergePlan,
    unit_id: &'a PrRef,
) -> impl Iterator<Item = PrRef> + 'a {
    plan.units
        .iter()
        .filter(move |u| &u.unit == unit_id)
        .flat_map(|u| u.pull_requests.iter().cloned())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::plan::model::{Edge, EdgeSource, EdgeTarget, PrOutcome, Unit, UnitKind};
    use crate::merge::test_runner::test_support::{FakeWorkspace, planned_pr};
    use crate::merge::test_runner::{STEP_BISECT, STEP_MERGE_CANDIDATES, STEP_TEST};

    fn single_unit(pr: &PrRef, repository: &str) -> Unit {
        Unit {
            unit: pr.clone(),
            kind: UnitKind::Single,
            repository: repository.to_owned(),
            stack_id: None,
            pull_requests: vec![pr.clone()],
            cut_at: None,
            below_cut: vec![pr.clone()],
        }
    }

    fn planned_repo(
        repository: &str,
        default_tip: Option<&str>,
        checkout: Option<&str>,
        checkout_error: Option<&str>,
        units: Vec<PrRef>,
    ) -> PlannedRepo {
        PlannedRepo {
            repository: repository.to_owned(),
            default_branch: Some("master".to_owned()),
            default_tip: default_tip.map(str::to_owned),
            checkout: checkout.map(str::to_owned),
            checkout_error: checkout_error.map(str::to_owned),
            units,
        }
    }

    fn two_repo_fixture_plan(
        include_missing_repo: bool,
        edges: Vec<Edge>,
    ) -> Result<(PrRef, PrRef, PrRef, MergePlan), Box<dyn std::error::Error>> {
        let pr_a1 = PrRef::parse("owner/repo-a#1")?;
        let pr_a2 = PrRef::parse("owner/repo-a#2")?;
        let pr_b1 = PrRef::parse("owner/repo-b#1")?;

        let mut repositories = vec![planned_repo(
            "owner/repo-a",
            Some("base-a"),
            Some("/tmp/repo-a"),
            None,
            vec![pr_a1.clone(), pr_a2.clone()],
        )];
        if include_missing_repo {
            repositories.push(planned_repo(
                "owner/repo-missing",
                None,
                None,
                Some("not cloned"),
                Vec::new(),
            ));
        }
        repositories.push(planned_repo(
            "owner/repo-b",
            Some("base-b"),
            Some("/tmp/repo-b"),
            None,
            vec![pr_b1.clone()],
        ));

        let plan = MergePlan {
            owner: "owner".to_owned(),
            repositories,
            units: vec![
                single_unit(&pr_a1, "owner/repo-a"),
                single_unit(&pr_a2, "owner/repo-a"),
                single_unit(&pr_b1, "owner/repo-b"),
            ],
            edges,
            pull_requests: vec![
                planned_pr("owner/repo-a", 1, "sha-a1", &pr_a1, PrOutcome::Ready),
                planned_pr("owner/repo-a", 2, "sha-a2", &pr_a2, PrOutcome::Ready),
                planned_pr("owner/repo-b", 1, "sha-b1", &pr_b1, PrOutcome::Ready),
            ],
            unlisted_pull_requests: Vec::new(),
        };
        Ok((pr_a1, pr_a2, pr_b1, plan))
    }

    #[test]
    fn budget_exhausted_excludes_downstream_repo_dependents()
    -> Result<(), Box<dyn std::error::Error>> {
        let pr_a1 = PrRef::parse("owner/repo-a#1")?;
        let pr_b1 = PrRef::parse("owner/repo-b#1")?;
        let (_, _, _, plan) = two_repo_fixture_plan(
            false,
            vec![Edge {
                pull_request: pr_b1,
                depends_on: pr_a1,
                source: EdgeSource::DependsOn,
                detail: None,
                target: EdgeTarget::Listed,
            }],
        )?;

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

    #[test]
    fn emits_progress_sequence_across_bisecting_and_passing_repos()
    -> Result<(), Box<dyn std::error::Error>> {
        let (_, pr_a2, _, plan) = two_repo_fixture_plan(true, Vec::new())?;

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
