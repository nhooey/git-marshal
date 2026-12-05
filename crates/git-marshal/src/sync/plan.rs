//! Pure sync planning, drift reporting, and `--dropped-text-saved` backup
//! verification.

use git_marshal_core::forge::RepoId;
use git_marshal_core::stack::PrNumber;

use crate::sync::fold;
use crate::sync::footer::{self, EditStatus};
use crate::sync::policy::RangeCommit;

/// Title and body snapshot (either live on GitHub or freshly rendered).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedPr {
    pub title: String,
    pub body: String,
}

/// Classification of an existing pull request's live body relative to its
/// commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveBodyStatus {
    Empty,
    Untouched,
    Generated,
    Folded,
    Edited,
    Unmarked,
    Saved,
    NotSaved,
}

/// Backup file contents supplied via `--dropped-text-saved`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedBodyBackup {
    pub path: String,
    pub text: String,
    pub number: PrNumber,
}

/// Planned action for `git-marshal sync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncAction {
    Create,
    None,
    Patch(LiveBodyStatus),
    Refuse(LiveBodyStatus),
}

/// Returns `true` when title and body match byte for byte (after CRLF
/// normalization on the live body).
#[must_use]
pub fn is_in_sync(live: &RenderedPr, rendered: &RenderedPr) -> bool {
    live.title == rendered.title && normalize_crlf(&live.body) == rendered.body
}

/// Classifies `live_body` against `commits` and `rendered_body`.
#[must_use]
pub fn classify_live_body(
    live_body: &str,
    commits: &[RangeCommit],
    rendered_body: &str,
) -> LiveBodyStatus {
    let normalized_live = normalize_crlf(live_body);
    match footer::edit_status(&normalized_live) {
        EditStatus::Empty => LiveBodyStatus::Empty,
        EditStatus::Untouched => LiveBodyStatus::Untouched,
        EditStatus::Unmarked if is_legacy_generated(&normalized_live, commits) => {
            LiveBodyStatus::Generated
        }
        EditStatus::Unmarked => {
            if fold::missing_from_render(&normalized_live, rendered_body).is_empty() {
                LiveBodyStatus::Folded
            } else {
                LiveBodyStatus::Unmarked
            }
        }
        EditStatus::Edited => {
            if fold::missing_from_render(&normalized_live, rendered_body).is_empty() {
                LiveBodyStatus::Folded
            } else {
                LiveBodyStatus::Edited
            }
        }
    }
}

/// Verifies whether `backup_text` holds `live_body` for `number`: either a
/// JSON object with matching `body` (and matching `number` if present) or any
/// plain text containing the trimmed `live_body` whole.
#[must_use]
pub fn saved_file_matches(backup_text: &str, live_body: &str, number: PrNumber) -> bool {
    let normalized_live = normalize_crlf(live_body);
    if let Ok(serde_json::Value::Object(map)) =
        serde_json::from_str::<serde_json::Value>(backup_text)
        && let Some(serde_json::Value::String(saved_body)) = map.get("body")
    {
        let body_matches = normalize_crlf(saved_body) == normalized_live;
        let number_matches = match map.get("number") {
            Some(serde_json::Value::Number(raw)) => raw.as_u64() == Some(number.get()),
            Some(_) => false,
            None => true,
        };
        return body_matches && number_matches;
    }

    let trimmed_live = normalized_live.trim();
    !trimmed_live.is_empty() && normalize_crlf(backup_text).contains(trimmed_live)
}

/// Plans what `sync` should do for a pull request.
#[must_use]
pub fn plan_sync(
    live: Option<&RenderedPr>,
    rendered: &RenderedPr,
    commits: &[RangeCommit],
    saved: Option<&SavedBodyBackup>,
    force: bool,
) -> SyncAction {
    let Some(live_pr) = live else {
        return SyncAction::Create;
    };

    if is_in_sync(live_pr, rendered) {
        return SyncAction::None;
    }

    let status = classify_live_body(&live_pr.body, commits, &rendered.body);
    match status {
        LiveBodyStatus::Empty
        | LiveBodyStatus::Untouched
        | LiveBodyStatus::Generated
        | LiveBodyStatus::Folded
        | LiveBodyStatus::Saved => SyncAction::Patch(status),
        LiveBodyStatus::Edited | LiveBodyStatus::Unmarked | LiveBodyStatus::NotSaved => {
            if force {
                return SyncAction::Patch(status);
            }
            match saved {
                None => SyncAction::Refuse(status),
                Some(backup) if saved_file_matches(&backup.text, &live_pr.body, backup.number) => {
                    SyncAction::Patch(LiveBodyStatus::Saved)
                }
                Some(_) => SyncAction::Refuse(LiveBodyStatus::NotSaved),
            }
        }
    }
}

/// Formats the `gh pr view` command a user can run to back up a live PR body.
#[must_use]
pub fn save_command(repo: &RepoId, number: PrNumber) -> String {
    format!(
        "gh pr view {} --repo {repo} --json url,number,title,body,headRefName,headRefOid,baseRefName,updatedAt > <file>",
        number.get()
    )
}

/// Formats a human-readable drift report for `git-marshal check`.
#[must_use]
pub fn format_drift_report(
    label: &str,
    live: &RenderedPr,
    rendered: &RenderedPr,
    status: LiveBodyStatus,
    save_cmd: &str,
) -> String {
    let header = [
        format!("{label} has drifted from its commits."),
        status_note(status, save_cmd),
    ];

    let title_diff = (live.title != rendered.title).then(|| {
        [
            "title:".to_owned(),
            format!("  PR:     {}", live.title),
            format!("  render: {}", rendered.title),
        ]
    });

    let normalized_live = normalize_crlf(&live.body);
    let body_diff = (normalized_live != rendered.body).then(|| {
        [
            "body diff (PR vs render, first 8 differing lines):".to_owned(),
            simple_line_diff(&normalized_live, &rendered.body, 8),
        ]
    });

    header
        .into_iter()
        .chain(title_diff.into_iter().flatten())
        .chain(body_diff.into_iter().flatten())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Formats a refusal message when `sync` declines to overwrite a hand-edited
/// body.
#[must_use]
pub fn format_refusal(
    label: &str,
    live: &RenderedPr,
    rendered: &RenderedPr,
    status: LiveBodyStatus,
    save_cmd: &str,
    saved_path: Option<&str>,
) -> String {
    if status == LiveBodyStatus::NotSaved {
        let path = saved_path.unwrap_or("<file>");
        return format!(
            "{path} doesn't hold {label}'s live body, so it wasn't overwritten. Save it with\n  {save_cmd}\nand sync again with --dropped-text-saved <file>."
        );
    }

    let missing_lines = fold::missing_from_render(&live.body, &rendered.body)
        .into_iter()
        .map(|block| format!("  \"{block}\""));

    std::iter::once(format!(
        "{label}'s body holds text its commit message doesn't, so it wasn't overwritten:"
    ))
    .chain(missing_lines)
    .chain(std::iter::once(fold_advice(save_cmd)))
    .collect::<Vec<_>>()
    .join("\n")
}

fn status_note(status: LiveBodyStatus, save_cmd: &str) -> String {
    match status {
        LiveBodyStatus::Generated => {
            "The live body was generated by an older tool or gh pr create --fill: safe to re-sync."
                .to_owned()
        }
        LiveBodyStatus::Untouched => {
            "The live body is as this program generated it: safe to re-sync.".to_owned()
        }
        LiveBodyStatus::Empty => "The live body is empty: safe to re-sync.".to_owned(),
        LiveBodyStatus::Folded => {
            "The live body was edited by hand, and its text is all in the commit message: safe to re-sync."
                .to_owned()
        }
        LiveBodyStatus::Saved => "The live body is backed up: safe to re-sync.".to_owned(),
        LiveBodyStatus::Edited | LiveBodyStatus::Unmarked | LiveBodyStatus::NotSaved => format!(
            "The live body holds text the commit message doesn't, so sync refuses it. {}",
            fold_advice(save_cmd)
        ),
    }
}

fn fold_advice(save_cmd: &str) -> String {
    format!(
        "Fold it into the commit message (git commit --amend), push with --force-with-lease and sync again. \
         Text that is no longer true of the commits may be dropped instead: save the live body with\n  {save_cmd}\nand sync with --dropped-text-saved <file>."
    )
}

fn is_legacy_generated(body: &str, commits: &[RangeCommit]) -> bool {
    let subjects_forward: String = commits
        .iter()
        .map(|commit| format!("- {}", commit.subject))
        .collect::<Vec<_>>()
        .join("\n");
    let subjects_reverse: String = commits
        .iter()
        .rev()
        .map(|commit| format!("- {}", commit.subject))
        .collect::<Vec<_>>()
        .join("\n");

    let known: Vec<String> = commits
        .iter()
        .map(|commit| normalize_ws(&commit.raw_body))
        .chain([
            normalize_ws(&subjects_forward),
            normalize_ws(&subjects_reverse),
        ])
        .filter(|candidate| !candidate.is_empty())
        .collect();

    let stripped = strip_trailing_attribution(body);
    let candidates = [normalize_ws(body), normalize_ws(stripped)];
    candidates
        .iter()
        .any(|candidate| known.iter().any(|entry| entry == candidate))
}

fn strip_trailing_attribution(body: &str) -> &str {
    let trimmed = body.trim_end();
    match trimmed.rsplit_once('\n') {
        Some((before, last)) if is_attribution_line(last) => before.trim_end(),
        None if is_attribution_line(trimmed) => "",
        _ => trimmed,
    }
}

fn is_attribution_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with('🤖') || trimmed.starts_with("Assisted by ")
}

fn normalize_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_crlf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

fn simple_line_diff(live: &str, rendered: &str, max_lines: usize) -> String {
    let live_lines: Vec<&str> = live.lines().collect();
    let rendered_lines: Vec<&str> = rendered.lines().collect();
    let max_len = live_lines.len().max(rendered_lines.len());

    (0..max_len)
        .filter_map(|idx| {
            let left = live_lines.get(idx).copied();
            let right = rendered_lines.get(idx).copied();
            (left != right).then(|| {
                left.map(|line| format!("  - {line}"))
                    .into_iter()
                    .chain(right.map(|line| format!("  + {line}")))
            })
        })
        .flatten()
        .take(max_lines)
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit_with_body(body: &str) -> RangeCommit {
        RangeCommit {
            sha: "abcdef1234567".to_owned(),
            parents: vec!["0000000".to_owned()],
            subject: "Add feature".to_owned(),
            body: Some(body.to_owned()),
            raw_body: body.to_owned(),
            trailers: Vec::new(),
        }
    }

    #[test]
    fn plans_refusal_for_unfolded_hand_edit_and_patches_when_saved_or_forced()
    -> Result<(), Box<dyn std::error::Error>> {
        let rendered = RenderedPr {
            title: "Add feature".to_owned(),
            body: footer::assemble(
                "Original body.",
                "abcdef1234567",
                Some("Assisted by antigravity:gemini-4-carbon"),
            ),
        };
        let live = RenderedPr {
            title: "Add feature".to_owned(),
            body: "Hand-edited body not in commit.".to_owned(),
        };
        let commits = vec![commit_with_body("Original body.")];
        let pr_num = PrNumber::new(7)?;

        assert_eq!(
            plan_sync(Some(&live), &rendered, &commits, None, false),
            SyncAction::Refuse(LiveBodyStatus::Unmarked)
        );

        let wrong_backup = SavedBodyBackup {
            path: "backup.json".to_owned(),
            text: "{\"number\":7,\"body\":\"stale\"}".to_owned(),
            number: pr_num,
        };
        assert_eq!(
            plan_sync(Some(&live), &rendered, &commits, Some(&wrong_backup), false),
            SyncAction::Refuse(LiveBodyStatus::NotSaved)
        );

        let valid_backup = SavedBodyBackup {
            path: "backup.json".to_owned(),
            text: "{\"number\":7,\"body\":\"Hand-edited body not in commit.\"}".to_owned(),
            number: pr_num,
        };
        assert_eq!(
            plan_sync(Some(&live), &rendered, &commits, Some(&valid_backup), false),
            SyncAction::Patch(LiveBodyStatus::Saved)
        );

        assert_eq!(
            plan_sync(Some(&live), &rendered, &commits, None, true),
            SyncAction::Patch(LiveBodyStatus::Unmarked)
        );
        Ok(())
    }
}
