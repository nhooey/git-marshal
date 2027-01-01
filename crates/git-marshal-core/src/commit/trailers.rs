//! Git trailer parsing (`Key: value`) and `Multi-commit:` policy validation.

use super::policy::{CommitLintPolicy, CommitViolation};

/// A single git trailer (`Key: value`) parsed from the trailing paragraph of a
/// commit message.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Trailer {
    pub key: String,
    pub value: String,
}

pub(super) fn lint_trailers(
    trailers: &[Trailer],
    policy: &CommitLintPolicy,
) -> Vec<CommitViolation> {
    let multi_commit_values: Vec<&str> = trailers
        .iter()
        .filter(|trailer| trailer.key.eq_ignore_ascii_case("Multi-commit"))
        .map(|trailer| trailer.value.as_str())
        .collect();

    let duplicate_violation =
        (multi_commit_values.len() > 1).then_some(CommitViolation::DuplicateMultiCommitTrailer);

    let reason_violations = multi_commit_values
        .into_iter()
        .filter(|reason| !policy.allowed_multi_commit_reasons.contains(*reason))
        .map(|reason| CommitViolation::DisallowedMultiCommitReason {
            reason: reason.to_owned(),
        });

    duplicate_violation
        .into_iter()
        .chain(reason_violations)
        .collect()
}

pub(super) fn split_trailing_trailers<'a>(lines: &'a [&'a str]) -> (&'a [&'a str], Vec<Trailer>) {
    if lines.is_empty() {
        return (lines, Vec::new());
    }

    let last_para_start = lines
        .iter()
        .rposition(|line| line.trim().is_empty())
        .map_or(0, |idx| idx + 1);

    let candidate_block = &lines[last_para_start..];
    let parsed: Option<Vec<Trailer>> = candidate_block
        .iter()
        .map(|line| parse_trailer_line(line))
        .collect();

    match parsed {
        Some(trailers) if !trailers.is_empty() => (&lines[..last_para_start], trailers),
        _ => (lines, Vec::new()),
    }
}

pub(crate) fn parse_trailer_line(line: &str) -> Option<Trailer> {
    let (raw_key, raw_value) = line.split_once(": ")?;
    let is_valid_key = !raw_key.is_empty()
        && raw_key
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic())
        && raw_key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-');

    if !is_valid_key {
        return None;
    }

    let value = raw_value.trim();
    if value.is_empty() {
        return None;
    }

    Some(Trailer {
        key: raw_key.to_owned(),
        value: value.to_owned(),
    })
}
