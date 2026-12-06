#![forbid(unsafe_code)]

use std::path::Path;
use std::process::Command;

fn run_git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
    let output = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}

fn init_sample_repo(dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    run_git(dir, &["init", "-b", "master"])?;
    run_git(
        dir,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/octocat/example.git",
        ],
    )?;
    std::fs::write(dir.join("base.txt"), "base\n")?;
    run_git(dir, &["add", "base.txt"])?;
    run_git(dir, &["commit", "-m", "Initial commit"])?;

    run_git(dir, &["checkout", "-b", "feat"])?;
    std::fs::write(dir.join("feat.txt"), "feature\n")?;
    run_git(dir, &["add", "feat.txt"])?;
    run_git(
        dir,
        &[
            "commit",
            "-m",
            "Add -C flag support\n\nTarget external repositories without cd chains.",
        ],
    )?;
    Ok(())
}

#[test]
fn c_flag_targets_external_repository_for_render() -> Result<(), Box<dyn std::error::Error>> {
    let repo_dir = tempfile::tempdir()?;
    let outside_dir = tempfile::tempdir()?;
    init_sample_repo(repo_dir.path())?;

    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(outside_dir.path())
        .arg("-C")
        .arg(repo_dir.path())
        .arg("render")
        .output()?;

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("Add -C flag support\n\n"));
    assert!(stdout.contains("Target external repositories without cd chains."));
    Ok(())
}

#[test]
fn c_flag_targets_external_worktree_with_chained_relative_paths()
-> Result<(), Box<dyn std::error::Error>> {
    let repo_dir = tempfile::tempdir()?;
    let worktrees_parent = tempfile::tempdir()?;
    let outside_dir = tempfile::tempdir()?;
    init_sample_repo(repo_dir.path())?;

    let wt_path = worktrees_parent.path().join("wt-branch");
    let wt_path_str = wt_path
        .to_str()
        .ok_or("temporary worktree path is not valid UTF-8")?;
    run_git(
        repo_dir.path(),
        &["worktree", "add", "-b", "wt-feat", wt_path_str, "master"],
    )?;
    std::fs::write(wt_path.join("wt.txt"), "worktree change\n")?;
    run_git(&wt_path, &["add", "wt.txt"])?;
    run_git(
        &wt_path,
        &[
            "commit",
            "-m",
            "Worktree feature commit\n\nRendered via chained -C flags.",
        ],
    )?;

    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(outside_dir.path())
        .arg("-C")
        .arg(worktrees_parent.path())
        .args(["-C", "wt-branch", "render"])
        .output()?;

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("Worktree feature commit\n\n"));
    assert!(stdout.contains("Rendered via chained -C flags."));
    Ok(())
}

#[test]
fn c_flag_empty_path_leaves_working_directory_unchanged() -> Result<(), Box<dyn std::error::Error>>
{
    let repo_dir = tempfile::tempdir()?;
    init_sample_repo(repo_dir.path())?;

    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(repo_dir.path())
        .args(["-C", "", "render"])
        .output()?;

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("Add -C flag support\n\n"));
    Ok(())
}

#[test]
fn c_flag_fails_with_exit_code_2_for_nonexistent_directory()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let missing = dir.path().join("does-not-exist");

    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .arg("-C")
        .arg(&missing)
        .arg("render")
        .output()?;

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("cannot change to"),
        "unexpected stderr: {stderr}"
    );
    Ok(())
}

#[test]
fn c_flag_discovers_repo_for_status_from_external_directory()
-> Result<(), Box<dyn std::error::Error>> {
    let repo_dir = tempfile::tempdir()?;
    let outside_dir = tempfile::tempdir()?;
    init_sample_repo(repo_dir.path())?;

    // Without -C, running `status` outside any repo fails at repo discovery (exit 2).
    let without_c = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(outside_dir.path())
        .arg("status")
        .env_clear()
        .env("HOME", outside_dir.path())
        .env("XDG_CONFIG_HOME", outside_dir.path())
        .output()?;
    assert_eq!(without_c.status.code(), Some(2));

    // With -C, `status` discovers `octocat/example` and advances past repo discovery
    // to token resolution (exit 1 when no token is configured).
    let with_c = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(outside_dir.path())
        .arg("-C")
        .arg(repo_dir.path())
        .arg("status")
        .env_clear()
        .env("HOME", outside_dir.path())
        .env("XDG_CONFIG_HOME", outside_dir.path())
        .output()?;
    assert_eq!(
        with_c.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&with_c.stderr)
    );
    let stderr = String::from_utf8_lossy(&with_c.stderr);
    assert!(
        !stderr.contains("failed to discover git repository"),
        "unexpected stderr: {stderr}"
    );
    Ok(())
}
