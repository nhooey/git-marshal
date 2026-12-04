//! Pure declarative stack plan model, resumable journal state, and Markdown
//! status report generator.

use std::collections::BTreeMap;

use git_marshal_core::stack::{Layer, LayerId, PrNumber, StackError, StackGraph};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

/// Canonical exit code returned by `git-marshal stack build` on any
/// recoverable stop.
pub const RECOVERABLE_STOP_EXIT_CODE: i32 = 10;

/// One layer in a declarative stack plan file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedLayer {
    pub id: String,
    pub branch: String,
    #[serde(default)]
    pub pr_number: Option<u64>,
    /// Git revision or branch holding the layer's source commit.
    pub source_ref: String,
    /// Optional command to regenerate this layer instead of cherry-picking.
    #[serde(default)]
    pub regenerate: Option<String>,
    /// Optional human-readable title for status reporting.
    #[serde(default)]
    pub title: Option<String>,
}

/// Declarative stack plan file consumed by `stack build`, `publish`, and
/// `status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackPlanFile {
    pub base_branch: String,
    pub layers: Vec<PlannedLayer>,
}

/// Recoverable stop reasons that pause `stack build` with exit code `10`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StopReason {
    Conflict,
    Empty,
    SeveralCommits,
    MergeHead,
    Regenerate,
    Lock,
    Restore,
    Message,
    Test,
    ForgePreflight,
}

/// Details of a recoverable stop recorded in the journal and reported to the
/// caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackStop {
    pub layer_id: String,
    pub reason: StopReason,
    pub detail: String,
}

/// One append-only event persisted in the stack build/publish JSONL journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum StackJournalEvent {
    RunStarted {
        base_branch: String,
        base_oid: String,
        recorded_at: Timestamp,
    },
    LayerBuilt {
        layer_id: String,
        branch: String,
        commit_oid: String,
        subject: String,
        recorded_at: Timestamp,
    },
    Stopped {
        layer_id: String,
        reason: StopReason,
        detail: String,
        recorded_at: Timestamp,
    },
    LayerPublished {
        layer_id: String,
        pr_number: u64,
        html_url: String,
        recorded_at: Timestamp,
    },
}

/// Built layer metadata recovered from the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltLayerRecord {
    pub layer_id: String,
    pub branch: String,
    pub commit_oid: String,
    pub subject: String,
}

/// Published layer metadata recovered from the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedLayerRecord {
    pub layer_id: String,
    pub pr_number: u64,
    pub html_url: String,
}

/// Deterministic state folded purely from a sequence of [`StackJournalEvent`]s.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StackJournalState {
    pub base_oid: Option<String>,
    pub built_layers: BTreeMap<String, BuiltLayerRecord>,
    pub published_layers: BTreeMap<String, PublishedLayerRecord>,
    pub last_stop: Option<StackStop>,
}

/// Pure fold over [`StackJournalEvent`]s producing resumable state.
#[must_use]
pub fn replay_stack_journal(events: &[StackJournalEvent]) -> StackJournalState {
    events
        .iter()
        .fold(StackJournalState::default(), |state, event| match event {
            StackJournalEvent::RunStarted { base_oid, .. } => StackJournalState {
                base_oid: Some(base_oid.clone()),
                last_stop: None,
                ..state
            },
            StackJournalEvent::LayerBuilt {
                layer_id,
                branch,
                commit_oid,
                subject,
                ..
            } => {
                let built_layers = state
                    .built_layers
                    .into_iter()
                    .chain(std::iter::once((
                        layer_id.clone(),
                        BuiltLayerRecord {
                            layer_id: layer_id.clone(),
                            branch: branch.clone(),
                            commit_oid: commit_oid.clone(),
                            subject: subject.clone(),
                        },
                    )))
                    .collect();
                StackJournalState {
                    built_layers,
                    last_stop: None,
                    ..state
                }
            }
            StackJournalEvent::Stopped {
                layer_id,
                reason,
                detail,
                ..
            } => StackJournalState {
                last_stop: Some(StackStop {
                    layer_id: layer_id.clone(),
                    reason: *reason,
                    detail: detail.clone(),
                }),
                ..state
            },
            StackJournalEvent::LayerPublished {
                layer_id,
                pr_number,
                html_url,
                ..
            } => {
                let published_layers = state
                    .published_layers
                    .into_iter()
                    .chain(std::iter::once((
                        layer_id.clone(),
                        PublishedLayerRecord {
                            layer_id: layer_id.clone(),
                            pr_number: *pr_number,
                            html_url: html_url.clone(),
                        },
                    )))
                    .collect();
                StackJournalState {
                    published_layers,
                    ..state
                }
            }
        })
}

/// Validates a [`StackPlanFile`] into a [`StackGraph`] from `git-marshal-core`,
/// rejecting empty layer IDs, duplicate layers or branches, and invalid PR
/// numbers.
///
/// # Errors
///
/// Returns [`StackError`] if the plan fails structural validation.
pub fn validate_plan_graph(plan: &StackPlanFile) -> Result<StackGraph, StackError> {
    let layers: Vec<Layer> = plan
        .layers
        .iter()
        .enumerate()
        .map(|(idx, entry)| {
            let id = LayerId::new(entry.id.clone())?;
            let (base_branch, parent) = if idx == 0 {
                (plan.base_branch.clone(), None)
            } else {
                let prev = &plan.layers[idx - 1];
                (prev.branch.clone(), Some(LayerId::new(prev.id.clone())?))
            };
            let pr_number = entry.pr_number.map(PrNumber::new).transpose()?;
            Ok(Layer {
                id,
                branch: entry.branch.clone(),
                base_branch,
                parent,
                pr_number,
                commit_oid: None,
                title: entry.title.clone().unwrap_or_else(|| entry.id.clone()),
            })
        })
        .collect::<Result<Vec<_>, StackError>>()?;

    StackGraph::from_layers(layers)
}

/// Renders a Markdown status report for `git-marshal stack status`.
#[must_use]
pub fn render_status_markdown(plan: &StackPlanFile, state: &StackJournalState) -> String {
    let header = [
        format!("# Stack status (base `{}`)", plan.base_branch),
        String::new(),
        "| # | Layer | Branch | PR | Built commit | Status |".to_owned(),
        "| --- | --- | --- | --- | --- | --- |".to_owned(),
    ];

    let rows = plan.layers.iter().enumerate().map(|(idx, layer)| {
        let pr_cell = state
            .published_layers
            .get(&layer.id)
            .map(|pub_rec| format!("[#{}]({})", pub_rec.pr_number, pub_rec.html_url))
            .or_else(|| layer.pr_number.map(|n| format!("#{n}")))
            .unwrap_or_else(|| "new".to_owned());

        let (oid_cell, status_cell) = match (
            state.published_layers.get(&layer.id),
            state.built_layers.get(&layer.id),
            state
                .last_stop
                .as_ref()
                .filter(|stop| stop.layer_id == layer.id),
        ) {
            (Some(_), Some(built), _) => (short_oid(&built.commit_oid), "published".to_owned()),
            (Some(_), None, _) => ("-".to_owned(), "published".to_owned()),
            (None, _, Some(stop)) => ("-".to_owned(), format!("stopped ({:?})", stop.reason)),
            (None, Some(built), None) => (short_oid(&built.commit_oid), "built".to_owned()),
            (None, None, None) => ("-".to_owned(), "pending".to_owned()),
        };

        format!(
            "| {} | `{}` | `{}` | {} | `{}` | {} |",
            idx + 1,
            layer.id,
            layer.branch,
            pr_cell,
            oid_cell,
            status_cell
        )
    });

    let stop_note = state.last_stop.as_ref().map(|stop| {
        format!(
            "\nLast stop on `{}` ({:?}): {}",
            stop.layer_id, stop.reason, stop.detail
        )
    });

    header
        .into_iter()
        .chain(rows)
        .chain(stop_note)
        .collect::<Vec<_>>()
        .join("\n")
}

fn short_oid(oid: &str) -> String {
    oid.get(..7).unwrap_or(oid).to_owned()
}
