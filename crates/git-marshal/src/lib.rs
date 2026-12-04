#![forbid(unsafe_code)]

//! Pull request sync, drift check, optimistic-concurrency body edit, and
//! PreToolUse write guard.

pub mod body;
pub mod cli;
pub mod close;
pub mod git;
pub mod rewrite;
pub mod sync;
