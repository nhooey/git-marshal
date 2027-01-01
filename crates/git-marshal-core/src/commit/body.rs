//! Commit body GFM line-width linting, prose style reminders, and Markdown
//! line-syntax classifiers shared with [`crate::gfm`].

use std::collections::BTreeSet;

use crate::gfm;

use super::parse::trim_trailing_blank_lines;
use super::policy::{CommitLintPolicy, CommitViolation};
use super::trailers::{parse_trailer_line, split_trailing_trailers};

const KNOWN_CODE_EXTENSIONS: &[&str] = &[
    "rs", "toml", "nix", "md", "txt", "json", "yaml", "yml", "sh", "py", "ts", "js", "lock", "c",
    "h", "go", "java", "rb", "sql", "html", "css",
];

const NARRATION_FILLER_PHRASES: &[&str] = &[
    "this commit",
    "this pr",
    "this pull request",
    "this change",
    "this patch",
    "in this commit",
    "as requested",
    "i have",
    "i've",
    "i added",
    "i updated",
    "i fixed",
    "i changed",
    "i removed",
    "i refactored",
    "we have",
    "we've",
    "we added",
    "we updated",
    "we fixed",
    "we changed",
    "we removed",
    "we refactored",
];

pub(super) fn lint_body_reminders(
    body: &str,
    exempt_proper_nouns: &BTreeSet<String>,
) -> Vec<CommitViolation> {
    let segments = gfm::extract_prose_text_segments(body);
    let mut seen_tokens = BTreeSet::new();
    let mut seen_phrases = BTreeSet::new();
    let mut bare_tokens = Vec::new();
    let mut fillers = Vec::new();

    for segment in &segments {
        for raw_word in segment.split_whitespace() {
            let token = trim_token_punctuation(raw_word);
            if looks_like_bare_code_token(token, exempt_proper_nouns)
                && seen_tokens.insert(token.to_owned())
            {
                bare_tokens.push(CommitViolation::BareCodeToken {
                    token: token.to_owned(),
                });
            }
        }

        let lower = segment.to_ascii_lowercase();
        for &phrase in NARRATION_FILLER_PHRASES {
            if contains_phrase_boundary(&lower, phrase) && seen_phrases.insert(phrase) {
                fillers.push(CommitViolation::NarrationFiller {
                    phrase: phrase.to_owned(),
                });
            }
        }
    }

    bare_tokens.into_iter().chain(fillers).collect()
}

fn trim_token_punctuation(word: &str) -> &str {
    word.trim_matches(|ch: char| {
        matches!(
            ch,
            ',' | ';' | ':' | '!' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | '\'' | '.'
        )
    })
}

fn looks_like_bare_code_token(token: &str, exempt_proper_nouns: &BTreeSet<String>) -> bool {
    if token.len() < 3 || exempt_proper_nouns.contains(token) {
        return false;
    }

    // CLI long flags like `--range` or `--no-verify`.
    if let Some(rest) = token.strip_prefix("--")
        && rest
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic())
        && rest
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return true;
    }

    // Paths with directory separators (e.g. `crates/foo/src/lib.rs`, `./script.sh`, `src/commit.rs`).
    if token.contains('/') && !token.contains("://") {
        let segments: Vec<&str> = token.split('/').collect();
        let all_valid = segments.iter().all(|seg| {
            !seg.is_empty()
                && seg
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
        });
        if all_valid {
            let has_code_ext = segments
                .last()
                .is_some_and(|last| has_known_code_extension(last));
            let starts_relative =
                token.starts_with("./") || token.starts_with("../") || token.starts_with("~/");
            if segments.len() >= 3 || has_code_ext || starts_relative {
                return true;
            }
        }
    }

    // Standalone filenames with known code/config extensions (e.g. `Cargo.toml`, `flake.nix`).
    if !token.contains('/') && has_known_code_extension(token) {
        return true;
    }

    // `snake_case` identifiers (e.g. `detect_hard_wrapped_lines`, `max_body_line_chars`).
    if token.contains('_')
        && !token.starts_with('_')
        && !token.ends_with('_')
        && token.chars().any(|ch| ch.is_ascii_alphabetic())
        && token
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return true;
    }

    // `camelCase` identifiers (lowercase start + internal uppercase letter, ASCII alphanumeric).
    let mut chars = token.chars();
    chars.next().is_some_and(|ch| ch.is_ascii_lowercase())
        && chars.clone().any(|ch| ch.is_ascii_uppercase())
        && chars.all(|ch| ch.is_ascii_alphanumeric())
}

fn has_known_code_extension(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    stem.len() >= 2
        && stem
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
        && KNOWN_CODE_EXTENSIONS.contains(&ext)
}

fn contains_phrase_boundary(haystack_lower: &str, phrase: &str) -> bool {
    let bytes = haystack_lower.as_bytes();
    let phrase_len = phrase.len();
    haystack_lower.match_indices(phrase).any(|(start, _)| {
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let end = start + phrase_len;
        let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        before_ok && after_ok
    })
}

pub(super) fn lint_body_lines(raw: &str, policy: &CommitLintPolicy) -> Vec<CommitViolation> {
    let Some(max) = policy.max_body_line_chars else {
        return Vec::new();
    };

    let normalized = raw.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    if lines.len() <= 2 {
        return Vec::new();
    }

    // Identify trailing trailer block indices so all git trailers at the end
    // of the commit message are exempt from the column limit.
    let trimmed_body = trim_trailing_blank_lines(&lines[2..]);
    let (content_slice, _) = split_trailing_trailers(trimmed_body);
    let trailer_start_idx = 2 + content_slice.len();

    // Walk lines after the subject + separator while tracking fenced code
    // blocks (` ``` ` / `~~~`) and exempting tables, comment markers, trailers,
    // and lines whose single unbreakable token exceeds `max` characters.
    lines
        .iter()
        .enumerate()
        .skip(2)
        .scan(None::<(char, usize)>, |fence, (idx, &line)| {
            let trimmed = line.trim_start();
            if let Some((open_ch, open_len)) = *fence {
                if is_closing_fence(trimmed, open_ch, open_len) {
                    *fence = None;
                }
                return Some(None);
            }
            if let Some(opened) = opening_fence(trimmed) {
                *fence = Some(opened);
                return Some(None);
            }
            if trimmed.is_empty()
                || idx >= trailer_start_idx
                || is_exempt_body_line(line, trimmed, max)
            {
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

fn is_exempt_body_line(line: &str, trimmed: &str, max: usize) -> bool {
    trimmed.starts_with('|')
        || is_comment_marker_line(trimmed)
        || parse_trailer_line(trimmed).is_some_and(|trailer| trailer.key.contains('-'))
        || has_unbreakable_long_token(line, max)
}

/// Returns `true` when `line` cannot be wrapped to `max` chars without breaking
/// a single unbreakable token (URL, Nix store path, long inline code span,
/// etc.), either because the line has at most one unbreakable token after
/// stripping blockquote/list prefixes or because a single unbreakable token
/// exceeds `max` characters on its own.
fn has_unbreakable_long_token(line: &str, max: usize) -> bool {
    let content = strip_structural_prefix(line);
    if content.is_empty() {
        return false;
    }

    let tokens = unbreakable_tokens(content);
    tokens.len() <= 1 || tokens.iter().any(|token| token.chars().count() > max)
}

/// Strips leading indentation, blockquote markers (`> `), and list item
/// markers (`- `, `* `, `+ `, `1. `, `1) `) to reach the line's prose content.
fn strip_structural_prefix(mut text: &str) -> &str {
    loop {
        text = text.trim_start();
        if let Some(after_quote) = text.strip_prefix('>') {
            text = after_quote;
            continue;
        }
        if let Some(after_list) = strip_list_marker(text) {
            text = after_list;
            continue;
        }
        break;
    }
    text.trim_end()
}

fn strip_list_marker(trimmed: &str) -> Option<&str> {
    let mut chars = trimmed.chars();
    match chars.next() {
        Some('-' | '*' | '+') => {
            let next = chars.next()?;
            matches!(next, ' ' | '\t').then(|| &trimmed[1 + next.len_utf8()..])
        }
        Some(ch) if ch.is_ascii_digit() => {
            let digits = trimmed.chars().take_while(char::is_ascii_digit).count();
            if digits == 0 || digits > 9 {
                return None;
            }
            let after_digits = &trimmed[digits..];
            let mut rest = after_digits.chars();
            let punct = rest.next()?;
            let space = rest.next()?;
            (matches!(punct, '.' | ')') && matches!(space, ' ' | '\t'))
                .then(|| &after_digits[punct.len_utf8() + space.len_utf8()..])
        }
        _ => None,
    }
}

/// Splits `content` into unbreakable tokens, treating balanced inline code
/// spans (`` `...` ``) together with immediately adjacent non-whitespace
/// characters as a single unbreakable token.
fn unbreakable_tokens(content: &str) -> Vec<&str> {
    let bytes = content.as_bytes();
    let len = bytes.len();
    let mut tokens = Vec::new();
    let mut idx = 0usize;

    while idx < len {
        while idx < len && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= len {
            break;
        }

        let start = idx;
        while idx < len && !bytes[idx].is_ascii_whitespace() {
            if bytes[idx] == b'`' {
                let tick_start = idx;
                while idx < len && bytes[idx] == b'`' {
                    idx += 1;
                }
                let tick_count = idx - tick_start;
                if let Some(close_end) = find_closing_backticks(bytes, idx, tick_count) {
                    idx = close_end;
                }
            } else {
                idx += 1;
            }
        }
        tokens.push(&content[start..idx]);
    }

    tokens
}

fn find_closing_backticks(bytes: &[u8], from: usize, count: usize) -> Option<usize> {
    let len = bytes.len();
    let mut idx = from;
    while idx < len {
        if bytes[idx] == b'`' {
            let run_start = idx;
            while idx < len && bytes[idx] == b'`' {
                idx += 1;
            }
            if idx - run_start == count {
                return Some(idx);
            }
        } else {
            idx += 1;
        }
    }
    None
}

pub(crate) fn opening_fence(trimmed: &str) -> Option<(char, usize)> {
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

pub(crate) fn is_closing_fence(trimmed: &str, open_ch: char, open_len: usize) -> bool {
    let count = trimmed.chars().take_while(|&ch| ch == open_ch).count();
    count >= open_len && trimmed[count..].trim().is_empty()
}

pub(crate) fn is_heading(trimmed: &str) -> bool {
    let hashes = trimmed.chars().take_while(|&ch| ch == '#').count();
    if hashes == 0 || hashes > 6 {
        return false;
    }
    matches!(trimmed[hashes..].chars().next(), None | Some(' ' | '\t'))
}

pub(crate) fn is_thematic_break(trimmed: &str) -> bool {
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

pub(crate) fn is_list_marker(trimmed: &str) -> bool {
    strip_list_marker(trimmed).is_some()
}

pub(crate) fn is_comment_marker_line(trimmed: &str) -> bool {
    trimmed.starts_with("[//]: #") || (trimmed.starts_with("<!--") && trimmed.ends_with("-->"))
}

#[cfg(test)]
mod tests {
    use super::super::{CommitLintPolicy, CommitViolation, lint_commit_message};

    #[test]
    fn rejects_body_prose_lines_exceeding_72_chars() {
        let long_line = "This prose line is intentionally longer than seventy-two characters long.";
        assert_eq!(long_line.chars().count(), 73);
        let raw = format!("Enforce body line width\n\n{long_line}\n");
        let violations = lint_commit_message(&raw, &CommitLintPolicy::skill());
        assert_eq!(
            violations,
            vec![CommitViolation::BodyLineTooLong {
                line: 3,
                actual: 73,
                max: 72,
            }]
        );
    }

    #[test]
    fn accepts_body_prose_line_at_exactly_72_chars() {
        let exact_line = "This prose line is carefully sized to sit at exactly seventy-two chars..";
        assert_eq!(exact_line.chars().count(), 72);
        let raw = format!("Enforce body line width\n\n{exact_line}\n");
        assert_eq!(
            lint_commit_message(&raw, &CommitLintPolicy::skill()),
            Vec::new()
        );
    }

    #[test]
    fn exempts_fences_tables_unbreakable_tokens_trailers_and_comment_markers() {
        let raw = "\
Document exempt long lines in commit body

| Column A | Column B | Column C | Column D | Column E | Column F | Column G |
| --- | --- | --- | --- | --- | --- | --- |

```rust
let very_long_code_line = \"this line is intentionally longer than seventy-two characters\";
```

~~~text
another_very_long_line_inside_a_tilde_fenced_code_block_that_exceeds_seventy_two_chars
~~~

https://example.com/specs/commit-message-policy/v1/unwrapped-prose/long-path

- https://example.com/specs/commit-message-policy/v1/71-char-url-in-list

See /nix/store/0123456789abcdef0123456789abcdef-git-marshal-0.1.0/bin/git-marshal.

Run `git-marshal merge elevate --reason \"merge\" -- gh pr merge 123 --repo nhooey/repo --merge`.

[//]: # (pr-body: generated from 0123456789abcdef; digest 0123456789abcdef0123456789abcdef)

<!-- html comment marker that intentionally exceeds seventy-two characters in length -->

Assisted-by: antigravity:gemini-4-neon-with-a-very-long-model-identifier-name
Co-authored-by: Very Long Contributor Name <very-long-contributor-email@example.com>
Signed-off-by: Another Long Contributor Name <another-contributor-email@example.com>
";
        let violations = lint_commit_message(raw, &CommitLintPolicy::skill());
        assert_eq!(violations, Vec::new());
    }

    #[test]
    fn rejects_long_prose_containing_only_short_url_or_short_inline_code() {
        let raw = "\
Reject long prose with short tokens

See https://example.com/short for a detailed explanation that stretches past column 72.
Call `foo_bar` when rebuilding the stack so the line still exceeds seventy-two chars.
Note: This prose line starts with a word and colon but still exceeds seventy-two chars.
";
        let violations = lint_commit_message(raw, &CommitLintPolicy::skill());
        assert_eq!(
            violations,
            vec![
                CommitViolation::BodyLineTooLong {
                    line: 3,
                    actual: 87,
                    max: 72,
                },
                CommitViolation::BodyLineTooLong {
                    line: 4,
                    actual: 85,
                    max: 72,
                },
                CommitViolation::BodyLineTooLong {
                    line: 5,
                    actual: 87,
                    max: 72,
                },
            ]
        );
    }

    #[test]
    fn exempts_standard_proper_noun_tech_names_while_flagging_real_code_tokens() {
        let raw = "\
Align runtime defaults across platforms

Support macOS, NixOS, GitHub, OrbStack, JavaScript, and TypeScript
cleanly alongside iOS, iPadOS, gRPC, eBPF, mTLS, vCPU, Node.js, and
Next.js without false reminders.
";
        let policy = CommitLintPolicy::skill().with_reminders(true);
        assert_eq!(lint_commit_message(raw, &policy), Vec::new());

        let with_code = "\
Flag real identifiers beside proper nouns

Support macOS and NixOS, but still catch commitMsg, targetOS,
headRefName, and index.js in prose.
";
        assert_eq!(
            lint_commit_message(with_code, &policy),
            vec![
                CommitViolation::BareCodeToken {
                    token: "commitMsg".to_owned(),
                },
                CommitViolation::BareCodeToken {
                    token: "targetOS".to_owned(),
                },
                CommitViolation::BareCodeToken {
                    token: "headRefName".to_owned(),
                },
                CommitViolation::BareCodeToken {
                    token: "index.js".to_owned(),
                },
            ]
        );
    }
}
