//! Time-sorted per-user repository activity feed (`git-marshal activity`),
//! aggregated from typed PR/issue/review/push records rather than the lossy
//! GitHub Events API.

use std::collections::BTreeSet;

use git_marshal_core::forge::PullRequest;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

/// Category of a repository activity event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActivityKind {
    Comment,
    Review,
    Merge,
    PullRequestLifecycle,
    IssueLifecycle,
    Push,
    BranchChange,
}

/// One normalized, sortable activity item for a repository timeline.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ActivityEvent {
    pub timestamp: Timestamp,
    pub kind: ActivityKind,
    pub actor: String,
    pub reference: String,
    pub summary: String,
}

/// Purely filters `events` to `user` (case-insensitive) at or after `since`,
/// deduplicates identical events, and returns them sorted chronologically.
#[must_use]
pub fn merge_and_filter_timeline(
    events: impl IntoIterator<Item = ActivityEvent>,
    user: &str,
    since: Timestamp,
) -> Vec<ActivityEvent> {
    events
        .into_iter()
        .filter(|event| event.actor.eq_ignore_ascii_case(user) && event.timestamp >= since)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Purely extracts comment activity events from a slice of [`PullRequest`]s.
#[must_use]
pub fn extract_pull_request_comments(prs: &[PullRequest]) -> Vec<ActivityEvent> {
    prs.iter()
        .flat_map(|pr| {
            let reference = format!("{}#{}", pr.repo, pr.number.get());
            pr.comments.iter().map(move |comment| ActivityEvent {
                timestamp: comment.created_at,
                kind: ActivityKind::Comment,
                actor: comment.author.clone(),
                reference: reference.clone(),
                summary: comment.body.lines().next().unwrap_or("").trim().to_owned(),
            })
        })
        .collect()
}

/// Formats a sorted timeline as concise text lines.
#[must_use]
pub fn format_timeline_text(events: &[ActivityEvent]) -> String {
    if events.is_empty() {
        return "No matching activity.".to_owned();
    }
    events
        .iter()
        .map(|event| {
            format!(
                "{} | {:?} | {} | @{} | {}",
                event.timestamp, event.kind, event.reference, event.actor, event.summary
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_by_user_and_since_and_sorts_chronologically()
    -> Result<(), Box<dyn std::error::Error>> {
        let t1: Timestamp = "2026-12-01T10:00:00Z".parse()?;
        let t2: Timestamp = "2026-12-02T10:00:00Z".parse()?;
        let t3: Timestamp = "2026-12-03T10:00:00Z".parse()?;

        let events = vec![
            ActivityEvent {
                timestamp: t3,
                kind: ActivityKind::Merge,
                actor: "nhooey".to_owned(),
                reference: "nhooey/git-marshal#2".to_owned(),
                summary: "Merged PR #2".to_owned(),
            },
            ActivityEvent {
                timestamp: t1,
                kind: ActivityKind::Comment,
                actor: "nhooey".to_owned(),
                reference: "nhooey/git-marshal#1".to_owned(),
                summary: "Too old".to_owned(),
            },
            ActivityEvent {
                timestamp: t2,
                kind: ActivityKind::Review,
                actor: "other".to_owned(),
                reference: "nhooey/git-marshal#1".to_owned(),
                summary: "Wrong user".to_owned(),
            },
            ActivityEvent {
                timestamp: t2,
                kind: ActivityKind::Comment,
                actor: "NHooey".to_owned(),
                reference: "nhooey/git-marshal#1".to_owned(),
                summary: "Reviewed PR #1".to_owned(),
            },
        ];

        let filtered = merge_and_filter_timeline(events, "nhooey", t2);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].timestamp, t2);
        assert_eq!(filtered[1].timestamp, t3);
        Ok(())
    }
}
