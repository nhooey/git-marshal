#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use git_marshal::body::guard::GuardMode;
use git_marshal::guard::branch_name::BranchListReader;
use git_marshal::guard::evaluate_guard_payload_full;
use git_marshal::guard::pre_push::{NoiseCommitReader, parse_pre_push_stdin};
use git_marshal::guard::push_mode::{
    GitPushModeEdge, LocalPushContext, PrePushModeDecision, PushMode, PushModeEdge,
    evaluate_pre_push_mode, push_mode_from_preferences,
};
use git_marshal::guard::restore::StatusChecker;
use git_marshal_core::push::PushDefault;

fn read_fixture(dir: &str, name: &str) -> Result<String, Box<dyn std::error::Error>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(dir)
        .join(name);
    Ok(std::fs::read_to_string(path)?)
}

struct CleanStatus;
impl StatusChecker for CleanStatus {
    fn porcelain_status(&self, _repo_dir: &Path, _paths: &[String]) -> Result<Vec<u8>, String> {
        Ok(Vec::new())
    }
}

struct NoNoise;
impl NoiseCommitReader for NoNoise {
    fn read_unpushed_commits(&self, _repo_dir: &Path) -> Result<Vec<(String, String)>, String> {
        Ok(Vec::new())
    }

    fn read_range_commits(
        &self,
        _repo_dir: &Path,
        _base_rev: &str,
        _head_rev: &str,
    ) -> Result<Vec<(String, String)>, String> {
        Ok(Vec::new())
    }
}

struct FakePushEdge {
    ctx: LocalPushContext,
}

impl PushModeEdge for FakePushEdge {
    fn inspect_local_context(&self, _repo_dir: &Path, _remote: Option<&str>) -> LocalPushContext {
        self.ctx.clone()
    }
}

struct FakeBranches {
    names: Vec<String>,
}

impl BranchListReader for FakeBranches {
    fn list_local_branches(&self, _repo_dir: &Path) -> Vec<String> {
        self.names.clone()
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
fn push_mode_2_denies_all_default_branch_forms_and_allows_feature_dry_run_and_tags()
-> Result<(), Box<dyn std::error::Error>> {
    let mode2_edge = FakePushEdge {
        ctx: LocalPushContext {
            toplevel: None,
            current_branch: Some("feat-x".to_owned()),
            upstream_branch: None,
            push_default: PushDefault::Simple,
            remote_default_branch: Some("master".to_owned()),
            known_tags: BTreeSet::new(),
            push_mode: PushMode::Mode2,
            unattended_commit_only: false,
        },
    };
    let empty_branches = FakeBranches { names: Vec::new() };

    let deny_fixtures = [
        "mode2-head-to-master.json",
        "mode2-master.json",
        "mode2-c-flag.json",
        "mode2-plus-refs-heads-master.json",
        "mode2-bash-c.json",
        "mode2-env-wrapper.json",
        "mode2-antigravity-master.json",
    ];

    for fixture in deny_fixtures {
        let payload = read_fixture("push_mode", fixture)?;
        let out = evaluate_guard_payload_full(
            &payload,
            GuardMode::Block,
            Path::new("."),
            Some("master"),
            &CleanStatus,
            &NoNoise,
            &mode2_edge,
            &empty_branches,
        );
        let Some(rendered) = out else {
            return Err(format!("expected Mode 2 block for fixture `{fixture}`").into());
        };
        assert!(
            rendered.contains("\"permissionDecision\":\"deny\""),
            "expected deny for `{fixture}`: {rendered}"
        );
        assert!(
            rendered.contains("Push-mode guard (`git-hygiene-and-workflows`):"),
            "expected uniform prefix for `{fixture}`: {rendered}"
        );
        assert!(
            rendered.contains("git push --set-upstream origin <branch>")
                && rendered.contains("git-marshal sync"),
            "expected remediation command for `{fixture}`: {rendered}"
        );
    }

    for fixture in [
        "allow-feat-x.json",
        "allow-dry-run.json",
        "allow-tag-v12.json",
    ] {
        let payload = read_fixture("push_mode", fixture)?;
        let out = evaluate_guard_payload_full(
            &payload,
            GuardMode::Block,
            Path::new("."),
            Some("master"),
            &CleanStatus,
            &NoNoise,
            &mode2_edge,
            &empty_branches,
        );
        assert_eq!(out, None, "expected allow for `{fixture}`");
    }

    // Mode 1 allows pushing directly to master.
    let mode1_edge = FakePushEdge {
        ctx: LocalPushContext {
            push_mode: PushMode::Mode1,
            ..mode2_edge.ctx.clone()
        },
    };
    let master_payload = read_fixture("push_mode", "mode2-master.json")?;
    assert_eq!(
        evaluate_guard_payload_full(
            &master_payload,
            GuardMode::Block,
            Path::new("."),
            Some("master"),
            &CleanStatus,
            &NoNoise,
            &mode1_edge,
            &empty_branches,
        ),
        None
    );

    Ok(())
}

#[test]
fn push_mode_3_unset_unattended_and_detached_head_behave_per_spec()
-> Result<(), Box<dyn std::error::Error>> {
    let empty_branches = FakeBranches { names: Vec::new() };
    let claude_feat = read_fixture("push_mode", "allow-feat-x.json")?;
    let agy_feat = read_fixture("push_mode", "mode3-antigravity-feat.json")?;
    let claude_master = read_fixture("push_mode", "mode2-master.json")?;
    let bare_push = read_fixture("push_mode", "bare-git-push.json")?;

    // Mode 3: Claude Code emits `ask`, Antigravity falls back to `remind`.
    let mode3_edge = FakePushEdge {
        ctx: LocalPushContext {
            current_branch: Some("feat-x".to_owned()),
            remote_default_branch: Some("master".to_owned()),
            push_mode: PushMode::Mode3,
            ..LocalPushContext::default()
        },
    };
    let claude_ask = evaluate_guard_payload_full(
        &claude_feat,
        GuardMode::Block,
        Path::new("."),
        Some("master"),
        &CleanStatus,
        &NoNoise,
        &mode3_edge,
        &empty_branches,
    );
    assert!(
        claude_ask
            .as_deref()
            .is_some_and(|out| out.contains("\"permissionDecision\":\"ask\""))
    );
    let agy_remind = evaluate_guard_payload_full(
        &agy_feat,
        GuardMode::Block,
        Path::new("."),
        Some("master"),
        &CleanStatus,
        &NoNoise,
        &mode3_edge,
        &empty_branches,
    );
    assert!(
        agy_remind
            .as_deref()
            .is_some_and(|out| out.contains("\"additionalContext\""))
    );

    // Unset mode: feature branch silent, default branch asks, unattended blocks.
    let unset_edge = FakePushEdge {
        ctx: LocalPushContext {
            current_branch: Some("feat-x".to_owned()),
            remote_default_branch: Some("master".to_owned()),
            push_mode: PushMode::Unset,
            unattended_commit_only: false,
            ..LocalPushContext::default()
        },
    };
    assert_eq!(
        evaluate_guard_payload_full(
            &claude_feat,
            GuardMode::Block,
            Path::new("."),
            Some("master"),
            &CleanStatus,
            &NoNoise,
            &unset_edge,
            &empty_branches,
        ),
        None
    );
    let unset_ask = evaluate_guard_payload_full(
        &claude_master,
        GuardMode::Block,
        Path::new("."),
        Some("master"),
        &CleanStatus,
        &NoNoise,
        &unset_edge,
        &empty_branches,
    );
    assert!(
        unset_ask
            .as_deref()
            .is_some_and(|out| out.contains("\"permissionDecision\":\"ask\""))
    );

    let unattended_edge = FakePushEdge {
        ctx: LocalPushContext {
            unattended_commit_only: true,
            ..unset_edge.ctx.clone()
        },
    };
    let unattended_block = evaluate_guard_payload_full(
        &claude_master,
        GuardMode::Block,
        Path::new("."),
        Some("master"),
        &CleanStatus,
        &NoNoise,
        &unattended_edge,
        &empty_branches,
    );
    assert!(
        unattended_block
            .as_deref()
            .is_some_and(|out| out.contains("\"permissionDecision\":\"deny\""))
    );

    // Detached HEAD with bare `git push` -> silent.
    let detached_edge = FakePushEdge {
        ctx: LocalPushContext {
            current_branch: None,
            upstream_branch: None,
            remote_default_branch: Some("master".to_owned()),
            push_mode: PushMode::Mode2,
            ..LocalPushContext::default()
        },
    };
    assert_eq!(
        evaluate_guard_payload_full(
            &bare_push,
            GuardMode::Block,
            Path::new("."),
            Some("master"),
            &CleanStatus,
            &NoNoise,
            &detached_edge,
            &empty_branches,
        ),
        None
    );

    Ok(())
}

#[test]
fn fork_remote_with_trunk_default_branch_and_pre_push_stdin_work_offline()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    run_git(dir.path(), &["init", "-b", "trunk"])?;
    std::fs::write(dir.path().join("README.md"), "hello\n")?;
    run_git(dir.path(), &["add", "README.md"])?;
    run_git(dir.path(), &["commit", "-m", "Initial commit"])?;

    // Set up local remote refs `refs/remotes/fork/trunk` and `refs/remotes/fork/HEAD` (zero network).
    run_git(
        dir.path(),
        &["update-ref", "refs/remotes/fork/trunk", "HEAD"],
    )?;
    run_git(
        dir.path(),
        &[
            "symbolic-ref",
            "refs/remotes/fork/HEAD",
            "refs/remotes/fork/trunk",
        ],
    )?;

    // Write project-level Mode 2 preference.
    let skills_dir = dir.path().join(".agents").join("skills");
    std::fs::create_dir_all(&skills_dir)?;
    std::fs::write(
        skills_dir.join("git-workflow-push-mode.preferences.md"),
        "- Mode: 2\n",
    )?;

    let fork_payload = read_fixture("push_mode", "fork-trunk.json")?;
    let empty_branches = FakeBranches { names: Vec::new() };
    let blocked = evaluate_guard_payload_full(
        &fork_payload,
        GuardMode::Block,
        dir.path(),
        Some("trunk"),
        &CleanStatus,
        &NoNoise,
        &GitPushModeEdge,
        &empty_branches,
    );
    assert!(blocked.as_deref().is_some_and(
        |out| out.contains("\"permissionDecision\":\"deny\"") && out.contains("`trunk`")
    ));

    // Pre-push stdin tests.
    let stdin_master = read_fixture("push_mode", "pre-push-stdin-master.txt")?;
    let stdin_feature = read_fixture("push_mode", "pre-push-stdin-feature.txt")?;
    let master_updates = parse_pre_push_stdin(&stdin_master);
    let feature_updates = parse_pre_push_stdin(&stdin_feature);

    let mode2_ctx = LocalPushContext {
        remote_default_branch: Some("master".to_owned()),
        push_mode: PushMode::Mode2,
        ..LocalPushContext::default()
    };
    assert!(matches!(
        evaluate_pre_push_mode(&master_updates, &mode2_ctx),
        PrePushModeDecision::Block(_)
    ));
    assert_eq!(
        evaluate_pre_push_mode(&feature_updates, &mode2_ctx),
        PrePushModeDecision::Allow
    );

    let unset_ctx = LocalPushContext {
        push_mode: PushMode::Unset,
        ..mode2_ctx.clone()
    };
    assert!(matches!(
        evaluate_pre_push_mode(&master_updates, &unset_ctx),
        PrePushModeDecision::Notice(_)
    ));

    let mode3_ctx = LocalPushContext {
        push_mode: PushMode::Mode3,
        ..mode2_ctx
    };
    assert_eq!(
        evaluate_pre_push_mode(&master_updates, &mode3_ctx),
        PrePushModeDecision::Allow
    );

    // Preference precedence: project overrides user.
    assert_eq!(
        push_mode_from_preferences(&["- Mode: 1\n".to_owned(), "- Mode: 2\n".to_owned()], &[],),
        PushMode::Mode2
    );
    assert_eq!(
        push_mode_from_preferences(&[], &["- Push mode: 3\n".to_owned()]),
        PushMode::Mode3
    );

    Ok(())
}

#[test]
fn branch_name_guard_reminds_on_invalid_and_allows_valid_and_excluded_commands()
-> Result<(), Box<dyn std::error::Error>> {
    let mode1_edge = FakePushEdge {
        ctx: LocalPushContext {
            push_mode: PushMode::Mode1,
            ..LocalPushContext::default()
        },
    };
    let branches = FakeBranches {
        names: vec!["fix-auth".to_owned()],
    };

    for fixture in [
        "valid-claude.json",
        "excluded-delete.json",
        "excluded-list.json",
    ] {
        let payload = read_fixture("branch_name", fixture)?;
        assert_eq!(
            evaluate_guard_payload_full(
                &payload,
                GuardMode::Block,
                Path::new("."),
                Some("master"),
                &CleanStatus,
                &NoNoise,
                &mode1_edge,
                &branches,
            ),
            None,
            "expected allow for `{fixture}`"
        );
    }

    for fixture in [
        "invalid-date-claude.json",
        "invalid-ticket-antigravity.json",
        "invalid-counter-worktree.json",
        "invalid-camel-branch.json",
    ] {
        let payload = read_fixture("branch_name", fixture)?;
        let out = evaluate_guard_payload_full(
            &payload,
            GuardMode::Block,
            Path::new("."),
            Some("master"),
            &CleanStatus,
            &NoNoise,
            &mode1_edge,
            &branches,
        );
        let Some(rendered) = out else {
            return Err(format!("expected branch-name reminder for `{fixture}`").into());
        };
        assert!(
            rendered.contains("\"additionalContext\"")
                && !rendered.contains("\"permissionDecision\"")
                && rendered.contains("Branch-name guard (`git-hygiene-and-workflows`):"),
            "unexpected reminder for `{fixture}`: {rendered}"
        );
    }

    Ok(())
}
