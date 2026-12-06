//! Pull request state watcher (`git-marshal watch`) with deterministic diff
//! emission, multi-PR set polling, `--quiet-initial`, and `--exit-on-event`
//! support for re-armed monitors.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use git_marshal_core::forge::{
    CheckConclusion, Forge, ForgeError, PullRequest, PullRequestState, RepoId,
};
use git_marshal_core::stack::PrNumber;
use serde::Serialize;
use thiserror::Error;

/// A resolved pull request target (`owner/name#number`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WatchTarget {
    pub repo: RepoId,
    pub number: PrNumber,
}

impl fmt::Display for WatchTarget {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}#{}", self.repo, self.number.get())
    }
}

/// Errors returned when parsing a `--pr` watch target specification.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WatchTargetError {
    #[error(
        "invalid pull request target `{0}`: expected `<num>`, `<owner>/<repo>#<num>`, or `https://github.com/<owner>/<repo>/pull/<num>`"
    )]
    InvalidFormat(String),
    #[error(
        "pull request target `{0}` requires `--repo <owner/name>` or a git checkout with an `origin` remote"
    )]
    MissingRepo(String),
    #[error("invalid repository in pull request target `{raw}`: {detail}")]
    InvalidRepo { raw: String, detail: String },
    #[error("invalid pull request number in target `{raw}`: {detail}")]
    InvalidNumber { raw: String, detail: String },
}

/// Parses one `--pr` target specification in any of three forms:
/// - `<num>` (uses `default_repo`)
/// - `<owner>/<repo>#<num>`
/// - `https://github.com/<owner>/<repo>/pull/<num>`
///
/// # Errors
///
/// Returns [`WatchTargetError`] if the specification is malformed, has an
/// invalid repository or PR number, or omits the repository when `default_repo`
/// is `None`.
pub fn parse_watch_target(
    raw: &str,
    default_repo: Option<&RepoId>,
) -> Result<WatchTarget, WatchTargetError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(WatchTargetError::InvalidFormat(raw.to_owned()));
    }

    if let Some(rest) = trimmed.strip_prefix("https://github.com/") {
        let mut segments = rest.trim_end_matches('/').split('/');
        let (Some(owner), Some(name), Some("pull"), Some(num_str), None) = (
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
        ) else {
            return Err(WatchTargetError::InvalidFormat(raw.to_owned()));
        };
        if owner.chars().any(char::is_whitespace) || name.chars().any(char::is_whitespace) {
            return Err(WatchTargetError::InvalidRepo {
                raw: raw.to_owned(),
                detail: format!("invalid repository slug `{owner}/{name}`"),
            });
        }
        let repo = RepoId::parse(&format!("{owner}/{name}")).map_err(|err| {
            WatchTargetError::InvalidRepo {
                raw: raw.to_owned(),
                detail: err.to_string(),
            }
        })?;
        let number = parse_pr_number(raw, num_str)?;
        return Ok(WatchTarget { repo, number });
    }

    if trimmed.contains("://") {
        return Err(WatchTargetError::InvalidFormat(raw.to_owned()));
    }

    if let Some((repo_part, num_part)) = trimmed.split_once('#') {
        if repo_part.chars().any(char::is_whitespace) {
            return Err(WatchTargetError::InvalidRepo {
                raw: raw.to_owned(),
                detail: format!("invalid repository slug `{repo_part}`"),
            });
        }
        let repo = RepoId::parse(repo_part).map_err(|err| WatchTargetError::InvalidRepo {
            raw: raw.to_owned(),
            detail: err.to_string(),
        })?;
        let number = parse_pr_number(raw, num_part)?;
        return Ok(WatchTarget { repo, number });
    }

    if trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        let number = parse_pr_number(raw, trimmed)?;
        let repo = default_repo
            .cloned()
            .ok_or_else(|| WatchTargetError::MissingRepo(raw.to_owned()))?;
        return Ok(WatchTarget { repo, number });
    }

    Err(WatchTargetError::InvalidFormat(raw.to_owned()))
}

/// Parses and deduplicates a list of `--pr` target specifications while
/// preserving first-seen order.
///
/// # Errors
///
/// Returns the first [`WatchTargetError`] encountered.
pub fn parse_watch_targets<S: AsRef<str>>(
    raw_targets: &[S],
    default_repo: Option<&RepoId>,
) -> Result<Vec<WatchTarget>, WatchTargetError> {
    let mut seen = BTreeSet::new();
    let mut resolved = Vec::with_capacity(raw_targets.len());
    for raw in raw_targets {
        let target = parse_watch_target(raw.as_ref(), default_repo)?;
        if seen.insert(target.clone()) {
            resolved.push(target);
        }
    }
    Ok(resolved)
}

fn parse_pr_number(raw: &str, digits: &str) -> Result<PrNumber, WatchTargetError> {
    if digits.is_empty() || !digits.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(WatchTargetError::InvalidNumber {
            raw: raw.to_owned(),
            detail: format!("expected positive integer, got `{digits}`"),
        });
    }
    let parsed = digits
        .parse::<u64>()
        .map_err(|err| WatchTargetError::InvalidNumber {
            raw: raw.to_owned(),
            detail: err.to_string(),
        })?;
    PrNumber::new(parsed).map_err(|err| WatchTargetError::InvalidNumber {
        raw: raw.to_owned(),
        detail: err.to_string(),
    })
}

/// Returns `true` if `state` is terminal (`Merged` or `Closed`).
#[must_use]
pub const fn is_terminal_state(state: PullRequestState) -> bool {
    match state {
        PullRequestState::Merged | PullRequestState::Closed => true,
        PullRequestState::Open => false,
    }
}

/// Configuration for polling one or more pull requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchOptions {
    /// Suppress non-terminal initial baseline events (used when re-arming a monitor).
    pub quiet_initial: bool,
    /// Exit cleanly at the end of the first poll cycle that emits one or more events.
    /// Implies `quiet_initial` so initial arming suppresses non-terminal baseline state
    /// while already-terminal PRs still emit and exit immediately.
    pub exit_on_event: bool,
    /// Maximum number of poll cycles to run.
    pub max_polls: usize,
    /// Seconds to sleep between poll cycles.
    pub interval_secs: u64,
}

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

/// Polls one or more pull requests on `forge` up to `options.max_polls` cycles.
///
/// - Deduplicates `targets` while preserving first-seen order.
/// - Removes each pull request from active polling once it reaches `Merged` or
///   `Closed`, exiting once all watched pull requests are terminal.
/// - When `options.exit_on_event` is `true`, implies `quiet_initial` on the
///   first poll (suppressing non-terminal baseline state while still emitting
///   already-terminal states) and exits cleanly at the end of the first poll
///   cycle that emits one or more events.
///
/// # Errors
///
/// Returns [`ForgeError`] on read failure.
pub fn poll_pull_requests<F, E>(
    forge: &F,
    targets: &[WatchTarget],
    options: WatchOptions,
    mut on_event: E,
) -> Result<BTreeMap<WatchTarget, WatchSnapshot>, ForgeError>
where
    F: Forge,
    E: FnMut(&WatchTarget, &WatchEvent),
{
    if targets.is_empty() || options.max_polls == 0 {
        return Ok(BTreeMap::new());
    }

    let mut seen = BTreeSet::new();
    let mut active: Vec<WatchTarget> = targets
        .iter()
        .filter(|target| seen.insert((*target).clone()))
        .cloned()
        .collect();
    let mut snapshots: BTreeMap<WatchTarget, WatchSnapshot> = BTreeMap::new();

    for poll_index in 0..options.max_polls {
        if poll_index > 0 && options.interval_secs > 0 {
            std::thread::sleep(std::time::Duration::from_secs(options.interval_secs));
        }

        let mut emitted_any = false;
        let mut still_active = Vec::with_capacity(active.len());

        for target in active {
            let next =
                WatchSnapshot::from_pr(&forge.get_pull_request(&target.repo, target.number)?);
            let prev = snapshots.get(&target);
            let quiet = poll_index == 0 && (options.quiet_initial || options.exit_on_event);
            let events = diff_snapshots(prev, &next, quiet);

            if !events.is_empty() {
                emitted_any = true;
                for event in &events {
                    on_event(&target, event);
                }
            }

            let terminal = is_terminal_state(next.state);
            snapshots.insert(target.clone(), next);
            if !terminal {
                still_active.push(target);
            }
        }

        active = still_active;

        if active.is_empty() || (options.exit_on_event && emitted_any) {
            break;
        }
    }

    Ok(snapshots)
}

/// Polls `forge` up to `max_polls` times for a single pull request, emitting
/// events via `on_event` and stopping early once the pull request is merged or
/// closed.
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
    let target = WatchTarget {
        repo: repo.clone(),
        number,
    };
    let options = WatchOptions {
        quiet_initial,
        exit_on_event: false,
        max_polls: max_polls.max(1),
        interval_secs,
    };
    let mut snapshots = poll_pull_requests(
        forge,
        std::slice::from_ref(&target),
        options,
        |_target, event| on_event(event),
    )?;
    snapshots
        .remove(&target)
        .ok_or_else(|| ForgeError::NotFound {
            repo: repo.clone(),
            number,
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
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use git_marshal_core::forge::{
        CheckRun, CreatePullRequest, IssueComment, MergeableState, UpdatePullRequest,
    };

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    struct SequenceForge {
        queues: RefCell<BTreeMap<(RepoId, PrNumber), VecDeque<PullRequest>>>,
        polls: RefCell<Vec<WatchTarget>>,
    }

    impl SequenceForge {
        fn new(entries: impl IntoIterator<Item = (WatchTarget, Vec<PullRequest>)>) -> Self {
            let map = entries
                .into_iter()
                .map(|(target, prs)| ((target.repo, target.number), VecDeque::from(prs)))
                .collect();
            Self {
                queues: RefCell::new(map),
                polls: RefCell::new(Vec::new()),
            }
        }

        fn polled_targets(&self) -> Vec<WatchTarget> {
            self.polls.borrow().clone()
        }
    }

    impl Forge for SequenceForge {
        fn get_pull_request(
            &self,
            repo: &RepoId,
            number: PrNumber,
        ) -> Result<PullRequest, ForgeError> {
            self.polls.borrow_mut().push(WatchTarget {
                repo: repo.clone(),
                number,
            });
            let mut queues = self.queues.borrow_mut();
            let Some(queue) = queues.get_mut(&(repo.clone(), number)) else {
                return Err(ForgeError::NotFound {
                    repo: repo.clone(),
                    number,
                });
            };
            if queue.len() > 1 {
                queue.pop_front().ok_or_else(|| ForgeError::NotFound {
                    repo: repo.clone(),
                    number,
                })
            } else {
                queue.front().cloned().ok_or_else(|| ForgeError::NotFound {
                    repo: repo.clone(),
                    number,
                })
            }
        }

        fn list_open_pull_requests(&self, _repo: &RepoId) -> Result<Vec<PullRequest>, ForgeError> {
            Ok(Vec::new())
        }

        fn create_pull_request(
            &mut self,
            _repo: &RepoId,
            _request: &CreatePullRequest,
        ) -> Result<PullRequest, ForgeError> {
            Err(ForgeError::Api("unused in watch tests".to_owned()))
        }

        fn update_pull_request(
            &mut self,
            _repo: &RepoId,
            _number: PrNumber,
            _update: &UpdatePullRequest,
        ) -> Result<PullRequest, ForgeError> {
            Err(ForgeError::Api("unused in watch tests".to_owned()))
        }

        fn add_comment(
            &mut self,
            _repo: &RepoId,
            _number: PrNumber,
            _body: &str,
        ) -> Result<IssueComment, ForgeError> {
            Err(ForgeError::Api("unused in watch tests".to_owned()))
        }
    }

    fn make_pr(
        target: &WatchTarget,
        state: PullRequestState,
        check: CheckConclusion,
    ) -> PullRequest {
        PullRequest {
            repo: target.repo.clone(),
            number: target.number,
            title: format!("PR {}", target.number.get()),
            body: String::new(),
            state,
            is_draft: false,
            head_ref: "feature".to_owned(),
            head_sha: "abc1234".to_owned(),
            base_ref: "main".to_owned(),
            mergeable: MergeableState::Mergeable,
            review_decision: None,
            html_url: format!(
                "https://github.com/{}/pull/{}",
                target.repo,
                target.number.get()
            ),
            checks: vec![CheckRun {
                name: "crate-tests".to_owned(),
                conclusion: check,
                details_url: None,
            }],
            comments: Vec::new(),
            review_threads: Vec::new(),
        }
    }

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

    #[test]
    fn quiet_initial_still_emits_terminal_states() {
        let merged = sample_snapshot(PullRequestState::Merged, CheckConclusion::Success);
        assert_eq!(
            diff_snapshots(None, &merged, true),
            vec![WatchEvent::StateChanged {
                state: PullRequestState::Merged,
                is_draft: false,
            }]
        );

        let closed = sample_snapshot(PullRequestState::Closed, CheckConclusion::Failure);
        assert_eq!(
            diff_snapshots(None, &closed, true),
            vec![WatchEvent::StateChanged {
                state: PullRequestState::Closed,
                is_draft: false,
            }]
        );
    }

    #[test]
    fn parse_watch_target_supports_number_slug_and_url() -> TestResult {
        let default_repo = RepoId::parse("octocat/alpha")?;
        let other_repo = RepoId::parse("octocat/beta")?;

        let bare = parse_watch_target("42", Some(&default_repo))?;
        assert_eq!(
            bare,
            WatchTarget {
                repo: default_repo.clone(),
                number: PrNumber::new(42)?,
            }
        );

        let slug = parse_watch_target("octocat/beta#7", Some(&default_repo))?;
        assert_eq!(
            slug,
            WatchTarget {
                repo: other_repo.clone(),
                number: PrNumber::new(7)?,
            }
        );

        let url = parse_watch_target("https://github.com/octocat/beta/pull/99", None)?;
        assert_eq!(
            url,
            WatchTarget {
                repo: other_repo.clone(),
                number: PrNumber::new(99)?,
            }
        );

        let url_trailing = parse_watch_target("https://github.com/octocat/beta/pull/99/", None)?;
        assert_eq!(url_trailing, url);

        // Deduplication preserves first-seen order.
        let targets = parse_watch_targets(
            &[
                "42",
                "octocat/beta#7",
                "https://github.com/octocat/alpha/pull/42",
            ],
            Some(&default_repo),
        )?;
        assert_eq!(targets, vec![bare, slug]);
        Ok(())
    }

    #[test]
    fn parse_watch_target_rejects_invalid_formats() -> TestResult {
        let default_repo = RepoId::parse("octocat/alpha")?;

        assert!(matches!(
            parse_watch_target("42", None),
            Err(WatchTargetError::MissingRepo(_))
        ));
        assert!(matches!(
            parse_watch_target("", Some(&default_repo)),
            Err(WatchTargetError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_watch_target("not-a-pr", Some(&default_repo)),
            Err(WatchTargetError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_watch_target("0", Some(&default_repo)),
            Err(WatchTargetError::InvalidNumber { .. })
        ));
        assert!(matches!(
            parse_watch_target("octocat#12", None),
            Err(WatchTargetError::InvalidRepo { .. })
        ));
        assert!(matches!(
            parse_watch_target("octocat/alpha#0", None),
            Err(WatchTargetError::InvalidNumber { .. })
        ));
        assert!(matches!(
            parse_watch_target("octocat/alpha#abc", None),
            Err(WatchTargetError::InvalidNumber { .. })
        ));
        assert!(matches!(
            parse_watch_target("https://github.com/octocat/alpha/issues/12", None),
            Err(WatchTargetError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_watch_target("https://github.com/octocat/alpha/pull/12/files", None),
            Err(WatchTargetError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_watch_target("https://example.com/octocat/alpha/pull/12", None),
            Err(WatchTargetError::InvalidFormat(_))
        ));
        assert!(matches!(
            parse_watch_target("https://github.com/octocat/alpha/pull/0", None),
            Err(WatchTargetError::InvalidNumber { .. })
        ));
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
    fn multi_pr_poll_drops_terminal_prs_and_exits_when_all_terminal() -> TestResult {
        let pr_a = parse_watch_target("octocat/alpha#1", None)?;
        let pr_b = parse_watch_target("octocat/beta#2", None)?;

        let forge = SequenceForge::new([
            (
                pr_a.clone(),
                vec![
                    make_pr(&pr_a, PullRequestState::Open, CheckConclusion::Pending),
                    make_pr(&pr_a, PullRequestState::Merged, CheckConclusion::Success),
                ],
            ),
            (
                pr_b.clone(),
                vec![
                    make_pr(&pr_b, PullRequestState::Open, CheckConclusion::Pending),
                    make_pr(&pr_b, PullRequestState::Open, CheckConclusion::Success),
                    make_pr(&pr_b, PullRequestState::Closed, CheckConclusion::Success),
                ],
            ),
        ]);

        let mut emitted = Vec::new();
        let snapshots = poll_pull_requests(
            &forge,
            &[pr_a.clone(), pr_b.clone()],
            WatchOptions {
                quiet_initial: true,
                exit_on_event: false,
                max_polls: 10,
                interval_secs: 0,
            },
            |target, event| emitted.push((target.clone(), event.clone())),
        )?;

        // Poll 1: A (open), B (open) -> quiet_initial suppresses baseline.
        // Poll 2: A (merged -> dropped), B (check success -> remains active).
        // Poll 3: only B (closed -> dropped) -> all terminal -> loop exits.
        assert_eq!(
            forge.polled_targets(),
            vec![
                pr_a.clone(),
                pr_b.clone(),
                pr_a.clone(),
                pr_b.clone(),
                pr_b.clone(),
            ]
        );
        assert_eq!(
            emitted,
            vec![
                (
                    pr_a.clone(),
                    WatchEvent::StateChanged {
                        state: PullRequestState::Merged,
                        is_draft: false,
                    }
                ),
                (
                    pr_a.clone(),
                    WatchEvent::CheckChanged {
                        name: "crate-tests".to_owned(),
                        conclusion: CheckConclusion::Success,
                    }
                ),
                (
                    pr_b.clone(),
                    WatchEvent::CheckChanged {
                        name: "crate-tests".to_owned(),
                        conclusion: CheckConclusion::Success,
                    }
                ),
                (
                    pr_b.clone(),
                    WatchEvent::StateChanged {
                        state: PullRequestState::Closed,
                        is_draft: false,
                    }
                ),
            ]
        );
        assert_eq!(
            snapshots.get(&pr_a).map(|s| s.state),
            Some(PullRequestState::Merged)
        );
        assert_eq!(
            snapshots.get(&pr_b).map(|s| s.state),
            Some(PullRequestState::Closed)
        );
        Ok(())
    }

    #[test]
    fn exit_on_event_ignores_quiet_baseline_and_exits_on_first_event() -> TestResult {
        let pr_a = parse_watch_target("octocat/alpha#1", None)?;
        let pr_b = parse_watch_target("octocat/beta#2", None)?;

        let forge = SequenceForge::new([
            (
                pr_a.clone(),
                vec![
                    make_pr(&pr_a, PullRequestState::Open, CheckConclusion::Pending),
                    make_pr(&pr_a, PullRequestState::Open, CheckConclusion::Pending),
                    make_pr(&pr_a, PullRequestState::Open, CheckConclusion::Success),
                    make_pr(&pr_a, PullRequestState::Merged, CheckConclusion::Success),
                ],
            ),
            (
                pr_b.clone(),
                vec![
                    make_pr(&pr_b, PullRequestState::Open, CheckConclusion::Pending),
                    make_pr(&pr_b, PullRequestState::Open, CheckConclusion::Pending),
                    make_pr(&pr_b, PullRequestState::Open, CheckConclusion::Pending),
                    make_pr(&pr_b, PullRequestState::Closed, CheckConclusion::Failure),
                ],
            ),
        ]);

        let mut emitted = Vec::new();
        poll_pull_requests(
            &forge,
            &[pr_a.clone(), pr_b.clone()],
            WatchOptions {
                quiet_initial: true,
                exit_on_event: true,
                max_polls: 10,
                interval_secs: 0,
            },
            |target, event| emitted.push((target.clone(), event.clone())),
        )?;

        // Poll 1: quiet baseline (no events -> keep polling).
        // Poll 2: no changes (no events -> keep polling).
        // Poll 3: PR A check changes -> emits event and exits at end of cycle 3 (never reaches poll 4).
        assert_eq!(forge.polled_targets().len(), 6);
        assert_eq!(
            emitted,
            vec![(
                pr_a,
                WatchEvent::CheckChanged {
                    name: "crate-tests".to_owned(),
                    conclusion: CheckConclusion::Success,
                }
            )]
        );
        Ok(())
    }

    #[test]
    fn exit_on_event_exits_immediately_when_pr_is_already_terminal_under_quiet_initial()
    -> TestResult {
        let pr_a = parse_watch_target("octocat/alpha#1", None)?;
        let pr_b = parse_watch_target("octocat/beta#2", None)?;

        let forge = SequenceForge::new([
            (
                pr_a.clone(),
                vec![make_pr(
                    &pr_a,
                    PullRequestState::Merged,
                    CheckConclusion::Success,
                )],
            ),
            (
                pr_b.clone(),
                vec![make_pr(
                    &pr_b,
                    PullRequestState::Open,
                    CheckConclusion::Pending,
                )],
            ),
        ]);

        let mut emitted = Vec::new();
        poll_pull_requests(
            &forge,
            &[pr_a.clone(), pr_b],
            WatchOptions {
                quiet_initial: true,
                exit_on_event: true,
                max_polls: 10,
                interval_secs: 0,
            },
            |target, event| emitted.push((target.clone(), event.clone())),
        )?;

        // Only poll 1 ran: PR A was already Merged so it emitted StateChanged and exited.
        assert_eq!(forge.polled_targets().len(), 2);
        assert_eq!(
            emitted,
            vec![(
                pr_a,
                WatchEvent::StateChanged {
                    state: PullRequestState::Merged,
                    is_draft: false,
                }
            )]
        );
        Ok(())
    }

    #[test]
    fn exit_on_event_implies_quiet_initial_for_open_and_terminal_prs() -> TestResult {
        let pr_open = parse_watch_target("octocat/alpha#10", None)?;
        let forge_open = SequenceForge::new([(
            pr_open.clone(),
            vec![
                make_pr(&pr_open, PullRequestState::Open, CheckConclusion::Pending),
                make_pr(&pr_open, PullRequestState::Open, CheckConclusion::Pending),
                make_pr(&pr_open, PullRequestState::Open, CheckConclusion::Success),
                make_pr(&pr_open, PullRequestState::Merged, CheckConclusion::Success),
            ],
        )]);

        let mut emitted_open = Vec::new();
        poll_pull_requests(
            &forge_open,
            std::slice::from_ref(&pr_open),
            WatchOptions {
                quiet_initial: false,
                exit_on_event: true,
                max_polls: 10,
                interval_secs: 0,
            },
            |target, event| emitted_open.push((target.clone(), event.clone())),
        )?;

        // Poll 1 suppresses baseline Open; poll 2 has no change; poll 3 sees check success and exits.
        assert_eq!(forge_open.polled_targets().len(), 3);
        assert_eq!(
            emitted_open,
            vec![(
                pr_open,
                WatchEvent::CheckChanged {
                    name: "crate-tests".to_owned(),
                    conclusion: CheckConclusion::Success,
                }
            )]
        );

        // Already-terminal Merged/Closed PRs still emit and exit on poll 1 without explicit quiet_initial.
        for terminal_state in [PullRequestState::Merged, PullRequestState::Closed] {
            let pr_done = parse_watch_target("octocat/beta#20", None)?;
            let forge_done = SequenceForge::new([(
                pr_done.clone(),
                vec![make_pr(&pr_done, terminal_state, CheckConclusion::Success)],
            )]);

            let mut emitted_done = Vec::new();
            poll_pull_requests(
                &forge_done,
                std::slice::from_ref(&pr_done),
                WatchOptions {
                    quiet_initial: false,
                    exit_on_event: true,
                    max_polls: 10,
                    interval_secs: 0,
                },
                |target, event| emitted_done.push((target.clone(), event.clone())),
            )?;

            assert_eq!(forge_done.polled_targets().len(), 1);
            assert_eq!(
                emitted_done,
                vec![(
                    pr_done,
                    WatchEvent::StateChanged {
                        state: terminal_state,
                        is_draft: false,
                    }
                )]
            );
        }

        Ok(())
    }
}
