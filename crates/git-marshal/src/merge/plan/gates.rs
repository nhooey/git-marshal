//! Pure gate evaluation, closed-PR refusal checks, commit-message linting via
//! `git-marshal-core`, cascade exclusion, and tested-combination integrity.

use std::collections::{BTreeMap, BTreeSet};

use git_marshal_core::commit::{
    CommitLintPolicy, CommitViolation, PrivacyLeakKind, PublicPrivacyConfig, lint_commit_message,
    lint_public_privacy,
};
use git_marshal_core::forge::RepoVisibility;

use crate::merge::journal::TrainJournalState;
use crate::merge::plan::graph::ResolvedGraph;
use crate::merge::plan::model::{
    CheckStatus, Edge, EdgeSource, EdgeTarget, FactsDocument, GateName, GateResult, GateRow,
    MergePlan, Mergeable, MessageOffence, PlanError, PlannedPr, PlannedRepo, PrFacts, PrOutcome,
    PrRef, PrState, RepoFacts, RepoTestResult, RepoTestStatus, TestResults, Unit, UnlistedPr,
    WaitsOn,
};

/// Enforces the closed-PR refusal rule: any selected PR in `facts` whose state
/// is `closed` fails the plan unless `prior_journal` recorded it in an earlier
/// run of the same list.
///
/// # Errors
///
/// Returns [`PlanError::ClosedPullRequestsRefused`] listing all unrecorded
/// closed pull requests.
pub fn check_closed_refusal(
    facts: &FactsDocument,
    prior_journal: Option<&TrainJournalState>,
) -> Result<(), PlanError> {
    let refused: Vec<String> = facts
        .pull_requests
        .iter()
        .filter(|pr| pr.selected && pr.state == PrState::Closed)
        .map(PrFacts::pr_ref)
        .filter(|pr_ref| !prior_journal.is_some_and(|state| state.allows_closed_omission(pr_ref)))
        .map(|pr_ref| pr_ref.to_string())
        .collect();

    if refused.is_empty() {
        Ok(())
    } else {
        Err(PlanError::ClosedPullRequestsRefused(refused.join(", ")))
    }
}

/// Evaluates all gates for `facts` over `graph` without test results (`plan`
/// stage), producing a deterministic [`MergePlan`] with default fail-closed
/// public-privacy enforcement (exempting repositories confirmed private in
/// `facts.repositories`).
#[must_use]
pub fn evaluate_plan(facts: &FactsDocument, graph: &ResolvedGraph) -> MergePlan {
    evaluate_plan_with_privacy(facts, graph, |_, repo_facts| {
        if repo_facts.and_then(RepoFacts::resolved_visibility) == Some(RepoVisibility::Private) {
            None
        } else {
            Some(PublicPrivacyConfig::default())
        }
    })
}

/// Evaluates all gates for `facts` over `graph` without test results (`plan`
/// stage), resolving per-repository public-privacy policy via
/// `resolve_privacy`.
#[must_use]
pub fn evaluate_plan_with_privacy<F>(
    facts: &FactsDocument,
    graph: &ResolvedGraph,
    resolve_privacy: F,
) -> MergePlan
where
    F: Fn(&str, Option<&RepoFacts>) -> Option<PublicPrivacyConfig>,
{
    evaluate_with_optional_results(facts, graph, None, &resolve_privacy)
}

/// Applies stage-4 [`TestResults`] to an existing [`MergePlan`] (`decide`
/// stage), enforcing conflict cuts, test failures, cascade exclusion of
/// dependents, and `held_by` tested-combination integrity.
#[must_use]
pub fn evaluate_decision(plan: &MergePlan, results: &TestResults) -> MergePlan {
    let results_by_repo: BTreeMap<&str, &RepoTestResult> = results
        .repositories
        .iter()
        .map(|repo| (repo.repository.as_str(), repo))
        .collect();

    let initial_prs: BTreeMap<PrRef, PlannedPr> = plan
        .pull_requests
        .iter()
        .map(|pr| {
            let updated = if pr.state == PrState::Open {
                let row = evaluate_combined_test_with_results(pr, &results_by_repo);
                PlannedPr {
                    gates: with_replaced_gate(&pr.gates, row),
                    ..pr.clone()
                }
            } else {
                pr.clone()
            };
            (updated.pull_request.clone(), updated)
        })
        .collect();

    let (prs, units) = propagate_to_fixed_point(
        initial_prs,
        plan.units.clone(),
        &plan.edges,
        Some(&results_by_repo),
    );

    let ordered_prs = plan
        .pull_requests
        .iter()
        .filter_map(|orig| prs.get(&orig.pull_request).cloned())
        .collect();

    MergePlan {
        units,
        pull_requests: ordered_prs,
        ..plan.clone()
    }
}

fn evaluate_with_optional_results<F>(
    facts: &FactsDocument,
    graph: &ResolvedGraph,
    results: Option<&BTreeMap<&str, &RepoTestResult>>,
    resolve_privacy: &F,
) -> MergePlan
where
    F: Fn(&str, Option<&RepoFacts>) -> Option<PublicPrivacyConfig>,
{
    let repos_by_name: BTreeMap<&str, &RepoFacts> = facts
        .repositories
        .iter()
        .map(|repo| (repo.repository.as_str(), repo))
        .collect();

    let initial_prs: BTreeMap<PrRef, PlannedPr> = facts
        .pull_requests
        .iter()
        .filter(|pr| pr.selected)
        .map(|pr| {
            let pr_ref = pr.pr_ref();
            let repo_facts = repos_by_name.get(pr.repository.as_str()).copied();
            let public_privacy = resolve_privacy(&pr.repository, repo_facts);
            let planned = PlannedPr {
                pull_request: pr_ref.clone(),
                repository: pr.repository.clone(),
                number: pr.number,
                title: pr.title.clone(),
                state: pr.state,
                head_branch: pr.head_branch.clone(),
                head_commit: pr.head_commit.clone(),
                base_branch: pr.base_branch.clone(),
                stack: pr.stack,
                unit: graph.pr_to_unit.get(&pr_ref).cloned(),
                gates: initial_gates(pr, repo_facts, public_privacy),
                outcome: if pr.state == PrState::Merged {
                    PrOutcome::AlreadyMerged
                } else {
                    PrOutcome::Waits
                },
                waits_on: Vec::new(),
            };
            (pr_ref, planned)
        })
        .collect();

    let (prs, units) =
        propagate_to_fixed_point(initial_prs, graph.units.clone(), &graph.edges, results);

    let repositories: Vec<PlannedRepo> = graph
        .repo_order
        .iter()
        .map(|repo_name| {
            let repo_facts = repos_by_name.get(repo_name.as_str()).copied();
            PlannedRepo {
                repository: repo_name.clone(),
                default_branch: repo_facts.map(|r| r.default_branch.clone()),
                default_tip: repo_facts.map(|r| r.default_tip.clone()),
                checkout: repo_facts.and_then(|r| r.checkout.clone()),
                checkout_error: repo_facts.and_then(|r| r.checkout_error.clone()),
                units: graph.repo_units.get(repo_name).cloned().unwrap_or_default(),
            }
        })
        .collect();

    let ordered_prs = order_planned_prs(&repositories, &units, &prs);

    let unlisted_pull_requests: Vec<UnlistedPr> = facts
        .pull_requests
        .iter()
        .filter(|pr| !pr.selected)
        .map(|pr| {
            (
                pr.pr_ref(),
                UnlistedPr {
                    pull_request: pr.pr_ref(),
                    title: pr.title.clone(),
                    state: pr.state,
                },
            )
        })
        .collect::<BTreeMap<_, _>>()
        .into_values()
        .collect();

    MergePlan {
        owner: facts.owner.clone(),
        repositories,
        units,
        edges: graph.edges.clone(),
        pull_requests: ordered_prs,
        unlisted_pull_requests,
    }
}

fn order_planned_prs(
    repositories: &[PlannedRepo],
    units: &[Unit],
    prs: &BTreeMap<PrRef, PlannedPr>,
) -> Vec<PlannedPr> {
    let unit_by_id: BTreeMap<&PrRef, &Unit> = units.iter().map(|u| (&u.unit, u)).collect();

    let candidate_refs = repositories.iter().flat_map(|repo| {
        let from_units = repo
            .units
            .iter()
            .filter_map(|unit_id| unit_by_id.get(unit_id).copied())
            .flat_map(|unit| unit.pull_requests.iter().cloned());

        let non_unit: Vec<PrRef> = prs
            .values()
            .filter(|pr| pr.repository == repo.repository && pr.unit.is_none())
            .map(|pr| pr.pull_request.clone())
            .collect();

        from_units.chain(non_unit)
    });

    candidate_refs
        .scan(BTreeSet::new(), |seen, pr_ref| {
            Some(seen.insert(pr_ref.clone()).then_some(pr_ref))
        })
        .flatten()
        .filter_map(|pr_ref| prs.get(&pr_ref).cloned())
        .collect()
}

fn initial_gates(
    pr: &PrFacts,
    repo_facts: Option<&RepoFacts>,
    public_privacy: Option<PublicPrivacyConfig>,
) -> Vec<GateRow> {
    let open_gate = match pr.state {
        PrState::Open if pr.draft => gate_row(
            GateName::Open,
            GateResult::Fail,
            Some("pull request is a draft"),
        ),
        PrState::Open => gate_row(GateName::Open, GateResult::Pass, None),
        PrState::Merged => gate_row(GateName::Open, GateResult::Fail, Some("already merged")),
        PrState::Closed => gate_row(
            GateName::Open,
            GateResult::Fail,
            Some("pull request is closed"),
        ),
    };

    let mergeable_gate = match pr.mergeable {
        Mergeable::Conflicting => gate_row(
            GateName::Mergeable,
            GateResult::Fail,
            Some("GitHub reports merge conflicts"),
        ),
        Mergeable::Mergeable | Mergeable::Unknown => {
            gate_row(GateName::Mergeable, GateResult::Pass, None)
        }
    };

    let checks_gate = match pr.checks {
        CheckStatus::Passing | CheckStatus::None => {
            gate_row(GateName::Checks, GateResult::Pass, None)
        }
        CheckStatus::Failing => gate_row(
            GateName::Checks,
            GateResult::Fail,
            Some("status checks failing"),
        ),
        CheckStatus::Pending => gate_row(
            GateName::Checks,
            GateResult::Waits,
            Some("status checks pending"),
        ),
    };

    let message_gate = evaluate_message_format_gate(pr, public_privacy);
    let deps_gate = gate_row(GateName::Dependencies, GateResult::Pass, None);

    let combined_gate = match repo_facts {
        Some(repo) if repo.checkout.is_none() => gate_row(
            GateName::CombinedTest,
            GateResult::Waits,
            Some(
                repo.checkout_error
                    .as_deref()
                    .unwrap_or("repository has no local checkout"),
            ),
        ),
        _ => gate_row(GateName::CombinedTest, GateResult::NotRun, None),
    };

    vec![
        open_gate,
        mergeable_gate,
        checks_gate,
        message_gate,
        deps_gate,
        combined_gate,
    ]
}

fn evaluate_message_format_gate(
    pr: &PrFacts,
    public_privacy: Option<PublicPrivacyConfig>,
) -> GateRow {
    if pr.commits.is_empty() {
        return gate_row(
            GateName::MessageFormat,
            GateResult::Waits,
            Some("no commits present in facts"),
        );
    }

    let policy = CommitLintPolicy::skill().with_public_privacy(public_privacy.clone());
    let title_len = pr.title.chars().count();
    let title_offence = (title_len > policy.max_subject_chars).then(|| MessageOffence {
        problem: "title-too-long".to_owned(),
        commit: None,
        detail: format!(
            "title is {title_len} chars (max {})",
            policy.max_subject_chars
        ),
    });

    let title_privacy_offences: Vec<MessageOffence> = public_privacy
        .as_ref()
        .map(|cfg| {
            lint_public_privacy(&pr.title, cfg)
                .into_iter()
                .map(|violation| violation_to_offence_optional(None, violation))
                .collect()
        })
        .unwrap_or_default();

    let commit_offences = pr.commits.iter().flat_map(|commit| {
        lint_commit_message(&commit.message, &policy)
            .into_iter()
            .map(|violation| violation_to_offence(&commit.commit, violation))
    });

    let offences: Vec<MessageOffence> = title_offence
        .into_iter()
        .chain(title_privacy_offences)
        .chain(commit_offences)
        .collect();

    if offences.is_empty() {
        gate_row(GateName::MessageFormat, GateResult::Pass, None)
    } else {
        GateRow {
            gate: GateName::MessageFormat,
            result: GateResult::Waits,
            reason: Some(format!(
                "{} commit-message format offence(s)",
                offences.len()
            )),
            offences,
            files: Vec::new(),
            conflicts_with: Vec::new(),
            held_by: Vec::new(),
        }
    }
}

fn violation_to_offence(commit_sha: &str, violation: CommitViolation) -> MessageOffence {
    violation_to_offence_optional(Some(commit_sha), violation)
}

fn violation_to_offence_optional(
    commit_sha: Option<&str>,
    violation: CommitViolation,
) -> MessageOffence {
    let (problem, detail) = match violation {
        CommitViolation::EmptySubject => ("empty-subject", "commit subject is empty".to_owned()),
        CommitViolation::SubjectTooLong { actual, max } => (
            "subject-too-long",
            format!("subject is {actual} chars (max {max})"),
        ),
        CommitViolation::SubjectTrailingPeriod => (
            "subject-trailing-period",
            "subject ends with a trailing period".to_owned(),
        ),
        CommitViolation::FixupOrSquashPrefix { prefix } => {
            ("fixup-prefix", format!("subject starts with `{prefix}`"))
        }
        CommitViolation::MissingBlankSeparator => (
            "no-blank-line",
            "second line of commit message must be blank".to_owned(),
        ),
        CommitViolation::BodyLineTooLong { line, actual, max } => (
            "line-too-long",
            format!("line {line} is {actual} chars (max {max})"),
        ),
        CommitViolation::InvalidConventionalSubject => (
            "invalid-conventional-subject",
            "subject does not match Conventional Commits format".to_owned(),
        ),
        CommitViolation::LowercaseSubject => (
            "lowercase-subject",
            "subject starts with a lowercase letter".to_owned(),
        ),
        CommitViolation::BareCodeToken { token } => (
            "bare-code-token",
            format!("bare code token `{token}` outside backticks"),
        ),
        CommitViolation::NarrationFiller { phrase } => (
            "narration-filler",
            format!("narration filler \"{phrase}\" in commit body"),
        ),
        CommitViolation::DisallowedMultiCommitReason { reason } => (
            "disallowed-multi-commit",
            format!("disallowed Multi-commit reason `{reason}`"),
        ),
        CommitViolation::DuplicateMultiCommitTrailer => (
            "duplicate-multi-commit",
            "duplicate Multi-commit trailer".to_owned(),
        ),
        CommitViolation::PublicPrivacyLeak {
            kind: PrivacyLeakKind::LocalHomePath,
            matched,
            line,
        } => (
            "public-privacy-leak",
            format!("line {line} leaks local home path `{matched}` in a public repository"),
        ),
        CommitViolation::PublicPrivacyLeak {
            kind: PrivacyLeakKind::PrivateRepository,
            matched,
            line,
        } => (
            "public-privacy-leak",
            format!("line {line} names private repository `{matched}` in a public repository"),
        ),
    };

    MessageOffence {
        problem: problem.to_owned(),
        commit: commit_sha.map(str::to_owned),
        detail,
    }
}

fn evaluate_combined_test_with_results(
    pr: &PlannedPr,
    results_by_repo: &BTreeMap<&str, &RepoTestResult>,
) -> GateRow {
    let Some(repo_res) = results_by_repo.get(pr.repository.as_str()) else {
        return gate_row(
            GateName::CombinedTest,
            GateResult::Waits,
            Some("repository missing from test results"),
        );
    };

    if let Some(conflict) = repo_res
        .conflicts
        .iter()
        .find(|entry| entry.pull_request == pr.pull_request)
    {
        return GateRow {
            gate: GateName::CombinedTest,
            result: GateResult::Fail,
            reason: Some("merge conflict during combined test".to_owned()),
            offences: Vec::new(),
            files: conflict.files.clone(),
            conflicts_with: conflict.conflicts_with.clone(),
            held_by: Vec::new(),
        };
    }

    if let Some(unit_id) = &pr.unit
        && let Some(failed) = repo_res
            .test_failed
            .iter()
            .find(|entry| &entry.unit == unit_id)
    {
        return gate_row(
            GateName::CombinedTest,
            GateResult::Fail,
            Some(
                failed
                    .reason
                    .as_deref()
                    .unwrap_or("unit failed during combined test bisection"),
            ),
        );
    }

    let tested = repo_res
        .tested_heads
        .iter()
        .find(|entry| entry.pull_request == pr.pull_request);
    match tested {
        None => gate_row(
            GateName::CombinedTest,
            GateResult::Waits,
            Some("pull request was not included in tested combination"),
        ),
        Some(head) if head.head_commit != pr.head_commit => gate_row(
            GateName::CombinedTest,
            GateResult::Waits,
            Some("tested head commit does not match planned head commit"),
        ),
        Some(_) => match repo_res.test {
            RepoTestStatus::Passed => gate_row(GateName::CombinedTest, GateResult::Pass, None),
            RepoTestStatus::Failed => gate_row(
                GateName::CombinedTest,
                GateResult::Fail,
                Some("combined repository test failed"),
            ),
            RepoTestStatus::NotRun => gate_row(
                GateName::CombinedTest,
                GateResult::Waits,
                Some("combined repository test did not run"),
            ),
        },
    }
}

fn propagate_to_fixed_point(
    initial_prs: BTreeMap<PrRef, PlannedPr>,
    initial_units: Vec<Unit>,
    edges: &[Edge],
    results_by_repo: Option<&BTreeMap<&str, &RepoTestResult>>,
) -> (BTreeMap<PrRef, PlannedPr>, Vec<Unit>) {
    let max_rounds = initial_prs.len() + 3;
    (0..max_rounds)
        .try_fold((initial_prs, initial_units), |(prs, units), _| {
            let prev_outcomes = outcomes_snapshot(&prs);
            let (next_prs, next_units) = propagate_one_round(&prs, &units, edges, results_by_repo);
            if outcomes_snapshot(&next_prs) == prev_outcomes {
                Err((next_prs, next_units))
            } else {
                Ok((next_prs, next_units))
            }
        })
        .unwrap_or_else(|converged| converged)
}

fn propagate_one_round(
    prs: &BTreeMap<PrRef, PlannedPr>,
    units: &[Unit],
    edges: &[Edge],
    results_by_repo: Option<&BTreeMap<&str, &RepoTestResult>>,
) -> (BTreeMap<PrRef, PlannedPr>, Vec<Unit>) {
    let has_results = results_by_repo.is_some();

    let with_outcomes: BTreeMap<PrRef, PlannedPr> = prs
        .iter()
        .map(|(pr_ref, pr)| {
            (
                pr_ref.clone(),
                PlannedPr {
                    outcome: compute_outcome(pr, has_results),
                    ..pr.clone()
                },
            )
        })
        .collect();

    let (next_units, cut_blocked) = compute_unit_cuts(units, &with_outcomes);
    let snapshot = outcomes_snapshot(&with_outcomes);

    let after_deps: BTreeMap<PrRef, PlannedPr> = with_outcomes
        .into_iter()
        .map(|(pr_ref, pr)| {
            let updated = if pr.state == PrState::Open {
                apply_dependency_gate(&pr, edges, &snapshot, &cut_blocked, has_results)
            } else {
                pr
            };
            (pr_ref, updated)
        })
        .collect();

    let final_prs = match results_by_repo {
        Some(results) => apply_tested_combination_holds(after_deps, results),
        None => after_deps,
    };

    (final_prs, next_units)
}

fn compute_unit_cuts(
    units: &[Unit],
    prs: &BTreeMap<PrRef, PlannedPr>,
) -> (Vec<Unit>, BTreeMap<PrRef, PrRef>) {
    let updated_units: Vec<Unit> = units
        .iter()
        .map(|unit| {
            let first_bad = unit.pull_requests.iter().position(|pr_ref| {
                prs.get(pr_ref)
                    .is_none_or(|pr| !matches!(pr.outcome, PrOutcome::Ready | PrOutcome::Merges))
            });
            match first_bad {
                Some(idx) => Unit {
                    cut_at: Some(unit.pull_requests[idx].clone()),
                    below_cut: unit.pull_requests[..idx].to_vec(),
                    ..unit.clone()
                },
                None => Unit {
                    cut_at: None,
                    below_cut: unit.pull_requests.clone(),
                    ..unit.clone()
                },
            }
        })
        .collect();

    let cut_blocked: BTreeMap<PrRef, PrRef> = updated_units
        .iter()
        .flat_map(|unit| {
            let cut_ref = unit.cut_at.as_ref()?;
            let idx = unit.pull_requests.iter().position(|r| r == cut_ref)?;
            Some(
                unit.pull_requests[idx + 1..]
                    .iter()
                    .map(move |above| (above.clone(), cut_ref.clone())),
            )
        })
        .flatten()
        .collect();

    (updated_units, cut_blocked)
}

fn apply_dependency_gate(
    pr: &PlannedPr,
    edges: &[Edge],
    snapshot: &BTreeMap<PrRef, PrOutcome>,
    cut_blocked: &BTreeMap<PrRef, PrRef>,
    has_results: bool,
) -> PlannedPr {
    let edge_waits = edges
        .iter()
        .filter(|edge| edge.pull_request == pr.pull_request)
        .filter(|edge| !is_edge_target_satisfied(edge, snapshot))
        .map(|edge| WaitsOn {
            gate: GateName::Dependencies,
            pull_request: Some(edge.depends_on.clone()),
            sources: vec![edge.source],
            reason: format!("depends on {} ({:?})", edge.depends_on, edge.target),
        });

    let cut_wait = cut_blocked.get(&pr.pull_request).map(|cut_ref| WaitsOn {
        gate: GateName::Dependencies,
        pull_request: Some(cut_ref.clone()),
        sources: vec![EdgeSource::Unit],
        reason: format!("unit cut below at {cut_ref}"),
    });

    let dep_waits: Vec<WaitsOn> = edge_waits.chain(cut_wait).collect();

    let dep_gate = if dep_waits.is_empty() {
        gate_row(GateName::Dependencies, GateResult::Pass, None)
    } else {
        let names: Vec<String> = dep_waits
            .iter()
            .filter_map(|w| w.pull_request.as_ref().map(ToString::to_string))
            .collect();
        gate_row(
            GateName::Dependencies,
            GateResult::Waits,
            Some(&format!("waiting on {}", names.join(", "))),
        )
    };

    let gates = with_replaced_gate(&pr.gates, dep_gate);
    let waits_on = collect_waits_on(&gates, dep_waits);
    let updated = PlannedPr {
        gates,
        waits_on,
        ..pr.clone()
    };
    PlannedPr {
        outcome: compute_outcome(&updated, has_results),
        ..updated
    }
}

fn apply_tested_combination_holds(
    prs: BTreeMap<PrRef, PlannedPr>,
    results_by_repo: &BTreeMap<&str, &RepoTestResult>,
) -> BTreeMap<PrRef, PlannedPr> {
    let fallen_by_repo: BTreeMap<&str, Vec<PrRef>> = results_by_repo
        .iter()
        .map(|(&repo_name, repo_res)| {
            let fallen: Vec<PrRef> = repo_res
                .tested_heads
                .iter()
                .map(|head| head.pull_request.clone())
                .filter(|pr_ref| {
                    prs.get(pr_ref)
                        .is_some_and(|pr| pr.outcome != PrOutcome::Merges)
                })
                .collect();
            (repo_name, fallen)
        })
        .filter(|(_, fallen)| !fallen.is_empty())
        .collect();

    let tested_refs_by_repo: BTreeMap<&str, BTreeSet<&PrRef>> = results_by_repo
        .iter()
        .map(|(&repo_name, repo_res)| {
            let refs = repo_res
                .tested_heads
                .iter()
                .map(|head| &head.pull_request)
                .collect();
            (repo_name, refs)
        })
        .collect();

    prs.into_iter()
        .map(|(pr_ref, pr)| {
            let held = pr.outcome == PrOutcome::Merges
                && tested_refs_by_repo
                    .get(pr.repository.as_str())
                    .is_some_and(|refs| refs.contains(&pr_ref));

            let updated =
                if held && let Some(fallen_out) = fallen_by_repo.get(pr.repository.as_str()) {
                    let hold_gate = GateRow {
                        gate: GateName::CombinedTest,
                        result: GateResult::Waits,
                        reason: Some(
                            "held back because another tested pull request fell out".to_owned(),
                        ),
                        offences: Vec::new(),
                        files: Vec::new(),
                        conflicts_with: Vec::new(),
                        held_by: fallen_out.clone(),
                    };
                    let hold_wait = WaitsOn {
                        gate: GateName::CombinedTest,
                        pull_request: fallen_out.first().cloned(),
                        sources: Vec::new(),
                        reason: "held by repository tested combination".to_owned(),
                    };
                    let waits_on: Vec<WaitsOn> = pr
                        .waits_on
                        .iter()
                        .cloned()
                        .chain(std::iter::once(hold_wait))
                        .collect();
                    PlannedPr {
                        gates: with_replaced_gate(&pr.gates, hold_gate),
                        outcome: PrOutcome::Waits,
                        waits_on,
                        ..pr
                    }
                } else {
                    pr
                };

            (pr_ref, updated)
        })
        .collect()
}

fn is_edge_target_satisfied(edge: &Edge, snapshot: &BTreeMap<PrRef, PrOutcome>) -> bool {
    match edge.target {
        EdgeTarget::Merged => true,
        EdgeTarget::Listed => matches!(
            snapshot.get(&edge.depends_on),
            Some(PrOutcome::Ready | PrOutcome::Merges | PrOutcome::AlreadyMerged)
        ),
        EdgeTarget::NotListed | EdgeTarget::Closed | EdgeTarget::Missing => false,
    }
}

fn outcomes_snapshot(prs: &BTreeMap<PrRef, PlannedPr>) -> BTreeMap<PrRef, PrOutcome> {
    prs.iter()
        .map(|(pr_ref, pr)| (pr_ref.clone(), pr.outcome))
        .collect()
}

fn compute_outcome(pr: &PlannedPr, has_results: bool) -> PrOutcome {
    if pr.state == PrState::Merged {
        return PrOutcome::AlreadyMerged;
    }
    if pr.state == PrState::Closed {
        return PrOutcome::Waits;
    }

    let all_ok = pr.gates.iter().all(|row| match row.result {
        GateResult::Pass => true,
        GateResult::NotRun => !has_results && row.gate == GateName::CombinedTest,
        GateResult::Fail | GateResult::Waits => false,
    });

    if all_ok {
        if has_results {
            PrOutcome::Merges
        } else {
            PrOutcome::Ready
        }
    } else {
        PrOutcome::Waits
    }
}

fn collect_waits_on(gates: &[GateRow], dep_waits: Vec<WaitsOn>) -> Vec<WaitsOn> {
    gates
        .iter()
        .filter(|row| {
            row.gate != GateName::Dependencies
                && matches!(row.result, GateResult::Fail | GateResult::Waits)
        })
        .map(|row| WaitsOn {
            gate: row.gate,
            pull_request: None,
            sources: Vec::new(),
            reason: row
                .reason
                .clone()
                .unwrap_or_else(|| format!("{:?} did not pass", row.gate)),
        })
        .chain(dep_waits)
        .collect()
}

fn with_replaced_gate(gates: &[GateRow], replacement: GateRow) -> Vec<GateRow> {
    let exists = gates.iter().any(|row| row.gate == replacement.gate);
    if exists {
        gates
            .iter()
            .map(|row| {
                if row.gate == replacement.gate {
                    replacement.clone()
                } else {
                    row.clone()
                }
            })
            .collect()
    } else {
        gates
            .iter()
            .cloned()
            .chain(std::iter::once(replacement))
            .collect()
    }
}

fn gate_row(gate: GateName, result: GateResult, reason: Option<&str>) -> GateRow {
    GateRow {
        gate,
        result,
        reason: reason.map(str::to_owned),
        offences: Vec::new(),
        files: Vec::new(),
        conflicts_with: Vec::new(),
        held_by: Vec::new(),
    }
}
