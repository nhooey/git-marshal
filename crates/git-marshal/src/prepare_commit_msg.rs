//! Thin I/O edge for the `git-marshal prepare-commit-msg` hook subcommand.

use std::io;
use std::path::{Path, PathBuf};

use git_marshal_core::attribution::{
    Attribution, apply_to_commit_message, extract_antigravity_models, extract_claude_code_models,
    select_highest,
};

/// Result of running [`prepare_commit_msg_file`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrepareOutcome {
    /// Skipped because git reported a `merge` commit message source.
    SkippedMerge,
    /// No AI agent attribution was detected; the file was left untouched.
    NoAttribution,
    /// Attribution was detected, and the message already carried the same or
    /// higher-tier trailer.
    Unchanged,
    /// The commit message file was updated with the merged `Assisted-by:`
    /// trailer(s).
    Updated,
}

/// Detects active AI agent attributions from the current process environment
/// and live session transcripts.
#[must_use]
pub fn detect_attributions_from_env() -> Vec<Attribution> {
    detect_attributions_with(|key| std::env::var(key).ok())
}

/// Detects active AI agent attributions using `env_var` for environment
/// lookups (allowing deterministic offline tests without mutating process env).
#[must_use]
pub fn detect_attributions_with<F>(env_var: F) -> Vec<Attribution>
where
    F: Fn(&str) -> Option<String>,
{
    let mut collected = Vec::new();

    if let Some(raw_override) = non_empty(&env_var, "GIT_MARSHAL_ATTRIBUTION") {
        collected.extend(raw_override.split(',').filter_map(Attribution::parse));
    }

    if non_empty(&env_var, "ANTIGRAVITY_AGENT").is_some()
        && let (Some(app_data_dir), Some(conversation_id)) = (
            non_empty(&env_var, "ANTIGRAVITY_APP_DATA_DIR"),
            non_empty(&env_var, "ANTIGRAVITY_CONVERSATION_ID"),
        )
    {
        let transcript_path = PathBuf::from(app_data_dir)
            .join("brain")
            .join(conversation_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        if let Ok(jsonl) = std::fs::read_to_string(transcript_path) {
            collected.extend(
                extract_antigravity_models(&jsonl)
                    .into_iter()
                    .filter_map(|model| Attribution::new("antigravity", &model)),
            );
        }
    }

    if non_empty(&env_var, "CLAUDECODE").is_some()
        || non_empty(&env_var, "CLAUDE_CODE_ENTRYPOINT").is_some()
    {
        for key in ["CLAUDE_MODEL", "ANTHROPIC_MODEL"] {
            if let Some(model) = non_empty(&env_var, key)
                && let Some(attr) = Attribution::new("claude-code", &model)
            {
                collected.push(attr);
            }
        }

        if let Some(session_id) = non_empty(&env_var, "CLAUDE_SESSION_ID")
            && let Some(transcript_path) = find_claude_session_transcript(&env_var, &session_id)
            && let Ok(jsonl) = std::fs::read_to_string(transcript_path)
        {
            collected.extend(
                extract_claude_code_models(&jsonl)
                    .into_iter()
                    .filter_map(|model| Attribution::new("claude-code", &model)),
            );
        }
    }

    select_highest(&collected)
}

/// Applies `detected` attributions to `msg_file`, skipping merge commits and
/// writing back only when the message changes.
///
/// # Errors
///
/// Returns an [`io::Error`] if `msg_file` cannot be read or written.
pub fn prepare_commit_msg_file(
    msg_file: &Path,
    source: Option<&str>,
    detected: &[Attribution],
) -> Result<PrepareOutcome, io::Error> {
    if source == Some("merge") {
        return Ok(PrepareOutcome::SkippedMerge);
    }
    if detected.is_empty() {
        return Ok(PrepareOutcome::NoAttribution);
    }

    let original = std::fs::read_to_string(msg_file)?;
    let updated = apply_to_commit_message(&original, detected);
    if updated == original {
        return Ok(PrepareOutcome::Unchanged);
    }

    std::fs::write(msg_file, updated)?;
    Ok(PrepareOutcome::Updated)
}

fn non_empty<F>(env_var: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    env_var(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn find_claude_session_transcript<F>(env_var: &F, session_id: &str) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let projects_dir = non_empty(env_var, "CLAUDE_CONFIG_DIR")
        .map(|dir| PathBuf::from(dir).join("projects"))
        .or_else(|| {
            non_empty(env_var, "HOME")
                .map(|home| PathBuf::from(home).join(".claude").join("projects"))
        })?;

    let filename = format!("{session_id}.jsonl");
    let entries = std::fs::read_dir(projects_dir).ok()?;
    for entry in entries.flatten() {
        let candidate = entry.path().join(&filename);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    #[test]
    fn detects_antigravity_transcript_and_env_override() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let logs_dir = dir
            .path()
            .join("brain")
            .join("conv-123")
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&logs_dir)?;
        std::fs::write(
            logs_dir.join("transcript.jsonl"),
            "{\"model\":\"gemini-4-hydrogen\"}\n{\"model\":\"gemini-4-carbon\"}\n",
        )?;

        let env = BTreeMap::from([
            ("ANTIGRAVITY_AGENT".to_owned(), "1".to_owned()),
            (
                "ANTIGRAVITY_APP_DATA_DIR".to_owned(),
                dir.path().display().to_string(),
            ),
            (
                "ANTIGRAVITY_CONVERSATION_ID".to_owned(),
                "conv-123".to_owned(),
            ),
        ]);

        let detected = detect_attributions_with(|key| env.get(key).cloned());
        assert_eq!(
            detected,
            vec![Attribution {
                harness: "antigravity".to_owned(),
                model: "gemini-4-carbon".to_owned(),
            }]
        );

        let override_env = BTreeMap::from([(
            "GIT_MARSHAL_ATTRIBUTION".to_owned(),
            "antigravity:gemini-4-neon-medium, claude-code:claude-opus-4-6".to_owned(),
        )]);
        let from_override = detect_attributions_with(|key| override_env.get(key).cloned());
        assert_eq!(
            from_override,
            vec![
                Attribution {
                    harness: "antigravity".to_owned(),
                    model: "gemini-4-neon-medium".to_owned(),
                },
                Attribution {
                    harness: "claude-code".to_owned(),
                    model: "claude-opus-4-6".to_owned(),
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn detects_claude_code_env_and_session_transcript() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let project_dir = dir.path().join("projects").join("sample-project");
        std::fs::create_dir_all(&project_dir)?;
        std::fs::write(
            project_dir.join("sess-42.jsonl"),
            "{\"message\":{\"model\":\"claude-sonnet-4-6\"}}\n{\"message\":{\"model\":\"claude-opus-4-6\"}}\n",
        )?;

        let env = BTreeMap::from([
            ("CLAUDECODE".to_owned(), "1".to_owned()),
            (
                "CLAUDE_CONFIG_DIR".to_owned(),
                dir.path().display().to_string(),
            ),
            ("CLAUDE_SESSION_ID".to_owned(), "sess-42".to_owned()),
            ("CLAUDE_MODEL".to_owned(), "claude-haiku-4-5".to_owned()),
        ]);

        let detected = detect_attributions_with(|key| env.get(key).cloned());
        assert_eq!(
            detected,
            vec![Attribution {
                harness: "claude-code".to_owned(),
                model: "claude-opus-4-6".to_owned(),
            }]
        );
        Ok(())
    }

    #[test]
    fn leaves_human_and_merge_commit_messages_untouched() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let msg_path = dir.path().join("COMMIT_EDITMSG");
        let original = "Add feature\n\nExplain why.\n";
        std::fs::write(&msg_path, original)?;

        let empty_env: BTreeMap<String, String> = BTreeMap::new();
        let detected = detect_attributions_with(|key| empty_env.get(key).cloned());
        assert!(detected.is_empty());
        assert_eq!(
            prepare_commit_msg_file(&msg_path, Some("message"), &detected)?,
            PrepareOutcome::NoAttribution
        );
        assert_eq!(std::fs::read_to_string(&msg_path)?, original);

        let carbon = vec![Attribution {
            harness: "antigravity".to_owned(),
            model: "gemini-4-carbon".to_owned(),
        }];
        assert_eq!(
            prepare_commit_msg_file(&msg_path, Some("merge"), &carbon)?,
            PrepareOutcome::SkippedMerge
        );
        assert_eq!(std::fs::read_to_string(&msg_path)?, original);

        assert_eq!(
            prepare_commit_msg_file(&msg_path, Some("message"), &carbon)?,
            PrepareOutcome::Updated
        );
        assert_eq!(
            std::fs::read_to_string(&msg_path)?,
            "Add feature\n\nExplain why.\n\nAssisted-by: antigravity:gemini-4-carbon\n"
        );
        assert_eq!(
            prepare_commit_msg_file(&msg_path, Some("commit"), &carbon)?,
            PrepareOutcome::Unchanged
        );
        Ok(())
    }
}
