//! Thin git-worktree shell implementing [`RepoTestWorkspace`] over a detached
//! temporary worktree so the user's primary checkout is never modified.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

use super::{MergeTrialOutcome, RepoTestWorkspace, TestRunnerError};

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
}
