//! Resumable append-only JSONL journal with truncated-tail recovery.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

/// Information about a partial trailing line left behind by an interrupted
/// write at the end of a journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncatedTail {
    /// 1-based line number of the truncated trailing line.
    pub line: usize,
    /// Byte offset where the truncated trailing line begins (safe truncation
    /// point for recovery).
    pub valid_bytes: usize,
    /// Raw text of the discarded trailing fragment.
    pub raw_fragment: String,
}

/// Result of reading a JSONL journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalRead<T> {
    pub entries: Vec<T>,
    pub truncated_tail: Option<TruncatedTail>,
}

/// Errors produced by JSONL journal encoding, decoding, or file I/O.
#[derive(Debug, Error)]
pub enum JournalError {
    #[error("journal line {line} is corrupt JSON: {source}")]
    CorruptLine {
        line: usize,
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to serialize journal entry: {0}")]
    Serialize(#[source] serde_json::Error),
    #[error("journal I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Encodes a single journal entry into one JSONL line ending with `\n`.
///
/// # Errors
///
/// Returns [`JournalError::Serialize`] if serialization fails.
pub fn encode_entry<T: Serialize>(entry: &T) -> Result<String, JournalError> {
    let mut line = serde_json::to_string(entry).map_err(JournalError::Serialize)?;
    line.push('\n');
    Ok(line)
}

/// Pure JSONL parser with truncated-tail recovery.
///
/// Blank lines are skipped. If the final line is incomplete (missing a trailing
/// newline and failing JSON deserialization), it is returned in
/// `truncated_tail` with `valid_bytes` pointing to the byte offset immediately
/// before that line so callers can recover cleanly. Any malformed non-final
/// line (or a malformed line terminated by a newline) returns
/// [`JournalError::CorruptLine`].
///
/// # Errors
///
/// Returns [`JournalError::CorruptLine`] when a complete line cannot be parsed.
pub fn parse_lines<T: DeserializeOwned>(content: &str) -> Result<JournalRead<T>, JournalError> {
    let chunks: Vec<(usize, usize, &str, bool)> = split_lines_with_offsets(content);
    let total = chunks.len();

    chunks.into_iter().enumerate().try_fold(
        JournalRead {
            entries: Vec::new(),
            truncated_tail: None,
        },
        |mut acc, (idx, (line_no, byte_offset, raw_line, has_newline))| {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                return Ok(acc);
            }

            let is_last = idx + 1 == total;
            match serde_json::from_str::<T>(trimmed) {
                Ok(entry) => {
                    acc.entries.push(entry);
                    Ok(acc)
                }
                Err(source) => {
                    if is_last && !has_newline {
                        acc.truncated_tail = Some(TruncatedTail {
                            line: line_no,
                            valid_bytes: byte_offset,
                            raw_fragment: raw_line.to_owned(),
                        });
                        Ok(acc)
                    } else {
                        Err(JournalError::CorruptLine {
                            line: line_no,
                            source,
                        })
                    }
                }
            }
        },
    )
}

fn split_lines_with_offsets(content: &str) -> Vec<(usize, usize, &str, bool)> {
    if content.is_empty() {
        return Vec::new();
    }

    let bytes = content.as_bytes();
    let mut start = 0;
    let mut line_no = 1;
    let mut out = Vec::new();

    for (idx, &byte) in bytes.iter().enumerate() {
        if byte == b'\n' {
            let line = content[start..idx]
                .strip_suffix('\r')
                .unwrap_or(&content[start..idx]);
            out.push((line_no, start, line, true));
            start = idx + 1;
            line_no += 1;
        }
    }

    if start < content.len() {
        out.push((line_no, start, &content[start..], false));
    }

    out
}

/// Thin filesystem edge for reading and appending to a JSONL journal file.
#[derive(Debug, Clone)]
pub struct JournalFile<T> {
    path: PathBuf,
    _marker: PhantomData<T>,
}

impl<T> JournalFile<T> {
    /// Creates a handle for the journal at `path`.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            _marker: PhantomData,
        }
    }

    /// Returns the filesystem path of the journal.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl<T: DeserializeOwned> JournalFile<T> {
    /// Reads all valid entries from disk, surfacing any truncated trailing
    /// fragment without mutating the file. Returns an empty [`JournalRead`] if
    /// the file does not exist yet.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::Io`] or [`JournalError::CorruptLine`].
    pub fn read_all(&self) -> Result<JournalRead<T>, JournalError> {
        match std::fs::read_to_string(&self.path) {
            Ok(content) => parse_lines(&content),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(JournalRead {
                entries: Vec::new(),
                truncated_tail: None,
            }),
            Err(source) => Err(JournalError::Io {
                path: self.path.clone(),
                source,
            }),
        }
    }
}

impl<T: Serialize> JournalFile<T> {
    /// Appends one serialized entry as a single line and flushes it to disk.
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::Serialize`] or [`JournalError::Io`].
    pub fn append(&mut self, entry: &T) -> Result<(), JournalError> {
        let encoded = encode_entry(entry)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|source| JournalError::Io {
                path: self.path.clone(),
                source,
            })?;
        file.write_all(encoded.as_bytes())
            .and_then(|()| file.sync_data())
            .map_err(|source| JournalError::Io {
                path: self.path.clone(),
                source,
            })
    }

    /// Truncates the journal to `valid_bytes`, removing a partial trailing
    /// write reported in [`TruncatedTail::valid_bytes`].
    ///
    /// # Errors
    ///
    /// Returns [`JournalError::Io`] on filesystem failure.
    pub fn truncate_tail(&mut self, valid_bytes: u64) -> Result<(), JournalError> {
        let file = File::options()
            .write(true)
            .open(&self.path)
            .map_err(|source| JournalError::Io {
                path: self.path.clone(),
                source,
            })?;
        file.set_len(valid_bytes)
            .and_then(|()| file.sync_data())
            .map_err(|source| JournalError::Io {
                path: self.path.clone(),
                source,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct SampleEvent {
        step: u32,
        status: String,
    }

    #[test]
    fn recovers_truncated_tail_at_eof() -> Result<(), JournalError> {
        let content = "\
{\"step\":1,\"status\":\"ok\"}\n\
{\"step\":2,\"status\":\"ok\"}\n\
{\"step\":3,\"sta";

        let read: JournalRead<SampleEvent> = parse_lines(content)?;
        assert_eq!(
            read.entries,
            vec![
                SampleEvent {
                    step: 1,
                    status: "ok".to_owned(),
                },
                SampleEvent {
                    step: 2,
                    status: "ok".to_owned(),
                },
            ]
        );
        let tail = read.truncated_tail;
        assert_eq!(
            tail,
            Some(TruncatedTail {
                line: 3,
                valid_bytes: 50,
                raw_fragment: "{\"step\":3,\"sta".to_owned(),
            })
        );
        Ok(())
    }

    #[test]
    fn errors_on_corrupt_middle_line() {
        let content = "\
{\"step\":1,\"status\":\"ok\"}\n\
not-json\n\
{\"step\":2,\"status\":\"ok\"}\n";

        let result: Result<JournalRead<SampleEvent>, JournalError> = parse_lines(content);
        assert!(matches!(
            result,
            Err(JournalError::CorruptLine { line: 2, .. })
        ));
    }

    #[test]
    fn appends_reads_and_truncates_on_disk() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("run.jsonl");
        let mut journal: JournalFile<SampleEvent> = JournalFile::new(&path);

        journal.append(&SampleEvent {
            step: 1,
            status: "planned".to_owned(),
        })?;
        journal.append(&SampleEvent {
            step: 2,
            status: "done".to_owned(),
        })?;

        // Simulate a crash mid-write on line 3.
        let mut raw = OpenOptions::new().append(true).open(&path)?;
        raw.write_all(b"{\"step\":3,\"sta")?;
        drop(raw);

        let recovered = journal.read_all()?;
        assert_eq!(recovered.entries.len(), 2);
        let tail = recovered.truncated_tail.ok_or("expected truncated tail")?;
        journal.truncate_tail(u64::try_from(tail.valid_bytes)?)?;

        let after_truncate = journal.read_all()?;
        assert_eq!(after_truncate.entries.len(), 2);
        assert_eq!(after_truncate.truncated_tail, None);
        Ok(())
    }
}
