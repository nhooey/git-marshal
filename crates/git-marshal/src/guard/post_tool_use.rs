//! Pure PostToolUse hook logic absorbing `pull-request-sync-check.sh` for both
//! Claude Code (`Bash`/`command`) and Antigravity (`run_command`/`CommandLine`).
//!
//! After `git push`, re-syncs any open pull request on the current branch via
//! `sync_pull_request` and reminds the session once per PR to arm
//! `git-marshal watch`. After `git commit --amend`, flags drift via
//! `check_pull_request`. Never blocks and always exits 0.

use std::path::{Path, PathBuf};

use git_marshal_core::commit::PublicPrivacyConfig;
use git_marshal_core::forge::{Forge, RepoId};
use serde::Serialize;

use crate::body::guard::{
    HookHarness, extract_hook_command, extract_simple_commands, strip_env_and_wrappers,
};
use crate::guard::push_mode::PushMode;
use crate::guard::{parse_git_global_prefix, resolve_repo_dir};
use crate::sync::policy::{RangeCommit, SingleCommitPolicy};
use crate::sync::{
    CheckOutcome, CheckRequest, RenderOptions, SyncOutcome, SyncRequest, check_pull_request,
    sync_pull_request,
};

/// Outcome of the tool call reported in `tool_response`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolOutcome {
    Ok,
    Failed,
}

/// Parsed PostToolUse hook input extracted from a Claude Code or Antigravity
/// JSON payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostToolUseInput {
    pub harness: HookHarness,
    pub command_line: String,
    pub cwd: Option<String>,
    pub session_id: Option<String>,
    pub outcome: ToolOutcome,
    pub is_push: bool,
    pub is_amend: bool,
    pub repo_dir: PathBuf,
}

/// Local repository snapshot needed by [`evaluate_post_tool_use`].
#[derive(Debug, Clone)]
pub struct PostToolUseRepoContext {
    pub repo: RepoId,
    pub branch: String,
    pub default_branch: Option<String>,
    pub base_ref: String,
    pub commits: Vec<RangeCommit>,
    pub push_mode: PushMode,
    pub single_commit_policy: SingleCommitPolicy,
    pub public_privacy: Option<PublicPrivacyConfig>,
}

/// Effect boundary for deduplicating once-per-session PR watcher reminders.
pub trait ReminderStore {
    /// Returns `true` if `session_id` has already been reminded about `key`.
    fn has_reminded(&self, session_id: &str, key: &str) -> bool;

    /// Records that `session_id` has been reminded about `key`.
    fn record_reminded(&mut self, session_id: &str, key: &str);
}

/// Production [`ReminderStore`] persisting one line per reminded PR key under
/// `${CLAUDE_PLUGIN_DATA:-${TMPDIR:-/tmp}/git-skills-hooks}/pull-request-watcher-reminders`.
#[derive(Debug, Clone)]
pub struct FileReminderStore {
    record_dir: PathBuf,
}

impl FileReminderStore {
    /// Creates a [`FileReminderStore`] rooted at `record_dir`.
    #[must_use]
    pub fn new(record_dir: PathBuf) -> Self {
        Self { record_dir }
    }

    /// Creates a [`FileReminderStore`] using the standard hook data directory
    /// (`CLAUDE_PLUGIN_DATA`, `PLUGIN_DATA`, or `GROK_PLUGIN_DATA` per
    /// `agent-harness-specs`).
    #[must_use]
    pub fn from_env() -> Self {
        let base = ["CLAUDE_PLUGIN_DATA", "PLUGIN_DATA", "GROK_PLUGIN_DATA"]
            .into_iter()
            .find_map(|key| {
                std::env::var(key)
                    .ok()
                    .filter(|val| !val.trim().is_empty())
                    .map(PathBuf::from)
            })
            .unwrap_or_else(|| std::env::temp_dir().join("git-skills-hooks"));
        Self {
            record_dir: base.join("pull-request-watcher-reminders"),
        }
    }

    fn record_path(&self, session_id: &str) -> PathBuf {
        let sanitized: String = session_id
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        self.record_dir.join(sanitized)
    }
}

impl ReminderStore for FileReminderStore {
    fn has_reminded(&self, session_id: &str, key: &str) -> bool {
        let path = self.record_path(session_id);
        std::fs::read_to_string(path)
            .ok()
            .is_some_and(|contents| contents.lines().any(|line| line == key))
    }

    fn record_reminded(&mut self, session_id: &str, key: &str) {
        if std::fs::create_dir_all(&self.record_dir).is_err() {
            return;
        }
        let path = self.record_path(session_id);
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = std::io::Write::write_all(&mut file, format!("{key}\n").as_bytes());
        }
    }
}

/// Structured PostToolUse hook JSON output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PostToolUseOutput {
    #[serde(rename = "systemMessage", skip_serializing_if = "Option::is_none")]
    pub system_message: Option<String>,
    #[serde(rename = "hookSpecificOutput", skip_serializing_if = "Option::is_none")]
    pub hook_specific_output: Option<PostToolUseHookSpecific>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PostToolUseHookSpecific {
    #[serde(rename = "hookEventName")]
    pub hook_event_name: &'static str,
    #[serde(rename = "additionalContext")]
    pub additional_context: String,
}

/// Parses a Claude Code or Antigravity PostToolUse JSON payload.
///
/// Returns `None` for non-shell tools, malformed JSON, or commands that do not
/// invoke `git push` or `git commit --amend`.
#[must_use]
pub fn parse_post_tool_use_payload(
    payload_json: &str,
    base_cwd: &Path,
) -> Option<PostToolUseInput> {
    let hook_cmd = extract_hook_command(payload_json)?;
    let parsed: serde_json::Value = serde_json::from_str(payload_json).ok()?;

    let (is_push, is_amend, git_c_dirs) = inspect_git_push_or_amend(&hook_cmd.command_line);
    if !is_push && !is_amend {
        return None;
    }

    let effective_cwd = hook_cmd
        .cwd
        .as_deref()
        .map_or_else(|| base_cwd.to_path_buf(), PathBuf::from);
    let repo_dir = resolve_repo_dir(&effective_cwd, &git_c_dirs);

    let session_id = parsed
        .get("session_id")
        .or_else(|| parsed.get("sessionId"))
        .or_else(|| parsed.get("conversation_id"))
        .or_else(|| parsed.get("conversationId"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let outcome = extract_tool_outcome(&parsed);

    Some(PostToolUseInput {
        harness: hook_cmd.harness,
        command_line: hook_cmd.command_line,
        cwd: hook_cmd.cwd,
        session_id,
        outcome,
        is_push,
        is_amend,
        repo_dir,
    })
}

/// Evaluates a parsed PostToolUse event against `forge` and `reminders`,
/// returning a formatted JSON payload when a sync message or watcher reminder
/// should be emitted.
#[must_use]
pub fn evaluate_post_tool_use<F: Forge, R: ReminderStore>(
    input: &PostToolUseInput,
    ctx: &PostToolUseRepoContext,
    forge: &mut F,
    reminders: &mut R,
) -> Option<PostToolUseOutput> {
    if !input.is_amend
        && ctx.push_mode == PushMode::Mode1
        && ctx.default_branch.as_deref() == Some(ctx.branch.as_str())
    {
        return None;
    }

    let open_prs = forge.list_open_pull_requests(&ctx.repo).ok()?;
    let pr = open_prs
        .into_iter()
        .find(|candidate| candidate.head_ref == ctx.branch)?;

    let pr_label = format!("#{} ({})", pr.number.get(), ctx.repo);

    let reminder = if input.is_push && input.outcome == ToolOutcome::Ok {
        let key = if pr.html_url.is_empty() {
            format!("{}#{}", ctx.branch, pr.number.get())
        } else {
            pr.html_url.clone()
        };
        let already_reminded = input
            .session_id
            .as_deref()
            .is_some_and(|sid| reminders.has_reminded(sid, &key));
        if already_reminded {
            None
        } else {
            if let Some(sid) = input.session_id.as_deref() {
                reminders.record_reminded(sid, &key);
            }
            let url_suffix = if pr.html_url.is_empty() {
                String::new()
            } else {
                format!(": {}", pr.html_url)
            };
            Some(format!(
                "Pull request {pr_label} is open for branch `{}`, which was just pushed{url_suffix}. \
                 Unless the user said otherwise, arm its watcher now as a background Monitor: \
                 `git-marshal watch --pr {} --repo {}`, and react to its events as `github-pull-requests` says.",
                ctx.branch,
                pr.number.get(),
                ctx.repo
            ))
        }
    } else {
        None
    };

    let render_opts = RenderOptions {
        public_privacy: ctx.public_privacy.clone(),
        ..RenderOptions::default()
    };
    let system_message = if input.is_push && input.outcome == ToolOutcome::Ok {
        let request = SyncRequest {
            repo: &ctx.repo,
            head_ref: &ctx.branch,
            base_ref: &ctx.base_ref,
            explicit_pr: Some(pr.number),
            commits: &ctx.commits,
            render_opts: &render_opts,
            single_commit_policy: &ctx.single_commit_policy,
            draft: false,
            saved_backup_path: None,
            saved_backup_text: None,
            force: false,
        };
        match sync_pull_request(forge, &request) {
            Ok((SyncOutcome::Synced { .. }, _)) => Some(format!(
                "Re-synced PR {pr_label}'s title and body with the commits on `{}` via `git-marshal sync`.",
                ctx.branch
            )),
            Ok((SyncOutcome::AlreadyInSync { .. } | SyncOutcome::Created { .. }, _)) => None,
            Ok((SyncOutcome::Refused { message, .. }, _)) => Some(format!(
                "PR {pr_label}'s body holds text its commit message doesn't, so `git-marshal sync` \
                 did not overwrite it after this push. Fold that text into the commit message, \
                 push with --force-with-lease and run `git-marshal sync` again; text no longer \
                 true of the commits may be dropped once saved, with --dropped-text-saved.\n\n{message}"
            )),
            Err(err) => Some(format!(
                "Syncing PR {pr_label} with the commits on `{}` after this push failed:\n\n{err}",
                ctx.branch
            )),
        }
    } else if input.is_amend {
        let request = CheckRequest {
            repo: &ctx.repo,
            head_ref: &ctx.branch,
            base_ref: &ctx.base_ref,
            explicit_pr: Some(pr.number),
            commits: &ctx.commits,
            render_opts: &render_opts,
            single_commit_policy: &ctx.single_commit_policy,
        };
        match check_pull_request(forge, &request) {
            Ok((CheckOutcome::Drifted { report, .. }, _)) => Some(format!(
                "PR {pr_label} on branch `{}` no longer matches its commits. Push, then re-sync it with `git-marshal sync`.\n\n{report}",
                ctx.branch
            )),
            Ok((CheckOutcome::InSync { .. } | CheckOutcome::NoOpenPullRequest { .. }, _))
            | Err(_) => None,
        }
    } else {
        None
    };

    if system_message.is_none() && reminder.is_none() {
        return None;
    }

    Some(PostToolUseOutput {
        system_message,
        hook_specific_output: reminder.map(|additional_context| PostToolUseHookSpecific {
            hook_event_name: "PostToolUse",
            additional_context,
        }),
    })
}

fn extract_tool_outcome(payload: &serde_json::Value) -> ToolOutcome {
    if payload
        .get("error")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|err| !err.trim().is_empty())
    {
        return ToolOutcome::Failed;
    }

    let response = payload
        .get("tool_response")
        .or_else(|| payload.get("toolResult"))
        .or_else(|| payload.get("tool_result"))
        .or_else(|| payload.get("result"));

    if let Some(raw_text) = response.and_then(serde_json::Value::as_str) {
        if raw_text.contains("[rejected]")
            || raw_text.contains("[remote rejected]")
            || raw_text.contains("error: failed to push")
        {
            return ToolOutcome::Failed;
        }
        return ToolOutcome::Ok;
    }

    let Some(obj) = response.and_then(serde_json::Value::as_object) else {
        return ToolOutcome::Ok;
    };

    if obj
        .get("interrupted")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        return ToolOutcome::Failed;
    }

    for key in ["exit_code", "exitCode", "returncode"] {
        if let Some(val) = obj.get(key) {
            let is_zero = match val {
                serde_json::Value::Number(n) => n.as_i64() == Some(0),
                serde_json::Value::String(s) => s.trim() == "0",
                serde_json::Value::Null => true,
                serde_json::Value::Bool(_)
                | serde_json::Value::Array(_)
                | serde_json::Value::Object(_) => false,
            };
            if !is_zero {
                return ToolOutcome::Failed;
            }
        }
    }

    if let Some(stderr) = obj.get("stderr").and_then(serde_json::Value::as_str)
        && (stderr.contains("[rejected]")
            || stderr.contains("[remote rejected]")
            || stderr.contains("error: failed to push"))
    {
        return ToolOutcome::Failed;
    }

    ToolOutcome::Ok
}

fn inspect_git_push_or_amend(command_line: &str) -> (bool, bool, Vec<PathBuf>) {
    let mut is_push = false;
    let mut is_amend = false;
    let mut c_dirs = Vec::new();

    for words in extract_simple_commands(command_line) {
        let stripped = strip_env_and_wrappers(&words);
        let Some((program, args)) = stripped.split_first() else {
            continue;
        };
        let bin = program.rsplit('/').next().unwrap_or(program);
        match bin {
            "git" => {
                if let Some((dirs, subcommand, sub_args)) = parse_git_global_prefix(args) {
                    if subcommand == "push" {
                        is_push = true;
                        if c_dirs.is_empty() {
                            c_dirs = dirs;
                        }
                    } else if subcommand == "commit" && sub_args.iter().any(|arg| arg == "--amend")
                    {
                        is_amend = true;
                        if c_dirs.is_empty() {
                            c_dirs = dirs;
                        }
                    }
                }
            }
            "bash" | "sh" | "zsh" => {
                if let Some(script) = args
                    .windows(2)
                    .find_map(|pair| (pair[0] == "-c").then_some(pair[1].as_str()))
                {
                    let (p, a, dirs) = inspect_git_push_or_amend(script);
                    is_push |= p;
                    is_amend |= a;
                    if c_dirs.is_empty() && !dirs.is_empty() {
                        c_dirs = dirs;
                    }
                }
            }
            "eval" => {
                let (p, a, dirs) = inspect_git_push_or_amend(&args.join(" "));
                is_push |= p;
                is_amend |= a;
                if c_dirs.is_empty() && !dirs.is_empty() {
                    c_dirs = dirs;
                }
            }
            _ => {}
        }
    }

    (is_push, is_amend, c_dirs)
}
