//! Command-line interface for `git-marshal`.

mod auth;
mod common;
mod hooks;
mod merge;
mod stack;
mod status;
mod sync;

use std::path::PathBuf;

use clap::builder::{OsStringValueParser, TypedValueParser as _};
use clap::{Parser, Subcommand};

use crate::cli::auth::{
    AuthCommand, ConfigCommand, run_auth_exec, run_config_check, run_config_print_default,
    run_config_show,
};
use crate::cli::common::{CommonSyncArgs, ConfigOverrideArgs};
use crate::cli::hooks::{
    GuardModeArg, run_check_commits, run_commit_msg, run_guard, run_post_tool_use, run_pre_push,
    run_prepare_commit_msg,
};
use crate::cli::merge::{MergeCommand, run_merge};
use crate::cli::stack::{StackCommand, run_stack};
use crate::cli::status::{StatusFormatArg, run_activity, run_status, run_watch};
use crate::cli::sync::{run_check, run_close, run_edit_body, run_render, run_rewrite, run_sync};

#[derive(Debug, Parser)]
#[command(
    name = "git-marshal",
    version,
    about = "Pull request, stack, and merge-train tooling"
)]
pub struct Cli {
    /// Run as if git-marshal was started in `<PATH>` instead of the current working directory.
    /// May be repeated; each non-absolute path is interpreted relative to the preceding one.
    #[arg(
        short = 'C',
        value_name = "PATH",
        global = true,
        value_parser = OsStringValueParser::new().map(PathBuf::from)
    )]
    directory: Vec<PathBuf>,

    #[command(flatten)]
    auth: ConfigOverrideArgs,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Render pull request title and body from commits without touching GitHub.
    Render(CommonSyncArgs),

    /// Create or update the open pull request so it mirrors its commit range.
    Sync {
        #[command(flatten)]
        common: CommonSyncArgs,

        /// Open a new pull request as a draft, or convert an existing open PR to draft (WIP push).
        #[arg(long, conflicts_with = "ready")]
        draft: bool,

        /// Mark an existing draft pull request ready for review.
        #[arg(long, conflicts_with = "draft")]
        ready: bool,

        /// Require all check runs to be green before marking ready with `--ready`.
        #[arg(long, requires = "ready")]
        require_green: bool,

        /// Automatically push the head branch to `origin` before creating a PR if not yet pushed.
        #[arg(long, alias = "auto-push")]
        push: bool,

        /// Backup file holding the live PR body when intentionally dropping hand-edited text.
        #[arg(long)]
        dropped_text_saved: Option<PathBuf>,

        /// Overwrite a hand-edited body without checking for unfolded text.
        #[arg(long)]
        force: bool,
    },

    /// Check whether an open pull request has drifted from its commit range.
    Check(CommonSyncArgs),

    /// Perform an optimistic-concurrency body edit against the live pull request.
    EditBody {
        /// Repository slug (`owner/name`; defaults to `origin`).
        #[arg(long)]
        repo: Option<String>,

        /// Pull request number.
        #[arg(long)]
        pr: u64,

        /// File holding the base body your draft started from.
        #[arg(long)]
        base_file: PathBuf,

        /// File holding the new draft body to save.
        #[arg(long)]
        new_file: PathBuf,
    },

    /// Back up, archive, force-push with lease, and re-sync a rewritten pull request.
    Rewrite {
        #[command(flatten)]
        common: CommonSyncArgs,

        /// Backup JSON path for idempotent resumption (defaults to temp dir).
        #[arg(long)]
        backup: Option<PathBuf>,

        /// Optional file path to write a title/body diff summary.
        #[arg(long)]
        diff_out: Option<PathBuf>,

        /// Replace an unrecognised hand-edited body after verifying it matches the backup.
        #[arg(long)]
        replace_unrecognised_body: bool,

        /// Preview rewrite without archiving, pushing, or mutating GitHub.
        #[arg(long)]
        dry_run: bool,
    },

    /// Archive and close a pull request after verifying stack and base-branch invariants.
    Close {
        /// Repository slug (`owner/name`; defaults to `origin`).
        #[arg(long)]
        repo: Option<String>,

        /// Pull request number.
        #[arg(long)]
        pr: u64,

        /// Reason recorded in the closing comment.
        #[arg(long)]
        reason: String,

        /// Optional superseding pull request or commit label.
        #[arg(long)]
        superseded_by: Option<String>,

        /// Mark that the PR belongs to an open linked stack (forces refusal).
        #[arg(long)]
        in_linked_stack: bool,

        /// Preview without archiving or mutating GitHub.
        #[arg(long)]
        dry_run: bool,
    },

    /// Render canonical pull request status lines, Markdown tables, or JSON.
    Status {
        /// Repository slug (`owner/name`; defaults to `origin`).
        #[arg(long)]
        repo: Option<String>,

        /// Optional specific pull request number (defaults to all open PRs).
        #[arg(long)]
        pr: Option<u64>,

        /// Output format.
        #[arg(long, value_enum, default_value_t = StatusFormatArg::Markdown)]
        format: StatusFormatArg,
    },

    /// Poll one or more pull requests for check, comment, review, mergeability, base-branch, and state changes.
    Watch {
        /// Default repository slug (`owner/name`; defaults to `origin`) for bare PR numbers.
        #[arg(long)]
        repo: Option<String>,

        /// Pull request target (`<num>`, `<owner>/<repo>#<num>`, or PR URL); repeatable.
        #[arg(long = "pr", required = true)]
        prs: Vec<String>,

        /// Optional human-readable label (ignored; shown in process/task listings).
        #[arg(long, value_name = "TEXT")]
        comment: Option<String>,

        /// Suppress non-terminal initial baseline events (used when re-arming a monitor).
        #[arg(long)]
        quiet_initial: bool,

        /// Exit cleanly at the end of the first poll cycle that emits one or more events
        /// (implies `--quiet-initial` so non-terminal baseline state does not trigger an immediate exit).
        #[arg(long)]
        exit_on_event: bool,

        /// Seconds between polls.
        #[arg(long, default_value_t = 30)]
        interval: u64,

        /// Maximum number of polls before exiting with code 124 (unbounded unless specified).
        #[arg(long)]
        max_polls: Option<usize>,

        /// Maximum seconds to wait before exiting with code 124 (unbounded by default; 0 also disables the limit).
        #[arg(long)]
        timeout: Option<u64>,

        /// Emit full underlying error details (including backtraces) on transient poll warnings.
        #[arg(long, short = 'v')]
        verbose: bool,
    },

    /// Show a time-sorted repository activity timeline for one user since a timestamp.
    Activity {
        /// Repository slug (`owner/name`; defaults to `origin`).
        #[arg(long)]
        repo: Option<String>,

        /// GitHub login to filter activity by.
        #[arg(long)]
        user: String,

        /// RFC 3339 lower-bound timestamp (e.g. `2026-12-01T00:00:00Z`).
        #[arg(long)]
        since: String,

        /// Emit JSON instead of plain text lines.
        #[arg(long)]
        json: bool,
    },

    /// Build, publish, or inspect a single-commit pull request stack.
    Stack {
        #[command(subcommand)]
        action: StackCommand,
    },

    /// Plan, test, decide, and manage multi-repository merge trains.
    Merge {
        #[command(subcommand)]
        action: MergeCommand,
    },

    /// Validate a PreToolUse hook JSON payload on stdin to block hand-written PR mutations.
    Guard {
        /// Explicit override for guard mode instead of reading preferences files.
        #[arg(long)]
        mode: Option<GuardModeArg>,

        /// Optional JSONL debug-log file path (also honors `GIT_MARSHAL_GUARD_DEBUG_LOG`).
        #[arg(long)]
        debug_log: Option<PathBuf>,
    },

    /// Handle a PostToolUse hook JSON payload on stdin (PR re-sync, drift check, watcher reminder).
    PostToolUse,

    /// Resolve a GitHub token and execute a child command with `GITHUB_TOKEN` injected.
    Auth {
        #[command(subcommand)]
        action: AuthCommand,
    },

    /// Inspect effective or shipped default configuration without reading credentials.
    Config {
        #[command(subcommand)]
        action: ConfigCommand,
    },

    /// Stamp `Assisted-by: <harness>:<model>` into a commit message file from live agent metadata.
    PrepareCommitMsg {
        /// Path to the commit message file passed by git's `prepare-commit-msg` hook.
        msg_file: PathBuf,

        /// Optional commit message source passed by git (e.g. `message`, `merge`, `commit`).
        source: Option<String>,

        /// Optional commit SHA passed by git when amending or using `-c`/`-C`.
        sha: Option<String>,
    },

    /// Lint a commit message file against the unified skill commit-message policy (git `commit-msg` hook).
    CommitMsg {
        /// Path to the commit message file to validate.
        msg_file: PathBuf,

        /// Require Conventional Commits (`type(scope)!: description`), overriding preferences.
        #[arg(long)]
        conventional: bool,

        /// Treat style reminders as blocking failures (exit non-zero).
        #[arg(long)]
        strict: bool,
    },

    /// Lint every commit in a revision range against the unified skill commit-message policy.
    CheckCommits {
        /// Commit range `<a>..<b>` (defaults to `<default-branch>..HEAD`).
        #[arg(long)]
        range: Option<String>,

        /// Require Conventional Commits (`type(scope)!: description`), overriding preferences.
        #[arg(long)]
        conventional: bool,

        /// Treat style reminders as blocking failures (exit non-zero).
        #[arg(long)]
        strict: bool,

        /// Downgrade `fixup!`/`squash!`/`amend!` commits from blocking to reminders.
        #[arg(long)]
        allow_fixup: bool,
    },

    /// Check pushed commits for `fixup!`/`squash!`/`amend!` noise commits (git `pre-push` hook).
    PrePush {
        /// Optional remote name passed by git's `pre-push` hook.
        remote: Option<String>,

        /// Optional remote URL passed by git's `pre-push` hook.
        url: Option<String>,

        /// Treat the pushed branch as having an open pull request (blocks on noise commits).
        #[arg(long)]
        has_open_pr: bool,

        /// Explicit commit range `<a>..<b>` instead of reading git `pre-push` ref lines from stdin.
        #[arg(long)]
        range: Option<String>,

        /// Target branch name used with `--range` to decide `remind` vs `block`.
        #[arg(long)]
        branch: Option<String>,

        /// Probe repository PR history and current branch state, printing `KEY=value` push-mode signals.
        #[arg(long, alias = "detect-push-mode")]
        detect_mode: bool,
    },
}

/// Runs the CLI and returns a POSIX process exit code.
#[must_use]
pub fn run() -> i32 {
    let cli = Cli::parse();
    if let Err(err) = apply_working_directories(&cli.directory) {
        eprintln!("{err}");
        return 2;
    }
    let auth_overrides = cli.auth.to_auth_overrides();
    let Some(command) = cli.command else {
        return 0;
    };

    match command {
        Command::Render(args) => run_render(&args, &auth_overrides),
        Command::Sync {
            common,
            draft,
            ready,
            require_green,
            push,
            dropped_text_saved,
            force,
        } => run_sync(
            &common,
            draft,
            ready,
            require_green,
            push,
            dropped_text_saved.as_deref(),
            force,
            &auth_overrides,
        ),
        Command::Check(args) => run_check(&args, &auth_overrides),
        Command::EditBody {
            repo,
            pr,
            base_file,
            new_file,
        } => run_edit_body(repo.as_deref(), pr, &base_file, &new_file, &auth_overrides),
        Command::Rewrite {
            common,
            backup,
            diff_out,
            replace_unrecognised_body,
            dry_run,
        } => run_rewrite(
            &common,
            backup.as_deref(),
            diff_out.as_deref(),
            replace_unrecognised_body,
            dry_run,
            &auth_overrides,
        ),
        Command::Close {
            repo,
            pr,
            reason,
            superseded_by,
            in_linked_stack,
            dry_run,
        } => run_close(
            repo.as_deref(),
            pr,
            &reason,
            superseded_by.as_deref(),
            in_linked_stack,
            dry_run,
            &auth_overrides,
        ),
        Command::Status { repo, pr, format } => {
            run_status(repo.as_deref(), pr, format, &auth_overrides)
        }
        Command::Watch {
            repo,
            prs,
            comment: _,
            quiet_initial,
            exit_on_event,
            interval,
            max_polls,
            timeout,
            verbose,
        } => run_watch(
            repo.as_deref(),
            &prs,
            quiet_initial,
            exit_on_event,
            interval,
            max_polls,
            timeout,
            verbose,
            &auth_overrides,
        ),
        Command::Activity {
            repo,
            user,
            since,
            json,
        } => run_activity(repo.as_deref(), &user, &since, json, &auth_overrides),
        Command::Stack { action } => run_stack(action, &auth_overrides),
        Command::Merge { action } => run_merge(action, &auth_overrides),
        Command::Guard { mode, debug_log } => run_guard(mode, debug_log.as_deref()),
        Command::PostToolUse => run_post_tool_use(&auth_overrides),
        Command::Auth { action } => match action {
            AuthCommand::Exec {
                scope,
                reason,
                quiet,
                command,
            } => run_auth_exec(scope, reason.as_deref(), quiet, &command, &auth_overrides),
        },
        Command::Config { action } => match action {
            ConfigCommand::Show { config } => run_config_show(config.as_deref(), &auth_overrides),
            ConfigCommand::Check { config } => run_config_check(config.as_deref(), &auth_overrides),
            ConfigCommand::PrintDefault => run_config_print_default(),
        },
        Command::PrepareCommitMsg {
            msg_file,
            source,
            sha: _,
        } => run_prepare_commit_msg(&msg_file, source.as_deref()),
        Command::CommitMsg {
            msg_file,
            conventional,
            strict,
        } => run_commit_msg(&msg_file, conventional, strict, &auth_overrides),
        Command::CheckCommits {
            range,
            conventional,
            strict,
            allow_fixup,
        } => run_check_commits(
            range.as_deref(),
            conventional,
            strict,
            allow_fixup,
            &auth_overrides,
        ),
        Command::PrePush {
            remote,
            url: _,
            has_open_pr,
            range,
            branch,
            detect_mode,
        } => run_pre_push(
            remote.as_deref(),
            has_open_pr,
            range.as_deref(),
            branch.as_deref(),
            detect_mode,
            &auth_overrides,
        ),
    }
}

fn apply_working_directories(dirs: &[PathBuf]) -> Result<(), String> {
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        std::env::set_current_dir(dir)
            .map_err(|err| format!("cannot change to '{}': {err}", dir.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::Path;

    use super::*;
    use crate::cli::auth::AuthScopeArg;
    use crate::cli::hooks::conventional_commits_from_preferences;
    use crate::cli::merge::MergeJournalCommand;
    use crate::cli::status::{resolve_watch_limits, rust_backtrace_enabled_from_value};

    #[test]
    fn watch_cli_parses_single_and_repeatable_pr_targets_and_exit_on_event()
    -> Result<(), clap::Error> {
        let single = Cli::try_parse_from(["git-marshal", "watch", "--pr", "12"])?;
        assert!(matches!(
            single.command,
            Some(Command::Watch {
                repo: None,
                ref prs,
                comment: None,
                quiet_initial: false,
                exit_on_event: false,
                interval: 30,
                max_polls: None,
                timeout: None,
                verbose: false,
            }) if prs == &vec!["12".to_owned()]
        ));

        let multi = Cli::try_parse_from([
            "git-marshal",
            "watch",
            "--repo",
            "octocat/alpha",
            "--pr",
            "12",
            "--pr",
            "octocat/beta#34",
            "--pr",
            "https://github.com/octocat/gamma/pull/56",
            "--quiet-initial",
            "--exit-on-event",
            "--interval",
            "15",
            "--max-polls",
            "10",
            "--timeout",
            "0",
            "--verbose",
        ])?;
        assert!(matches!(
            multi.command,
            Some(Command::Watch {
                repo: Some(ref repo),
                ref prs,
                comment: None,
                quiet_initial: true,
                exit_on_event: true,
                interval: 15,
                max_polls: Some(10),
                timeout: Some(0),
                verbose: true,
            }) if repo == "octocat/alpha"
                && prs == &vec![
                    "12".to_owned(),
                    "octocat/beta#34".to_owned(),
                    "https://github.com/octocat/gamma/pull/56".to_owned(),
                ]
        ));
        Ok(())
    }

    #[test]
    fn watch_cli_accepts_comment_flag_without_changing_watch_options() -> Result<(), clap::Error> {
        let with_comment = Cli::try_parse_from([
            "git-marshal",
            "watch",
            "--pr",
            "owner/repo#1",
            "--comment",
            "Actual PR title",
            "--quiet-initial",
            "--exit-on-event",
        ])?;
        let without_comment = Cli::try_parse_from([
            "git-marshal",
            "watch",
            "--pr",
            "owner/repo#1",
            "--quiet-initial",
            "--exit-on-event",
        ])?;

        let watch_options = |command| match command {
            Some(Command::Watch {
                repo,
                prs,
                comment: _,
                quiet_initial,
                exit_on_event,
                interval,
                max_polls,
                timeout,
                verbose,
            }) => Some((
                repo,
                prs,
                quiet_initial,
                exit_on_event,
                interval,
                max_polls,
                timeout,
                verbose,
            )),
            _ => None,
        };

        assert_eq!(
            watch_options(with_comment.command),
            watch_options(without_comment.command)
        );
        Ok(())
    }

    #[test]
    fn watch_limits_and_backtrace_env_resolution() {
        assert_eq!(resolve_watch_limits(None, None), (None, None));
        assert_eq!(resolve_watch_limits(Some(10), None), (Some(10), None));
        assert_eq!(resolve_watch_limits(None, Some(0)), (None, None));
        assert_eq!(resolve_watch_limits(Some(5), Some(0)), (Some(5), None));
        assert_eq!(resolve_watch_limits(None, Some(120)), (None, Some(120)));
        assert_eq!(
            resolve_watch_limits(Some(10), Some(120)),
            (Some(10), Some(120))
        );

        assert!(!rust_backtrace_enabled_from_value(None));
        assert!(!rust_backtrace_enabled_from_value(Some("")));
        assert!(!rust_backtrace_enabled_from_value(Some("0")));
        assert!(rust_backtrace_enabled_from_value(Some("1")));
        assert!(rust_backtrace_enabled_from_value(Some("full")));
    }

    #[test]
    fn global_c_flag_parses_before_after_and_repeated() -> Result<(), clap::Error> {
        let before = Cli::try_parse_from(["git-marshal", "-C", "/tmp/repo", "status"])?;
        assert_eq!(before.directory, vec![PathBuf::from("/tmp/repo")]);
        assert!(matches!(before.command, Some(Command::Status { .. })));

        let sync = Cli::try_parse_from(["git-marshal", "-C", "/tmp/repo", "sync", "--draft"])?;
        assert_eq!(sync.directory, vec![PathBuf::from("/tmp/repo")]);
        assert!(matches!(
            sync.command,
            Some(Command::Sync { draft: true, .. })
        ));

        let after = Cli::try_parse_from(["git-marshal", "status", "-C", "/tmp/repo"])?;
        assert_eq!(after.directory, vec![PathBuf::from("/tmp/repo")]);
        assert!(matches!(after.command, Some(Command::Status { .. })));

        let attached = Cli::try_parse_from(["git-marshal", "-C/tmp/attached", "render"])?;
        assert_eq!(attached.directory, vec![PathBuf::from("/tmp/attached")]);
        assert!(matches!(attached.command, Some(Command::Render(_))));

        let repeated = Cli::try_parse_from([
            "git-marshal",
            "-C",
            "/first",
            "-C",
            "second",
            "-C",
            "",
            "stack",
            "status",
            "--plan",
            "plan.json",
            "--journal",
            "journal.jsonl",
        ])?;
        assert_eq!(
            repeated.directory,
            vec![
                PathBuf::from("/first"),
                PathBuf::from("second"),
                PathBuf::from(""),
            ]
        );
        assert!(matches!(
            repeated.command,
            Some(Command::Stack {
                action: StackCommand::Status { .. }
            })
        ));
        Ok(())
    }

    #[test]
    fn config_cli_parses_show_check_and_print_default() -> Result<(), clap::Error> {
        let show = Cli::try_parse_from(["git-marshal", "config", "show"])?;
        assert!(matches!(
            show.command,
            Some(Command::Config {
                action: ConfigCommand::Show { config: None }
            })
        ));

        let show_explicit =
            Cli::try_parse_from(["git-marshal", "config", "show", "--config", "/tmp/c.yaml"])?;
        assert!(matches!(
            show_explicit.command,
            Some(Command::Config {
                action: ConfigCommand::Show {
                    config: Some(ref path)
                }
            }) if path == Path::new("/tmp/c.yaml")
        ));

        let check =
            Cli::try_parse_from(["git-marshal", "config", "check", "--config", "/tmp/c.yaml"])?;
        assert!(matches!(
            check.command,
            Some(Command::Config {
                action: ConfigCommand::Check {
                    config: Some(ref path)
                }
            }) if path == Path::new("/tmp/c.yaml")
        ));

        let print_default = Cli::try_parse_from(["git-marshal", "config", "print-default"])?;
        assert!(matches!(
            print_default.command,
            Some(Command::Config {
                action: ConfigCommand::PrintDefault
            })
        ));
        Ok(())
    }

    #[test]
    fn auth_exec_cli_parses_scope_reason_quiet_and_child_command() -> Result<(), clap::Error> {
        let parsed = Cli::try_parse_from([
            "git-marshal",
            "auth",
            "exec",
            "--scope",
            "merge",
            "--reason",
            "land stack",
            "--quiet",
            "--",
            "gh",
            "api",
            "--method",
            "PUT",
            "user",
        ])?;
        assert!(matches!(
            parsed.command,
            Some(Command::Auth {
                action: AuthCommand::Exec {
                    scope: AuthScopeArg::Merge,
                    reason: Some(ref reason),
                    quiet: true,
                    ref command,
                }
            }) if reason == "land stack"
                && command
                    == &vec![
                        OsString::from("gh"),
                        OsString::from("api"),
                        OsString::from("--method"),
                        OsString::from("PUT"),
                        OsString::from("user"),
                    ]
        ));
        Ok(())
    }

    #[test]
    fn secretspec_file_accepts_empty_string_to_unset() -> Result<(), clap::Error> {
        let separate = Cli::try_parse_from(["git-marshal", "sync", "--secretspec-file", ""])?;
        assert_eq!(
            separate.auth.to_auth_overrides().cli_sets,
            vec!["plugins.secretspec.file=null"]
        );

        let attached =
            Cli::try_parse_from(["git-marshal", "--secretspec-file=", "config", "show"])?;
        assert_eq!(
            attached.auth.to_auth_overrides().cli_sets,
            vec!["plugins.secretspec.file=null"]
        );
        Ok(())
    }

    #[test]
    fn merge_cli_parses_all_subcommands_and_global_flags() -> Result<(), clap::Error> {
        let plan = Cli::try_parse_from([
            "git-marshal",
            "merge",
            "plan",
            "--facts",
            "facts.json",
            "--journal",
            "journal.jsonl",
        ])?;
        assert!(matches!(
            plan.command,
            Some(Command::Merge {
                action: MergeCommand::Plan {
                    journal: Some(_),
                    ..
                }
            })
        ));

        let decide = Cli::try_parse_from([
            "git-marshal",
            "merge",
            "decide",
            "--plan",
            "plan.json",
            "--results",
            "results.json",
        ])?;
        assert!(matches!(
            decide.command,
            Some(Command::Merge {
                action: MergeCommand::Decide { .. }
            })
        ));

        let conflicts = Cli::try_parse_from([
            "git-marshal",
            "merge",
            "conflicts",
            "--results",
            "results.json",
            "--plan",
            "plan.json",
        ])?;
        assert!(matches!(
            conflicts.command,
            Some(Command::Merge {
                action: MergeCommand::Conflicts { plan: Some(_), .. }
            })
        ));

        let test = Cli::try_parse_from([
            "git-marshal",
            "-C",
            "/tmp/workspace",
            "merge",
            "test",
            "--plan",
            "plan.json",
            "--test",
            "cargo test",
            "--max-tests",
            "4",
            "--dry-run",
            "--secretspec-merge-profile",
            "custom-merge",
        ])?;
        assert_eq!(test.directory, vec![PathBuf::from("/tmp/workspace")]);
        let overrides = test.auth.to_auth_overrides();
        assert!(overrides.merge_profile_from_cli);
        assert_eq!(
            overrides.cli_sets,
            vec!["plugins.secretspec.profiles.merge=\"custom-merge\""]
        );
        assert!(matches!(
            test.command,
            Some(Command::Merge {
                action: MergeCommand::Test {
                    max_tests: 4,
                    dry_run: true,
                    ..
                }
            })
        ));

        let sync_checkout = Cli::try_parse_from([
            "git-marshal",
            "merge",
            "sync-checkout",
            "--checkout",
            "/tmp/repo",
            "--default-branch",
            "main",
        ])?;
        assert!(matches!(
            sync_checkout.command,
            Some(Command::Merge {
                action: MergeCommand::SyncCheckout { .. }
            })
        ));

        let journal_status = Cli::try_parse_from([
            "git-marshal",
            "merge",
            "journal",
            "status",
            "--file",
            "journal.jsonl",
        ])?;
        assert!(matches!(
            journal_status.command,
            Some(Command::Merge {
                action: MergeCommand::Journal {
                    action: MergeJournalCommand::Status { .. }
                }
            })
        ));

        let journal_recover = Cli::try_parse_from([
            "git-marshal",
            "merge",
            "journal",
            "recover",
            "--file",
            "journal.jsonl",
        ])?;
        assert!(matches!(
            journal_recover.command,
            Some(Command::Merge {
                action: MergeCommand::Journal {
                    action: MergeJournalCommand::Recover { .. }
                }
            })
        ));
        Ok(())
    }

    #[test]
    fn commit_msg_and_check_commits_cli_parse() -> Result<(), clap::Error> {
        let commit_msg = Cli::try_parse_from([
            "git-marshal",
            "commit-msg",
            ".git/COMMIT_EDITMSG",
            "--conventional",
            "--strict",
        ])?;
        assert!(matches!(
            commit_msg.command,
            Some(Command::CommitMsg {
                ref msg_file,
                conventional: true,
                strict: true,
            }) if msg_file == Path::new(".git/COMMIT_EDITMSG")
        ));

        let check_commits = Cli::try_parse_from([
            "git-marshal",
            "check-commits",
            "--range",
            "origin/master..HEAD",
            "--allow-fixup",
        ])?;
        assert!(matches!(
            check_commits.command,
            Some(Command::CheckCommits {
                range: Some(ref range),
                conventional: false,
                strict: false,
                allow_fixup: true,
            }) if range == "origin/master..HEAD"
        ));

        assert!(conventional_commits_from_preferences(&[
            "- Conventional commits: on\n".to_owned()
        ]));
        assert!(!conventional_commits_from_preferences(&[
            "- Conventional commits: off\n".to_owned()
        ]));
        assert!(!conventional_commits_from_preferences(&[]));
        Ok(())
    }
}
