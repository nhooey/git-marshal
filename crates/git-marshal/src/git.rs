//! Read-only `gix` repository edge and pure remote URL parsing.

use std::collections::BTreeSet;
use std::path::Path;

use git_marshal_core::commit::parse_commit_message;
use git_marshal_core::forge::RepoId;
use gix::bstr::ByteSlice;
use thiserror::Error;

use crate::sync::policy::RangeCommit;

/// Errors reading local git state through `gix`.
#[derive(Debug, Error)]
pub enum GitError {
    #[error("failed to discover git repository from {path}: {detail}")]
    Discover { path: String, detail: String },
    #[error("HEAD is detached; pass --head <branch> explicitly")]
    DetachedHead,
    #[error("could not determine default branch; pass --base <branch> explicitly")]
    NoDefaultBranch,
    #[error("could not parse GitHub repository slug from origin URL `{0}`")]
    UnsupportedRemoteUrl(String),
    #[error("revision `{0}` could not be resolved: {1}")]
    ResolveRevision(String, String),
    #[error("failed to read git commit graph: {0}")]
    Graph(String),
}

/// Parses a GitHub SSH or HTTPS remote URL into a [`RepoId`].
///
/// Supports `git@github.com:owner/repo.git`, `ssh://git@github.com/owner/repo.git`,
/// and `https://github.com/owner/repo(.git)`.
///
/// # Errors
///
/// Returns [`GitError::UnsupportedRemoteUrl`] if `url` does not contain a
/// `github.com` owner/repo pair.
pub fn parse_github_remote_url(url: &str) -> Result<RepoId, GitError> {
    let trimmed = url.trim().trim_end_matches('/');
    let path = if let Some(rest) = trimmed.strip_prefix("git@github.com:") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("ssh://git@github.com/") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("https://github.com/") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("http://github.com/") {
        rest
    } else {
        return Err(GitError::UnsupportedRemoteUrl(url.to_owned()));
    };

    let clean = path.strip_suffix(".git").unwrap_or(path);
    RepoId::parse(clean).map_err(|_| GitError::UnsupportedRemoteUrl(url.to_owned()))
}

/// Read-only view of a local git checkout backed by `gix`.
pub struct LocalRepo {
    repo: gix::Repository,
}

impl LocalRepo {
    /// Discovers and opens the git repository containing `dir`.
    ///
    /// # Errors
    ///
    /// Returns [`GitError::Discover`] if no repository is found.
    pub fn discover(dir: &Path) -> Result<Self, GitError> {
        let repo = gix::discover(dir).map_err(|err| GitError::Discover {
            path: dir.display().to_string(),
            detail: err.to_string(),
        })?;
        Ok(Self { repo })
    }

    /// Returns the working tree root directory, if this is a non-bare checkout.
    #[must_use]
    pub fn workdir(&self) -> Option<&Path> {
        self.repo.workdir()
    }

    /// Returns the short name of the currently checked-out branch.
    ///
    /// # Errors
    ///
    /// Returns [`GitError::DetachedHead`] when `HEAD` is detached.
    pub fn current_branch(&self) -> Result<String, GitError> {
        let head = self
            .repo
            .head()
            .map_err(|err| GitError::Graph(err.to_string()))?;
        let name = head.referent_name().ok_or(GitError::DetachedHead)?;
        Ok(name.shorten().to_str_lossy().into_owned())
    }

    /// Reads the default branch from `refs/remotes/origin/HEAD`, falling back
    /// to `main` or `master` if present locally.
    ///
    /// # Errors
    ///
    /// Returns [`GitError::NoDefaultBranch`] if no default branch can be
    /// inferred.
    pub fn default_branch(&self) -> Result<String, GitError> {
        if let Ok(origin_head) = self.repo.find_reference("refs/remotes/origin/HEAD")
            && let gix::refs::TargetRef::Symbolic(target) = origin_head.target()
            && let Some(short) = target
                .as_bstr()
                .to_str_lossy()
                .strip_prefix("refs/remotes/origin/")
        {
            return Ok(short.to_owned());
        }

        for candidate in ["main", "master"] {
            if self
                .repo
                .try_find_reference(&format!("refs/remotes/origin/{candidate}"))
                .ok()
                .flatten()
                .is_some()
                || self
                    .repo
                    .try_find_reference(&format!("refs/heads/{candidate}"))
                    .ok()
                    .flatten()
                    .is_some()
            {
                return Ok(candidate.to_owned());
            }
        }

        Err(GitError::NoDefaultBranch)
    }

    /// Resolves the `origin` remote URL into a GitHub [`RepoId`].
    ///
    /// # Errors
    ///
    /// Returns [`GitError::UnsupportedRemoteUrl`] when `origin` is missing or
    /// not a GitHub URL.
    pub fn origin_repo_id(&self) -> Result<RepoId, GitError> {
        let remote = self
            .repo
            .find_remote("origin")
            .map_err(|err| GitError::UnsupportedRemoteUrl(err.to_string()))?;
        let url = remote
            .url(gix::remote::Direction::Fetch)
            .ok_or_else(|| GitError::UnsupportedRemoteUrl("origin has no fetch URL".to_owned()))?;
        parse_github_remote_url(&url.to_bstring().to_str_lossy())
    }

    /// Reads all commits reachable from `head_rev` but not from `base_rev`,
    /// ordered oldest-first.
    ///
    /// # Errors
    ///
    /// Returns [`GitError::ResolveRevision`] or [`GitError::Graph`] if either
    /// revision cannot be resolved or traversed.
    pub fn read_commit_range(
        &self,
        base_rev: &str,
        head_rev: &str,
    ) -> Result<Vec<RangeCommit>, GitError> {
        let base_id = self.resolve_commit_id(base_rev)?;
        let head_id = self.resolve_commit_id(head_rev)?;

        let hidden: BTreeSet<gix::ObjectId> = self
            .repo
            .rev_walk([base_id])
            .all()
            .map_err(|err| GitError::Graph(err.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| GitError::Graph(err.to_string()))?
            .into_iter()
            .map(|info| info.id)
            .collect();

        let walk_ids: Vec<gix::ObjectId> = self
            .repo
            .rev_walk([head_id])
            .with_hidden(hidden.iter().copied())
            .all()
            .map_err(|err| GitError::Graph(err.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| GitError::Graph(err.to_string()))?
            .into_iter()
            .map(|info| info.id)
            .collect();

        // `rev_walk` yields newest-first; reverse to return oldest-first.
        walk_ids
            .into_iter()
            .rev()
            .map(|id| self.read_commit(id))
            .collect()
    }

    fn resolve_commit_id(&self, rev: &str) -> Result<gix::ObjectId, GitError> {
        let spec = self
            .repo
            .rev_parse_single(rev)
            .map_err(|err| GitError::ResolveRevision(rev.to_owned(), err.to_string()))?;
        let obj = spec
            .object()
            .map_err(|err| GitError::ResolveRevision(rev.to_owned(), err.to_string()))?;
        let commit = obj
            .peel_to_commit()
            .map_err(|err| GitError::ResolveRevision(rev.to_owned(), err.to_string()))?;
        Ok(commit.id)
    }

    fn read_commit(&self, id: gix::ObjectId) -> Result<RangeCommit, GitError> {
        let commit = self
            .repo
            .find_commit(id)
            .map_err(|err| GitError::Graph(err.to_string()))?;
        let parents: Vec<String> = commit.parent_ids().map(|pid| pid.to_string()).collect();
        let raw_message = commit.message_raw_sloppy().to_str_lossy().into_owned();
        let parsed = parse_commit_message(&raw_message);
        let raw_body = raw_message
            .split_once("\n\n")
            .map_or_else(String::new, |(_, rest)| rest.trim().to_owned());

        Ok(RangeCommit {
            sha: id.to_string(),
            parents,
            subject: parsed.subject,
            body: parsed.body,
            raw_body,
            trailers: parsed.trailers,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn parses_ssh_and_https_github_urls() -> Result<(), GitError> {
        let expected = RepoId {
            owner: "nhooey".to_owned(),
            name: "git-marshal".to_owned(),
        };
        assert_eq!(
            parse_github_remote_url("git@github.com:nhooey/git-marshal.git")?,
            expected
        );
        assert_eq!(
            parse_github_remote_url("https://github.com/nhooey/git-marshal.git")?,
            expected
        );
        assert_eq!(
            parse_github_remote_url("ssh://git@github.com/nhooey/git-marshal")?,
            expected
        );
        assert!(parse_github_remote_url("https://gitlab.com/a/b.git").is_err());
        Ok(())
    }

    #[test]
    fn reads_commit_range_oldest_first_from_real_repo() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let run = |args: &[&str]| -> Result<(), Box<dyn std::error::Error>> {
            let status = Command::new("git")
                .current_dir(dir.path())
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .args(args)
                .status()?;
            if !status.success() {
                return Err(format!("git {args:?} failed").into());
            }
            Ok(())
        };

        run(&["init", "-b", "master"])?;
        std::fs::write(dir.path().join("a.txt"), "base\n")?;
        run(&["add", "a.txt"])?;
        run(&["commit", "-m", "Initial commit"])?;

        run(&["checkout", "-b", "feat"])?;
        std::fs::write(dir.path().join("b.txt"), "one\n")?;
        run(&["add", "b.txt"])?;
        run(&["commit", "-m", "First feature commit\n\nBody one."])?;

        std::fs::write(dir.path().join("c.txt"), "two\n")?;
        run(&["add", "c.txt"])?;
        run(&[
            "commit",
            "-m",
            "Second feature commit\n\nBody two.\n\nMulti-commit: refactor-split",
        ])?;

        let local = LocalRepo::discover(dir.path())?;
        assert_eq!(local.current_branch()?, "feat");
        assert_eq!(local.default_branch()?, "master");

        let commits = local.read_commit_range("master", "feat")?;
        assert_eq!(commits.len(), 2);
        assert_eq!(commits[0].subject, "First feature commit");
        assert_eq!(commits[1].subject, "Second feature commit");
        assert_eq!(commits[1].trailers.len(), 1);
        Ok(())
    }
}
