#![forbid(unsafe_code)]

use std::process::Command;

use git_marshal_core::forge::auth::SHIPPED_DEFAULTS_TOML;

#[test]
fn config_show_defaults_prints_shipped_defaults_verbatim_with_empty_env()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .args(["config", "show", "--defaults"])
        .output()?;

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        SHIPPED_DEFAULTS_TOML
    );
    Ok(())
}

#[test]
fn config_show_prints_layered_provenance_without_credentials_or_secretspec()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let fake_home = dir.path().join("home");
    let user_cfg_dir = fake_home.join(".config").join("git-marshal");
    std::fs::create_dir_all(&user_cfg_dir)?;
    std::fs::write(
        user_cfg_dir.join("config.toml"),
        "[auth.secretspec]\nfile = \"~/.config/secretspec/github.toml\"\nprofile = \"work\"\n",
    )?;

    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir)?;
    std::fs::write(
        project_dir.join(".git-marshal.toml"),
        "[auth.secretspec]\nmerge_profile = \"release-merge\"\n",
    )?;

    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&project_dir)
        .env_clear()
        .env("HOME", &fake_home)
        .env("GIT_MARSHAL_AUTH_SECRETSPEC_SECRET", "CUSTOM_TOKEN")
        .args(["config", "show"])
        .output()?;

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(
        "auth.secretspec.file = \"~/.config/secretspec/github.toml\"  # user: ~/.config/git-marshal/config.toml"
    ));
    assert!(
        stdout.contains(
            "auth.secretspec.profile = \"work\"  # user: ~/.config/git-marshal/config.toml"
        )
    );
    assert!(stdout.contains("auth.secretspec.merge_profile = \"release-merge\"  # project:"));
    assert!(stdout.contains(
        "auth.secretspec.secret = \"CUSTOM_TOKEN\"  # env: GIT_MARSHAL_AUTH_SECRETSPEC_SECRET"
    ));
    Ok(())
}
