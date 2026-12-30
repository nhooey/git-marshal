//! Pure commit-message parser and format linter.

use std::cmp::Reverse;
use std::collections::BTreeSet;

use crate::gfm;

/// Non-personal or generic documentation usernames exempted from local
/// home-directory path detection by default (matched ASCII case-insensitively).
pub const DEFAULT_ALLOWED_HOME_NAMES: &[&str] =
    &["Shared", "example", "linuxbrew", "user", "username"];

const UNIX_HOME_PREFIXES: &[&str] = &["/Users/", "/home/"];
const WINDOWS_HOME_MARKERS_LOWER: &[&str] = &[":\\users\\", ":/users/"];

const CONVENTIONAL_TYPES: &[&str] = &[
    "feat", "fix", "docs", "refactor", "chore", "test", "perf", "build", "ci", "style", "revert",
];

const KNOWN_CODE_EXTENSIONS: &[&str] = &[
    "rs", "toml", "nix", "md", "txt", "json", "yaml", "yml", "sh", "py", "ts", "js", "lock", "c",
    "h", "go", "java", "rb", "sql", "html", "css",
];

/// Embedded shipped YAML dictionary of standard proper-noun technology names
/// exempted from the bare-code-token commit-message heuristic.
pub const PROPER_NOUN_TECH_NAMES_YAML: &str = include_str!("proper-noun-tech-names.yaml");

/// Parses a YAML list of proper-noun technology names into a deterministic set.
///
/// # Errors
///
/// Returns a [`serde_yaml_ng::Error`] if `yaml` is not a valid YAML sequence of
/// strings.
pub fn parse_proper_noun_tech_names(yaml: &str) -> Result<BTreeSet<String>, serde_yaml_ng::Error> {
    let entries: Vec<String> = serde_yaml_ng::from_str(yaml)?;
    Ok(entries.into_iter().collect())
}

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

/// Category of a [`CommitViolation::PublicPrivacyLeak`] finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PrivacyLeakKind {
    /// Host-specific local home directory path (for example `/Users/<name>`,
    /// `/home/<name>`, or `C:\Users\<name>`).
    LocalHomePath,
    /// Caller-supplied private repository name or `owner/name` slug.
    PrivateRepository,
}

/// Pure, caller-parameterized configuration for blocking public-repository
/// privacy leaks in commit messages.
///
/// Contains zero hardcoded private repository names and performs no I/O or
/// environment lookups; callers supply runtime private repository slugs and
/// any additional local home prefixes explicitly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicPrivacyConfig {
    /// Detect host-specific local home directory paths (`/Users/<name>`,
    /// `/home/<name>`, and Windows `<drive>:\Users\<name>`).
    pub check_home_paths: bool,
    /// Non-personal or generic documentation home-directory usernames exempted
    /// from local home-path detection (matched ASCII case-insensitively).
    pub allowed_home_names: BTreeSet<String>,
    /// Explicit local home-directory prefixes (for example `/var/home/<name>`
    /// derived from runtime `$HOME`) blocked verbatim at path boundaries.
    pub forbidden_home_prefixes: BTreeSet<String>,
    /// Private repository names or `owner/name` slugs forbidden in public
    /// commit messages (matched ASCII case-insensitively at identifier/path
    /// boundaries).
    pub private_repositories: BTreeSet<String>,
}

impl Default for PublicPrivacyConfig {
    fn default() -> Self {
        Self {
            check_home_paths: true,
            allowed_home_names: DEFAULT_ALLOWED_HOME_NAMES
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            forbidden_home_prefixes: BTreeSet::new(),
            private_repositories: BTreeSet::new(),
        }
    }
}

impl PublicPrivacyConfig {
    /// Returns a copy with built-in local home-path detection enabled or
    /// disabled.
    #[must_use]
    pub fn with_check_home_paths(self, enabled: bool) -> Self {
        Self {
            check_home_paths: enabled,
            ..self
        }
    }

    /// Returns a copy replacing `allowed_home_names` with `names`.
    #[must_use]
    pub fn with_allowed_home_names<I, S>(self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            allowed_home_names: names.into_iter().map(Into::into).collect(),
            ..self
        }
    }

    /// Returns a copy replacing `forbidden_home_prefixes` with `prefixes`.
    #[must_use]
    pub fn with_forbidden_home_prefixes<I, S>(self, prefixes: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            forbidden_home_prefixes: prefixes.into_iter().map(Into::into).collect(),
            ..self
        }
    }

    /// Returns a copy replacing `private_repositories` with `repos`.
    #[must_use]
    pub fn with_private_repositories<I, S>(self, repos: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            private_repositories: repos.into_iter().map(Into::into).collect(),
            ..self
        }
    }
}

/// Policy enforced by [`lint_commit_message`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitLintPolicy {
    pub max_subject_chars: usize,
    pub max_body_line_chars: Option<usize>,
    pub allow_trailing_period: bool,
    pub conventional_commits: bool,
    pub check_reminders: bool,
    pub fixup_severity: ViolationSeverity,
    pub allowed_multi_commit_reasons: BTreeSet<String>,
    pub exempt_proper_nouns: BTreeSet<String>,
    pub public_privacy: Option<PublicPrivacyConfig>,
}

impl Default for CommitLintPolicy {
    fn default() -> Self {
        Self {
            max_subject_chars: 72,
            max_body_line_chars: Some(72),
            allow_trailing_period: false,
            conventional_commits: false,
            check_reminders: false,
            fixup_severity: ViolationSeverity::Block,
            allowed_multi_commit_reasons: ["refactor-split", "vendored-import", "run-snapshot"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            exempt_proper_nouns: parse_proper_noun_tech_names(PROPER_NOUN_TECH_NAMES_YAML)
                .unwrap_or_default(),
            public_privacy: Some(PublicPrivacyConfig::default()),
        }
    }
}

impl CommitLintPolicy {
    /// Unified commit-message policy shared by merge gates, `stack build`,
    /// `commit-msg`, and `check-commits`.
    ///
    /// Enforces 72-character limits on the subject and body prose lines,
    /// exempting fenced code blocks, Markdown tables, lines with a single
    /// unbreakable token exceeding 72 characters, git trailers, and HTML
    /// comment markers.
    #[must_use]
    pub fn skill() -> Self {
        Self::default()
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

    /// Returns a copy of this policy with public-repository privacy checking
    /// set to `public_privacy` (`None` disables checks for confirmed private
    /// repositories).
    #[must_use]
    pub fn with_public_privacy(self, public_privacy: Option<PublicPrivacyConfig>) -> Self {
        Self {
            public_privacy,
            ..self
        }
    }

    /// Returns a copy of this policy with public-repository privacy checking
    /// disabled (for confirmed private repositories).
    #[must_use]
    pub fn without_public_privacy(self) -> Self {
        self.with_public_privacy(None)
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
    PublicPrivacyLeak {
        kind: PrivacyLeakKind,
        matched: String,
        line: usize,
    },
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
            | Self::InvalidConventionalSubject
            | Self::DisallowedMultiCommitReason { .. }
            | Self::DuplicateMultiCommitTrailer
            | Self::PublicPrivacyLeak { .. } => ViolationSeverity::Block,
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
            Self::PublicPrivacyLeak {
                kind: PrivacyLeakKind::LocalHomePath,
                matched,
                line,
            } => format!(
                "line {line} leaks local home path `{matched}` in a public repository; public commits must not expose host-specific user paths. Replace it with a repo-relative path, `~/...`, or a generic placeholder such as `/Users/<user>`."
            ),
            Self::PublicPrivacyLeak {
                kind: PrivacyLeakKind::PrivateRepository,
                matched,
                line,
            } => format!(
                "line {line} names private repository `{matched}` in a public repository; public commits and mirrored pull requests must not reference private repositories. Describe the component generically without naming the private repository."
            ),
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
    let reminder_violations = if policy.check_reminders {
        parsed
            .body
            .as_deref()
            .map(|body| lint_body_reminders(body, &policy.exempt_proper_nouns))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let trailer_violations = lint_trailers(&parsed.trailers, policy);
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

/// Scans raw commit or pull-request text (subject, body, code blocks, inline
/// code, and trailers) for public-repository privacy leaks under `config`.
///
/// Returns [`CommitViolation::PublicPrivacyLeak`] entries in deterministic
/// line and reading order.
#[must_use]
pub fn lint_public_privacy(raw: &str, config: &PublicPrivacyConfig) -> Vec<CommitViolation> {
    if !config.check_home_paths
        && config.forbidden_home_prefixes.is_empty()
        && config.private_repositories.is_empty()
    {
        return Vec::new();
    }

    let allowed_lower: BTreeSet<String> = config
        .allowed_home_names
        .iter()
        .map(|name| name.trim().to_ascii_lowercase())
        .filter(|name| !name.is_empty())
        .collect();

    let forbidden_prefixes: Vec<String> = config
        .forbidden_home_prefixes
        .iter()
        .map(|prefix| prefix.trim().trim_end_matches(['/', '\\']).to_owned())
        .filter(|prefix| !prefix.is_empty())
        .collect();

    let mut private_repos: Vec<(&str, String)> = config
        .private_repositories
        .iter()
        .map(|entry| entry.trim())
        .filter(|entry| !entry.is_empty())
        .map(|entry| (entry, entry.to_ascii_lowercase()))
        .collect();
    private_repos.sort_by(|a, b| {
        Reverse(a.0.len())
            .cmp(&Reverse(b.0.len()))
            .then(a.0.cmp(b.0))
    });

    let normalized = raw.replace("\r\n", "\n");
    normalized
        .lines()
        .enumerate()
        .flat_map(|(idx, line)| {
            scan_line_public_privacy(
                idx + 1,
                line,
                config.check_home_paths,
                &allowed_lower,
                &forbidden_prefixes,
                &private_repos,
            )
        })
        .collect()
}

fn scan_line_public_privacy(
    line_no: usize,
    line: &str,
    check_home_paths: bool,
    allowed_lower: &BTreeSet<String>,
    forbidden_prefixes: &[String],
    private_repos: &[(&str, String)],
) -> Vec<CommitViolation> {
    let mut hits: Vec<(usize, PrivacyLeakKind, String)> = Vec::new();

    if check_home_paths {
        scan_unix_home_paths(line, allowed_lower, &mut hits);
        scan_windows_home_paths(line, allowed_lower, &mut hits);
    }

    if !forbidden_prefixes.is_empty() {
        scan_forbidden_home_prefixes(line, forbidden_prefixes, &mut hits);
    }

    if !private_repos.is_empty() {
        scan_private_repositories(line, private_repos, &mut hits);
    }

    hits.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));

    let mut seen: BTreeSet<(PrivacyLeakKind, String)> = BTreeSet::new();
    hits.into_iter()
        .filter(|(_, kind, matched)| seen.insert((*kind, matched.to_ascii_lowercase())))
        .map(|(_, kind, matched)| CommitViolation::PublicPrivacyLeak {
            kind,
            matched,
            line: line_no,
        })
        .collect()
}

fn has_home_path_leading_boundary(before: &str) -> bool {
    if before.is_empty() {
        return true;
    }
    if before.to_ascii_lowercase().ends_with("file://") {
        return true;
    }
    before.chars().next_back().is_none_or(|ch| {
        !ch.is_ascii_alphanumeric() && !matches!(ch, '_' | '.' | '/' | '~' | '$' | '-')
    })
}

fn extract_home_username_segment(after: &str) -> Option<&str> {
    let raw_len = after
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        .count();
    let trimmed = after[..raw_len].trim_end_matches('.');
    if trimmed.is_empty() {
        return None;
    }
    let first = trimmed.as_bytes().first().copied()?;
    if !(first.is_ascii_alphanumeric() || first == b'_') {
        return None;
    }
    Some(trimmed)
}

fn scan_unix_home_paths(
    line: &str,
    allowed_lower: &BTreeSet<String>,
    hits: &mut Vec<(usize, PrivacyLeakKind, String)>,
) {
    for &prefix in UNIX_HOME_PREFIXES {
        for (start, _) in line.match_indices(prefix) {
            if !has_home_path_leading_boundary(&line[..start]) {
                continue;
            }
            let after = &line[start + prefix.len()..];
            let Some(segment) = extract_home_username_segment(after) else {
                continue;
            };
            if allowed_lower.contains(&segment.to_ascii_lowercase()) {
                continue;
            }
            hits.push((
                start,
                PrivacyLeakKind::LocalHomePath,
                format!("{prefix}{segment}"),
            ));
        }
    }
}

fn scan_windows_home_paths(
    line: &str,
    allowed_lower: &BTreeSet<String>,
    hits: &mut Vec<(usize, PrivacyLeakKind, String)>,
) {
    let line_lower = line.to_ascii_lowercase();
    for &marker in WINDOWS_HOME_MARKERS_LOWER {
        for (marker_start, _) in line_lower.match_indices(marker) {
            if marker_start == 0 {
                continue;
            }
            let drive_start = marker_start - 1;
            let Some(drive_byte) = line.as_bytes().get(drive_start).copied() else {
                continue;
            };
            if !drive_byte.is_ascii_alphabetic() {
                continue;
            }
            if !line.is_char_boundary(drive_start) {
                continue;
            }
            if line[..drive_start]
                .chars()
                .next_back()
                .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            {
                continue;
            }
            let marker_end = marker_start + marker.len();
            let after = &line[marker_end..];
            let Some(segment) = extract_home_username_segment(after) else {
                continue;
            };
            if allowed_lower.contains(&segment.to_ascii_lowercase()) {
                continue;
            }
            let prefix = &line[drive_start..marker_end];
            hits.push((
                drive_start,
                PrivacyLeakKind::LocalHomePath,
                format!("{prefix}{segment}"),
            ));
        }
    }
}

fn scan_forbidden_home_prefixes(
    line: &str,
    forbidden_prefixes: &[String],
    hits: &mut Vec<(usize, PrivacyLeakKind, String)>,
) {
    for prefix in forbidden_prefixes {
        for (start, _) in line.match_indices(prefix.as_str()) {
            if !has_home_path_leading_boundary(&line[..start]) {
                continue;
            }
            let end = start + prefix.len();
            let after = &line[end..];
            let after_ok = match after.chars().next() {
                None | Some('/' | '\\') => true,
                Some('.') => after[1..]
                    .chars()
                    .next()
                    .is_none_or(|next| !next.is_ascii_alphanumeric() && !matches!(next, '_' | '-')),
                Some(ch) => !ch.is_ascii_alphanumeric() && !matches!(ch, '_' | '-'),
            };
            if after_ok {
                hits.push((start, PrivacyLeakKind::LocalHomePath, prefix.clone()));
            }
        }
    }
}

fn is_repo_identifier_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-')
}

fn scan_private_repositories(
    line: &str,
    private_repos: &[(&str, String)],
    hits: &mut Vec<(usize, PrivacyLeakKind, String)>,
) {
    let line_lower = line.to_ascii_lowercase();
    let mut covered_spans: Vec<(usize, usize)> = Vec::new();

    for (canonical, needle_lower) in private_repos {
        for (start, _) in line_lower.match_indices(needle_lower.as_str()) {
            let end = start + needle_lower.len();
            let before_ok = line[..start]
                .chars()
                .next_back()
                .is_none_or(|ch| !is_repo_identifier_char(ch));
            let after_ok = line[end..]
                .chars()
                .next()
                .is_none_or(|ch| !is_repo_identifier_char(ch));
            if !before_ok || !after_ok {
                continue;
            }
            if covered_spans
                .iter()
                .any(|&(cov_start, cov_end)| start >= cov_start && end <= cov_end)
            {
                continue;
            }
            covered_spans.push((start, end));
            hits.push((
                start,
                PrivacyLeakKind::PrivateRepository,
                (*canonical).to_owned(),
            ));
        }
    }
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

fn lint_body_reminders(body: &str, exempt_proper_nouns: &BTreeSet<String>) -> Vec<CommitViolation> {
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

fn lint_body_lines(raw: &str, policy: &CommitLintPolicy) -> Vec<CommitViolation> {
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
    fn shipped_proper_noun_tech_names_yaml_is_valid_sorted_and_unique()
    -> Result<(), serde_yaml_ng::Error> {
        let entries: Vec<String> = serde_yaml_ng::from_str(PROPER_NOUN_TECH_NAMES_YAML)?;
        assert!(!entries.is_empty());
        assert!(entries.iter().all(|entry| !entry.trim().is_empty()));
        for pair in entries.windows(2) {
            assert!(
                pair[0] < pair[1],
                "proper-noun-tech-names.yaml out of order or duplicate: {:?} >= {:?}",
                pair[0],
                pair[1]
            );
        }

        let parsed = parse_proper_noun_tech_names(PROPER_NOUN_TECH_NAMES_YAML)?;
        for expected in [
            "macOS",
            "NixOS",
            "GitHub",
            "OrbStack",
            "JavaScript",
            "TypeScript",
            "Node.js",
        ] {
            assert!(
                parsed.contains(expected),
                "missing expected entry {expected}"
            );
        }
        Ok(())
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

    #[test]
    fn lint_public_privacy_handles_boundaries_urls_custom_prefixes_and_dedup() {
        let cfg = PublicPrivacyConfig::default()
            .with_forbidden_home_prefixes(["/var/home/alice"])
            .with_private_repositories(["acme/acme-private-ops", "acme-private-ops"]);

        let raw = "\
Check file:///Users/alice/code and HOME=/home/bob
PATH=/usr/bin:/var/home/alice/bin and see /Users/alice.
Link https://github.com/acme/acme-private-ops/pull/3 and ACME-PRIVATE-OPS
Ignore https://example.com/home/bob and /users/octocat and /Users/$USER
";
        assert_eq!(
            lint_public_privacy(raw, &cfg),
            vec![
                CommitViolation::PublicPrivacyLeak {
                    kind: PrivacyLeakKind::LocalHomePath,
                    matched: "/Users/alice".to_owned(),
                    line: 1,
                },
                CommitViolation::PublicPrivacyLeak {
                    kind: PrivacyLeakKind::LocalHomePath,
                    matched: "/home/bob".to_owned(),
                    line: 1,
                },
                CommitViolation::PublicPrivacyLeak {
                    kind: PrivacyLeakKind::LocalHomePath,
                    matched: "/var/home/alice".to_owned(),
                    line: 2,
                },
                CommitViolation::PublicPrivacyLeak {
                    kind: PrivacyLeakKind::LocalHomePath,
                    matched: "/Users/alice".to_owned(),
                    line: 2,
                },
                CommitViolation::PublicPrivacyLeak {
                    kind: PrivacyLeakKind::PrivateRepository,
                    matched: "acme/acme-private-ops".to_owned(),
                    line: 3,
                },
                CommitViolation::PublicPrivacyLeak {
                    kind: PrivacyLeakKind::PrivateRepository,
                    matched: "acme-private-ops".to_owned(),
                    line: 3,
                },
            ]
        );

        let relaxed_home = PublicPrivacyConfig::default()
            .with_check_home_paths(false)
            .with_private_repositories(["acme-private-ops"]);
        assert_eq!(
            lint_public_privacy("Use /Users/alice/code cleanly", &relaxed_home),
            Vec::new()
        );
    }

    #[test]
    fn lint_public_privacy_handles_utf8_boundaries_sentence_periods_and_lowercase_windows() {
        let cfg = PublicPrivacyConfig::default()
            .with_forbidden_home_prefixes(["/var/home/alice"])
            .with_private_repositories(["acme-private-ops"]);

        let raw = "\
Note—/Users/alice/repo and “acme-private-ops” alongside caféacme-private-ops.
Check /var/home/alice. Ignore /var/home/alice.smith/code.
Windows c:\\users\\alice\\work and d:/USERS/bob/repo with 路径/home/bob.
";
        assert_eq!(
            lint_public_privacy(raw, &cfg),
            vec![
                CommitViolation::PublicPrivacyLeak {
                    kind: PrivacyLeakKind::LocalHomePath,
                    matched: "/Users/alice".to_owned(),
                    line: 1,
                },
                CommitViolation::PublicPrivacyLeak {
                    kind: PrivacyLeakKind::PrivateRepository,
                    matched: "acme-private-ops".to_owned(),
                    line: 1,
                },
                CommitViolation::PublicPrivacyLeak {
                    kind: PrivacyLeakKind::LocalHomePath,
                    matched: "/var/home/alice".to_owned(),
                    line: 2,
                },
                CommitViolation::PublicPrivacyLeak {
                    kind: PrivacyLeakKind::LocalHomePath,
                    matched: "c:\\users\\alice".to_owned(),
                    line: 3,
                },
                CommitViolation::PublicPrivacyLeak {
                    kind: PrivacyLeakKind::LocalHomePath,
                    matched: "d:/USERS/bob".to_owned(),
                    line: 3,
                },
                CommitViolation::PublicPrivacyLeak {
                    kind: PrivacyLeakKind::LocalHomePath,
                    matched: "/home/bob".to_owned(),
                    line: 3,
                },
            ]
        );
    }
}
