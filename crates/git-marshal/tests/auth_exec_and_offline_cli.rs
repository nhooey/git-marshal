#![forbid(unsafe_code)]

mod common;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use common::run_git;

fn write_executable(path: &Path, script: &str) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::write(path, script)?;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms)?;
    Ok(())
}

#[test]
fn auth_exec_injects_token_unsets_gh_token_on_merge_and_forwards_exit_code()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&bin_dir)?;

    let secretspec_file = dir.path().join("secretspec.toml");
    std::fs::write(
        &secretspec_file,
        include_str!("fixtures/auth-exec/secretspec.toml"),
    )?;

    let stub_secretspec = bin_dir.join("secretspec");
    write_executable(
        &stub_secretspec,
        include_str!("fixtures/auth-exec/stub-secretspec.sh"),
    )?;

    let probe_child = bin_dir.join("probe-child");
    write_executable(
        &probe_child,
        include_str!("fixtures/auth-exec/probe-child.sh"),
    )?;

    let path_env = format!("{}:/bin:/usr/bin", bin_dir.display());

    // 1. Standard scope: falls back to stub secretspec, emits stderr notice without token,
    // injects GITHUB_TOKEN, and forwards non-zero exit code 42.
    let std_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", &path_env)
        .args([
            "auth",
            "exec",
            "--reason",
            "check child",
            "--",
            &probe_child.display().to_string(),
            "hello",
            "42",
        ])
        .output()?;

    assert_eq!(std_out.status.code(), Some(42));
    let std_stdout = String::from_utf8_lossy(&std_out.stdout);
    let std_stderr = String::from_utf8_lossy(&std_out.stderr);
    assert!(std_stdout.contains("GITHUB_TOKEN=stub-standard-secret-abc"));
    assert!(std_stdout.contains("ARG=hello"));
    assert!(std_stderr.contains("auth: reading GITHUB_TOKEN via secretspec"));
    assert!(std_stderr.contains("profile=default"));
    assert!(std_stderr.contains("reason=\"check child\""));
    assert!(!std_stderr.contains("stub-standard-secret-abc"));

    // 2. Merge scope with GH_TOKEN set in parent env: skips GH_TOKEN, invokes merge profile,
    // injects merge GITHUB_TOKEN, unsets GH_TOKEN in child env, and respects --quiet.
    let merge_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", &path_env)
        .env("GH_TOKEN", "everyday-non-merge-token")
        .args([
            "auth",
            "exec",
            "--scope",
            "merge",
            "--quiet",
            "--",
            &probe_child.display().to_string(),
            "merge-arg",
            "0",
        ])
        .output()?;

    assert_eq!(merge_out.status.code(), Some(0));
    let merge_stdout = String::from_utf8_lossy(&merge_out.stdout);
    let merge_stderr = String::from_utf8_lossy(&merge_out.stderr);
    assert!(merge_stdout.contains("GITHUB_TOKEN=stub-merge-secret-xyz"));
    assert!(merge_stdout.contains("GH_TOKEN=<unset>"));
    assert!(merge_stdout.contains("ARG=merge-arg"));
    assert!(merge_stderr.is_empty());

    // 3. Standard scope with inherited `GH_TOKEN=credentinel-placeholder`: env rejects the
    // placeholder, falls through to secretspec, strips GH_TOKEN, and injects GITHUB_TOKEN.
    let placeholder_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", &path_env)
        .env("GH_TOKEN", "credentinel-placeholder")
        .args([
            "auth",
            "exec",
            "--reason",
            "placeholder fallback",
            "--",
            &probe_child.display().to_string(),
            "fallback-arg",
            "0",
        ])
        .output()?;

    assert_eq!(placeholder_out.status.code(), Some(0));
    let ph_stdout = String::from_utf8_lossy(&placeholder_out.stdout);
    let ph_stderr = String::from_utf8_lossy(&placeholder_out.stderr);
    assert!(ph_stdout.contains("GITHUB_TOKEN=stub-standard-secret-abc"));
    assert!(ph_stdout.contains("GH_TOKEN=<unset>"));
    assert!(ph_stdout.contains("ARG=fallback-arg"));
    assert!(ph_stderr.contains("auth: reading GITHUB_TOKEN via secretspec"));
    Ok(())
}

#[test]
fn auth_exec_validates_config_even_when_gh_token_is_set() -> Result<(), Box<dyn std::error::Error>>
{
    let dir = tempfile::tempdir()?;
    std::fs::write(
        dir.path().join(".git-marshal.yaml"),
        "unknown-field: true\n",
    )?;

    let out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .env("GH_TOKEN", "everyday-token")
        .args(["auth", "exec", "--", "true"])
        .output()?;

    assert_eq!(out.status.code(), Some(1));
    assert!(!out.stderr.is_empty());
    Ok(())
}

#[test]
fn offline_subcommands_succeed_with_empty_env_and_no_secretspec_on_path()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;

    // Prepare a real local git repository for `render`.
    let repo_dir = dir.path().join("repo");
    std::fs::create_dir_all(&repo_dir)?;
    run_git(&repo_dir, &["init", "-b", "master"])?;
    run_git(
        &repo_dir,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/octocat/example.git",
        ],
    )?;
    std::fs::write(repo_dir.join("a.txt"), "base\n")?;
    run_git(&repo_dir, &["add", "a.txt"])?;
    run_git(&repo_dir, &["commit", "-m", "Initial commit"])?;
    run_git(&repo_dir, &["checkout", "-b", "feat"])?;
    std::fs::write(repo_dir.join("b.txt"), "feat\n")?;
    run_git(&repo_dir, &["add", "b.txt"])?;
    run_git(
        &repo_dir,
        &["commit", "-m", "Add offline test\n\nBody text."],
    )?;

    // 1. `render`
    let render_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&repo_dir)
        .env_clear()
        .arg("render")
        .output()?;
    assert!(
        render_out.status.success(),
        "render stderr: {}",
        String::from_utf8_lossy(&render_out.stderr)
    );
    assert!(String::from_utf8_lossy(&render_out.stdout).starts_with("Add offline test\n\n"));

    // 2. `guard`
    let mut guard_child = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .arg("guard")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = guard_child.stdin.take() {
        stdin.write_all(br#"{"tool_input":{"command":"git status"}}"#)?;
    }
    let guard_out = guard_child.wait_with_output()?;
    assert!(
        guard_out.status.success(),
        "guard stderr: {}",
        String::from_utf8_lossy(&guard_out.stderr)
    );

    // 3. `stack status`
    let plan_path = dir.path().join("plan.json");
    let journal_path = dir.path().join("journal.jsonl");
    std::fs::write(
        &plan_path,
        include_str!("fixtures/auth-exec/stack-plan.json"),
    )?;
    std::fs::write(&journal_path, "")?;
    let stack_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .args([
            "stack",
            "status",
            "--plan",
            &plan_path.display().to_string(),
            "--journal",
            &journal_path.display().to_string(),
        ])
        .output()?;
    assert!(
        stack_out.status.success(),
        "stack status stderr: {}",
        String::from_utf8_lossy(&stack_out.stderr)
    );

    // 4. `config show`
    let config_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&repo_dir)
        .env_clear()
        .args(["config", "show"])
        .output()?;
    assert!(
        config_out.status.success(),
        "config show stderr: {}",
        String::from_utf8_lossy(&config_out.stderr)
    );
    let config_stdout = String::from_utf8_lossy(&config_out.stdout);
    assert!(config_stdout.contains("plugins:"));
    assert!(config_stdout.contains("capabilities:"));
    Ok(())
}

#[test]
fn auth_exec_merge_resolves_op_on_path_in_get_and_run_modes()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let bin_dir = dir.path().join("bin");
    let fake_home = dir.path().join("home");
    let fallback_bin = fake_home.join(".local").join("bin");
    std::fs::create_dir_all(&bin_dir)?;
    std::fs::create_dir_all(&fallback_bin)?;

    std::fs::write(
        dir.path().join("secretspec.toml"),
        include_str!("fixtures/auth-exec/secretspec.toml"),
    )?;
    write_executable(
        &bin_dir.join("secretspec"),
        include_str!("fixtures/auth-exec/stub-secretspec-require-op.sh"),
    )?;
    write_executable(
        &fallback_bin.join("op"),
        include_str!("fixtures/auth-exec/stub-op.sh"),
    )?;
    let probe_child = bin_dir.join("probe-child");
    write_executable(
        &probe_child,
        include_str!("fixtures/auth-exec/probe-child.sh"),
    )?;

    let path_env = format!("{}:/bin:/usr/bin", bin_dir.display());
    let record_file = dir.path().join("resolved-op.txt");

    // 1. Default `elevation: get`: `op` is absent from PATH, resolved via fallback dir.
    let get_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .env("HOME", &fake_home)
        .env("PATH", &path_env)
        .env("GH_TOKEN", "everyday-token")
        .env("STUB_OP_RECORD_FILE", &record_file)
        .args([
            "auth",
            "exec",
            "--scope",
            "merge",
            "--quiet",
            "--",
            &probe_child.display().to_string(),
            "ready-undo",
            "0",
        ])
        .output()?;
    assert_eq!(
        get_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&get_out.stderr)
    );
    let get_stdout = String::from_utf8_lossy(&get_out.stdout);
    assert!(get_stdout.contains("GITHUB_TOKEN=stub-merge-secret-from-op"));
    assert!(get_stdout.contains("GH_TOKEN=<unset>"));
    assert!(get_stdout.contains("ARG=ready-undo"));
    let resolved_op = std::fs::read_to_string(&record_file)?;
    assert!(!resolved_op.trim().is_empty());

    // 2. `elevation: run`: `secretspec run` wrapper also gets `op` resolved on PATH.
    let run_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .env("HOME", &fake_home)
        .env("PATH", &path_env)
        .env("GH_TOKEN", "everyday-token")
        .args([
            "--set",
            "plugins.secretspec.elevation=\"run\"",
            "auth",
            "exec",
            "--scope",
            "merge",
            "--quiet",
            "--",
            &probe_child.display().to_string(),
            "ready-run",
            "0",
        ])
        .output()?;
    assert_eq!(
        run_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&run_out.stderr)
    );
    let run_stdout = String::from_utf8_lossy(&run_out.stdout);
    assert!(run_stdout.contains("GITHUB_TOKEN=stub-merge-secret-from-op"));
    assert!(run_stdout.contains("GH_TOKEN=<unset>"));
    assert!(run_stdout.contains("ARG=ready-run"));

    // 3. When `op` is already on caller PATH, caller PATH takes strict precedence.
    let caller_op = bin_dir.join("op");
    write_executable(&caller_op, include_str!("fixtures/auth-exec/stub-op.sh"))?;
    let caller_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .env("HOME", &fake_home)
        .env("PATH", &path_env)
        .env("STUB_OP_RECORD_FILE", &record_file)
        .args([
            "auth",
            "exec",
            "--scope",
            "merge",
            "--quiet",
            "--",
            &probe_child.display().to_string(),
            "caller-op",
            "0",
        ])
        .output()?;
    assert_eq!(caller_out.status.code(), Some(0));
    assert_eq!(
        std::fs::read_to_string(&record_file)?.trim(),
        caller_op.display().to_string()
    );
    Ok(())
}
