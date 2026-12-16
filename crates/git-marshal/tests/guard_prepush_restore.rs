#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Parser as _;
use git_marshal::body::guard::{GuardMode, mode_from_preferences};
use git_marshal::cli::Cli;
use git_marshal::guard::evaluate_guard_payload;
use git_marshal::guard::pre_push::{
    LocalNoiseCommitReader, NoiseCommitReader, PrePushRefUpdate, evaluate_pre_push,
    parse_pre_push_stdin,
};
use git_marshal::guard::restore::{GitStatusChecker, StatusChecker, evaluate_restore_guard};

fn read_fixture(name: &str) -> Result<String, Box<dyn std::error::Error>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("guard")
        .join(name);
    Ok(std::fs::read_to_string(path)?)
}

struct FakeStatusChecker {
    bytes: Vec<u8>,
}

impl StatusChecker for FakeStatusChecker {
    fn porcelain_status(&self, _repo_dir: &Path, _paths: &[String]) -> Result<Vec<u8>, String> {
        Ok(self.bytes.clone())
    }
}

struct FakeNoiseReader {
    commits: Vec<(String, String)>,
}

impl NoiseCommitReader for FakeNoiseReader {
    fn read_unpushed_commits(&self, _repo_dir: &Path) -> Result<Vec<(String, String)>, String> {
        Ok(self.commits.clone())
    }

    fn read_range_commits(
        &self,
        _repo_dir: &Path,
        _base_rev: &str,
        _head_rev: &str,
    ) -> Result<Vec<(String, String)>, String> {
        Ok(self.commits.clone())
    }
}

fn run_git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
    let status = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(args)
        .status()?;
    if !status.success() {
        return Err(format!("git {args:?} failed").into());
    }
    Ok(())
}

#[test]
fn dual_vocabulary_claude_and_antigravity_payloads_and_modes()
-> Result<(), Box<dyn std::error::Error>> {
    let claude = read_fixture("claude-gh-pr-create-fill.json")?;
    let antigravity = read_fixture("antigravity-gh-pr-create-fill.json")?;
    let non_shell = read_fixture("antigravity-non-shell.json")?;

    let clean_status = FakeStatusChecker { bytes: Vec::new() };
    let no_noise = FakeNoiseReader {
        commits: Vec::new(),
    };
    let cwd = Path::new(".");

    for payload in [&claude, &antigravity] {
        let block = evaluate_guard_payload(
            payload,
            GuardMode::Block,
            cwd,
            Some("master"),
            &clean_status,
            &no_noise,
        );
        assert!(
            block
                .as_deref()
                .is_some_and(|out| out.contains("\"permissionDecision\":\"deny\""))
        );

        let remind = evaluate_guard_payload(
            payload,
            GuardMode::Remind,
            cwd,
            Some("master"),
            &clean_status,
            &no_noise,
        );
        assert!(
            remind
                .as_deref()
                .is_some_and(|out| out.contains("\"additionalContext\""))
        );

        assert_eq!(
            evaluate_guard_payload(
                payload,
                GuardMode::Off,
                cwd,
                Some("master"),
                &clean_status,
                &no_noise,
            ),
            None
        );
    }

    assert_eq!(
        evaluate_guard_payload(
            &non_shell,
            GuardMode::Block,
            cwd,
            Some("master"),
            &clean_status,
            &no_noise,
        ),
        None
    );

    assert_eq!(
        mode_from_preferences(&["- Write guard: block\n".to_owned()]),
        GuardMode::Block
    );
    assert_eq!(
        mode_from_preferences(&["- Write guard: deny\n".to_owned()]),
        GuardMode::Block
    );
    assert_eq!(
        mode_from_preferences(&["- Write guard: remind\n".to_owned()]),
        GuardMode::Remind
    );
    assert_eq!(
        mode_from_preferences(&["- Write guard: off\n".to_owned()]),
        GuardMode::Off
    );

    // CLI accepts `block`, legacy `deny`, `remind`, and `off`.
    for mode_word in ["block", "deny", "remind", "off"] {
        Cli::try_parse_from(["git-marshal", "guard", "--mode", mode_word])?;
    }
    Cli::try_parse_from([
        "git-marshal",
        "pre-push",
        "origin",
        "git@github.com:a/b.git",
    ])?;
    Ok(())
}

#[test]
fn pre_push_reminds_on_feature_branch_and_blocks_on_default_or_open_pr() {
    let reader = FakeNoiseReader {
        commits: vec![
            (
                "11111112222222".to_owned(),
                "fixup! Adjust parser".to_owned(),
            ),
            (
                "33333334444444".to_owned(),
                "squash! Clean helper".to_owned(),
            ),
            (
                "55555556666666".to_owned(),
                "amend! Tighten docs".to_owned(),
            ),
        ],
    };

    let feature_updates = parse_pre_push_stdin(
        "refs/heads/feature-x 55555556666666 refs/heads/feature-x 0000000000000000000000000000000000000000\n",
    );
    assert_eq!(feature_updates.len(), 1);

    let feature_outcome = evaluate_pre_push(
        Path::new("."),
        &feature_updates,
        Some("master"),
        "origin/master",
        false,
        &reader,
    );
    assert!(!feature_outcome.should_block);
    assert_eq!(feature_outcome.messages.len(), 3);
    assert!(
        feature_outcome
            .messages
            .iter()
            .all(|msg| msg.starts_with("commit-msg (`git-hygiene-and-workflows`): "))
    );

    // Feature branch WITH open PR blocks.
    let open_pr_outcome = evaluate_pre_push(
        Path::new("."),
        &feature_updates,
        Some("master"),
        "origin/master",
        true,
        &reader,
    );
    assert!(open_pr_outcome.should_block);
    assert_eq!(open_pr_outcome.messages.len(), 3);

    // Default branch (`master` or `main`) blocks even without an open PR.
    let default_updates = vec![PrePushRefUpdate {
        local_ref: "refs/heads/master".to_owned(),
        local_oid: "55555556666666".to_owned(),
        remote_ref: "refs/heads/master".to_owned(),
        remote_oid: "00000001111111".to_owned(),
    }];
    let default_outcome = evaluate_pre_push(
        Path::new("."),
        &default_updates,
        Some("master"),
        "origin/master",
        false,
        &reader,
    );
    assert!(default_outcome.should_block);
    assert_eq!(default_outcome.messages.len(), 3);
}

#[test]
fn pretooluse_git_push_reminds_on_noise_commits_for_both_harnesses()
-> Result<(), Box<dyn std::error::Error>> {
    let claude_push = read_fixture("claude-git-push.json")?;
    let agy_push = read_fixture("antigravity-git-push.json")?;
    let clean_status = FakeStatusChecker { bytes: Vec::new() };
    let noise_reader = FakeNoiseReader {
        commits: vec![(
            "abcdef1234567".to_owned(),
            "fixup! Unify commit policy".to_owned(),
        )],
    };

    for payload in [&claude_push, &agy_push] {
        let out = evaluate_guard_payload(
            payload,
            GuardMode::Block,
            Path::new("."),
            Some("master"),
            &clean_status,
            &noise_reader,
        );
        let Some(rendered) = out else {
            return Err("expected PreToolUse git push reminder".into());
        };
        assert!(rendered.contains("\"additionalContext\""));
        assert!(!rendered.contains("\"permissionDecision\""));
        assert!(rendered.contains("fixup!"));
    }

    Ok(())
}

#[test]
fn restore_guard_blocks_dirty_files_and_allows_clean_staged_and_globs()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    run_git(dir.path(), &["init", "-b", "master"])?;
    std::fs::write(dir.path().join("tracked.txt"), "initial\n")?;
    run_git(dir.path(), &["add", "tracked.txt"])?;
    run_git(dir.path(), &["commit", "-m", "Initial commit"])?;

    let restore_payload = read_fixture("claude-git-restore.json")?;
    let staged_payload = read_fixture("claude-git-restore-staged.json")?;
    let checkout_payload = read_fixture("antigravity-git-checkout-paths.json")?;
    let glob_payload = read_fixture("claude-git-restore-glob.json")?;

    let checker = GitStatusChecker;
    let no_noise = FakeNoiseReader {
        commits: Vec::new(),
    };

    // Clean tracked file -> allowed for both `git restore` and `git checkout HEAD --`.
    assert_eq!(
        evaluate_guard_payload(
            &restore_payload,
            GuardMode::Block,
            dir.path(),
            Some("master"),
            &checker,
            &no_noise,
        ),
        None
    );
    assert_eq!(
        evaluate_guard_payload(
            &checkout_payload,
            GuardMode::Block,
            dir.path(),
            Some("master"),
            &checker,
            &no_noise,
        ),
        None
    );

    // Dirty tracked file -> blocked with `git diff -- tracked.txt`.
    std::fs::write(dir.path().join("tracked.txt"), "modified\n")?;
    let blocked_restore = evaluate_guard_payload(
        &restore_payload,
        GuardMode::Block,
        dir.path(),
        Some("master"),
        &checker,
        &no_noise,
    );
    assert!(blocked_restore.as_deref().is_some_and(|out| {
        out.contains("\"permissionDecision\":\"deny\"") && out.contains("git diff -- tracked.txt")
    }));

    let blocked_checkout = evaluate_guard_payload(
        &checkout_payload,
        GuardMode::Block,
        dir.path(),
        Some("master"),
        &checker,
        &no_noise,
    );
    assert!(blocked_checkout.as_deref().is_some_and(|out| {
        out.contains("\"permissionDecision\":\"deny\"") && out.contains("git diff -- tracked.txt")
    }));

    // `--staged` alone -> allowed even when file is dirty.
    assert_eq!(
        evaluate_guard_payload(
            &staged_payload,
            GuardMode::Block,
            dir.path(),
            Some("master"),
            &checker,
            &no_noise,
        ),
        None
    );

    // Glob path -> skipped by restore guard.
    assert_eq!(
        evaluate_guard_payload(
            &glob_payload,
            GuardMode::Block,
            dir.path(),
            Some("master"),
            &checker,
            &no_noise,
        ),
        None
    );

    // `-C <dir>` targets the external dirty repo from a different base cwd.
    let outside = tempfile::tempdir()?;
    let cmd_with_c = format!("git -C {} restore tracked.txt", dir.path().display());
    let blocked_with_c = evaluate_restore_guard(&cmd_with_c, outside.path(), &checker);
    assert!(
        blocked_with_c
            .as_deref()
            .is_some_and(|msg| msg.contains("git diff -- tracked.txt"))
    );

    // Verify LocalNoiseCommitReader against a real commit containing `fixup!`.
    run_git(dir.path(), &["checkout", "-b", "feat"])?;
    std::fs::write(dir.path().join("tracked.txt"), "fixup edit\n")?;
    run_git(dir.path(), &["add", "tracked.txt"])?;
    run_git(dir.path(), &["commit", "-m", "fixup! Initial commit"])?;

    let unpushed = LocalNoiseCommitReader.read_unpushed_commits(dir.path())?;
    assert_eq!(unpushed.len(), 1);
    assert!(unpushed[0].1.starts_with("fixup!"));

    let _unused: PathBuf = dir.path().to_path_buf();
    Ok(())
}
