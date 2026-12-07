#![forbid(unsafe_code)]

use std::process::Command;

use git_marshal_core::forge::auth::SHIPPED_DEFAULTS_TOML;

#[test]
fn merge_train_config_show_defaults_and_effective_run_offline()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;

    let defaults_out = Command::new(env!("CARGO_BIN_EXE_git-merge-train"))
        .current_dir(dir.path())
        .env_clear()
        .args(["config", "show", "--defaults"])
        .output()?;
    assert!(
        defaults_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&defaults_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&defaults_out.stdout),
        SHIPPED_DEFAULTS_TOML
    );

    let effective_out = Command::new(env!("CARGO_BIN_EXE_git-merge-train"))
        .current_dir(dir.path())
        .env_clear()
        .args(["--secretspec-profile", "custom", "config", "show"])
        .output()?;
    assert!(
        effective_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&effective_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&effective_out.stdout);
    assert!(stdout.contains("auth.secretspec.file = \"\"  # defaults"));
    assert!(stdout.contains("auth.secretspec.profile = \"custom\"  # cli: --secretspec-profile"));
    assert!(stdout.contains("auth.secretspec.merge_profile = \"pull-request-merge\"  # defaults"));
    assert!(stdout.contains("auth.secretspec.secret = \"GITHUB_TOKEN\"  # defaults"));
    Ok(())
}
