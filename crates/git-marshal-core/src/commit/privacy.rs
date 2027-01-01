//! Pure, caller-parameterized public-repository privacy leak detection for
//! local home-directory paths and private repository references.

use std::cmp::Reverse;
use std::collections::BTreeSet;

use super::policy::CommitViolation;

/// Non-personal or generic documentation usernames exempted from local
/// home-directory path detection by default (matched ASCII case-insensitively).
pub const DEFAULT_ALLOWED_HOME_NAMES: &[&str] =
    &["Shared", "example", "linuxbrew", "user", "username"];

const UNIX_HOME_PREFIXES: &[&str] = &["/Users/", "/home/"];
const WINDOWS_HOME_MARKERS_LOWER: &[&str] = &[":\\users\\", ":/users/"];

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

#[cfg(test)]
mod tests {
    use super::*;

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
