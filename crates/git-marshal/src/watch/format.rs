//! Deterministic line formatting for [`WatchEvent`]s and single-line
//! condensation of transient poll warnings.

use std::time::Duration;

use git_marshal_core::forge::ForgeError;

use super::events::WatchEvent;
use super::state::WatchTarget;

fn format_thread_location(path: Option<&str>, line: Option<u32>) -> Option<String> {
    match (path, line) {
        (Some(path), Some(line)) => Some(format!("{path}:{line}")),
        (Some(path), None) => Some(path.to_owned()),
        (None, Some(_) | None) => None,
    }
}

/// Formats one [`WatchEvent`] as a single structured line.
#[must_use]
pub fn format_event_line(event: &WatchEvent) -> String {
    match event {
        WatchEvent::StateChanged { state, is_draft } => {
            format!("state: {state:?} (draft={is_draft})")
        }
        WatchEvent::HeadUpdated { head_sha } => format!("head: {head_sha}"),
        WatchEvent::BaseRefChanged { previous, base_ref } => {
            format!("base: {previous} -> {base_ref}")
        }
        WatchEvent::MergeabilityChanged { mergeable } => format!("mergeable: {mergeable:?}"),
        WatchEvent::ReviewDecisionChanged { review_decision } => match review_decision {
            Some(decision) => format!("review: {decision:?}"),
            None => "review: None".to_owned(),
        },
        WatchEvent::CheckChanged { name, conclusion } => {
            format!("check: {name} -> {conclusion:?}")
        }
        WatchEvent::CommentAdded {
            id,
            author,
            preview,
        } => format!("comment #{id} by @{author}: {preview}"),
        WatchEvent::CommentEdited {
            id,
            author,
            preview,
        } => format!("comment #{id} edited by @{author}: {preview}"),
        WatchEvent::ReviewThreadChanged {
            id,
            path,
            line,
            is_resolved,
        } => match format_thread_location(path.as_deref(), *line) {
            Some(loc) => format!("thread {id} ({loc}): resolved={is_resolved}"),
            None => format!("thread {id}: resolved={is_resolved}"),
        },
        WatchEvent::ReviewThreadCommentAdded {
            thread_id,
            comment_id,
            path,
            line,
            author,
            preview,
        } => match format_thread_location(path.as_deref(), *line) {
            Some(loc) => {
                format!("thread {thread_id} ({loc}) comment #{comment_id} by @{author}: {preview}")
            }
            None => format!("thread {thread_id} comment #{comment_id} by @{author}: {preview}"),
        },
    }
}

/// Formats one [`WatchEvent`] for `target`, prefixing with `[owner/name#N] `
/// when watching more than one pull request.
#[must_use]
pub fn format_targeted_event_line(
    target: &WatchTarget,
    event: &WatchEvent,
    multi_pr: bool,
) -> String {
    let line = format_event_line(event);
    if multi_pr {
        format!("[{target}] {line}")
    } else {
        line
    }
}

/// Condenses a potentially multi-line error (such as an `octocrab` error with
/// an embedded stack backtrace) into a single concise line.
#[must_use]
pub fn summarize_error_single_line(raw: &str) -> String {
    let mut parts = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("backtrace:")
            || lower.starts_with("stack backtrace:")
            || lower == "found at"
            || lower.starts_with("found at ")
            || is_backtrace_frame(trimmed)
        {
            break;
        }
        if let Some(before_bt) = strip_inline_backtrace(trimmed) {
            if !before_bt.is_empty() {
                parts.push(before_bt);
            }
            break;
        }
        parts.push(trimmed);
    }
    if parts.is_empty() {
        raw.trim().replace(['\r', '\n'], " ")
    } else {
        parts.join(" ")
    }
}

fn is_backtrace_frame(trimmed: &str) -> bool {
    let Some((prefix, _)) = trimmed.split_once(':') else {
        return false;
    };
    !prefix.is_empty() && prefix.chars().all(|ch| ch.is_ascii_digit())
}

fn strip_inline_backtrace(trimmed: &str) -> Option<&str> {
    let lower = trimmed.to_ascii_lowercase();
    let idx = [" backtrace:", " found at "]
        .into_iter()
        .filter_map(|marker| lower.find(marker))
        .min()?;
    Some(trimmed[..idx].trim_end())
}

/// Formats a transient poll retry warning. When `verbose` is `false`, strips
/// embedded backtraces and collapses the error into a single line.
#[must_use]
pub fn format_transient_error_warning(
    target: &WatchTarget,
    attempt: usize,
    max_retries: usize,
    delay: Duration,
    err: &ForgeError,
    verbose: bool,
) -> String {
    let detail = if verbose {
        err.to_string()
    } else {
        summarize_error_single_line(&err.to_string())
    };
    format!(
        "warning: transient poll error for {target} (retry {attempt}/{max_retries} in {}s): {detail}",
        delay.as_secs()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::state::parse_watch_target;
    use crate::watch::test_support::{TestResult, load_watch_event_fixtures};

    #[test]
    fn watch_event_formatting_matches_yaml_fixtures() -> TestResult {
        let fixtures = load_watch_event_fixtures()?;
        assert!(!fixtures.format_cases.is_empty());

        for case in fixtures.format_cases {
            assert_eq!(format_event_line(&case.event), case.line);
            let value = serde_json::to_value(&case.event)?;
            assert_eq!(
                value.get("event").and_then(|v| v.as_str()),
                Some(case.tag.as_str())
            );
            for field in case.omitted_json_fields {
                assert!(
                    value.get(&field).is_none(),
                    "expected field `{field}` to be omitted in JSON for {:?}",
                    case.event
                );
            }
        }
        Ok(())
    }

    #[test]
    fn format_targeted_event_line_prefixes_only_for_multi_pr() -> TestResult {
        let target = parse_watch_target("octocat/alpha#12", None)?;
        let event = WatchEvent::HeadUpdated {
            head_sha: "deadbeef".to_owned(),
        };
        assert_eq!(
            format_targeted_event_line(&target, &event, false),
            "head: deadbeef"
        );
        assert_eq!(
            format_targeted_event_line(&target, &event, true),
            "[octocat/alpha#12] head: deadbeef"
        );
        Ok(())
    }

    #[test]
    fn transient_poll_warning_strips_octocrab_snafu_found_at_backtrace() -> TestResult {
        let target = parse_watch_target("octocat/alpha#42", None)?;
        let snafu_send_request = concat!(
            "Service Error: client error (SendRequest)\n",
            "\n",
            "Found at    0: <std::backtrace::Backtrace>::create\n",
            "             at /rustc/abc/library/std/src/backtrace.rs:331\n",
            "   1: <octocrab::error::ServiceSnafu as snafu::IntoError<octocrab::error::Error>>::into_error\n",
            "             at /nix/store/src/octocrab/src/error.rs:62\n",
        );

        let err = ForgeError::Api(snafu_send_request.to_owned());
        let warning =
            format_transient_error_warning(&target, 1, 5, Duration::from_secs(1), &err, false);
        assert!(
            !warning.contains('\n'),
            "warning must be a single line, got: {warning:?}"
        );
        assert!(warning.contains("GitHub API error: Service Error: client error (SendRequest)"));
        assert!(!warning.contains("Found at"));
        assert!(!warning.contains("Backtrace"));
        assert!(!warning.contains("ServiceSnafu"));

        assert_eq!(
            summarize_error_single_line(
                "Service Error: client error (SendRequest) Found at 0: <std::backtrace::Backtrace>"
            ),
            "Service Error: client error (SendRequest)"
        );
        assert_eq!(
            summarize_error_single_line(
                "Service Error: client error (SendRequest)\nFound at disabled backtrace"
            ),
            "Service Error: client error (SendRequest)"
        );
        Ok(())
    }
}
