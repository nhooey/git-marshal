//! Pure AI attribution parsing, model capability ranking, transcript extraction,
//! commit-message trailer merging, and pull request footer formatting.

use std::collections::BTreeMap;
use std::fmt;

use crate::commit::{ParsedCommit, Trailer, parse_trailer_line};

/// Canonical git trailer key for AI assistance attribution.
pub const ASSISTED_BY_KEY: &str = "Assisted-by";

const SCISSORS_PREFIX: &str = "# ------------------------ >8 ------------------------";

/// A single `<harness>:<model>` attribution entry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Attribution {
    /// Normalized lowercase harness identifier (e.g. `antigravity`, `claude-code`, `codex`).
    pub harness: String,
    /// Full versioned model identifier preserved verbatim (e.g. `gemini-4-carbon`, `claude-opus-4-6`).
    pub model: String,
}

impl Attribution {
    /// Constructs a validated [`Attribution`], normalizing `harness` to
    /// lowercase and preserving `model` verbatim after trimming.
    #[must_use]
    pub fn new(harness: &str, model: &str) -> Option<Self> {
        let normalized_harness = harness.trim().to_ascii_lowercase();
        let trimmed_model = model.trim();
        if normalized_harness.is_empty() || trimmed_model.is_empty() {
            return None;
        }
        Some(Self {
            harness: normalized_harness,
            model: trimmed_model.to_owned(),
        })
    }

    /// Parses an `Assisted-by:` trailer value of the form `<harness>:<model>`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let (harness, model) = raw.trim().split_once(':')?;
        Self::new(harness, model)
    }

    /// Formats this entry as `<harness>:<model>`.
    #[must_use]
    pub fn format_pair(&self) -> String {
        format!("{}:{}", self.harness, self.model)
    }

    /// Formats this entry as a git trailer line (`Assisted-by: <harness>:<model>`).
    #[must_use]
    pub fn format_trailer(&self) -> String {
        format!("{ASSISTED_BY_KEY}: {}:{}", self.harness, self.model)
    }
}

impl fmt::Display for Attribution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.harness, self.model)
    }
}

/// Comparable rank for a model identifier: capability tier first, then numeric
/// version tuple.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ModelRank {
    pub tier: u8,
    pub version: Vec<u32>,
}

/// Computes the capability tier and parsed numeric version tuple for `model`.
///
/// Higher capability tiers always outrank lower tiers, and within the same tier
/// a newer version tuple outranks an older one. Unknown models receive tier `0`
/// with their parsed numeric version tuple and are never dropped.
#[must_use]
pub fn model_rank(model: &str) -> ModelRank {
    let lower = model.trim().to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();

    let tier = classify_model_tier(&tokens);
    let version = extract_version_tuple(&lower);

    ModelRank { tier, version }
}

struct FamilyTiers {
    markers: &'static [&'static str],
    prefixes: &'static [&'static str],
    /// Ordered by precedence so more-specific markers (e.g. `"lite"` in
    /// `flash-lite`) match before broader ones (e.g. `"flash"`).
    tiers: &'static [(&'static str, u8)],
    default_tier: u8,
}

const MODEL_FAMILIES: &[FamilyTiers] = &[
    FamilyTiers {
        markers: &["gemini", "carbon", "ultra", "neon", "hydrogen", "flash"],
        prefixes: &[],
        tiers: &[
            ("carbon", 30),
            ("ultra", 30),
            ("lite", 5),
            ("pro", 20),
            ("neon", 20),
            ("flash", 10),
            ("hydrogen", 10),
        ],
        default_tier: 0,
    },
    FamilyTiers {
        markers: &["claude", "opus", "sonnet", "haiku"],
        prefixes: &[],
        tiers: &[("opus", 30), ("sonnet", 20), ("haiku", 10)],
        default_tier: 0,
    },
    FamilyTiers {
        markers: &["gpt", "codex", "o1", "o3", "o4"],
        prefixes: &["gpt", "o1", "o3", "o4"],
        tiers: &[("mini", 10), ("nano", 10), ("pro", 30)],
        default_tier: 20,
    },
];

fn classify_model_tier(tokens: &[&str]) -> u8 {
    let matches_family = |family: &FamilyTiers| {
        family.markers.iter().any(|marker| tokens.contains(marker))
            || family
                .prefixes
                .iter()
                .any(|prefix| tokens.iter().any(|token| token.starts_with(prefix)))
    };

    MODEL_FAMILIES
        .iter()
        .find(|family| matches_family(family))
        .map_or(0, |family| {
            family
                .tiers
                .iter()
                .find_map(|(marker, tier)| tokens.contains(marker).then_some(*tier))
                .unwrap_or(family.default_tier)
        })
}

fn extract_version_tuple(lower: &str) -> Vec<u32> {
    lower
        .split(|ch: char| !ch.is_ascii_digit())
        .filter(|segment| !segment.is_empty())
        .filter_map(|segment| segment.parse::<u32>().ok())
        .collect()
}

/// Deduplicates `items` and selects the single highest-ranked model per
/// harness, ordered deterministically by harness name.
#[must_use]
pub fn select_highest(items: &[Attribution]) -> Vec<Attribution> {
    let mut by_harness: BTreeMap<String, Attribution> = BTreeMap::new();

    for item in items {
        let Some(normalized) = Attribution::new(&item.harness, &item.model) else {
            continue;
        };
        let key = normalized.harness.clone();
        match by_harness.get(&key) {
            Some(existing) => {
                let candidate_key = (model_rank(&normalized.model), normalized.model.as_str());
                let existing_key = (model_rank(&existing.model), existing.model.as_str());
                if candidate_key > existing_key {
                    by_harness.insert(key, normalized);
                }
            }
            None => {
                by_harness.insert(key, normalized);
            }
        }
    }

    by_harness.into_values().collect()
}

/// Extracts non-empty `"model"` strings from an Antigravity transcript JSONL
/// payload, ignoring malformed or truncated lines.
#[must_use]
pub fn extract_antigravity_models(jsonl: &str) -> Vec<String> {
    jsonl
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|value| {
            value
                .get("model")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|model| !model.is_empty())
                .map(str::to_owned)
        })
        .collect()
}

/// Extracts non-empty model strings from a Claude Code session JSONL payload
/// (checking `"message.model"` then top-level `"model"`), ignoring malformed
/// lines and `<synthetic>` placeholders.
#[must_use]
pub fn extract_claude_code_models(jsonl: &str) -> Vec<String> {
    jsonl
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|value| {
            let nested = value
                .get("message")
                .and_then(|msg| msg.get("model"))
                .and_then(serde_json::Value::as_str);
            let top = value.get("model").and_then(serde_json::Value::as_str);
            nested
                .or(top)
                .map(str::trim)
                .filter(|model| !model.is_empty() && *model != "<synthetic>")
                .map(str::to_owned)
        })
        .collect()
}

/// Extracts all `Assisted-by:` entries from `trailers` and reduces them to the
/// highest-ranked model per harness.
#[must_use]
pub fn extract_from_trailers(trailers: &[Trailer]) -> Vec<Attribution> {
    let parsed: Vec<Attribution> = trailers
        .iter()
        .filter(|trailer| trailer.key.eq_ignore_ascii_case(ASSISTED_BY_KEY))
        .filter_map(|trailer| Attribution::parse(&trailer.value))
        .collect();
    select_highest(&parsed)
}

/// Extracts all `Assisted-by:` entries across `commits` and reduces them to the
/// highest-ranked model per harness.
#[must_use]
pub fn extract_from_commits(commits: &[ParsedCommit]) -> Vec<Attribution> {
    let all_trailers: Vec<Trailer> = commits
        .iter()
        .flat_map(|commit| commit.trailers.iter().cloned())
        .collect();
    extract_from_trailers(&all_trailers)
}

/// Formats the pull request attribution footer line from `attributions`.
///
/// Returns `None` when `attributions` is empty so no attribution line is
/// emitted.
#[must_use]
pub fn format_pr_footer(attributions: &[Attribution]) -> Option<String> {
    let highest = select_highest(attributions);
    if highest.is_empty() {
        return None;
    }
    let pairs: Vec<String> = highest.iter().map(Attribution::format_pair).collect();
    Some(format!("Assisted by {}", pairs.join(", ")))
}

/// Merges `detected` attributions into `message`, preserving trailing `#`
/// comments (and any git scissors diff), preserving other trailers, and never
/// downgrading an existing higher-tier `Assisted-by:` trailer for the same
/// harness.
///
/// Returns `message` unchanged when `detected` is empty or when the message has
/// no non-comment content.
#[must_use]
pub fn apply_to_commit_message(message: &str, detected: &[Attribution]) -> String {
    let normalized_detected = select_highest(detected);
    if normalized_detected.is_empty() {
        return message.to_owned();
    }

    let normalized = message.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    let (active_lines, comment_lines) = split_trailing_comments(&lines);
    let active_trimmed = trim_trailing_blank_lines(active_lines);

    if active_trimmed.is_empty() {
        return message.to_owned();
    }

    let (body_lines, existing_trailers) = split_active_trailers(active_trimmed);
    let body_trimmed = trim_trailing_blank_lines(body_lines);

    let mut other_trailers: Vec<String> = Vec::new();
    let mut existing_attributions: Vec<Attribution> = Vec::new();

    for trailer in existing_trailers {
        if trailer.key.eq_ignore_ascii_case(ASSISTED_BY_KEY) {
            if let Some(parsed) = Attribution::parse(&trailer.value) {
                existing_attributions.push(parsed);
            }
        } else {
            other_trailers.push(format!("{}: {}", trailer.key, trailer.value));
        }
    }

    let merged: Vec<Attribution> = existing_attributions
        .into_iter()
        .chain(normalized_detected)
        .collect();
    let final_attributions = select_highest(&merged);

    let mut trailer_lines = other_trailers;
    trailer_lines.extend(final_attributions.iter().map(Attribution::format_trailer));

    let mut output_sections: Vec<String> = Vec::new();
    if !body_trimmed.is_empty() {
        output_sections.push(body_trimmed.join("\n"));
    }
    if !trailer_lines.is_empty() {
        output_sections.push(trailer_lines.join("\n"));
    }
    if !comment_lines.is_empty() {
        output_sections.push(comment_lines.join("\n"));
    }

    let mut result = output_sections.join("\n\n");
    result.push('\n');
    result
}

fn split_trailing_comments<'a>(lines: &'a [&'a str]) -> (&'a [&'a str], &'a [&'a str]) {
    let scissors_idx = lines
        .iter()
        .position(|line| line.starts_with(SCISSORS_PREFIX));

    let scan_end = scissors_idx.unwrap_or(lines.len());
    let mut comment_start = scan_end;
    let mut idx = scan_end;

    while idx > 0 {
        let prev = lines[idx - 1];
        if prev.starts_with('#') {
            comment_start = idx - 1;
            idx -= 1;
        } else if prev.trim().is_empty() {
            idx -= 1;
        } else {
            break;
        }
    }

    (&lines[..comment_start], &lines[comment_start..])
}

fn split_active_trailers<'a>(lines: &'a [&'a str]) -> (&'a [&'a str], Vec<Trailer>) {
    if lines.len() < 2 {
        return (lines, Vec::new());
    }

    let last_para_start = lines
        .iter()
        .rposition(|line| line.trim().is_empty())
        .map_or(0, |idx| idx + 1);

    // Never treat the subject line itself as a trailer block.
    if last_para_start == 0 {
        return (lines, Vec::new());
    }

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

fn trim_trailing_blank_lines<'a>(lines: &'a [&'a str]) -> &'a [&'a str] {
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
    fn ranks_gemini_claude_openai_and_unknown_models() {
        assert!(model_rank("gemini-4-carbon") > model_rank("gemini-4-neon-medium"));
        assert!(model_rank("gemini-4-neon-medium") > model_rank("gemini-4-hydrogen"));
        assert!(model_rank("gemini-4-hydrogen") > model_rank("gemini-2.5-flash-lite"));
        assert!(model_rank("gemini-4.5-pro") > model_rank("gemini-4-pro"));
        assert!(model_rank("gemini-4-pro") > model_rank("gemini-2.5-pro"));

        assert!(model_rank("claude-opus-4-6") > model_rank("claude-opus-4-5"));
        assert!(model_rank("claude-opus-4-5") > model_rank("claude-sonnet-4-6"));
        assert!(model_rank("claude-sonnet-4-6") > model_rank("claude-haiku-4-5"));

        assert!(model_rank("gpt-5-pro") > model_rank("gpt-5.2-codex"));
        assert!(model_rank("gpt-5.2-codex") > model_rank("gpt-5-mini"));
        assert!(model_rank("o3-pro") > model_rank("o3"));
        assert!(model_rank("o3") > model_rank("o3-mini"));

        assert!(model_rank("custom-model-2.10") > model_rank("custom-model-2.9"));
        assert_eq!(model_rank("custom-model-2.10").tier, 0);
    }

    #[test]
    fn selects_highest_per_harness_and_preserves_version_verbatim() {
        let items = vec![
            Attribution {
                harness: "Antigravity".to_owned(),
                model: "gemini-4-hydrogen".to_owned(),
            },
            Attribution {
                harness: "antigravity".to_owned(),
                model: "gemini-4-carbon".to_owned(),
            },
            Attribution {
                harness: "antigravity".to_owned(),
                model: "gemini-4-neon-medium".to_owned(),
            },
            Attribution {
                harness: "claude-code".to_owned(),
                model: "claude-sonnet-4-6".to_owned(),
            },
            Attribution {
                harness: "claude-code".to_owned(),
                model: "claude-opus-4-6".to_owned(),
            },
        ];

        assert_eq!(
            select_highest(&items),
            vec![
                Attribution {
                    harness: "antigravity".to_owned(),
                    model: "gemini-4-carbon".to_owned(),
                },
                Attribution {
                    harness: "claude-code".to_owned(),
                    model: "claude-opus-4-6".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn formats_pr_footer_for_empty_single_and_multi_harness() {
        assert_eq!(format_pr_footer(&[]), None);

        let single = vec![Attribution {
            harness: "antigravity".to_owned(),
            model: "gemini-4-carbon".to_owned(),
        }];
        assert_eq!(
            format_pr_footer(&single).as_deref(),
            Some("Assisted by antigravity:gemini-4-carbon")
        );

        let multi = vec![
            Attribution {
                harness: "claude-code".to_owned(),
                model: "claude-opus-4-6".to_owned(),
            },
            Attribution {
                harness: "antigravity".to_owned(),
                model: "gemini-4-carbon".to_owned(),
            },
        ];
        assert_eq!(
            format_pr_footer(&multi).as_deref(),
            Some("Assisted by antigravity:gemini-4-carbon, claude-code:claude-opus-4-6")
        );
    }

    #[test]
    fn extracts_antigravity_and_claude_code_models_from_jsonl() {
        let ag_jsonl = "\
{\"event\":\"turn\",\"model\":\"gemini-4-hydrogen\"}
not valid json
{\"event\":\"turn\",\"model\":\"\"}
{\"event\":\"turn\",\"model\":\"gemini-4-carbon\"}
{\"truncated\":
";
        assert_eq!(
            extract_antigravity_models(ag_jsonl),
            vec!["gemini-4-hydrogen".to_owned(), "gemini-4-carbon".to_owned()]
        );

        let cc_jsonl = "\
{\"message\":{\"model\":\"<synthetic>\"}}
{\"message\":{\"model\":\"claude-sonnet-4-6\"}}
corrupt line
{\"model\":\"claude-opus-4-6\"}
{\"message\":{\"model\":\"   \"}}
";
        assert_eq!(
            extract_claude_code_models(cc_jsonl),
            vec!["claude-sonnet-4-6".to_owned(), "claude-opus-4-6".to_owned()]
        );
    }

    #[test]
    fn merges_attribution_into_commit_messages_without_downgrading_or_losing_comments() {
        let carbon = vec![Attribution {
            harness: "antigravity".to_owned(),
            model: "gemini-4-carbon".to_owned(),
        }];
        let neon = vec![Attribution {
            harness: "antigravity".to_owned(),
            model: "gemini-4-neon-medium".to_owned(),
        }];

        // 1. No existing trailer.
        let plain = "Add feature\n\nExplain why.\n";
        assert_eq!(
            apply_to_commit_message(plain, &carbon),
            "Add feature\n\nExplain why.\n\nAssisted-by: antigravity:gemini-4-carbon\n"
        );

        // 2. Existing lower-tier trailer upgraded, other trailers preserved.
        let lower = "\
Add feature

Explain why.

Signed-off-by: Alice <alice@example.com>
Assisted-by: antigravity:gemini-4-hydrogen
";
        assert_eq!(
            apply_to_commit_message(lower, &carbon),
            "\
Add feature

Explain why.

Signed-off-by: Alice <alice@example.com>
Assisted-by: antigravity:gemini-4-carbon
"
        );

        // 3. Existing higher-tier trailer preserved on amend from lower-tier session.
        let higher = "\
Add feature

Explain why.

Assisted-by: antigravity:gemini-4-carbon
";
        assert_eq!(apply_to_commit_message(higher, &neon), higher);

        // 4. Trailing `#` comments preserved.
        let with_comments = "\
Add feature

Explain why.

# Please enter the commit message for your changes.
# On branch feature
";
        assert_eq!(
            apply_to_commit_message(with_comments, &carbon),
            "\
Add feature

Explain why.

Assisted-by: antigravity:gemini-4-carbon

# Please enter the commit message for your changes.
# On branch feature
"
        );

        // 5. Empty detected list leaves message untouched.
        assert_eq!(apply_to_commit_message(plain, &[]), plain);
    }
}
