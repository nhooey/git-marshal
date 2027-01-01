//! Pure commit-range validation, GFM body rendering, attribution inheritance,
//! and public-repository privacy leak checks.

use git_marshal_core::attribution;
use git_marshal_core::commit::{PublicPrivacyConfig, lint_public_privacy};
use git_marshal_core::forge::RepoId;
use git_marshal_core::gfm;

use super::footer;
use super::plan::RenderedPr;
use super::policy::{
    MultiCommitVerdict, RangeCommit, SingleCommitPolicy, TrailerPolicy, kept_trailers, lead_commit,
    multi_commit_verdict, range_problems_with_options,
};
use super::remote::SyncError;

/// How the pull request attribution footer line is chosen.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AttributionPolicy {
    /// Inherit from `Assisted-by:` trailers across the commit range, omitting
    /// the line when no commit carries one.
    #[default]
    InheritFromCommits,
    /// Use an explicit custom attribution line (`--footer <text>`).
    Custom(String),
    /// Omit the attribution line (`--no-footer`).
    None,
}

/// Options controlling how a commit range is rendered into a pull request title
/// and body.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RenderOptions {
    pub lead_prefix: Option<String>,
    pub trailers: TrailerPolicy,
    pub attribution: AttributionPolicy,
    pub verbatim: bool,
    pub allow_merge_commits: bool,
    pub public_privacy: Option<PublicPrivacyConfig>,
}

/// Validates a commit range and renders its pull request title and body.
///
/// # Errors
///
/// Returns [`SyncError::EmptyRange`], [`SyncError::InvalidRange`], or
/// [`SyncError::SingleCommitRefused`].
pub fn render_commits(
    commits: &[RangeCommit],
    repo: &RepoId,
    base_branch: &str,
    render_opts: &RenderOptions,
    single_commit_policy: &SingleCommitPolicy,
) -> Result<(RenderedPr, Vec<String>), SyncError> {
    if commits.is_empty() {
        return Err(SyncError::EmptyRange);
    }

    let problems = range_problems_with_options(commits, render_opts.allow_merge_commits);
    if !problems.is_empty() {
        return Err(SyncError::InvalidRange(problems.join("\n")));
    }

    if let Some(ref privacy) = render_opts.public_privacy {
        let leak_messages = collect_commit_range_privacy_leaks(commits, privacy);
        if !leak_messages.is_empty() {
            return Err(SyncError::PublicPrivacyLeak(leak_messages.join("\n")));
        }
    }

    let warnings = match multi_commit_verdict(commits, single_commit_policy, base_branch) {
        MultiCommitVerdict::Ok => Vec::new(),
        MultiCommitVerdict::Warn(warning) => vec![warning],
        MultiCommitVerdict::Refuse(message) => return Err(SyncError::SingleCommitRefused(message)),
    };

    let lead =
        lead_commit(commits, render_opts.lead_prefix.as_deref()).ok_or(SyncError::EmptyRange)?;
    let head = commits.last().ok_or(SyncError::EmptyRange)?;

    let body_section = lead
        .body
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| {
            let processed = if render_opts.verbatim {
                text.to_owned()
            } else {
                gfm::unwrap_paragraphs(text)
            };
            gfm::linkify_code_references(&processed, repo, &lead.sha)
                .trim()
                .to_owned()
        });

    let trailer_lines = kept_trailers(commits, render_opts.trailers);
    let trailer_section = (!trailer_lines.is_empty()).then(|| trailer_lines.join("\n"));

    let above = match (body_section, trailer_section) {
        (Some(body), Some(trailers)) => format!("{body}\n\n{trailers}"),
        (Some(body), None) => body,
        (None, Some(trailers)) => trailers,
        (None, None) => String::new(),
    };

    let attribution_line = match &render_opts.attribution {
        AttributionPolicy::None => None,
        AttributionPolicy::Custom(text) => Some(text.clone()),
        AttributionPolicy::InheritFromCommits => {
            let ordered_trailers: Vec<_> = std::iter::once(lead)
                .chain(commits.iter().filter(|commit| commit.sha != lead.sha))
                .flat_map(|commit| commit.trailers.iter().cloned())
                .collect();
            let inherited = attribution::extract_from_trailers(&ordered_trailers);
            attribution::format_pr_footer(&inherited)
        }
    };

    let full_body = footer::assemble(&above, &head.sha, attribution_line.as_deref());

    if let Some(ref privacy) = render_opts.public_privacy {
        let rendered_text = format!("{}\n\n{full_body}", lead.subject);
        let rendered_leaks: Vec<String> = lint_public_privacy(&rendered_text, privacy)
            .into_iter()
            .map(|violation| violation.format_skill_message())
            .collect();
        if !rendered_leaks.is_empty() {
            return Err(SyncError::PublicPrivacyLeak(rendered_leaks.join("\n")));
        }
    }

    Ok((
        RenderedPr {
            title: lead.subject.clone(),
            body: full_body,
        },
        warnings,
    ))
}

fn collect_commit_range_privacy_leaks(
    commits: &[RangeCommit],
    privacy: &PublicPrivacyConfig,
) -> Vec<String> {
    commits
        .iter()
        .flat_map(|commit| {
            let short_sha = commit.sha.get(..7).unwrap_or(&commit.sha);
            let full_message = reconstruct_commit_text(commit);
            lint_public_privacy(&full_message, privacy)
                .into_iter()
                .map(move |violation| violation.format_skill_message_for_commit(short_sha))
        })
        .collect()
}

fn reconstruct_commit_text(commit: &RangeCommit) -> String {
    let body = if !commit.raw_body.trim().is_empty() {
        Some(commit.raw_body.as_str())
    } else {
        commit.body.as_deref()
    };
    let trailer_block = (!commit.trailers.is_empty()).then(|| {
        commit
            .trailers
            .iter()
            .map(|trailer| format!("{}: {}", trailer.key, trailer.value))
            .collect::<Vec<_>>()
            .join("\n")
    });

    match (body, trailer_block) {
        (Some(body_text), Some(trailers)) if !body_text.contains(&trailers) => {
            format!("{}\n\n{body_text}\n\n{trailers}", commit.subject)
        }
        (Some(body_text), _) => format!("{}\n\n{body_text}", commit.subject),
        (None, Some(trailers)) => format!("{}\n\n{trailers}", commit.subject),
        (None, None) => commit.subject.clone(),
    }
}

#[cfg(test)]
mod tests {
    use git_marshal_core::forge::FakeForge;

    use super::*;
    use crate::sync::orchestrate::{SyncOutcome, SyncRequest, sync_pull_request};
    use crate::sync::reconcile::{CheckOutcome, CheckRequest, check_pull_request};
    use crate::sync::test_support::{commit_with_trailers, one_commit};

    #[test]
    fn render_and_sync_omit_attribution_footer_when_commits_lack_assisted_by()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let commits = vec![one_commit(
            "abcdef1234567",
            "Human commit",
            "Plain rationale.",
        )];
        let opts = RenderOptions::default();
        let policy = SingleCommitPolicy::default();

        let (rendered, _) = render_commits(&commits, &repo, "master", &opts, &policy)?;
        let expected_marker =
            footer::format_marker("abcdef1234567", &footer::sha256_hex("Plain rationale."));
        assert_eq!(
            rendered.body,
            format!("Plain rationale.\n\n{expected_marker}")
        );
        assert!(!rendered.body.contains("Assisted by"));
        assert!(!rendered.body.contains("Claude Code"));

        let mut forge = FakeForge::new();
        let (created, _) = sync_pull_request(
            &mut forge,
            &SyncRequest {
                repo: &repo,
                head_ref: "human-commit",
                base_ref: "master",
                explicit_pr: None,
                commits: &commits,
                render_opts: &opts,
                single_commit_policy: &policy,
                draft: false,
                saved_backup_path: None,
                saved_backup_text: None,
                force: false,
            },
        )?;
        let SyncOutcome::Created { pr_number, .. } = created else {
            return Err(format!("expected Created, got {created:?}").into());
        };
        let (checked, _) = check_pull_request(
            &forge,
            &CheckRequest {
                repo: &repo,
                head_ref: "human-commit",
                base_ref: "master",
                explicit_pr: Some(pr_number),
                commits: &commits,
                render_opts: &opts,
                single_commit_policy: &policy,
            },
        )?;
        assert!(matches!(checked, CheckOutcome::InSync { .. }));
        Ok(())
    }

    #[test]
    fn render_and_sync_inherit_attributions_in_lead_first_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let policy = SingleCommitPolicy::default();
        let opts = RenderOptions::default();

        // Single commit with multiple Assisted-by trailers preserves share order.
        let single = vec![commit_with_trailers(
            "abcdef1234567",
            "Add attribution",
            "Inherit attribution from commits.",
            vec![
                ("Assisted-by", "claude-code:claude-opus-4-6"),
                ("Assisted-by", "claude-code:claude-sonnet-4-6"),
            ],
        )];
        let (rendered_single, _) = render_commits(&single, &repo, "master", &opts, &policy)?;
        assert!(
            rendered_single.body.ends_with(
                "\nAssisted by claude-code:claude-opus-4-6, claude-code:claude-sonnet-4-6"
            )
        );
        assert!(!rendered_single.body.contains("Assisted-by:"));

        // Multi-commit range whose commits credit different models merges in
        // first-seen order from the lead commit (deduplicated).
        let multi = vec![
            commit_with_trailers(
                "1111111111111",
                "Refactor core",
                "Extract helper before adding feature.",
                vec![
                    ("Assisted-by", "claude-code:claude-haiku-4-5"),
                    ("Assisted-by", "claude-code:claude-opus-4-6"),
                ],
            ),
            commit_with_trailers(
                "2222222222222",
                "Implement feature",
                "Build on extracted helper.",
                vec![
                    ("Multi-commit", "refactor-split"),
                    ("Assisted-by", "claude-code:claude-opus-4-6"),
                    ("Assisted-by", "claude-code:claude-sonnet-4-6"),
                ],
            ),
        ];
        let (rendered_multi, _) = render_commits(&multi, &repo, "master", &opts, &policy)?;
        assert!(rendered_multi.body.ends_with(
            "\nAssisted by claude-code:claude-opus-4-6, claude-code:claude-sonnet-4-6, claude-code:claude-haiku-4-5"
        ));

        // Explicit --no-footer omits the inherited line; --footer overrides it.
        let no_footer_opts = RenderOptions {
            attribution: AttributionPolicy::None,
            ..RenderOptions::default()
        };
        let (rendered_none, _) =
            render_commits(&single, &repo, "master", &no_footer_opts, &policy)?;
        assert!(!rendered_none.body.contains("Assisted by"));

        let custom_opts = RenderOptions {
            attribution: AttributionPolicy::Custom("Custom footer".to_owned()),
            ..RenderOptions::default()
        };
        let (rendered_custom, _) = render_commits(&single, &repo, "master", &custom_opts, &policy)?;
        assert!(rendered_custom.body.ends_with("\nCustom footer"));
        Ok(())
    }

    #[test]
    fn render_and_sync_unwrap_72_column_wrapped_prose_and_bullets()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let mut forge = FakeForge::new();
        let commits = vec![one_commit(
            "abcdef1234567",
            "Wrap commit body at 72 columns",
            "\
This paragraph is wrapped at seventy-two columns
across two lines without ending a sentence.

- First bullet wraps onto
  a second indented line.
- Second bullet stays separate.",
        )];
        let opts = RenderOptions::default();
        let policy = SingleCommitPolicy::default();

        let (rendered, _) = render_commits(&commits, &repo, "master", &opts, &policy)?;
        assert!(rendered.body.contains(
            "This paragraph is wrapped at seventy-two columns across two lines without ending a sentence."
        ));
        assert!(rendered.body.contains(
            "- First bullet wraps onto a second indented line.\n- Second bullet stays separate."
        ));

        let (created, _) = sync_pull_request(
            &mut forge,
            &SyncRequest {
                repo: &repo,
                head_ref: "wrapped-branch",
                base_ref: "master",
                explicit_pr: None,
                commits: &commits,
                render_opts: &opts,
                single_commit_policy: &policy,
                draft: false,
                saved_backup_path: None,
                saved_backup_text: None,
                force: false,
            },
        )?;
        let SyncOutcome::Created { pr_number, .. } = created else {
            return Err(format!("expected Created, got {created:?}").into());
        };

        let (checked, _) = check_pull_request(
            &forge,
            &CheckRequest {
                repo: &repo,
                head_ref: "wrapped-branch",
                base_ref: "master",
                explicit_pr: Some(pr_number),
                commits: &commits,
                render_opts: &opts,
                single_commit_policy: &policy,
            },
        )?;
        assert!(matches!(checked, CheckOutcome::InSync { .. }));

        Ok(())
    }

    #[test]
    fn render_and_sync_allow_unrelated_history_subtree_imports_and_explicit_merge_opt_in()
    -> Result<(), Box<dyn std::error::Error>> {
        let repo = RepoId::parse("nhooey/git-marshal")?;
        let policy = SingleCommitPolicy::default();

        let imported_root = RangeCommit {
            parents: Vec::new(),
            ..one_commit("1000000", "Initial upstream commit", "Upstream history.")
        };
        let subtree_merge = RangeCommit {
            parents: vec!["0000000".to_owned(), "1000000".to_owned()],
            ..commit_with_trailers(
                "2000000",
                "Import external subtree",
                "Merge external repository with unrelated histories.",
                vec![("Multi-commit", "subtree-import")],
            )
        };
        let subtree_range = vec![imported_root, subtree_merge];

        let mut forge = FakeForge::new();
        let (created, _) = sync_pull_request(
            &mut forge,
            &SyncRequest {
                repo: &repo,
                head_ref: "subtree-import",
                base_ref: "master",
                explicit_pr: None,
                commits: &subtree_range,
                render_opts: &RenderOptions::default(),
                single_commit_policy: &policy,
                draft: false,
                saved_backup_path: None,
                saved_backup_text: None,
                force: false,
            },
        )?;
        assert!(matches!(created, SyncOutcome::Created { .. }));

        // Ordinary merge commit is rejected by default, allowed with allow_merge_commits.
        let ordinary_merge = vec![RangeCommit {
            parents: vec!["aaaaaaa".to_owned(), "bbbbbbb".to_owned()],
            ..one_commit("ccccccc", "Merge main into feature", "Keep merge commit.")
        }];
        assert!(matches!(
            render_commits(
                &ordinary_merge,
                &repo,
                "master",
                &RenderOptions::default(),
                &policy
            ),
            Err(SyncError::InvalidRange(_))
        ));
        let opt_in = RenderOptions {
            allow_merge_commits: true,
            ..RenderOptions::default()
        };
        assert!(render_commits(&ordinary_merge, &repo, "master", &opt_in, &policy).is_ok());
        Ok(())
    }
}
