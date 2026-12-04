//! Command-line interface for `git-marshal`.

use std::io::Read;
use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand, ValueEnum};
use git_marshal_core::forge::RepoId;
use git_marshal_core::forge::github::GitHubForge;
use git_marshal_core::stack::PrNumber;

use crate::body::edit::{EditBodyOutcome, edit_body_optimistic};
use crate::body::guard::{GuardMode, evaluate_hook_payload, mode_from_preferences};
use crate::close::{CliCloseArchiveEdge, CloseOutcome, CloseRequest, execute_close};
use crate::git::LocalRepo;
use crate::rewrite::{CliRewriteEdge, RewriteOutcome, RewriteRequest, execute_rewrite};
use crate::sync::footer::DEFAULT_ATTRIBUTION;
use crate::sync::policy::{TrailerPolicy, single_commit_policy_from_preferences};
use crate::sync::{
    CheckOutcome, CheckRequest, RenderOptions, SyncOutcome, SyncRequest, check_pull_request,
    render_commits, sync_pull_request,
};

#[derive(Debug, Parser)]
#[command(
    name = "git-marshal",
    version,
    about = "Pull request sync, rewrite, close, single-commit restacking, and status tooling"
)]
pub struct Cli {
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

    /// Validate a PreToolUse hook JSON payload on stdin to block hand-written PR mutations.
    Guard {
        /// Explicit override for guard mode instead of reading preferences files.
        #[arg(long)]
        mode: Option<GuardModeArg>,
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

    /// Explicit commit range `<a>..<b>` (defaults to `<base>..<head>`).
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
    Deny,
    Remind,
    Off,
}

/// Runs the CLI and returns a POSIX process exit code.
#[must_use]
pub fn run() -> i32 {
    let cli = Cli::parse();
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
        } => run_sync(&common, draft, dropped_text_saved.as_deref(), force),
        Command::Check(args) => run_check(&args),
        Command::EditBody {
            repo,
            pr,
            base_file,
            new_file,
        } => run_edit_body(repo.as_deref(), pr, &base_file, &new_file),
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
        ),
        Command::Guard { mode } => run_guard(mode),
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

fn run_check(args: &CommonSyncArgs) -> i32 {
    let ctx = match load_git_context(args) {
        Ok(ctx) => ctx,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let forge = match build_github_forge() {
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

    let mut forge = match build_github_forge() {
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

fn run_edit_body(repo_arg: Option<&str>, pr_raw: u64, base_file: &Path, new_file: &Path) -> i32 {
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

    let mut forge = match build_github_forge() {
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

    let mut forge = match build_github_forge() {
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

    let mut forge = match build_github_forge() {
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

fn run_guard(explicit_mode: Option<GuardModeArg>) -> i32 {
    let mut payload = String::new();
    if std::io::stdin().read_to_string(&mut payload).is_err() {
        return 0;
    }

    let cwd_from_payload = serde_json::from_str::<serde_json::Value>(&payload)
        .ok()
        .and_then(|val| {
            val.get("cwd")
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let mode = match explicit_mode {
        Some(GuardModeArg::Deny) => GuardMode::Deny,
        Some(GuardModeArg::Remind) => GuardMode::Remind,
        Some(GuardModeArg::Off) => GuardMode::Off,
        None => {
            let texts = read_preference_files(
                "github-hygiene-pull-request-mirrors-commit",
                &cwd_from_payload,
            );
            mode_from_preferences(&texts)
        }
    };

    let default_branch = LocalRepo::discover(&cwd_from_payload)
        .ok()
        .and_then(|repo| repo.default_branch().ok());

    if let Some(output) = evaluate_hook_payload(&payload, mode, default_branch.as_deref()) {
        println!("{output}");
    }
    0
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
        None => (base_ref.clone(), head_ref.clone()),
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
        None
    } else {
        Some(
            args.footer
                .clone()
                .unwrap_or_else(|| DEFAULT_ATTRIBUTION.to_owned()),
        )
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
    }
}

fn load_single_commit_policy(project_dir: &Path) -> crate::sync::policy::SingleCommitPolicy {
    let texts = read_preference_files("github-hygiene-single-commit-pull-requests", project_dir);
    single_commit_policy_from_preferences(&texts)
}

fn read_preference_files(skill: &str, project_dir: &Path) -> Vec<String> {
    let filename = format!("{skill}.preferences.md");
    let user_path = std::env::var("CLAUDE_CONFIG_DIR")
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

    let project_path = std::env::var("CLAUDE_PROJECT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| project_dir.to_path_buf())
        .join(".agents")
        .join("skills")
        .join(&filename);

    user_path
        .into_iter()
        .chain(std::iter::once(project_path))
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .collect()
}

fn build_github_forge() -> Result<GitHubForge, String> {
    let token = std::env::var("GH_TOKEN")
        .or_else(|_| std::env::var("GITHUB_TOKEN"))
        .map_err(|_| {
            "missing GitHub token: set GH_TOKEN or GITHUB_TOKEN in the environment".to_owned()
        })?;
    GitHubForge::from_token(token).map_err(|err| err.to_string())
}
