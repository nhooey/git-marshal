//! Command-line interface for `git-merge-train`.

use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};

use crate::journal::TrainJournal;
use crate::plan::conflicts::build_conflict_work_file;
use crate::plan::model::{FactsDocument, MergePlan, TestResults};
use crate::plan::{build_plan, decide_merges};

#[derive(Debug, Parser)]
#[command(
    name = "git-merge-train",
    version,
    about = "Multi-repository merge train planner, combined tester, and resumable landing runner"
)]
pub struct Cli {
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

    /// Inspect or recover a resumable JSONL run journal.
    Journal {
        #[command(subcommand)]
        action: JournalCommand,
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
    let Some(command) = cli.command else {
        return 0;
    };

    match command {
        Command::Plan { facts, journal } => run_plan(&facts, journal.as_deref()),
        Command::Decide { plan, results } => run_decide(&plan, &results),
        Command::Conflicts { results, plan } => run_conflicts(&results, plan.as_deref()),
        Command::Journal { action } => match action {
            JournalCommand::Status { file } => run_journal_status(&file),
            JournalCommand::Recover { file } => run_journal_recover(&file),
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
