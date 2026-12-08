//! Pure `pr-body` footer marker generation, parsing, and edit-status detection.

use sha2::{Digest, Sha256};

const MARKER_PREFIX: &str = "[//]: # (pr-body: generated from ";
const MARKER_MID: &str = "; digest ";
const MARKER_SUFFIX: &str = ")";

/// Parsed footer marker extracted from a live pull request body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMarker {
    /// Text above the marker line, with trailing whitespace trimmed.
    pub above: String,
    /// Commit SHA recorded when the body was generated.
    pub head_sha: String,
    /// Hex-encoded SHA-256 digest of `above` at generation time.
    pub digest: String,
    /// Trimmed non-empty attribution text below the marker line, if any.
    pub attribution: Option<String>,
}

/// Whether a live pull request body has been modified since generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditStatus {
    /// Body is empty or whitespace-only.
    Empty,
    /// Body carries a marker whose digest matches the text above it.
    Untouched,
    /// Body carries a marker whose digest no longer matches the text above it.
    Edited,
    /// Body has no `pr-body` marker.
    Unmarked,
}

/// Computes the lowercase hex SHA-256 digest of `text`.
#[must_use]
pub fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Formats the invisible Markdown link-reference marker line.
#[must_use]
pub fn format_marker(head_sha: &str, digest: &str) -> String {
    format!("{MARKER_PREFIX}{head_sha}{MARKER_MID}{digest}{MARKER_SUFFIX}")
}

/// Assembles the full pull request body from `above`, `head_sha`, and an
/// optional attribution line.
#[must_use]
pub fn assemble(above: &str, head_sha: &str, attribution: Option<&str>) -> String {
    let trimmed_above = above.trim_end();
    let marker = format_marker(head_sha, &sha256_hex(trimmed_above));
    let footer_block = match attribution.map(str::trim).filter(|line| !line.is_empty()) {
        Some(line) => format!("{marker}\n{line}"),
        None => marker,
    };

    if trimmed_above.is_empty() {
        footer_block
    } else {
        format!("{trimmed_above}\n\n{footer_block}")
    }
}

/// Extracts the last valid `pr-body` marker line from `body`, if present.
#[must_use]
pub fn parse(body: &str) -> Option<ParsedMarker> {
    let normalized = body.replace("\r\n", "\n");
    let (_, last_found) =
        normalized
            .split_inclusive('\n')
            .fold((0usize, None), |(offset, found), raw_line| {
                let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
                let end = offset + raw_line.len();
                let next_found = parse_marker_line(line)
                    .map(|(head_sha, digest)| (offset, end, head_sha, digest))
                    .or(found);
                (end, next_found)
            });

    last_found.map(|(start, end, head_sha, digest)| {
        let attribution = normalized[end..].trim().to_owned();
        ParsedMarker {
            above: normalized[..start].trim_end().to_owned(),
            head_sha,
            digest,
            attribution: (!attribution.is_empty()).then_some(attribution),
        }
    })
}

/// Classifies a live pull request body according to its `pr-body` marker.
#[must_use]
pub fn edit_status(body: &str) -> EditStatus {
    if body.trim().is_empty() {
        return EditStatus::Empty;
    }

    match parse(body) {
        Some(parsed) if sha256_hex(&parsed.above) == parsed.digest => EditStatus::Untouched,
        Some(_) => EditStatus::Edited,
        None => EditStatus::Unmarked,
    }
}

fn parse_marker_line(line: &str) -> Option<(String, String)> {
    let rest = line
        .strip_prefix(MARKER_PREFIX)?
        .strip_suffix(MARKER_SUFFIX)?;
    let (head_sha, digest) = rest.split_once(MARKER_MID)?;
    let valid_head = !head_sha.is_empty() && head_sha.bytes().all(is_lower_hex);
    let valid_digest = digest.len() == 64 && digest.bytes().all(is_lower_hex);
    (valid_head && valid_digest).then(|| (head_sha.to_owned(), digest.to_owned()))
}

fn is_lower_hex(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'f')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assembles_parses_and_detects_untouched_body() {
        let body = assemble(
            "Explain why this change exists.",
            "abcdef1234",
            Some("Assisted by antigravity:gemini-4-carbon"),
        );
        assert_eq!(edit_status(&body), EditStatus::Untouched);

        let parsed = parse(&body);
        assert!(parsed.is_some());
        if let Some(marker) = parsed {
            assert_eq!(marker.above, "Explain why this change exists.");
            assert_eq!(marker.head_sha, "abcdef1234");
            assert_eq!(marker.digest, sha256_hex("Explain why this change exists."));
            assert_eq!(
                marker.attribution.as_deref(),
                Some("Assisted by antigravity:gemini-4-carbon")
            );
        }

        let no_footer_body = assemble("Explain why this change exists.", "abcdef1234", None);
        assert_eq!(edit_status(&no_footer_body), EditStatus::Untouched);
        let parsed_no_footer = parse(&no_footer_body);
        assert!(parsed_no_footer.is_some());
        if let Some(marker) = parsed_no_footer {
            assert_eq!(marker.attribution, None);
        }
    }

    #[test]
    fn detects_hand_edited_and_unmarked_bodies() {
        let generated = assemble(
            "Original rationale.",
            "abcdef1234",
            Some("Assisted by antigravity:gemini-4-carbon"),
        );
        let edited = generated.replace("Original", "Hand-edited");
        assert_eq!(edit_status(&edited), EditStatus::Edited);
        assert_eq!(
            edit_status("Plain hand-written body."),
            EditStatus::Unmarked
        );
        assert_eq!(edit_status("   \n\t "), EditStatus::Empty);
    }
}
