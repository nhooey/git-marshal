//! Deterministic conflict work-file JSONL emitter for agent resolution.

use std::collections::{BTreeMap, BTreeSet};

use crate::merge::plan::model::{
    ConflictEntry, MergePlan, PlanError, PrRef, RepoTestResult, TestResults,
};

/// Emits a deterministic JSONL conflict work-file (one compact JSON object per
/// conflicting pull request, sorted keys, repositories in `results` order then
/// PR number ascending). Returns an empty string when there are no conflicts.
///
/// # Errors
///
/// Returns [`PlanError`] if a conflict entry belongs to the wrong repository,
/// appears twice in the same repository, or is missing from `plan` when `plan`
/// is provided.
pub fn build_conflict_work_file(
    results: &TestResults,
    plan: Option<&MergePlan>,
) -> Result<String, PlanError> {
    let plan_by_ref: BTreeMap<&PrRef, (&str, &str, &str)> = plan
        .into_iter()
        .flat_map(|p| p.pull_requests.iter())
        .map(|pr| {
            (
                &pr.pull_request,
                (
                    pr.title.as_str(),
                    pr.head_branch.as_str(),
                    pr.base_branch.as_str(),
                ),
            )
        })
        .collect();

    let lines: Vec<String> = results
        .repositories
        .iter()
        .map(|repo_res| repo_conflict_lines(repo_res, plan.is_some(), &plan_by_ref))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect();

    Ok(lines.into_iter().map(|line| format!("{line}\n")).collect())
}

fn repo_conflict_lines(
    repo_res: &RepoTestResult,
    include_plan: bool,
    plan_by_ref: &BTreeMap<&PrRef, (&str, &str, &str)>,
) -> Result<Vec<String>, PlanError> {
    let sorted_by_number: BTreeMap<u64, &ConflictEntry> =
        repo_res
            .conflicts
            .iter()
            .try_fold(BTreeMap::new(), |mut by_num, entry| {
                if entry.pull_request.repository != repo_res.repository {
                    return Err(PlanError::ConflictRepoMismatch {
                        pull_request: entry.pull_request.clone(),
                        repository: repo_res.repository.clone(),
                    });
                }
                if by_num.contains_key(&entry.pull_request.number) {
                    return Err(PlanError::DuplicateConflict(entry.pull_request.clone()));
                }
                by_num.insert(entry.pull_request.number, entry);
                Ok(by_num)
            })?;

    sorted_by_number
        .into_values()
        .map(|entry| format_conflict_line(entry, include_plan, plan_by_ref))
        .collect()
}

fn format_conflict_line(
    entry: &ConflictEntry,
    include_plan: bool,
    plan_by_ref: &BTreeMap<&PrRef, (&str, &str, &str)>,
) -> Result<String, PlanError> {
    let files: Vec<serde_json::Value> = entry
        .files
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(serde_json::Value::String)
        .collect();

    let conflicts_with: Vec<serde_json::Value> = entry
        .conflicts_with
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|pr_ref| serde_json::Value::String(pr_ref.to_string()))
        .collect();

    let base_fields = [
        ("conflicts_with", serde_json::Value::Array(conflicts_with)),
        ("files", serde_json::Value::Array(files)),
        (
            "number",
            serde_json::Value::Number(entry.pull_request.number.into()),
        ),
        (
            "pull_request",
            serde_json::Value::String(entry.pull_request.to_string()),
        ),
        (
            "repository",
            serde_json::Value::String(entry.pull_request.repository.clone()),
        ),
        (
            "rewrite",
            serde_json::Value::String(format!(
                "git-marshal rewrite --repo {} --pr {}",
                entry.pull_request.repository, entry.pull_request.number
            )),
        ),
    ];

    let plan_fields: Vec<(&str, serde_json::Value)> = if include_plan {
        let &(title, head_branch, base_branch) = plan_by_ref
            .get(&entry.pull_request)
            .ok_or_else(|| PlanError::MissingPlannedPr(entry.pull_request.clone()))?;
        vec![
            (
                "base_branch",
                serde_json::Value::String(base_branch.to_owned()),
            ),
            (
                "head_branch",
                serde_json::Value::String(head_branch.to_owned()),
            ),
            ("title", serde_json::Value::String(title.to_owned())),
        ]
    } else {
        Vec::new()
    };

    // BTreeMap guarantees sorted JSON keys identical to `jq -cS`.
    let obj: BTreeMap<&str, serde_json::Value> =
        base_fields.into_iter().chain(plan_fields).collect();

    Ok(serde_json::to_string(&obj).unwrap_or_default())
}
