#![forbid(unsafe_code)]

//! Multi-repository merge-train planner, gate evaluator, conflict work-file
//! emitter, and resumable JSONL journal.

pub mod cli;
pub mod executor;
pub mod journal;
pub mod plan;
pub mod test_runner;
