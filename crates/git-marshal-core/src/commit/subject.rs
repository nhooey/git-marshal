//! Commit subject parsing and lint rules (Conventional Commits, length,
//! trailing punctuation, fixup/squash prefixes, and casing).

use super::policy::{CommitLintPolicy, CommitViolation};

const CONVENTIONAL_TYPES: &[&str] = &[
    "feat", "fix", "docs", "refactor", "chore", "test", "perf", "build", "ci", "style", "revert",
];

/// Returns `true` when `subject` matches the Conventional Commits format
/// `type(scope)!: description` (with optional `(scope)` and optional `!`).
#[must_use]
pub fn is_conventional_subject(subject: &str) -> bool {
    let Some((header, description)) = subject.split_once(": ") else {
        return false;
    };
    if description.trim().is_empty() {
        return false;
    }
    let header_no_bang = header.strip_suffix('!').unwrap_or(header);
    let commit_type = match header_no_bang.split_once('(') {
        Some((kind, rest)) => {
            let Some(scope) = rest.strip_suffix(')') else {
                return false;
            };
            if scope.is_empty()
                || !scope
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '/' | '.'))
            {
                return false;
            }
            kind
        }
        None => header_no_bang,
    };
    CONVENTIONAL_TYPES.contains(&commit_type)
}

pub(super) fn lint_subject(subject: &str, policy: &CommitLintPolicy) -> Vec<CommitViolation> {
    if subject.trim().is_empty() {
        return vec![CommitViolation::EmptySubject];
    }

    let length_violation = {
        let actual = subject.chars().count();
        (actual > policy.max_subject_chars).then_some(CommitViolation::SubjectTooLong {
            actual,
            max: policy.max_subject_chars,
        })
    };

    let period_violation = (!policy.allow_trailing_period && subject.ends_with('.'))
        .then_some(CommitViolation::SubjectTrailingPeriod);

    let fixup_violation = ["fixup!", "squash!", "amend!"]
        .into_iter()
        .find(|prefix| subject.starts_with(prefix))
        .map(|prefix| CommitViolation::FixupOrSquashPrefix {
            prefix: prefix.to_owned(),
        });

    let is_fixup = fixup_violation.is_some();
    let is_conventional = is_conventional_subject(subject);

    let conventional_violation = (policy.conventional_commits && !is_fixup && !is_conventional)
        .then_some(CommitViolation::InvalidConventionalSubject);

    let lowercase_violation = (policy.check_reminders
        && !is_fixup
        && !is_conventional
        && subject.chars().next().is_some_and(char::is_lowercase))
    .then_some(CommitViolation::LowercaseSubject);

    length_violation
        .into_iter()
        .chain(period_violation)
        .chain(fixup_violation)
        .chain(conventional_violation)
        .chain(lowercase_violation)
        .collect()
}
