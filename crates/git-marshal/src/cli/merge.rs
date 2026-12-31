//! CLI handlers for `merge` subcommands.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use git_marshal_core::forge::auth::{PrivacyConfig, load_config_xdg};

use crate::cli::common::{CliAuthOverrides, load_privacy_config, print_json, read_json};
use crate::merge::executor::{check_merge_auth_preflight, post_merge_sync_checkout};
use crate::merge::journal::TrainJournal;
use crate::merge::plan::conflicts::build_conflict_work_file;
use crate::merge::plan::model::{FactsDocument, MergePlan, RepoFacts, TestResults};
use crate::merge::plan::{build_plan_with_privacy, decide_merges};
use crate::merge::progress_sidecar::{ProgressSidecar, default_agent_runs_dir};
use crate::merge::test_runner::{
    GitWorktreeWorkspace, TestRunnerConfig, TestRunnerError, run_plan_combined_tests_with_progress,
};
use crate::privacy::{
    read_local_home_prefix_from_env, read_private_repos_from_env, resolve_merge_repo_public_privacy,
};

#[derive(Debug, Subcommand)]
pub(crate) enum MergeCommand {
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
pub(crate) enum MergeJournalCommand {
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

pub(crate) fn run_merge(action: MergeCommand, auth_overrides: &CliAuthOverrides) -> i32 {
    match action {
        MergeCommand::Plan { facts, journal } => {
            run_merge_plan(&facts, journal.as_deref(), auth_overrides)
        }
        MergeCommand::Decide { plan, results } => run_merge_decide(&plan, &results),
        MergeCommand::Conflicts { results, plan } => run_merge_conflicts(&results, plan.as_deref()),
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
            auth_overrides,
        ),
        MergeCommand::SyncCheckout {
            checkout,
            default_branch,
        } => run_merge_sync_checkout(&checkout, &default_branch),
        MergeCommand::Journal { action } => match action {
            MergeJournalCommand::Status { file } => run_merge_journal_status(&file),
            MergeJournalCommand::Recover { file } => run_merge_journal_recover(&file),
        },
    }
}

fn run_merge_plan(
    facts_path: &Path,
    journal_path: Option<&Path>,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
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

    // Load the shared baseline with `project_root = None` so `<cwd>/.git-marshal.yaml`
    // (for example a private control repo) never leaks into other repositories in
    // `facts.json`. Load per-repository `.git-marshal.yaml` strictly from each
    // repository's own `checkout` directory when present.
    let baseline_privacy = match load_config_xdg(None, None, &auth_overrides.cli_sets) {
        Ok(loaded) => loaded.value.privacy,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    let mut per_repo_privacy: BTreeMap<String, PrivacyConfig> = BTreeMap::new();
    for repo in &facts.repositories {
        if let Some(checkout_str) = repo.checkout.as_deref() {
            let checkout_path = Path::new(checkout_str);
            if checkout_path.is_dir() {
                let cfg = match load_privacy_config(checkout_path, auth_overrides) {
                    Ok(cfg) => cfg,
                    Err(msg) => {
                        eprintln!("{msg}");
                        return 2;
                    }
                };
                per_repo_privacy.insert(repo.repository.clone(), cfg);
            }
        }
    }

    let extra_private_repos = read_private_repos_from_env();
    let local_home_prefix = read_local_home_prefix_from_env();

    match build_plan_with_privacy(&facts, prior_state.as_ref(), |repo_slug, repo_facts| {
        let vis = repo_facts.and_then(RepoFacts::resolved_visibility);
        let checkout = repo_facts
            .and_then(|r| r.checkout.as_deref())
            .map(Path::new);
        let repo_privacy = per_repo_privacy.get(repo_slug).unwrap_or(&baseline_privacy);
        resolve_merge_repo_public_privacy(
            repo_privacy,
            repo_slug,
            vis,
            checkout,
            &extra_private_repos,
            local_home_prefix.as_deref(),
        )
    }) {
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
    let run_id = format!("merge-test-{}", std::process::id());
    let mut sidecar = default_agent_runs_dir()
        .ok()
        .map(|dir| ProgressSidecar::new(dir, run_id));

    let results = run_plan_combined_tests_with_progress(
        &plan,
        &config,
        |repo| {
            let checkout = repo
                .checkout
                .as_deref()
                .ok_or_else(|| TestRunnerError::MissingCheckout(repo.repository.clone()))?;
            GitWorktreeWorkspace::new(checkout, &temp_root, &repo.repository)
        },
        |progress| {
            if let Some(sc) = sidecar.as_mut() {
                // Best-effort: an unwritable state directory must never abort `merge test`.
                let _ = sc.update(
                    progress.repo,
                    progress.step,
                    progress.completed,
                    progress.total,
                    None,
                );
            }
        },
    );
    drop(sidecar);

    match results {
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
