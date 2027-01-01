//! Multi-PR polling engine with injectable clock/sleep hooks, `--quiet-initial`,
//! `--exit-on-event`, and bounded `--max-polls` / `--timeout` handling.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use git_marshal_core::forge::{Forge, ForgeError, RepoId};
use git_marshal_core::stack::PrNumber;

use super::events::{WatchEvent, diff_snapshots};
use super::retry::{RetryPolicy, fetch_with_retry, sleep_within_timeout};
use super::state::{WatchSnapshot, WatchTarget, is_terminal_state};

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

#[cfg(test)]
mod tests {
    use git_marshal_core::forge::{CheckConclusion, PullRequest, PullRequestState};

    use super::*;
    use crate::watch::state::parse_watch_target;
    use crate::watch::test_support::{SequenceForge, TestResult, make_pr};

    fn poll_quiet_exit_on_event(
        forge: &SequenceForge,
        targets: &[WatchTarget],
    ) -> Result<(WatchOutcome, Vec<(WatchTarget, WatchEvent)>), ForgeError> {
        let mut emitted = Vec::new();
        let outcome = poll_pull_requests(
            forge,
            targets,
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
        Ok((outcome, emitted))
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

        let (outcome, emitted) = poll_quiet_exit_on_event(&forge, &[pr_a.clone(), pr_b.clone()])?;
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

        let (outcome, emitted) = poll_quiet_exit_on_event(&forge, &[pr_a.clone(), pr_b])?;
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
