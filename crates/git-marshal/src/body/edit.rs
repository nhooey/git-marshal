//! Optimistic-concurrency pull request body updates (`git-marshal edit-body`).

use std::path::{Path, PathBuf};
use std::process::Command;

use git_marshal_core::forge::{Forge, ForgeError, RepoId, UpdatePullRequest};
use git_marshal_core::stack::PrNumber;
use thiserror::Error;

/// Result of attempting an optimistic-concurrency body edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditBodyOutcome {
    /// Live body matched `base`, so `new_body` was PATCHed to the forge.
    Saved,
    /// Live body diverged from `base`; nothing was written to the forge, and a
    /// three-way merge was written to `merged_path`.
    Diverged {
        live_path: PathBuf,
        merged_path: PathBuf,
        had_conflicts: bool,
    },
}

/// Errors produced by `edit-body`.
#[derive(Debug, Error)]
pub enum EditBodyError {
    #[error(transparent)]
    Forge(#[from] ForgeError),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to invoke git merge-file: {0}")]
    MergeCommand(String),
}

/// Pure comparison used to decide whether the live body has changed since
/// `base`, normalizing CRLF and trailing blank lines.
#[must_use]
pub fn bodies_match_base(base: &str, live: &str) -> bool {
    normalize_for_base_check(base) == normalize_for_base_check(live)
}

fn normalize_for_base_check(text: &str) -> String {
    text.replace("\r\n", "\n").trim_end_matches('\n').to_owned()
}

/// Fetches the live pull request body through `forge`; if it matches `base_body`
/// (ignoring CRLF and trailing newlines), PATCHes `new_body` and returns
/// [`EditBodyOutcome::Saved`]. Otherwise writes the live body to `live_out` and
/// runs `git merge-file` into `merged_out` without mutating the forge.
///
/// # Errors
///
/// Returns [`EditBodyError`] on forge or filesystem failure.
pub fn edit_body_optimistic<F: Forge>(
    forge: &mut F,
    repo: &RepoId,
    number: PrNumber,
    base_path: &Path,
    new_path: &Path,
    live_out: &Path,
    merged_out: &Path,
) -> Result<EditBodyOutcome, EditBodyError> {
    let base_body = read_text(base_path)?;
    let new_body = read_text(new_path)?;

    let live_pr = forge.get_pull_request(repo, number)?;
    let live_body = live_pr.body.replace("\r\n", "\n");

    if bodies_match_base(&base_body, &live_body) {
        forge.update_pull_request(
            repo,
            number,
            &UpdatePullRequest {
                body: Some(new_body),
                ..UpdatePullRequest::default()
            },
        )?;
        return Ok(EditBodyOutcome::Saved);
    }

    write_text(live_out, &live_body)?;
    write_text(merged_out, &new_body)?;

    let output = Command::new("git")
        .args(["merge-file", "-L", "draft", "-L", "base", "-L", "live"])
        .arg(merged_out)
        .arg(base_path)
        .arg(live_out)
        .output()
        .map_err(|err| EditBodyError::MergeCommand(err.to_string()))?;

    let exit_code = output.status.code().unwrap_or(-1);
    if exit_code < 0 {
        return Err(EditBodyError::MergeCommand(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }

    Ok(EditBodyOutcome::Diverged {
        live_path: live_out.to_path_buf(),
        merged_path: merged_out.to_path_buf(),
        had_conflicts: exit_code > 0,
    })
}

fn read_text(path: &Path) -> Result<String, EditBodyError> {
    std::fs::read_to_string(path).map_err(|source| EditBodyError::Io {
        path: path.to_path_buf(),
        source,
    })
}

fn write_text(path: &Path, content: &str) -> Result<(), EditBodyError> {
    std::fs::write(path, content).map_err(|source| EditBodyError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use git_marshal_core::forge::{CreatePullRequest, FakeForge};

    #[test]
    fn saves_when_live_body_matches_base_and_merges_when_diverged()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let mut forge = FakeForge::new();

        let pr = forge.create_pull_request(
            &repo,
            &CreatePullRequest {
                title: "Initial".to_owned(),
                body: "Line 1\r\nLine 2\r\n".to_owned(),
                head_ref: "feat".to_owned(),
                base_ref: "master".to_owned(),
                is_draft: false,
            },
        )?;

        let base_path = dir.path().join("base.md");
        let new_path = dir.path().join("new.md");
        let live_out = dir.path().join("live.md");
        let merged_out = dir.path().join("new.md.merged");

        std::fs::write(&base_path, "Line 1\nLine 2\n")?;
        std::fs::write(&new_path, "Line 1\nLine 2\nLine 3\n")?;

        let saved = edit_body_optimistic(
            &mut forge,
            &repo,
            pr.number,
            &base_path,
            &new_path,
            &live_out,
            &merged_out,
        )?;
        assert_eq!(saved, EditBodyOutcome::Saved);
        assert_eq!(
            forge.get_pull_request(&repo, pr.number)?.body,
            "Line 1\nLine 2\nLine 3\n"
        );

        // Concurrent edit happens on GitHub; base_path is now stale.
        forge.update_pull_request(
            &repo,
            pr.number,
            &UpdatePullRequest {
                body: "Line 0\nLine 1\nLine 2\n".to_owned().into(),
                ..UpdatePullRequest::default()
            },
        )?;

        let diverged = edit_body_optimistic(
            &mut forge,
            &repo,
            pr.number,
            &base_path,
            &new_path,
            &live_out,
            &merged_out,
        )?;
        assert!(matches!(
            diverged,
            EditBodyOutcome::Diverged {
                had_conflicts: false,
                ..
            }
        ));
        let merged = std::fs::read_to_string(&merged_out)?;
        assert!(merged.contains("Line 0"));
        assert!(merged.contains("Line 3"));
        Ok(())
    }
}
