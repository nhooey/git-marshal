//! CLI handlers for hook and commit-policy subcommands (`guard`, `pre-push`,
//! `prepare-commit-msg`, `commit-msg`, `check-commits`).

use std::io::Read;
use std::path::{Path, PathBuf};

use clap::ValueEnum;
use git_marshal_core::commit::{
    CommitLintPolicy, ViolationSeverity, lint_commit_message, strip_git_commit_comments,
};

use crate::body::guard::{GuardMode, mode_from_preferences};
use crate::cli::common::{
    CliAuthOverrides, build_github_forge, load_privacy_config, load_single_commit_policy,
    read_preference_files,
};
use crate::git::LocalRepo;
use crate::guard::branch_name::GitBranchListReader;
use crate::guard::evaluate_guard_payload_with_trace;
use crate::guard::gitleaks::append_debug_log;
use crate::guard::post_tool_use::{
    FileReminderStore, PostToolUseRepoContext, evaluate_post_tool_use, parse_post_tool_use_payload,
};
use crate::guard::pre_push::{
    GitAncestorChecker, LocalNoiseCommitReader, PrePushRefUpdate,
    evaluate_default_branch_protection, evaluate_pre_push, is_zero_oid, parse_pre_push_stdin_all,
};
use crate::guard::push_mode::{
    GitPushModeEdge, PrePushModeDecision, PushModeEdge as _, evaluate_pre_push_mode,
    probe_push_mode,
};
use crate::guard::restore::GitStatusChecker;
use crate::prepare_commit_msg::{
    detect_session_attributions_from_env, prepare_commit_msg_file_with_replace,
};
use crate::privacy::{
    parse_visibility_setting, resolve_forge_public_privacy, resolve_offline_public_privacy,
};
use crate::sync::policy::preference_choice;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum GuardModeArg {
    #[value(alias = "deny")]
    Block,
    Remind,
    Off,
}

pub(crate) fn run_guard(explicit_mode: Option<GuardModeArg>, debug_log: Option<&Path>) -> i32 {
    let mut payload = String::new();
    if std::io::stdin().read_to_string(&mut payload).is_err() {
        return 0;
    }

    let cwd_from_payload = serde_json::from_str::<serde_json::Value>(&payload)
        .ok()
        .and_then(|val| {
            val.get("cwd")
                .or_else(|| val.get("working_directory"))
                .or_else(|| val.get("tool_input").and_then(|input| input.get("Cwd")))
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    let mode = match explicit_mode {
        Some(GuardModeArg::Block) => GuardMode::Block,
        Some(GuardModeArg::Remind) => GuardMode::Remind,
        Some(GuardModeArg::Off) => GuardMode::Off,
        None => {
            let mut texts = read_preference_files(
                "github-hygiene-pull-request-mirrors-commit",
                &cwd_from_payload,
            );
            texts.extend(read_preference_files(
                "github-pull-requests",
                &cwd_from_payload,
            ));
            mode_from_preferences(&texts)
        }
    };

    let default_branch = LocalRepo::discover(&cwd_from_payload)
        .ok()
        .and_then(|repo| repo.default_branch().ok());

    let evaluation = evaluate_guard_payload_with_trace(
        &payload,
        mode,
        &cwd_from_payload,
        default_branch.as_deref(),
        &GitStatusChecker,
        &LocalNoiseCommitReader,
        &GitPushModeEdge,
        &GitBranchListReader,
    );

    let effective_debug_log = debug_log.map(Path::to_path_buf).or_else(|| {
        std::env::var("GIT_MARSHAL_GUARD_DEBUG_LOG")
            .ok()
            .filter(|val| !val.trim().is_empty())
            .map(PathBuf::from)
    });
    if let (Some(log_path), Some(entry)) =
        (effective_debug_log.as_deref(), evaluation.debug.as_ref())
    {
        append_debug_log(log_path, entry);
    }

    if let Some(output) = evaluation.output {
        println!("{output}");
    }
    0
}

pub(crate) fn run_post_tool_use(auth_overrides: &CliAuthOverrides) -> i32 {
    let mut payload = String::new();
    if std::io::stdin().read_to_string(&mut payload).is_err() {
        return 0;
    }

    let base_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let Some(input) = parse_post_tool_use_payload(&payload, &base_cwd) else {
        return 0;
    };

    let Ok(local) = LocalRepo::discover(&input.repo_dir) else {
        return 0;
    };
    let Ok(branch) = local.current_branch() else {
        return 0;
    };
    let Ok(repo) = local.origin_repo_id() else {
        return 0;
    };

    let default_branch = local.default_branch().ok();
    let base_ref = default_branch
        .clone()
        .unwrap_or_else(|| "master".to_owned());
    let resolved_base = local
        .resolve_default_range_base(&base_ref, &branch)
        .unwrap_or_else(|_| base_ref.clone());
    let commits = local
        .read_commit_range(&resolved_base, &branch)
        .unwrap_or_default();

    let repo_dir = local
        .workdir()
        .map_or_else(|| input.repo_dir.clone(), Path::to_path_buf);
    let push_ctx = GitPushModeEdge.inspect_local_context(&repo_dir, None);
    let single_commit_policy = load_single_commit_policy(&repo_dir);

    let reason = format!("git-marshal post-tool-use {repo}");
    let Ok(mut forge) = build_github_forge(auth_overrides, &repo_dir, &reason, true) else {
        return 0;
    };

    let local_git_visibility = local
        .local_visibility_override()
        .and_then(|raw| parse_visibility_setting(&raw));
    let privacy_config = load_privacy_config(&repo_dir, auth_overrides).unwrap_or_default();
    let public_privacy =
        resolve_forge_public_privacy(&forge, &repo, &privacy_config, local_git_visibility);

    let ctx = PostToolUseRepoContext {
        repo,
        branch,
        default_branch,
        base_ref,
        commits,
        push_mode: push_ctx.push_mode,
        single_commit_policy,
        public_privacy,
    };
    let mut reminders = FileReminderStore::from_env();

    if let Some(output) = evaluate_post_tool_use(&input, &ctx, &mut forge, &mut reminders)
        && let Ok(json) = serde_json::to_string(&output)
    {
        println!("{json}");
    }
    0
}

pub(crate) fn run_pre_push(
    remote: Option<&str>,
    has_open_pr_flag: bool,
    range_arg: Option<&str>,
    branch_arg: Option<&str>,
    detect_mode: bool,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    if detect_mode {
        let local = LocalRepo::discover(&cwd).ok();
        let branch = local.as_ref().and_then(|repo| repo.current_branch().ok());
        let repo_id = local.as_ref().and_then(|repo| repo.origin_repo_id().ok());
        let repo_dir = local
            .as_ref()
            .and_then(|repo| repo.workdir().map(Path::to_path_buf))
            .unwrap_or_else(|| cwd.clone());
        let forge = repo_id.as_ref().and_then(|slug| {
            let reason = format!("git-marshal pre-push --detect-mode {slug}");
            build_github_forge(auth_overrides, &repo_dir, &reason, true).ok()
        });
        let probe = probe_push_mode(branch.as_deref(), repo_id.as_ref(), forge.as_ref());
        println!("{}", probe.format_key_value());
        return 0;
    }

    let local = match LocalRepo::discover(&cwd) {
        Ok(repo) => repo,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    let repo_dir = local
        .workdir()
        .map_or_else(|| cwd.clone(), Path::to_path_buf);
    let default_branch = local.default_branch().ok();
    let current_branch = local.current_branch().unwrap_or_else(|_| "HEAD".to_owned());
    let default_range_base = default_branch
        .as_deref()
        .and_then(|base| local.resolve_default_range_base(base, &current_branch).ok())
        .or_else(|| default_branch.clone())
        .unwrap_or_else(|| "HEAD~1".to_owned());

    let has_open_pr = has_open_pr_flag
        || std::env::var("GIT_MARSHAL_HAS_OPEN_PR")
            .ok()
            .is_some_and(|val| matches!(val.trim(), "1" | "true" | "yes" | "on"));

    let all_updates = if let Some(raw_range) = range_arg {
        let Some((base, head)) = raw_range.split_once("..") else {
            eprintln!("--range takes <a>..<b>, not {raw_range}");
            return 2;
        };
        if base.is_empty() || head.is_empty() {
            eprintln!("--range takes <a>..<b>, not {raw_range}");
            return 2;
        }
        let target_branch = branch_arg.unwrap_or(&current_branch);
        vec![PrePushRefUpdate {
            local_ref: format!("refs/heads/{target_branch}"),
            local_oid: head.to_owned(),
            remote_ref: format!("refs/heads/{target_branch}"),
            remote_oid: base.to_owned(),
        }]
    } else {
        let mut stdin_text = String::new();
        if std::io::stdin().read_to_string(&mut stdin_text).is_err() {
            return 0;
        }
        parse_pre_push_stdin_all(&stdin_text)
    };

    let remote_name = remote.unwrap_or("origin");
    let protection_errors = evaluate_default_branch_protection(
        &repo_dir,
        remote_name,
        &all_updates,
        default_branch.as_deref(),
        &GitAncestorChecker,
    );
    let protection_blocked = !protection_errors.is_empty();
    for msg in &protection_errors {
        eprintln!("{msg}");
    }

    let updates: Vec<PrePushRefUpdate> = all_updates
        .into_iter()
        .filter(|update| !is_zero_oid(&update.local_oid))
        .collect();

    let push_ctx = GitPushModeEdge.inspect_local_context(&repo_dir, remote);
    let mode_blocked = match evaluate_pre_push_mode(&updates, &push_ctx) {
        PrePushModeDecision::Block(msg) => {
            eprintln!("{msg}");
            true
        }
        PrePushModeDecision::Notice(msg) => {
            eprintln!("{msg}");
            false
        }
        PrePushModeDecision::Allow => false,
    };

    let outcome = evaluate_pre_push(
        &repo_dir,
        &updates,
        default_branch.as_deref(),
        &default_range_base,
        has_open_pr,
        &LocalNoiseCommitReader,
    );

    for message in &outcome.messages {
        eprintln!("{message}");
    }

    if protection_blocked || mode_blocked || outcome.should_block {
        1
    } else {
        0
    }
}

pub(crate) fn run_prepare_commit_msg(msg_file: &Path, source: Option<&str>) -> i32 {
    if source == Some("merge") {
        return 0;
    }
    let detected = detect_session_attributions_from_env();
    match prepare_commit_msg_file_with_replace(
        msg_file,
        source,
        &detected.attributions,
        &detected.replace_harnesses,
    ) {
        Ok(_) => 0,
        Err(err) => {
            eprintln!("failed to update {}: {err}", msg_file.display());
            1
        }
    }
}

pub(crate) fn conventional_commits_from_preferences(texts: &[String]) -> bool {
    matches!(
        preference_choice(
            texts,
            "conventional commits",
            &["on", "off", "true", "false", "yes", "no"],
            "off",
        ),
        "on" | "true" | "yes"
    )
}

fn resolve_conventional_commits(override_flag: bool, project_dir: &Path) -> bool {
    if override_flag {
        return true;
    }
    let texts = read_preference_files("git-hygiene-and-workflows", project_dir);
    conventional_commits_from_preferences(&texts)
}

pub(crate) fn run_commit_msg(
    msg_file: &Path,
    conventional_override: bool,
    strict: bool,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let raw = match std::fs::read_to_string(msg_file) {
        Ok(content) => content,
        Err(err) => {
            eprintln!("failed to read {}: {err}", msg_file.display());
            return 2;
        }
    };

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let local = LocalRepo::discover(&cwd).ok();
    let project_dir = local
        .as_ref()
        .and_then(|repo| repo.workdir().map(Path::to_path_buf))
        .unwrap_or(cwd);
    let repo_id = local.as_ref().and_then(|repo| repo.origin_repo_id().ok());
    let local_git_visibility = local
        .as_ref()
        .and_then(LocalRepo::local_visibility_override)
        .and_then(|raw_vis| parse_visibility_setting(&raw_vis));

    let privacy_config = match load_privacy_config(&project_dir, auth_overrides) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    let public_privacy =
        resolve_offline_public_privacy(&privacy_config, repo_id.as_ref(), local_git_visibility);

    let conventional = resolve_conventional_commits(conventional_override, &project_dir);
    let policy = CommitLintPolicy::skill()
        .with_conventional_commits(conventional)
        .with_reminders(true)
        .with_fixup_severity(ViolationSeverity::Remind)
        .with_public_privacy(public_privacy);

    let cleaned = strip_git_commit_comments(&raw);
    let violations = lint_commit_message(&cleaned, &policy);

    let mut blocked = false;
    for violation in &violations {
        eprintln!("{}", violation.format_skill_message());
        if strict || violation.severity(&policy) == ViolationSeverity::Block {
            blocked = true;
        }
    }

    if blocked { 1 } else { 0 }
}

pub(crate) fn run_check_commits(
    range_arg: Option<&str>,
    conventional_override: bool,
    strict: bool,
    allow_fixup: bool,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let local = match LocalRepo::discover(&cwd) {
        Ok(repo) => repo,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };

    let project_dir = local
        .workdir()
        .map_or_else(|| cwd.clone(), Path::to_path_buf);

    let (base_rev, head_rev) = match range_arg {
        Some(raw) => match raw.split_once("..") {
            Some((a, b)) if !a.is_empty() && !b.is_empty() => (a.to_owned(), b.to_owned()),
            _ => {
                eprintln!("--range takes <a>..<b>, not {raw}");
                return 2;
            }
        },
        None => {
            let base = match local.default_branch() {
                Ok(b) => b,
                Err(err) => {
                    eprintln!("{err}");
                    return 2;
                }
            };
            let head = local.current_branch().unwrap_or_else(|_| "HEAD".to_owned());
            let resolved_base = match local.resolve_default_range_base(&base, &head) {
                Ok(r) => r,
                Err(err) => {
                    eprintln!("{err}");
                    return 2;
                }
            };
            (resolved_base, head)
        }
    };

    let commits = match local.read_raw_commit_range(&base_rev, &head_rev) {
        Ok(list) => list,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };

    let repo_id = local.origin_repo_id().ok();
    let local_git_visibility = local
        .local_visibility_override()
        .and_then(|raw_vis| parse_visibility_setting(&raw_vis));
    let privacy_config = match load_privacy_config(&project_dir, auth_overrides) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };
    let public_privacy =
        resolve_offline_public_privacy(&privacy_config, repo_id.as_ref(), local_git_visibility);

    let conventional = resolve_conventional_commits(conventional_override, &project_dir);
    let fixup_severity = if allow_fixup {
        ViolationSeverity::Remind
    } else {
        ViolationSeverity::Block
    };
    let policy = CommitLintPolicy::skill()
        .with_conventional_commits(conventional)
        .with_reminders(true)
        .with_fixup_severity(fixup_severity)
        .with_public_privacy(public_privacy);

    let mut blocked = false;
    for (sha, raw_message) in &commits {
        let short_sha = sha.get(..7).unwrap_or(sha);
        let violations = lint_commit_message(raw_message, &policy);
        for violation in &violations {
            eprintln!("{}", violation.format_skill_message_for_commit(short_sha));
            if strict || violation.severity(&policy) == ViolationSeverity::Block {
                blocked = true;
            }
        }
    }

    if blocked { 1 } else { 0 }
}
