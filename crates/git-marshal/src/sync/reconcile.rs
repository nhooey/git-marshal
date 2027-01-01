//! Read-only pull request drift checking, target PR resolution, and post-sync
//! read-back verification.

use git_marshal_core::forge::{Forge, ForgeError, PullRequest, RepoId};
use git_marshal_core::stack::PrNumber;

use super::footer;
use super::plan::{
    LiveBodyStatus, RenderedPr, classify_live_body, format_drift_report, is_in_sync, save_command,
};
use super::policy::{RangeCommit, SingleCommitPolicy};
use super::remote::SyncError;
use super::render::{AttributionPolicy, RenderOptions, render_commits};

/// Result of checking an open pull request against its commit range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    InSync {
        pr_number: PrNumber,
        html_url: String,
    },
    Drifted {
        pr_number: PrNumber,
        status: LiveBodyStatus,
        report: String,
    },
    NoOpenPullRequest {
        head_ref: String,
    },
}

/// Inputs for [`check_pull_request`].
#[derive(Debug, Clone)]
pub struct CheckRequest<'a> {
    pub repo: &'a RepoId,
    pub head_ref: &'a str,
    pub base_ref: &'a str,
    pub explicit_pr: Option<PrNumber>,
    pub commits: &'a [RangeCommit],
    pub render_opts: &'a RenderOptions,
    pub single_commit_policy: &'a SingleCommitPolicy,
}

/// Checks an open pull request against the rendered commit range without
/// mutating the forge.
///
/// # Errors
///
/// Returns [`SyncError`] on invalid commit range, policy refusal, or forge
/// read failure.
pub fn check_pull_request<F: Forge>(
    forge: &F,
    request: &CheckRequest<'_>,
) -> Result<(CheckOutcome, Vec<String>), SyncError> {
    let (rendered, warnings) = render_commits(
        request.commits,
        request.repo,
        request.base_ref,
        request.render_opts,
        request.single_commit_policy,
    )?;

    let live_pr = resolve_target_pr(forge, request.repo, request.head_ref, request.explicit_pr)?;
    let Some(pr) = live_pr else {
        return Ok((
            CheckOutcome::NoOpenPullRequest {
                head_ref: request.head_ref.to_owned(),
            },
            warnings,
        ));
    };

    let live = RenderedPr {
        title: pr.title.clone(),
        body: pr.body.clone(),
    };

    // When `check` runs with default `InheritFromCommits` (neither `--footer`
    // nor `--no-footer` was explicitly requested) against a PR whose live body
    // carries a `pr-body` marker with no attribution line (created with
    // `--no-footer`), honor the marker's no-footer attribution mode so
    // non-Claude / no-footer PRs do not emit false body-drift warnings.
    let effective_rendered = if request.render_opts.attribution
        == AttributionPolicy::InheritFromCommits
        && footer::parse(&live.body).is_some_and(|marker| marker.attribution.is_none())
    {
        let no_footer_opts = RenderOptions {
            attribution: AttributionPolicy::None,
            ..request.render_opts.clone()
        };
        render_commits(
            request.commits,
            request.repo,
            request.base_ref,
            &no_footer_opts,
            request.single_commit_policy,
        )?
        .0
    } else {
        rendered
    };

    if is_in_sync(&live, &effective_rendered) {
        return Ok((
            CheckOutcome::InSync {
                pr_number: pr.number,
                html_url: pr.html_url,
            },
            warnings,
        ));
    }

    let status = classify_live_body(&live.body, request.commits, &effective_rendered.body);
    let label = format!("{} {}", request.repo, pr.number);
    let save_cmd = save_command(request.repo, pr.number);
    let report = format_drift_report(&label, &live, &effective_rendered, status, &save_cmd);

    Ok((
        CheckOutcome::Drifted {
            pr_number: pr.number,
            status,
            report,
        },
        warnings,
    ))
}

pub(super) fn resolve_target_pr<F: Forge>(
    forge: &F,
    repo: &RepoId,
    head_ref: &str,
    explicit_pr: Option<PrNumber>,
) -> Result<Option<PullRequest>, ForgeError> {
    match explicit_pr {
        Some(number) => forge.get_pull_request(repo, number).map(Some),
        None => {
            let open = forge.list_open_pull_requests(repo)?;
            Ok(open.into_iter().find(|pr| pr.head_ref == head_ref))
        }
    }
}

pub(super) fn verify_read_back<F: Forge>(
    forge: &F,
    repo: &RepoId,
    number: PrNumber,
    expected: &RenderedPr,
) -> Result<(), SyncError> {
    let fetched = forge.get_pull_request(repo, number)?;
    let live = RenderedPr {
        title: fetched.title,
        body: fetched.body,
    };
    if is_in_sync(&live, expected) {
        Ok(())
    } else {
        Err(SyncError::ReadBackMismatch)
    }
}

#[cfg(test)]
mod tests {
    use git_marshal_core::forge::FakeForge;

    use super::*;
    use crate::sync::orchestrate::{SyncOutcome, SyncRequest, sync_pull_request};
    use crate::sync::test_support::commit_with_trailers;

    #[test]
    fn check_respects_no_footer_marker_and_non_claude_attribution()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let policy = SingleCommitPolicy::default();
        let commits = vec![commit_with_trailers(
            "abcdef1234567",
            "Add Antigravity change",
            "Explain the change cleanly.",
            vec![("Assisted-by", "antigravity:gemini-4-neon")],
        )];

        // 1. PR synced with default InheritFromCommits carries Antigravity footer
        //    and passes `check` without drift.
        let mut forge = FakeForge::new();
        let default_opts = RenderOptions::default();
        let (created_attr, _) = sync_pull_request(
            &mut forge,
            &SyncRequest {
                repo: &repo,
                head_ref: "ag-branch",
                base_ref: "master",
                explicit_pr: None,
                commits: &commits,
                render_opts: &default_opts,
                single_commit_policy: &policy,
                draft: false,
                saved_backup_path: None,
                saved_backup_text: None,
                force: false,
            },
        )?;
        let SyncOutcome::Created {
            pr_number: attr_pr, ..
        } = created_attr
        else {
            return Err(format!("expected Created, got {created_attr:?}").into());
        };
        let (checked_attr, _) = check_pull_request(
            &forge,
            &CheckRequest {
                repo: &repo,
                head_ref: "ag-branch",
                base_ref: "master",
                explicit_pr: Some(attr_pr),
                commits: &commits,
                render_opts: &default_opts,
                single_commit_policy: &policy,
            },
        )?;
        assert!(matches!(checked_attr, CheckOutcome::InSync { .. }));

        // 2. PR synced with `--no-footer` passes `check` both with `--no-footer`
        //    AND with default `InheritFromCommits` (respecting the marker's
        //    no-footer attribution mode).
        let no_footer_opts = RenderOptions {
            attribution: AttributionPolicy::None,
            ..RenderOptions::default()
        };
        let (created_nf, _) = sync_pull_request(
            &mut forge,
            &SyncRequest {
                repo: &repo,
                head_ref: "nf-branch",
                base_ref: "master",
                explicit_pr: None,
                commits: &commits,
                render_opts: &no_footer_opts,
                single_commit_policy: &policy,
                draft: false,
                saved_backup_path: None,
                saved_backup_text: None,
                force: false,
            },
        )?;
        let SyncOutcome::Created {
            pr_number: nf_pr, ..
        } = created_nf
        else {
            return Err(format!("expected Created, got {created_nf:?}").into());
        };
        let (checked_nf_explicit, _) = check_pull_request(
            &forge,
            &CheckRequest {
                repo: &repo,
                head_ref: "nf-branch",
                base_ref: "master",
                explicit_pr: Some(nf_pr),
                commits: &commits,
                render_opts: &no_footer_opts,
                single_commit_policy: &policy,
            },
        )?;
        assert!(matches!(checked_nf_explicit, CheckOutcome::InSync { .. }));

        let (checked_nf_default, _) = check_pull_request(
            &forge,
            &CheckRequest {
                repo: &repo,
                head_ref: "nf-branch",
                base_ref: "master",
                explicit_pr: Some(nf_pr),
                commits: &commits,
                render_opts: &default_opts,
                single_commit_policy: &policy,
            },
        )?;
        assert!(matches!(checked_nf_default, CheckOutcome::InSync { .. }));

        // 3. Explicit `--footer` still detects drift when live PR omitted it.
        let custom_opts = RenderOptions {
            attribution: AttributionPolicy::Custom("Explicit footer".to_owned()),
            ..RenderOptions::default()
        };
        let (checked_custom, _) = check_pull_request(
            &forge,
            &CheckRequest {
                repo: &repo,
                head_ref: "nf-branch",
                base_ref: "master",
                explicit_pr: Some(nf_pr),
                commits: &commits,
                render_opts: &custom_opts,
                single_commit_policy: &policy,
            },
        )?;
        assert!(matches!(checked_custom, CheckOutcome::Drifted { .. }));
        Ok(())
    }
}
