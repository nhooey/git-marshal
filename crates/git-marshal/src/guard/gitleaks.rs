//! PreToolUse secret-scan (`gitleaks`) / hook-bypass guard and structured
//! debug-logging helper for `git-marshal guard`.

use std::path::Path;

use git_marshal_core::shell_words::{DEFAULT_MAX_DEPTH, SimpleCommand, parse_commands};
use serde::Serialize;

use crate::body::guard::{HookHarness, strip_env_and_wrappers};
use crate::guard::parse_git_global_prefix;

/// Diagnostic entry written to `--debug-log` / `GIT_MARSHAL_GUARD_DEBUG_LOG`.
/// Never includes raw secrets or full command arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GuardDebugEntry {
    pub harness: &'static str,
    pub decision: &'static str,
    pub rule: &'static str,
    pub cwd: String,
}

impl GuardDebugEntry {
    /// Creates a [`GuardDebugEntry`] for a guard evaluation outcome.
    #[must_use]
    pub fn new(
        harness: HookHarness,
        decision: &'static str,
        rule: &'static str,
        cwd: &Path,
    ) -> Self {
        let harness_label = match harness {
            HookHarness::ClaudeCode => "claude-code",
            HookHarness::Antigravity => "antigravity",
        };
        Self {
            harness: harness_label,
            decision,
            rule,
            cwd: cwd.display().to_string(),
        }
    }
}

/// Appends one JSONL debug entry to `log_path`, ignoring I/O errors so debug
/// logging never disrupts hook execution.
pub fn append_debug_log(log_path: &Path, entry: &GuardDebugEntry) {
    if let Some(parent) = log_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(line) = serde_json::to_string(entry)
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
    {
        let _ = std::io::Write::write_all(&mut file, format!("{line}\n").as_bytes());
    }
}

/// Inspects `command_line` for attempts to bypass `gitleaks` or git commit/push
/// hooks (`--no-verify`, `-n` on `git commit`, `SKIP=...gitleaks...`,
/// `LEFTHOOK=0`, `HUSKY=0`), returning a blocking/reminder diagnostic when found.
#[must_use]
pub fn evaluate_gitleaks_guard(command_line: &str) -> Option<String> {
    parse_commands(command_line, ".", "", DEFAULT_MAX_DEPTH)
        .commands
        .into_iter()
        .find_map(|cmd| inspect_simple_command_for_hook_bypass(&cmd))
}

fn inspect_simple_command_for_hook_bypass(cmd: &SimpleCommand) -> Option<String> {
    let bypass_env = cmd
        .env
        .iter()
        .find_map(|(name, value)| detect_bypass_env_pair(name, value));

    let stripped = strip_env_and_wrappers(&cmd.words);
    let (program, args) = stripped.split_first()?;
    let bin = program.rsplit('/').next().unwrap_or(program);

    match bin {
        "git" => {
            let (_, subcommand, sub_args) = parse_git_global_prefix(args)?;
            if subcommand == "commit" {
                if let Some(env_reason) = bypass_env {
                    return Some(format!(
                        "Secret-scan guard (`gitleaks`): blocked `git commit` with `{env_reason}`; \
                         keep pre-commit and `gitleaks` hooks enabled and fix or allowlist the finding instead."
                    ));
                }
                if sub_args
                    .iter()
                    .any(|arg| arg == "--no-verify" || arg == "-n")
                {
                    return Some(
                        "Secret-scan guard (`gitleaks`): blocked `git commit --no-verify` (`-n`); \
                         bypassing git hooks skips `gitleaks` secret scanning and commit-message checks."
                            .to_owned(),
                    );
                }
            } else if subcommand == "push" {
                if let Some(env_reason) = bypass_env {
                    return Some(format!(
                        "Secret-scan guard (`gitleaks`): blocked `git push` with `{env_reason}`; \
                         keep pre-push and `gitleaks` hooks enabled."
                    ));
                }
                if sub_args.iter().any(|arg| arg == "--no-verify") {
                    return Some(
                        "Secret-scan guard (`gitleaks`): blocked `git push --no-verify`; \
                         bypassing git hooks skips `pre-push` and secret-scanning checks."
                            .to_owned(),
                    );
                }
            }
            None
        }
        "eval" => evaluate_gitleaks_guard(&args.join(" ")),
        _ => None,
    }
}

fn detect_bypass_env_pair(name: &str, value: &str) -> Option<String> {
    match name {
        "SKIP" if value.to_ascii_lowercase().contains("gitleaks") => {
            Some(format!("{name}={value}"))
        }
        "LEFTHOOK" | "HUSKY" if value.trim() == "0" => Some(format!("{name}={value}")),
        "GITLEAKS_SKIP" | "SKIP_GITLEAKS"
            if matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ) =>
        {
            Some(format!("{name}={value}"))
        }
        _ => None,
    }
}
