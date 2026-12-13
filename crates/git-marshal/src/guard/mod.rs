//! PreToolUse and git-hook guards: uncommitted-changes restore guard and
//! noise-commit (`fixup!`/`squash!`/`amend!`) detection for `pre-push` and
//! PreToolUse `git push`.

pub mod pre_push;
pub mod restore;

use std::path::{Path, PathBuf};

use crate::body::guard::{GuardMode, denial_message, extract_hook_command, format_hook_output};
use crate::guard::pre_push::{NoiseCommitReader, evaluate_push_noise_guard};
use crate::guard::restore::{StatusChecker, evaluate_restore_guard};

/// Resolves a sequence of `-C <dir>` segments starting from `base_cwd`.
#[must_use]
pub fn resolve_repo_dir(base_cwd: &Path, c_dirs: &[PathBuf]) -> PathBuf {
    c_dirs.iter().fold(base_cwd.to_path_buf(), |acc, dir| {
        if dir.as_os_str().is_empty() {
            acc
        } else if dir.is_absolute() {
            dir.clone()
        } else {
            acc.join(dir)
        }
    })
}

/// Parses leading global `git` options (including `-C <dir>`) before the git
/// subcommand, returning `(c_dirs, subcommand, subcommand_args)`.
#[must_use]
pub fn parse_git_global_prefix(args: &[String]) -> Option<(Vec<PathBuf>, &str, &[String])> {
    let mut c_dirs = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "-C" {
            let dir = args.get(idx + 1)?;
            c_dirs.push(PathBuf::from(dir));
            idx += 2;
        } else if let Some(dir) = arg.strip_prefix("-C") {
            c_dirs.push(PathBuf::from(dir));
            idx += 1;
        } else if matches!(arg, "-c" | "--git-dir" | "--work-tree" | "--namespace") {
            idx += 2;
        } else if arg.starts_with("--git-dir=")
            || arg.starts_with("--work-tree=")
            || arg.starts_with("--namespace=")
            || matches!(
                arg,
                "-p" | "--paginate"
                    | "-P"
                    | "--no-pager"
                    | "--bare"
                    | "--no-replace-objects"
                    | "--literal-pathspecs"
                    | "--glob-pathspecs"
                    | "--noglob-pathspecs"
                    | "--icase-pathspecs"
                    | "--no-optional-locks"
            )
        {
            idx += 1;
        } else if arg.starts_with('-') {
            return None;
        } else {
            return Some((c_dirs, arg, &args[idx + 1..]));
        }
    }

    None
}

/// Evaluates a Claude Code or Antigravity PreToolUse hook JSON payload across
/// all `git-marshal guard` rules:
/// 1. Commit-mirrored PR write guard (`gh pr create/edit`, `gh api`).
/// 2. Uncommitted-changes restore guard (`git restore`, `git checkout -- <paths>`).
/// 3. PreToolUse `git push` noise-commit reminder (`fixup!`/`squash!`/`amend!`).
#[must_use]
pub fn evaluate_guard_payload<S: StatusChecker, N: NoiseCommitReader>(
    payload_json: &str,
    mode: GuardMode,
    base_cwd: &Path,
    default_branch: Option<&str>,
    status_checker: &S,
    noise_reader: &N,
) -> Option<String> {
    if mode == GuardMode::Off {
        return None;
    }

    let input = extract_hook_command(payload_json)?;
    let effective_cwd = input
        .cwd
        .as_deref()
        .map_or_else(|| base_cwd.to_path_buf(), PathBuf::from);

    if let Some(reason) = denial_message(&input.command_line, default_branch) {
        return format_hook_output(mode, reason);
    }

    if let Some(reason) =
        evaluate_restore_guard(&input.command_line, &effective_cwd, status_checker)
    {
        return format_hook_output(mode, reason);
    }

    if let Some(reminder) =
        evaluate_push_noise_guard(&input.command_line, &effective_cwd, noise_reader)
    {
        return format_hook_output(GuardMode::Remind, reminder);
    }

    None
}
