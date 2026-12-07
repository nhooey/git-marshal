#![forbid(unsafe_code)]

use std::process::Command;

#[test]
fn prepare_commit_msg_stamps_highest_model_from_antigravity_transcript()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let logs_dir = dir
        .path()
        .join("brain")
        .join("conv-99")
        .join(".system_generated")
        .join("logs");
    std::fs::create_dir_all(&logs_dir)?;
    std::fs::write(
        logs_dir.join("transcript.jsonl"),
        "{\"model\":\"gemini-4-hydrogen\"}\n{\"model\":\"gemini-4-carbon\"}\n{\"model\":\"gemini-4-neon-medium\"}\n",
    )?;

    let msg_path = dir.path().join("COMMIT_EDITMSG");
    std::fs::write(&msg_path, "Add attribution hook\n\nExplain why.\n")?;

    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .args(["prepare-commit-msg"])
        .arg(&msg_path)
        .arg("message")
        .env_clear()
        .env("ANTIGRAVITY_AGENT", "1")
        .env("ANTIGRAVITY_APP_DATA_DIR", dir.path())
        .env("ANTIGRAVITY_CONVERSATION_ID", "conv-99")
        .output()?;

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&msg_path)?,
        "Add attribution hook\n\nExplain why.\n\nAssisted-by: antigravity:gemini-4-carbon\n"
    );
    Ok(())
}

#[test]
fn prepare_commit_msg_uses_override_and_preserves_higher_tier_on_amend()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let msg_path = dir.path().join("COMMIT_EDITMSG");
    let original =
        "Add attribution hook\n\nExplain why.\n\nAssisted-by: antigravity:gemini-4-carbon\n";
    std::fs::write(&msg_path, original)?;

    // Amending from a lower-tier session must not downgrade Carbon.
    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .args(["prepare-commit-msg"])
        .arg(&msg_path)
        .arg("commit")
        .arg("HEAD")
        .env_clear()
        .env(
            "GIT_MARSHAL_ATTRIBUTION",
            "antigravity:gemini-4-neon-medium",
        )
        .output()?;

    assert!(output.status.success());
    assert_eq!(std::fs::read_to_string(&msg_path)?, original);
    Ok(())
}

#[test]
fn prepare_commit_msg_is_noop_for_human_commits() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let msg_path = dir.path().join("COMMIT_EDITMSG");
    let original = "Human commit\n\nWritten manually.\n";
    std::fs::write(&msg_path, original)?;

    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .args(["prepare-commit-msg"])
        .arg(&msg_path)
        .arg("message")
        .env_clear()
        .output()?;

    assert!(output.status.success());
    assert_eq!(std::fs::read_to_string(&msg_path)?, original);
    Ok(())
}

#[test]
fn prepare_commit_msg_stamps_share_ordered_models_from_count_file_without_transcript()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let counts_dir = dir.path().join("model-counts");
    std::fs::create_dir_all(&counts_dir)?;
    std::fs::write(
        counts_dir.join("sess-multi.json"),
        r#"{
            "version": 1,
            "harness": "claude-code",
            "session_id": "sess-multi",
            "models": {
                "claude-sonnet-4-6": 12000,
                "claude-opus-4-6": 4500,
                "claude-haiku-4-5": 4500,
                "<synthetic>": 999999,
                "ignored-zero": 0
            }
        }"#,
    )?;

    let msg_path = dir.path().join("COMMIT_EDITMSG");
    std::fs::write(
        &msg_path,
        "\
Add count-file fast path

Explain why.

Reported-by: Bob <bob@example.com>
Signed-off-by: Alice <alice@example.com>
Assisted-by: claude-code:claude-opus-4-6

# Please enter the commit message for your changes.
",
    )?;

    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .args(["prepare-commit-msg"])
        .arg(&msg_path)
        .arg("message")
        .env_clear()
        .env("CLAUDECODE", "1")
        .env("CLAUDE_SESSION_ID", "sess-multi")
        .env("GIT_MARSHAL_MODEL_COUNTS_DIR", &counts_dir)
        .output()?;

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(&msg_path)?,
        "\
Add count-file fast path

Explain why.

Reported-by: Bob <bob@example.com>
Signed-off-by: Alice <alice@example.com>
Assisted-by: claude-code:claude-sonnet-4-6
Assisted-by: claude-code:claude-haiku-4-5
Assisted-by: claude-code:claude-opus-4-6

# Please enter the commit message for your changes.
"
    );
    Ok(())
}
