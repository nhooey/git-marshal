//! CLI handlers for `status`, `watch`, and `activity` subcommands.

use std::path::PathBuf;

use clap::ValueEnum;
use git_marshal_core::forge::{Forge, RepoId};
use git_marshal_core::stack::PrNumber;
use jiff::Timestamp;

use crate::activity::{
    extract_pull_request_comments, format_timeline_text, merge_and_filter_timeline,
};
use crate::cli::common::{CliAuthOverrides, build_github_forge, resolve_repo_arg};
use crate::status::{StatusFormat, render_status};
use crate::watch::{
    WatchOptions, format_targeted_event_line, parse_watch_targets, poll_pull_requests,
};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum StatusFormatArg {
    Line,
    Markdown,
    Json,
}

pub(crate) fn run_status(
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

pub(crate) fn resolve_watch_limits(
    max_polls: Option<usize>,
    timeout: Option<u64>,
) -> (Option<usize>, Option<u64>) {
    let effective_timeout = match timeout {
        None | Some(0) => None,
        Some(secs) => Some(secs),
    };
    (max_polls, effective_timeout)
}

pub(crate) fn rust_backtrace_enabled_from_value(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|val| !val.is_empty() && val != "0")
}

fn rust_backtrace_enabled() -> bool {
    rust_backtrace_enabled_from_value(std::env::var("RUST_BACKTRACE").ok().as_deref())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_watch(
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

pub(crate) fn run_activity(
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
