//! Commit-mirrored pull request rendering, drift checking, and syncing.

pub mod fold;
pub mod footer;
pub mod plan;
pub mod policy;

mod orchestrate;
mod reconcile;
mod remote;
mod render;
#[cfg(test)]
mod test_support;

pub use orchestrate::{SyncOutcome, SyncRequest, sync_pull_request, sync_pull_request_with_remote};
pub use reconcile::{CheckOutcome, CheckRequest, check_pull_request};
pub use remote::{
    AssumeRemotePushed, DraftAction, GitRemoteBranchEdge, RemoteBranchEdge, SyncError,
    verify_checks_green,
};
pub use render::{AttributionPolicy, RenderOptions, render_commits};
