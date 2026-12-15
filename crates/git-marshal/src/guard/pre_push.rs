//! Noise-commit (`fixup!`/`squash!`/`amend!`) detection for `git-marshal pre-push`
//! and PreToolUse `git push` in `git-marshal guard`.

use std::path::{Path, PathBuf};
use std::process::Command;

use git_marshal_core::commit::{CommitLintPolicy, CommitViolation, lint_commit_message};

use crate::body::guard::{extract_simple_commands, strip_env_and_wrappers};
use crate::git::LocalRepo;
use crate::guard::{parse_git_global_prefix, resolve_repo_dir};

const ZERO_OID_40: &str = "0000000000000000000000000000000000000000";

/// One ref-update line passed by git on stdin to a `pre-push` hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrePushRefUpdate {
    pub local_ref: String,
    pub local_oid: String,
    pub remote_ref: String,
    pub remote_oid: String,
}

/// Aggregated result of evaluating `pre-push` ref updates for noise commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrePushOutcome {
    pub messages: Vec<String>,
    pub should_block: bool,
}

/// Parsed `git push` invocation extracted from a PreToolUse shell command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitPushTarget {
    pub repo_dirs: Vec<PathBuf>,
}

/// Effect boundary for reading raw commit messages `(sha, raw_message)` in a
/// revision range or unpushed branch tip.
pub trait NoiseCommitReader {
    /// Reads `(sha, raw_message)` pairs for unpushed commits in `repo_dir`.
    ///
    /// # Errors
    ///
    /// Returns an error string if the repository or range cannot be read.
    fn read_unpushed_commits(&self, repo_dir: &Path) -> Result<Vec<(String, String)>, String>;

    /// Reads `(sha, raw_message)` pairs for an explicit `base..head` range in
    /// `repo_dir`.
    ///
    /// # Errors
    ///
    /// Returns an error string if the repository or range cannot be read.
    fn read_range_commits(
        &self,
        repo_dir: &Path,
        base_rev: &str,
        head_rev: &str,
    ) -> Result<Vec<(String, String)>, String>;
}

/// Production [`NoiseCommitReader`] backed by `gix` via [`LocalRepo`].
#[derive(Debug, Clone, Copy, Default)]
pub struct LocalNoiseCommitReader;

impl NoiseCommitReader for LocalNoiseCommitReader {
    fn read_unpushed_commits(&self, repo_dir: &Path) -> Result<Vec<(String, String)>, String> {
        let local = LocalRepo::discover(repo_dir).map_err(|err| err.to_string())?;
        if let Ok(commits) = local.read_raw_commit_range("@{push}", "HEAD") {
            return Ok(commits);
        }
        if let Ok(commits) = local.read_raw_commit_range("@{upstream}", "HEAD") {
            return Ok(commits);
        }
        let default_branch = local.default_branch().map_err(|err| err.to_string())?;
        let head = local.current_branch().unwrap_or_else(|_| "HEAD".to_owned());
        let base = local
            .resolve_default_range_base(&default_branch, &head)
            .map_err(|err| err.to_string())?;
        local
            .read_raw_commit_range(&base, "HEAD")
            .map_err(|err| err.to_string())
    }

    fn read_range_commits(
        &self,
        repo_dir: &Path,
        base_rev: &str,
        head_rev: &str,
    ) -> Result<Vec<(String, String)>, String> {
        let local = LocalRepo::discover(repo_dir).map_err(|err| err.to_string())?;
        local
            .read_raw_commit_range(base_rev, head_rev)
            .map_err(|err| err.to_string())
    }
}

/// Returns `(short_sha, violation)` for every commit in `commits` carrying a
/// `fixup!`, `squash!`, or `amend!` subject prefix, sharing
/// [`CommitViolation::FixupOrSquashPrefix`] detection with
/// `git-marshal-core::commit`.
#[must_use]
pub fn detect_noise_commits(commits: &[(String, String)]) -> Vec<(String, CommitViolation)> {
    let policy = CommitLintPolicy::skill();
    commits
        .iter()
        .flat_map(|(sha, raw_message)| {
            let short_sha = sha.get(..7).unwrap_or(sha).to_owned();
            lint_commit_message(raw_message, &policy)
                .into_iter()
                .filter(|violation| {
                    matches!(violation, CommitViolation::FixupOrSquashPrefix { .. })
                })
                .map(move |violation| (short_sha.clone(), violation))
        })
        .collect()
}

/// Effect boundary for checking whether `ancestor` is an ancestor of `descendant`.
pub trait AncestorChecker {
    /// Returns `true` when `ancestor` is an ancestor of `descendant` in `repo_dir`.
    fn is_ancestor(&self, repo_dir: &Path, ancestor: &str, descendant: &str) -> bool;
}

/// Production [`AncestorChecker`] backed by `git merge-base --is-ancestor`.
#[derive(Debug, Clone, Copy, Default)]
pub struct GitAncestorChecker;

impl AncestorChecker for GitAncestorChecker {
    fn is_ancestor(&self, repo_dir: &Path, ancestor: &str, descendant: &str) -> bool {
        Command::new("git")
            .current_dir(repo_dir)
            .args(["merge-base", "--is-ancestor", ancestor, descendant])
            .output()
            .is_ok_and(|out| out.status.success())
    }
}

/// Parses all git `pre-push` stdin lines (`<local ref> <local sha> <remote ref>
/// <remote sha>`), including branch deletions where `local_oid` is all-zeros.
#[must_use]
pub fn parse_pre_push_stdin_all(stdin_text: &str) -> Vec<PrePushRefUpdate> {
    stdin_text
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let local_ref = parts.next()?.to_owned();
            let local_oid = parts.next()?.to_owned();
            let remote_ref = parts.next()?.to_owned();
            let remote_oid = parts.next()?.to_owned();
            Some(PrePushRefUpdate {
                local_ref,
                local_oid,
                remote_ref,
                remote_oid,
            })
        })
        .collect()
}

/// Parses git's `pre-push` stdin lines (`<local ref> <local sha> <remote ref>
/// <remote sha>`), skipping blank lines and branch deletions.
#[must_use]
pub fn parse_pre_push_stdin(stdin_text: &str) -> Vec<PrePushRefUpdate> {
    parse_pre_push_stdin_all(stdin_text)
        .into_iter()
        .filter(|update| !is_zero_oid(&update.local_oid))
        .collect()
}

/// Refuses deleting or non-fast-forward rewriting the remote's default branch
/// (absorbing `git-skills/scripts/pre-push`).
#[must_use]
pub fn evaluate_default_branch_protection<A: AncestorChecker>(
    repo_dir: &Path,
    remote: &str,
    updates: &[PrePushRefUpdate],
    default_branch: Option<&str>,
    checker: &A,
) -> Vec<String> {
    updates
        .iter()
        .filter_map(|update| {
            let branch = update
                .remote_ref
                .strip_prefix("refs/heads/")
                .unwrap_or(&update.remote_ref);
            let is_default = match default_branch {
                Some(expected) => branch == expected,
                None => branch == "master" || branch == "main",
            };
            if !is_default {
                return None;
            }
            if is_zero_oid(&update.local_oid) {
                return Some(format!(
                    "pre-push: refusing to delete {branch}, the default branch of {remote}"
                ));
            }
            if is_zero_oid(&update.remote_oid) {
                return None;
            }
            if !checker.is_ancestor(repo_dir, &update.remote_oid, &update.local_oid) {
                return Some(format!(
                    "pre-push: refusing to rewrite {branch}, the default branch of {remote}"
                ));
            }
            None
        })
        .collect()
}

/// Returns `true` when `subject` matches the throwaway noise patterns from
/// `detect-noise-commits.sh` (`fixup!`, `squash!`, `amend!`, `wip`, `oops`,
/// `typo`, `fix typo`, `temp`, `tmp`, `test`, `asdf`, `stash`, `debug`,
/// `revert me`, `do not merge`, or self-referential fixup phrases).
#[must_use]
pub fn is_throwaway_noise_subject(subject: &str) -> bool {
    let lower = subject.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }

    const EXACT_PREFIXES: &[&str] = &[
        "fixup!",
        "squash!",
        "amend!",
        "oops",
        "typo",
        "fix typo",
        "asdf",
        "stash",
        "revert me",
        "do not merge",
    ];
    if EXACT_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return true;
    }

    const WORD_BOUNDARY_PREFIXES: &[&str] = &["wip", "temp", "tmp", "test", "debug"];
    if WORD_BOUNDARY_PREFIXES.iter().any(|word| {
        lower.strip_prefix(word).is_some_and(|rest| {
            rest.is_empty()
                || !rest
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        })
    }) {
        return true;
    }

    const PHRASES: &[&str] = &[
        "fix previous",
        "fix the previous",
        "fixing previous",
        "fixing the previous",
        "fix last",
        "fix the last",
        "fixing last",
        "fixing the last",
        "fix prior",
        "fix the prior",
        "fixing prior",
        "fixing the prior",
        "fix above",
        "fix the above",
        "fixing above",
        "fixing the above",
        "actually fix",
        "actually work",
        "actually compile",
        "make it compile",
        "make it work",
        "make it build",
        "made it compile",
        "made it work",
        "made it build",
        "more fixes",
        "more tweaks",
        "minor fix",
        "minor tweak",
    ];
    PHRASES.iter().any(|phrase| lower.contains(phrase))
}

/// Returns `true` when `oid` is an all-zero git object ID (used by `pre-push`
/// for deletions or newly created remote branches).
#[must_use]
pub fn is_zero_oid(oid: &str) -> bool {
    oid == ZERO_OID_40 || (!oid.is_empty() && oid.bytes().all(|b| b == b'0'))
}

/// Returns `true` when pushing to `remote_ref` should block on noise commits
/// (default branch `master`/`main` or repo default branch, or a branch with an
/// open PR).
#[must_use]
pub fn is_protected_push_branch(
    remote_ref: &str,
    default_branch: Option<&str>,
    has_open_pr: bool,
) -> bool {
    if has_open_pr {
        return true;
    }
    let short = remote_ref.strip_prefix("refs/heads/").unwrap_or(remote_ref);
    short == "master" || short == "main" || default_branch.is_some_and(|default| short == default)
}

/// Evaluates `pre-push` ref updates against `reader`, returning formatted
/// `commit-msg (`git-hygiene-and-workflows`)` diagnostics and whether the push
/// should be blocked.
#[must_use]
pub fn evaluate_pre_push<N: NoiseCommitReader>(
    repo_dir: &Path,
    updates: &[PrePushRefUpdate],
    default_branch: Option<&str>,
    default_range_base: &str,
    has_open_pr: bool,
    reader: &N,
) -> PrePushOutcome {
    let mut messages = Vec::new();
    let mut should_block = false;

    for update in updates {
        let base_rev = if is_zero_oid(&update.remote_oid) {
            default_range_base
        } else {
            update.remote_oid.as_str()
        };
        let Ok(commits) = reader.read_range_commits(repo_dir, base_rev, &update.local_oid) else {
            continue;
        };
        let noise = detect_noise_commits(&commits);
        if noise.is_empty() {
            continue;
        }
        if is_protected_push_branch(&update.remote_ref, default_branch, has_open_pr) {
            should_block = true;
        }
        for (short_sha, violation) in noise {
            messages.push(violation.format_skill_message_for_commit(&short_sha));
        }
    }

    PrePushOutcome {
        messages,
        should_block,
    }
}

/// Extracts all `git push` invocations from `command_line`.
#[must_use]
pub fn extract_git_push_targets(command_line: &str) -> Vec<GitPushTarget> {
    extract_simple_commands(command_line)
        .into_iter()
        .flat_map(|words| inspect_words_for_push(&words))
        .collect()
}

/// Evaluates PreToolUse `git push` commands in `command_line`, returning a
/// reminder message when unpushed commits contain `fixup!`/`squash!`/`amend!`
/// prefixes or throwaway noise subjects (absorbing `detect-noise-commits.sh`).
#[must_use]
pub fn evaluate_push_noise_guard<N: NoiseCommitReader>(
    command_line: &str,
    base_cwd: &Path,
    reader: &N,
) -> Option<String> {
    let targets = extract_git_push_targets(command_line);
    if targets.is_empty() {
        return None;
    }

    let messages: Vec<String> = targets
        .into_iter()
        .flat_map(|target| {
            let repo_dir = resolve_repo_dir(base_cwd, &target.repo_dirs);
            let commits = reader.read_unpushed_commits(&repo_dir).unwrap_or_default();
            let mut out: Vec<String> = detect_noise_commits(&commits)
                .into_iter()
                .map(|(short_sha, violation)| violation.format_skill_message_for_commit(&short_sha))
                .collect();

            let throwaway_subjects: Vec<String> = commits
                .iter()
                .filter_map(|(_, raw_message)| {
                    let subject = raw_message.lines().next().unwrap_or("").trim();
                    let lower = subject.to_ascii_lowercase();
                    let is_fixup_prefix = lower.starts_with("fixup!")
                        || lower.starts_with("squash!")
                        || lower.starts_with("amend!");
                    (!is_fixup_prefix && is_throwaway_noise_subject(subject))
                        .then(|| format!("  - {subject}"))
                })
                .collect();

            if !throwaway_subjects.is_empty() {
                let count = throwaway_subjects.len();
                let listed = throwaway_subjects.join("\n");
                out.push(format!(
                    "`git-hygiene-and-workflows`: {count} unpushed commit subject(s) look like throwaway noise:\n\n\
                     {listed}\n\n\
                     Consider squashing these into their parent (or amending forward) before pushing \
                     — mark them `fixup` in `git rebase -i <base>`, or for a new follow-up use \
                     `git commit --fixup=<sha>` + `git rebase --autosquash <base>`. \
                     Preserve any real lesson in the surviving commit's body. This is a nudge, not a block; \
                     keep a commit standalone if it is genuinely a separate concern."
                ));
            }
            out
        })
        .collect();

    (!messages.is_empty()).then(|| messages.join("\n"))
}

fn inspect_words_for_push(words: &[String]) -> Vec<GitPushTarget> {
    let stripped = strip_env_and_wrappers(words);
    let Some((program, args)) = stripped.split_first() else {
        return Vec::new();
    };
    let bin = program.rsplit('/').next().unwrap_or(program);

    match bin {
        "git" => parse_git_global_prefix(args)
            .filter(|(_, subcommand, _)| *subcommand == "push")
            .map(|(repo_dirs, _, _)| GitPushTarget { repo_dirs })
            .into_iter()
            .collect(),
        "bash" | "sh" | "zsh" => args
            .windows(2)
            .find_map(|pair| (pair[0] == "-c").then_some(pair[1].as_str()))
            .map(extract_git_push_targets)
            .unwrap_or_default(),
        "eval" => extract_git_push_targets(&args.join(" ")),
        _ => Vec::new(),
    }
}
