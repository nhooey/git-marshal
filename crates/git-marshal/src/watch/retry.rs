//! Bounded exponential backoff retry policy, timeout-bounded sleeping, and
//! transient forge-fetch retry handling.

use std::time::Duration;

use git_marshal_core::forge::{Forge, ForgeError, PullRequest};

use super::format::format_transient_error_warning;
use super::state::WatchTarget;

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

pub(super) fn sleep_within_timeout<S, C>(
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
pub(super) fn fetch_with_retry<F, W, S, C>(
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

#[cfg(test)]
mod tests {
    use git_marshal_core::forge::{CheckConclusion, PullRequestState};

    use super::*;
    use crate::watch::events::WatchEvent;
    use crate::watch::poll::{
        WatchOptions, WatchOutcome, WatchStopReason, poll_pull_requests_with_hooks,
    };
    use crate::watch::state::parse_watch_target;
    use crate::watch::test_support::{SequenceForge, TestResult, make_pr};

    struct RecordedWatchRun {
        outcome: WatchOutcome,
        events: Vec<WatchEvent>,
        warnings: Vec<String>,
        sleeps: Vec<Duration>,
    }

    fn run_faulty_watch(
        forge: &SequenceForge,
        target: &WatchTarget,
        options: WatchOptions,
        retry_policy: RetryPolicy,
    ) -> Result<RecordedWatchRun, ForgeError> {
        let mut events = Vec::new();
        let mut warnings = Vec::new();
        let mut sleeps = Vec::new();
        let outcome = poll_pull_requests_with_hooks(
            forge,
            std::slice::from_ref(target),
            options,
            retry_policy,
            |_target, event| events.push(event.clone()),
            |warning| warnings.push(warning.to_owned()),
            |delay| sleeps.push(delay),
        )?;
        Ok(RecordedWatchRun {
            outcome,
            events,
            warnings,
            sleeps,
        })
    }

    fn assert_recovered_merge(run: &RecordedWatchRun, target: &WatchTarget) {
        assert_eq!(
            run.outcome
                .snapshots
                .get(target)
                .map(|snapshot| snapshot.state),
            Some(PullRequestState::Merged)
        );
        assert_eq!(
            run.events,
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
        let forge = SequenceForge::faulty(vec![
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

        let run = run_faulty_watch(
            &forge,
            &target,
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
        )?;
        assert_eq!(forge.call_count(), 4);
        assert_recovered_merge(&run, &target);
        // 30s between poll 0 and poll 1, then 1s and 2s exponential backoff retries.
        assert_eq!(
            run.sleeps,
            vec![
                Duration::from_secs(30),
                Duration::from_secs(1),
                Duration::from_secs(2),
            ]
        );
        assert_eq!(run.warnings.len(), 2);
        assert!(run.warnings[0].contains("octocat/alpha#12"));
        assert!(run.warnings[0].contains("retry 1/3 in 1s"));
        assert!(
            run.warnings[0].contains("A query attribute must be specified and must be a string.")
        );
        assert!(run.warnings[1].contains("retry 2/3 in 2s"));
        assert!(run.warnings[1].contains("HTTP 502: Bad Gateway"));
        Ok(())
    }

    #[test]
    fn poll_resets_consecutive_error_count_after_success() -> TestResult {
        let target = parse_watch_target("octocat/alpha#15", None)?;
        let forge = SequenceForge::faulty(vec![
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

        let run = run_faulty_watch(
            &forge,
            &target,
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
        )?;
        assert_eq!(forge.call_count(), 4);
        // Initial poll was quiet even after retrying, so only the subsequent merge emits.
        assert_recovered_merge(&run, &target);
        // Both retries used initial backoff (2s) because the counter reset after poll 0 succeeded.
        assert_eq!(
            run.sleeps,
            vec![Duration::from_secs(2), Duration::from_secs(2)]
        );
        assert_eq!(run.warnings.len(), 2);
        assert!(run.warnings[0].contains("retry 1/1 in 2s"));
        assert!(run.warnings[1].contains("retry 1/1 in 2s"));
        Ok(())
    }

    #[test]
    fn poll_fails_after_exceeding_max_consecutive_transient_errors() -> TestResult {
        let target = parse_watch_target("octocat/alpha#18", None)?;
        let forge = SequenceForge::faulty(vec![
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
            let forge = SequenceForge::faulty(vec![Err(err)]);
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

        let forge_quiet = SequenceForge::faulty(vec![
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

        let forge_verbose = SequenceForge::faulty(vec![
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
}
