//! Pure PreToolUse write guard that blocks hand-written pull request titles,
//! bodies, `--fill`, and non-default base retargeting via `gh`.

use serde::Serialize;

use crate::sync::policy::preference_choice;

const WRAPPER_PREFIXES: &[&str] = &[
    "env", "command", "exec", "nohup", "time", "sudo", "builtin", "noglob",
];

/// Write-guard enforcement mode from preferences (`off`, `remind`, `block`;
/// `deny` is accepted as a legacy alias for `block`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GuardMode {
    #[default]
    Block,
    Remind,
    Off,
}

/// Resolves `- Write guard: block|remind|off` (or legacy `deny`) from
/// preference file texts.
#[must_use]
pub fn mode_from_preferences(texts: &[String]) -> GuardMode {
    match preference_choice(
        texts,
        "write guard",
        &["block", "deny", "remind", "off"],
        "block",
    ) {
        "remind" => GuardMode::Remind,
        "off" => GuardMode::Off,
        _ => GuardMode::Block,
    }
}

/// Harness vocabulary detected from a PreToolUse hook JSON payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookHarness {
    /// Claude Code (`Bash` / `tool_input.command`); supports `ask`.
    ClaudeCode,
    /// Antigravity (`run_command` / `tool_input.CommandLine`); falls back from
    /// `ask` to `remind` (`additionalContext`).
    Antigravity,
}

/// Parsed command line, optional working directory, and harness vocabulary
/// extracted from a Claude Code (`Bash` / `tool_input.command`) or Antigravity
/// (`run_command` / `tool_input.CommandLine`) PreToolUse JSON payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookCommandInput {
    pub command_line: String,
    pub cwd: Option<String>,
    pub harness: HookHarness,
}

/// Extracts the shell command line from a Claude Code (`Bash`,
/// `tool_input.command`) or Antigravity (`run_command`,
/// `tool_input.CommandLine`) PreToolUse JSON payload.
///
/// Returns `None` for non-shell tools (when `tool_name` is present and neither
/// `Bash` nor `run_command`) or malformed JSON.
#[must_use]
pub fn extract_hook_command(payload_json: &str) -> Option<HookCommandInput> {
    let parsed: serde_json::Value = serde_json::from_str(payload_json).ok()?;
    let tool_name = parsed.get("tool_name").and_then(serde_json::Value::as_str);
    if let Some(name) = tool_name
        && name != "Bash"
        && name != "run_command"
    {
        return None;
    }

    let tool_input = parsed.get("tool_input")?;
    let (command_line, harness) = if let Some(cmd) = tool_input
        .get("command")
        .and_then(serde_json::Value::as_str)
    {
        (cmd.to_owned(), HookHarness::ClaudeCode)
    } else {
        let cmd = tool_input
            .get("CommandLine")
            .and_then(serde_json::Value::as_str)?;
        (cmd.to_owned(), HookHarness::Antigravity)
    };

    let harness = match tool_name {
        Some("run_command") => HookHarness::Antigravity,
        Some("Bash") => HookHarness::ClaudeCode,
        _ => harness,
    };

    let cwd = parsed
        .get("cwd")
        .or_else(|| tool_input.get("Cwd"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);

    Some(HookCommandInput {
        command_line,
        cwd,
        harness,
    })
}

/// Formats a PreToolUse `ask` prompt for Claude Code, or falls back to
/// `remind` (`additionalContext`) for harnesses without `ask` (Antigravity).
#[must_use]
pub fn format_hook_ask_or_remind(harness: HookHarness, reason: String) -> Option<String> {
    let output = match harness {
        HookHarness::ClaudeCode => HookEnvelope {
            hook_specific_output: HookOutput::Ask {
                hook_event_name: "PreToolUse",
                permission_decision: "ask",
                permission_decision_reason: reason,
            },
        },
        HookHarness::Antigravity => HookEnvelope {
            hook_specific_output: HookOutput::Remind {
                hook_event_name: "PreToolUse",
                additional_context: reason,
            },
        },
    };

    serde_json::to_string(&output).ok()
}

/// Formats a PreToolUse hook JSON envelope for `mode` and `reason`, or `None`
/// when `mode` is [`GuardMode::Off`].
#[must_use]
pub fn format_hook_output(mode: GuardMode, reason: String) -> Option<String> {
    let output = match mode {
        GuardMode::Remind => HookEnvelope {
            hook_specific_output: HookOutput::Remind {
                hook_event_name: "PreToolUse",
                additional_context: reason,
            },
        },
        GuardMode::Block => HookEnvelope {
            hook_specific_output: HookOutput::Deny {
                hook_event_name: "PreToolUse",
                permission_decision: "deny",
                permission_decision_reason: reason,
            },
        },
        GuardMode::Off => return None,
    };

    serde_json::to_string(&output).ok()
}

/// Reason a shell command was blocked by the write guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardViolation {
    DirectTitleOrBody { command: String },
    NonDefaultBaseRetarget { command: String, base: String },
}

/// Evaluates a Claude Code or Antigravity PreToolUse JSON payload and returns
/// the hook's stdout JSON string when a PR write-guard violation is detected
/// under `mode`, or `None` to allow silently.
#[must_use]
pub fn evaluate_hook_payload(
    payload_json: &str,
    mode: GuardMode,
    default_branch: Option<&str>,
) -> Option<String> {
    if mode == GuardMode::Off {
        return None;
    }

    let input = extract_hook_command(payload_json)?;
    let reason = denial_message(&input.command_line, default_branch)?;
    format_hook_output(mode, reason)
}

/// Inspects a shell command line and returns a human-readable denial reason if
/// any simple command violates the commit-mirrored PR rule.
#[must_use]
pub fn denial_message(command_line: &str, default_branch: Option<&str>) -> Option<String> {
    let violation = inspect_command_line(command_line, default_branch)?;
    Some(match violation {
        GuardViolation::DirectTitleOrBody { command } => format!(
            "Blocked {command}: a pull request's title and body come from its commits, \
             never written by hand or by `gh pr create --fill`, which copies trailers and \
             keeps the 72-column wrap that GitHub renders as line breaks.\n\
             Push the branch, then open or re-sync the pull request with `git-marshal`:\n\
               git-marshal render   # preview the title and body\n\
               git-marshal sync [--base <branch>] [--draft]\n\
             To change the title or body, amend the commit message and sync again."
        ),
        GuardViolation::NonDefaultBaseRetarget { command, base } => format!(
            "Blocked {command} retargeting a pull request onto {base}: a pull request based on a \
             branch other than the default one belongs in a linked GitHub stack.\n\
             Link the chain instead, bottom to top, by branch or pull request number:\n\
               gh stack link <bottom> ... <top>"
        ),
    })
}

/// Inspects all simple commands in `command_line` (across pipelines, lists,
/// subshells, and `sh -c`/`eval` wrappers) while ignoring comments and quoted
/// string literals or heredoc bodies.
#[must_use]
pub fn inspect_command_line(
    command_line: &str,
    default_branch: Option<&str>,
) -> Option<GuardViolation> {
    extract_simple_commands(command_line)
        .into_iter()
        .find_map(|words| inspect_simple_command(&words, default_branch))
}

fn inspect_simple_command(
    words: &[String],
    default_branch: Option<&str>,
) -> Option<GuardViolation> {
    let stripped = strip_env_and_wrappers(words);
    let (program, args) = stripped.split_first()?;
    let bin = program.rsplit('/').next().unwrap_or(program);

    match bin {
        "gh" => inspect_gh(args, default_branch),
        "bash" | "sh" | "zsh" => {
            let script = args
                .windows(2)
                .find_map(|pair| (pair[0] == "-c").then_some(pair[1].as_str()))?;
            inspect_command_line(script, default_branch)
        }
        "eval" => {
            let joined = args.join(" ");
            inspect_command_line(&joined, default_branch)
        }
        _ => None,
    }
}

pub(crate) fn strip_env_and_wrappers(words: &[String]) -> &[String] {
    match words.split_first() {
        Some((first, rest)) if is_env_assignment(first) => strip_env_and_wrappers(rest),
        Some((first, rest))
            if WRAPPER_PREFIXES.contains(&first.rsplit('/').next().unwrap_or(first)) =>
        {
            let after_flags = rest
                .iter()
                .position(|word| !word.starts_with('-'))
                .map_or(&rest[rest.len()..], |idx| &rest[idx..]);
            strip_env_and_wrappers(after_flags)
        }
        _ => words,
    }
}

fn is_env_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn inspect_gh(args: &[String], default_branch: Option<&str>) -> Option<GuardViolation> {
    let first = args.first()?.as_str();
    match first {
        "pr" => {
            let sub = args.get(1)?.as_str();
            if sub != "create" && sub != "edit" {
                return None;
            }
            inspect_gh_pr(sub, &args[2..], default_branch)
        }
        "api" => inspect_gh_api(&args[1..], default_branch),
        _ => None,
    }
}

fn inspect_gh_pr(
    subcommand: &str,
    args: &[String],
    default_branch: Option<&str>,
) -> Option<GuardViolation> {
    let writes_body_or_title = args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "-b" | "--body"
                | "-F"
                | "--body-file"
                | "-t"
                | "--title"
                | "-f"
                | "--fill"
                | "--fill-first"
                | "--fill-verbose"
        ) || arg.starts_with("--body=")
            || arg.starts_with("--body-file=")
            || arg.starts_with("--title=")
    });

    if writes_body_or_title {
        return Some(GuardViolation::DirectTitleOrBody {
            command: format!("gh pr {subcommand}"),
        });
    }

    if subcommand != "edit" {
        return None;
    }

    let base_value = args
        .iter()
        .enumerate()
        .filter_map(|(idx, arg)| {
            if arg == "-B" || arg == "--base" {
                args.get(idx + 1).cloned()
            } else {
                arg.strip_prefix("--base=").map(str::to_owned)
            }
        })
        .next_back();

    base_value
        .filter(|base| !is_default_branch(base, default_branch))
        .map(|base| GuardViolation::NonDefaultBaseRetarget {
            command: "gh pr edit".to_owned(),
            base,
        })
}

#[derive(Default)]
struct GhApiCall {
    method: Option<String>,
    has_input: bool,
    fields: Vec<(String, String)>,
    endpoint: Option<String>,
}

fn parse_gh_api(args: &[String], acc: GhApiCall) -> GhApiCall {
    let Some((first, rest)) = args.split_first() else {
        return acc;
    };
    let arg = first.as_str();
    match arg {
        "-X" | "--method" => match rest.split_first() {
            Some((val, tail)) => parse_gh_api(
                tail,
                GhApiCall {
                    method: Some(val.to_ascii_uppercase()),
                    ..acc
                },
            ),
            None => acc,
        },
        "--input" => parse_gh_api(
            rest.get(1..).unwrap_or(&[]),
            GhApiCall {
                has_input: true,
                ..acc
            },
        ),
        "-f" | "--raw-field" | "-F" | "--field" => match rest.split_first() {
            Some((raw, tail)) => {
                let fields = match raw.split_once('=') {
                    Some((k, v)) => acc
                        .fields
                        .into_iter()
                        .chain(std::iter::once((k.to_owned(), v.to_owned())))
                        .collect(),
                    None => acc.fields,
                };
                parse_gh_api(tail, GhApiCall { fields, ..acc })
            }
            None => acc,
        },
        "-H" | "--header" | "-q" | "--jq" | "-p" | "--preview" | "-t" | "--template"
        | "--cache" | "--hostname" => parse_gh_api(rest.get(1..).unwrap_or(&[]), acc),
        _ if arg.starts_with("--method=") => parse_gh_api(
            rest,
            GhApiCall {
                method: arg.strip_prefix("--method=").map(str::to_ascii_uppercase),
                ..acc
            },
        ),
        _ if arg.starts_with("--input=") => parse_gh_api(
            rest,
            GhApiCall {
                has_input: true,
                ..acc
            },
        ),
        _ if arg.starts_with("--raw-field=") || arg.starts_with("--field=") => {
            let fields = arg
                .strip_prefix("--raw-field=")
                .or_else(|| arg.strip_prefix("--field="))
                .and_then(|raw| raw.split_once('='))
                .map_or(acc.fields.clone(), |(k, v)| {
                    acc.fields
                        .into_iter()
                        .chain(std::iter::once((k.to_owned(), v.to_owned())))
                        .collect()
                });
            parse_gh_api(rest, GhApiCall { fields, ..acc })
        }
        _ if !arg.starts_with('-') && acc.endpoint.is_none() => parse_gh_api(
            rest,
            GhApiCall {
                endpoint: Some(arg.to_owned()),
                ..acc
            },
        ),
        _ => parse_gh_api(rest, acc),
    }
}

fn inspect_gh_api(args: &[String], default_branch: Option<&str>) -> Option<GuardViolation> {
    let parsed = parse_gh_api(args, GhApiCall::default());
    let path = parsed.endpoint?;
    if !is_pulls_endpoint(&path) {
        return None;
    }

    let effective_method = parsed.method.unwrap_or_else(|| {
        if parsed.has_input || !parsed.fields.is_empty() {
            "POST".to_owned()
        } else {
            "GET".to_owned()
        }
    });

    if !matches!(effective_method.as_str(), "POST" | "PATCH" | "PUT") {
        return None;
    }

    if parsed.has_input
        || parsed
            .fields
            .iter()
            .any(|(k, _)| k == "title" || k == "body")
    {
        return Some(GuardViolation::DirectTitleOrBody {
            command: "gh api".to_owned(),
        });
    }

    parsed
        .fields
        .iter()
        .rfind(|(k, _)| k == "base")
        .filter(|(_, base)| !is_default_branch(base, default_branch))
        .map(|(_, base)| GuardViolation::NonDefaultBaseRetarget {
            command: "gh api".to_owned(),
            base: base.clone(),
        })
}

fn is_pulls_endpoint(path: &str) -> bool {
    let trimmed = path.trim_matches('/');
    let parts: Vec<&str> = trimmed.split('/').collect();
    match parts.as_slice() {
        ["repos", owner, repo, "pulls"] => !owner.is_empty() && !repo.is_empty(),
        ["repos", owner, repo, "pulls", num] => {
            !owner.is_empty()
                && !repo.is_empty()
                && !num.is_empty()
                && num.bytes().all(|byte| byte.is_ascii_digit())
        }
        _ => false,
    }
}

fn is_default_branch(branch: &str, default_branch: Option<&str>) -> bool {
    match default_branch {
        Some(expected) => branch == expected,
        None => branch == "main" || branch == "master",
    }
}

/// Pure shell command splitter that extracts simple command word vectors while
/// respecting single quotes, double quotes, backslash escapes, `#` comments,
/// heredocs, and command separators (`;`, `&&`, `||`, `|`, `&`, newlines, `(`, `)`).
pub(crate) fn extract_simple_commands(input: &str) -> Vec<Vec<String>> {
    let mut commands: Vec<Vec<String>> = Vec::new();
    let mut current_cmd: Vec<String> = Vec::new();
    let mut current_word = String::new();
    let mut in_word = false;

    let chars: Vec<char> = input.chars().collect();
    let mut idx = 0usize;
    let mut pending_heredoc: Option<String> = None;

    while idx < chars.len() {
        let ch = chars[idx];

        // If we are at a newline and a heredoc delimiter was queued, skip lines
        // until the matching delimiter line.
        if ch == '\n' {
            flush_word(&mut current_cmd, &mut current_word, &mut in_word);
            flush_command(&mut commands, &mut current_cmd);
            idx += 1;
            if let Some(delim) = pending_heredoc.take() {
                while idx < chars.len() {
                    let line_start = idx;
                    while idx < chars.len() && chars[idx] != '\n' {
                        idx += 1;
                    }
                    let line: String = chars[line_start..idx].iter().collect();
                    if idx < chars.len() && chars[idx] == '\n' {
                        idx += 1;
                    }
                    if line.trim() == delim {
                        break;
                    }
                }
            }
            continue;
        }

        // Comment starts only at word boundary.
        if ch == '#' && !in_word {
            while idx < chars.len() && chars[idx] != '\n' {
                idx += 1;
            }
            continue;
        }

        // Heredoc operator `<<` or `<<-`.
        if ch == '<' && chars.get(idx + 1) == Some(&'<') {
            flush_word(&mut current_cmd, &mut current_word, &mut in_word);
            idx += 2;
            if chars.get(idx) == Some(&'-') {
                idx += 1;
            }
            while idx < chars.len() && (chars[idx] == ' ' || chars[idx] == '\t') {
                idx += 1;
            }
            let mut delim = String::new();
            while idx < chars.len()
                && !chars[idx].is_whitespace()
                && !matches!(chars[idx], ';' | '|' | '&' | '(' | ')')
            {
                let dch = chars[idx];
                if dch != '\'' && dch != '"' && dch != '\\' {
                    delim.push(dch);
                }
                idx += 1;
            }
            if !delim.is_empty() {
                pending_heredoc = Some(delim);
            }
            continue;
        }

        // Command separators.
        if matches!(ch, ';' | '|' | '&' | '(' | ')') {
            flush_word(&mut current_cmd, &mut current_word, &mut in_word);
            flush_command(&mut commands, &mut current_cmd);
            if (ch == '|' && chars.get(idx + 1) == Some(&'|'))
                || (ch == '&' && chars.get(idx + 1) == Some(&'&'))
            {
                idx += 2;
            } else {
                idx += 1;
            }
            continue;
        }

        if ch.is_whitespace() {
            flush_word(&mut current_cmd, &mut current_word, &mut in_word);
            idx += 1;
            continue;
        }

        in_word = true;
        match ch {
            '\'' => {
                idx += 1;
                while idx < chars.len() && chars[idx] != '\'' {
                    current_word.push(chars[idx]);
                    idx += 1;
                }
                if idx < chars.len() {
                    idx += 1;
                }
            }
            '"' => {
                idx += 1;
                while idx < chars.len() && chars[idx] != '"' {
                    if chars[idx] == '\\' && idx + 1 < chars.len() {
                        current_word.push(chars[idx + 1]);
                        idx += 2;
                    } else {
                        current_word.push(chars[idx]);
                        idx += 1;
                    }
                }
                if idx < chars.len() {
                    idx += 1;
                }
            }
            '\\' => {
                if idx + 1 < chars.len() {
                    current_word.push(chars[idx + 1]);
                    idx += 2;
                } else {
                    idx += 1;
                }
            }
            other => {
                current_word.push(other);
                idx += 1;
            }
        }
    }

    flush_word(&mut current_cmd, &mut current_word, &mut in_word);
    flush_command(&mut commands, &mut current_cmd);
    commands
}

fn flush_word(cmd: &mut Vec<String>, word: &mut String, in_word: &mut bool) {
    if *in_word {
        cmd.push(std::mem::take(word));
        *in_word = false;
    }
}

fn flush_command(commands: &mut Vec<Vec<String>>, cmd: &mut Vec<String>) {
    if !cmd.is_empty() {
        commands.push(std::mem::take(cmd));
    }
}

#[derive(Debug, Serialize)]
struct HookEnvelope {
    #[serde(rename = "hookSpecificOutput")]
    hook_specific_output: HookOutput,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum HookOutput {
    Deny {
        #[serde(rename = "hookEventName")]
        hook_event_name: &'static str,
        #[serde(rename = "permissionDecision")]
        permission_decision: &'static str,
        #[serde(rename = "permissionDecisionReason")]
        permission_decision_reason: String,
    },
    Ask {
        #[serde(rename = "hookEventName")]
        hook_event_name: &'static str,
        #[serde(rename = "permissionDecision")]
        permission_decision: &'static str,
        #[serde(rename = "permissionDecisionReason")]
        permission_decision_reason: String,
    },
    Remind {
        #[serde(rename = "hookEventName")]
        hook_event_name: &'static str,
        #[serde(rename = "additionalContext")]
        additional_context: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denies_gh_pr_create_fill_and_hand_written_body_and_api_patch() {
        assert_eq!(
            inspect_command_line("gh pr create --fill", Some("master")),
            Some(GuardViolation::DirectTitleOrBody {
                command: "gh pr create".to_owned(),
            })
        );
        assert_eq!(
            inspect_command_line("env FOO=1 gh pr edit 12 --body 'manual'", Some("master")),
            Some(GuardViolation::DirectTitleOrBody {
                command: "gh pr edit".to_owned(),
            })
        );
        assert_eq!(
            inspect_command_line(
                "gh api --method PATCH repos/nhooey/git-marshal/pulls/1 -f body=hi",
                Some("master")
            ),
            Some(GuardViolation::DirectTitleOrBody {
                command: "gh api".to_owned(),
            })
        );
    }

    #[test]
    fn allows_mentions_in_commit_messages_heredocs_and_read_only_gh_calls() {
        assert_eq!(
            inspect_command_line("git commit -m 'Avoid gh pr create --fill'", Some("master")),
            None
        );
        assert_eq!(
            inspect_command_line("cat <<'EOF'\ngh pr create --fill\nEOF", Some("master")),
            None
        );
        assert_eq!(
            inspect_command_line("gh api repos/nhooey/git-marshal/pulls/1", Some("master")),
            None
        );
        assert_eq!(
            inspect_command_line("gh pr edit 12 --base master", Some("master")),
            None
        );
    }

    #[test]
    fn denies_retargeting_onto_non_default_branch() {
        assert_eq!(
            inspect_command_line("gh pr edit 12 --base feature-parent", Some("master")),
            Some(GuardViolation::NonDefaultBaseRetarget {
                command: "gh pr edit".to_owned(),
                base: "feature-parent".to_owned(),
            })
        );
    }

    #[test]
    fn formats_hook_json_for_block_remind_and_off() {
        let payload = r#"{"tool_name":"Bash","tool_input":{"command":"gh pr create --fill"}}"#;
        let block = evaluate_hook_payload(payload, GuardMode::Block, Some("master"));
        assert!(
            block
                .as_deref()
                .is_some_and(|out| out.contains("\"permissionDecision\":\"deny\""))
        );

        let antigravity_payload =
            r#"{"tool_name":"run_command","tool_input":{"CommandLine":"gh pr create --fill"}}"#;
        let agy_block =
            evaluate_hook_payload(antigravity_payload, GuardMode::Block, Some("master"));
        assert!(
            agy_block
                .as_deref()
                .is_some_and(|out| out.contains("\"permissionDecision\":\"deny\""))
        );

        let remind = evaluate_hook_payload(payload, GuardMode::Remind, Some("master"));
        assert!(
            remind
                .as_deref()
                .is_some_and(|out| out.contains("\"additionalContext\""))
        );

        assert_eq!(
            evaluate_hook_payload(payload, GuardMode::Off, Some("master")),
            None
        );

        assert_eq!(
            mode_from_preferences(&["- Write guard: block\n".to_owned()]),
            GuardMode::Block
        );
        assert_eq!(
            mode_from_preferences(&["- Write guard: deny\n".to_owned()]),
            GuardMode::Block
        );
        assert_eq!(
            mode_from_preferences(&["- Write guard: remind\n".to_owned()]),
            GuardMode::Remind
        );
        assert_eq!(
            mode_from_preferences(&["- Write guard: off\n".to_owned()]),
            GuardMode::Off
        );
    }
}
