//! PreToolUse and git-hook guards: uncommitted-changes restore guard,
//! noise-commit (`fixup!`/`squash!`/`amend!`) detection, push-mode guard, and
//! branch-name guard.

pub mod branch_name;
pub mod gitleaks;
pub mod post_tool_use;
pub mod pre_push;
pub mod push_mode;
pub mod restore;

use std::path::{Path, PathBuf};

use crate::body::guard::{
    GuardMode, denial_message, extract_hook_command, format_hook_ask_or_remind,
    format_hook_output_for_harness,
};
use crate::body::harness_spec::{AskBehavior, spec_for_harness};
use crate::guard::branch_name::{BranchListReader, evaluate_branch_name_guard};
use crate::guard::gitleaks::{GuardDebugEntry, evaluate_gitleaks_guard};
use crate::guard::pre_push::{NoiseCommitReader, evaluate_push_noise_guard};
use crate::guard::push_mode::{PushModeDecision, PushModeEdge, evaluate_push_mode_guard};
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
/// PR write guard, uncommitted-changes restore guard, and `git push`
/// noise-commit reminders.
#[must_use]
pub fn evaluate_guard_payload<S: StatusChecker, N: NoiseCommitReader>(
    payload_json: &str,
    mode: GuardMode,
    base_cwd: &Path,
    default_branch: Option<&str>,
    status_checker: &S,
    noise_reader: &N,
) -> Option<String> {
    struct AllowPushEdge;
    impl PushModeEdge for AllowPushEdge {
        fn inspect_local_context(
            &self,
            _repo_dir: &Path,
            _remote: Option<&str>,
        ) -> push_mode::LocalPushContext {
            push_mode::LocalPushContext {
                push_mode: push_mode::PushMode::Mode1,
                ..push_mode::LocalPushContext::default()
            }
        }
    }
    struct EmptyBranches;
    impl BranchListReader for EmptyBranches {
        fn list_local_branches(&self, _repo_dir: &Path) -> Vec<String> {
            Vec::new()
        }
    }
    evaluate_guard_payload_full(
        payload_json,
        mode,
        base_cwd,
        default_branch,
        status_checker,
        noise_reader,
        &AllowPushEdge,
        &EmptyBranches,
    )
}

/// Detailed result of evaluating a PreToolUse guard payload, including the
/// structured debug-log entry (rule + decision) alongside any stdout JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardEvaluation {
    pub output: Option<String>,
    pub debug: Option<GuardDebugEntry>,
}

/// Evaluates a Claude Code or Antigravity PreToolUse hook JSON payload across
/// all `git-marshal guard` rules and returns both stdout JSON and debug metadata.
#[expect(
    clippy::too_many_arguments,
    reason = "explicit effect traits keep the core pure"
)]
#[must_use]
pub fn evaluate_guard_payload_with_trace<
    S: StatusChecker,
    N: NoiseCommitReader,
    P: PushModeEdge,
    B: BranchListReader,
>(
    payload_json: &str,
    mode: GuardMode,
    base_cwd: &Path,
    default_branch: Option<&str>,
    status_checker: &S,
    noise_reader: &N,
    push_mode_edge: &P,
    branch_reader: &B,
) -> GuardEvaluation {
    if mode == GuardMode::Off {
        return GuardEvaluation {
            output: None,
            debug: None,
        };
    }

    let Some(input) = extract_hook_command(payload_json) else {
        return GuardEvaluation {
            output: None,
            debug: None,
        };
    };
    let effective_cwd = input
        .cwd
        .as_deref()
        .map_or_else(|| base_cwd.to_path_buf(), PathBuf::from);
    let mode_decision = match mode {
        GuardMode::Block => "deny",
        GuardMode::Remind => "remind",
        GuardMode::Off => "off",
    };

    if let Some(reason) = denial_message(&input.command_line, default_branch) {
        return GuardEvaluation {
            output: format_hook_output_for_harness(input.harness, mode, reason),
            debug: Some(GuardDebugEntry::new(
                input.harness,
                mode_decision,
                "pr-write-guard",
                &effective_cwd,
            )),
        };
    }

    if let Some(reason) = evaluate_gitleaks_guard(&input.command_line) {
        return GuardEvaluation {
            output: format_hook_output_for_harness(input.harness, mode, reason),
            debug: Some(GuardDebugEntry::new(
                input.harness,
                mode_decision,
                "gitleaks-guard",
                &effective_cwd,
            )),
        };
    }

    if let Some(reason) =
        evaluate_restore_guard(&input.command_line, &effective_cwd, status_checker)
    {
        return GuardEvaluation {
            output: format_hook_output_for_harness(input.harness, mode, reason),
            debug: Some(GuardDebugEntry::new(
                input.harness,
                mode_decision,
                "restore-guard",
                &effective_cwd,
            )),
        };
    }

    match evaluate_push_mode_guard(&input.command_line, &effective_cwd, push_mode_edge) {
        PushModeDecision::Block(reason) => {
            return GuardEvaluation {
                output: format_hook_output_for_harness(input.harness, mode, reason),
                debug: Some(GuardDebugEntry::new(
                    input.harness,
                    mode_decision,
                    "push-mode-guard",
                    &effective_cwd,
                )),
            };
        }
        PushModeDecision::Ask(reason) => {
            let decision = match spec_for_harness(input.harness).ask_behavior {
                AskBehavior::ClaudeAsk | AskBehavior::AntigravityAsk => "ask",
                AskBehavior::FallbackDeny => "deny",
            };
            return GuardEvaluation {
                output: format_hook_ask_or_remind(input.harness, reason),
                debug: Some(GuardDebugEntry::new(
                    input.harness,
                    decision,
                    "push-mode-guard",
                    &effective_cwd,
                )),
            };
        }
        PushModeDecision::Allow => {}
    }

    if let Some(reminder) =
        evaluate_push_noise_guard(&input.command_line, &effective_cwd, noise_reader)
    {
        return GuardEvaluation {
            output: format_hook_output_for_harness(input.harness, GuardMode::Remind, reminder),
            debug: Some(GuardDebugEntry::new(
                input.harness,
                "remind",
                "noise-commit-guard",
                &effective_cwd,
            )),
        };
    }

    if let Some(reminder) =
        evaluate_branch_name_guard(&input.command_line, &effective_cwd, branch_reader)
    {
        return GuardEvaluation {
            output: format_hook_output_for_harness(input.harness, GuardMode::Remind, reminder),
            debug: Some(GuardDebugEntry::new(
                input.harness,
                "remind",
                "branch-name-guard",
                &effective_cwd,
            )),
        };
    }

    GuardEvaluation {
        output: None,
        debug: Some(GuardDebugEntry::new(
            input.harness,
            "allow",
            "none",
            &effective_cwd,
        )),
    }
}

/// Evaluates a Claude Code or Antigravity PreToolUse hook JSON payload across
/// all `git-marshal guard` rules:
/// 1. Commit-mirrored PR write guard (`gh pr create/edit`, `gh api`).
/// 2. Secret-scan (`gitleaks`) / git hook bypass guard (`--no-verify`, `SKIP=gitleaks`).
/// 3. Uncommitted-changes restore guard (`git restore`, `git checkout -- <paths>`).
/// 4. Push-mode guard (`git push` against default branch / Mode 2 / Mode 3 / unset).
/// 5. PreToolUse `git push` noise-commit reminder (`fixup!`/`squash!`/`amend!` and throwaway subjects).
/// 6. Branch-name guard (`git switch -c`, `git checkout -b`, `git worktree add -b`, `git branch <name>`).
#[expect(
    clippy::too_many_arguments,
    reason = "explicit effect traits keep the core pure"
)]
#[must_use]
pub fn evaluate_guard_payload_full<
    S: StatusChecker,
    N: NoiseCommitReader,
    P: PushModeEdge,
    B: BranchListReader,
>(
    payload_json: &str,
    mode: GuardMode,
    base_cwd: &Path,
    default_branch: Option<&str>,
    status_checker: &S,
    noise_reader: &N,
    push_mode_edge: &P,
    branch_reader: &B,
) -> Option<String> {
    evaluate_guard_payload_with_trace(
        payload_json,
        mode,
        base_cwd,
        default_branch,
        status_checker,
        noise_reader,
        push_mode_edge,
        branch_reader,
    )
    .output
}
