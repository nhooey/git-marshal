//! Multi-repository merge-train planner, gate evaluator, decision engine, and
//! conflict work-file emitter.

pub mod conflicts;
pub mod gates;
pub mod graph;
pub mod model;

use crate::merge::journal::TrainJournalState;
use crate::merge::plan::gates::{check_closed_refusal, evaluate_decision, evaluate_plan};
use crate::merge::plan::graph::resolve_graph;
use crate::merge::plan::model::{FactsDocument, MergePlan, PlanError, TestResults};

/// Builds a deterministic [`MergePlan`] from `facts`, enforcing closed-PR
/// refusals against `prior_journal`, commit-message format gates, and
/// dependency ordering without cycles.
///
/// # Errors
///
/// Returns [`PlanError::ClosedPullRequestsRefused`] or [`PlanError::Cycle`].
pub fn build_plan(
    facts: &FactsDocument,
    prior_journal: Option<&TrainJournalState>,
) -> Result<MergePlan, PlanError> {
    check_closed_refusal(facts, prior_journal)?;
    let resolved = resolve_graph(facts)?;
    Ok(evaluate_plan(facts, &resolved))
}

/// Applies stage-4 [`TestResults`] to `plan`, enforcing conflict cuts, test
/// failures, cascade exclusion of dependents, and `held_by` tested-combination
/// integrity.
#[must_use]
pub fn decide_merges(plan: &MergePlan, results: &TestResults) -> MergePlan {
    evaluate_decision(plan, results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::journal::{DepartureCause, TrainJournalEvent, replay_events};
    use crate::merge::plan::conflicts::build_conflict_work_file;
    use crate::merge::plan::model::{
        AfterEdge, CheckStatus, CommitInfo, ConflictEntry, Mergeable, PrFacts, PrOutcome, PrRef,
        PrState, RepoFacts, RepoTestResult, RepoTestStatus, TestedHead,
    };
    use jiff::Timestamp;

    fn sample_pr(repo: &str, number: u64, branch: &str, base: &str, sha: &str) -> PrFacts {
        PrFacts {
            repository: repo.to_owned(),
            number,
            title: format!("Change #{number}"),
            selected: true,
            state: PrState::Open,
            draft: false,
            head_branch: branch.to_owned(),
            head_commit: sha.to_owned(),
            base_branch: base.to_owned(),
            stack: None,
            mergeable: Mergeable::Mergeable,
            checks: CheckStatus::Passing,
            depends_on: Vec::new(),
            changed_files: Vec::new(),
            locked_inputs: Vec::new(),
            commits: vec![CommitInfo {
                commit: sha.to_owned(),
                message: format!("Change #{number}\n\nExplain why."),
            }],
        }
    }

    fn sample_repo(repo: &str) -> RepoFacts {
        RepoFacts {
            repository: repo.to_owned(),
            default_branch: "master".to_owned(),
            default_tip: "0000000".to_owned(),
            checkout: Some("/tmp/repo".to_owned()),
            checkout_error: None,
        }
    }

    #[test]
    fn orders_cross_repo_dependencies_and_cascades_exclusion_on_conflict()
    -> Result<(), Box<dyn std::error::Error>> {
        let lib_pr = sample_pr("nhooey/lib", 1, "feat-a", "master", "aaa1111");
        let app_pr = sample_pr("nhooey/app", 2, "feat-b", "master", "bbb2222");

        let facts = FactsDocument {
            owner: "nhooey".to_owned(),
            after: vec![AfterEdge {
                pull_request: PrRef::parse("nhooey/app#2")?,
                after: PrRef::parse("nhooey/lib#1")?,
            }],
            repositories: vec![sample_repo("nhooey/app"), sample_repo("nhooey/lib")],
            pull_requests: vec![app_pr, lib_pr],
        };

        let plan = build_plan(&facts, None)?;
        let repo_order: Vec<&str> = plan
            .repositories
            .iter()
            .map(|r| r.repository.as_str())
            .collect();
        assert_eq!(repo_order, vec!["nhooey/lib", "nhooey/app"]);
        assert!(
            plan.pull_requests
                .iter()
                .all(|pr| pr.outcome == PrOutcome::Ready)
        );

        // Now simulate a conflict on nhooe/lib#1; nhooe/app#2 must cascade to Waits.
        let results = TestResults {
            repositories: vec![
                RepoTestResult {
                    repository: "nhooey/lib".to_owned(),
                    default_tip: Some("0000000".to_owned()),
                    combined: Vec::new(),
                    combined_commit: None,
                    test: RepoTestStatus::Passed,
                    test_failed: Vec::new(),
                    conflicts: vec![ConflictEntry {
                        pull_request: PrRef::parse("nhooey/lib#1")?,
                        unit: Some(PrRef::parse("nhooey/lib#1")?),
                        files: vec!["src/b.rs".to_owned(), "src/a.rs".to_owned()],
                        conflicts_with: Vec::new(),
                    }],
                    tested_heads: Vec::new(),
                },
                RepoTestResult {
                    repository: "nhooey/app".to_owned(),
                    default_tip: Some("0000000".to_owned()),
                    combined: vec![PrRef::parse("nhooey/app#2")?],
                    combined_commit: Some("ccc3333".to_owned()),
                    test: RepoTestStatus::Passed,
                    test_failed: Vec::new(),
                    conflicts: Vec::new(),
                    tested_heads: vec![TestedHead {
                        pull_request: PrRef::parse("nhooey/app#2")?,
                        head_commit: "bbb2222".to_owned(),
                    }],
                },
            ],
        };

        let decided = decide_merges(&plan, &results);
        assert!(
            decided
                .pull_requests
                .iter()
                .all(|pr| pr.outcome == PrOutcome::Waits)
        );

        // Emit deterministic conflict work-file with plan enrichment.
        let work_file = build_conflict_work_file(&results, Some(&plan))?;
        assert!(work_file.contains("\"files\":[\"src/a.rs\",\"src/b.rs\"]"));
        assert!(work_file.contains("\"head_branch\":\"feat-a\""));
        assert!(work_file.contains("\"rewrite\":\"git-marshal rewrite --repo nhooey/lib --pr 1\""));
        Ok(())
    }

    #[test]
    fn refuses_unrecorded_closed_pr_but_allows_when_recorded_in_prior_journal()
    -> Result<(), Box<dyn std::error::Error>> {
        let closed_pr = PrFacts {
            state: PrState::Closed,
            ..sample_pr("nhooey/lib", 5, "old", "master", "5555555")
        };

        let facts = FactsDocument {
            owner: "nhooey".to_owned(),
            after: Vec::new(),
            repositories: vec![sample_repo("nhooey/lib")],
            pull_requests: vec![closed_pr],
        };

        assert!(matches!(
            build_plan(&facts, None),
            Err(PlanError::ClosedPullRequestsRefused(_))
        ));

        let prior = replay_events(&[TrainJournalEvent::Departure {
            pull_request: PrRef::parse("nhooey/lib#5")?,
            cause: DepartureCause::Closed,
            detail: None,
            recorded_at: Timestamp::UNIX_EPOCH,
        }]);
        let plan = build_plan(&facts, Some(&prior))?;
        assert_eq!(plan.pull_requests.len(), 1);
        assert_eq!(plan.pull_requests[0].outcome, PrOutcome::Waits);
        Ok(())
    }

    #[test]
    fn enforces_commit_message_format_gate_and_rejects_cycles()
    -> Result<(), Box<dyn std::error::Error>> {
        let bad_msg = PrFacts {
            commits: vec![CommitInfo {
                commit: "1111111".to_owned(),
                message: "Subject without blank separator.\nBody line".to_owned(),
            }],
            ..sample_pr("nhooey/lib", 1, "bad", "master", "1111111")
        };

        let facts = FactsDocument {
            owner: "nhooey".to_owned(),
            after: Vec::new(),
            repositories: vec![sample_repo("nhooey/lib")],
            pull_requests: vec![bad_msg],
        };
        let plan = build_plan(&facts, None)?;
        assert_eq!(plan.pull_requests[0].outcome, PrOutcome::Waits);

        let a = sample_pr("nhooey/lib", 1, "a", "master", "1111111");
        let b = sample_pr("nhooey/lib", 2, "b", "master", "2222222");
        let cyclic = FactsDocument {
            owner: "nhooey".to_owned(),
            after: vec![
                AfterEdge {
                    pull_request: PrRef::parse("nhooey/lib#1")?,
                    after: PrRef::parse("nhooey/lib#2")?,
                },
                AfterEdge {
                    pull_request: PrRef::parse("nhooey/lib#2")?,
                    after: PrRef::parse("nhooey/lib#1")?,
                },
            ],
            repositories: vec![sample_repo("nhooey/lib")],
            pull_requests: vec![a, b],
        };
        assert!(matches!(
            build_plan(&cyclic, None),
            Err(PlanError::Cycle(_))
        ));
        Ok(())
    }
}
