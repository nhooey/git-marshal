//! Read-only `gix` repository edge and pure remote URL parsing.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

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

/// Error returned by the shared `git` subprocess helpers.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("`{command}` failed: {detail}")]
pub struct GitCommandError {
    pub command: String,
    pub detail: String,
}

/// Returns `true` when `git_ref` resolves in `dir` via `git rev-parse -q --verify`.
///
/// # Errors
///
/// Returns [`GitCommandError`] if spawning `git` fails.
pub fn has_git_ref(dir: &Path, git_ref: &str) -> Result<bool, GitCommandError> {
    let output = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "-q", "--verify", git_ref])
        .output()
        .map_err(|err| GitCommandError {
            command: format!("git rev-parse -q --verify {git_ref}"),
            detail: err.to_string(),
        })?;
    Ok(output.status.success())
}

/// Runs `git` with UTF-8 `args` inside `dir`, returning stdout on success.
///
/// # Errors
///
/// Returns [`GitCommandError`] if spawning `git` fails or `git` exits non-zero.
pub fn run_git(dir: &Path, args: &[&str]) -> Result<String, GitCommandError> {
    let os_args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    run_git_os(dir, &os_args)
}

/// Runs `git` with OS-string `args` inside `dir`, returning stdout on success.
///
/// # Errors
///
/// Returns [`GitCommandError`] if spawning `git` fails or `git` exits non-zero.
pub fn run_git_os(dir: &Path, args: &[&OsStr]) -> Result<String, GitCommandError> {
    let display_cmd = args
        .iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>()
        .join(" ");
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|err| GitCommandError {
            command: format!("git {display_cmd}"),
            detail: err.to_string(),
        })?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(GitCommandError {
            command: format!("git {display_cmd}"),
            detail: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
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

    /// Reads an optional `git-marshal.visibility` setting from git config
    /// (`auto`, `public`, `staged-public`, `private`, or `off`).
    #[must_use]
    pub fn local_visibility_override(&self) -> Option<String> {
        self.repo
            .config_snapshot()
            .string("git-marshal.visibility")
            .map(|val| val.to_str_lossy().trim().to_owned())
            .filter(|val| !val.is_empty())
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

    /// Resolves the default range base revision for `base_ref..head_ref`.
    ///
    /// When `refs/remotes/origin/<base_ref>` exists and is ahead of or diverged
    /// from local `<base_ref>` (or local `<base_ref>` does not exist), returns
    /// `origin/<base_ref>` so branches created from `origin/<base_ref>` do not
    /// pull in upstream commits from a stale local `<base_ref>`.
    /// When local `<base_ref>` is strictly ahead of `origin/<base_ref>`, or
    /// diverged with `head_ref` descending only from local `<base_ref>`, keeps
    /// `base_ref`.
    ///
    /// # Errors
    ///
    /// Returns [`GitError::Graph`] if the commit graph cannot be traversed.
    pub fn resolve_default_range_base(
        &self,
        base_ref: &str,
        head_ref: &str,
    ) -> Result<String, GitError> {
        if base_ref.starts_with("origin/") || base_ref.starts_with("refs/") {
            return Ok(base_ref.to_owned());
        }

        let remote_full_ref = format!("refs/remotes/origin/{base_ref}");
        let Ok(remote_id) = self.resolve_commit_id(&remote_full_ref) else {
            return Ok(base_ref.to_owned());
        };
        let remote_short = format!("origin/{base_ref}");

        let Ok(local_id) = self.resolve_commit_id(base_ref) else {
            return Ok(remote_short);
        };

        if local_id == remote_id {
            return Ok(base_ref.to_owned());
        }

        // `origin/<base>` is ahead of stale local `<base>`.
        if self.is_ancestor(local_id, remote_id)? {
            return Ok(remote_short);
        }

        // Local `<base>` is strictly ahead of `origin/<base>`.
        if self.is_ancestor(remote_id, local_id)? {
            return Ok(base_ref.to_owned());
        }

        // Local `<base>` and `origin/<base>` diverged.
        // Keep local `<base>` only if `head_ref` descends from local `<base>` and not `origin/<base>`.
        if let Ok(head_id) = self.resolve_commit_id(head_ref)
            && self.is_ancestor(local_id, head_id)?
            && !self.is_ancestor(remote_id, head_id)?
        {
            return Ok(base_ref.to_owned());
        }

        Ok(remote_short)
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
        self.walk_commit_ids(base_rev, head_rev)?
            .into_iter()
            .map(|id| self.read_commit(id))
            .collect()
    }

    /// Reads `(sha, raw_message)` pairs for all commits reachable from
    /// `head_rev` but not from `base_rev`, ordered oldest-first.
    ///
    /// # Errors
    ///
    /// Returns [`GitError::ResolveRevision`] or [`GitError::Graph`] if either
    /// revision cannot be resolved or traversed.
    pub fn read_raw_commit_range(
        &self,
        base_rev: &str,
        head_rev: &str,
    ) -> Result<Vec<(String, String)>, GitError> {
        self.walk_commit_ids(base_rev, head_rev)?
            .into_iter()
            .map(|id| {
                let commit = self
                    .repo
                    .find_commit(id)
                    .map_err(|err| GitError::Graph(err.to_string()))?;
                let raw_message = commit.message_raw_sloppy().to_str_lossy().into_owned();
                Ok((id.to_string(), raw_message))
            })
            .collect()
    }

    fn walk_commit_ids(
        &self,
        base_rev: &str,
        head_rev: &str,
    ) -> Result<Vec<gix::ObjectId>, GitError> {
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
        Ok(walk_ids.into_iter().rev().collect())
    }

    fn is_ancestor(
        &self,
        ancestor: gix::ObjectId,
        descendant: gix::ObjectId,
    ) -> Result<bool, GitError> {
        if ancestor == descendant {
            return Ok(true);
        }
        let walk = self
            .repo
            .rev_walk([descendant])
            .all()
            .map_err(|err| GitError::Graph(err.to_string()))?;
        for entry in walk {
            let info = entry.map_err(|err| GitError::Graph(err.to_string()))?;
            if info.id == ancestor {
                return Ok(true);
            }
        }
        Ok(false)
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

    #[test]
    fn resolve_default_range_base_prefers_origin_when_local_base_is_stale_with_merges()
    -> Result<(), Box<dyn std::error::Error>> {
        let origin_dir = tempfile::tempdir()?;
        let clone_dir = tempfile::tempdir()?;

        let run_in = |dir: &Path, args: &[&str]| -> Result<(), Box<dyn std::error::Error>> {
            let status = Command::new("git")
                .current_dir(dir)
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

        // Initialize origin with initial commit on master.
        run_in(origin_dir.path(), &["init", "-b", "master"])?;
        std::fs::write(origin_dir.path().join("base.txt"), "v1\n")?;
        run_in(origin_dir.path(), &["add", "base.txt"])?;
        run_in(origin_dir.path(), &["commit", "-m", "Initial commit"])?;

        // Clone into local repo (local master == origin/master).
        run_in(
            clone_dir.path(),
            &["clone", &origin_dir.path().to_string_lossy(), "."],
        )?;

        // Clean repo: local master == origin/master -> keeps "master".
        let local_clean = LocalRepo::discover(clone_dir.path())?;
        assert_eq!(
            local_clean.resolve_default_range_base("master", "master")?,
            "master"
        );

        // Advance origin/master with a merge commit (simulating a merged PR).
        run_in(origin_dir.path(), &["checkout", "-b", "upstream-pr"])?;
        std::fs::write(origin_dir.path().join("upstream.txt"), "pr\n")?;
        run_in(origin_dir.path(), &["add", "upstream.txt"])?;
        run_in(origin_dir.path(), &["commit", "-m", "Upstream change"])?;
        run_in(origin_dir.path(), &["checkout", "master"])?;
        run_in(
            origin_dir.path(),
            &["merge", "--no-ff", "upstream-pr", "-m", "Merge PR #1"],
        )?;

        // Fetch in clone without updating local master, then branch off origin/master.
        run_in(clone_dir.path(), &["fetch", "origin"])?;
        run_in(
            clone_dir.path(),
            &["checkout", "-b", "feat", "origin/master"],
        )?;
        std::fs::write(clone_dir.path().join("feat.txt"), "feature\n")?;
        run_in(clone_dir.path(), &["add", "feat.txt"])?;
        run_in(clone_dir.path(), &["commit", "-m", "Add feature"])?;

        let local = LocalRepo::discover(clone_dir.path())?;
        let resolved_base = local.resolve_default_range_base("master", "feat")?;
        assert_eq!(resolved_base, "origin/master");

        let commits = local.read_commit_range(&resolved_base, "feat")?;
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].subject, "Add feature");
        assert_eq!(commits[0].parents.len(), 1);

        // Diverged local master while feat descends from origin/master -> still prefers origin/master.
        run_in(clone_dir.path(), &["checkout", "master"])?;
        std::fs::write(clone_dir.path().join("stray.txt"), "stray\n")?;
        run_in(clone_dir.path(), &["add", "stray.txt"])?;
        run_in(clone_dir.path(), &["commit", "-m", "Stray local commit"])?;
        run_in(clone_dir.path(), &["checkout", "feat"])?;

        let local_diverged = LocalRepo::discover(clone_dir.path())?;
        assert_eq!(
            local_diverged.resolve_default_range_base("master", "feat")?,
            "origin/master"
        );

        // Local branch ahead of origin/master with feature off local master -> keeps "master".
        run_in(clone_dir.path(), &["checkout", "master"])?;
        run_in(clone_dir.path(), &["reset", "--hard", "origin/master"])?;
        std::fs::write(clone_dir.path().join("local-base.txt"), "local\n")?;
        run_in(clone_dir.path(), &["add", "local-base.txt"])?;
        run_in(clone_dir.path(), &["commit", "-m", "Local base commit"])?;
        run_in(clone_dir.path(), &["checkout", "-b", "stacked-feat"])?;
        std::fs::write(clone_dir.path().join("stacked.txt"), "stacked\n")?;
        run_in(clone_dir.path(), &["add", "stacked.txt"])?;
        run_in(clone_dir.path(), &["commit", "-m", "Stacked feature"])?;

        let local_ahead = LocalRepo::discover(clone_dir.path())?;
        assert_eq!(
            local_ahead.resolve_default_range_base("master", "stacked-feat")?,
            "master"
        );
        let stacked_commits = local_ahead.read_commit_range("master", "stacked-feat")?;
        assert_eq!(stacked_commits.len(), 1);
        assert_eq!(stacked_commits[0].subject, "Stacked feature");
        Ok(())
    }
}
