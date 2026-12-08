//! Command-line interface for `git-merge-train`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};
use git_marshal_core::forge::auth::{
    AuthFlags, SHIPPED_DEFAULTS_TOML, collect_config_inputs, format_effective_config,
    resolve_effective_config,
};

use crate::executor::{check_merge_auth_preflight, post_merge_sync_checkout};
use crate::journal::TrainJournal;
use crate::plan::conflicts::build_conflict_work_file;
use crate::plan::model::{FactsDocument, MergePlan, TestResults};
use crate::plan::{build_plan, decide_merges};
use crate::test_runner::{
    GitWorktreeWorkspace, TestRunnerConfig, TestRunnerError, run_plan_combined_tests,
};

#[derive(Debug, Clone, Default, Args)]
struct SecretSpecArgs {
    /// Path to a SecretSpec TOML file for GitHub token resolution (pass "" to unset).
    #[arg(long, global = true)]
    secretspec_file: Option<OsString>,

    /// SecretSpec profile to read when resolving GitHub tokens.
    #[arg(long, global = true)]
    secretspec_profile: Option<String>,

    /// SecretSpec secret key name to read (defaults to GITHUB_TOKEN).
    #[arg(long, global = true)]
    secretspec_secret: Option<String>,
}

impl SecretSpecArgs {
    fn to_auth_flags(&self) -> AuthFlags {
        AuthFlags {
            secretspec_file: self.secretspec_file.as_ref().map(PathBuf::from),
            secretspec_profile: self.secretspec_profile.clone(),
            secretspec_secret: self.secretspec_secret.clone(),
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "git-merge-train",
    version,
    about = "Multi-repository merge train planner, combined tester, and resumable landing runner"
)]
pub struct Cli {
    #[command(flatten)]
    auth: SecretSpecArgs,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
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

    /// Inspect or recover a resumable JSONL run journal.
    Journal {
        #[command(subcommand)]
        action: JournalCommand,
    },

    /// Inspect effective or shipped default configuration without reading credentials.
    Config {
        #[command(subcommand)]
        action: ConfigCommand,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Print effective configuration with per-key provenance, or shipped defaults with `--defaults`.
    Show {
        /// Print the shipped defaults.toml file verbatim with doc comments.
        #[arg(long)]
        defaults: bool,
    },
}

#[derive(Debug, Subcommand)]
enum JournalCommand {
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

/// Runs the CLI and returns a POSIX exit code.
#[must_use]
pub fn run() -> i32 {
    let cli = Cli::parse();
    let auth_flags = cli.auth.to_auth_flags();
    let Some(command) = cli.command else {
        return 0;
    };

    match command {
        Command::Plan { facts, journal } => run_plan(&facts, journal.as_deref()),
        Command::Decide { plan, results } => run_decide(&plan, &results),
        Command::Conflicts { results, plan } => run_conflicts(&results, plan.as_deref()),
        Command::Test {
            plan,
            test,
            max_tests,
            dry_run,
            workspace,
        } => run_test(
            &plan,
            &test,
            max_tests,
            dry_run,
            workspace.as_deref(),
            &auth_flags,
        ),
        Command::SyncCheckout {
            checkout,
            default_branch,
        } => run_sync_checkout(&checkout, &default_branch),
        Command::Journal { action } => match action {
            JournalCommand::Status { file } => run_journal_status(&file),
            JournalCommand::Recover { file } => run_journal_recover(&file),
        },
        Command::Config { action } => match action {
            ConfigCommand::Show { defaults } => run_config_show(defaults, &auth_flags),
        },
    }
}

fn run_plan(facts_path: &Path, journal_path: Option<&Path>) -> i32 {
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

fn run_decide(plan_path: &Path, results_path: &Path) -> i32 {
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

fn run_conflicts(results_path: &Path, plan_path: Option<&Path>) -> i32 {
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

fn run_test(
    plan_path: &Path,
    test_command: &str,
    max_tests: usize,
    dry_run: bool,
    workspace_dir: Option<&Path>,
    auth_flags: &AuthFlags,
) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let check_dir = workspace_dir.unwrap_or(&cwd);
    if let Err(err) = check_merge_auth_preflight(check_dir, dry_run, auth_flags) {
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
        Ok(GitWorktreeWorkspace::new(
            checkout,
            &temp_root,
            &repo.repository,
        ))
    }) {
        Ok(results) => print_json(&results),
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

fn run_sync_checkout(checkout: &Path, default_branch: &str) -> i32 {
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

fn run_journal_status(path: &Path) -> i32 {
    let journal = TrainJournal::new(path);
    match journal.load() {
        Ok((state, tail)) => {
            if let Some(truncated) = tail {
                eprintln!(
                    "warning: truncated trailing line {} at byte offset {} (run `journal recover` to truncate)",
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

fn run_journal_recover(path: &Path) -> i32 {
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

fn run_config_show(defaults: bool, auth_flags: &AuthFlags) -> i32 {
    if defaults {
        print!("{SHIPPED_DEFAULTS_TOML}");
        return 0;
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let inputs = collect_config_inputs(&cwd);
    match resolve_effective_config(&inputs, auth_flags) {
        Ok(effective) => {
            print!(
                "{}",
                format_effective_config(&effective, inputs.home_dir.as_deref())
            );
            0
        }
        Err(err) => {
            eprintln!("{err}");
            2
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
    fn config_show_cli_parses_effective_and_defaults_modes() -> Result<(), clap::Error> {
        let effective = Cli::try_parse_from(["git-merge-train", "config", "show"])?;
        assert!(matches!(
            effective.command,
            Some(Command::Config {
                action: ConfigCommand::Show { defaults: false }
            })
        ));

        let defaults = Cli::try_parse_from(["git-merge-train", "config", "show", "--defaults"])?;
        assert!(matches!(
            defaults.command,
            Some(Command::Config {
                action: ConfigCommand::Show { defaults: true }
            })
        ));
        Ok(())
    }

    #[test]
    fn secretspec_file_accepts_empty_string_to_unset() -> Result<(), clap::Error> {
        let separate =
            Cli::try_parse_from(["git-merge-train", "config", "show", "--secretspec-file", ""])?;
        assert_eq!(
            separate.auth.to_auth_flags().secretspec_file,
            Some(PathBuf::new())
        );

        let attached =
            Cli::try_parse_from(["git-merge-train", "--secretspec-file=", "config", "show"])?;
        assert_eq!(
            attached.auth.to_auth_flags().secretspec_file,
            Some(PathBuf::new())
        );
        Ok(())
    }
}
