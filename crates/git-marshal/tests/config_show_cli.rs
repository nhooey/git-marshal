#![forbid(unsafe_code)]

use std::process::Command;

use git_marshal_core::forge::auth::SHIPPED_DEFAULTS_YAML;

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
        SHIPPED_DEFAULTS_YAML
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
        user_cfg_dir.join("config.yaml"),
        "auth:\n  secretspec:\n    file: ~/.config/secretspec/github.toml\n    profile: work\n",
    )?;

    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir)?;
    std::fs::write(
        project_dir.join(".git-marshal.yaml"),
        "auth:\n  secretspec:\n    merge_profile: release-merge\n",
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
        "auth.secretspec.file = \"~/.config/secretspec/github.toml\"  # user: ~/.config/git-marshal/config.yaml"
    ));
    assert!(
        stdout.contains(
            "auth.secretspec.profile = \"work\"  # user: ~/.config/git-marshal/config.yaml"
        )
    );
    assert!(stdout.contains("auth.secretspec.merge_profile = \"release-merge\"  # project:"));
    assert!(stdout.contains(
        "auth.secretspec.secret = \"CUSTOM_TOKEN\"  # env: GIT_MARSHAL_AUTH_SECRETSPEC_SECRET"
    ));
    Ok(())
}

#[test]
fn config_show_honors_xdg_config_home_yaml_and_cli_precedence()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let fake_home = dir.path().join("home");
    let xdg_dir = dir.path().join("xdg");
    let user_cfg_dir = xdg_dir.join("git-marshal");
    std::fs::create_dir_all(&user_cfg_dir)?;
    std::fs::write(
        user_cfg_dir.join("config.yaml"),
        "secretspec_file: ~/.config/secretspec/xdg.toml\nsecretspec_profile: xdg-profile\n",
    )?;

    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir)?;

    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&project_dir)
        .env_clear()
        .env("HOME", &fake_home)
        .env("XDG_CONFIG_HOME", &xdg_dir)
        .env("GIT_MARSHAL_AUTH_SECRETSPEC_PROFILE", "env-profile")
        .args(["--secretspec-file", "~/cli.toml", "config", "show"])
        .output()?;

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("auth.secretspec.file = \"~/cli.toml\"  # cli: --secretspec-file"));
    assert!(stdout.contains(
        "auth.secretspec.profile = \"env-profile\"  # env: GIT_MARSHAL_AUTH_SECRETSPEC_PROFILE"
    ));
    Ok(())
}

#[test]
fn config_show_ignores_legacy_config_toml_and_reads_only_yaml()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let fake_home = dir.path().join("home");
    let user_cfg_dir = fake_home.join(".config").join("git-marshal");
    std::fs::create_dir_all(&user_cfg_dir)?;
    std::fs::write(
        user_cfg_dir.join("config.toml"),
        "[auth.secretspec]\nfile = \"~/.config/secretspec/legacy.toml\"\n",
    )?;

    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir)?;

    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&project_dir)
        .env_clear()
        .env("HOME", &fake_home)
        .args(["config", "show"])
        .output()?;

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("auth.secretspec.file = \"\"  # defaults"));
    Ok(())
}
