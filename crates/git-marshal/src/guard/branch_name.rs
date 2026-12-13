//! PreToolUse branch-name guard (`S6e` / `git-hygiene-and-workflows`).
//!
//! Emits a non-blocking `remind` when creating branches via `git switch -c|--create`,
//! `git checkout -b|-B`, `git worktree add -b`, or `git branch <name>` with a
//! non-hygienic branch name.

use std::path::{Path, PathBuf};
use std::process::Command;

use git_marshal_core::branch::{format_branch_name_reminder, validate_branch_name};

use crate::body::guard::{extract_simple_commands, strip_env_and_wrappers};
use crate::guard::{parse_git_global_prefix, resolve_repo_dir};

/// Parsed branch-creation command targeting a new branch name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchCreation {
    pub repo_dirs: Vec<PathBuf>,
    pub name: String,
}

/// Effect boundary for listing existing local branch names.
pub trait BranchListReader {
    /// Returns local branch names (`refs/heads/*`) in `repo_dir`.
    fn list_local_branches(&self, repo_dir: &Path) -> Vec<String>;
}

/// Production [`BranchListReader`] using `git for-each-ref`.
#[derive(Debug, Clone, Copy, Default)]
pub struct GitBranchListReader;

impl BranchListReader for GitBranchListReader {
    fn list_local_branches(&self, repo_dir: &Path) -> Vec<String> {
        let Ok(output) = Command::new("git")
            .current_dir(repo_dir)
            .args(["for-each-ref", "--format=%(refname:short)", "refs/heads/"])
            .output()
        else {
            return Vec::new();
        };
        if !output.status.success() {
            return Vec::new();
        }
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect()
    }
}

/// Extracts all branch-creation invocations from `command_line`.
#[must_use]
pub fn extract_branch_creations(command_line: &str) -> Vec<BranchCreation> {
    extract_simple_commands(command_line)
        .into_iter()
        .flat_map(|words| inspect_words_for_branch_creation(&words))
        .collect()
}

/// Evaluates branch-creation commands in `command_line` and returns a reminder
/// string if any new branch name fails [`validate_branch_name`].
#[must_use]
pub fn evaluate_branch_name_guard<B: BranchListReader>(
    command_line: &str,
    base_cwd: &Path,
    reader: &B,
) -> Option<String> {
    let messages: Vec<String> = extract_branch_creations(command_line)
        .into_iter()
        .filter_map(|creation| {
            let repo_dir = resolve_repo_dir(base_cwd, &creation.repo_dirs);
            let existing = reader.list_local_branches(&repo_dir);
            let issues = validate_branch_name(&creation.name, &existing);
            (!issues.is_empty()).then(|| format_branch_name_reminder(&creation.name, &issues))
        })
        .collect();

    (!messages.is_empty()).then(|| messages.join("\n"))
}

fn inspect_words_for_branch_creation(words: &[String]) -> Vec<BranchCreation> {
    let stripped = strip_env_and_wrappers(words);
    let Some((program, args)) = stripped.split_first() else {
        return Vec::new();
    };
    let bin = program.rsplit('/').next().unwrap_or(program);

    match bin {
        "git" => parse_git_branch_creation(args).into_iter().collect(),
        "bash" | "sh" | "zsh" => args
            .windows(2)
            .find_map(|pair| (pair[0] == "-c").then_some(pair[1].as_str()))
            .map(extract_branch_creations)
            .unwrap_or_default(),
        "eval" => extract_branch_creations(&args.join(" ")),
        _ => Vec::new(),
    }
}

fn parse_git_branch_creation(args: &[String]) -> Option<BranchCreation> {
    let (repo_dirs, subcommand, sub_args) = parse_git_global_prefix(args)?;
    let name = match subcommand {
        "switch" => parse_flag_value(sub_args, &["-c", "-C", "--create", "--force-create"])?,
        "checkout" => parse_flag_value(sub_args, &["-b", "-B"])?,
        "worktree" => {
            let (first, rest) = sub_args.split_first()?;
            if first != "add" {
                return None;
            }
            parse_flag_value(rest, &["-b", "-B"])?
        }
        "branch" => parse_git_branch_create_name(sub_args)?,
        _ => return None,
    };

    Some(BranchCreation { repo_dirs, name })
}

fn parse_flag_value(args: &[String], flags: &[&str]) -> Option<String> {
    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            break;
        }
        if flags.contains(&arg) {
            return args.get(idx + 1).cloned();
        }
        for flag in flags {
            if flag.starts_with("--")
                && let Some(val) = arg.strip_prefix(&format!("{flag}="))
            {
                return (!val.is_empty()).then(|| val.to_owned());
            }
        }
        idx += 1;
    }
    None
}

fn parse_git_branch_create_name(args: &[String]) -> Option<String> {
    const EXCLUDED_FLAGS: &[&str] = &[
        "-d",
        "-D",
        "--delete",
        "-l",
        "--list",
        "-m",
        "-M",
        "--move",
        "-c",
        "-C",
        "--copy",
        "-a",
        "--all",
        "-r",
        "--remotes",
        "-v",
        "-vv",
        "--verbose",
        "--show-current",
        "--edit-description",
        "--unset-upstream",
        "--contains",
        "--no-contains",
        "--merged",
        "--no-merged",
    ];

    if args.iter().any(|arg| {
        EXCLUDED_FLAGS.contains(&arg.as_str())
            || arg.starts_with("--set-upstream-to")
            || arg == "-u"
    }) {
        return None;
    }

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            return args.get(idx + 1).cloned();
        }
        if matches!(
            arg,
            "--track" | "-t" | "-f" | "--force" | "--no-track" | "-q" | "--quiet"
        ) || arg.starts_with("--track=")
        {
            idx += 1;
            continue;
        }
        if arg.starts_with('-') {
            return None;
        }
        return Some(arg.to_owned());
    }
    None
}
