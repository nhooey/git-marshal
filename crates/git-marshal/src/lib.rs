#![forbid(unsafe_code)]

//! Pull request sync, drift check, optimistic-concurrency body edit, and
//! PreToolUse write guard.

pub mod activity;
pub mod body;
pub mod cli;
pub mod close;
pub mod git;
pub mod prepare_commit_msg;
pub mod rewrite;
pub mod stack;
pub mod status;
pub mod sync;
pub mod watch;
