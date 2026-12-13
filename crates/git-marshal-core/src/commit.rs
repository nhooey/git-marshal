//! Pure commit-message parser and format linter.

use std::collections::BTreeSet;

use crate::gfm;

const CONVENTIONAL_TYPES: &[&str] = &[
    "feat", "fix", "docs", "refactor", "chore", "test", "perf", "build", "ci", "style", "revert",
];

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

/// Enforcement level for a [`CommitViolation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ViolationSeverity {
    /// Rejects the commit or range (non-zero exit).
    Block,
    /// Emits a style reminder without blocking unless strict mode is enabled.
    Remind,
}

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
    pub check_hard_wrap: bool,
    pub conventional_commits: bool,
    pub check_reminders: bool,
    pub fixup_severity: ViolationSeverity,
    pub allowed_multi_commit_reasons: BTreeSet<String>,
}

impl Default for CommitLintPolicy {
    fn default() -> Self {
        Self {
            max_subject_chars: 72,
            max_body_line_chars: Some(72),
            allow_trailing_period: false,
            check_hard_wrap: false,
            conventional_commits: false,
            check_reminders: false,
            fixup_severity: ViolationSeverity::Block,
            allowed_multi_commit_reasons: ["refactor-split", "vendored-import", "run-snapshot"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        }
    }
}

impl CommitLintPolicy {
    /// Unified commit-message policy shared by merge gates, `stack build`,
    /// `sync`, `commit-msg`, and `check-commits`.
    ///
    /// Leaves body line length unbounded (`max_body_line_chars: None`) and
    /// enables mechanical hard-wrap detection via [`detect_hard_wrapped_lines`].
    #[must_use]
    pub fn skill() -> Self {
        Self {
            max_subject_chars: 72,
            max_body_line_chars: None,
            allow_trailing_period: false,
            check_hard_wrap: true,
            conventional_commits: false,
            check_reminders: false,
            fixup_severity: ViolationSeverity::Block,
            allowed_multi_commit_reasons: ["refactor-split", "vendored-import", "run-snapshot"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        }
    }

    /// Returns a copy of this policy with Conventional Commits enforcement
    /// enabled or disabled.
    #[must_use]
    pub fn with_conventional_commits(self, enabled: bool) -> Self {
        Self {
            conventional_commits: enabled,
            ..self
        }
    }

    /// Returns a copy of this policy with non-blocking style reminders enabled
    /// or disabled.
    #[must_use]
    pub fn with_reminders(self, enabled: bool) -> Self {
        Self {
            check_reminders: enabled,
            ..self
        }
    }

    /// Returns a copy of this policy with the severity of `fixup!`/`squash!`/
    /// `amend!` prefixes set to `severity`.
    #[must_use]
    pub fn with_fixup_severity(self, severity: ViolationSeverity) -> Self {
        Self {
            fixup_severity: severity,
            ..self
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
    HardWrappedBody(HardWrapViolation),
    InvalidConventionalSubject,
    LowercaseSubject,
    BareCodeToken {
        token: String,
    },
    NarrationFiller {
        phrase: String,
    },
    DisallowedMultiCommitReason {
        reason: String,
    },
    DuplicateMultiCommitTrailer,
}

impl CommitViolation {
    /// Returns whether this violation blocks or reminds under `policy`.
    #[must_use]
    pub const fn severity(&self, policy: &CommitLintPolicy) -> ViolationSeverity {
        match self {
            Self::EmptySubject
            | Self::SubjectTooLong { .. }
            | Self::SubjectTrailingPeriod
            | Self::MissingBlankSeparator
            | Self::BodyLineTooLong { .. }
            | Self::HardWrappedBody(_)
            | Self::InvalidConventionalSubject
            | Self::DisallowedMultiCommitReason { .. }
            | Self::DuplicateMultiCommitTrailer => ViolationSeverity::Block,
            Self::FixupOrSquashPrefix { .. } => policy.fixup_severity,
            Self::LowercaseSubject | Self::BareCodeToken { .. } | Self::NarrationFiller { .. } => {
                ViolationSeverity::Remind
            }
        }
    }

    /// Formats this violation using the uniform `git-hygiene-and-workflows`
    /// diagnostic template:
    /// ``commit-msg (`git-hygiene-and-workflows`): <finding>; <why>. <Do instead>.``
    #[must_use]
    pub fn format_skill_message(&self) -> String {
        let body = self.diagnostic_detail();
        format!("commit-msg (`git-hygiene-and-workflows`): {body}")
    }

    /// Formats this violation for a specific commit SHA in a range check.
    #[must_use]
    pub fn format_skill_message_for_commit(&self, short_sha: &str) -> String {
        let body = self.diagnostic_detail();
        format!("commit-msg (`git-hygiene-and-workflows`): [{short_sha}] {body}")
    }

    fn diagnostic_detail(&self) -> String {
        match self {
            Self::EmptySubject => {
                "subject is empty; every commit needs a concise summary line. Write an imperative subject under 72 characters.".to_owned()
            }
            Self::SubjectTooLong { actual, max } => format!(
                "subject is {actual} chars (max {max}); long subjects truncate in git log and GitHub UI. Tighten the subject to {max} characters or fewer."
            ),
            Self::SubjectTrailingPeriod => {
                "subject ends with a period; commit subjects are titles, not sentences. Remove the trailing period.".to_owned()
            }
            Self::FixupOrSquashPrefix { prefix } => format!(
                "subject starts with `{prefix}`; temporary autosquash commits must not land on shared branches. Squash it with `git rebase --autosquash` before pushing."
            ),
            Self::MissingBlankSeparator => {
                "missing blank line after subject; git tools treat line 2 as part of the subject without a separator. Insert an empty line between the subject and body.".to_owned()
            }
            Self::BodyLineTooLong { line, actual, max } => format!(
                "body line {line} is {actual} chars (max {max}); line exceeds the configured body column limit. Shorten or split the line to {max} characters or fewer."
            ),
            Self::HardWrappedBody(violation) => format!(
                "hard-wrapped body prose at body line {} -> {}; manual mid-sentence line breaks render poorly in GitHub PR bodies. Unwrap paragraphs onto a single line each or write one sentence per line.",
                violation.line, violation.next_line
            ),
            Self::InvalidConventionalSubject => {
                "subject does not match Conventional Commits format; `Conventional commits: on` is enabled for this repository. Prefix the subject with `type(scope)!: description` (for example `feat(cli): add check-commits`).".to_owned()
            }
            Self::LowercaseSubject => {
                "subject starts with a lowercase letter without a Conventional Commits prefix; non-Conventional subjects use sentence case. Capitalize the first word or use a Conventional `type: subject` prefix.".to_owned()
            }
            Self::BareCodeToken { token } => format!(
                "bare code token `{token}` outside backticks; unquoted paths, flags, and identifiers blur into prose and miss code-reference linkification. Wrap `{token}` in backticks."
            ),
            Self::NarrationFiller { phrase } => format!(
                "narration filler \"{phrase}\" in commit body; commit messages should state the delta and why directly rather than narrating authorship. Rewrite in direct present-tense delta framing."
            ),
            Self::DisallowedMultiCommitReason { reason } => format!(
                "disallowed `Multi-commit: {reason}` trailer; only configured multi-commit exceptions are permitted. Use an allowed reason or squash the branch into one commit."
            ),
            Self::DuplicateMultiCommitTrailer => {
                "duplicate `Multi-commit:` trailer; a commit may declare at most one multi-commit reason. Keep a single `Multi-commit:` trailer.".to_owned()
            }
        }
    }
}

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

/// Validates a raw commit message against `policy`, returning all violations in
/// deterministic order.
#[must_use]
pub fn lint_commit_message(raw: &str, policy: &CommitLintPolicy) -> Vec<CommitViolation> {
    let parsed = parse_commit_message(raw);
    let subject_violations = lint_subject(&parsed.subject, policy);
    let separator_violation =
        (!parsed.has_blank_separator).then_some(CommitViolation::MissingBlankSeparator);
    let body_line_violations = lint_body_lines(raw, policy);
    let hard_wrap_violations = if policy.check_hard_wrap {
        parsed
            .body
            .as_deref()
            .map(detect_hard_wrapped_lines)
            .unwrap_or_default()
            .into_iter()
            .map(CommitViolation::HardWrappedBody)
            .collect()
    } else {
        Vec::new()
    };
    let reminder_violations = if policy.check_reminders {
        parsed
            .body
            .as_deref()
            .map(lint_body_reminders)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let trailer_violations = lint_trailers(&parsed.trailers, policy);

    subject_violations
        .into_iter()
        .chain(separator_violation)
        .chain(body_line_violations)
        .chain(hard_wrap_violations)
        .chain(reminder_violations)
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

fn lint_body_reminders(body: &str) -> Vec<CommitViolation> {
    let segments = gfm::extract_prose_text_segments(body);
    let mut seen_tokens = BTreeSet::new();
    let mut seen_phrases = BTreeSet::new();
    let mut bare_tokens = Vec::new();
    let mut fillers = Vec::new();

    for segment in &segments {
        for raw_word in segment.split_whitespace() {
            let token = trim_token_punctuation(raw_word);
            if looks_like_bare_code_token(token) && seen_tokens.insert(token.to_owned()) {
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

fn looks_like_bare_code_token(token: &str) -> bool {
    if token.len() < 3 {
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
    if chars.next().is_some_and(|ch| ch.is_ascii_lowercase())
        && chars.clone().any(|ch| ch.is_ascii_uppercase())
        && chars.all(|ch| ch.is_ascii_alphanumeric())
    {
        return true;
    }

    false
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
    let content_text = content_lines.join("\n");
    let non_prose_lines = gfm::non_prose_line_numbers(&content_text);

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

                if non_prose_lines.contains(&line_no) {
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
