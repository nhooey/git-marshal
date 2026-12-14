//! Pull request canonical status line, Markdown table, and JSON views
//! (`git-marshal status`).

use git_marshal_core::forge::{
    CheckConclusion, MergeableState, PullRequest, PullRequestState, ReviewDecision,
};
use serde::Serialize;

/// Summarized status row derived purely from a [`PullRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PrStatusRow {
    pub repo: String,
    pub number: u64,
    pub title: String,
    pub html_url: String,
    pub state: &'static str,
    pub checks: &'static str,
    pub review: &'static str,
    pub mergeable: &'static str,
    pub unresolved_threads: usize,
    pub comments: usize,
    pub head_ref: String,
    pub base_ref: String,
}

/// Output format for `git-marshal status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusFormat {
    Line,
    Markdown,
    Json,
}

/// Derives a [`PrStatusRow`] purely from a [`PullRequest`] snapshot.
#[must_use]
pub fn summarize_pull_request(pr: &PullRequest) -> PrStatusRow {
    let state = match pr.state {
        PullRequestState::Open if pr.is_draft => "draft",
        PullRequestState::Open => "open",
        PullRequestState::Closed => "closed",
        PullRequestState::Merged => "merged",
    };

    let checks = summarize_checks(pr);

    let review = match pr.review_decision {
        Some(ReviewDecision::Approved) => "approved",
        Some(ReviewDecision::ChangesRequested) => "changes-requested",
        Some(ReviewDecision::ReviewRequired) => "review-required",
        None => "none",
    };

    let mergeable = match pr.mergeable {
        MergeableState::Mergeable => "mergeable",
        MergeableState::Conflicting => "conflicting",
        MergeableState::Unknown => "unknown",
    };

    let unresolved_threads = pr
        .review_threads
        .iter()
        .filter(|thread| !thread.is_resolved)
        .count();

    PrStatusRow {
        repo: pr.repo.to_string(),
        number: pr.number.get(),
        title: pr.title.clone(),
        html_url: pr.html_url.clone(),
        state,
        checks,
        review,
        mergeable,
        unresolved_threads,
        comments: pr.comments.len(),
        head_ref: pr.head_ref.clone(),
        base_ref: pr.base_ref.clone(),
    }
}

/// Formats one canonical status line for a pull request.
#[must_use]
pub fn format_status_line(row: &PrStatusRow) -> String {
    format!(
        "[{}#{} \"{}\"]({}) | state: {} | checks: {} | review: {} | mergeable: {} | threads: {} | comments: {}",
        row.repo,
        row.number,
        row.title,
        row.html_url,
        row.state,
        row.checks,
        row.review,
        row.mergeable,
        row.unresolved_threads,
        row.comments
    )
}

/// Formats a set of pull request status rows as a GFM Markdown table.
#[must_use]
pub fn format_status_table(rows: &[PrStatusRow]) -> String {
    if rows.is_empty() {
        return "No open pull requests.".to_owned();
    }

    let header = [
        "| Pull request | State | Checks | Review | Mergeable | Unresolved |".to_owned(),
        "| --- | --- | --- | --- | --- | --- |".to_owned(),
    ];

    let body = rows.iter().map(|row| {
        let escaped_title = row.title.replace('|', "\\|");
        format!(
            "| [{}#{} \"{}\"]({}) | {} | {} | {} | {} | {} |",
            row.repo,
            row.number,
            escaped_title,
            row.html_url,
            row.state,
            row.checks,
            row.review,
            row.mergeable,
            row.unresolved_threads
        )
    });

    header
        .into_iter()
        .chain(body)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Renders `prs` in the requested [`StatusFormat`].
#[must_use]
pub fn render_status(prs: &[PullRequest], format: StatusFormat) -> String {
    let rows: Vec<PrStatusRow> = prs.iter().map(summarize_pull_request).collect();
    match format {
        StatusFormat::Line => rows
            .iter()
            .map(format_status_line)
            .collect::<Vec<_>>()
            .join("\n"),
        StatusFormat::Markdown => format_status_table(&rows),
        StatusFormat::Json => {
            serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".to_owned())
        }
    }
}

fn summarize_checks(pr: &PullRequest) -> &'static str {
    if pr.checks.is_empty() {
        return "none";
    }
    let has_failure = pr.checks.iter().any(|check| {
        matches!(
            check.conclusion,
            CheckConclusion::Failure
                | CheckConclusion::TimedOut
                | CheckConclusion::ActionRequired
                | CheckConclusion::Cancelled
        )
    });
    if has_failure {
        return "failing";
    }
    let has_pending = pr.checks.iter().any(|check| {
        matches!(
            check.conclusion,
            CheckConclusion::Pending | CheckConclusion::Stale
        )
    });
    if has_pending {
        return "pending";
    }
    "passing"
}

#[cfg(test)]
mod tests {
    use super::*;
    use git_marshal_core::forge::{CheckRun, RepoId, ReviewThread};
    use git_marshal_core::stack::PrNumber;

    #[test]
    fn renders_status_line_markdown_table_and_json() -> Result<(), Box<dyn std::error::Error>> {
        let pr = PullRequest {
            repo: RepoId::parse("nhooey/git-marshal")?,
            number: PrNumber::new(5)?,
            title: "Implement status views".to_owned(),
            body: String::new(),
            state: PullRequestState::Open,
            is_draft: false,
            head_ref: "status".to_owned(),
            head_sha: "abc1234".to_owned(),
            base_ref: "master".to_owned(),
            mergeable: MergeableState::Mergeable,
            review_decision: Some(ReviewDecision::Approved),
            html_url: "https://github.com/nhooey/git-marshal/pull/5".to_owned(),
            checks: vec![CheckRun {
                name: "crate-tests".to_owned(),
                conclusion: CheckConclusion::Success,
                details_url: None,
            }],
            comments: Vec::new(),
            review_threads: vec![ReviewThread {
                id: "t1".to_owned(),
                is_resolved: false,
                path: Some("src/lib.rs".to_owned()),
                line: Some(10),
                comments: Vec::new(),
            }],
        };

        let line = render_status(std::slice::from_ref(&pr), StatusFormat::Line);
        assert!(line.contains("nhooey/git-marshal#5"));
        assert!(line.contains("checks: passing"));
        assert!(line.contains("threads: 1"));

        let table = render_status(std::slice::from_ref(&pr), StatusFormat::Markdown);
        assert!(table.contains("| Pull request | State |"));
        assert!(table.contains("| open | passing | approved | mergeable | 1 |"));

        let json = render_status(&[pr], StatusFormat::Json);
        assert!(json.contains("\"unresolved_threads\": 1"));
        Ok(())
    }
}
