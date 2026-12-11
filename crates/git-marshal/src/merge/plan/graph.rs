//! Pure dependency edge discovery, unit grouping, and deterministic
//! topological ordering for multi-repository merge trains.

use std::collections::{BTreeMap, BTreeSet};

use crate::merge::plan::model::{
    Edge, EdgeSource, EdgeTarget, FactsDocument, PlanError, PrFacts, PrRef, PrState, RepoFacts,
    Unit, UnitKind,
};

/// Discovered dependency edges, grouped units, and topological orderings.
#[derive(Debug, Clone)]
pub struct ResolvedGraph {
    pub edges: Vec<Edge>,
    pub units: Vec<Unit>,
    pub pr_to_unit: BTreeMap<PrRef, PrRef>,
    pub repo_order: Vec<String>,
    pub repo_units: BTreeMap<String, Vec<PrRef>>,
}

/// Discovers dependency edges, groups selected open PRs into units, and
/// topologically orders repositories and units, failing on any cycle.
///
/// # Errors
///
/// Returns [`PlanError::Cycle`] when PR edges, unit edges, or repository edges
/// contain a cycle.
pub fn resolve_graph(facts: &FactsDocument) -> Result<ResolvedGraph, PlanError> {
    let repos_by_name: BTreeMap<&str, &RepoFacts> = facts
        .repositories
        .iter()
        .map(|repo| (repo.repository.as_str(), repo))
        .collect();
    let prs_by_ref: BTreeMap<PrRef, &PrFacts> = facts
        .pull_requests
        .iter()
        .map(|pr| (pr.pr_ref(), pr))
        .collect();

    let edges = discover_edges(facts, &repos_by_name, &prs_by_ref);
    let (units_by_id, pr_to_unit) = build_units(facts, &repos_by_name, &prs_by_ref);

    validate_pr_acyclicity(&prs_by_ref, &edges, &units_by_id)?;

    let all_repos: BTreeSet<String> = facts
        .repositories
        .iter()
        .map(|repo| repo.repository.clone())
        .chain(
            facts
                .pull_requests
                .iter()
                .filter(|pr| pr.selected)
                .map(|pr| pr.repository.clone()),
        )
        .collect();

    let repo_deps: BTreeMap<String, BTreeSet<String>> = all_repos
        .iter()
        .map(|repo_name| {
            let deps: BTreeSet<String> = edges
                .iter()
                .filter(|edge| {
                    edge.pull_request.repository == *repo_name
                        && edge.depends_on.repository != *repo_name
                        && pr_to_unit.contains_key(&edge.pull_request)
                        && pr_to_unit.contains_key(&edge.depends_on)
                })
                .map(|edge| edge.depends_on.repository.clone())
                .collect();
            (repo_name.clone(), deps)
        })
        .collect();

    let repo_order = topo_sort_keys(&repo_deps, "repositories")?;

    let per_repo: Vec<(String, Vec<PrRef>, Vec<Unit>)> = repo_order
        .iter()
        .map(|repo_name| order_repo_units(repo_name, &units_by_id, &pr_to_unit, &edges))
        .collect::<Result<Vec<_>, _>>()?;

    let repo_units: BTreeMap<String, Vec<PrRef>> = per_repo
        .iter()
        .map(|(repo_name, unit_ids, _)| (repo_name.clone(), unit_ids.clone()))
        .collect();
    let units: Vec<Unit> = per_repo
        .into_iter()
        .flat_map(|(_, _, repo_ordered)| repo_ordered)
        .collect();

    Ok(ResolvedGraph {
        edges,
        units,
        pr_to_unit,
        repo_order,
        repo_units,
    })
}

fn order_repo_units(
    repo_name: &str,
    units_by_id: &BTreeMap<PrRef, Unit>,
    pr_to_unit: &BTreeMap<PrRef, PrRef>,
    edges: &[Edge],
) -> Result<(String, Vec<PrRef>, Vec<Unit>), PlanError> {
    let local_unit_ids: BTreeSet<PrRef> = units_by_id
        .values()
        .filter(|unit| unit.repository == repo_name)
        .map(|unit| unit.unit.clone())
        .collect();

    let unit_deps: BTreeMap<PrRef, BTreeSet<PrRef>> = local_unit_ids
        .iter()
        .map(|unit_id| {
            let deps: BTreeSet<PrRef> = edges
                .iter()
                .filter_map(|edge| {
                    let from_unit = pr_to_unit.get(&edge.pull_request)?;
                    let to_unit = pr_to_unit.get(&edge.depends_on)?;
                    (from_unit == unit_id && to_unit != unit_id && local_unit_ids.contains(to_unit))
                        .then(|| to_unit.clone())
                })
                .collect();
            (unit_id.clone(), deps)
        })
        .collect();

    let sorted_ids = topo_sort_keys(&unit_deps, "units")?;
    let sorted_units: Vec<Unit> = sorted_ids
        .iter()
        .filter_map(|id| units_by_id.get(id).cloned())
        .collect();

    Ok((repo_name.to_owned(), sorted_ids, sorted_units))
}

fn discover_edges(
    facts: &FactsDocument,
    repos_by_name: &BTreeMap<&str, &RepoFacts>,
    prs_by_ref: &BTreeMap<PrRef, &PrFacts>,
) -> Vec<Edge> {
    let open_pr_edges = facts
        .pull_requests
        .iter()
        .filter(|pr| pr.state == PrState::Open)
        .flat_map(|pr| {
            let base_edge = discover_base_branch_edge(pr, facts, repos_by_name, prs_by_ref);
            let lock_edges = discover_lock_file_edges(pr, facts, prs_by_ref);
            let depends_edges = discover_depends_on_edges(pr, prs_by_ref);
            base_edge.into_iter().chain(lock_edges).chain(depends_edges)
        });

    let after_edges = facts.after.iter().filter_map(|after| {
        let is_open = prs_by_ref
            .get(&after.pull_request)
            .is_some_and(|pr| pr.state == PrState::Open);
        is_open.then(|| Edge {
            pull_request: after.pull_request.clone(),
            depends_on: after.after.clone(),
            source: EdgeSource::After,
            detail: None,
            target: classify_target(&after.after, prs_by_ref),
        })
    });

    open_pr_edges
        .chain(after_edges)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn discover_base_branch_edge(
    pr: &PrFacts,
    facts: &FactsDocument,
    repos_by_name: &BTreeMap<&str, &RepoFacts>,
    prs_by_ref: &BTreeMap<PrRef, &PrFacts>,
) -> Option<Edge> {
    let default_branch = repos_by_name
        .get(pr.repository.as_str())
        .map(|repo| repo.default_branch.as_str());
    if default_branch == Some(pr.base_branch.as_str()) {
        return None;
    }

    let matching_open = facts.pull_requests.iter().find(|other| {
        other.repository == pr.repository
            && other.number != pr.number
            && other.state == PrState::Open
            && other.head_branch == pr.base_branch
    });
    let target_pr = matching_open.or_else(|| {
        facts.pull_requests.iter().find(|other| {
            other.repository == pr.repository
                && other.number != pr.number
                && other.state == PrState::Closed
                && other.head_branch == pr.base_branch
        })
    })?;

    let target_ref = target_pr.pr_ref();
    Some(Edge {
        pull_request: pr.pr_ref(),
        depends_on: target_ref.clone(),
        source: EdgeSource::BaseBranch,
        detail: Some(pr.base_branch.clone()),
        target: classify_target(&target_ref, prs_by_ref),
    })
}

fn discover_lock_file_edges(
    pr: &PrFacts,
    facts: &FactsDocument,
    prs_by_ref: &BTreeMap<PrRef, &PrFacts>,
) -> Vec<Edge> {
    pr.locked_inputs
        .iter()
        .flat_map(|input| {
            facts
                .pull_requests
                .iter()
                .filter(move |other| {
                    other.repository == input.repository
                        && !(other.repository == pr.repository && other.number == pr.number)
                        && (other.head_commit == input.revision
                            || input
                                .r#ref
                                .as_deref()
                                .is_some_and(|r| r == other.head_branch))
                })
                .map(move |other| {
                    let target_ref = other.pr_ref();
                    Edge {
                        pull_request: pr.pr_ref(),
                        depends_on: target_ref.clone(),
                        source: EdgeSource::LockFile,
                        detail: Some(input.name.clone()),
                        target: classify_target(&target_ref, prs_by_ref),
                    }
                })
        })
        .collect()
}

fn discover_depends_on_edges(pr: &PrFacts, prs_by_ref: &BTreeMap<PrRef, &PrFacts>) -> Vec<Edge> {
    let from_ref = pr.pr_ref();
    pr.depends_on
        .iter()
        .map(|dep| Edge {
            pull_request: from_ref.clone(),
            depends_on: dep.clone(),
            source: EdgeSource::DependsOn,
            detail: None,
            target: classify_target(dep, prs_by_ref),
        })
        .collect()
}

fn classify_target(target: &PrRef, prs_by_ref: &BTreeMap<PrRef, &PrFacts>) -> EdgeTarget {
    match prs_by_ref.get(target) {
        None => EdgeTarget::Missing,
        Some(pr) => match pr.state {
            PrState::Merged => EdgeTarget::Merged,
            PrState::Closed => EdgeTarget::Closed,
            PrState::Open if pr.selected => EdgeTarget::Listed,
            PrState::Open => EdgeTarget::NotListed,
        },
    }
}

fn build_units(
    facts: &FactsDocument,
    repos_by_name: &BTreeMap<&str, &RepoFacts>,
    prs_by_ref: &BTreeMap<PrRef, &PrFacts>,
) -> (BTreeMap<PrRef, Unit>, BTreeMap<PrRef, PrRef>) {
    let (stacked, unstacked): (Vec<&PrFacts>, Vec<&PrFacts>) = facts
        .pull_requests
        .iter()
        .filter(|pr| pr.selected && pr.state == PrState::Open)
        .partition(|pr| pr.stack.is_some());

    let stack_units = build_linked_stack_units(&stacked);
    let chain_units = build_unstacked_units(&unstacked, repos_by_name, prs_by_ref);

    let all_units: BTreeMap<PrRef, Unit> = stack_units
        .into_iter()
        .chain(chain_units)
        .map(|unit| (unit.unit.clone(), unit))
        .collect();

    let pr_to_unit: BTreeMap<PrRef, PrRef> = all_units
        .values()
        .flat_map(|unit| {
            unit.pull_requests
                .iter()
                .map(|pr_ref| (pr_ref.clone(), unit.unit.clone()))
        })
        .collect();

    (all_units, pr_to_unit)
}

fn build_linked_stack_units(stacked: &[&PrFacts]) -> Vec<Unit> {
    let groups: BTreeMap<(String, u64), Vec<&PrFacts>> =
        stacked.iter().fold(BTreeMap::new(), |mut acc, &pr| {
            if let Some(stack) = pr.stack {
                acc.entry((pr.repository.clone(), stack.id))
                    .or_default()
                    .push(pr);
            }
            acc
        });

    groups
        .into_iter()
        .filter_map(|((repository, stack_id), members)| {
            let ordered: BTreeMap<(u64, u64), PrRef> = members
                .into_iter()
                .map(|pr| ((pr.stack.map_or(0, |s| s.position), pr.number), pr.pr_ref()))
                .collect();
            let refs: Vec<PrRef> = ordered.into_values().collect();
            let bottom = refs.first()?.clone();
            Some(Unit {
                unit: bottom,
                kind: UnitKind::LinkedStack,
                repository,
                stack_id: Some(stack_id),
                pull_requests: refs,
                cut_at: None,
                below_cut: Vec::new(),
            })
        })
        .collect()
}

fn build_unstacked_units(
    unstacked: &[&PrFacts],
    repos_by_name: &BTreeMap<&str, &RepoFacts>,
    prs_by_ref: &BTreeMap<PrRef, &PrFacts>,
) -> Vec<Unit> {
    let parent_of: BTreeMap<PrRef, PrRef> = unstacked
        .iter()
        .filter_map(|pr| {
            let default_branch = repos_by_name
                .get(pr.repository.as_str())
                .map(|repo| repo.default_branch.as_str());
            if default_branch == Some(pr.base_branch.as_str()) {
                return None;
            }
            let parent = unstacked.iter().find(|other| {
                other.repository == pr.repository
                    && other.number != pr.number
                    && other.head_branch == pr.base_branch
            })?;
            Some((pr.pr_ref(), parent.pr_ref()))
        })
        .collect();

    let children_of: BTreeMap<PrRef, Vec<PrRef>> =
        parent_of
            .iter()
            .fold(BTreeMap::new(), |mut acc, (child, parent)| {
                acc.entry(parent.clone()).or_default().push(child.clone());
                acc
            });

    let all_unstacked: BTreeSet<PrRef> = unstacked.iter().map(|pr| pr.pr_ref()).collect();

    let chain_starts: Vec<&PrRef> = all_unstacked
        .iter()
        .filter(|pr_ref| match parent_of.get(*pr_ref) {
            None => true,
            Some(parent) => children_of.get(parent).is_some_and(|kids| kids.len() > 1),
        })
        .collect();

    let (chain_units, visited) = chain_starts.into_iter().fold(
        (Vec::new(), BTreeSet::new()),
        |(mut units, mut visited), start| {
            if visited.contains(start) {
                return (units, visited);
            }
            let chain: Vec<PrRef> = std::iter::successors(Some(start.clone()), |cursor| {
                let kids = children_of.get(cursor)?;
                (kids.len() == 1).then(|| kids[0].clone())
            })
            .scan(BTreeSet::new(), |seen_in_chain, item| {
                seen_in_chain.insert(item.clone()).then_some(item)
            })
            .collect();

            visited.extend(chain.iter().cloned());
            let kind = if chain.len() > 1 {
                UnitKind::Chain
            } else {
                UnitKind::Single
            };
            if let Some(bottom) = chain.first().cloned() {
                let repository = prs_by_ref
                    .get(&bottom)
                    .map_or_else(|| bottom.repository.clone(), |pr| pr.repository.clone());
                units.push(Unit {
                    unit: bottom,
                    kind,
                    repository,
                    stack_id: None,
                    pull_requests: chain,
                    cut_at: None,
                    below_cut: Vec::new(),
                });
            }
            (units, visited)
        },
    );

    // Remaining unvisited unstacked PRs (e.g. a pure cycle) become single
    // units so PR-level cycle detection catches and reports them cleanly.
    let cyclic_singles = all_unstacked
        .into_iter()
        .filter(|pr_ref| !visited.contains(pr_ref))
        .map(|pr_ref| Unit {
            unit: pr_ref.clone(),
            kind: UnitKind::Single,
            repository: pr_ref.repository.clone(),
            stack_id: None,
            pull_requests: vec![pr_ref],
            cut_at: None,
            below_cut: Vec::new(),
        });

    chain_units.into_iter().chain(cyclic_singles).collect()
}

fn validate_pr_acyclicity(
    prs_by_ref: &BTreeMap<PrRef, &PrFacts>,
    edges: &[Edge],
    units: &BTreeMap<PrRef, Unit>,
) -> Result<(), PlanError> {
    let open_prs: BTreeSet<PrRef> = prs_by_ref
        .iter()
        .filter(|(_, pr)| pr.state == PrState::Open)
        .map(|(pr_ref, _)| pr_ref.clone())
        .collect();

    let edge_pairs = edges
        .iter()
        .filter(|edge| open_prs.contains(&edge.pull_request) && open_prs.contains(&edge.depends_on))
        .map(|edge| (edge.pull_request.clone(), edge.depends_on.clone()));
    let unit_pairs = units.values().flat_map(|unit| {
        unit.pull_requests
            .windows(2)
            .map(|pair| (pair[1].clone(), pair[0].clone()))
    });

    let initial: BTreeMap<PrRef, BTreeSet<PrRef>> = open_prs
        .iter()
        .map(|pr_ref| (pr_ref.clone(), BTreeSet::new()))
        .collect();

    let deps = edge_pairs
        .chain(unit_pairs)
        .fold(initial, |mut acc, (from, to)| {
            if let Some(set) = acc.get_mut(&from) {
                set.insert(to);
            }
            acc
        });

    let _ = topo_sort_keys(&deps, "pull requests")?;
    Ok(())
}

/// Deterministic Kahn topological sort (`key` depends on every element in
/// `deps[key]`), breaking ties by `Ord`.
fn topo_sort_keys<K>(deps: &BTreeMap<K, BTreeSet<K>>, kind: &str) -> Result<Vec<K>, PlanError>
where
    K: Ord + Clone + std::fmt::Display,
{
    let dependents: BTreeMap<K, BTreeSet<K>> =
        deps.iter()
            .fold(BTreeMap::new(), |mut acc, (node, prereqs)| {
                for prereq in prereqs {
                    acc.entry(prereq.clone()).or_default().insert(node.clone());
                }
                acc
            });

    let initial_degree: BTreeMap<K, usize> = deps
        .iter()
        .map(|(node, prereqs)| (node.clone(), prereqs.len()))
        .collect();

    let initial_ready: BTreeSet<K> = initial_degree
        .iter()
        .filter_map(|(node, &deg)| (deg == 0).then_some(node.clone()))
        .collect();

    let (ordered, remaining_degree) = kahn_step(
        initial_degree,
        initial_ready,
        &dependents,
        Vec::with_capacity(deps.len()),
    );

    if ordered.len() != deps.len() {
        let cycle_nodes: Vec<String> = remaining_degree
            .iter()
            .filter_map(|(node, &deg)| (deg > 0).then_some(node.to_string()))
            .collect();
        return Err(PlanError::Cycle(format!(
            "{kind}: {}",
            cycle_nodes.join(", ")
        )));
    }

    Ok(ordered)
}

fn kahn_step<K>(
    mut in_degree: BTreeMap<K, usize>,
    mut ready: BTreeSet<K>,
    dependents: &BTreeMap<K, BTreeSet<K>>,
    mut ordered: Vec<K>,
) -> (Vec<K>, BTreeMap<K, usize>)
where
    K: Ord + Clone,
{
    while let Some(next) = ready.pop_first() {
        ordered.push(next.clone());
        if let Some(kids) = dependents.get(&next) {
            for kid in kids {
                if let Some(deg) = in_degree.get_mut(kid) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.insert(kid.clone());
                    }
                }
            }
        }
    }
    (ordered, in_degree)
}
