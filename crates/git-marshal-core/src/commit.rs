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

/// A single mid-sentence hard line-wrap detected in a commit body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardWrapViolation {
    /// 1-based line number within the body of the line that ended mid-sentence.
    pub line: usize,
    /// 1-based line number within the body of the continuation line.
    pub next_line: usize,
    /// Trimmed text of the line that ended mid-sentence.
    pub text: String,
    /// Trimmed text of the continuation line.
    pub next_text: String,
}

/// Detects mid-sentence hard line-wraps inside prose paragraphs and list-item
/// continuations of a commit body.
///
/// Ignores fenced code blocks (` ``` ` / `~~~`), indented code blocks (4+
/// spaces outside a list), Markdown tables (`|`), headings (`#`), blockquotes
/// (`>`), thematic breaks, blank lines, and trailing git trailers (`Key:
/// value`).
#[must_use]
pub fn detect_hard_wrapped_lines(body: &str) -> Vec<HardWrapViolation> {
    #[derive(Default)]
    struct ScanState<'a> {
        fence: Option<(char, usize)>,
        in_list: bool,
        prev_prose: Option<(usize, &'a str)>,
        violations: Vec<HardWrapViolation>,
    }

    let normalized = body.replace("\r\n", "\n");
    let raw_lines: Vec<&str> = normalized.lines().collect();
    let trimmed_lines = trim_trailing_blank_lines(&raw_lines);
    let (content_lines, _) = split_trailing_trailers(trimmed_lines);

    let final_state =
        content_lines
            .iter()
            .enumerate()
            .fold(ScanState::default(), |mut state, (idx, &line)| {
                let line_no = idx + 1;
                let trimmed = line.trim_start();

                if let Some((open_ch, open_len)) = state.fence {
                    if is_closing_fence(trimmed, open_ch, open_len) {
                        state.fence = None;
                    }
                    state.prev_prose = None;
                    return state;
                }

                if let Some(fence) = opening_fence(trimmed) {
                    state.fence = Some(fence);
                    state.in_list = false;
                    state.prev_prose = None;
                    return state;
                }

                if trimmed.is_empty() {
                    state.in_list = false;
                    state.prev_prose = None;
                    return state;
                }

                if !state.in_list && leading_indent(line) >= 4 {
                    state.prev_prose = None;
                    return state;
                }

                if is_heading(trimmed)
                    || trimmed.starts_with('|')
                    || trimmed.starts_with('>')
                    || is_thematic_break(trimmed)
                {
                    state.in_list = false;
                    state.prev_prose = None;
                    return state;
                }

                if is_list_marker(trimmed) {
                    state.in_list = true;
                    state.prev_prose = Some((line_no, line));
                    return state;
                }

                if let Some((prev_no, prev_line)) = state.prev_prose
                    && !ends_sentence(prev_line)
                {
                    state.violations.push(HardWrapViolation {
                        line: prev_no,
                        next_line: line_no,
                        text: prev_line.trim().to_owned(),
                        next_text: line.trim().to_owned(),
                    });
                }

                state.prev_prose = Some((line_no, line));
                state
            });

    final_state.violations
}

fn opening_fence(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&ch| ch == first).count();
    if count < 3 {
        return None;
    }
    if first == '`' && trimmed[count..].contains('`') {
        return None;
    }
    Some((first, count))
}

fn is_closing_fence(trimmed: &str, open_ch: char, open_len: usize) -> bool {
    let count = trimmed.chars().take_while(|&ch| ch == open_ch).count();
    count >= open_len && trimmed[count..].trim().is_empty()
}

fn leading_indent(line: &str) -> usize {
    line.chars()
        .take_while(|&ch| ch == ' ' || ch == '\t')
        .map(|ch| if ch == '\t' { 4 } else { 1 })
        .sum()
}

fn is_heading(trimmed: &str) -> bool {
    let hashes = trimmed.chars().take_while(|&ch| ch == '#').count();
    if hashes == 0 || hashes > 6 {
        return false;
    }
    matches!(trimmed[hashes..].chars().next(), None | Some(' ' | '\t'))
}

fn is_thematic_break(trimmed: &str) -> bool {
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    if !matches!(first, '-' | '*' | '_') {
        return false;
    }
    let mut count = 0usize;
    for ch in trimmed.chars() {
        if ch == first {
            count += 1;
        } else if ch != ' ' && ch != '\t' {
            return false;
        }
    }
    count >= 3
}

fn is_list_marker(trimmed: &str) -> bool {
    let mut chars = trimmed.chars();
    match chars.next() {
        Some('-' | '*' | '+') => matches!(chars.next(), Some(' ' | '\t')),
        Some(ch) if ch.is_ascii_digit() => {
            let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
            if digits == 0 || digits > 9 {
                return false;
            }
            let mut rest = trimmed[digits..].chars();
            matches!(rest.next(), Some('.' | ')')) && matches!(rest.next(), Some(' ' | '\t'))
        }
        _ => false,
    }
}

fn ends_sentence(line: &str) -> bool {
    let core = line.trim_end().trim_end_matches([')', ']', '"', '\'', '`']);
    core.chars()
        .last()
        .is_some_and(|ch| matches!(ch, '.' | '!' | '?' | ':' | ';'))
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

    #[test]
    fn hard_wrap_detector_accepts_unwrapped_and_one_sentence_per_line_prose() {
        let body = "\
This is a single unwrapped paragraph that extends well past column seventy-two without any manual line breaks.

First sentence ends with a period.
Second sentence ends with a question mark?
Third sentence ends with an exclamation!
Fourth sentence introduces a detail:
Fifth sentence ends with a semicolon;
Sixth sentence ends inside parens (like this.)
Seventh sentence ends with a quote \"like this.\"
Eighth sentence ends with code `like this.`
Ninth sentence ends with brackets [see note.]
";
        assert_eq!(detect_hard_wrapped_lines(body), Vec::new());
    }

    #[test]
    fn hard_wrap_detector_accepts_lists_fences_tables_headings_blockquotes_and_trailers() {
        let body = "\
## Summary
Intro line right under heading.

- First unwrapped bullet item without terminal punctuation
- Second unwrapped bullet item without terminal punctuation
* Star bullet item
+ Plus bullet item
1. Ordered list item without period
2. Ordered item with two sentences.
   Second sentence on indented continuation line.

```rust
let wrapped_code =
    foo
    + bar
```

~~~text
line one inside tilde fence
line two inside tilde fence
~~~

    indented code line one
    indented code line two

| Column A | Column B |
| --- | --- |
| value one | value two |

> Quoted line one without punctuation
> Quoted line two without punctuation

Signed-off-by: Alice <alice@example.com>
Assisted-by: test:model
";
        assert_eq!(detect_hard_wrapped_lines(body), Vec::new());
    }

    #[test]
    fn hard_wrap_detector_flags_72_column_wrapped_prose_paragraph() {
        let body = "\
Validate subject length, separator lines, and trailer rules so stack
builds fail before pushing.
";
        assert_eq!(
            detect_hard_wrapped_lines(body),
            vec![HardWrapViolation {
                line: 1,
                next_line: 2,
                text: "Validate subject length, separator lines, and trailer rules so stack"
                    .to_owned(),
                next_text: "builds fail before pushing.".to_owned(),
            }]
        );
    }

    #[test]
    fn hard_wrap_detector_flags_hard_wrapped_bullet_continuation() {
        let body = "\
- Add a mechanical hard-wrap detector that rejects
  mid-sentence line breaks in bullet items.
";
        assert_eq!(
            detect_hard_wrapped_lines(body),
            vec![HardWrapViolation {
                line: 1,
                next_line: 2,
                text: "- Add a mechanical hard-wrap detector that rejects".to_owned(),
                next_text: "mid-sentence line breaks in bullet items.".to_owned(),
            }]
        );
    }

    #[test]
    fn hard_wrap_detector_flags_four_space_continuation_inside_ordered_list() {
        let body = "\
10. Ordered list item that wraps
    onto a four-space indented continuation line.
";
        assert_eq!(
            detect_hard_wrapped_lines(body),
            vec![HardWrapViolation {
                line: 1,
                next_line: 2,
                text: "10. Ordered list item that wraps".to_owned(),
                next_text: "onto a four-space indented continuation line.".to_owned(),
            }]
        );
    }
}
