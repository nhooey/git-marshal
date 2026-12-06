//! Pure preferences parsing, range validation, trailer selection, and
//! single-commit pull request policy.

use std::collections::{BTreeMap, BTreeSet};

use comrak::nodes::{AstNode, NodeValue};
use comrak::{Arena, Options, parse_document};
use git_marshal_core::commit::{Trailer, detect_hard_wrapped_lines};

use crate::sync::fold::plain_text;

const MULTI_COMMIT_KEY: &str = "multi-commit";

/// One commit in a pull request range, ordered oldest-first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeCommit {
    pub sha: String,
    pub parents: Vec<String>,
    pub subject: String,
    pub body: Option<String>,
    pub raw_body: String,
    pub trailers: Vec<Trailer>,
}

/// Whether trailers from commits are dropped (default) or kept in the body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TrailerPolicy {
    #[default]
    Drop,
    Keep,
}

/// Enforcement level for pull requests with more than one commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MultipleCommitsMode {
    Refuse,
    Warn,
    Allow,
}

/// Policy loaded from `github-hygiene-single-commit-pull-requests` preferences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SingleCommitPolicy {
    pub multiple_commits: MultipleCommitsMode,
    pub allowed_reasons: Vec<String>,
}

impl Default for SingleCommitPolicy {
    fn default() -> Self {
        Self {
            multiple_commits: MultipleCommitsMode::Refuse,
            allowed_reasons: vec![
                "refactor-split".to_owned(),
                "vendored-import".to_owned(),
                "run-snapshot".to_owned(),
            ],
        }
    }
}

/// Outcome of validating a commit range against [`SingleCommitPolicy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MultiCommitVerdict {
    Ok,
    Warn(String),
    Refuse(String),
}

/// Parses `- Key: value` settings from a Markdown preferences file using
/// `comrak`.
#[must_use]
pub fn parse_preferences(markdown: &str) -> BTreeMap<String, String> {
    let arena = Arena::new();
    let options = Options::default();
    let root = parse_document(&arena, markdown, &options);

    collect_list_items(root)
        .into_iter()
        .filter_map(|item| {
            let paragraph = item
                .children()
                .find(|child| matches!(child.data.borrow().value, NodeValue::Paragraph))?;
            let text = plain_text(paragraph);
            let (raw_key, raw_value) = text.trim().split_once(':')?;
            let key = raw_key.trim().to_ascii_lowercase();
            let value = raw_value.trim().to_owned();
            (!key.is_empty()).then_some((key, value))
        })
        .collect()
}

/// Resolves a choice setting across preference files (user before project;
/// last valid entry wins).
#[must_use]
pub fn preference_choice<'a>(
    texts: &[String],
    key: &str,
    allowed: &[&'a str],
    default: &'a str,
) -> &'a str {
    let key_lower = key.to_ascii_lowercase();
    texts
        .iter()
        .filter_map(|text| parse_preferences(text).get(&key_lower).cloned())
        .map(|value| value.to_ascii_lowercase())
        .filter_map(|value| {
            allowed
                .iter()
                .copied()
                .find(|candidate| *candidate == value)
        })
        .next_back()
        .unwrap_or(default)
}

/// Resolves the last raw value for `key` across preference files.
#[must_use]
pub fn preference_value(texts: &[String], key: &str) -> Option<String> {
    let key_lower = key.to_ascii_lowercase();
    texts
        .iter()
        .filter_map(|text| parse_preferences(text).get(&key_lower).cloned())
        .next_back()
}

/// Builds a [`SingleCommitPolicy`] from preference file texts.
#[must_use]
pub fn single_commit_policy_from_preferences(texts: &[String]) -> SingleCommitPolicy {
    let defaults = SingleCommitPolicy::default();
    let mode = match preference_choice(
        texts,
        "multiple commits",
        &["refuse", "warn", "allow"],
        "refuse",
    ) {
        "warn" => MultipleCommitsMode::Warn,
        "allow" => MultipleCommitsMode::Allow,
        _ => MultipleCommitsMode::Refuse,
    };

    let allowed_reasons = match preference_value(texts, "allowed reasons") {
        Some(raw) => raw
            .split(',')
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(str::to_owned)
            .collect(),
        None => defaults.allowed_reasons,
    };

    SingleCommitPolicy {
        multiple_commits: mode,
        allowed_reasons,
    }
}

/// Returns the `Multi-commit:` trailer value on `commit`, if present.
#[must_use]
pub fn multi_commit_reason(commit: &RangeCommit) -> Option<&str> {
    commit.trailers.iter().find_map(|trailer| {
        trailer
            .key
            .eq_ignore_ascii_case(MULTI_COMMIT_KEY)
            .then_some(trailer.value.trim())
    })
}

/// Selects the lead commit: an explicit `--lead <sha-prefix>` match, else the
/// commit carrying a `Multi-commit:` trailer, else the first commit in range.
#[must_use]
pub fn lead_commit<'a>(
    commits: &'a [RangeCommit],
    lead_prefix: Option<&str>,
) -> Option<&'a RangeCommit> {
    if let Some(prefix) = lead_prefix
        && let Some(found) = commits.iter().find(|commit| commit.sha.starts_with(prefix))
    {
        return Some(found);
    }

    commits
        .iter()
        .find(|commit| multi_commit_reason(commit).is_some())
        .or_else(|| commits.first())
}

/// Returns trailers to append to the body under `policy`, always excluding
/// `Multi-commit:` and deduplicating case-insensitively by `(key, value)`.
#[must_use]
pub fn kept_trailers(commits: &[RangeCommit], policy: TrailerPolicy) -> Vec<String> {
    match policy {
        TrailerPolicy::Drop => Vec::new(),
        TrailerPolicy::Keep => commits
            .iter()
            .flat_map(|commit| commit.trailers.iter())
            .filter(|trailer| !trailer.key.eq_ignore_ascii_case(MULTI_COMMIT_KEY))
            .scan(BTreeSet::new(), |seen, trailer| {
                let key = (
                    trailer.key.to_ascii_lowercase(),
                    trailer.value.trim().to_owned(),
                );
                Some(seen.insert(key).then_some(trailer))
            })
            .flatten()
            .map(|trailer| format!("{}: {}", trailer.key, trailer.value.trim()))
            .collect(),
    }
}

/// Validates a commit range for `fixup!`, `squash!`, `amend!`, and merge
/// commits, which cannot form a clean pull request range.
#[must_use]
pub fn range_problems(commits: &[RangeCommit]) -> Vec<String> {
    let fixups = commits.iter().filter_map(|commit| {
        ["fixup", "squash", "amend"]
            .into_iter()
            .find(|kind| commit.subject.starts_with(&format!("{kind}! ")))
            .map(|kind| {
                format!(
                    "{} is a {kind}! commit: squash it first",
                    short_sha(&commit.sha)
                )
            })
    });

    let merges = commits
        .iter()
        .filter(|commit| commit.parents.len() > 1)
        .map(|commit| {
            format!(
                "{} is a merge commit: rebase the branch instead",
                short_sha(&commit.sha)
            )
        });

    fixups.chain(merges).collect()
}

/// Checks every commit in `commits` for mid-sentence hard-wrapped prose lines
/// in its commit body, returning one report per offending commit.
#[must_use]
pub fn hard_wrap_problems(commits: &[RangeCommit]) -> Vec<String> {
    commits
        .iter()
        .filter_map(|commit| {
            let body = commit.body.as_deref()?;
            let violations = detect_hard_wrapped_lines(body);
            if violations.is_empty() {
                return None;
            }
            let detail = violations
                .iter()
                .map(|v| {
                    format!(
                        "  body line {} -> {}:\n    {}: {:?}\n    {}: {:?}",
                        v.line, v.next_line, v.line, v.text, v.next_line, v.next_text
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            Some(format!(
                "commit {} has manually hard-wrapped prose in its commit body:\n{detail}",
                short_sha(&commit.sha)
            ))
        })
        .collect()
}

/// Formats hard-wrap problems with actionable remediation instructions.
#[must_use]
pub fn format_hard_wrap_error(problems: &[String]) -> String {
    format!(
        "{}\nUnwrap paragraphs onto a single line each, or use one sentence per line.",
        problems.join("\n")
    )
}

/// Evaluates the single-commit policy for `commits` against `base_branch`.
#[must_use]
pub fn multi_commit_verdict(
    commits: &[RangeCommit],
    policy: &SingleCommitPolicy,
    base_branch: &str,
) -> MultiCommitVerdict {
    if commits.len() <= 1 || policy.multiple_commits == MultipleCommitsMode::Allow {
        return MultiCommitVerdict::Ok;
    }

    let reason = commits.iter().find_map(multi_commit_reason);
    let allowed = reason.is_some_and(|value| {
        policy
            .allowed_reasons
            .iter()
            .any(|candidate| candidate == value)
    });

    if allowed {
        return MultiCommitVerdict::Ok;
    }

    let reason_detail = match reason {
        Some(value) => format!("its reason `Multi-commit: {value}` isn't allowed"),
        None => "no commit carries a `Multi-commit:` reason".to_owned(),
    };
    let message = format!(
        "single-commit policy: this range holds {} commits and {reason_detail} (allowed: {}).\n\
         Squash it into one commit, then push and re-sync:\n\
           git rebase --autosquash origin/{base_branch}\n\
           or: git reset --soft $(git merge-base origin/{base_branch} HEAD) && git commit\n\
           git push --force-with-lease",
        commits.len(),
        policy.allowed_reasons.join(", ")
    );

    match policy.multiple_commits {
        MultipleCommitsMode::Refuse => MultiCommitVerdict::Refuse(message),
        MultipleCommitsMode::Warn => MultiCommitVerdict::Warn(message),
        MultipleCommitsMode::Allow => MultiCommitVerdict::Ok,
    }
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

fn collect_list_items<'a>(node: &'a AstNode<'a>) -> Vec<&'a AstNode<'a>> {
    let own = matches!(node.data.borrow().value, NodeValue::Item(_)).then_some(node);
    own.into_iter()
        .chain(node.children().flat_map(collect_list_items))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_commit(sha: &str, subject: &str, trailers: Vec<(&str, &str)>) -> RangeCommit {
        RangeCommit {
            sha: sha.to_owned(),
            parents: vec!["0000000".to_owned()],
            subject: subject.to_owned(),
            body: None,
            raw_body: String::new(),
            trailers: trailers
                .into_iter()
                .map(|(key, value)| Trailer {
                    key: key.to_owned(),
                    value: value.to_owned(),
                })
                .collect(),
        }
    }

    #[test]
    fn parses_preferences_with_markdown_formatting() {
        let prefs = vec![
            "- **Multiple commits:** `warn`\n- Allowed reasons: refactor-split, run-snapshot\n"
                .to_owned(),
        ];
        let policy = single_commit_policy_from_preferences(&prefs);
        assert_eq!(policy.multiple_commits, MultipleCommitsMode::Warn);
        assert_eq!(
            policy.allowed_reasons,
            vec!["refactor-split".to_owned(), "run-snapshot".to_owned()]
        );
    }

    #[test]
    fn refuses_multi_commit_without_allowed_reason_and_allows_valid_reason() {
        let c1 = sample_commit("1111111", "First commit", vec![]);
        let c2 = sample_commit("2222222", "Second commit", vec![]);
        let policy = SingleCommitPolicy::default();

        assert!(matches!(
            multi_commit_verdict(&[c1.clone(), c2], &policy, "master"),
            MultiCommitVerdict::Refuse(_)
        ));

        let c2_allowed = sample_commit(
            "3333333",
            "Refactor module layout",
            vec![("Multi-commit", "refactor-split")],
        );
        assert_eq!(
            multi_commit_verdict(&[c1, c2_allowed], &policy, "master"),
            MultiCommitVerdict::Ok
        );
    }

    #[test]
    fn detects_fixup_and_merge_commits() {
        let fixup = sample_commit("aaaaaaa", "fixup! Initial commit", vec![]);
        let merge = RangeCommit {
            parents: vec!["1111111".to_owned(), "2222222".to_owned()],
            ..sample_commit("bbbbbbb", "Merge branch 'foo'", vec![])
        };
        let problems = range_problems(&[fixup, merge]);
        assert_eq!(problems.len(), 2);
        assert!(problems[0].contains("fixup!"));
        assert!(problems[1].contains("merge commit"));
    }
}
