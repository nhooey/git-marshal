//! CLI handlers for `render`, `sync`, `check`, `edit-body`, `rewrite`, and `close`.

use std::path::{Path, PathBuf};

use git_marshal_core::forge::RepoId;
use git_marshal_core::stack::PrNumber;

use crate::body::edit::{EditBodyOutcome, edit_body_optimistic};
use crate::cli::common::{
    CliAuthOverrides, CommonSyncArgs, build_github_forge, build_render_options, load_git_context,
    load_privacy_config, load_single_commit_policy, resolve_repo_arg,
};
use crate::close::{CliCloseArchiveEdge, CloseOutcome, CloseRequest, execute_close};
use crate::git::LocalRepo;
use crate::privacy::{resolve_forge_public_privacy, resolve_offline_public_privacy};
use crate::rewrite::{CliRewriteEdge, RewriteOutcome, RewriteRequest, execute_rewrite};
use crate::sync::{
    CheckOutcome, CheckRequest, DraftAction, GitRemoteBranchEdge, SyncOutcome, SyncRequest,
    check_pull_request, render_commits, sync_pull_request_with_remote,
};

pub(crate) fn run_render(args: &CommonSyncArgs, auth_overrides: &CliAuthOverrides) -> i32 {
    let ctx = match load_git_context(args) {
        Ok(ctx) => ctx,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let privacy_config = match load_privacy_config(&ctx.cwd, auth_overrides) {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let mut render_opts = build_render_options(args);
    render_opts.public_privacy =
        resolve_offline_public_privacy(&privacy_config, Some(&ctx.repo), ctx.local_git_visibility);
    let policy = load_single_commit_policy(&ctx.cwd);

    match render_commits(
        &ctx.commits,
        &ctx.repo,
        &ctx.base_ref,
        &render_opts,
        &policy,
    ) {
        Ok((rendered, warnings)) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            if !args.quiet {
                println!("{}\n\n{}", rendered.title, rendered.body);
            }
            0
        }
        Err(err) => {
            eprintln!("{err}");
            err.exit_code()
        }
    }
}

pub(crate) fn run_check(args: &CommonSyncArgs, auth_overrides: &CliAuthOverrides) -> i32 {
    let ctx = match load_git_context(args) {
        Ok(ctx) => ctx,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let reason = format!("git-marshal check {}", ctx.repo);
    let forge = match build_github_forge(auth_overrides, &ctx.cwd, &reason, args.quiet) {
        Ok(forge) => forge,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };
    let privacy_config = match load_privacy_config(&ctx.cwd, auth_overrides) {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let mut render_opts = build_render_options(args);
    render_opts.public_privacy =
        resolve_forge_public_privacy(&forge, &ctx.repo, &privacy_config, ctx.local_git_visibility);
    let policy = load_single_commit_policy(&ctx.cwd);

    match check_pull_request(
        &forge,
        &CheckRequest {
            repo: &ctx.repo,
            head_ref: &ctx.head_ref,
            base_ref: &ctx.base_ref,
            explicit_pr: ctx.explicit_pr,
            commits: &ctx.commits,
            render_opts: &render_opts,
            single_commit_policy: &policy,
        },
    ) {
        Ok((
            CheckOutcome::InSync {
                pr_number,
                html_url,
            },
            warnings,
        )) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            if !args.quiet {
                println!("in sync: {pr_number} {html_url}");
            }
            0
        }
        Ok((CheckOutcome::Drifted { report, .. }, warnings)) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            if !args.quiet {
                println!("{report}");
            }
            1
        }
        Ok((CheckOutcome::NoOpenPullRequest { head_ref }, warnings)) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            if !args.quiet {
                println!("no open pull request for branch `{head_ref}`");
            }
            1
        }
        Err(err) => {
            eprintln!("{err}");
            err.exit_code()
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI handler forwards parsed flags directly"
)]
pub(crate) fn run_sync(
    args: &CommonSyncArgs,
    draft: bool,
    ready: bool,
    require_green: bool,
    auto_push: bool,
    dropped_text_saved: Option<&Path>,
    force: bool,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let ctx = match load_git_context(args) {
        Ok(ctx) => ctx,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let saved_backup_text = match dropped_text_saved {
        Some(path) => match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(err) => {
                eprintln!("failed to read {}: {err}", path.display());
                return 2;
            }
        },
        None => None,
    };
    let saved_backup_path = dropped_text_saved.map(|p| p.display().to_string());

    let reason = format!("git-marshal sync {}", ctx.repo);
    let mut forge = match build_github_forge(auth_overrides, &ctx.cwd, &reason, args.quiet) {
        Ok(forge) => forge,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };
    let privacy_config = match load_privacy_config(&ctx.cwd, auth_overrides) {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let mut remote_edge = GitRemoteBranchEdge::new(&ctx.cwd);
    let mut render_opts = build_render_options(args);
    render_opts.public_privacy =
        resolve_forge_public_privacy(&forge, &ctx.repo, &privacy_config, ctx.local_git_visibility);
    let policy = load_single_commit_policy(&ctx.cwd);

    let draft_action = if draft {
        DraftAction::Draft
    } else if ready && require_green {
        DraftAction::ReadyIfGreen
    } else if ready {
        DraftAction::Ready
    } else {
        DraftAction::Keep
    };

    let request = SyncRequest {
        repo: &ctx.repo,
        head_ref: &ctx.head_ref,
        base_ref: &ctx.base_ref,
        explicit_pr: ctx.explicit_pr,
        commits: &ctx.commits,
        render_opts: &render_opts,
        single_commit_policy: &policy,
        draft,
        saved_backup_path: saved_backup_path.as_deref(),
        saved_backup_text: saved_backup_text.as_deref(),
        force,
    };

    match sync_pull_request_with_remote(
        &mut forge,
        &mut remote_edge,
        &request,
        auto_push,
        draft_action,
    ) {
        Ok((SyncOutcome::Created { html_url, .. }, warnings)) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            if !args.quiet {
                println!("created {html_url}");
            }
            0
        }
        Ok((SyncOutcome::Synced { html_url, .. }, warnings)) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            if !args.quiet {
                println!("synced {html_url}");
            }
            0
        }
        Ok((SyncOutcome::AlreadyInSync { html_url, .. }, warnings)) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            if !args.quiet {
                println!("in sync {html_url}");
            }
            0
        }
        Ok((SyncOutcome::Refused { message, .. }, warnings)) => {
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
            eprintln!("{message}");
            3
        }
        Err(err) => {
            eprintln!("{err}");
            err.exit_code()
        }
    }
}

pub(crate) fn run_edit_body(
    repo_arg: Option<&str>,
    pr_raw: u64,
    base_file: &Path,
    new_file: &Path,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let number = match PrNumber::new(pr_raw) {
        Ok(number) => number,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let repo = match repo_arg {
        Some(slug) => match RepoId::parse(slug) {
            Ok(repo) => repo,
            Err(err) => {
                eprintln!("{err}");
                return 2;
            }
        },
        None => match LocalRepo::discover(&cwd).and_then(|local| local.origin_repo_id()) {
            Ok(repo) => repo,
            Err(err) => {
                eprintln!("{err}");
                return 2;
            }
        },
    };

    let reason = format!("git-marshal edit-body {repo}#{pr_raw}");
    let mut forge = match build_github_forge(auth_overrides, &cwd, &reason, false) {
        Ok(forge) => forge,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };

    let live_out = std::env::temp_dir().join(format!("git-marshal-live-{pr_raw}.md"));
    let merged_out = PathBuf::from(format!("{}.merged", new_file.display()));

    match edit_body_optimistic(
        &mut forge,
        &repo,
        number,
        base_file,
        new_file,
        &live_out,
        &merged_out,
    ) {
        Ok(EditBodyOutcome::Saved) => {
            println!(
                "saved: the live body was unchanged since {}",
                base_file.display()
            );
            0
        }
        Ok(EditBodyOutcome::Diverged {
            live_path,
            merged_path,
            had_conflicts,
        }) => {
            if had_conflicts {
                eprintln!(
                    "conflicts in {}; resolve them; nothing saved",
                    merged_path.display()
                );
            } else {
                eprintln!(
                    "merged cleanly into {}; nothing saved",
                    merged_path.display()
                );
            }
            eprintln!(
                "rerun with --base-file {} --new-file {}",
                live_path.display(),
                merged_path.display()
            );
            1
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

pub(crate) fn run_rewrite(
    args: &CommonSyncArgs,
    backup: Option<&Path>,
    diff_out: Option<&Path>,
    replace_unrecognised_body: bool,
    dry_run: bool,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let ctx = match load_git_context(args) {
        Ok(ctx) => ctx,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let Some(pr_number) = ctx.explicit_pr else {
        eprintln!("--pr <N> is required for `git-marshal rewrite`");
        return 2;
    };
    let Some(new_head_oid) = ctx.commits.last().map(|c| c.sha.as_str()) else {
        eprintln!("commit range is empty");
        return 2;
    };

    let reason = format!("git-marshal rewrite {}#{}", ctx.repo, pr_number.get());
    let mut forge = match build_github_forge(auth_overrides, &ctx.cwd, &reason, args.quiet) {
        Ok(forge) => forge,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };
    let privacy_config = match load_privacy_config(&ctx.cwd, auth_overrides) {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };
    let mut edge = CliRewriteEdge::new(&ctx.cwd);
    let mut render_opts = build_render_options(args);
    render_opts.public_privacy =
        resolve_forge_public_privacy(&forge, &ctx.repo, &privacy_config, ctx.local_git_visibility);
    let policy = load_single_commit_policy(&ctx.cwd);
    let backup_path = backup.map_or_else(
        || {
            std::env::temp_dir().join(format!(
                "git-marshal-rewrite-{}-{}.json",
                ctx.repo.name,
                pr_number.get()
            ))
        },
        Path::to_path_buf,
    );

    match execute_rewrite(
        &mut forge,
        &mut edge,
        &RewriteRequest {
            repo: &ctx.repo,
            pr_number,
            new_head_oid,
            commits: &ctx.commits,
            render_opts: &render_opts,
            single_commit_policy: &policy,
            backup_path: &backup_path,
            diff_out,
            replace_unrecognised_body,
            dry_run,
        },
    ) {
        Ok(RewriteOutcome::DryRun {
            pr_number,
            old_head,
            new_head,
        }) => {
            println!("dry-run: would rewrite {pr_number} ({old_head} -> {new_head})");
            0
        }
        Ok(RewriteOutcome::AlreadySynced { pr_number }) => {
            println!("already synced: {pr_number}");
            0
        }
        Ok(RewriteOutcome::Rewritten {
            pr_number,
            html_url,
            ..
        }) => {
            println!("rewrote {pr_number} {html_url}");
            0
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}

pub(crate) fn run_close(
    repo_arg: Option<&str>,
    pr_raw: u64,
    reason: &str,
    superseded_by: Option<&str>,
    in_linked_stack: bool,
    dry_run: bool,
    auth_overrides: &CliAuthOverrides,
) -> i32 {
    let number = match PrNumber::new(pr_raw) {
        Ok(number) => number,
        Err(err) => {
            eprintln!("{err}");
            return 2;
        }
    };

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let repo = match resolve_repo_arg(repo_arg) {
        Ok(repo) => repo,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };

    let auth_reason = format!("git-marshal close {repo}#{pr_raw}");
    let mut forge = match build_github_forge(auth_overrides, &cwd, &auth_reason, false) {
        Ok(forge) => forge,
        Err(msg) => {
            eprintln!("{msg}");
            return 1;
        }
    };
    let mut archive = CliCloseArchiveEdge::new(&cwd);

    match execute_close(
        &mut forge,
        &mut archive,
        &CloseRequest {
            repo: &repo,
            pr_number: number,
            reason,
            superseded_by,
            in_linked_stack,
            dry_run,
        },
    ) {
        Ok(CloseOutcome::DryRun {
            pr_number,
            branch,
            comment_preview,
        }) => {
            println!(
                "dry-run: would archive `{branch}` and close {pr_number}\n\n{comment_preview}"
            );
            0
        }
        Ok(CloseOutcome::Closed {
            pr_number,
            archive_ref,
            html_url,
        }) => {
            println!("closed {pr_number} {html_url} (archived at `{archive_ref}`)");
            0
        }
        Err(err) => {
            eprintln!("{err}");
            1
        }
    }
}
