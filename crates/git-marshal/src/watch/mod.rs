//! Pull request state watcher (`git-marshal watch`) with deterministic diff
//! emission and `--quiet-initial` support for re-armed monitors.

use std::collections::BTreeMap;

use git_marshal_core::forge::{
    CheckConclusion, Forge, ForgeError, PullRequest, PullRequestState, RepoId,
};
use git_marshal_core::stack::PrNumber;
use serde::Serialize;

/// Immutable snapshot of a pull request's watchable fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchSnapshot {
    pub state: PullRequestState,
    pub is_draft: bool,
    pub head_sha: String,
    pub checks: BTreeMap<String, CheckConclusion>,
    pub comments: BTreeMap<u64, (String, String)>,
    pub review_threads: BTreeMap<String, bool>,
}

impl WatchSnapshot {
    /// Extracts a deterministic [`WatchSnapshot`] from a [`PullRequest`].
    #[must_use]
    pub fn from_pr(pr: &PullRequest) -> Self {
        let checks = pr
            .checks
            .iter()
            .map(|c| (c.name.clone(), c.conclusion))
            .collect();
        let comments = pr
            .comments
            .iter()
            .map(|c| (c.id, (c.author.clone(), c.body.clone())))
            .collect();
        let review_threads = pr
            .review_threads
            .iter()
            .map(|t| (t.id.clone(), t.is_resolved))
            .collect();

        Self {
            state: pr.state,
            is_draft: pr.is_draft,
            head_sha: pr.head_sha.clone(),
            checks,
            comments,
            review_threads,
        }
    }
}

/// One structured event emitted when watched pull request state changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum WatchEvent {
    StateChanged {
        state: PullRequestState,
        is_draft: bool,
    },
    HeadUpdated {
        head_sha: String,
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
    ReviewThreadChanged {
        id: String,
        is_resolved: bool,
    },
}

/// Pure diff between an optional previous [`WatchSnapshot`] and the latest one.
/// When `prev` is `None` and `quiet_initial` is `true`, returns an empty list
/// so re-armed monitors emit only subsequent changes.
#[must_use]
pub fn diff_snapshots(
    prev: Option<&WatchSnapshot>,
    curr: &WatchSnapshot,
    quiet_initial: bool,
) -> Vec<WatchEvent> {
    let Some(before) = prev else {
        if quiet_initial {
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

    let check_events = curr
        .checks
        .iter()
        .filter(|(name, conclusion)| before.checks.get(*name) != Some(*conclusion))
        .map(|(name, &conclusion)| WatchEvent::CheckChanged {
            name: name.clone(),
            conclusion,
        });

    let comment_events = curr
        .comments
        .iter()
        .filter(|(id, _)| !before.comments.contains_key(*id))
        .map(|(&id, (author, body))| WatchEvent::CommentAdded {
            id,
            author: author.clone(),
            preview: first_line_preview(body, 80),
        });

    let thread_events = curr
        .review_threads
        .iter()
        .filter(|(id, resolved)| before.review_threads.get(*id) != Some(*resolved))
        .map(|(id, &is_resolved)| WatchEvent::ReviewThreadChanged {
            id: id.clone(),
            is_resolved,
        });

    state_event
        .into_iter()
        .chain(head_event)
        .chain(check_events)
        .chain(comment_events)
        .chain(thread_events)
        .collect()
}

/// Formats one [`WatchEvent`] as a single structured line.
#[must_use]
pub fn format_event_line(event: &WatchEvent) -> String {
    match event {
        WatchEvent::StateChanged { state, is_draft } => {
            format!("state: {state:?} (draft={is_draft})")
        }
        WatchEvent::HeadUpdated { head_sha } => format!("head: {head_sha}"),
        WatchEvent::CheckChanged { name, conclusion } => {
            format!("check: {name} -> {conclusion:?}")
        }
        WatchEvent::CommentAdded {
            id,
            author,
            preview,
        } => format!("comment #{id} by @{author}: {preview}"),
        WatchEvent::ReviewThreadChanged { id, is_resolved } => {
            format!("thread {id}: resolved={is_resolved}")
        }
    }
}

/// Polls `forge` up to `max_polls` times, emitting events via `on_event` and
/// stopping early once the pull request is merged or closed.
///
/// # Errors
///
/// Returns [`ForgeError`] on read failure.
pub fn poll_pull_request<F, E>(
    forge: &F,
    repo: &RepoId,
    number: PrNumber,
    quiet_initial: bool,
    max_polls: usize,
    interval_secs: u64,
    mut on_event: E,
) -> Result<WatchSnapshot, ForgeError>
where
    F: Forge,
    E: FnMut(&WatchEvent),
{
    let first = WatchSnapshot::from_pr(&forge.get_pull_request(repo, number)?);
    for event in diff_snapshots(None, &first, quiet_initial) {
        on_event(&event);
    }

    if matches!(
        first.state,
        PullRequestState::Merged | PullRequestState::Closed
    ) || max_polls <= 1
    {
        return Ok(first);
    }

    (1..max_polls).try_fold(first, |prev, _| {
        if interval_secs > 0 {
            std::thread::sleep(std::time::Duration::from_secs(interval_secs));
        }
        let next = WatchSnapshot::from_pr(&forge.get_pull_request(repo, number)?);
        for event in diff_snapshots(Some(&prev), &next, false) {
            on_event(&event);
        }
        Ok(next)
    })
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
    use super::*;

    fn sample_snapshot(state: PullRequestState, check: CheckConclusion) -> WatchSnapshot {
        WatchSnapshot {
            state,
            is_draft: false,
            head_sha: "abc1234".to_owned(),
            checks: [("crate-tests".to_owned(), check)].into_iter().collect(),
            comments: BTreeMap::new(),
            review_threads: BTreeMap::new(),
        }
    }

    #[test]
    fn quiet_initial_suppresses_initial_events_and_emits_subsequent_diffs() {
        let initial = sample_snapshot(PullRequestState::Open, CheckConclusion::Pending);
        assert!(diff_snapshots(None, &initial, true).is_empty());
        assert_eq!(diff_snapshots(None, &initial, false).len(), 2);

        let next = WatchSnapshot {
            checks: [("crate-tests".to_owned(), CheckConclusion::Success)]
                .into_iter()
                .collect(),
            comments: [(1, ("nhooey".to_owned(), "Looks good!".to_owned()))]
                .into_iter()
                .collect(),
            ..initial.clone()
        };

        let events = diff_snapshots(Some(&initial), &next, false);
        assert_eq!(
            events,
            vec![
                WatchEvent::CheckChanged {
                    name: "crate-tests".to_owned(),
                    conclusion: CheckConclusion::Success,
                },
                WatchEvent::CommentAdded {
                    id: 1,
                    author: "nhooey".to_owned(),
                    preview: "Looks good!".to_owned(),
                },
            ]
        );
    }
}
