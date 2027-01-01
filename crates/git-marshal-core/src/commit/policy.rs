//! Commit-message lint policies, severity levels, violation diagnostics, and
//! the embedded proper-noun technology dictionary.

use std::collections::BTreeSet;

use super::privacy::{PrivacyLeakKind, PublicPrivacyConfig};

/// Embedded shipped YAML dictionary of standard proper-noun technology names
/// exempted from the bare-code-token commit-message heuristic.
pub const PROPER_NOUN_TECH_NAMES_YAML: &str = include_str!("../proper-noun-tech-names.yaml");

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

/// Enforcement level for a [`CommitViolation`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ViolationSeverity {
    /// Rejects the commit or range (non-zero exit).
    Block,
    /// Emits a style reminder without blocking unless strict mode is enabled.
    Remind,
}

/// Policy enforced by [`super::lint_commit_message`].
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
