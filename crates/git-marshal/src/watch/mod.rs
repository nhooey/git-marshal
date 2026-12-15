//! Pull request state watcher (`git-marshal watch`) with deterministic diff
//! emission, multi-PR set polling, `--quiet-initial`, and `--exit-on-event`
//! support for re-armed monitors.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use git_marshal_core::forge::{
    CheckConclusion, Forge, ForgeError, MergeableState, PullRequest, PullRequestState, RepoId,
    ReviewDecision,
};
use git_marshal_core::stack::PrNumber;
use serde::{Deserialize, Serialize};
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

/// Bounded retry policy for transient poll errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Maximum number of consecutive transient errors to retry before failing.
    /// A value of `0` disables retries (fail on the first error).
    pub max_consecutive_errors: usize,
    /// Initial backoff delay in seconds before the first retry.
    pub initial_backoff_secs: u64,
    /// Upper bound in seconds on exponential backoff delays.
    pub max_backoff_secs: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_consecutive_errors: 5,
            initial_backoff_secs: 1,
            max_backoff_secs: 30,
        }
    }
}

impl RetryPolicy {
    /// Computes the bounded exponential backoff delay for the Nth consecutive
    /// transient failure (1-indexed).
    #[must_use]
    pub fn backoff_delay(&self, consecutive_failures: usize) -> Duration {
        if self.initial_backoff_secs == 0 || self.max_backoff_secs == 0 {
            return Duration::ZERO;
        }
        let shift = u32::try_from(consecutive_failures.saturating_sub(1)).unwrap_or(u32::MAX);
        let factor = 1u64.checked_shl(shift).unwrap_or(u64::MAX);
        let secs = self
            .initial_backoff_secs
            .saturating_mul(factor)
            .min(self.max_backoff_secs);
        Duration::from_secs(secs)
    }
}

/// Process exit code returned by `git-marshal watch` on timeout (matching GNU `timeout`).
pub const WATCH_TIMEOUT_EXIT_CODE: i32 = 124;

/// Reason the watch loop stopped without a fatal forge error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchStopReason {
    /// All watched pull requests reached a terminal state (`Merged` or `Closed`).
    AllTerminal,
    /// Stopped at the end of the first poll cycle that emitted an event (`--exit-on-event`).
    EventEmitted,
    /// Stopped because `--timeout` or `--max-polls` elapsed while pull requests remained open.
    TimedOut,
}

/// Final snapshots and stop reason returned by a completed watch loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchOutcome {
    pub snapshots: BTreeMap<WatchTarget, WatchSnapshot>,
    pub stop_reason: WatchStopReason,
}

impl WatchOutcome {
    /// Maps the watch outcome to a POSIX process exit code.
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self.stop_reason {
            WatchStopReason::AllTerminal | WatchStopReason::EventEmitted => 0,
            WatchStopReason::TimedOut => WATCH_TIMEOUT_EXIT_CODE,
        }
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
    /// Maximum number of poll cycles to run (`None` for unbounded).
    pub max_polls: Option<usize>,
    /// Seconds to sleep between poll cycles.
    pub interval_secs: u64,
    /// Maximum wall-clock seconds to wait before timing out (`None` for unbounded).
    pub timeout_secs: Option<u64>,
    /// Emit full underlying error details (including backtraces) on transient poll warnings.
    pub verbose: bool,
}

/// Immutable snapshot of a single review thread's watchable fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewThreadSnapshot {
    pub is_resolved: bool,
    pub path: Option<String>,
    pub line: Option<u32>,
    pub comments: BTreeMap<u64, (String, String)>,
}

/// Immutable snapshot of a pull request's watchable fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchSnapshot {
    pub state: PullRequestState,
    pub is_draft: bool,
    pub head_sha: String,
    pub base_ref: String,
    pub mergeable: MergeableState,
    pub review_decision: Option<ReviewDecision>,
    pub checks: BTreeMap<String, CheckConclusion>,
    pub comments: BTreeMap<u64, (String, String)>,
    pub review_threads: BTreeMap<String, ReviewThreadSnapshot>,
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
            .map(|t| {
                let thread_comments = t
                    .comments
                    .iter()
                    .map(|c| (c.id, (c.author.clone(), c.body.clone())))
                    .collect();
                (
                    t.id.clone(),
                    ReviewThreadSnapshot {
                        is_resolved: t.is_resolved,
                        path: t.path.clone(),
                        line: t.line,
                        comments: thread_comments,
                    },
                )
            })
            .collect();

        Self {
            state: pr.state,
            is_draft: pr.is_draft,
            head_sha: pr.head_sha.clone(),
            base_ref: pr.base_ref.clone(),
            mergeable: pr.mergeable,
            review_decision: pr.review_decision,
            checks,
            comments,
            review_threads,
        }
    }

    /// Carries forward settled transient fields (such as `mergeable`) from
    /// `prev` when the latest forge response reports an unsettled value
    /// (`MergeableState::Unknown`).
    #[must_use]
    pub fn with_previous(&self, prev: Option<&Self>) -> Self {
        let mergeable = match self.mergeable {
            MergeableState::Unknown => prev.map_or(MergeableState::Unknown, |p| p.mergeable),
            MergeableState::Mergeable => MergeableState::Mergeable,
            MergeableState::Conflicting => MergeableState::Conflicting,
        };
        Self {
            mergeable,
            ..self.clone()
        }
    }
}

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

/// Polls one or more pull requests on `forge` until all targets are terminal,
/// `--exit-on-event` triggers, or `--max-polls` / `--timeout` expires.
///
/// - Deduplicates `targets` while preserving first-seen order.
/// - Removes each pull request from active polling once it reaches `Merged` or
///   `Closed`, exiting once all watched pull requests are terminal.
/// - When `options.exit_on_event` is `true`, implies `quiet_initial` on the
///   first poll (suppressing non-terminal baseline state while still emitting
///   already-terminal states) and exits cleanly at the end of the first poll
///   cycle that emits one or more events.
/// - Retries transient poll errors with [`RetryPolicy::default`] bounded
///   backoff, logging a concise single-line warning to `stderr` for each retry
///   (or the full error with backtrace when `options.verbose` is `true`), while
///   failing fast on permanent errors or after repeated consecutive failures.
///
/// # Errors
///
/// Returns [`ForgeError`] on permanent read failure or after exhausting
/// consecutive transient retries.
pub fn poll_pull_requests<F, E>(
    forge: &F,
    targets: &[WatchTarget],
    options: WatchOptions,
    on_event: E,
) -> Result<WatchOutcome, ForgeError>
where
    F: Forge,
    E: FnMut(&WatchTarget, &WatchEvent),
{
    let started = std::time::Instant::now();
    poll_pull_requests_with_clock(
        forge,
        targets,
        options,
        RetryPolicy::default(),
        on_event,
        |warning| eprintln!("{warning}"),
        std::thread::sleep,
        || started.elapsed(),
    )
}

/// Polls one or more pull requests with injectable retry policy, warning sink,
/// and sleep hook for deterministic testing using virtual elapsed time that
/// advances on each `sleep` call.
///
/// # Errors
///
/// Returns [`ForgeError`] on permanent read failure or after exceeding
/// `retry_policy.max_consecutive_errors` consecutive transient failures.
pub fn poll_pull_requests_with_hooks<F, E, W, S>(
    forge: &F,
    targets: &[WatchTarget],
    options: WatchOptions,
    retry_policy: RetryPolicy,
    on_event: E,
    on_warning: W,
    mut sleep: S,
) -> Result<WatchOutcome, ForgeError>
where
    F: Forge,
    E: FnMut(&WatchTarget, &WatchEvent),
    W: FnMut(&str),
    S: FnMut(Duration),
{
    let elapsed = std::cell::Cell::new(Duration::ZERO);
    poll_pull_requests_with_clock(
        forge,
        targets,
        options,
        retry_policy,
        on_event,
        on_warning,
        |delay| {
            elapsed.set(elapsed.get().saturating_add(delay));
            sleep(delay);
        },
        || elapsed.get(),
    )
}

/// Polls one or more pull requests with injectable retry policy, warning sink,
/// sleep hook, and elapsed-time clock.
///
/// # Errors
///
/// Returns [`ForgeError`] on permanent read failure or after exceeding
/// `retry_policy.max_consecutive_errors` consecutive transient failures.
#[allow(clippy::too_many_arguments)]
pub fn poll_pull_requests_with_clock<F, E, W, S, C>(
    forge: &F,
    targets: &[WatchTarget],
    options: WatchOptions,
    retry_policy: RetryPolicy,
    mut on_event: E,
    mut on_warning: W,
    mut sleep: S,
    mut elapsed: C,
) -> Result<WatchOutcome, ForgeError>
where
    F: Forge,
    E: FnMut(&WatchTarget, &WatchEvent),
    W: FnMut(&str),
    S: FnMut(Duration),
    C: FnMut() -> Duration,
{
    if targets.is_empty() {
        return Ok(WatchOutcome {
            snapshots: BTreeMap::new(),
            stop_reason: WatchStopReason::AllTerminal,
        });
    }
    if options.max_polls == Some(0) {
        return Ok(WatchOutcome {
            snapshots: BTreeMap::new(),
            stop_reason: WatchStopReason::TimedOut,
        });
    }

    let timeout = options.timeout_secs.map(Duration::from_secs);
    let mut seen = BTreeSet::new();
    let mut active: Vec<WatchTarget> = targets
        .iter()
        .filter(|target| seen.insert((*target).clone()))
        .cloned()
        .collect();
    let mut snapshots: BTreeMap<WatchTarget, WatchSnapshot> = BTreeMap::new();
    let mut consecutive_errors: usize = 0;
    let mut poll_index: usize = 0;

    loop {
        if let Some(limit) = options.max_polls
            && poll_index >= limit
        {
            return Ok(WatchOutcome {
                snapshots,
                stop_reason: WatchStopReason::TimedOut,
            });
        }
        if let Some(limit) = timeout
            && elapsed() >= limit
        {
            return Ok(WatchOutcome {
                snapshots,
                stop_reason: WatchStopReason::TimedOut,
            });
        }

        if poll_index > 0 && options.interval_secs > 0 {
            let requested = Duration::from_secs(options.interval_secs);
            if !sleep_within_timeout(requested, timeout, &mut sleep, &mut elapsed) {
                return Ok(WatchOutcome {
                    snapshots,
                    stop_reason: WatchStopReason::TimedOut,
                });
            }
        }

        let mut emitted_any = false;
        let mut still_active = Vec::with_capacity(active.len());

        for target in active {
            let fetched = fetch_with_retry(
                forge,
                &target,
                retry_policy,
                options.verbose,
                timeout,
                &mut consecutive_errors,
                &mut on_warning,
                &mut sleep,
                &mut elapsed,
            )?;
            let Some(pr) = fetched else {
                return Ok(WatchOutcome {
                    snapshots,
                    stop_reason: WatchStopReason::TimedOut,
                });
            };
            let raw_next = WatchSnapshot::from_pr(&pr);
            let prev = snapshots.get(&target);
            let quiet = poll_index == 0 && (options.quiet_initial || options.exit_on_event);
            let events = diff_snapshots(prev, &raw_next, quiet);

            if !events.is_empty() {
                emitted_any = true;
                for event in &events {
                    on_event(&target, event);
                }
            }

            let next = raw_next.with_previous(prev);
            let terminal = is_terminal_state(next.state);
            snapshots.insert(target.clone(), next);
            if !terminal {
                still_active.push(target);
            }
        }

        active = still_active;
        poll_index += 1;

        if active.is_empty() {
            return Ok(WatchOutcome {
                snapshots,
                stop_reason: WatchStopReason::AllTerminal,
            });
        }
        if options.exit_on_event && emitted_any {
            return Ok(WatchOutcome {
                snapshots,
                stop_reason: WatchStopReason::EventEmitted,
            });
        }
    }
}

fn sleep_within_timeout<S, C>(
    requested: Duration,
    timeout: Option<Duration>,
    sleep: &mut S,
    elapsed: &mut C,
) -> bool
where
    S: FnMut(Duration),
    C: FnMut() -> Duration,
{
    if let Some(limit) = timeout {
        let remaining = limit.saturating_sub(elapsed());
        if remaining.is_zero() {
            return false;
        }
        let actual = requested.min(remaining);
        if !actual.is_zero() {
            sleep(actual);
        }
        elapsed() < limit
    } else {
        if !requested.is_zero() {
            sleep(requested);
        }
        true
    }
}

#[allow(clippy::too_many_arguments)]
fn fetch_with_retry<F, W, S, C>(
    forge: &F,
    target: &WatchTarget,
    retry_policy: RetryPolicy,
    verbose: bool,
    timeout: Option<Duration>,
    consecutive_errors: &mut usize,
    on_warning: &mut W,
    sleep: &mut S,
    elapsed: &mut C,
) -> Result<Option<PullRequest>, ForgeError>
where
    F: Forge,
    W: FnMut(&str),
    S: FnMut(Duration),
    C: FnMut() -> Duration,
{
    loop {
        match forge.get_pull_request(&target.repo, target.number) {
            Ok(pr) => {
                *consecutive_errors = 0;
                return Ok(Some(pr));
            }
            Err(err) => {
                if !err.is_transient() {
                    return Err(err);
                }
                *consecutive_errors += 1;
                if *consecutive_errors > retry_policy.max_consecutive_errors {
                    return Err(err);
                }
                let delay = retry_policy.backoff_delay(*consecutive_errors);
                let warning = format_transient_error_warning(
                    target,
                    *consecutive_errors,
                    retry_policy.max_consecutive_errors,
                    delay,
                    &err,
                    verbose,
                );
                on_warning(&warning);
                if !sleep_within_timeout(delay, timeout, sleep, elapsed) {
                    return Ok(None);
                }
            }
        }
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
        max_polls: Some(max_polls.max(1)),
        interval_secs,
        timeout_secs: None,
        verbose: false,
    };
    let mut outcome = poll_pull_requests(
        forge,
        std::slice::from_ref(&target),
        options,
        |_target, event| on_event(event),
    )?;
    outcome
        .snapshots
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
        CheckRun, CreatePullRequest, IssueComment, MergeableState, ReviewThread, UpdatePullRequest,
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

        fn has_pull_request_history(&self, _repo: &RepoId) -> Result<bool, ForgeError> {
            Ok(false)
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

        fn set_pull_request_draft(
            &mut self,
            _repo: &RepoId,
            _number: PrNumber,
            _is_draft: bool,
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

    #[derive(Debug, Deserialize)]
    struct WatchEventsFixtures {
        scenarios: Vec<WatchScenarioFixture>,
        format_cases: Vec<FormatCaseFixture>,
    }

    #[derive(Debug, Deserialize)]
    struct WatchScenarioFixture {
        name: String,
        #[serde(default)]
        quiet_initial: bool,
        polls: Vec<PollFixture>,
        #[serde(default)]
        expected_events: Vec<WatchEvent>,
        #[serde(default)]
        expected_lines: Vec<String>,
    }

    #[derive(Debug, Deserialize)]
    struct PollFixture {
        #[serde(default = "default_open_state")]
        state: PullRequestState,
        #[serde(default)]
        is_draft: bool,
        #[serde(default = "default_head_sha")]
        head_sha: String,
        #[serde(default = "default_base_ref")]
        base_ref: String,
        #[serde(default = "default_mergeable_state")]
        mergeable: MergeableState,
        #[serde(default)]
        review_decision: Option<ReviewDecision>,
        #[serde(default)]
        checks: Vec<CheckFixture>,
        #[serde(default)]
        comments: Vec<CommentFixture>,
        #[serde(default)]
        review_threads: Vec<ReviewThread>,
    }

    #[derive(Debug, Deserialize)]
    struct CheckFixture {
        name: String,
        conclusion: CheckConclusion,
    }

    #[derive(Debug, Deserialize)]
    struct CommentFixture {
        id: u64,
        author: String,
        body: String,
    }

    #[derive(Debug, Deserialize)]
    struct FormatCaseFixture {
        event: WatchEvent,
        line: String,
        tag: String,
        #[serde(default)]
        omitted_json_fields: Vec<String>,
    }

    const fn default_open_state() -> PullRequestState {
        PullRequestState::Open
    }

    fn default_head_sha() -> String {
        "abc1234".to_owned()
    }

    fn default_base_ref() -> String {
        "main".to_owned()
    }

    const fn default_mergeable_state() -> MergeableState {
        MergeableState::Mergeable
    }

    impl PollFixture {
        fn into_pr(self, target: &WatchTarget) -> PullRequest {
            PullRequest {
                repo: target.repo.clone(),
                number: target.number,
                title: format!("PR {}", target.number.get()),
                body: String::new(),
                state: self.state,
                is_draft: self.is_draft,
                head_ref: "feature".to_owned(),
                head_sha: self.head_sha,
                base_ref: self.base_ref,
                mergeable: self.mergeable,
                review_decision: self.review_decision,
                html_url: format!(
                    "https://github.com/{}/pull/{}",
                    target.repo,
                    target.number.get()
                ),
                checks: self
                    .checks
                    .into_iter()
                    .map(|check| CheckRun {
                        name: check.name,
                        conclusion: check.conclusion,
                        details_url: None,
                    })
                    .collect(),
                comments: self
                    .comments
                    .into_iter()
                    .map(|comment| IssueComment {
                        id: comment.id,
                        author: comment.author,
                        body: comment.body,
                        created_at: jiff::Timestamp::UNIX_EPOCH,
                    })
                    .collect(),
                review_threads: self.review_threads,
            }
        }
    }

    fn load_watch_event_fixtures() -> Result<WatchEventsFixtures, serde_yaml_ng::Error> {
        serde_yaml_ng::from_str(include_str!("../../tests/fixtures/watch-events.yaml"))
    }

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
        let outcome = poll_pull_requests(
            &forge,
            &[pr_a.clone(), pr_b.clone()],
            WatchOptions {
                quiet_initial: true,
                exit_on_event: false,
                max_polls: Some(10),
                interval_secs: 0,
                timeout_secs: None,
                verbose: false,
            },
            |target, event| emitted.push((target.clone(), event.clone())),
        )?;
        assert_eq!(outcome.stop_reason, WatchStopReason::AllTerminal);
        assert_eq!(outcome.exit_code(), 0);
        let snapshots = outcome.snapshots;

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
        let outcome = poll_pull_requests(
            &forge,
            &[pr_a.clone(), pr_b.clone()],
            WatchOptions {
                quiet_initial: true,
                exit_on_event: true,
                max_polls: Some(10),
                interval_secs: 0,
                timeout_secs: None,
                verbose: false,
            },
            |target, event| emitted.push((target.clone(), event.clone())),
        )?;
        assert_eq!(outcome.stop_reason, WatchStopReason::EventEmitted);
        assert_eq!(outcome.exit_code(), 0);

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
        let outcome = poll_pull_requests(
            &forge,
            &[pr_a.clone(), pr_b],
            WatchOptions {
                quiet_initial: true,
                exit_on_event: true,
                max_polls: Some(10),
                interval_secs: 0,
                timeout_secs: None,
                verbose: false,
            },
            |target, event| emitted.push((target.clone(), event.clone())),
        )?;
        assert_eq!(outcome.stop_reason, WatchStopReason::EventEmitted);
        assert_eq!(outcome.exit_code(), 0);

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
        let outcome_open = poll_pull_requests(
            &forge_open,
            std::slice::from_ref(&pr_open),
            WatchOptions {
                quiet_initial: false,
                exit_on_event: true,
                max_polls: Some(10),
                interval_secs: 0,
                timeout_secs: None,
                verbose: false,
            },
            |target, event| emitted_open.push((target.clone(), event.clone())),
        )?;
        assert_eq!(outcome_open.stop_reason, WatchStopReason::EventEmitted);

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
            let outcome_done = poll_pull_requests(
                &forge_done,
                std::slice::from_ref(&pr_done),
                WatchOptions {
                    quiet_initial: false,
                    exit_on_event: true,
                    max_polls: Some(10),
                    interval_secs: 0,
                    timeout_secs: None,
                    verbose: false,
                },
                |target, event| emitted_done.push((target.clone(), event.clone())),
            )?;
            assert_eq!(outcome_done.stop_reason, WatchStopReason::AllTerminal);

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

    struct FaultyForge {
        outcomes: RefCell<VecDeque<Result<PullRequest, ForgeError>>>,
        calls: RefCell<usize>,
    }

    impl FaultyForge {
        fn new(outcomes: Vec<Result<PullRequest, ForgeError>>) -> Self {
            Self {
                outcomes: RefCell::new(VecDeque::from(outcomes)),
                calls: RefCell::new(0),
            }
        }

        fn call_count(&self) -> usize {
            *self.calls.borrow()
        }
    }

    impl Forge for FaultyForge {
        fn get_pull_request(
            &self,
            repo: &RepoId,
            number: PrNumber,
        ) -> Result<PullRequest, ForgeError> {
            *self.calls.borrow_mut() += 1;
            self.outcomes.borrow_mut().pop_front().unwrap_or_else(|| {
                Err(ForgeError::NotFound {
                    repo: repo.clone(),
                    number,
                })
            })
        }

        fn list_open_pull_requests(&self, _repo: &RepoId) -> Result<Vec<PullRequest>, ForgeError> {
            Ok(Vec::new())
        }

        fn has_pull_request_history(&self, _repo: &RepoId) -> Result<bool, ForgeError> {
            Ok(false)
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

        fn set_pull_request_draft(
            &mut self,
            _repo: &RepoId,
            _number: PrNumber,
            _is_draft: bool,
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

    #[test]
    fn retry_policy_backoff_delay_is_exponential_and_bounded() {
        let policy = RetryPolicy {
            max_consecutive_errors: 5,
            initial_backoff_secs: 2,
            max_backoff_secs: 10,
        };
        assert_eq!(policy.backoff_delay(1), Duration::from_secs(2));
        assert_eq!(policy.backoff_delay(2), Duration::from_secs(4));
        assert_eq!(policy.backoff_delay(3), Duration::from_secs(8));
        assert_eq!(policy.backoff_delay(4), Duration::from_secs(10));
        assert_eq!(policy.backoff_delay(100), Duration::from_secs(10));

        let zero = RetryPolicy {
            max_consecutive_errors: 3,
            initial_backoff_secs: 0,
            max_backoff_secs: 10,
        };
        assert_eq!(zero.backoff_delay(1), Duration::ZERO);
    }

    #[test]
    fn poll_recovers_from_transient_graphql_error_with_warning_and_backoff() -> TestResult {
        let target = parse_watch_target("octocat/alpha#12", None)?;
        let forge = FaultyForge::new(vec![
            Ok(make_pr(
                &target,
                PullRequestState::Open,
                CheckConclusion::Pending,
            )),
            Err(ForgeError::GraphQl(
                "A query attribute must be specified and must be a string.".to_owned(),
            )),
            Err(ForgeError::Api("HTTP 502: Bad Gateway".to_owned())),
            Ok(make_pr(
                &target,
                PullRequestState::Merged,
                CheckConclusion::Success,
            )),
        ]);

        let mut events = Vec::new();
        let mut warnings = Vec::new();
        let mut sleeps = Vec::new();

        let outcome = poll_pull_requests_with_hooks(
            &forge,
            std::slice::from_ref(&target),
            WatchOptions {
                quiet_initial: true,
                exit_on_event: false,
                max_polls: Some(5),
                interval_secs: 30,
                timeout_secs: None,
                verbose: false,
            },
            RetryPolicy {
                max_consecutive_errors: 3,
                initial_backoff_secs: 1,
                max_backoff_secs: 10,
            },
            |_target, event| events.push(event.clone()),
            |warning| warnings.push(warning.to_owned()),
            |delay| sleeps.push(delay),
        )?;
        let snapshots = outcome.snapshots;

        assert_eq!(forge.call_count(), 4);
        assert_eq!(
            snapshots.get(&target).map(|snapshot| snapshot.state),
            Some(PullRequestState::Merged)
        );
        assert_eq!(
            events,
            vec![
                WatchEvent::StateChanged {
                    state: PullRequestState::Merged,
                    is_draft: false,
                },
                WatchEvent::CheckChanged {
                    name: "crate-tests".to_owned(),
                    conclusion: CheckConclusion::Success,
                },
            ]
        );
        // 30s between poll 0 and poll 1, then 1s and 2s exponential backoff retries.
        assert_eq!(
            sleeps,
            vec![
                Duration::from_secs(30),
                Duration::from_secs(1),
                Duration::from_secs(2),
            ]
        );
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("octocat/alpha#12"));
        assert!(warnings[0].contains("retry 1/3 in 1s"));
        assert!(warnings[0].contains("A query attribute must be specified and must be a string."));
        assert!(warnings[1].contains("retry 2/3 in 2s"));
        assert!(warnings[1].contains("HTTP 502: Bad Gateway"));
        Ok(())
    }

    #[test]
    fn poll_resets_consecutive_error_count_after_success() -> TestResult {
        let target = parse_watch_target("octocat/alpha#15", None)?;
        let forge = FaultyForge::new(vec![
            Err(ForgeError::GraphQl(
                "A query attribute must be specified and must be a string.".to_owned(),
            )),
            Ok(make_pr(
                &target,
                PullRequestState::Open,
                CheckConclusion::Pending,
            )),
            Err(ForgeError::GraphQl(
                "Something went wrong while executing your query.".to_owned(),
            )),
            Ok(make_pr(
                &target,
                PullRequestState::Merged,
                CheckConclusion::Success,
            )),
        ]);

        let mut events = Vec::new();
        let mut warnings = Vec::new();
        let mut sleeps = Vec::new();

        let outcome = poll_pull_requests_with_hooks(
            &forge,
            std::slice::from_ref(&target),
            WatchOptions {
                quiet_initial: true,
                exit_on_event: true,
                max_polls: Some(5),
                interval_secs: 0,
                timeout_secs: None,
                verbose: false,
            },
            RetryPolicy {
                max_consecutive_errors: 1,
                initial_backoff_secs: 2,
                max_backoff_secs: 10,
            },
            |_target, event| events.push(event.clone()),
            |warning| warnings.push(warning.to_owned()),
            |delay| sleeps.push(delay),
        )?;
        let snapshots = outcome.snapshots;

        assert_eq!(forge.call_count(), 4);
        assert_eq!(
            snapshots.get(&target).map(|snapshot| snapshot.state),
            Some(PullRequestState::Merged)
        );
        // Initial poll was quiet even after retrying, so only the subsequent merge emits.
        assert_eq!(
            events,
            vec![
                WatchEvent::StateChanged {
                    state: PullRequestState::Merged,
                    is_draft: false,
                },
                WatchEvent::CheckChanged {
                    name: "crate-tests".to_owned(),
                    conclusion: CheckConclusion::Success,
                },
            ]
        );
        // Both retries used initial backoff (2s) because the counter reset after poll 0 succeeded.
        assert_eq!(sleeps, vec![Duration::from_secs(2), Duration::from_secs(2)]);
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("retry 1/1 in 2s"));
        assert!(warnings[1].contains("retry 1/1 in 2s"));
        Ok(())
    }

    #[test]
    fn poll_fails_after_exceeding_max_consecutive_transient_errors() -> TestResult {
        let target = parse_watch_target("octocat/alpha#18", None)?;
        let forge = FaultyForge::new(vec![
            Err(ForgeError::GraphQl(
                "A query attribute must be specified and must be a string.".to_owned(),
            )),
            Err(ForgeError::GraphQl(
                "A query attribute must be specified and must be a string.".to_owned(),
            )),
            Err(ForgeError::GraphQl(
                "A query attribute must be specified and must be a string.".to_owned(),
            )),
            Err(ForgeError::GraphQl(
                "A query attribute must be specified and must be a string.".to_owned(),
            )),
        ]);

        let mut warnings = Vec::new();
        let mut sleeps = Vec::new();

        let result = poll_pull_requests_with_hooks(
            &forge,
            std::slice::from_ref(&target),
            WatchOptions {
                quiet_initial: true,
                exit_on_event: false,
                max_polls: Some(5),
                interval_secs: 0,
                timeout_secs: None,
                verbose: false,
            },
            RetryPolicy {
                max_consecutive_errors: 3,
                initial_backoff_secs: 1,
                max_backoff_secs: 3,
            },
            |_target, _event| {},
            |warning| warnings.push(warning.to_owned()),
            |delay| sleeps.push(delay),
        );

        assert!(matches!(result, Err(ForgeError::GraphQl(_))));
        // 1 initial attempt + 3 retries = 4 total calls.
        assert_eq!(forge.call_count(), 4);
        assert_eq!(warnings.len(), 3);
        assert_eq!(
            sleeps,
            vec![
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(3),
            ]
        );
        Ok(())
    }

    #[test]
    fn poll_fails_fast_on_permanent_auth_and_not_found_errors() -> TestResult {
        let target = parse_watch_target("octocat/alpha#21", None)?;
        let permanent_errors = [
            ForgeError::Auth("HTTP 401: Bad credentials".to_owned()),
            ForgeError::NotFound {
                repo: target.repo.clone(),
                number: target.number,
            },
            ForgeError::GraphQl(
                "Could not resolve to a PullRequest with the number of 21.".to_owned(),
            ),
        ];

        for err in permanent_errors {
            let forge = FaultyForge::new(vec![Err(err)]);
            let mut warnings = Vec::new();
            let mut sleeps = Vec::new();

            let result = poll_pull_requests_with_hooks(
                &forge,
                std::slice::from_ref(&target),
                WatchOptions {
                    quiet_initial: true,
                    exit_on_event: false,
                    max_polls: Some(5),
                    interval_secs: 0,
                    timeout_secs: None,
                    verbose: false,
                },
                RetryPolicy::default(),
                |_target, _event| {},
                |warning| warnings.push(warning.to_owned()),
                |delay| sleeps.push(delay),
            );

            assert!(result.is_err());
            assert_eq!(forge.call_count(), 1);
            assert!(warnings.is_empty());
            assert!(sleeps.is_empty());
        }
        Ok(())
    }

    #[test]
    fn transient_poll_warning_is_single_line_by_default_and_full_when_verbose() -> TestResult {
        let target = parse_watch_target("octocat/alpha#42", None)?;
        let raw_octocrab = concat!(
            "Http Error: error sending request for url (https://api.github.com/graphql)\n",
            "Backtrace:\n",
            "   0: octocrab::error::HttpSnafu::build\n",
            "             at /nix/store/src/octocrab/src/error.rs:123\n",
            "   1: tokio::runtime::park::CachedParkThread::block_on\n",
        );

        let forge_quiet = FaultyForge::new(vec![
            Err(ForgeError::Api(raw_octocrab.to_owned())),
            Ok(make_pr(
                &target,
                PullRequestState::Merged,
                CheckConclusion::Success,
            )),
        ]);
        let mut quiet_warnings = Vec::new();
        let quiet_outcome = poll_pull_requests_with_hooks(
            &forge_quiet,
            std::slice::from_ref(&target),
            WatchOptions {
                quiet_initial: true,
                exit_on_event: false,
                max_polls: Some(5),
                interval_secs: 0,
                timeout_secs: None,
                verbose: false,
            },
            RetryPolicy {
                max_consecutive_errors: 2,
                initial_backoff_secs: 1,
                max_backoff_secs: 5,
            },
            |_target, _event| {},
            |warning| quiet_warnings.push(warning.to_owned()),
            |_delay| {},
        )?;
        assert_eq!(quiet_outcome.stop_reason, WatchStopReason::AllTerminal);
        assert_eq!(quiet_warnings.len(), 1);
        assert!(
            !quiet_warnings[0].contains('\n'),
            "default warning must be a single line, got: {:?}",
            quiet_warnings[0]
        );
        assert!(quiet_warnings[0].contains("Http Error: error sending request"));
        assert!(!quiet_warnings[0].contains("Backtrace:"));
        assert!(!quiet_warnings[0].contains("HttpSnafu::build"));

        let forge_verbose = FaultyForge::new(vec![
            Err(ForgeError::Api(raw_octocrab.to_owned())),
            Ok(make_pr(
                &target,
                PullRequestState::Merged,
                CheckConclusion::Success,
            )),
        ]);
        let mut verbose_warnings = Vec::new();
        let verbose_outcome = poll_pull_requests_with_hooks(
            &forge_verbose,
            std::slice::from_ref(&target),
            WatchOptions {
                quiet_initial: true,
                exit_on_event: false,
                max_polls: Some(5),
                interval_secs: 0,
                timeout_secs: None,
                verbose: true,
            },
            RetryPolicy {
                max_consecutive_errors: 2,
                initial_backoff_secs: 1,
                max_backoff_secs: 5,
            },
            |_target, _event| {},
            |warning| verbose_warnings.push(warning.to_owned()),
            |_delay| {},
        )?;
        assert_eq!(verbose_outcome.stop_reason, WatchStopReason::AllTerminal);
        assert_eq!(verbose_warnings.len(), 1);
        assert!(verbose_warnings[0].contains("Backtrace:"));
        assert!(verbose_warnings[0].contains("HttpSnafu::build"));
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

    #[test]
    fn poll_returns_timeout_exit_code_124_when_max_polls_or_timeout_expires() -> TestResult {
        let target = parse_watch_target("octocat/alpha#77", None)?;

        // Case 1: max_polls exhausted while PR stays Open -> exit code 124.
        let forge_max_polls = SequenceForge::new([(
            target.clone(),
            vec![make_pr(
                &target,
                PullRequestState::Open,
                CheckConclusion::Pending,
            )],
        )]);
        let max_polls_outcome = poll_pull_requests_with_hooks(
            &forge_max_polls,
            std::slice::from_ref(&target),
            WatchOptions {
                quiet_initial: true,
                exit_on_event: false,
                max_polls: Some(3),
                interval_secs: 10,
                timeout_secs: None,
                verbose: false,
            },
            RetryPolicy::default(),
            |_target, _event| {},
            |_warning| {},
            |_delay| {},
        )?;
        assert_eq!(max_polls_outcome.stop_reason, WatchStopReason::TimedOut);
        assert_eq!(max_polls_outcome.exit_code(), WATCH_TIMEOUT_EXIT_CODE);
        assert_eq!(WATCH_TIMEOUT_EXIT_CODE, 124);
        assert_eq!(forge_max_polls.polled_targets().len(), 3);

        // Case 2: wall-clock timeout expires before PR reaches terminal state -> exit code 124.
        let forge_timeout = SequenceForge::new([(
            target.clone(),
            vec![make_pr(
                &target,
                PullRequestState::Open,
                CheckConclusion::Pending,
            )],
        )]);
        let mut sleeps = Vec::new();
        let timeout_outcome = poll_pull_requests_with_hooks(
            &forge_timeout,
            std::slice::from_ref(&target),
            WatchOptions {
                quiet_initial: true,
                exit_on_event: false,
                max_polls: None,
                interval_secs: 30,
                timeout_secs: Some(45),
                verbose: false,
            },
            RetryPolicy::default(),
            |_target, _event| {},
            |_warning| {},
            |delay| sleeps.push(delay),
        )?;
        assert_eq!(timeout_outcome.stop_reason, WatchStopReason::TimedOut);
        assert_eq!(timeout_outcome.exit_code(), 124);
        // Poll 0 at t=0, sleep 30s -> Poll 1 at t=30, sleep capped to remaining 15s -> timeout at t=45.
        assert_eq!(forge_timeout.polled_targets().len(), 2);
        assert_eq!(
            sleeps,
            vec![Duration::from_secs(30), Duration::from_secs(15)]
        );
        Ok(())
    }

    #[test]
    fn unbounded_wait_polls_beyond_default_limit_until_terminal() -> TestResult {
        let target = parse_watch_target("octocat/alpha#88", None)?;
        let mut states: Vec<PullRequest> = (0..75)
            .map(|_| make_pr(&target, PullRequestState::Open, CheckConclusion::Pending))
            .collect();
        states.push(make_pr(
            &target,
            PullRequestState::Merged,
            CheckConclusion::Success,
        ));
        let forge = SequenceForge::new([(target.clone(), states)]);

        let outcome = poll_pull_requests_with_hooks(
            &forge,
            std::slice::from_ref(&target),
            WatchOptions {
                quiet_initial: true,
                exit_on_event: false,
                max_polls: None,
                interval_secs: 1,
                timeout_secs: None,
                verbose: false,
            },
            RetryPolicy::default(),
            |_target, _event| {},
            |_warning| {},
            |_delay| {},
        )?;

        assert_eq!(outcome.stop_reason, WatchStopReason::AllTerminal);
        assert_eq!(outcome.exit_code(), 0);
        assert_eq!(forge.polled_targets().len(), 76);
        Ok(())
    }
}
