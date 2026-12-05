//! Pure commit-message parser and format linter.

use std::collections::BTreeSet;

/// A single git trailer (`Key: value`) parsed from the trailing paragraph of a
/// commit message.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Trailer {
    pub key: String,
    pub value: String,
}

/// Structured representation of a raw git commit message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommit {
    pub subject: String,
    pub has_blank_separator: bool,
    pub body: Option<String>,
    pub trailers: Vec<Trailer>,
}

/// Policy enforced by [`lint_commit_message`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitLintPolicy {
    pub max_subject_chars: usize,
    pub max_body_line_chars: Option<usize>,
    pub allow_trailing_period: bool,
    pub allowed_multi_commit_reasons: BTreeSet<String>,
}

impl Default for CommitLintPolicy {
    fn default() -> Self {
        Self {
            max_subject_chars: 72,
            max_body_line_chars: Some(72),
            allow_trailing_period: false,
            allowed_multi_commit_reasons: ["refactor-split", "vendored-import", "run-snapshot"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        }
    }
}

/// A single commit-message policy violation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitViolation {
    EmptySubject,
    SubjectTooLong {
        actual: usize,
        max: usize,
    },
    SubjectTrailingPeriod,
    FixupOrSquashPrefix {
        prefix: String,
    },
    MissingBlankSeparator,
    BodyLineTooLong {
        line: usize,
        actual: usize,
        max: usize,
    },
    DisallowedMultiCommitReason {
        reason: String,
    },
    DuplicateMultiCommitTrailer,
}

/// Parses a raw commit message into its subject, body (excluding the trailing
/// trailer block), and trailers.
#[must_use]
pub fn parse_commit_message(raw: &str) -> ParsedCommit {
    let normalized = raw.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();

    let Some((&first, rest)) = lines.split_first() else {
        return ParsedCommit {
            subject: String::new(),
            has_blank_separator: true,
            body: None,
            trailers: Vec::new(),
        };
    };

    let subject = first.trim_end().to_owned();
    let trimmed_rest = trim_trailing_blank_lines(rest);

    if trimmed_rest.is_empty() {
        return ParsedCommit {
            subject,
            has_blank_separator: true,
            body: None,
            trailers: Vec::new(),
        };
    }

    let (has_blank_separator, body_lines) = match trimmed_rest.first() {
        Some(line) if line.trim().is_empty() => {
            (true, trim_leading_blank_lines(&trimmed_rest[1..]))
        }
        _ => (false, trimmed_rest),
    };

    let (content_lines, trailers) = split_trailing_trailers(body_lines);
    let content_lines = trim_trailing_blank_lines(content_lines);

    let body = if content_lines.is_empty() {
        None
    } else {
        Some(content_lines.join("\n"))
    };

    ParsedCommit {
        subject,
        has_blank_separator,
        body,
        trailers,
    }
}

/// Validates a raw commit message against `policy`, returning all violations in
/// deterministic order.
#[must_use]
pub fn lint_commit_message(raw: &str, policy: &CommitLintPolicy) -> Vec<CommitViolation> {
    let parsed = parse_commit_message(raw);
    let subject_violations = lint_subject(&parsed.subject, policy);
    let separator_violation =
        (!parsed.has_blank_separator).then_some(CommitViolation::MissingBlankSeparator);
    let body_violations = lint_body_lines(raw, policy);
    let trailer_violations = lint_trailers(&parsed.trailers, policy);

    subject_violations
        .into_iter()
        .chain(separator_violation)
        .chain(body_violations)
        .chain(trailer_violations)
        .collect()
}

fn lint_subject(subject: &str, policy: &CommitLintPolicy) -> Vec<CommitViolation> {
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

    length_violation
        .into_iter()
        .chain(period_violation)
        .chain(fixup_violation)
        .collect()
}

fn lint_body_lines(raw: &str, policy: &CommitLintPolicy) -> Vec<CommitViolation> {
    let Some(max) = policy.max_body_line_chars else {
        return Vec::new();
    };

    let normalized = raw.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    if lines.len() <= 2 {
        return Vec::new();
    }

    // Walk lines after the subject + separator while tracking fenced code blocks
    // and skipping table rows and bare URLs, which cannot be wrapped cleanly.
    lines
        .iter()
        .enumerate()
        .skip(2)
        .scan(false, |in_fence, (idx, &line)| {
            let trimmed = line.trim_start();
            let is_fence = trimmed.starts_with("```") || trimmed.starts_with("~~~");
            if is_fence {
                *in_fence = !*in_fence;
                return Some(None);
            }
            if *in_fence || is_unwrappable_body_line(trimmed) {
                return Some(None);
            }
            let actual = line.chars().count();
            let violation = (actual > max).then_some(CommitViolation::BodyLineTooLong {
                line: idx + 1,
                actual,
                max,
            });
            Some(violation)
        })
        .flatten()
        .collect()
}

fn is_unwrappable_body_line(trimmed: &str) -> bool {
    trimmed.starts_with('|')
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || parse_trailer_line(trimmed).is_some()
}

fn lint_trailers(trailers: &[Trailer], policy: &CommitLintPolicy) -> Vec<CommitViolation> {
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

fn trim_leading_blank_lines<'a>(lines: &'a [&'a str]) -> &'a [&'a str] {
    let start = lines
        .iter()
        .position(|line| !line.trim().is_empty())
        .unwrap_or(lines.len());
    &lines[start..]
}

fn trim_trailing_blank_lines<'a>(lines: &'a [&'a str]) -> &'a [&'a str] {
    let end = lines
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .map_or(0, |idx| idx + 1);
    &lines[..end]
}

fn split_trailing_trailers<'a>(lines: &'a [&'a str]) -> (&'a [&'a str], Vec<Trailer>) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_subject_body_and_trailers() {
        let raw = "\
Add commit linter

Validate subject length, separator lines, and trailer rules so stack
builds fail before pushing.

Multi-commit: refactor-split
Co-authored-by: Alice <alice@example.com>
";

        let parsed = parse_commit_message(raw);
        assert_eq!(parsed.subject, "Add commit linter");
        assert!(parsed.has_blank_separator);
        assert_eq!(
            parsed.body.as_deref(),
            Some(
                "Validate subject length, separator lines, and trailer rules so stack\n\
                 builds fail before pushing."
            )
        );
        assert_eq!(
            parsed.trailers,
            vec![
                Trailer {
                    key: "Multi-commit".to_owned(),
                    value: "refactor-split".to_owned(),
                },
                Trailer {
                    key: "Co-authored-by".to_owned(),
                    value: "Alice <alice@example.com>".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn accepts_clean_commit_message() {
        let raw = "\
Add stack DAG topological ordering

Sort layers deterministically with a BTreeSet so rebuild output never
depends on hash seed order.
";
        let violations = lint_commit_message(raw, &CommitLintPolicy::default());
        assert_eq!(violations, Vec::new());
    }

    #[test]
    fn reports_subject_length_period_and_missing_separator() {
        let long_subject = format!("{}.", "a".repeat(75));
        let raw = format!("{long_subject}\nBody without blank line");
        let violations = lint_commit_message(&raw, &CommitLintPolicy::default());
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
        let violations = lint_commit_message(raw, &CommitLintPolicy::default());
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

    #[test]
    fn skips_fenced_code_blocks_and_tables_for_body_line_length() {
        let raw = "\
Document wide table and code sample

| Column A | Column B | Column C | Column D | Column E | Column F | Column G |
| --- | --- | --- | --- | --- | --- | --- |

```rust
let very_long_code_line = \"this line is intentionally longer than seventy-two characters\";
```
";
        let violations = lint_commit_message(raw, &CommitLintPolicy::default());
        assert_eq!(violations, Vec::new());
    }
}
