//! Pure commit-message parser and format linter.

mod body;
mod parse;
mod policy;
mod privacy;
mod subject;
mod trailers;

pub(crate) use body::{
    is_closing_fence, is_comment_marker_line, is_heading, is_list_marker, is_thematic_break,
    opening_fence,
};
pub use parse::{ParsedCommit, parse_commit_message, strip_git_commit_comments};
pub use policy::{
    CommitLintPolicy, CommitViolation, PROPER_NOUN_TECH_NAMES_YAML, ViolationSeverity,
    parse_proper_noun_tech_names,
};
pub use privacy::{
    DEFAULT_ALLOWED_HOME_NAMES, PrivacyLeakKind, PublicPrivacyConfig, lint_public_privacy,
};
pub use subject::is_conventional_subject;
pub use trailers::Trailer;
pub(crate) use trailers::parse_trailer_line;

/// Validates a raw commit message against `policy`, returning all violations in
/// deterministic order.
#[must_use]
pub fn lint_commit_message(raw: &str, policy: &CommitLintPolicy) -> Vec<CommitViolation> {
    let parsed = parse_commit_message(raw);
    let subject_violations = subject::lint_subject(&parsed.subject, policy);
    let separator_violation =
        (!parsed.has_blank_separator).then_some(CommitViolation::MissingBlankSeparator);
    let body_line_violations = body::lint_body_lines(raw, policy);
    let reminder_violations = if policy.check_reminders {
        parsed
            .body
            .as_deref()
            .map(|text| body::lint_body_reminders(text, &policy.exempt_proper_nouns))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let trailer_violations = trailers::lint_trailers(&parsed.trailers, policy);
    let privacy_violations = policy
        .public_privacy
        .as_ref()
        .map(|cfg| lint_public_privacy(raw, cfg))
        .unwrap_or_default();

    subject_violations
        .into_iter()
        .chain(separator_violation)
        .chain(body_line_violations)
        .chain(reminder_violations)
        .chain(trailer_violations)
        .chain(privacy_violations)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_clean_wrapped_commit_message() {
        let raw = "\
Add stack DAG topological ordering

Sort layers deterministically with a BTreeSet so rebuild output never
depends on hash seed order.

- First wrapped bullet item that stays under
  seventy-two characters on each line.
- Second bullet item.
";
        let violations = lint_commit_message(raw, &CommitLintPolicy::skill());
        assert_eq!(violations, Vec::new());
    }

    #[test]
    fn reports_subject_length_period_and_missing_separator() {
        let long_subject = format!("{}.", "a".repeat(75));
        let raw = format!("{long_subject}\nBody without blank line");
        let violations = lint_commit_message(&raw, &CommitLintPolicy::skill());
        assert_eq!(
            violations,
            vec![
                CommitViolation::SubjectTooLong {
                    actual: 76,
                    max: 72
                },
                CommitViolation::SubjectTrailingPeriod,
                CommitViolation::MissingBlankSeparator,
            ]
        );
    }

    #[test]
    fn reports_fixup_prefix_and_disallowed_multi_commit_reason() {
        let raw = "\
fixup! Adjust journal recovery

Multi-commit: wip-checkpoint
";
        let violations = lint_commit_message(raw, &CommitLintPolicy::skill());
        assert_eq!(
            violations,
            vec![
                CommitViolation::FixupOrSquashPrefix {
                    prefix: "fixup!".to_owned(),
                },
                CommitViolation::DisallowedMultiCommitReason {
                    reason: "wip-checkpoint".to_owned(),
                },
            ]
        );
    }
}
