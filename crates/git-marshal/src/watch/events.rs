//! Structured watch events and pure snapshot diff classification.

use git_marshal_core::forge::{CheckConclusion, MergeableState, PullRequestState, ReviewDecision};
use serde::{Deserialize, Serialize};

use super::state::{WatchSnapshot, is_terminal_state};

/// One structured event emitted when watched pull request state changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum WatchEvent {
    StateChanged {
        state: PullRequestState,
        is_draft: bool,
    },
    HeadUpdated {
        head_sha: String,
    },
    BaseRefChanged {
        previous: String,
        base_ref: String,
    },
    MergeabilityChanged {
        mergeable: MergeableState,
    },
    ReviewDecisionChanged {
        review_decision: Option<ReviewDecision>,
    },
    CheckChanged {
        name: String,
        conclusion: CheckConclusion,
    },
    CommentAdded {
        id: u64,
        author: String,
        preview: String,
    },
    CommentEdited {
        id: u64,
        author: String,
        preview: String,
    },
    ReviewThreadChanged {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line: Option<u32>,
        is_resolved: bool,
    },
    ReviewThreadCommentAdded {
        thread_id: String,
        comment_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line: Option<u32>,
        author: String,
        preview: String,
    },
}

/// Pure diff between an optional previous [`WatchSnapshot`] and the latest one.
/// When `prev` is `None` and `quiet_initial` is `true`, non-terminal baseline
/// state is suppressed so re-armed monitors emit only subsequent changes, while
/// terminal states (`Merged` / `Closed`) always emit a `StateChanged` event.
#[must_use]
pub fn diff_snapshots(
    prev: Option<&WatchSnapshot>,
    curr: &WatchSnapshot,
    quiet_initial: bool,
) -> Vec<WatchEvent> {
    let Some(before) = prev else {
        if quiet_initial {
            if is_terminal_state(curr.state) {
                return vec![WatchEvent::StateChanged {
                    state: curr.state,
                    is_draft: curr.is_draft,
                }];
            }
            return Vec::new();
        }
        return initial_events(curr);
    };

    let state_event = (before.state != curr.state || before.is_draft != curr.is_draft).then_some(
        WatchEvent::StateChanged {
            state: curr.state,
            is_draft: curr.is_draft,
        },
    );

    let head_event = (before.head_sha != curr.head_sha).then(|| WatchEvent::HeadUpdated {
        head_sha: curr.head_sha.clone(),
    });

    let base_ref_event = (before.base_ref != curr.base_ref).then(|| WatchEvent::BaseRefChanged {
        previous: before.base_ref.clone(),
        base_ref: curr.base_ref.clone(),
    });

    let mergeability_event = diff_mergeability(before.mergeable, curr.mergeable);

    let review_decision_event = (before.review_decision != curr.review_decision).then_some(
        WatchEvent::ReviewDecisionChanged {
            review_decision: curr.review_decision,
        },
    );

    let check_events = curr
        .checks
        .iter()
        .filter(|(name, conclusion)| before.checks.get(*name) != Some(*conclusion))
        .map(|(name, &conclusion)| WatchEvent::CheckChanged {
            name: name.clone(),
            conclusion,
        });

    let comment_events =
        curr.comments
            .iter()
            .filter_map(|(&id, (author, body))| match before.comments.get(&id) {
                None => Some(WatchEvent::CommentAdded {
                    id,
                    author: author.clone(),
                    preview: first_line_preview(body, 80),
                }),
                Some((_, prev_body)) if prev_body != body => Some(WatchEvent::CommentEdited {
                    id,
                    author: author.clone(),
                    preview: first_line_preview(body, 80),
                }),
                Some(_) => None,
            });

    let thread_events = curr.review_threads.iter().flat_map(|(id, curr_thread)| {
        let prev_thread = before.review_threads.get(id);
        let thread_changed = prev_thread
            .is_none_or(|prev| prev.is_resolved != curr_thread.is_resolved)
            .then(|| WatchEvent::ReviewThreadChanged {
                id: id.clone(),
                path: curr_thread.path.clone(),
                line: curr_thread.line,
                is_resolved: curr_thread.is_resolved,
            });
        let thread_comments = curr_thread
            .comments
            .iter()
            .filter(move |(comment_id, _)| {
                prev_thread.is_none_or(|prev| !prev.comments.contains_key(*comment_id))
            })
            .map(
                move |(&comment_id, (author, body))| WatchEvent::ReviewThreadCommentAdded {
                    thread_id: id.clone(),
                    comment_id,
                    path: curr_thread.path.clone(),
                    line: curr_thread.line,
                    author: author.clone(),
                    preview: first_line_preview(body, 80),
                },
            );
        thread_changed.into_iter().chain(thread_comments)
    });

    state_event
        .into_iter()
        .chain(head_event)
        .chain(base_ref_event)
        .chain(mergeability_event)
        .chain(review_decision_event)
        .chain(check_events)
        .chain(comment_events)
        .chain(thread_events)
        .collect()
}

fn diff_mergeability(prev: MergeableState, curr: MergeableState) -> Option<WatchEvent> {
    match (prev, curr) {
        (MergeableState::Mergeable | MergeableState::Unknown, MergeableState::Conflicting) => {
            Some(WatchEvent::MergeabilityChanged {
                mergeable: MergeableState::Conflicting,
            })
        }
        (MergeableState::Conflicting, MergeableState::Mergeable) => {
            Some(WatchEvent::MergeabilityChanged {
                mergeable: MergeableState::Mergeable,
            })
        }
        (MergeableState::Mergeable | MergeableState::Unknown, MergeableState::Mergeable)
        | (MergeableState::Conflicting, MergeableState::Conflicting)
        | (
            MergeableState::Mergeable | MergeableState::Conflicting | MergeableState::Unknown,
            MergeableState::Unknown,
        ) => None,
    }
}

fn initial_events(curr: &WatchSnapshot) -> Vec<WatchEvent> {
    let state_event = WatchEvent::StateChanged {
        state: curr.state,
        is_draft: curr.is_draft,
    };
    let check_events = curr
        .checks
        .iter()
        .map(|(name, &conclusion)| WatchEvent::CheckChanged {
            name: name.clone(),
            conclusion,
        });
    std::iter::once(state_event).chain(check_events).collect()
}

fn first_line_preview(body: &str, max_chars: usize) -> String {
    let first = body.lines().next().unwrap_or("").trim();
    if first.chars().count() <= max_chars {
        first.to_owned()
    } else {
        let prefix: String = first.chars().take(max_chars).collect();
        format!("{prefix}...")
    }
}

#[cfg(test)]
mod tests {
    use crate::watch::format::format_event_line;
    use crate::watch::poll::{WatchOptions, poll_pull_requests};
    use crate::watch::state::parse_watch_target;
    use crate::watch::test_support::{SequenceForge, TestResult, load_watch_event_fixtures};

    #[test]
    fn watch_event_scenarios_match_yaml_fixtures() -> TestResult {
        let fixtures = load_watch_event_fixtures()?;
        assert!(!fixtures.scenarios.is_empty());

        for (index, scenario) in fixtures.scenarios.into_iter().enumerate() {
            let number = u64::try_from(index + 1)?;
            let target = parse_watch_target(&format!("octocat/alpha#{number}"), None)?;
            let poll_count = scenario.polls.len();
            let prs = scenario
                .polls
                .into_iter()
                .map(|poll| poll.into_pr(&target))
                .collect();
            let forge = SequenceForge::new([(target.clone(), prs)]);

            let mut emitted = Vec::new();
            poll_pull_requests(
                &forge,
                std::slice::from_ref(&target),
                WatchOptions {
                    quiet_initial: scenario.quiet_initial,
                    exit_on_event: false,
                    max_polls: Some(poll_count),
                    interval_secs: 0,
                    timeout_secs: None,
                    verbose: false,
                },
                |_target, event| emitted.push(event.clone()),
            )?;

            assert_eq!(
                emitted, scenario.expected_events,
                "scenario `{}` emitted unexpected events",
                scenario.name
            );
            let lines: Vec<String> = emitted.iter().map(format_event_line).collect();
            assert_eq!(
                lines, scenario.expected_lines,
                "scenario `{}` formatted unexpected lines",
                scenario.name
            );
        }
        Ok(())
    }
}
