//! Shared in-memory fake workspace and `PlannedPr` fixture builder for
//! `test_runner` unit tests.

use std::collections::BTreeSet;

use crate::merge::plan::model::{PlannedPr, PrOutcome, PrRef, PrState};

use super::{MergeTrialOutcome, RepoTestWorkspace, TestRunnerError};

#[derive(Debug, Default)]
pub(super) struct FakeWorkspace {
    base_tip: String,
    current_tip: String,
    pub(super) merged_commits: Vec<String>,
    pub(super) all_merge_attempts: Vec<String>,
    pub(super) reset_to_commits: Vec<String>,
    pub(super) conflict_commits: BTreeSet<String>,
    pub(super) failing_commit_sets: Vec<BTreeSet<String>>,
    pub(super) fail_all_tests: bool,
    cleaned_up: bool,
}

impl FakeWorkspace {
    pub(super) fn new(base_tip: &str) -> Self {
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

pub(super) fn planned_pr(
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
