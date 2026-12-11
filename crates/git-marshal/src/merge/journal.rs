//! Resumable append-only JSONL journal for `git-marshal merge` runs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use git_marshal_core::journal::{JournalError, JournalFile, JournalRead, TruncatedTail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::merge::plan::model::PrRef;

/// Why a pull request departed from an active merge-train run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DepartureCause {
    AlreadyMerged,
    Closed,
    Conflicted,
    TestFailed,
    GateFailed,
    DependencyExcluded,
}

/// One append-only event persisted in `journal.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum TrainJournalEvent {
    RunStarted {
        run_id: String,
        pull_requests: Vec<PrRef>,
        recorded_at: Timestamp,
    },
    Departure {
        pull_request: PrRef,
        cause: DepartureCause,
        detail: Option<String>,
        recorded_at: Timestamp,
    },
    CombinationTested {
        repository: String,
        combined_units: Vec<PrRef>,
        combined_commit: Option<String>,
        passed: bool,
        recorded_at: Timestamp,
    },
    MergePending {
        pull_request: PrRef,
        merge_uuid: String,
        recorded_at: Timestamp,
    },
    MergeCompleted {
        pull_request: PrRef,
        merge_uuid: String,
        merged: bool,
        detail: Option<String>,
        recorded_at: Timestamp,
    },
}

/// Replayed state folded purely from a sequence of [`TrainJournalEvent`]s.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrainJournalState {
    pub run_id: Option<String>,
    pub run_pull_requests: BTreeSet<PrRef>,
    pub departures: BTreeMap<PrRef, DepartureCause>,
    pub tested_combinations: BTreeMap<String, Vec<PrRef>>,
    pub pending_merges: BTreeMap<PrRef, String>,
    pub completed_merges: BTreeMap<PrRef, bool>,
}

impl TrainJournalState {
    /// Returns `true` when `pr` was part of an earlier run of the same list and
    /// is recorded as already merged or closed, so a rerun may safely leave it
    /// out without refusing the closed item.
    #[must_use]
    pub fn allows_closed_omission(&self, pr: &PrRef) -> bool {
        self.run_pull_requests.contains(pr)
            || matches!(
                self.departures.get(pr),
                Some(DepartureCause::Closed | DepartureCause::AlreadyMerged)
            )
    }
}

/// Pure fold over journal events producing deterministic resumable state.
#[must_use]
pub fn replay_events(events: &[TrainJournalEvent]) -> TrainJournalState {
    events
        .iter()
        .fold(TrainJournalState::default(), |mut state, event| {
            match event {
                TrainJournalEvent::RunStarted {
                    run_id,
                    pull_requests,
                    ..
                } => {
                    state.run_id = Some(run_id.clone());
                    state
                        .run_pull_requests
                        .extend(pull_requests.iter().cloned());
                }
                TrainJournalEvent::Departure {
                    pull_request,
                    cause,
                    ..
                } => {
                    state.departures.insert(pull_request.clone(), *cause);
                }
                TrainJournalEvent::CombinationTested {
                    repository,
                    combined_units,
                    ..
                } => {
                    state
                        .tested_combinations
                        .insert(repository.clone(), combined_units.clone());
                }
                TrainJournalEvent::MergePending {
                    pull_request,
                    merge_uuid,
                    ..
                } => {
                    state
                        .pending_merges
                        .insert(pull_request.clone(), merge_uuid.clone());
                }
                TrainJournalEvent::MergeCompleted {
                    pull_request,
                    merged,
                    ..
                } => {
                    state.pending_merges.remove(pull_request);
                    state.completed_merges.insert(pull_request.clone(), *merged);
                }
            }
            state
        })
}

/// Computes the default state path `~/.local/state/git-marshal/merge/<run>/journal.jsonl`
/// (honoring `XDG_STATE_HOME` when set).
#[must_use]
pub fn default_journal_path(run_id: &str) -> PathBuf {
    let base = std::env::var("XDG_STATE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
            PathBuf::from(home).join(".local").join("state")
        });
    base.join("git-marshal")
        .join("merge")
        .join(run_id)
        .join("journal.jsonl")
}

/// Thin filesystem edge wrapping [`JournalFile<TrainJournalEvent>`].
#[derive(Debug, Clone)]
pub struct TrainJournal {
    file: JournalFile<TrainJournalEvent>,
}

impl TrainJournal {
    /// Creates a handle for the journal at `path`.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            file: JournalFile::new(path),
        }
    }

    /// Returns the underlying journal path.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.file.path()
    }

    /// Reads and replays the journal without mutating the file, surfacing any
    /// truncated trailing line for recovery.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::CorruptLine`] on mid-file corruption or
    /// [`JournalError::Io`] on filesystem failure.
    pub fn load(&self) -> Result<(TrainJournalState, Option<TruncatedTail>), JournalError> {
        let JournalRead {
            entries,
            truncated_tail,
        } = self.file.read_all()?;
        Ok((replay_events(&entries), truncated_tail))
    }

    /// Appends one event durably, creating parent directories if needed.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError`] on directory creation, serialization, or write
    /// failure.
    pub fn append(&mut self, event: &TrainJournalEvent) -> Result<(), JournalError> {
        if let Some(parent) = self.file.path().parent() {
            std::fs::create_dir_all(parent).map_err(|source| JournalError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        self.file.append(event)
    }

    /// Recovers from a truncated final line by truncating the file to
    /// `valid_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::Io`] on filesystem failure.
    pub fn recover_truncated_tail(&mut self, valid_bytes: u64) -> Result<(), JournalError> {
        self.file.truncate_tail(valid_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn replays_events_and_recovers_truncated_tail_while_stopping_on_mid_file_corruption()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("run-1").join("journal.jsonl");
        let mut journal = TrainJournal::new(&path);

        let pr1 = PrRef::parse("nhooey/git-marshal#1")?;
        let pr2 = PrRef::parse("nhooey/git-marshal#2")?;

        journal.append(&TrainJournalEvent::RunStarted {
            run_id: "run-1".to_owned(),
            pull_requests: vec![pr1.clone(), pr2.clone()],
            recorded_at: Timestamp::UNIX_EPOCH,
        })?;
        journal.append(&TrainJournalEvent::MergePending {
            pull_request: pr1.clone(),
            merge_uuid: "uuid-123".to_owned(),
            recorded_at: Timestamp::UNIX_EPOCH,
        })?;
        journal.append(&TrainJournalEvent::Departure {
            pull_request: pr2.clone(),
            cause: DepartureCause::Closed,
            detail: Some("closed manually".to_owned()),
            recorded_at: Timestamp::UNIX_EPOCH,
        })?;

        // Append a truncated trailing line to simulate an interrupted write.
        let mut raw = std::fs::OpenOptions::new().append(true).open(&path)?;
        raw.write_all(b"{\"event\":\"merge-completed\",\"pull_request\":")?;
        drop(raw);

        let (state, tail) = journal.load()?;
        assert_eq!(state.run_id.as_deref(), Some("run-1"));
        assert_eq!(
            state.pending_merges.get(&pr1).map(String::as_str),
            Some("uuid-123")
        );
        assert!(state.allows_closed_omission(&pr2));
        let tail = tail.ok_or("expected truncated tail")?;

        journal.recover_truncated_tail(u64::try_from(tail.valid_bytes)?)?;
        let (clean_state, clean_tail) = journal.load()?;
        assert_eq!(clean_tail, None);
        assert_eq!(clean_state, state);

        // Mid-file corruption must fail hard.
        let corrupt_path = dir.path().join("corrupt.jsonl");
        std::fs::write(
            &corrupt_path,
            "{\"event\":\"departure\",\"pull_request\":\"a/b#1\",\"cause\":\"closed\",\"detail\":null,\"recorded_at\":\"1970-01-01T00:00:00Z\"}\n\
             {not valid json}\n\
             {\"event\":\"departure\",\"pull_request\":\"a/b#2\",\"cause\":\"closed\",\"detail\":null,\"recorded_at\":\"1970-01-01T00:00:00Z\"}\n",
        )?;
        let corrupt = TrainJournal::new(&corrupt_path);
        assert!(matches!(
            corrupt.load(),
            Err(JournalError::CorruptLine { line: 2, .. })
        ));
        Ok(())
    }
}
