#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use clap::Parser as _;
use git_marshal::body::guard::GuardMode;
use git_marshal::cli::Cli;
use git_marshal::guard::branch_name::BranchListReader;
use git_marshal::guard::gitleaks::append_debug_log;
use git_marshal::guard::post_tool_use::{
    PostToolUseRepoContext, ReminderStore, ToolOutcome, evaluate_post_tool_use,
    parse_post_tool_use_payload,
};
use git_marshal::guard::pre_push::{
    AncestorChecker, NoiseCommitReader, PrePushRefUpdate, evaluate_default_branch_protection,
    is_throwaway_noise_subject, parse_pre_push_stdin_all,
};
use git_marshal::guard::push_mode::{
    LocalPushContext, OpenPrSignal, PrHistorySignal, PushMode, PushModeEdge, probe_push_mode,
};
use git_marshal::guard::restore::StatusChecker;
use git_marshal::guard::{evaluate_guard_payload, evaluate_guard_payload_with_trace};
use git_marshal::sync::policy::{RangeCommit, SingleCommitPolicy};
use git_marshal::sync::{
    DraftAction, RemoteBranchEdge, RenderOptions, SyncError, SyncOutcome, SyncRequest,
    sync_pull_request_with_remote,
};
use git_marshal_core::forge::auth::{
    GitMarshalConfig, LoadSpec, SHIPPED_DEFAULTS_YAML, load_config_from,
};
use git_marshal_core::forge::{
    CheckConclusion, CheckRun, FakeForge, Forge as _, MergeableState, PullRequest,
    PullRequestState, RecordedAction, RepoId,
};
use git_marshal_core::stack::PrNumber;

struct CleanStatus;
impl StatusChecker for CleanStatus {
    fn porcelain_status(&self, _repo_dir: &Path, _paths: &[String]) -> Result<Vec<u8>, String> {
        Ok(Vec::new())
    }
}

struct FakeNoise {
    commits: Vec<(String, String)>,
}
impl NoiseCommitReader for FakeNoise {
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

struct AllowPushEdge;
impl PushModeEdge for AllowPushEdge {
    fn inspect_local_context(&self, _repo_dir: &Path, _remote: Option<&str>) -> LocalPushContext {
        LocalPushContext {
            push_mode: PushMode::Mode1,
            ..LocalPushContext::default()
        }
    }
}

struct EmptyBranches;
impl BranchListReader for EmptyBranches {
    fn list_local_branches(&self, _repo_dir: &Path) -> Vec<String> {
        Vec::new()
    }
}

struct FakeAncestor {
    is_anc: bool,
}
impl AncestorChecker for FakeAncestor {
    fn is_ancestor(&self, _repo_dir: &Path, _ancestor: &str, _descendant: &str) -> bool {
        self.is_anc
    }
}

#[derive(Default)]
struct MemoryReminderStore {
    seen: BTreeSet<(String, String)>,
}
impl ReminderStore for MemoryReminderStore {
    fn has_reminded(&self, session_id: &str, key: &str) -> bool {
        self.seen.contains(&(session_id.to_owned(), key.to_owned()))
    }
    fn record_reminded(&mut self, session_id: &str, key: &str) {
        self.seen.insert((session_id.to_owned(), key.to_owned()));
    }
}

struct FakeRemoteBranchEdge {
    exists: bool,
    pushed: Vec<(String, String)>,
}
impl RemoteBranchEdge for FakeRemoteBranchEdge {
    fn remote_branch_exists(&self, _remote: &str, _branch: &str) -> Result<bool, String> {
        Ok(self.exists)
    }
    fn push_branch(&mut self, remote: &str, branch: &str) -> Result<(), String> {
        self.pushed.push((remote.to_owned(), branch.to_owned()));
        self.exists = true;
        Ok(())
    }
}

fn sample_commit(sha: &str, subject: &str, body: &str) -> RangeCommit {
    RangeCommit {
        sha: sha.to_owned(),
        parents: vec!["0000000000000000000000000000000000000001".to_owned()],
        subject: subject.to_owned(),
        body: Some(body.to_owned()),
        raw_body: body.to_owned(),
        trailers: Vec::new(),
    }
}

fn sample_pr(
    repo: &RepoId,
    number: u64,
    head_ref: &str,
    title: &str,
    body: &str,
    is_draft: bool,
    checks: Vec<CheckRun>,
) -> Result<PullRequest, Box<dyn std::error::Error>> {
    Ok(PullRequest {
        repo: repo.clone(),
        number: PrNumber::new(number)?,
        title: title.to_owned(),
        body: body.to_owned(),
        state: PullRequestState::Open,
        is_draft,
        head_ref: head_ref.to_owned(),
        head_sha: "1111111111111111111111111111111111111111".to_owned(),
        base_ref: "master".to_owned(),
        mergeable: MergeableState::Mergeable,
        review_decision: None,
        html_url: format!("https://github.com/{repo}/pull/{number}"),
        checks,
        comments: Vec::new(),
        review_threads: Vec::new(),
    })
}

#[test]
fn cli_parses_new_hook_sync_and_pre_push_flags() -> Result<(), clap::Error> {
    Cli::try_parse_from(["git-marshal", "post-tool-use"])?;
    Cli::try_parse_from(["git-marshal", "pre-push", "--detect-mode"])?;
    Cli::try_parse_from(["git-marshal", "pre-push", "--detect-push-mode"])?;
    Cli::try_parse_from(["git-marshal", "guard", "--debug-log", "/tmp/guard.jsonl"])?;
    Cli::try_parse_from(["git-marshal", "sync", "--push", "--draft"])?;
    Cli::try_parse_from([
        "git-marshal",
        "sync",
        "--auto-push",
        "--ready",
        "--require-green",
    ])?;
    assert!(Cli::try_parse_from(["git-marshal", "sync", "--draft", "--ready"]).is_err());
    Ok(())
}

#[test]
fn post_tool_use_handles_claude_and_antigravity_push_amend_and_dedup()
-> Result<(), Box<dyn std::error::Error>> {
    let repo = RepoId::parse("octocat/alpha")?;
    let initial_body = git_marshal::sync::footer::assemble(
        "Old body.",
        "0000000000000000000000000000000000000000",
        None,
    );
    let initial_pr = sample_pr(
        &repo,
        12,
        "feat-hooks",
        "Old title",
        &initial_body,
        false,
        Vec::new(),
    )?;
    let mut forge = FakeForge::with_pull_requests([initial_pr]);
    let mut reminders = MemoryReminderStore::default();
    let ctx = PostToolUseRepoContext {
        repo: repo.clone(),
        branch: "feat-hooks".to_owned(),
        default_branch: Some("master".to_owned()),
        base_ref: "master".to_owned(),
        commits: vec![sample_commit(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "Fold git-skills hooks",
            "Updated body text.",
        )],
        push_mode: PushMode::Mode2,
        single_commit_policy: SingleCommitPolicy::default(),
    };

    // 1. Claude Code `Bash` push -> re-syncs PR and emits watcher reminder.
    let claude_push = r#"{"tool_name":"Bash","session_id":"sess-1","cwd":"/tmp/r","tool_input":{"command":"git push origin feat-hooks"},"tool_response":{"exit_code":0}}"#;
    let parsed_claude = parse_post_tool_use_payload(claude_push, Path::new("."))
        .ok_or("expected parsed claude push")?;
    assert!(parsed_claude.is_push);
    assert_eq!(parsed_claude.outcome, ToolOutcome::Ok);

    let out1 = evaluate_post_tool_use(&parsed_claude, &ctx, &mut forge, &mut reminders)
        .ok_or("expected PostToolUse output on first push")?;
    assert!(
        out1.system_message
            .as_deref()
            .is_some_and(|msg| msg.contains("Re-synced PR #12 (octocat/alpha)"))
    );
    assert!(out1.hook_specific_output.as_ref().is_some_and(|h| {
        h.hook_event_name == "PostToolUse"
            && h.additional_context
                .contains("git-marshal watch --pr 12 --repo octocat/alpha")
    }));

    // 2. Antigravity `run_command` second push in same session -> already in sync & already reminded -> silent.
    let agy_push = r#"{"tool_name":"run_command","conversation_id":"sess-1","working_directory":"/tmp/r","tool_input":{"CommandLine":"git push --force-with-lease"},"tool_response":{"exitCode":0}}"#;
    let parsed_agy = parse_post_tool_use_payload(agy_push, Path::new("."))
        .ok_or("expected parsed antigravity push")?;
    assert!(parsed_agy.is_push);
    assert_eq!(
        evaluate_post_tool_use(&parsed_agy, &ctx, &mut forge, &mut reminders),
        None
    );

    // 3. Failed push -> silent even in a fresh session.
    let failed_push = r#"{"tool_name":"run_command","conversation_id":"sess-2","tool_input":{"CommandLine":"git push"},"tool_response":{"stderr":"! [rejected] feat-hooks -> feat-hooks"}}"#;
    let parsed_failed = parse_post_tool_use_payload(failed_push, Path::new("."))
        .ok_or("expected parsed failed push")?;
    assert_eq!(parsed_failed.outcome, ToolOutcome::Failed);
    assert_eq!(
        evaluate_post_tool_use(&parsed_failed, &ctx, &mut forge, &mut reminders),
        None
    );

    // 4. `git commit --amend` after commit changes -> emits drift warning without watcher reminder.
    let amend_ctx = PostToolUseRepoContext {
        commits: vec![sample_commit(
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "Fold git-skills hooks (amended)",
            "New body text.",
        )],
        ..ctx
    };
    let agy_amend = r#"{"tool_name":"run_command","conversation_id":"sess-2","tool_input":{"CommandLine":"git commit --amend --no-edit"},"tool_response":{"exit_code":0}}"#;
    let parsed_amend =
        parse_post_tool_use_payload(agy_amend, Path::new(".")).ok_or("expected parsed amend")?;
    assert!(parsed_amend.is_amend);
    let out_amend = evaluate_post_tool_use(&parsed_amend, &amend_ctx, &mut forge, &mut reminders)
        .ok_or("expected drift warning on amend")?;
    assert!(
        out_amend
            .system_message
            .as_deref()
            .is_some_and(|msg| msg.contains("no longer matches its commits"))
    );
    assert!(out_amend.hook_specific_output.is_none());

    Ok(())
}

#[test]
fn pre_push_protects_default_branch_and_probes_push_mode() -> Result<(), Box<dyn std::error::Error>>
{
    // Deletion of default branch -> refused.
    let del_lines = parse_pre_push_stdin_all(
        "(delete) 0000000000000000000000000000000000000000 refs/heads/master 1111111111111111111111111111111111111111\n",
    );
    let del_errors = evaluate_default_branch_protection(
        Path::new("."),
        "origin",
        &del_lines,
        Some("master"),
        &FakeAncestor { is_anc: true },
    );
    assert_eq!(
        del_errors,
        vec!["pre-push: refusing to delete master, the default branch of origin"]
    );

    // Non-fast-forward rewrite of default branch -> refused.
    let rewrite = vec![PrePushRefUpdate {
        local_ref: "refs/heads/master".to_owned(),
        local_oid: "2222222222222222222222222222222222222222".to_owned(),
        remote_ref: "refs/heads/master".to_owned(),
        remote_oid: "1111111111111111111111111111111111111111".to_owned(),
    }];
    let rewrite_errors = evaluate_default_branch_protection(
        Path::new("."),
        "origin",
        &rewrite,
        Some("master"),
        &FakeAncestor { is_anc: false },
    );
    assert_eq!(
        rewrite_errors,
        vec!["pre-push: refusing to rewrite master, the default branch of origin"]
    );

    // Fast-forward push to default branch -> allowed by protection check.
    assert!(
        evaluate_default_branch_protection(
            Path::new("."),
            "origin",
            &rewrite,
            Some("master"),
            &FakeAncestor { is_anc: true },
        )
        .is_empty()
    );

    // `probe_push_mode` (`detect-push-mode.sh` parity).
    let repo = RepoId::parse("octocat/alpha")?;
    let empty_forge = FakeForge::new();
    let probe_empty = probe_push_mode(Some("master"), Some(&repo), Some(&empty_forge));
    assert_eq!(probe_empty.pr_history, PrHistorySignal::No);
    assert_eq!(probe_empty.open_pr, OpenPrSignal::None);
    assert_eq!(probe_empty.recommended_mode, 1);
    assert!(probe_empty.format_key_value().contains("pr_history=no"));
    assert!(
        probe_empty
            .format_key_value()
            .contains("recommended_mode=1")
    );

    let pr = sample_pr(&repo, 7, "feat-x", "Feature", "Body", false, Vec::new())?;
    let forge_with_pr = FakeForge::with_pull_requests([pr]);
    let probe_open = probe_push_mode(Some("feat-x"), Some(&repo), Some(&forge_with_pr));
    assert_eq!(probe_open.pr_history, PrHistorySignal::Yes);
    assert_eq!(probe_open.open_pr, OpenPrSignal::Number(7));
    assert_eq!(probe_open.recommended_mode, 2);
    assert!(probe_open.format_key_value().contains("open_pr=7"));

    let probe_offline = probe_push_mode::<FakeForge>(None, None, None);
    assert_eq!(probe_offline.branch, "DETACHED");
    assert_eq!(probe_offline.pr_history, PrHistorySignal::Unknown);
    assert_eq!(probe_offline.open_pr, OpenPrSignal::Unknown);
    assert_eq!(probe_offline.recommended_mode, 2);
    Ok(())
}

#[test]
fn guard_detects_throwaway_noise_gitleaks_bypass_and_writes_debug_log()
-> Result<(), Box<dyn std::error::Error>> {
    for noisy in [
        "wip: quick save",
        "fix typo",
        "oops forgot file",
        "temp debug",
        "actually fix the parser",
        "make it compile",
        "minor tweak",
        "do not merge",
    ] {
        assert!(
            is_throwaway_noise_subject(noisy),
            "expected noise match for `{noisy}`"
        );
    }
    for clean in [
        "Add post-tool-use hook",
        "Widen guard for Antigravity",
        "Fix parser edge case in sync",
    ] {
        assert!(
            !is_throwaway_noise_subject(clean),
            "unexpected noise match for `{clean}`"
        );
    }

    let noise_reader = FakeNoise {
        commits: vec![("abc1234567".to_owned(), "wip: half baked".to_owned())],
    };
    for payload in [
        r#"{"tool_name":"Bash","tool_input":{"command":"git push origin feat"}}"#,
        r#"{"tool_name":"run_command","tool_input":{"CommandLine":"git push origin feat"}}"#,
    ] {
        let out = evaluate_guard_payload(
            payload,
            GuardMode::Block,
            Path::new("."),
            Some("master"),
            &CleanStatus,
            &noise_reader,
        )
        .ok_or("expected noise reminder")?;
        assert!(out.contains("\"additionalContext\""));
        assert!(out.contains("wip: half baked"));
    }

    // `gitleaks` / hook-bypass guard for both Claude Code and Antigravity.
    let no_noise = FakeNoise {
        commits: Vec::new(),
    };
    for payload in [
        r#"{"tool_name":"Bash","tool_input":{"command":"git commit --no-verify -m 'Skip'"}}"#,
        r#"{"tool_name":"run_command","tool_input":{"CommandLine":"SKIP=gitleaks git commit -m 'Skip'"}}"#,
        r#"{"tool_name":"run_command","tool_input":{"CommandLine":"git push --no-verify origin feat"}}"#,
    ] {
        let eval = evaluate_guard_payload_with_trace(
            payload,
            GuardMode::Block,
            Path::new("."),
            Some("master"),
            &CleanStatus,
            &no_noise,
            &AllowPushEdge,
            &EmptyBranches,
        );
        assert!(eval.output.as_deref().is_some_and(|out| {
            out.contains("\"permissionDecision\":\"deny\"") && out.contains("gitleaks")
        }));
        assert_eq!(
            eval.debug.as_ref().map(|d| (d.decision, d.rule)),
            Some(("deny", "gitleaks-guard"))
        );
    }

    // Debug log JSONL output.
    let dir = tempfile::tempdir()?;
    let log_path = dir.path().join("guard-debug.jsonl");
    let eval = evaluate_guard_payload_with_trace(
        r#"{"tool_name":"run_command","working_directory":"/tmp/w","tool_input":{"CommandLine":"git status"}}"#,
        GuardMode::Block,
        Path::new("."),
        Some("master"),
        &CleanStatus,
        &no_noise,
        &AllowPushEdge,
        &EmptyBranches,
    );
    assert!(eval.output.is_none());
    let entry = eval.debug.ok_or("expected debug entry")?;
    append_debug_log(&log_path, &entry);
    let logged = std::fs::read_to_string(&log_path)?;
    assert!(logged.contains("\"harness\":\"antigravity\""));
    assert!(logged.contains("\"decision\":\"allow\""));
    assert!(logged.contains("\"rule\":\"none\""));
    Ok(())
}

#[test]
fn sync_enforces_pre_push_422_guard_and_draft_while_updating_lifecycle()
-> Result<(), Box<dyn std::error::Error>> {
    let repo = RepoId::parse("octocat/alpha")?;
    let commits = vec![sample_commit(
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "Add feature",
        "Detailed explanation.",
    )];
    let render_opts = RenderOptions::default();
    let policy = SingleCommitPolicy::default();
    let request = SyncRequest {
        repo: &repo,
        head_ref: "feat-new",
        base_ref: "master",
        explicit_pr: None,
        commits: &commits,
        render_opts: &render_opts,
        single_commit_policy: &policy,
        draft: false,
        saved_backup_path: None,
        saved_backup_text: None,
        force: false,
    };

    // 1. Unpushed branch with auto_push=false -> typed HeadBranchNotPushed error (no 422 API call).
    let mut forge = FakeForge::new();
    let mut unpushed = FakeRemoteBranchEdge {
        exists: false,
        pushed: Vec::new(),
    };
    let err = sync_pull_request_with_remote(
        &mut forge,
        &mut unpushed,
        &request,
        false,
        DraftAction::Keep,
    )
    .err()
    .ok_or("expected HeadBranchNotPushed error")?;
    assert!(matches!(err, SyncError::HeadBranchNotPushed { .. }));
    assert_eq!(err.exit_code(), 2);
    assert!(forge.recorded_actions().is_empty());

    // 2. Unpushed branch with auto_push=true and DraftAction::Draft -> pushes then creates draft PR.
    let (outcome, _) = sync_pull_request_with_remote(
        &mut forge,
        &mut unpushed,
        &request,
        true,
        DraftAction::Draft,
    )?;
    assert!(matches!(outcome, SyncOutcome::Created { .. }));
    assert_eq!(
        unpushed.pushed,
        vec![("origin".to_owned(), "feat-new".to_owned())]
    );
    let created = forge.get_pull_request(&repo, PrNumber::new(1)?)?;
    assert!(created.is_draft);

    // 3. DraftAction::ReadyIfGreen with failing check -> refused, stays draft.
    let failing_pr = sample_pr(
        &repo,
        1,
        "feat-new",
        &created.title,
        &created.body,
        true,
        vec![CheckRun {
            name: "tests".to_owned(),
            conclusion: CheckConclusion::Failure,
            details_url: None,
        }],
    )?;
    let mut forge_failing = FakeForge::with_pull_requests([failing_pr]);
    let checks_err = sync_pull_request_with_remote(
        &mut forge_failing,
        &mut unpushed,
        &request,
        false,
        DraftAction::ReadyIfGreen,
    )
    .err()
    .ok_or("expected ChecksNotGreen error")?;
    assert!(matches!(checks_err, SyncError::ChecksNotGreen { .. }));
    assert!(
        forge_failing
            .get_pull_request(&repo, PrNumber::new(1)?)?
            .is_draft
    );

    // 4. DraftAction::ReadyIfGreen with green checks -> transitions to ready for review.
    let green_pr = sample_pr(
        &repo,
        1,
        "feat-new",
        &created.title,
        &created.body,
        true,
        vec![CheckRun {
            name: "tests".to_owned(),
            conclusion: CheckConclusion::Success,
            details_url: None,
        }],
    )?;
    let mut forge_green = FakeForge::with_pull_requests([green_pr]);
    let (ready_outcome, _) = sync_pull_request_with_remote(
        &mut forge_green,
        &mut unpushed,
        &request,
        false,
        DraftAction::ReadyIfGreen,
    )?;
    assert!(matches!(ready_outcome, SyncOutcome::Synced { .. }));
    assert!(
        !forge_green
            .get_pull_request(&repo, PrNumber::new(1)?)?
            .is_draft
    );
    assert!(forge_green.recorded_actions().iter().any(|action| matches!(
        action,
        RecordedAction::SetPullRequestDraft {
            is_draft: false,
            ..
        }
    )));

    // 5. DraftAction::Draft on an already-ready PR -> converts back to draft on WIP push.
    let (wip_outcome, _) = sync_pull_request_with_remote(
        &mut forge_green,
        &mut unpushed,
        &request,
        false,
        DraftAction::Draft,
    )?;
    assert!(matches!(wip_outcome, SyncOutcome::Synced { .. }));
    assert!(
        forge_green
            .get_pull_request(&repo, PrNumber::new(1)?)?
            .is_draft
    );
    Ok(())
}

#[test]
fn yaml_config_supports_default_stack_on_lock_file_and_cli_override()
-> Result<(), Box<dyn std::error::Error>> {
    let env_vars = std::collections::BTreeMap::new();
    let cli_sets = vec!["stack.on-lock-file=\"scripts/nix-lock-hook.sh\"".to_owned()];
    let spec = LoadSpec::new("git-marshal", SHIPPED_DEFAULTS_YAML, &env_vars, &cli_sets);
    let loaded = load_config_from(&spec)?;
    let cfg: GitMarshalConfig = loaded.value;
    assert_eq!(
        cfg.stack.on_lock_file.as_deref(),
        Some("scripts/nix-lock-hook.sh")
    );

    let dir = tempfile::tempdir()?;
    let output = Command::new(env!("CARGO_BIN_EXE_git-marshal"))
        .current_dir(dir.path())
        .env_clear()
        .args([
            "--set",
            "stack.on-lock-file=\"scripts/nix-lock-hook.sh\"",
            "config",
            "show",
        ])
        .output()?;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("stack:"));
    assert!(stdout.contains("on-lock-file: scripts/nix-lock-hook.sh"));
    Ok(())
}
