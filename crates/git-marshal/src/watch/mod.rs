//! Pull request state watcher (`git-marshal watch`) with deterministic diff
//! emission, multi-PR set polling, `--quiet-initial`, and `--exit-on-event`
//! support for re-armed monitors.

mod events;
mod format;
mod poll;
mod retry;
mod state;
#[cfg(test)]
mod test_support;

pub use events::{WatchEvent, diff_snapshots};
pub use format::{
    format_event_line, format_targeted_event_line, format_transient_error_warning,
    summarize_error_single_line,
};
pub use poll::{
    WATCH_TIMEOUT_EXIT_CODE, WatchOptions, WatchOutcome, WatchStopReason, poll_pull_request,
    poll_pull_requests, poll_pull_requests_with_clock, poll_pull_requests_with_hooks,
};
pub use retry::RetryPolicy;
pub use state::{
    ReviewThreadSnapshot, WatchSnapshot, WatchTarget, WatchTargetError, is_terminal_state,
    parse_watch_target, parse_watch_targets,
};
