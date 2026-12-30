#![forbid(unsafe_code)]

//! Pull request sync, drift check, optimistic-concurrency body edit,
//! PreToolUse write guard, single-commit stack restacking, and multi-repository
//! merge-train tooling.

pub mod activity;
pub mod body;
pub mod cli;
pub mod close;
pub mod git;
pub mod guard;
pub mod merge;
pub mod prepare_commit_msg;
pub mod privacy;
pub mod resource_gate;
pub mod rewrite;
pub mod stack;
pub mod status;
pub mod sync;
pub mod watch;
