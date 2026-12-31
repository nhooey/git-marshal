//! Multi-repository merge-train planner, gate evaluator, combined tester,
//! conflict work-file emitter, resumable JSONL journal, and landing executor.

pub mod executor;
pub mod journal;
pub mod plan;
pub mod progress_sidecar;
pub mod test_runner;
