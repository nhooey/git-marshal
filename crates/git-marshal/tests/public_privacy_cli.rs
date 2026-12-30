#![forbid(unsafe_code)]

mod common;

use std::path::Path;
use std::process::Command;

use common::run_git;
use git_marshal::merge::plan::model::{GateName, GateResult, MergePlan, PrOutcome};

fn init_repo_with_origin(dir: &Path, origin_url: &str) -> Result<(), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(dir)?;
    run_git(dir, &["init", "-b", "master"])?;
    run_git(dir, &["remote", "add", "origin", origin_url])?;
    std::fs::write(dir.join("README.md"), "# demo\n")?;
    run_git(dir, &["add", "README.md"])?;
    run_git(dir, &["commit", "-m", "Initial commit"])?;
    Ok(())
}

fn write_user_config(fake_home: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let cfg_dir = fake_home.join(".config").join("git-marshal");
    std::fs::create_dir_all(&cfg_dir)?;
    std::fs::write(
        cfg_dir.join("config.yaml"),
        include_str!("fixtures/privacy/user-config.yaml"),
    )?;
    Ok(())
}

#[test]
fn commit_msg_blocks_public_privacy_leaks_and_exempts_confirmed_private_repos()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let fake_home = dir.path().join("home");
    write_user_config(&fake_home)?;

    let public_repo = dir.path().join("public-cli");
    init_repo_with_origin(&public_repo, "git@github.com:acme/public-cli.git")?;

    let leaky_msg = dir.path().join("leaky.txt");
    std::fs::write(
        &leaky_msg,
        "Align helper with acme-private-ops\n\nVerified in `/Users/alice/code/project`.\n",
    )?;

    // 1. Public repo blocks both private repo slug and local home path without --strict.
    let public_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&public_repo)
        .env_clear()
        .env("HOME", &fake_home)
        .args(["commit-msg"])
        .arg(&leaky_msg)
        .output()?;
    assert_eq!(public_out.status.code(), Some(1));
    let public_stderr = String::from_utf8_lossy(&public_out.stderr);
    assert!(public_stderr.contains("commit-msg (`git-hygiene-and-workflows`): "));
    assert!(public_stderr.contains("acme-private-ops"));
    assert!(public_stderr.contains("/Users/alice"));

    // 2. Clean commit with allowlisted generic placeholders passes cleanly.
    let clean_msg = dir.path().join("clean.txt");
    std::fs::write(
        &clean_msg,
        "Document portable home paths\n\nUse `~/code` or `/Users/<user>/repo` and `/home/user/work`.\n",
    )?;
    let clean_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&public_repo)
        .env_clear()
        .env("HOME", &fake_home)
        .args(["commit-msg"])
        .arg(&clean_msg)
        .output()?;
    assert!(
        clean_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&clean_out.stderr)
    );

    // 3. Confirmed private repo via `private-repositories` in user config passes.
    let private_repo = dir.path().join("acme-private-ops");
    init_repo_with_origin(&private_repo, "git@github.com:acme/acme-private-ops.git")?;
    let private_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&private_repo)
        .env_clear()
        .env("HOME", &fake_home)
        .args(["commit-msg"])
        .arg(&leaky_msg)
        .output()?;
    assert!(
        private_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&private_out.stderr)
    );

    // 4. Confirmed private repo via cached visibility under XDG_CACHE_HOME passes.
    let cached_repo = dir.path().join("cached-private");
    init_repo_with_origin(&cached_repo, "git@github.com:acme/cached-private.git")?;
    let xdg_cache = dir.path().join("cache");
    std::fs::create_dir_all(xdg_cache.join("git-marshal"))?;
    std::fs::write(
        xdg_cache.join("git-marshal").join("repo-visibility.json"),
        "{\n  \"acme/cached-private\": \"private\"\n}\n",
    )?;
    let cached_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&cached_repo)
        .env_clear()
        .env("HOME", &fake_home)
        .env("XDG_CACHE_HOME", &xdg_cache)
        .args(["commit-msg"])
        .arg(&leaky_msg)
        .output()?;
    assert!(
        cached_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&cached_out.stderr)
    );

    // 5. Confirmed private repo via local `git config git-marshal.visibility private` passes.
    let git_cfg_repo = dir.path().join("git-cfg-private");
    init_repo_with_origin(&git_cfg_repo, "git@github.com:acme/local-private.git")?;
    run_git(
        &git_cfg_repo,
        &["config", "--local", "git-marshal.visibility", "private"],
    )?;
    let git_cfg_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&git_cfg_repo)
        .env_clear()
        .env("HOME", &fake_home)
        .args(["commit-msg"])
        .arg(&leaky_msg)
        .output()?;
    assert!(
        git_cfg_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&git_cfg_out.stderr)
    );

    // 6. Private repo staged for public release STILL blocks leaks.
    let staged_repo = dir.path().join("staged-public-tool");
    init_repo_with_origin(&staged_repo, "git@github.com:acme/staged-public-tool.git")?;
    run_git(
        &staged_repo,
        &["config", "--local", "git-marshal.visibility", "private"],
    )?;
    let staged_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&staged_repo)
        .env_clear()
        .env("HOME", &fake_home)
        .args(["commit-msg"])
        .arg(&leaky_msg)
        .output()?;
    assert_eq!(staged_out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&staged_out.stderr).contains("acme-private-ops"));

    // 7. Flat `GIT_MARSHAL_PRIVATE_REPOS` env override blocks even without config.yaml.
    let env_msg = dir.path().join("env-leak.txt");
    std::fs::write(
        &env_msg,
        "Coordinate with env-only-private\n\nKeep runtime env denylist active.\n",
    )?;
    let env_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&public_repo)
        .env_clear()
        .env("GIT_MARSHAL_PRIVATE_REPOS", "env-only-private, other-priv")
        .args(["commit-msg"])
        .arg(&env_msg)
        .output()?;
    assert_eq!(env_out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&env_out.stderr).contains("env-only-private"));
    Ok(())
}

#[test]
fn check_commits_and_render_enforce_public_privacy_and_exempt_private_repos()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let fake_home = dir.path().join("home");
    write_user_config(&fake_home)?;

    // Public repo with leaking branch commit -> check-commits exits 1, render exits 2.
    let public_repo = dir.path().join("public-repo");
    init_repo_with_origin(&public_repo, "git@github.com:acme/public-cli.git")?;
    run_git(&public_repo, &["checkout", "-b", "feat-leak"])?;
    std::fs::write(public_repo.join("a.txt"), "one\n")?;
    run_git(&public_repo, &["add", "a.txt"])?;
    run_git(
        &public_repo,
        &[
            "commit",
            "-m",
            "Mirror acme-private-ops config\n\nTested in `/home/bob/work/repo`.",
        ],
    )?;

    let check_pub = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&public_repo)
        .env_clear()
        .env("HOME", &fake_home)
        .args(["check-commits", "--range", "master..HEAD"])
        .output()?;
    assert_eq!(check_pub.status.code(), Some(1));
    let check_stderr = String::from_utf8_lossy(&check_pub.stderr);
    assert!(check_stderr.contains("acme-private-ops"));
    assert!(check_stderr.contains("/home/bob"));

    let render_pub = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&public_repo)
        .env_clear()
        .env("HOME", &fake_home)
        .args(["render"])
        .output()?;
    assert_eq!(render_pub.status.code(), Some(2));
    assert!(render_pub.stdout.is_empty());
    let render_stderr = String::from_utf8_lossy(&render_pub.stderr);
    assert!(render_stderr.contains("public-repository privacy leak"));
    assert!(render_stderr.contains("acme-private-ops"));

    // Confirmed private repo with the same commit passes both check-commits and render.
    let private_repo = dir.path().join("private-repo");
    init_repo_with_origin(&private_repo, "git@github.com:acme/acme-private-ops.git")?;
    run_git(&private_repo, &["checkout", "-b", "feat-priv"])?;
    std::fs::write(private_repo.join("a.txt"), "one\n")?;
    run_git(&private_repo, &["add", "a.txt"])?;
    run_git(
        &private_repo,
        &[
            "commit",
            "-m",
            "Mirror acme-private-ops config\n\nTested in `/home/bob/work/repo`.",
        ],
    )?;

    let check_priv = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&private_repo)
        .env_clear()
        .env("HOME", &fake_home)
        .args(["check-commits", "--range", "master..HEAD"])
        .output()?;
    assert!(
        check_priv.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&check_priv.stderr)
    );

    let render_priv = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&private_repo)
        .env_clear()
        .env("HOME", &fake_home)
        .args(["render"])
        .output()?;
    assert!(
        render_priv.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&render_priv.stderr)
    );
    Ok(())
}

#[test]
fn merge_plan_cli_blocks_public_and_unknown_leaks_while_passing_confirmed_private()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let fake_home = dir.path().join("home");
    write_user_config(&fake_home)?;

    let facts_path = dir.path().join("merge-facts.json");
    std::fs::write(
        &facts_path,
        include_str!("fixtures/privacy/merge-facts.json"),
    )?;

    let plan_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .env("HOME", &fake_home)
        .args(["merge", "plan", "--facts"])
        .arg(&facts_path)
        .output()?;
    assert!(
        plan_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&plan_out.stderr)
    );

    let plan: MergePlan = serde_json::from_slice(&plan_out.stdout)?;
    assert_eq!(plan.pull_requests.len(), 3);

    // Public repo naming `acme-private-ops` -> Waits with `public-privacy-leak`.
    let public_pr = plan
        .pull_requests
        .iter()
        .find(|pr| pr.repository == "acme/public-cli")
        .ok_or("missing acme/public-cli PR")?;
    assert_eq!(public_pr.outcome, PrOutcome::Waits);
    let public_gate = public_pr
        .gates
        .iter()
        .find(|g| g.gate == GateName::MessageFormat)
        .ok_or("missing MessageFormat gate")?;
    assert_eq!(public_gate.result, GateResult::Waits);
    assert!(
        public_gate
            .offences
            .iter()
            .any(|o| o.problem == "public-privacy-leak" && o.detail.contains("acme-private-ops"))
    );

    // Confirmed private repo (`isPrivate: true`) -> Ready.
    let private_pr = plan
        .pull_requests
        .iter()
        .find(|pr| pr.repository == "acme/acme-private-ops")
        .ok_or("missing acme/acme-private-ops PR")?;
    assert_eq!(private_pr.outcome, PrOutcome::Ready);

    // Unknown-visibility repo leaking `/Users/alice` -> fails closed (Waits).
    let unknown_pr = plan
        .pull_requests
        .iter()
        .find(|pr| pr.repository == "acme/unknown-repo")
        .ok_or("missing acme/unknown-repo PR")?;
    assert_eq!(unknown_pr.outcome, PrOutcome::Waits);
    let unknown_gate = unknown_pr
        .gates
        .iter()
        .find(|g| g.gate == GateName::MessageFormat)
        .ok_or("missing MessageFormat gate")?;
    assert!(
        unknown_gate
            .offences
            .iter()
            .any(|o| o.problem == "public-privacy-leak" && o.detail.contains("/Users/alice"))
    );

    // Running `merge plan` from a private control repo whose `.git-marshal.yaml`
    // sets `privacy.visibility: off` must NOT leak into other repos in `facts.json`.
    let control_repo = dir.path().join("private-control-repo");
    std::fs::create_dir_all(&control_repo)?;
    std::fs::write(
        control_repo.join(".git-marshal.yaml"),
        "privacy:\n  visibility: off\n",
    )?;
    let isolated_out = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(&control_repo)
        .env_clear()
        .env("HOME", &fake_home)
        .args(["merge", "plan", "--facts"])
        .arg(&facts_path)
        .output()?;
    assert!(
        isolated_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&isolated_out.stderr)
    );
    let isolated_plan: MergePlan = serde_json::from_slice(&isolated_out.stdout)?;
    assert_eq!(
        isolated_plan
            .pull_requests
            .iter()
            .find(|pr| pr.repository == "acme/public-cli")
            .ok_or("missing acme/public-cli PR in isolated plan")?
            .outcome,
        PrOutcome::Waits
    );
    assert_eq!(
        isolated_plan
            .pull_requests
            .iter()
            .find(|pr| pr.repository == "acme/unknown-repo")
            .ok_or("missing acme/unknown-repo PR in isolated plan")?
            .outcome,
        PrOutcome::Waits
    );
    assert_eq!(
        isolated_plan
            .pull_requests
            .iter()
            .find(|pr| pr.repository == "acme/acme-private-ops")
            .ok_or("missing acme/acme-private-ops PR in isolated plan")?
            .outcome,
        PrOutcome::Ready
    );
    Ok(())
}
