//! Pure AI attribution parsing, model capability ranking, transcript extraction,
//! commit-message trailer merging, and pull request footer formatting.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::Deserialize;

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
    /// lowercase (collapsing `agent-harness-specs`'s `antigravity-cli` ID to
    /// `antigravity`) and preserving `model` verbatim after trimming.
    #[must_use]
    pub fn new(harness: &str, model: &str) -> Option<Self> {
        let lower_harness = harness.trim().to_ascii_lowercase();
        let normalized_harness = match lower_harness.as_str() {
            "antigravity-cli" => "antigravity".to_owned(),
            _ => lower_harness,
        };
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
    FamilyTiers {
        markers: &["grok"],
        prefixes: &["grok"],
        tiers: &[("heavy", 30), ("mini", 10), ("fast", 10)],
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

/// Normalizes and deduplicates `items`, preserving first-seen order without
/// collapsing multiple models for the same harness.
#[must_use]
pub fn dedup_preserving_order(items: &[Attribution]) -> Vec<Attribution> {
    items
        .iter()
        .filter_map(|item| Attribution::new(&item.harness, &item.model))
        .scan(BTreeSet::new(), |seen, item| {
            Some(seen.insert(item.clone()).then_some(item))
        })
        .flatten()
        .collect()
}

/// Returns `true` when `session_id` is safe to embed as a single filename stem
/// (non-empty and containing no `/`, `\`, or `..`).
#[must_use]
pub fn is_valid_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && !session_id.contains('/')
        && !session_id.contains('\\')
        && !session_id.contains("..")
}

#[derive(Debug, Deserialize)]
struct ModelCountFile {
    #[serde(default)]
    harness: Option<String>,
    #[serde(default)]
    models: BTreeMap<String, u64>,
}

/// Parses a per-session model output-token count JSON payload and returns
/// contributing [`Attribution`] entries ordered by descending `output_tokens`,
/// breaking ties alphabetically by model ID.
///
/// Entries with `0` tokens, empty model names, or `"<synthetic>"` are ignored.
/// Missing or empty `harness` defaults to `"claude-code"`.
/// Returns an empty vector when `json` is malformed or contains no positive
/// model counts.
#[must_use]
pub fn parse_model_counts_json(json: &str) -> Vec<Attribution> {
    let Ok(parsed) = serde_json::from_str::<ModelCountFile>(json) else {
        return Vec::new();
    };

    let harness = parsed
        .harness
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("claude-code");

    let aggregated: BTreeMap<String, u64> = parsed
        .models
        .into_iter()
        .filter_map(|(raw_model, tokens)| {
            let model = raw_model.trim();
            if tokens == 0 || model.is_empty() || model == "<synthetic>" {
                return None;
            }
            Some((model.to_owned(), tokens))
        })
        .fold(BTreeMap::new(), |mut acc, (model, tokens)| {
            let entry = acc.entry(model).or_insert(0);
            *entry = entry.saturating_add(tokens);
            acc
        });

    let mut ranked: Vec<(String, u64)> = aggregated.into_iter().collect();
    ranked.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));

    ranked
        .into_iter()
        .filter_map(|(model, _)| Attribution::new(harness, &model))
        .collect()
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

/// Extracts all `Assisted-by:` entries from `trailers` in first-seen order
/// (deduplicated), preserving multiple models per harness.
#[must_use]
pub fn extract_from_trailers(trailers: &[Trailer]) -> Vec<Attribution> {
    let parsed: Vec<Attribution> = trailers
        .iter()
        .filter(|trailer| trailer.key.eq_ignore_ascii_case(ASSISTED_BY_KEY))
        .filter_map(|trailer| Attribution::parse(&trailer.value))
        .collect();
    dedup_preserving_order(&parsed)
}

/// Extracts all `Assisted-by:` entries across `commits` in first-seen order
/// (deduplicated), preserving multiple models per harness.
#[must_use]
pub fn extract_from_commits(commits: &[ParsedCommit]) -> Vec<Attribution> {
    let all_trailers: Vec<Trailer> = commits
        .iter()
        .flat_map(|commit| commit.trailers.iter().cloned())
        .collect();
    extract_from_trailers(&all_trailers)
}

/// Formats the pull request attribution footer line from `attributions`,
/// preserving their deduplicated input order.
///
/// Returns `None` when `attributions` is empty so no attribution line is
/// emitted.
#[must_use]
pub fn format_pr_footer(attributions: &[Attribution]) -> Option<String> {
    let ordered = dedup_preserving_order(attributions);
    if ordered.is_empty() {
        return None;
    }
    let pairs: Vec<String> = ordered.iter().map(Attribution::format_pair).collect();
    Some(format!("Assisted by {}", pairs.join(", ")))
}

/// Merges `detected` attributions into `message`, preserving trailing `#`
/// comments (and any git scissors diff) and all non-`Assisted-by:` trailers.
///
/// Harnesses with multiple detected models replace any existing `Assisted-by:`
/// trailers for that harness in the given share order; harnesses with a single
/// detected model keep the highest-ranked existing or detected model.
///
/// Returns `message` unchanged when `detected` is empty or when the message has
/// no non-comment content.
#[must_use]
pub fn apply_to_commit_message(message: &str, detected: &[Attribution]) -> String {
    apply_to_commit_message_with_replace(message, detected, &BTreeSet::new())
}

/// Merges `detected` attributions into `message`, replacing existing
/// `Assisted-by:` trailers for every harness in `replace_harnesses` (as well as
/// any harness with multiple detected models) while preserving other harnesses,
/// non-`Assisted-by:` trailers, and trailing `#` comments.
///
/// Returns `message` unchanged when `detected` is empty or when the message has
/// no non-comment content.
#[must_use]
pub fn apply_to_commit_message_with_replace(
    message: &str,
    detected: &[Attribution],
    replace_harnesses: &BTreeSet<String>,
) -> String {
    let normalized_detected = dedup_preserving_order(detected);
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

    let (other_trailers, existing_attributions) = partition_existing_trailers(&existing_trailers);

    let detected_counts: BTreeMap<&str, usize> =
        normalized_detected
            .iter()
            .fold(BTreeMap::new(), |mut acc, attr| {
                *acc.entry(attr.harness.as_str()).or_insert(0) += 1;
                acc
            });

    let normalized_replace: BTreeSet<String> = replace_harnesses
        .iter()
        .map(|harness| harness.trim().to_ascii_lowercase())
        .filter(|harness| !harness.is_empty())
        .chain(
            detected_counts
                .iter()
                .filter(|(_, count)| **count > 1)
                .map(|(harness, _)| (*harness).to_owned()),
        )
        .collect();

    let detected_harnesses: BTreeSet<&str> = normalized_detected
        .iter()
        .map(|attr| attr.harness.as_str())
        .collect();

    let preserved_other_harnesses: Vec<Attribution> = dedup_preserving_order(
        &existing_attributions
            .iter()
            .filter(|attr| !detected_harnesses.contains(attr.harness.as_str()))
            .cloned()
            .collect::<Vec<_>>(),
    );

    let detected_harness_order: Vec<&str> = normalized_detected
        .iter()
        .map(|attr| attr.harness.as_str())
        .scan(BTreeSet::new(), |seen, harness| {
            Some(seen.insert(harness).then_some(harness))
        })
        .flatten()
        .collect();

    let resolved_active: Vec<Attribution> = detected_harness_order
        .into_iter()
        .flat_map(|harness| {
            let detected_for_harness: Vec<Attribution> = normalized_detected
                .iter()
                .filter(|attr| attr.harness == harness)
                .cloned()
                .collect();
            if normalized_replace.contains(harness) {
                detected_for_harness
            } else {
                let merged: Vec<Attribution> = existing_attributions
                    .iter()
                    .filter(|attr| attr.harness == harness)
                    .cloned()
                    .chain(detected_for_harness)
                    .collect();
                select_highest(&merged)
            }
        })
        .collect();

    let final_attributions: Vec<Attribution> = preserved_other_harnesses
        .into_iter()
        .chain(resolved_active)
        .collect();

    let trailer_lines: Vec<String> = other_trailers
        .into_iter()
        .chain(final_attributions.iter().map(Attribution::format_trailer))
        .collect();

    let output_sections: Vec<String> = [
        (!body_trimmed.is_empty()).then(|| body_trimmed.join("\n")),
        (!trailer_lines.is_empty()).then(|| trailer_lines.join("\n")),
        (!comment_lines.is_empty()).then(|| comment_lines.join("\n")),
    ]
    .into_iter()
    .flatten()
    .collect();

    let mut result = output_sections.join("\n\n");
    result.push('\n');
    result
}

fn partition_existing_trailers(trailers: &[Trailer]) -> (Vec<String>, Vec<Attribution>) {
    let other = trailers
        .iter()
        .filter(|trailer| !trailer.key.eq_ignore_ascii_case(ASSISTED_BY_KEY))
        .map(|trailer| format!("{}: {}", trailer.key, trailer.value))
        .collect();

    let existing_attrs = trailers
        .iter()
        .filter(|trailer| trailer.key.eq_ignore_ascii_case(ASSISTED_BY_KEY))
        .filter_map(|trailer| Attribution::parse(&trailer.value))
        .collect();

    (other, existing_attrs)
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
    fn formats_pr_footer_for_empty_single_and_multi_model_preserving_order() {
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
                harness: "claude-code".to_owned(),
                model: "claude-sonnet-4-6".to_owned(),
            },
            Attribution {
                harness: "antigravity".to_owned(),
                model: "gemini-4-carbon".to_owned(),
            },
            Attribution {
                harness: "claude-code".to_owned(),
                model: "claude-opus-4-6".to_owned(),
            },
        ];
        assert_eq!(
            format_pr_footer(&multi).as_deref(),
            Some(
                "Assisted by claude-code:claude-opus-4-6, claude-code:claude-sonnet-4-6, antigravity:gemini-4-carbon"
            )
        );
    }

    #[test]
    fn parses_model_counts_json_in_descending_share_order_with_tie_break() {
        let json = r#"{
            "version": 1,
            "harness": "Claude-Code",
            "session_id": "sess-1",
            "models": {
                "claude-sonnet-4-6": 3200,
                "claude-opus-4-6": 12450,
                "claude-haiku-4-5": 3200,
                "zero-model": 0,
                "<synthetic>": 99999,
                "   ": 500
            },
            "transcripts": {
                "/tmp/transcript.jsonl": 48210
            }
        }"#;

        assert_eq!(
            parse_model_counts_json(json),
            vec![
                Attribution {
                    harness: "claude-code".to_owned(),
                    model: "claude-opus-4-6".to_owned(),
                },
                Attribution {
                    harness: "claude-code".to_owned(),
                    model: "claude-haiku-4-5".to_owned(),
                },
                Attribution {
                    harness: "claude-code".to_owned(),
                    model: "claude-sonnet-4-6".to_owned(),
                },
            ]
        );

        let default_harness = r#"{"models":{"claude-sonnet-4-6":100}}"#;
        assert_eq!(
            parse_model_counts_json(default_harness),
            vec![Attribution {
                harness: "claude-code".to_owned(),
                model: "claude-sonnet-4-6".to_owned(),
            }]
        );

        assert!(parse_model_counts_json(r#"{"models":{"<synthetic>":10,"m":0}}"#).is_empty());
        assert!(parse_model_counts_json("not json").is_empty());

        assert!(is_valid_session_id("sess-42_abc.1"));
        assert!(!is_valid_session_id(""));
        assert!(!is_valid_session_id("../escape"));
        assert!(!is_valid_session_id("a/b"));
        assert!(!is_valid_session_id("a\\b"));
        assert!(!is_valid_session_id("a..b"));
    }

    #[test]
    fn replaces_active_harness_trailers_in_share_order_preserving_other_trailers_and_comments() {
        let existing = "\
Add count reader

Explain why.

Reported-by: Bob <bob@example.com>
Signed-off-by: Alice <alice@example.com>
Assisted-by: claude-code:claude-haiku-4-5
Assisted-by: antigravity:gemini-4-carbon

# Please enter the commit message for your changes.
";
        let counted = vec![
            Attribution {
                harness: "claude-code".to_owned(),
                model: "claude-sonnet-4-6".to_owned(),
            },
            Attribution {
                harness: "claude-code".to_owned(),
                model: "claude-opus-4-6".to_owned(),
            },
        ];
        let replace = BTreeSet::from(["claude-code".to_owned()]);

        assert_eq!(
            apply_to_commit_message_with_replace(existing, &counted, &replace),
            "\
Add count reader

Explain why.

Reported-by: Bob <bob@example.com>
Signed-off-by: Alice <alice@example.com>
Assisted-by: antigravity:gemini-4-carbon
Assisted-by: claude-code:claude-sonnet-4-6
Assisted-by: claude-code:claude-opus-4-6

# Please enter the commit message for your changes.
"
        );

        // Single-model authoritative count also replaces a stale higher-tier trailer.
        let single_sonnet = vec![Attribution {
            harness: "claude-code".to_owned(),
            model: "claude-sonnet-4-6".to_owned(),
        }];
        let stale_opus =
            "Add count reader\n\nExplain why.\n\nAssisted-by: claude-code:claude-opus-4-6\n";
        assert_eq!(
            apply_to_commit_message_with_replace(stale_opus, &single_sonnet, &replace),
            "Add count reader\n\nExplain why.\n\nAssisted-by: claude-code:claude-sonnet-4-6\n"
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
