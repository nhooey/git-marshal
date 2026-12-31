#![forbid(unsafe_code)]

//! Atomic structured JSON progress sidecar writer for long-running batch commands.
//!
//! Writes active run status to `$XDG_STATE_HOME/agent-runs/<run-id>.json`
//! (falling back to `$HOME/.local/state/agent-runs/<run-id>.json`, enforcing
//! POSIX XDG conventions even on macOS via [`etcetera::base_strategy::Xdg`]).
//!
//! Pure record transformations and filename sanitization live at the top of the
//! module; directory resolution, atomic write-and-rename persistence, and RAII
//! cleanup live in the thin shell below.

use std::io::Write;
use std::path::{Path, PathBuf};

use etcetera::base_strategy::{BaseStrategy, Xdg};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use thiserror::Error;

/// Subdirectory under the XDG state root holding structured progress sidecars.
pub const AGENT_RUNS_SUBDIR: &str = "agent-runs";

/// Tool identifier written to sidecar records emitted by `git-marshal`.
pub const TOOL_NAME: &str = "git-marshal";

/// Lifecycle status of a structured progress sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SidecarStatus {
    Running,
    Completed,
    Failed,
}

/// Pure structured JSON payload written to `$XDG_STATE_HOME/agent-runs/<run-id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SidecarRecord {
    pub run_id: String,
    pub tool: String,
    pub repo: String,
    pub step: String,
    pub pid: u32,
    pub started_at: String,
    pub deadline_at: Option<String>,
    pub completed: usize,
    pub total: usize,
    pub status: SidecarStatus,
}

impl SidecarRecord {
    /// Creates an initial running sidecar record with explicit metadata.
    #[must_use]
    pub fn new(
        run_id: impl Into<String>,
        tool: impl Into<String>,
        pid: u32,
        started_at: impl Into<String>,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            tool: tool.into(),
            repo: String::new(),
            step: String::new(),
            pid,
            started_at: started_at.into(),
            deadline_at: None,
            completed: 0,
            total: 0,
            status: SidecarStatus::Running,
        }
    }

    /// Returns a new record updated with the active repository, step, counts,
    /// and optional deadline, with status set to [`SidecarStatus::Running`].
    #[must_use]
    pub fn with_progress(
        &self,
        repo: &str,
        step: &str,
        completed: usize,
        total: usize,
        deadline_at: Option<&str>,
    ) -> Self {
        Self {
            run_id: self.run_id.clone(),
            tool: self.tool.clone(),
            repo: repo.to_owned(),
            step: step.to_owned(),
            pid: self.pid,
            started_at: self.started_at.clone(),
            deadline_at: deadline_at.map(str::to_owned),
            completed,
            total,
            status: SidecarStatus::Running,
        }
    }

    /// Returns a new record with `status` updated while keeping all other
    /// fields intact.
    #[must_use]
    pub fn with_status(&self, status: SidecarStatus) -> Self {
        Self {
            status,
            ..self.clone()
        }
    }

    /// Serializes the record to pretty-printed UTF-8 JSON with a trailing
    /// newline.
    ///
    /// # Errors
    ///
    /// Returns [`SidecarError::Serialize`] if JSON serialization fails.
    pub fn to_json_bytes(&self) -> Result<Vec<u8>, SidecarError> {
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}

/// Errors returned while resolving, writing, or removing a progress sidecar.
#[derive(Debug, Error)]
pub enum SidecarError {
    #[error("failed to resolve XDG state directory: {0}")]
    StateDir(String),
    #[error("failed to serialize progress sidecar: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("failed to create sidecar directory `{path}`: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to write temporary sidecar in `{dir}`: {source}")]
    TempWrite {
        dir: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to persist sidecar `{path}`: {source}")]
    Persist {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to remove sidecar `{path}`: {source}")]
    Remove {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Sanitizes `run_id` so every character belongs to `[A-Za-z0-9._-]` and the
/// filename stem is non-empty and never consists solely of dots.
#[must_use]
pub fn sanitize_run_id(run_id: &str) -> String {
    let sanitized: String = run_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    if sanitized.is_empty() || sanitized.chars().all(|ch| ch == '.') {
        "run".to_owned()
    } else {
        sanitized
    }
}

/// Computes `<dir>/<sanitized-run-id>.json`.
#[must_use]
pub fn sidecar_path(dir: &Path, run_id: &str) -> PathBuf {
    dir.join(format!("{}.json", sanitize_run_id(run_id)))
}

/// Resolves `$XDG_STATE_HOME/agent-runs` (falling back to
/// `$HOME/.local/state/agent-runs`), enforcing POSIX XDG conventions even on
/// macOS via [`etcetera::base_strategy::Xdg`].
///
/// # Errors
///
/// Returns [`SidecarError::StateDir`] when the XDG state directory cannot be
/// determined.
pub fn default_agent_runs_dir() -> Result<PathBuf, SidecarError> {
    let strategy = Xdg::new().map_err(|err| SidecarError::StateDir(err.to_string()))?;
    let state_dir = strategy
        .state_dir()
        .ok_or_else(|| SidecarError::StateDir("XDG state directory unavailable".to_owned()))?;
    Ok(state_dir.join(AGENT_RUNS_SUBDIR))
}

/// RAII handle for an atomically written structured JSON progress sidecar.
///
/// Dropping a `ProgressSidecar` removes the sidecar file automatically unless
/// it was already removed via [`Self::remove`] or explicitly marked complete
/// via [`Self::mark_completed`] / [`Self::mark_failed`].
#[derive(Debug)]
pub struct ProgressSidecar {
    dir: PathBuf,
    path: PathBuf,
    record: SidecarRecord,
    written: bool,
    keep_on_drop: bool,
}

impl ProgressSidecar {
    /// Creates a new progress sidecar handle targeting `<dir>/<sanitized-run-id>.json`
    /// using the current process ID and UTC timestamp.
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>, run_id: impl Into<String>) -> Self {
        Self::with_metadata(
            dir,
            run_id,
            std::process::id(),
            Timestamp::now().to_string(),
        )
    }

    /// Creates a new progress sidecar handle with explicit `pid` and
    /// `started_at` values (useful for deterministic testing).
    #[must_use]
    pub fn with_metadata(
        dir: impl Into<PathBuf>,
        run_id: impl Into<String>,
        pid: u32,
        started_at: impl Into<String>,
    ) -> Self {
        let dir = dir.into();
        let run_id = run_id.into();
        let path = sidecar_path(&dir, &run_id);
        let record = SidecarRecord::new(run_id, TOOL_NAME, pid, started_at);
        Self {
            dir,
            path,
            record,
            written: false,
            keep_on_drop: false,
        }
    }

    /// Creates a new progress sidecar handle under [`default_agent_runs_dir`].
    ///
    /// # Errors
    ///
    /// Returns [`SidecarError::StateDir`] when the XDG state directory cannot
    /// be determined.
    pub fn in_default_dir(run_id: impl Into<String>) -> Result<Self, SidecarError> {
        let dir = default_agent_runs_dir()?;
        Ok(Self::new(dir, run_id))
    }

    /// Returns the target path of the sidecar JSON file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the current in-memory sidecar record.
    #[must_use]
    pub fn record(&self) -> &SidecarRecord {
        &self.record
    }

    /// Updates progress fields and atomically writes the sidecar JSON file.
    ///
    /// # Errors
    ///
    /// Returns [`SidecarError`] if creating the parent directory, serializing,
    /// writing, or persisting the sidecar fails.
    pub fn update(
        &mut self,
        repo: &str,
        step: &str,
        completed: usize,
        total: usize,
        deadline_at: Option<&str>,
    ) -> Result<(), SidecarError> {
        let next = self
            .record
            .with_progress(repo, step, completed, total, deadline_at);
        write_atomic(&self.dir, &self.path, &next)?;
        self.record = next;
        self.written = true;
        self.keep_on_drop = false;
        Ok(())
    }

    /// Marks the sidecar as `"completed"`, writes it atomically, and preserves
    /// the file on [`Drop`].
    ///
    /// # Errors
    ///
    /// Returns [`SidecarError`] if persisting the updated sidecar fails.
    pub fn mark_completed(&mut self) -> Result<(), SidecarError> {
        self.mark_terminal(SidecarStatus::Completed)
    }

    /// Marks the sidecar as `"failed"`, writes it atomically, and preserves
    /// the file on [`Drop`].
    ///
    /// # Errors
    ///
    /// Returns [`SidecarError`] if persisting the updated sidecar fails.
    pub fn mark_failed(&mut self) -> Result<(), SidecarError> {
        self.mark_terminal(SidecarStatus::Failed)
    }

    /// Removes the sidecar file if present, ignoring `NotFound`.
    ///
    /// # Errors
    ///
    /// Returns [`SidecarError::Remove`] if deletion fails for a reason other
    /// than `NotFound`.
    pub fn remove(&mut self) -> Result<(), SidecarError> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(SidecarError::Remove {
                    path: self.path.clone(),
                    source,
                });
            }
        }
        self.written = false;
        Ok(())
    }

    fn mark_terminal(&mut self, status: SidecarStatus) -> Result<(), SidecarError> {
        let next = self.record.with_status(status);
        write_atomic(&self.dir, &self.path, &next)?;
        self.record = next;
        self.written = true;
        self.keep_on_drop = true;
        Ok(())
    }
}

impl Drop for ProgressSidecar {
    fn drop(&mut self) {
        if self.written && !self.keep_on_drop {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn write_atomic(dir: &Path, target: &Path, record: &SidecarRecord) -> Result<(), SidecarError> {
    std::fs::create_dir_all(dir).map_err(|source| SidecarError::CreateDir {
        path: dir.to_path_buf(),
        source,
    })?;
    let payload = record.to_json_bytes()?;
    let mut temp = NamedTempFile::new_in(dir).map_err(|source| SidecarError::TempWrite {
        dir: dir.to_path_buf(),
        source,
    })?;
    temp.write_all(&payload)
        .and_then(|()| temp.flush())
        .map_err(|source| SidecarError::TempWrite {
            dir: dir.to_path_buf(),
            source,
        })?;
    temp.persist(target).map_err(|err| SidecarError::Persist {
        path: target.to_path_buf(),
        source: err.error,
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_agent_runs_dir_uses_posix_xdg_even_on_macos()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = default_agent_runs_dir()?;
        assert!(
            dir.ends_with(AGENT_RUNS_SUBDIR),
            "expected path ending in `{AGENT_RUNS_SUBDIR}`, got {}",
            dir.display()
        );
        assert!(
            !dir.to_string_lossy().contains("Application Support"),
            "expected POSIX XDG state path, got {}",
            dir.display()
        );
        if let Some(xdg_state) = std::env::var_os("XDG_STATE_HOME").filter(|v| {
            let p = Path::new(v);
            !v.is_empty() && p.is_absolute()
        }) {
            assert_eq!(dir, PathBuf::from(xdg_state).join(AGENT_RUNS_SUBDIR));
        } else {
            assert!(
                dir.ends_with(Path::new(".local").join("state").join(AGENT_RUNS_SUBDIR)),
                "expected fallback under `.local/state/agent-runs`, got {}",
                dir.display()
            );
        }
        Ok(())
    }

    #[test]
    fn sanitize_run_id_restricts_to_safe_filename_characters() {
        assert_eq!(sanitize_run_id("merge-test-12345"), "merge-test-12345");
        assert_eq!(sanitize_run_id("run.1_a-Z"), "run.1_a-Z");
        assert_eq!(sanitize_run_id("owner/repo:42 test"), "owner-repo-42-test");
        assert_eq!(sanitize_run_id("../escape"), "..-escape");
        assert_eq!(sanitize_run_id(""), "run");
        assert_eq!(sanitize_run_id("."), "run");
        assert_eq!(sanitize_run_id(".."), "run");
    }

    #[test]
    fn atomic_write_updates_schema_fields_and_leaves_no_stray_temp_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let runs_dir = root.path().join("state").join("agent-runs");
        let expected_path = runs_dir.join("merge-test-4242.json");

        {
            let mut sidecar = ProgressSidecar::with_metadata(
                &runs_dir,
                "merge-test-4242",
                4242,
                "2026-12-30T17:40:00Z",
            );
            assert_eq!(sidecar.path(), expected_path);
            assert!(!expected_path.exists());

            sidecar.update("owner/repo-a", "merge-candidates", 0, 3, None)?;

            // Verify only the target sidecar exists (no leftover tempfile).
            let entries: Vec<PathBuf> = std::fs::read_dir(&runs_dir)?
                .map(|entry| entry.map(|e| e.path()))
                .collect::<Result<Vec<_>, _>>()?;
            assert_eq!(entries, vec![expected_path.clone()]);

            // Verify exact JSON schema including explicit `deadline_at: null`.
            let raw: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&expected_path)?)?;
            let obj = raw.as_object().ok_or("expected JSON object")?;
            assert_eq!(
                obj.get("run_id").and_then(serde_json::Value::as_str),
                Some("merge-test-4242")
            );
            assert_eq!(
                obj.get("tool").and_then(serde_json::Value::as_str),
                Some("git-marshal")
            );
            assert_eq!(
                obj.get("repo").and_then(serde_json::Value::as_str),
                Some("owner/repo-a")
            );
            assert_eq!(
                obj.get("step").and_then(serde_json::Value::as_str),
                Some("merge-candidates")
            );
            assert_eq!(
                obj.get("pid").and_then(serde_json::Value::as_u64),
                Some(4242)
            );
            assert_eq!(
                obj.get("started_at").and_then(serde_json::Value::as_str),
                Some("2026-12-30T17:40:00Z")
            );
            assert!(
                obj.contains_key("deadline_at"),
                "deadline_at key must always be serialized"
            );
            assert_eq!(obj.get("deadline_at"), Some(&serde_json::Value::Null));
            assert_eq!(
                obj.get("completed").and_then(serde_json::Value::as_u64),
                Some(0)
            );
            assert_eq!(
                obj.get("total").and_then(serde_json::Value::as_u64),
                Some(3)
            );
            assert_eq!(
                obj.get("status").and_then(serde_json::Value::as_str),
                Some("running")
            );

            // Update progress with a deadline and verify atomic replacement.
            sidecar.update("owner/repo-b", "test", 1, 3, Some("2026-12-30T17:55:00Z"))?;

            let entries_after: Vec<PathBuf> = std::fs::read_dir(&runs_dir)?
                .map(|entry| entry.map(|e| e.path()))
                .collect::<Result<Vec<_>, _>>()?;
            assert_eq!(entries_after, vec![expected_path.clone()]);

            let updated: SidecarRecord =
                serde_json::from_str(&std::fs::read_to_string(&expected_path)?)?;
            assert_eq!(updated.repo, "owner/repo-b");
            assert_eq!(updated.step, "test");
            assert_eq!(updated.completed, 1);
            assert_eq!(updated.total, 3);
            assert_eq!(updated.deadline_at.as_deref(), Some("2026-12-30T17:55:00Z"));
            assert_eq!(updated.started_at, "2026-12-30T17:40:00Z");
            assert_eq!(updated.status, SidecarStatus::Running);
            // Drop without calling mark_completed() or remove().
        }

        // RAII Drop must remove the active sidecar file.
        assert!(
            !expected_path.exists(),
            "expected Drop to remove active sidecar file"
        );
        Ok(())
    }

    #[test]
    fn mark_completed_and_mark_failed_persist_across_drop() -> Result<(), Box<dyn std::error::Error>>
    {
        let root = tempfile::tempdir()?;
        let completed_path = root.path().join("run-ok.json");
        let failed_path = root.path().join("run-err.json");

        {
            let mut sidecar = ProgressSidecar::new(root.path(), "run-ok");
            sidecar.update("owner/repo", "test", 2, 2, None)?;
            sidecar.mark_completed()?;
        }
        assert!(completed_path.exists());
        let completed: SidecarRecord =
            serde_json::from_str(&std::fs::read_to_string(&completed_path)?)?;
        assert_eq!(completed.status, SidecarStatus::Completed);
        assert_eq!(completed.pid, std::process::id());
        // Verify started_at is valid RFC 3339.
        let _: Timestamp = completed.started_at.parse()?;

        {
            let mut sidecar = ProgressSidecar::new(root.path(), "run-err");
            sidecar.update("owner/repo", "bisect", 1, 2, None)?;
            sidecar.mark_failed()?;
        }
        assert!(failed_path.exists());
        let failed: SidecarRecord = serde_json::from_str(&std::fs::read_to_string(&failed_path)?)?;
        assert_eq!(failed.status, SidecarStatus::Failed);
        Ok(())
    }

    #[test]
    fn remove_deletes_sidecar_and_is_idempotent() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let mut sidecar = ProgressSidecar::new(root.path(), "run-rm");
        sidecar.update("owner/repo", "test", 0, 1, None)?;
        assert!(sidecar.path().exists());

        sidecar.remove()?;
        assert!(!sidecar.path().exists());

        // Calling remove again after deletion must succeed cleanly.
        sidecar.remove()?;
        Ok(())
    }
}
