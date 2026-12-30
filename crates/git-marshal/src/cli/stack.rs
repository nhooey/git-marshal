//! CLI handlers for `stack` subcommands (`build`, `publish`, `status`).

use std::path::{Path, PathBuf};

use clap::Subcommand;
use git_marshal_core::forge::auth::load_config_xdg;
use git_marshal_core::journal::JournalFile;
use jiff::Timestamp;

use crate::cli::common::{
    CliAuthOverrides, build_github_forge_and_child_env, load_privacy_config,
    load_single_commit_policy, resolve_repo_arg,
};
use crate::git::LocalRepo;
use crate::privacy::{
    parse_visibility_setting, resolve_forge_public_privacy, resolve_offline_public_privacy,
};
use crate::stack::build::{GitStackWorktreeEdge, StackBuildConfig, StackBuildOutcome, build_stack};
use crate::stack::model::{
    RECOVERABLE_STOP_EXIT_CODE, StackJournalEvent, StackJournalState, StackPlanFile,
    render_status_markdown, replay_stack_journal,
};
use crate::stack::publish::{
    CliStackPublishEdge, StackPublishError, StackPublishRequest, publish_stack,
};
use crate::sync::RenderOptions;

#[derive(Debug, Subcommand)]
pub(crate) enum StackCommand {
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

pub(crate) fn run_stack(action: StackCommand, auth_overrides: &CliAuthOverrides) -> i32 {
    match action {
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
            auth_overrides,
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
            auth_overrides,
        ),
        StackCommand::Status { plan, journal } => run_stack_status(&plan, &journal),
    }
}

struct LoadedStackRun {
    plan: StackPlanFile,
    journal: JournalFile<StackJournalEvent>,
    prior_state: StackJournalState,
}

fn load_stack_run(plan_path: &Path, journal_path: &Path) -> Result<LoadedStackRun, String> {
    let plan = read_stack_plan(plan_path)?;
    let journal: JournalFile<StackJournalEvent> = JournalFile::new(journal_path);
    let prior_entries = journal.read_all().map_err(|err| err.to_string())?.entries;
    let prior_state = replay_stack_journal(&prior_entries);
    Ok(LoadedStackRun {
        plan,
        journal,
        prior_state,
    })
}

fn run_stack_build(
    plan_path: &Path,
    journal_path: &Path,
    worktree: Option<&Path>,
    test_command: Option<&str>,
    max_tests: usize,
    on_lock_file: Option<&str>,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let mut loaded = match load_stack_run(plan_path, journal_path) {
        Ok(loaded) => loaded,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let local = LocalRepo::discover(&cwd).ok();
    let repo_root = local
        .as_ref()
        .and_then(|repo| repo.workdir().map(Path::to_path_buf))
        .unwrap_or_else(|| cwd.clone());
    let loaded_cfg = match load_config_xdg(None, Some(&repo_root), &auth_overrides.cli_sets) {
        Ok(cfg) => cfg.value,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    let effective_on_lock_file = on_lock_file
        .map(str::to_owned)
        .or(loaded_cfg.stack.on_lock_file);
    let repo_id = local.as_ref().and_then(|repo| repo.origin_repo_id().ok());
    let local_git_visibility = local
        .as_ref()
        .and_then(LocalRepo::local_visibility_override)
        .and_then(|raw_vis| parse_visibility_setting(&raw_vis));
    let public_privacy =
        resolve_offline_public_privacy(&loaded_cfg.privacy, repo_id.as_ref(), local_git_visibility);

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
        on_lock_file: effective_on_lock_file,
        public_privacy,
    };

    match build_stack(
        &loaded.plan,
        &loaded.prior_state,
        &mut loaded.journal,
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
    let mut loaded = match load_stack_run(plan_path, journal_path) {
        Ok(loaded) => loaded,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };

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
    let privacy_config = match load_privacy_config(&cwd, auth_overrides) {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let local_git_visibility = local
        .local_visibility_override()
        .and_then(|raw_vis| parse_visibility_setting(&raw_vis));
    let mut edge = CliStackPublishEdge::with_child_env(&cwd, child_env);
    let backups = backup_dir.map_or_else(
        || std::env::temp_dir().join("git-marshal-stack-backups"),
        Path::to_path_buf,
    );
    let render_opts = RenderOptions {
        public_privacy: resolve_forge_public_privacy(
            &forge,
            &repo,
            &privacy_config,
            local_git_visibility,
        ),
        ..RenderOptions::default()
    };
    let policy = load_single_commit_policy(&cwd);

    match publish_stack(
        &mut forge,
        &mut edge,
        &mut loaded.journal,
        &StackPublishRequest {
            repo: &repo,
            plan: &loaded.plan,
            prior_state: &loaded.prior_state,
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
    let loaded = match load_stack_run(plan_path, journal_path) {
        Ok(loaded) => loaded,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    println!(
        "{}",
        render_status_markdown(&loaded.plan, &loaded.prior_state)
    );
    0
}

fn read_stack_plan(path: &Path) -> Result<StackPlanFile, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| format!("failed to read stack plan {}: {err}", path.display()))?;
    serde_json::from_str(&text)
        .map_err(|err| format!("failed to parse stack plan {}: {err}", path.display()))
}
