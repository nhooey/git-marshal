//! Pure branch-name hygiene validator.

const GENERIC_COUNTER_BASES: &[&str] = &["tmp", "wip", "test", "try", "new", "draft", "temp"];

/// A single branch-name hygiene issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchNameIssue {
    /// Branch starts with a `YYYY-MM` or `YYYYMM` date prefix.
    LeadingDate,
    /// Branch is a bare ticket ID (`[A-Z]+-\d+`).
    BareTicket,
    /// Branch ends with a counter (`-N` or `N`) after a generic word or an
    /// existing branch name.
    TrailingCounter { base: String },
    /// Branch contains underscores or `camelCase`/uppercase characters.
    UnderscoreOrCamelCase,
    /// Branch has fewer than two descriptive words.
    TooFewWords { words: usize },
}

/// Validates `name` against the `git-hygiene-and-workflows` branch-naming rules
/// without regular expressions.
#[must_use]
pub fn validate_branch_name(name: &str, existing: &[String]) -> Vec<BranchNameIssue> {
    let trimmed = name.trim();
    if trimmed.is_empty() || matches!(trimmed, "main" | "master" | "HEAD" | "-") {
        return Vec::new();
    }

    let leaf = trimmed.rsplit('/').next().unwrap_or(trimmed);
    let mut issues = Vec::new();

    if has_leading_date(trimmed) || has_leading_date(leaf) {
        issues.push(BranchNameIssue::LeadingDate);
    }

    let bare_ticket = is_bare_ticket(trimmed) || is_bare_ticket(leaf);
    if bare_ticket {
        issues.push(BranchNameIssue::BareTicket);
    }

    if let Some(base) = trailing_counter_base(trimmed, existing) {
        issues.push(BranchNameIssue::TrailingCounter { base });
    }

    if trimmed.contains('_') || (!bare_ticket && trimmed.chars().any(|ch| ch.is_ascii_uppercase()))
    {
        issues.push(BranchNameIssue::UnderscoreOrCamelCase);
    }

    let word_count = trimmed
        .split(['-', '/'])
        .filter(|part| !part.is_empty())
        .count();
    if word_count < 2 {
        issues.push(BranchNameIssue::TooFewWords { words: word_count });
    }

    issues
}

/// Formats branch-name hygiene issues into a concise reminder message.
#[must_use]
pub fn format_branch_name_reminder(name: &str, issues: &[BranchNameIssue]) -> String {
    let reasons: Vec<String> = issues
        .iter()
        .map(|issue| match issue {
            BranchNameIssue::LeadingDate => "starts with a date prefix".to_owned(),
            BranchNameIssue::BareTicket => "is a bare ticket identifier".to_owned(),
            BranchNameIssue::TrailingCounter { base } => {
                format!("ends with a counter suffix after `{base}`")
            }
            BranchNameIssue::UnderscoreOrCamelCase => {
                "uses underscores or uppercase/camelCase characters".to_owned()
            }
            BranchNameIssue::TooFewWords { words } => {
                format!("has fewer than 2 words ({words})")
            }
        })
        .collect();

    format!(
        "Branch-name guard (`git-hygiene-and-workflows`): branch `{name}` {}; \
         use a descriptive, lowercase, dash-separated name (3-6 words, no leading dates, \
         bare tickets, underscores, camelCase, or counter suffixes).",
        reasons.join(", ")
    )
}

fn has_leading_date(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    if bytes.len() < 6 {
        return false;
    }
    let first_four_digits = bytes[..4].iter().all(u8::is_ascii_digit);
    if !first_four_digits {
        return false;
    }
    if bytes[4] == b'-' {
        bytes.len() >= 7 && bytes[5].is_ascii_digit() && bytes[6].is_ascii_digit()
    } else {
        bytes[4].is_ascii_digit() && bytes[5].is_ascii_digit()
    }
}

fn is_bare_ticket(segment: &str) -> bool {
    let Some((prefix, digits)) = segment.split_once('-') else {
        return false;
    };
    !prefix.is_empty()
        && prefix.bytes().all(|b| b.is_ascii_uppercase())
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
}

fn trailing_counter_base(name: &str, existing: &[String]) -> Option<String> {
    let digit_count = name.bytes().rev().take_while(u8::is_ascii_digit).count();
    if digit_count == 0 || digit_count == name.len() {
        return None;
    }

    let raw_stem = &name[..name.len() - digit_count];
    let stem = raw_stem.strip_suffix('-').unwrap_or(raw_stem);
    if stem.is_empty() {
        return None;
    }

    let stem_lower = stem.to_ascii_lowercase();
    let leaf_lower = stem_lower.rsplit('/').next().unwrap_or(&stem_lower);
    if GENERIC_COUNTER_BASES.contains(&leaf_lower)
        || existing.iter().any(|candidate| candidate == stem)
    {
        return Some(stem.to_owned());
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_clean_descriptive_dash_separated_names() {
        let existing = vec!["add-commit-linter".to_owned()];
        assert_eq!(
            validate_branch_name("push-mode-and-branch-guard", &existing),
            Vec::new()
        );
        assert_eq!(
            validate_branch_name("fix-auth-token-refresh", &existing),
            Vec::new()
        );
        assert_eq!(validate_branch_name("master", &existing), Vec::new());
        assert_eq!(validate_branch_name("main", &existing), Vec::new());
    }

    #[test]
    fn flags_dates_bare_tickets_counters_casing_and_short_names() {
        let existing = vec!["fix-auth".to_owned()];
        assert!(
            validate_branch_name("2026-12-fix-auth", &existing)
                .contains(&BranchNameIssue::LeadingDate)
        );
        assert!(
            validate_branch_name("202612-fix-auth", &existing)
                .contains(&BranchNameIssue::LeadingDate)
        );
        assert!(validate_branch_name("JIRA-123", &existing).contains(&BranchNameIssue::BareTicket));
        assert!(validate_branch_name("wip-2", &existing).contains(
            &BranchNameIssue::TrailingCounter {
                base: "wip".to_owned()
            }
        ));
        assert!(validate_branch_name("tmp1", &existing).contains(
            &BranchNameIssue::TrailingCounter {
                base: "tmp".to_owned()
            }
        ));
        assert!(validate_branch_name("fix-auth-2", &existing).contains(
            &BranchNameIssue::TrailingCounter {
                base: "fix-auth".to_owned()
            }
        ));
        assert!(
            validate_branch_name("fix_auth_bug", &existing)
                .contains(&BranchNameIssue::UnderscoreOrCamelCase)
        );
        assert!(
            validate_branch_name("fixAuthBug", &existing)
                .contains(&BranchNameIssue::UnderscoreOrCamelCase)
        );
        assert!(
            validate_branch_name("refactor", &existing)
                .contains(&BranchNameIssue::TooFewWords { words: 1 })
        );
    }
}
