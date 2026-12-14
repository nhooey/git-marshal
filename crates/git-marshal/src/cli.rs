//! Command-line interface for `git-marshal`.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};

use clap::builder::{OsStringValueParser, TypedValueParser as _};
use clap::{Args, Parser, Subcommand, ValueEnum};
use git_marshal_core::commit::{
    CommitLintPolicy, ViolationSeverity, lint_commit_message, strip_git_commit_comments,
};
use git_marshal_core::forge::auth::{
    AuthRequest, AuthRuntime, CommandSpec, EnvDelta, ProcessEffects, Reason, SHIPPED_DEFAULTS_YAML,
    Scope, collect_auth_env, command_from_spec, load_config_xdg,
};
use git_marshal_core::forge::github::GitHubForge;
use git_marshal_core::forge::{Forge, RepoId};
use git_marshal_core::journal::JournalFile;
use git_marshal_core::stack::PrNumber;
use jiff::Timestamp;

use crate::activity::{
    extract_pull_request_comments, format_timeline_text, merge_and_filter_timeline,
};
use crate::body::edit::{EditBodyOutcome, edit_body_optimistic};
use crate::body::guard::{GuardMode, mode_from_preferences};
use crate::close::{CliCloseArchiveEdge, CloseOutcome, CloseRequest, execute_close};
use crate::git::LocalRepo;
use crate::guard::branch_name::GitBranchListReader;
use crate::guard::evaluate_guard_payload_full;
use crate::guard::pre_push::{
    LocalNoiseCommitReader, PrePushRefUpdate, evaluate_pre_push, parse_pre_push_stdin,
};
use crate::guard::push_mode::{
    GitPushModeEdge, PrePushModeDecision, PushModeEdge as _, evaluate_pre_push_mode,
};
use crate::guard::restore::GitStatusChecker;
use crate::merge::executor::{check_merge_auth_preflight, post_merge_sync_checkout};
use crate::merge::journal::TrainJournal;
use crate::merge::plan::conflicts::build_conflict_work_file;
use crate::merge::plan::model::{FactsDocument, MergePlan, TestResults};
use crate::merge::plan::{build_plan, decide_merges};
use crate::merge::test_runner::{
    GitWorktreeWorkspace, TestRunnerConfig, TestRunnerError, run_plan_combined_tests,
};
use crate::prepare_commit_msg::{
    detect_session_attributions_from_env, prepare_commit_msg_file_with_replace,
};
use crate::rewrite::{CliRewriteEdge, RewriteOutcome, RewriteRequest, execute_rewrite};
use crate::stack::build::{GitStackWorktreeEdge, StackBuildConfig, StackBuildOutcome, build_stack};
use crate::stack::model::{
    RECOVERABLE_STOP_EXIT_CODE, StackJournalEvent, StackPlanFile, render_status_markdown,
    replay_stack_journal,
};
use crate::stack::publish::{
    CliStackPublishEdge, StackPublishError, StackPublishRequest, publish_stack,
};
use crate::status::{StatusFormat, render_status};
use crate::sync::policy::{
    TrailerPolicy, preference_choice, single_commit_policy_from_preferences,
};
use crate::sync::{
    AttributionPolicy, CheckOutcome, CheckRequest, RenderOptions, SyncOutcome, SyncRequest,
    check_pull_request, render_commits, sync_pull_request,
};
use crate::watch::{
    WatchOptions, format_targeted_event_line, parse_watch_targets, poll_pull_requests,
};

#[derive(Debug, Clone, Default, Args)]
struct ConfigOverrideArgs {
    /// Override a configuration key with YAML (`key.path=yaml_value`); repeatable.
    #[arg(long = "set", value_name = "KEY.PATH=YAML_VALUE", global = true)]
    set: Vec<String>,

    /// Path to a SecretSpec TOML manifest (pass "" to unset and enable auto-discovery).
    #[arg(long, global = true)]
    secretspec_file: Option<OsString>,

    /// SecretSpec profile for standard operations (`plugins.secretspec.profiles.standard`).
    #[arg(long, global = true)]
    secretspec_profile: Option<String>,

    /// SecretSpec profile for merge elevation (`plugins.secretspec.profiles.merge`).
    #[arg(long, global = true)]
    secretspec_merge_profile: Option<String>,

    /// SecretSpec secret key name (`plugins.secretspec.secret`).
    #[arg(long, global = true)]
    secretspec_secret: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct CliAuthOverrides {
    cli_sets: Vec<String>,
    merge_profile_from_cli: bool,
}

impl ConfigOverrideArgs {
    fn to_auth_overrides(&self) -> CliAuthOverrides {
        let mut cli_sets = Vec::new();
        let mut merge_profile_from_cli = false;

        if let Some(ref raw_file) = self.secretspec_file {
            let text = raw_file.to_string_lossy();
            if text.is_empty() {
                cli_sets.push("plugins.secretspec.file=null".to_owned());
            } else {
                let quoted = serde_json::to_string(text.as_ref())
                    .unwrap_or_else(|_| format!("{:?}", text.as_ref()));
                cli_sets.push(format!("plugins.secretspec.file={quoted}"));
            }
        }
        if let Some(ref profile) = self.secretspec_profile {
            let quoted = serde_json::to_string(profile).unwrap_or_else(|_| format!("{profile:?}"));
            cli_sets.push(format!("plugins.secretspec.profiles.standard={quoted}"));
        }
        if let Some(ref merge_profile) = self.secretspec_merge_profile {
            let quoted = serde_json::to_string(merge_profile)
                .unwrap_or_else(|_| format!("{merge_profile:?}"));
            cli_sets.push(format!("plugins.secretspec.profiles.merge={quoted}"));
            merge_profile_from_cli = true;
        }
        if let Some(ref secret) = self.secretspec_secret {
            let quoted = serde_json::to_string(secret).unwrap_or_else(|_| format!("{secret:?}"));
            cli_sets.push(format!("plugins.secretspec.secret={quoted}"));
        }

        for raw in &self.set {
            if let Some((path, _)) = raw.split_once('=')
                && path.trim() == "plugins.secretspec.profiles.merge"
            {
                merge_profile_from_cli = true;
            }
            cli_sets.push(raw.clone());
        }

        CliAuthOverrides {
            cli_sets,
            merge_profile_from_cli,
        }
    }
}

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

        /// Open a new pull request as a draft (ignored when re-syncing).
        #[arg(long)]
        draft: bool,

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
    },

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
    },
}

#[derive(Debug, Subcommand)]
enum AuthCommand {
    /// Resolve a GitHub token and run `<command>` with `GITHUB_TOKEN` in its child environment.
    Exec {
        /// Token scope (`standard` honors GH_TOKEN/GITHUB_TOKEN; `merge` requires SecretSpec elevation).
        #[arg(long, value_enum, default_value_t = AuthScopeArg::Standard)]
        scope: AuthScopeArg,

        /// Human-readable reason passed to SecretSpec (overrides automatic command reason).
        #[arg(long)]
        reason: Option<String>,

        /// Suppress the `auth:` transparency notice on stderr.
        #[arg(long)]
        quiet: bool,

        /// Command and arguments to execute after `--`.
        #[arg(last = true, required = true)]
        command: Vec<OsString>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum AuthScopeArg {
    Standard,
    Merge,
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Print effective YAML configuration without reading credentials.
    Show {
        /// Explicit YAML configuration file path instead of XDG discovery.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Validate YAML configuration and exit 0 on success or 2 on error.
    Check {
        /// Explicit YAML configuration file path instead of XDG discovery.
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Print the shipped defaults.yaml file verbatim with doc comments.
    PrintDefault,
}

#[derive(Debug, Subcommand)]
enum StackCommand {
    /// Build a single-commit stack offline in a dedicated rerere worktree.
    Build {
        /// Path to the declarative stack plan JSON file.
        #[arg(long)]
        plan: PathBuf,

        /// Path to the resumable JSONL journal file.
        #[arg(long)]
        journal: PathBuf,

        /// Dedicated worktree directory for building the stack.
        #[arg(long)]
        worktree: Option<PathBuf>,

        /// Optional test command executed at the stack tip and during bisection.
        #[arg(long)]
        test: Option<String>,

        /// Maximum test invocations during bisection.
        #[arg(long, default_value_t = 8)]
        max_tests: usize,

        /// Optional pluggable lock-file reconciliation command.
        #[arg(long)]
        on_lock_file: Option<String>,
    },

    /// Publish built stack layers (rewrite numbered PRs, open new PRs, and link the stack).
    Publish {
        /// Repository slug (`owner/name`; defaults to `origin`).
        #[arg(long)]
        repo: Option<String>,

        /// Path to the declarative stack plan JSON file.
        #[arg(long)]
        plan: PathBuf,

        /// Path to the resumable JSONL journal file.
        #[arg(long)]
        journal: PathBuf,

        /// Directory for per-PR rewrite backup JSON files.
        #[arg(long)]
        backup_dir: Option<PathBuf>,

        /// Open newly created PRs as drafts.
        #[arg(long)]
        draft: bool,

        /// Preview without mutating GitHub or pushing branches.
        #[arg(long)]
        dry_run: bool,
    },

    /// Render a Markdown status table for a stack plan and its journal.
    Status {
        /// Path to the declarative stack plan JSON file.
        #[arg(long)]
        plan: PathBuf,

        /// Path to the resumable JSONL journal file.
        #[arg(long)]
        journal: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum MergeCommand {
    /// Compute a deterministic multi-repository merge plan from facts JSON.
    Plan {
        /// Path to the facts JSON document.
        #[arg(long)]
        facts: PathBuf,

        /// Optional prior run journal JSONL to allow omitting previously recorded closed PRs.
        #[arg(long)]
        journal: Option<PathBuf>,
    },

    /// Apply combined test results to a merge plan and compute final merge decisions.
    Decide {
        /// Path to the plan JSON document.
        #[arg(long)]
        plan: PathBuf,

        /// Path to the combined test results JSON document.
        #[arg(long)]
        results: PathBuf,
    },

    /// Emit deterministic JSONL conflict work-files for agent resolution.
    Conflicts {
        /// Path to the combined test results JSON document.
        #[arg(long)]
        results: PathBuf,

        /// Optional plan JSON document to add title, head_branch, and base_branch fields.
        #[arg(long)]
        plan: Option<PathBuf>,
    },

    /// Run throwaway-branch combined tests with conflict exclusion and bisection.
    Test {
        /// Path to the plan JSON document.
        #[arg(long)]
        plan: PathBuf,

        /// Shell command run against each combined repository tree.
        #[arg(long)]
        test: String,

        /// Maximum test invocations per repository during bisection.
        #[arg(long, default_value_t = 8)]
        max_tests: usize,

        /// Skip the secretspec.toml preflight check (dry-run mode).
        #[arg(long)]
        dry_run: bool,

        /// Workspace directory containing secretspec.toml (defaults to cwd).
        #[arg(long)]
        workspace: Option<PathBuf>,
    },

    /// Fetch origin and fast-forward a clean local default branch after merges land.
    SyncCheckout {
        /// Path to the local repository checkout.
        #[arg(long)]
        checkout: PathBuf,

        /// Default branch name to fast-forward when clean and checked out.
        #[arg(long)]
        default_branch: String,
    },

    /// Inspect or recover a resumable merge-train JSONL run journal.
    Journal {
        #[command(subcommand)]
        action: MergeJournalCommand,
    },
}

#[derive(Debug, Subcommand)]
enum MergeJournalCommand {
    /// Print replayed state from a journal file as JSON.
    Status {
        /// Path to the JSONL journal file.
        #[arg(long)]
        file: PathBuf,
    },

    /// Truncate a partial trailing write at EOF if present.
    Recover {
        /// Path to the JSONL journal file.
        #[arg(long)]
        file: PathBuf,
    },
}

#[derive(Debug, Clone, Parser)]
struct CommonSyncArgs {
    /// Base branch (defaults to repository default branch).
    #[arg(long)]
    base: Option<String>,

    /// Head branch (defaults to current branch).
    #[arg(long)]
    head: Option<String>,

    /// Repository slug (`owner/name`; defaults to `origin`).
    #[arg(long)]
    repo: Option<String>,

    /// Explicit pull request number.
    #[arg(long)]
    pr: Option<u64>,

    /// Explicit commit range `<a>..<b>` (defaults to `<base>..<head>`, preferring `origin/<base>` when ahead of or diverged from local `<base>`).
    #[arg(long)]
    range: Option<String>,

    /// Commit SHA prefix whose subject and body serve as the lead commit.
    #[arg(long)]
    lead: Option<String>,

    /// Whether to drop (default) or keep non-policy commit trailers in the body.
    #[arg(long, value_enum, default_value_t = TrailersArg::Drop)]
    trailers: TrailersArg,

    /// Custom attribution footer line.
    #[arg(long, conflicts_with = "no_footer")]
    footer: Option<String>,

    /// Omit the attribution line while keeping the invisible pr-body marker.
    #[arg(long)]
    no_footer: bool,

    /// Skip paragraph unwrapping.
    #[arg(long)]
    verbatim: bool,

    /// Allow merge commits in the pull request range (unrelated-history subtree imports are allowed automatically when paired with an allowed `Multi-commit:` trailer).
    #[arg(long)]
    allow_merge_commits: bool,

    /// Suppress non-error output.
    #[arg(long)]
    quiet: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum TrailersArg {
    Drop,
    Keep,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum GuardModeArg {
    #[value(alias = "deny")]
    Block,
    Remind,
    Off,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum StatusFormatArg {
    Line,
    Markdown,
    Json,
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
        Command::Render(args) => run_render(&args),
        Command::Sync {
            common,
            draft,
            dropped_text_saved,
            force,
        } => run_sync(
            &common,
            draft,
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
        Command::Stack { action } => match action {
            StackCommand::Build {
                plan,
                journal,
                worktree,
                test,
                max_tests,
                on_lock_file,
            } => run_stack_build(
                &plan,
                &journal,
                worktree.as_deref(),
                test.as_deref(),
                max_tests,
                on_lock_file.as_deref(),
            ),
            StackCommand::Publish {
                repo,
                plan,
                journal,
                backup_dir,
                draft,
                dry_run,
            } => run_stack_publish(
                repo.as_deref(),
                &plan,
                &journal,
                backup_dir.as_deref(),
                draft,
                dry_run,
                &auth_overrides,
            ),
            StackCommand::Status { plan, journal } => run_stack_status(&plan, &journal),
        },
        Command::Merge { action } => match action {
            MergeCommand::Plan { facts, journal } => run_merge_plan(&facts, journal.as_deref()),
            MergeCommand::Decide { plan, results } => run_merge_decide(&plan, &results),
            MergeCommand::Conflicts { results, plan } => {
                run_merge_conflicts(&results, plan.as_deref())
            }
            MergeCommand::Test {
                plan,
                test,
                max_tests,
                dry_run,
                workspace,
            } => run_merge_test(
                &plan,
                &test,
                max_tests,
                dry_run,
                workspace.as_deref(),
                &auth_overrides,
            ),
            MergeCommand::SyncCheckout {
                checkout,
                default_branch,
            } => run_merge_sync_checkout(&checkout, &default_branch),
            MergeCommand::Journal { action } => match action {
                MergeJournalCommand::Status { file } => run_merge_journal_status(&file),
                MergeJournalCommand::Recover { file } => run_merge_journal_recover(&file),
            },
        },
        Command::Guard { mode } => run_guard(mode),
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
        } => run_commit_msg(&msg_file, conventional, strict),
        Command::CheckCommits {
            range,
            conventional,
            strict,
            allow_fixup,
        } => run_check_commits(range.as_deref(), conventional, strict, allow_fixup),
        Command::PrePush {
            remote,
            url: _,
            has_open_pr,
            range,
            branch,
        } => run_pre_push(
            remote.as_deref(),
            has_open_pr,
            range.as_deref(),
            branch.as_deref(),
        ),
    }
}

fn run_render(args: &CommonSyncArgs) -> i32 {
    let ctx = match load_git_context(args) {
        Ok(ctx) => ctx,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let render_opts = build_render_options(args);
    let policy = load_single_commit_policy(&ctx.cwd);

    match render_commits(
        &ctx.commits,
        &ctx.repo,
        &ctx.base_ref,
        &render_opts,
        &policy,
    ) {
        Ok((rendered, warnings)) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            if !args.quiet {
                println!("{}\n\n{}", rendered.title, rendered.body);
            }
            0
        }
        Err(err) => {
            eprintln!("{err}");
            err.exit_code()
        }
    }
}

fn run_check(args: &CommonSyncArgs, auth_overrides: &CliAuthOverrides) -> i32 {
    let ctx = match load_git_context(args) {
        Ok(ctx) => ctx,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let reason = format!("git-marshal check {}", ctx.repo);
    let forge = match build_github_forge(auth_overrides, &ctx.cwd, &reason, args.quiet) {
        Ok(forge) => forge,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };
    let render_opts = build_render_options(args);
    let policy = load_single_commit_policy(&ctx.cwd);

    match check_pull_request(
        &forge,
        &CheckRequest {
            repo: &ctx.repo,
            head_ref: &ctx.head_ref,
            base_ref: &ctx.base_ref,
            explicit_pr: ctx.explicit_pr,
            commits: &ctx.commits,
            render_opts: &render_opts,
            single_commit_policy: &policy,
        },
    ) {
        Ok((
            CheckOutcome::InSync {
                pr_number,
                html_url,
            },
            warnings,
        )) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            if !args.quiet {
                println!("in sync: {pr_number} {html_url}");
            }
            0
        }
        Ok((CheckOutcome::Drifted { report, .. }, warnings)) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            if !args.quiet {
                println!("{report}");
            }
            1
        }
        Ok((CheckOutcome::NoOpenPullRequest { head_ref }, warnings)) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            if !args.quiet {
                println!("no open pull request for branch `{head_ref}`");
            }
            1
        }
        Err(err) => {
            eprintln!("{err}");
            err.exit_code()
        }
    }
}

fn run_sync(
    args: &CommonSyncArgs,
    draft: bool,
    dropped_text_saved: Option<&Path>,
    force: bool,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let ctx = match load_git_context(args) {
        Ok(ctx) => ctx,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let saved_backup_text = match dropped_text_saved {
        Some(path) => match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(err) => {
                eprintln!("failed to read {}: {err}", path.display());
                return 2;
            }
        },
        None => None,
    };
    let saved_backup_path = dropped_text_saved.map(|p| p.display().to_string());

    let reason = format!("git-marshal sync {}", ctx.repo);
    let mut forge = match build_github_forge(auth_overrides, &ctx.cwd, &reason, args.quiet) {
        Ok(forge) => forge,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };
    let render_opts = build_render_options(args);
    let policy = load_single_commit_policy(&ctx.cwd);

    let request = SyncRequest {
        repo: &ctx.repo,
        head_ref: &ctx.head_ref,
        base_ref: &ctx.base_ref,
        explicit_pr: ctx.explicit_pr,
        commits: &ctx.commits,
        render_opts: &render_opts,
        single_commit_policy: &policy,
        draft,
        saved_backup_path: saved_backup_path.as_deref(),
        saved_backup_text: saved_backup_text.as_deref(),
        force,
    };

    match sync_pull_request(&mut forge, &request) {
        Ok((SyncOutcome::Created { html_url, .. }, warnings)) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            if !args.quiet {
                println!("created {html_url}");
            }
            0
        }
        Ok((SyncOutcome::Synced { html_url, .. }, warnings)) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            if !args.quiet {
                println!("synced {html_url}");
            }
            0
        }
        Ok((SyncOutcome::AlreadyInSync { html_url, .. }, warnings)) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            if !args.quiet {
                println!("in sync {html_url}");
            }
            0
        }
        Ok((SyncOutcome::Refused { message, .. }, warnings)) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            eprintln!("{message}");
            3
        }
        Err(err) => {
            eprintln!("{err}");
            err.exit_code()
        }
    }
}

fn run_edit_body(
    repo_arg: Option<&str>,
    pr_raw: u64,
    base_file: &Path,
    new_file: &Path,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let number = match PrNumber::new(pr_raw) {
        Ok(number) => number,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let repo = match repo_arg {
        Some(slug) => match RepoId::parse(slug) {
            Ok(repo) => repo,
            Err(err) => {
                eprintln!("{err}");
                return 2;
            }
        },
        None => match LocalRepo::discover(&cwd).and_then(|local| local.origin_repo_id()) {
            Ok(repo) => repo,
            Err(err) => {
                eprintln!("{err}");
                return 2;
            }
        },
    };

    let reason = format!("git-marshal edit-body {repo}#{pr_raw}");
    let mut forge = match build_github_forge(auth_overrides, &cwd, &reason, false) {
        Ok(forge) => forge,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let live_out = std::env::temp_dir().join(format!("git-marshal-live-{pr_raw}.md"));
    let merged_out = PathBuf::from(format!("{}.merged", new_file.display()));

    match edit_body_optimistic(
        &mut forge,
        &repo,
        number,
        base_file,
        new_file,
        &live_out,
        &merged_out,
    ) {
        Ok(EditBodyOutcome::Saved) => {
            println!(
                "saved: the live body was unchanged since {}",
                base_file.display()
            );
            0
        }
        Ok(EditBodyOutcome::Diverged {
            live_path,
            merged_path,
            had_conflicts,
        }) => {
            if had_conflicts {
                eprintln!(
                    "conflicts in {}; resolve them; nothing saved",
                    merged_path.display()
                );
            } else {
                eprintln!(
                    "merged cleanly into {}; nothing saved",
                    merged_path.display()
                );
            }
            eprintln!(
                "rerun with --base-file {} --new-file {}",
                live_path.display(),
                merged_path.display()
            );
            1
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

fn run_rewrite(
    args: &CommonSyncArgs,
    backup: Option<&Path>,
    diff_out: Option<&Path>,
    replace_unrecognised_body: bool,
    dry_run: bool,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let ctx = match load_git_context(args) {
        Ok(ctx) => ctx,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let Some(pr_number) = ctx.explicit_pr else {
        eprintln!("--pr <N> is required for `git-marshal rewrite`");
        return 2;
    };
    let Some(new_head_oid) = ctx.commits.last().map(|c| c.sha.as_str()) else {
        eprintln!("commit range is empty");
        return 2;
    };

    let reason = format!("git-marshal rewrite {}#{}", ctx.repo, pr_number.get());
    let mut forge = match build_github_forge(auth_overrides, &ctx.cwd, &reason, args.quiet) {
        Ok(forge) => forge,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };
    let mut edge = CliRewriteEdge::new(&ctx.cwd);
    let render_opts = build_render_options(args);
    let policy = load_single_commit_policy(&ctx.cwd);
    let backup_path = backup.map_or_else(
        || {
            std::env::temp_dir().join(format!(
                "git-marshal-rewrite-{}-{}.json",
                ctx.repo.name,
                pr_number.get()
            ))
        },
        Path::to_path_buf,
    );

    match execute_rewrite(
        &mut forge,
        &mut edge,
        &RewriteRequest {
            repo: &ctx.repo,
            pr_number,
            new_head_oid,
            commits: &ctx.commits,
            render_opts: &render_opts,
            single_commit_policy: &policy,
            backup_path: &backup_path,
            diff_out,
            replace_unrecognised_body,
            dry_run,
        },
    ) {
        Ok(RewriteOutcome::DryRun {
            pr_number,
            old_head,
            new_head,
        }) => {
            println!("dry-run: would rewrite {pr_number} ({old_head} -> {new_head})");
            0
        }
        Ok(RewriteOutcome::AlreadySynced { pr_number }) => {
            println!("already synced: {pr_number}");
            0
        }
        Ok(RewriteOutcome::Rewritten {
            pr_number,
            html_url,
            ..
        }) => {
            println!("rewrote {pr_number} {html_url}");
            0
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

fn run_close(
    repo_arg: Option<&str>,
    pr_raw: u64,
    reason: &str,
    superseded_by: Option<&str>,
    in_linked_stack: bool,
    dry_run: bool,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let number = match PrNumber::new(pr_raw) {
        Ok(number) => number,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let repo = match resolve_repo_arg(repo_arg) {
        Ok(repo) => repo,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };

    let auth_reason = format!("git-marshal close {repo}#{pr_raw}");
    let mut forge = match build_github_forge(auth_overrides, &cwd, &auth_reason, false) {
        Ok(forge) => forge,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };
    let mut archive = CliCloseArchiveEdge::new(&cwd);

    match execute_close(
        &mut forge,
        &mut archive,
        &CloseRequest {
            repo: &repo,
            pr_number: number,
            reason,
            superseded_by,
            in_linked_stack,
            dry_run,
        },
    ) {
        Ok(CloseOutcome::DryRun {
            pr_number,
            branch,
            comment_preview,
        }) => {
            println!(
                "dry-run: would archive `{branch}` and close {pr_number}\n\n{comment_preview}"
            );
            0
        }
        Ok(CloseOutcome::Closed {
            pr_number,
            archive_ref,
            html_url,
        }) => {
            println!("closed {pr_number} {html_url} (archived at `{archive_ref}`)");
            0
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

fn run_status(
    repo_arg: Option<&str>,
    pr_arg: Option<u64>,
    format: StatusFormatArg,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let repo = match resolve_repo_arg(repo_arg) {
        Ok(repo) => repo,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let reason = pr_arg.map_or_else(
        || format!("git-marshal status {repo}"),
        |number| format!("git-marshal status {repo}#{number}"),
    );
    let forge = match build_github_forge(auth_overrides, &cwd, &reason, false) {
        Ok(forge) => forge,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let prs = match pr_arg {
        Some(raw) => match PrNumber::new(raw) {
            Ok(num) => match forge.get_pull_request(&repo, num) {
                Ok(pr) => vec![pr],
                Err(err) => {
                    eprintln!("{err}");
                    return 1;
                }
            },
            Err(err) => {
                eprintln!("{err}");
                return 2;
            }
        },
        None => match forge.list_open_pull_requests(&repo) {
            Ok(list) => list,
            Err(err) => {
                eprintln!("{err}");
                return 1;
            }
        },
    };

    let out_format = match format {
        StatusFormatArg::Line => StatusFormat::Line,
        StatusFormatArg::Markdown => StatusFormat::Markdown,
        StatusFormatArg::Json => StatusFormat::Json,
    };
    println!("{}", render_status(&prs, out_format));
    0
}

fn resolve_watch_limits(
    max_polls: Option<usize>,
    timeout: Option<u64>,
) -> (Option<usize>, Option<u64>) {
    let effective_timeout = match timeout {
        None | Some(0) => None,
        Some(secs) => Some(secs),
    };
    (max_polls, effective_timeout)
}

fn rust_backtrace_enabled_from_value(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|val| !val.is_empty() && val != "0")
}

fn rust_backtrace_enabled() -> bool {
    rust_backtrace_enabled_from_value(std::env::var("RUST_BACKTRACE").ok().as_deref())
}

#[allow(clippy::too_many_arguments)]
fn run_watch(
    repo_arg: Option<&str>,
    pr_args: &[String],
    quiet_initial: bool,
    exit_on_event: bool,
    interval: u64,
    max_polls: Option<usize>,
    timeout: Option<u64>,
    verbose: bool,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let default_repo = match repo_arg {
        Some(slug) => match RepoId::parse(slug) {
            Ok(repo) => Some(repo),
            Err(err) => {
                eprintln!("{err}");
                return 2;
            }
        },
        None => resolve_repo_arg(None).ok(),
    };
    let targets = match parse_watch_targets(pr_args, default_repo.as_ref()) {
        Ok(targets) => targets,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    let reason_targets: Vec<String> = targets.iter().map(ToString::to_string).collect();
    let reason = format!("git-marshal watch {}", reason_targets.join(", "));
    let forge = match build_github_forge(auth_overrides, &cwd, &reason, false) {
        Ok(forge) => forge,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let (effective_max_polls, effective_timeout) = resolve_watch_limits(max_polls, timeout);
    let multi_pr = targets.len() > 1;
    let options = WatchOptions {
        quiet_initial,
        exit_on_event,
        max_polls: effective_max_polls,
        interval_secs: interval,
        timeout_secs: effective_timeout,
        verbose: verbose || rust_backtrace_enabled(),
    };

    match poll_pull_requests(&forge, &targets, options, |target, event| {
        println!("{}", format_targeted_event_line(target, event, multi_pr));
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }) {
        Ok(outcome) => outcome.exit_code(),
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

fn run_activity(
    repo_arg: Option<&str>,
    user: &str,
    since_raw: &str,
    as_json: bool,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let repo = match resolve_repo_arg(repo_arg) {
        Ok(repo) => repo,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let since: Timestamp = match since_raw.parse() {
        Ok(ts) => ts,
        Err(err) => {
            eprintln!("invalid --since timestamp `{since_raw}`: {err}");
            return 2;
        }
    };
    let reason = format!("git-marshal activity {repo}");
    let forge = match build_github_forge(auth_overrides, &cwd, &reason, false) {
        Ok(forge) => forge,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let prs = match forge.list_open_pull_requests(&repo) {
        Ok(list) => list,
        Err(err) => {
            eprintln!("{err}");
            return 1;
        }
    };

    let timeline = merge_and_filter_timeline(extract_pull_request_comments(&prs), user, since);
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&timeline).unwrap_or_else(|_| "[]".to_owned())
        );
    } else {
        println!("{}", format_timeline_text(&timeline));
    }
    0
}

fn resolve_repo_arg(repo_arg: Option<&str>) -> Result<RepoId, String> {
    match repo_arg {
        Some(slug) => RepoId::parse(slug).map_err(|err| err.to_string()),
        None => {
            let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
            LocalRepo::discover(&cwd)
                .and_then(|local| local.origin_repo_id())
                .map_err(|err| err.to_string())
        }
    }
}
fn run_stack_build(
    plan_path: &Path,
    journal_path: &Path,
    worktree: Option<&Path>,
    test_command: Option<&str>,
    max_tests: usize,
    on_lock_file: Option<&str>,
) -> i32 {
    let plan = match read_stack_plan(plan_path) {
        Ok(plan) => plan,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };

    let mut journal: JournalFile<StackJournalEvent> = JournalFile::new(journal_path);
    let prior_entries = match journal.read_all() {
        Ok(read) => read.entries,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    let prior_state = replay_stack_journal(&prior_entries);

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut edge = match worktree {
        Some(path) => GitStackWorktreeEdge::new(&cwd, path),
        None => match GitStackWorktreeEdge::new_temp(&cwd) {
            Ok(edge) => edge,
            Err(err) => {
                eprintln!("{err}");
                return 2;
            }
        },
    };

    let config = StackBuildConfig {
        test_command: test_command.map(str::to_owned),
        max_tests,
        on_lock_file: on_lock_file.map(str::to_owned),
    };

    match build_stack(
        &plan,
        &prior_state,
        &mut journal,
        &mut edge,
        &config,
        Timestamp::now(),
    ) {
        Ok(StackBuildOutcome::Built { layers }) => {
            println!("built {} stack layer(s)", layers.len());
            0
        }
        Ok(StackBuildOutcome::Stopped(stop)) => {
            eprintln!(
                "stopped on layer `{}` ({:?}): {}",
                stop.layer_id, stop.reason, stop.detail
            );
            RECOVERABLE_STOP_EXIT_CODE
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

fn run_stack_publish(
    repo_arg: Option<&str>,
    plan_path: &Path,
    journal_path: &Path,
    backup_dir: Option<&Path>,
    draft_new: bool,
    dry_run: bool,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let repo = match resolve_repo_arg(repo_arg) {
        Ok(repo) => repo,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let plan = match read_stack_plan(plan_path) {
        Ok(plan) => plan,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };

    let mut journal: JournalFile<StackJournalEvent> = JournalFile::new(journal_path);
    let prior_entries = match journal.read_all() {
        Ok(read) => read.entries,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    let prior_state = replay_stack_journal(&prior_entries);

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let local = match LocalRepo::discover(&cwd) {
        Ok(local) => local,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    let reason = format!("git-marshal stack publish {repo}");
    let (mut forge, child_env) =
        match build_github_forge_and_child_env(auth_overrides, &cwd, &reason, false) {
            Ok(pair) => pair,
            Err(msg) => {
                eprintln!("{msg}");
                return 1;
            }
        };
    let mut edge = CliStackPublishEdge::with_child_env(&cwd, child_env);
    let backups = backup_dir.map_or_else(
        || std::env::temp_dir().join("git-marshal-stack-backups"),
        Path::to_path_buf,
    );
    let render_opts = RenderOptions::default();
    let policy = load_single_commit_policy(&cwd);

    match publish_stack(
        &mut forge,
        &mut edge,
        &mut journal,
        &StackPublishRequest {
            repo: &repo,
            plan: &plan,
            prior_state: &prior_state,
            backup_dir: &backups,
            render_opts: &render_opts,
            single_commit_policy: &policy,
            draft_new,
            dry_run,
        },
        |base, oid| {
            local
                .read_commit_range(base, oid)
                .map_err(|err| StackPublishError::LinkStack(err.to_string()))?
                .into_iter()
                .last()
                .ok_or_else(|| StackPublishError::LayerNotBuilt(oid.to_owned()))
        },
        Timestamp::now(),
    ) {
        Ok(records) => {
            for record in records {
                println!(
                    "published `{}` -> #{} {}",
                    record.layer_id, record.pr_number, record.html_url
                );
            }
            0
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

fn run_stack_status(plan_path: &Path, journal_path: &Path) -> i32 {
    let plan = match read_stack_plan(plan_path) {
        Ok(plan) => plan,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let journal: JournalFile<StackJournalEvent> = JournalFile::new(journal_path);
    let entries = match journal.read_all() {
        Ok(read) => read.entries,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    let state = replay_stack_journal(&entries);
    println!("{}", render_status_markdown(&plan, &state));
    0
}

fn read_stack_plan(path: &Path) -> Result<StackPlanFile, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("failed to read stack plan {}: {err}", path.display()))?;
    serde_json::from_str(&text)
        .map_err(|err| format!("failed to parse stack plan {}: {err}", path.display()))
}

fn run_guard(explicit_mode: Option<GuardModeArg>) -> i32 {
    let mut payload = String::new();
    if std::io::stdin().read_to_string(&mut payload).is_err() {
        return 0;
    }

    let cwd_from_payload = serde_json::from_str::<serde_json::Value>(&payload)
        .ok()
        .and_then(|val| {
            val.get("cwd")
                .or_else(|| val.get("working_directory"))
                .or_else(|| val.get("tool_input").and_then(|input| input.get("Cwd")))
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let mode = match explicit_mode {
        Some(GuardModeArg::Block) => GuardMode::Block,
        Some(GuardModeArg::Remind) => GuardMode::Remind,
        Some(GuardModeArg::Off) => GuardMode::Off,
        None => {
            let mut texts = read_preference_files(
                "github-hygiene-pull-request-mirrors-commit",
                &cwd_from_payload,
            );
            texts.extend(read_preference_files(
                "github-pull-requests",
                &cwd_from_payload,
            ));
            mode_from_preferences(&texts)
        }
    };

    let default_branch = LocalRepo::discover(&cwd_from_payload)
        .ok()
        .and_then(|repo| repo.default_branch().ok());

    if let Some(output) = evaluate_guard_payload_full(
        &payload,
        mode,
        &cwd_from_payload,
        default_branch.as_deref(),
        &GitStatusChecker,
        &LocalNoiseCommitReader,
        &GitPushModeEdge,
        &GitBranchListReader,
    ) {
        println!("{output}");
    }
    0
}

fn run_pre_push(
    remote: Option<&str>,
    has_open_pr_flag: bool,
    range_arg: Option<&str>,
    branch_arg: Option<&str>,
) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let local = match LocalRepo::discover(&cwd) {
        Ok(repo) => repo,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    let repo_dir = local
        .workdir()
        .map_or_else(|| cwd.clone(), Path::to_path_buf);
    let default_branch = local.default_branch().ok();
    let current_branch = local.current_branch().unwrap_or_else(|_| "HEAD".to_owned());
    let default_range_base = default_branch
        .as_deref()
        .and_then(|base| local.resolve_default_range_base(base, &current_branch).ok())
        .or_else(|| default_branch.clone())
        .unwrap_or_else(|| "HEAD~1".to_owned());

    let has_open_pr = has_open_pr_flag
        || std::env::var("GIT_MARSHAL_HAS_OPEN_PR")
            .ok()
            .is_some_and(|val| matches!(val.trim(), "1" | "true" | "yes" | "on"));

    let updates = if let Some(raw_range) = range_arg {
        let Some((base, head)) = raw_range.split_once("..") else {
            eprintln!("--range takes <a>..<b>, not {raw_range}");
            return 2;
        };
        if base.is_empty() || head.is_empty() {
            eprintln!("--range takes <a>..<b>, not {raw_range}");
            return 2;
        }
        let target_branch = branch_arg.unwrap_or(&current_branch);
        vec![PrePushRefUpdate {
            local_ref: format!("refs/heads/{target_branch}"),
            local_oid: head.to_owned(),
            remote_ref: format!("refs/heads/{target_branch}"),
            remote_oid: base.to_owned(),
        }]
    } else {
        let mut stdin_text = String::new();
        if std::io::stdin().read_to_string(&mut stdin_text).is_err() {
            return 0;
        }
        parse_pre_push_stdin(&stdin_text)
    };

    let push_ctx = GitPushModeEdge.inspect_local_context(&repo_dir, remote);
    let mode_blocked = match evaluate_pre_push_mode(&updates, &push_ctx) {
        PrePushModeDecision::Block(msg) => {
            eprintln!("{msg}");
            true
        }
        PrePushModeDecision::Notice(msg) => {
            eprintln!("{msg}");
            false
        }
        PrePushModeDecision::Allow => false,
    };

    let outcome = evaluate_pre_push(
        &repo_dir,
        &updates,
        default_branch.as_deref(),
        &default_range_base,
        has_open_pr,
        &LocalNoiseCommitReader,
    );

    for message in &outcome.messages {
        eprintln!("{message}");
    }

    if mode_blocked || outcome.should_block {
        1
    } else {
        0
    }
}

fn run_auth_exec(
    scope_arg: AuthScopeArg,
    reason: Option<&str>,
    quiet: bool,
    command: &[OsString],
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let Some((program, args)) = command.split_first() else {
        eprintln!("auth exec requires a command after `--`");
        return 2;
    };

    let scope = match scope_arg {
        AuthScopeArg::Standard => Scope::Standard,
        AuthScopeArg::Merge => Scope::Merge,
    };

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project_dir = LocalRepo::discover(&cwd)
        .ok()
        .and_then(|local| local.workdir().map(Path::to_path_buf))
        .unwrap_or(cwd);

    let effective_reason = reason
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map_or_else(
            || format!("git-marshal auth exec {}", Path::new(program).display()),
            str::to_owned,
        );

    let parsed_reason = match Reason::new(&effective_reason) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };

    let loaded = match load_config_xdg(None, Some(&project_dir), &auth_overrides.cli_sets) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("{err}");
            return 1;
        }
    };
    let runtime =
        match AuthRuntime::from_config(&loaded.value, auth_overrides.merge_profile_from_cli) {
            Ok(rt) => rt,
            Err(err) => {
                eprintln!("{err}");
                return 1;
            }
        };
    let env = collect_auth_env(Some(&project_dir));
    let req = AuthRequest {
        scope,
        reason: parsed_reason,
    };
    let mut fx = ProcessEffects::new(quiet);

    let base_spec = CommandSpec {
        program: program.clone(),
        args: args.to_vec(),
        env: EnvDelta::default(),
        cwd: None,
    };

    let resolved_spec = match scope {
        Scope::Standard => match runtime.resolve_child_credentials(&req, &env, &mut fx) {
            Ok(delta) => CommandSpec {
                env: delta,
                ..base_spec
            },
            Err(err) => {
                eprintln!("{err}");
                return 1;
            }
        },
        Scope::Merge => match runtime.open_command_elevation(&req, &env, &mut fx) {
            Ok(session) => session.wrap(base_spec),
            Err(err) => {
                eprintln!("{err}");
                return 1;
            }
        },
    };

    let mut child = command_from_spec(&resolved_spec);

    match child.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(err) => {
            eprintln!(
                "failed to execute `{}`: {err}",
                Path::new(&resolved_spec.program).display()
            );
            if err.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                1
            }
        }
    }
}

fn discover_project_dir_for_config(explicit_config: Option<&Path>) -> Option<PathBuf> {
    if explicit_config.is_some() {
        return None;
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    Some(
        LocalRepo::discover(&cwd)
            .ok()
            .and_then(|local| local.workdir().map(Path::to_path_buf))
            .unwrap_or(cwd),
    )
}

fn run_config_show(explicit_config: Option<&Path>, auth_overrides: &CliAuthOverrides) -> i32 {
    let project_dir = discover_project_dir_for_config(explicit_config);
    match load_config_xdg(
        explicit_config,
        project_dir.as_deref(),
        &auth_overrides.cli_sets,
    )
    .and_then(|loaded| loaded.value.to_yaml())
    {
        Ok(yaml) => {
            print!("{yaml}");
            0
        }
        Err(err) => {
            eprintln!("{err}");
            2
        }
    }
}

fn run_config_check(explicit_config: Option<&Path>, auth_overrides: &CliAuthOverrides) -> i32 {
    let project_dir = discover_project_dir_for_config(explicit_config);
    match load_config_xdg(
        explicit_config,
        project_dir.as_deref(),
        &auth_overrides.cli_sets,
    ) {
        Ok(_) => 0,
        Err(err) => {
            eprintln!("{err}");
            2
        }
    }
}

fn run_config_print_default() -> i32 {
    print!("{SHIPPED_DEFAULTS_YAML}");
    0
}

fn run_prepare_commit_msg(msg_file: &Path, source: Option<&str>) -> i32 {
    if source == Some("merge") {
        return 0;
    }
    let detected = detect_session_attributions_from_env();
    match prepare_commit_msg_file_with_replace(
        msg_file,
        source,
        &detected.attributions,
        &detected.replace_harnesses,
    ) {
        Ok(_) => 0,
        Err(err) => {
            eprintln!("failed to update {}: {err}", msg_file.display());
            1
        }
    }
}

fn conventional_commits_from_preferences(texts: &[String]) -> bool {
    matches!(
        preference_choice(
            texts,
            "conventional commits",
            &["on", "off", "true", "false", "yes", "no"],
            "off",
        ),
        "on" | "true" | "yes"
    )
}

fn resolve_conventional_commits(override_flag: bool, project_dir: &Path) -> bool {
    if override_flag {
        return true;
    }
    let texts = read_preference_files("git-hygiene-and-workflows", project_dir);
    conventional_commits_from_preferences(&texts)
}

fn run_commit_msg(msg_file: &Path, conventional_override: bool, strict: bool) -> i32 {
    let raw = match std::fs::read_to_string(msg_file) {
        Ok(content) => content,
        Err(err) => {
            eprintln!("failed to read {}: {err}", msg_file.display());
            return 2;
        }
    };

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let project_dir = LocalRepo::discover(&cwd)
        .ok()
        .and_then(|local| local.workdir().map(Path::to_path_buf))
        .unwrap_or(cwd);

    let conventional = resolve_conventional_commits(conventional_override, &project_dir);
    let policy = CommitLintPolicy::skill()
        .with_conventional_commits(conventional)
        .with_reminders(true)
        .with_fixup_severity(ViolationSeverity::Remind);

    let cleaned = strip_git_commit_comments(&raw);
    let violations = lint_commit_message(&cleaned, &policy);

    let mut blocked = false;
    for violation in &violations {
        eprintln!("{}", violation.format_skill_message());
        if strict || violation.severity(&policy) == ViolationSeverity::Block {
            blocked = true;
        }
    }

    if blocked { 1 } else { 0 }
}

fn run_check_commits(
    range_arg: Option<&str>,
    conventional_override: bool,
    strict: bool,
    allow_fixup: bool,
) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let local = match LocalRepo::discover(&cwd) {
        Ok(repo) => repo,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };

    let project_dir = local
        .workdir()
        .map_or_else(|| cwd.clone(), Path::to_path_buf);

    let (base_rev, head_rev) = match range_arg {
        Some(raw) => match raw.split_once("..") {
            Some((a, b)) if !a.is_empty() && !b.is_empty() => (a.to_owned(), b.to_owned()),
            _ => {
                eprintln!("--range takes <a>..<b>, not {raw}");
                return 2;
            }
        },
        None => {
            let base = match local.default_branch() {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("{err}");
                    return 2;
                }
            };
            let head = local.current_branch().unwrap_or_else(|_| "HEAD".to_owned());
            let resolved_base = match local.resolve_default_range_base(&base, &head) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("{err}");
                    return 2;
                }
            };
            (resolved_base, head)
        }
    };

    let commits = match local.read_raw_commit_range(&base_rev, &head_rev) {
        Ok(list) => list,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };

    let conventional = resolve_conventional_commits(conventional_override, &project_dir);
    let fixup_severity = if allow_fixup {
        ViolationSeverity::Remind
    } else {
        ViolationSeverity::Block
    };
    let policy = CommitLintPolicy::skill()
        .with_conventional_commits(conventional)
        .with_reminders(true)
        .with_fixup_severity(fixup_severity);

    let mut blocked = false;
    for (sha, raw_message) in &commits {
        let short_sha = sha.get(..7).unwrap_or(sha);
        let violations = lint_commit_message(raw_message, &policy);
        for violation in &violations {
            eprintln!("{}", violation.format_skill_message_for_commit(short_sha));
            if strict || violation.severity(&policy) == ViolationSeverity::Block {
                blocked = true;
            }
        }
    }

    if blocked { 1 } else { 0 }
}

struct GitContext {
    cwd: PathBuf,
    repo: RepoId,
    head_ref: String,
    base_ref: String,
    explicit_pr: Option<PrNumber>,
    commits: Vec<crate::sync::policy::RangeCommit>,
}

fn load_git_context(args: &CommonSyncArgs) -> Result<GitContext, String> {
    let cwd = std::env::current_dir().map_err(|err| err.to_string())?;
    let local = LocalRepo::discover(&cwd).map_err(|err| err.to_string())?;

    let repo = match &args.repo {
        Some(slug) => RepoId::parse(slug).map_err(|err| err.to_string())?,
        None => local.origin_repo_id().map_err(|err| err.to_string())?,
    };
    let head_ref = match &args.head {
        Some(head) => head.clone(),
        None => local.current_branch().map_err(|err| err.to_string())?,
    };
    let base_ref = match &args.base {
        Some(base) => base.clone(),
        None => local.default_branch().map_err(|err| err.to_string())?,
    };
    let explicit_pr = args
        .pr
        .map(PrNumber::new)
        .transpose()
        .map_err(|err| err.to_string())?;

    let (range_base, range_head) = match &args.range {
        Some(raw) => raw
            .split_once("..")
            .map(|(a, b)| (a.to_owned(), b.to_owned()))
            .ok_or_else(|| format!("--range takes <a>..<b>, not {raw}"))?,
        None => {
            let resolved_base = local
                .resolve_default_range_base(&base_ref, &head_ref)
                .map_err(|err| err.to_string())?;
            (resolved_base, head_ref.clone())
        }
    };

    let commits = local
        .read_commit_range(&range_base, &range_head)
        .map_err(|err| err.to_string())?;

    Ok(GitContext {
        cwd,
        repo,
        head_ref,
        base_ref,
        explicit_pr,
        commits,
    })
}

fn build_render_options(args: &CommonSyncArgs) -> RenderOptions {
    let attribution = if args.no_footer {
        AttributionPolicy::None
    } else if let Some(custom) = &args.footer {
        AttributionPolicy::Custom(custom.clone())
    } else {
        AttributionPolicy::InheritFromCommits
    };
    let trailers = match args.trailers {
        TrailersArg::Drop => TrailerPolicy::Drop,
        TrailersArg::Keep => TrailerPolicy::Keep,
    };

    RenderOptions {
        lead_prefix: args.lead.clone(),
        trailers,
        attribution,
        verbatim: args.verbatim,
        allow_merge_commits: args.allow_merge_commits,
    }
}

fn load_single_commit_policy(project_dir: &Path) -> crate::sync::policy::SingleCommitPolicy {
    let texts = read_preference_files("github-hygiene-single-commit-pull-requests", project_dir);
    single_commit_policy_from_preferences(&texts)
}

fn read_preference_files(skill: &str, project_dir: &Path) -> Vec<String> {
    let filename = format!("{skill}.preferences.md");
    let user_claude_path = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .map(|config_dir| PathBuf::from(config_dir).join("skills").join(&filename))
        .or_else(|| {
            std::env::var("HOME").ok().map(|home| {
                PathBuf::from(home)
                    .join(".claude")
                    .join("skills")
                    .join(&filename)
            })
        });

    let user_agents_path = std::env::var("HOME").ok().map(|home| {
        PathBuf::from(home)
            .join(".agents")
            .join("skills")
            .join(&filename)
    });

    let project_path = std::env::var("CLAUDE_PROJECT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| project_dir.to_path_buf())
        .join(".agents")
        .join("skills")
        .join(&filename);

    user_claude_path
        .into_iter()
        .chain(user_agents_path)
        .chain(std::iter::once(project_path))
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .collect()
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

fn build_github_forge(
    auth_overrides: &CliAuthOverrides,
    project_dir: &Path,
    reason: &str,
    quiet: bool,
) -> Result<GitHubForge, String> {
    let repo_root = LocalRepo::discover(project_dir)
        .ok()
        .and_then(|local| local.workdir().map(Path::to_path_buf))
        .unwrap_or_else(|| project_dir.to_path_buf());
    let loaded = load_config_xdg(None, Some(&repo_root), &auth_overrides.cli_sets)
        .map_err(|err| err.to_string())?;
    let runtime = AuthRuntime::from_config(&loaded.value, auth_overrides.merge_profile_from_cli)
        .map_err(|err| err.to_string())?;
    let env = collect_auth_env(Some(&repo_root));
    let req = AuthRequest {
        scope: Scope::Standard,
        reason: Reason::new(reason).map_err(|err| err.to_string())?,
    };
    let mut fx = ProcessEffects::new(quiet);
    let transport = runtime
        .open_http_transport(&req, &env, &mut fx)
        .map_err(|err| err.to_string())?;
    GitHubForge::from_transport(&transport).map_err(|err| err.to_string())
}

fn build_github_forge_and_child_env(
    auth_overrides: &CliAuthOverrides,
    project_dir: &Path,
    reason: &str,
    quiet: bool,
) -> Result<(GitHubForge, EnvDelta), String> {
    let repo_root = LocalRepo::discover(project_dir)
        .ok()
        .and_then(|local| local.workdir().map(Path::to_path_buf))
        .unwrap_or_else(|| project_dir.to_path_buf());
    let loaded = load_config_xdg(None, Some(&repo_root), &auth_overrides.cli_sets)
        .map_err(|err| err.to_string())?;
    let runtime = AuthRuntime::from_config(&loaded.value, auth_overrides.merge_profile_from_cli)
        .map_err(|err| err.to_string())?;
    let env = collect_auth_env(Some(&repo_root));
    let req = AuthRequest {
        scope: Scope::Standard,
        reason: Reason::new(reason).map_err(|err| err.to_string())?,
    };
    // Share one ProcessEffects across both capabilities so equal SecretSpecGet plans
    // invoke `secretspec get` only once per run.
    let mut fx = ProcessEffects::new(quiet);
    let transport = runtime
        .open_http_transport(&req, &env, &mut fx)
        .map_err(|err| err.to_string())?;
    let child_env = runtime
        .resolve_child_credentials(&req, &env, &mut fx)
        .map_err(|err| err.to_string())?;
    let forge = GitHubForge::from_transport(&transport).map_err(|err| err.to_string())?;
    Ok((forge, child_env))
}

fn run_merge_plan(facts_path: &Path, journal_path: Option<&Path>) -> i32 {
    let facts: FactsDocument = match read_json(facts_path, "facts") {
        Ok(doc) => doc,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };

    let prior_state = match journal_path {
        Some(path) => {
            let journal = TrainJournal::new(path);
            match journal.load() {
                Ok((state, _)) => Some(state),
                Err(err) => {
                    eprintln!("failed to load journal {}: {err}", path.display());
                    return 2;
                }
            }
        }
        None => None,
    };

    match build_plan(&facts, prior_state.as_ref()) {
        Ok(plan) => print_json(&plan),
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

fn run_merge_decide(plan_path: &Path, results_path: &Path) -> i32 {
    let plan: MergePlan = match read_json(plan_path, "plan") {
        Ok(doc) => doc,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let results: TestResults = match read_json(results_path, "results") {
        Ok(doc) => doc,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };

    let decided = decide_merges(&plan, &results);
    print_json(&decided)
}

fn run_merge_conflicts(results_path: &Path, plan_path: Option<&Path>) -> i32 {
    let results: TestResults = match read_json(results_path, "results") {
        Ok(doc) => doc,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let plan: Option<MergePlan> = match plan_path {
        Some(path) => match read_json(path, "plan") {
            Ok(doc) => Some(doc),
            Err(msg) => {
                eprintln!("{msg}");
                return 2;
            }
        },
        None => None,
    };

    match build_conflict_work_file(&results, plan.as_ref()) {
        Ok(output) => {
            print!("{output}");
            0
        }
        Err(err) => {
            eprintln!("{err}");
            2
        }
    }
}

fn run_merge_test(
    plan_path: &Path,
    test_command: &str,
    max_tests: usize,
    dry_run: bool,
    workspace_dir: Option<&Path>,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let check_dir = workspace_dir.unwrap_or(&cwd);
    if let Err(err) = check_merge_auth_preflight(
        check_dir,
        dry_run,
        &auth_overrides.cli_sets,
        auth_overrides.merge_profile_from_cli,
    ) {
        eprintln!("{err}");
        return 2;
    }

    let plan: MergePlan = match read_json(plan_path, "plan") {
        Ok(doc) => doc,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };

    let config = TestRunnerConfig {
        test_command: test_command.to_owned(),
        max_tests,
        caller_path: std::env::var("PATH").ok(),
    };
    let temp_root = std::env::temp_dir();

    match run_plan_combined_tests(&plan, &config, |repo| {
        let checkout = repo
            .checkout
            .as_deref()
            .ok_or_else(|| TestRunnerError::MissingCheckout(repo.repository.clone()))?;
        GitWorktreeWorkspace::new(checkout, &temp_root, &repo.repository)
    }) {
        Ok(results) => print_json(&results),
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

fn run_merge_sync_checkout(checkout: &Path, default_branch: &str) -> i32 {
    match post_merge_sync_checkout(checkout, default_branch) {
        Ok(outcome) => {
            println!("{outcome:?}");
            0
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

fn run_merge_journal_status(path: &Path) -> i32 {
    let journal = TrainJournal::new(path);
    match journal.load() {
        Ok((state, tail)) => {
            if let Some(truncated) = tail {
                eprintln!(
                    "warning: truncated trailing line {} at byte offset {} (run `git-marshal merge journal recover` to truncate)",
                    truncated.line, truncated.valid_bytes
                );
            }
            print_json(&state)
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

fn run_merge_journal_recover(path: &Path) -> i32 {
    let mut journal = TrainJournal::new(path);
    match journal.load() {
        Ok((_, Some(tail))) => {
            let Ok(valid_bytes) = u64::try_from(tail.valid_bytes) else {
                eprintln!("invalid byte offset {}", tail.valid_bytes);
                return 1;
            };
            match journal.recover_truncated_tail(valid_bytes) {
                Ok(()) => {
                    println!(
                        "recovered {}: truncated partial line {} at byte {}",
                        path.display(),
                        tail.line,
                        valid_bytes
                    );
                    0
                }
                Err(err) => {
                    eprintln!("{err}");
                    1
                }
            }
        }
        Ok((_, None)) => {
            println!("{}: clean (no truncated tail)", path.display());
            0
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path, label: &str) -> Result<T, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("failed to read {label} {}: {err}", path.display()))?;
    serde_json::from_str(&text)
        .map_err(|err| format!("failed to parse {label} {} as JSON: {err}", path.display()))
}

fn print_json<T: serde::Serialize>(value: &T) -> i32 {
    match serde_json::to_string_pretty(value) {
        Ok(text) => {
            println!("{text}");
            0
        }
        Err(err) => {
            eprintln!("failed to serialize JSON output: {err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

        assert!(matches!(
            with_comment.command,
            Some(Command::Watch {
                repo: None,
                ref prs,
                comment: Some(ref comment),
                quiet_initial: true,
                exit_on_event: true,
                interval: 30,
                max_polls: None,
                timeout: None,
                verbose: false,
            }) if prs == &vec!["owner/repo#1".to_owned()] && comment == "Actual PR title"
        ));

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
