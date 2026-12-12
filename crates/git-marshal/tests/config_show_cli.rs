#![forbid(unsafe_code)]

use std::process::Command;

use git_marshal_core::forge::auth::SHIPPED_DEFAULTS_YAML;

#[test]
fn config_print_default_prints_shipped_defaults_verbatim_with_empty_env()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .args(["config", "print-default"])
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
fn config_show_prints_lean_effective_yaml_across_layers_without_credentials()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let fake_home = dir.path().join("home");
    let user_cfg_dir = fake_home.join(".config").join("git-marshal");
    std::fs::create_dir_all(&user_cfg_dir)?;
    std::fs::write(
        user_cfg_dir.join("config.yaml"),
        "plugins:\n  secretspec:\n    file: ~/.config/secretspec/github.toml\n    profiles:\n      standard: work\n",
    )?;

    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir)?;
    std::fs::write(
        project_dir.join(".git-marshal.yaml"),
        "plugins:\n  secretspec:\n    profiles:\n      merge: release-merge\n",
    )?;

    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&project_dir)
        .env_clear()
        .env("HOME", &fake_home)
        .env("GIT_MARSHAL__PLUGINS__SECRETSPEC__SECRET", "CUSTOM_TOKEN")
        .args(["config", "show"])
        .output()?;

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("plugins:"));
    assert!(stdout.contains("capabilities:"));
    assert!(stdout.contains("file: ~/.config/secretspec/github.toml"));
    assert!(stdout.contains("standard: work"));
    assert!(stdout.contains("merge: release-merge"));
    assert!(stdout.contains("secret: CUSTOM_TOKEN"));
    // Lean effective YAML output (no per-key provenance comments).
    assert!(!stdout.contains("# user:"));
    assert!(!stdout.contains("# defaults"));
    Ok(())
}

#[test]
fn config_show_and_check_support_explicit_config_flag_and_set_overrides()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let explicit_yaml = dir.path().join("explicit.yaml");
    std::fs::write(
        &explicit_yaml,
        "plugins:\n  secretspec:\n    profiles:\n      standard: xdg-profile\n",
    )?;

    let check_ok = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .args(["config", "check", "--config"])
        .arg(&explicit_yaml)
        .output()?;
    assert!(
        check_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&check_ok.stderr)
    );

    let show_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .args([
            "--set",
            "plugins.secretspec.file=~/cli.toml",
            "config",
            "show",
            "--config",
        ])
        .arg(&explicit_yaml)
        .output()?;
    assert!(
        show_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&show_out.stderr)
    );
    let stdout = String::from_utf8_lossy(&show_out.stdout);
    assert!(stdout.contains("file: ~/cli.toml"));
    assert!(stdout.contains("standard: xdg-profile"));

    let bad_yaml = dir.path().join("bad.yaml");
    std::fs::write(&bad_yaml, "unknown-top-level: true\n")?;
    let check_bad = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .args(["config", "check", "--config"])
        .arg(&bad_yaml)
        .output()?;
    assert_eq!(check_bad.status.code(), Some(2));
    assert!(!check_bad.stderr.is_empty());
    Ok(())
}

#[test]
fn config_check_rejects_project_trust_boundary_violations() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    let project_dir = dir.path().join("project");
    std::fs::create_dir_all(&project_dir)?;
    std::fs::write(
        project_dir.join(".git-marshal.yaml"),
        "capabilities:\n  http-transport: [none]\n",
    )?;

    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&project_dir)
        .env_clear()
        .args(["config", "check"])
        .output()?;
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("trust-granting"),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn config_show_ignores_legacy_toml_files_and_reads_only_yaml()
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
    std::fs::write(
        project_dir.join(".git-marshal.toml"),
        "[auth.secretspec]\nprofile = \"legacy-project\"\n",
    )?;

    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&project_dir)
        .env_clear()
        .env("HOME", &fake_home)
        .args(["config", "show"])
        .output()?;

    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("file: null"));
    assert!(stdout.contains("standard: default"));
    assert!(!stdout.contains("legacy.toml"));
    assert!(!stdout.contains("legacy-project"));
    Ok(())
}
