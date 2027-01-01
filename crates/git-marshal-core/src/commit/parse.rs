//! Raw commit-message parsing and git comment/scissors stripping.

use super::trailers::{Trailer, split_trailing_trailers};

/// Structured representation of a raw git commit message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommit {
    pub subject: String,
    pub has_blank_separator: bool,
    pub body: Option<String>,
    pub trailers: Vec<Trailer>,
}

/// Strips git's scissors section (`# --- >8 ---`) and trailing single-`#`
/// status comment lines from a commit message file while preserving Markdown
/// `##` headings in the commit body.
#[must_use]
pub fn strip_git_commit_comments(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized
        .lines()
        .take_while(|line| {
            let trimmed = line.trim();
            !(trimmed.starts_with('#') && trimmed.contains(" >8 "))
        })
        .collect();

    let end = lines
        .iter()
        .rposition(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && !is_git_comment_line(trimmed)
        })
        .map_or(0, |idx| idx + 1);

    lines[..end].join("\n")
}

fn is_git_comment_line(trimmed: &str) -> bool {
    trimmed == "#" || (trimmed.starts_with('#') && !trimmed.starts_with("##"))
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

pub(super) fn trim_leading_blank_lines<'a>(lines: &'a [&'a str]) -> &'a [&'a str] {
    let start = lines
        .iter()
        .position(|line| !line.trim().is_empty())
        .unwrap_or(lines.len());
    &lines[start..]
}

pub(super) fn trim_trailing_blank_lines<'a>(lines: &'a [&'a str]) -> &'a [&'a str] {
    let end = lines
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .map_or(0, |idx| idx + 1);
    &lines[..end]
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
}
