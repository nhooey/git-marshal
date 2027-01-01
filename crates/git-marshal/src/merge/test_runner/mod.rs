//! Throwaway-branch combined test runner with conflict exclusion and bisection.

mod aggregate;
mod bisect;
mod execute;
#[cfg(test)]
mod test_support;
mod worktree;

use thiserror::Error;

pub use aggregate::{
    TestProgress, expand_excluded_dependents, run_plan_combined_tests,
    run_plan_combined_tests_with_progress,
};
pub use bisect::{BisectOutcome, bisect_failing_units, split_for_bisect};
pub use execute::{run_repository_combined_test, run_repository_combined_test_with_progress};
pub use worktree::GitWorktreeWorkspace;

/// Step name emitted while preparing the throwaway branch and merging candidate units.
pub const STEP_MERGE_CANDIDATES: &str = "merge-candidates";

/// Step name emitted while running the combined repository test command.
pub const STEP_TEST: &str = "test";

/// Step name emitted while bisecting a failing combined test result.
pub const STEP_BISECT: &str = "bisect";

/// Step name emitted once a repository finishes combined testing.
pub const STEP_COMPLETE: &str = "complete";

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
