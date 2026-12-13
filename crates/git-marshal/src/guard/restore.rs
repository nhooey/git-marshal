//! Uncommitted-changes restore guard (`worktree-restore-allowed`).
//!
//! Intercepts `git restore` (excluding `--staged` alone) and
//! `git checkout <commit> -- <paths>` when named paths are given with no glob,
//! and blocks when `git status --porcelain=v1 -z -- <paths>` reports
//! uncommitted changes.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::body::guard::{extract_simple_commands, strip_env_and_wrappers};
use crate::guard::{parse_git_global_prefix, resolve_repo_dir};

/// Parsed restore or checkout-paths invocation targeting explicit non-glob
/// paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreTarget {
    pub repo_dirs: Vec<PathBuf>,
    pub subcommand: &'static str,
    pub paths: Vec<String>,
}

/// Effect boundary for checking uncommitted changes on named paths.
pub trait StatusChecker {
    /// Runs `git status --porcelain=v1 -z -- <paths>` in `repo_dir` and
    /// returns raw stdout bytes.
    ///
    /// # Errors
    ///
    /// Returns an error string if the git status check cannot be executed.
    fn porcelain_status(&self, repo_dir: &Path, paths: &[String]) -> Result<Vec<u8>, String>;
}

/// Production [`StatusChecker`] invoking `git status --porcelain=v1 -z -- <paths>`.
#[derive(Debug, Clone, Copy, Default)]
pub struct GitStatusChecker;

impl StatusChecker for GitStatusChecker {
    fn porcelain_status(&self, repo_dir: &Path, paths: &[String]) -> Result<Vec<u8>, String> {
        let output = Command::new("git")
            .current_dir(repo_dir)
            .args(["status", "--porcelain=v1", "-z", "--"])
            .args(paths)
            .output()
            .map_err(|err| format!("failed to run git status: {err}"))?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
        }
        Ok(output.stdout)
    }
}

/// Extracts all `git restore` (excluding `--staged` alone) and
/// `git checkout ... -- <paths>` invocations with explicit non-glob paths from
/// `command_line`.
#[must_use]
pub fn extract_restore_targets(command_line: &str) -> Vec<RestoreTarget> {
    extract_simple_commands(command_line)
        .into_iter()
        .flat_map(|words| inspect_words_for_restore(&words))
        .collect()
}

/// Evaluates `command_line` against `checker`, returning a denial message when
/// any targeted path has uncommitted changes.
#[must_use]
pub fn evaluate_restore_guard<S: StatusChecker>(
    command_line: &str,
    base_cwd: &Path,
    checker: &S,
) -> Option<String> {
    extract_restore_targets(command_line)
        .into_iter()
        .find_map(|target| {
            let repo_dir = resolve_repo_dir(base_cwd, &target.repo_dirs);
            let stdout = checker.porcelain_status(&repo_dir, &target.paths).ok()?;
            if stdout.is_empty() {
                return None;
            }
            let joined = target.paths.join(" ");
            Some(format!(
                "Blocked {} on path(s) with uncommitted changes: {joined}. \
                 Restoring would overwrite local edits; inspect them first with:\n  \
                 git diff -- {joined}",
                target.subcommand
            ))
        })
}

fn inspect_words_for_restore(words: &[String]) -> Vec<RestoreTarget> {
    let stripped = strip_env_and_wrappers(words);
    let Some((program, args)) = stripped.split_first() else {
        return Vec::new();
    };
    let bin = program.rsplit('/').next().unwrap_or(program);

    match bin {
        "git" => parse_git_restore_or_checkout(args).into_iter().collect(),
        "bash" | "sh" | "zsh" => args
            .windows(2)
            .find_map(|pair| (pair[0] == "-c").then_some(pair[1].as_str()))
            .map(extract_restore_targets)
            .unwrap_or_default(),
        "eval" => extract_restore_targets(&args.join(" ")),
        _ => Vec::new(),
    }
}

fn parse_git_restore_or_checkout(args: &[String]) -> Option<RestoreTarget> {
    let (repo_dirs, subcommand, sub_args) = parse_git_global_prefix(args)?;
    match subcommand {
        "restore" => parse_git_restore(repo_dirs, sub_args),
        "checkout" => parse_git_checkout(repo_dirs, sub_args),
        _ => None,
    }
}

fn parse_git_restore(repo_dirs: Vec<PathBuf>, args: &[String]) -> Option<RestoreTarget> {
    let mut has_staged = false;
    let mut has_worktree = false;
    let mut after_double_dash = false;
    let mut paths = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if after_double_dash {
            paths.push(arg.to_owned());
            idx += 1;
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            idx += 1;
            continue;
        }
        if arg == "--staged" || arg == "-S" {
            has_staged = true;
            idx += 1;
        } else if arg == "--worktree" || arg == "-W" {
            has_worktree = true;
            idx += 1;
        } else if arg == "-SW" || arg == "-WS" {
            has_staged = true;
            has_worktree = true;
            idx += 1;
        } else if arg == "--source" || arg == "-s" || arg == "--conflict" {
            idx += 2;
        } else if arg.starts_with('-') {
            idx += 1;
        } else {
            paths.push(arg.to_owned());
            idx += 1;
        }
    }

    if has_staged && !has_worktree {
        return None;
    }

    if !are_named_non_glob_paths(&paths) {
        return None;
    }

    Some(RestoreTarget {
        repo_dirs,
        subcommand: "git restore",
        paths,
    })
}

fn parse_git_checkout(repo_dirs: Vec<PathBuf>, args: &[String]) -> Option<RestoreTarget> {
    let dash_pos = args.iter().position(|arg| arg == "--")?;
    let before = &args[..dash_pos];
    if before
        .iter()
        .any(|arg| matches!(arg.as_str(), "-b" | "-B" | "--orphan"))
    {
        return None;
    }

    let paths: Vec<String> = args[dash_pos + 1..].to_vec();
    if !are_named_non_glob_paths(&paths) {
        return None;
    }

    Some(RestoreTarget {
        repo_dirs,
        subcommand: "git checkout",
        paths,
    })
}

fn are_named_non_glob_paths(paths: &[String]) -> bool {
    !paths.is_empty()
        && paths.iter().all(|path| {
            !path.is_empty()
                && path != "."
                && path != "./"
                && !path.chars().any(|ch| matches!(ch, '*' | '?' | '[' | ']'))
        })
}
