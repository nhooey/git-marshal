//! Pure stack DAG model for single-commit pull request stacks.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Stable identifier for a layer within a stack plan.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LayerId(String);

impl LayerId {
    /// Creates a validated non-empty layer identifier.
    ///
    /// # Errors
    ///
    /// Returns [`StackError::EmptyLayerId`] when `raw` is empty or whitespace.
    pub fn new(raw: impl Into<String>) -> Result<Self, StackError> {
        let value = raw.into();
        if value.trim().is_empty() {
            return Err(StackError::EmptyLayerId);
        }
        Ok(Self(value))
    }

    /// Returns the underlying string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LayerId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Positive GitHub pull request number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PrNumber(u64);

impl PrNumber {
    /// Creates a validated non-zero pull request number.
    ///
    /// # Errors
    ///
    /// Returns [`StackError::InvalidPrNumber`] when `number` is zero.
    pub fn new(number: u64) -> Result<Self, StackError> {
        if number == 0 {
            return Err(StackError::InvalidPrNumber(number));
        }
        Ok(Self(number))
    }

    /// Returns the numeric pull request ID.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for PrNumber {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "#{}", self.0)
    }
}

/// One layer in a pull request stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layer {
    pub id: LayerId,
    pub branch: String,
    pub base_branch: String,
    pub parent: Option<LayerId>,
    pub pr_number: Option<PrNumber>,
    pub commit_oid: Option<String>,
    pub title: String,
}

/// Validation errors when constructing a [`StackGraph`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StackError {
    #[error("layer id must not be empty")]
    EmptyLayerId,
    #[error("pull request number must be positive, got {0}")]
    InvalidPrNumber(u64),
    #[error("duplicate layer id `{0}`")]
    DuplicateLayer(LayerId),
    #[error("duplicate branch `{0}` across stack layers")]
    DuplicateBranch(String),
    #[error("layer `{layer}` references unknown parent `{parent}`")]
    MissingParent { layer: LayerId, parent: LayerId },
    #[error("layer `{0}` cannot be its own parent")]
    SelfParent(LayerId),
    #[error("stack contains a cycle involving: {0}")]
    Cycle(String),
}

/// Validated, acyclic stack dependency graph with deterministic ordering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackGraph {
    layers: BTreeMap<LayerId, Layer>,
    children: BTreeMap<LayerId, BTreeSet<LayerId>>,
    order: Vec<LayerId>,
}

impl StackGraph {
    /// Constructs and validates a [`StackGraph`] from an unordered collection
    /// of layers.
    ///
    /// # Errors
    ///
    /// Returns a [`StackError`] if any layer ID or branch is duplicated, if a
    /// parent ID is unknown or self-referential, or if the parent links form a
    /// cycle.
    pub fn from_layers(input: impl IntoIterator<Item = Layer>) -> Result<Self, StackError> {
        let (layers, _branches) = input.into_iter().try_fold(
            (BTreeMap::new(), BTreeSet::new()),
            |(mut by_id, mut seen_branches), layer| {
                if by_id.contains_key(&layer.id) {
                    return Err(StackError::DuplicateLayer(layer.id));
                }
                if !seen_branches.insert(layer.branch.clone()) {
                    return Err(StackError::DuplicateBranch(layer.branch));
                }
                by_id.insert(layer.id.clone(), layer);
                Ok((by_id, seen_branches))
            },
        )?;

        let children = build_children_index(&layers)?;
        let order = topological_sort(&layers, &children)?;

        Ok(Self {
            layers,
            children,
            order,
        })
    }

    /// Returns the number of layers in the stack.
    #[must_use]
    pub fn len(&self) -> usize {
        self.layers.len()
    }

    /// Returns `true` if the stack has no layers.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }

    /// Looks up a layer by its identifier.
    #[must_use]
    pub fn get(&self, id: &LayerId) -> Option<&Layer> {
        self.layers.get(id)
    }

    /// Returns all layers in deterministic base-to-tip topological order.
    #[must_use]
    pub fn topological_order(&self) -> Vec<&Layer> {
        self.order
            .iter()
            .filter_map(|id| self.layers.get(id))
            .collect()
    }

    /// Returns direct children of `id` in deterministic order.
    #[must_use]
    pub fn children_of(&self, id: &LayerId) -> Vec<&Layer> {
        self.children
            .get(id)
            .into_iter()
            .flat_map(|set| set.iter())
            .filter_map(|child_id| self.layers.get(child_id))
            .collect()
    }

    /// Returns ancestors of `id`, ordered from root-most ancestor down to the
    /// direct parent.
    #[must_use]
    pub fn ancestors_of(&self, id: &LayerId) -> Vec<&Layer> {
        let reversed: Vec<&Layer> = std::iter::successors(
            self.layers
                .get(id)
                .and_then(|layer| layer.parent.as_ref())
                .and_then(|parent_id| self.layers.get(parent_id)),
            |current| {
                current
                    .parent
                    .as_ref()
                    .and_then(|parent_id| self.layers.get(parent_id))
            },
        )
        .collect();

        reversed.into_iter().rev().collect()
    }

    /// Returns all descendants of `id` in deterministic topological order.
    #[must_use]
    pub fn descendants_of(&self, id: &LayerId) -> Vec<&Layer> {
        let descendant_ids = collect_descendant_ids(&self.children, id);
        self.order
            .iter()
            .filter(|candidate| descendant_ids.contains(*candidate))
            .filter_map(|candidate| self.layers.get(candidate))
            .collect()
    }

    /// Returns `true` when `branch` is the base branch of at least one open
    /// layer in the stack.
    #[must_use]
    pub fn is_base_of_any_layer(&self, branch: &str) -> bool {
        self.layers
            .values()
            .any(|layer| layer.base_branch == branch)
    }
}

fn build_children_index(
    layers: &BTreeMap<LayerId, Layer>,
) -> Result<BTreeMap<LayerId, BTreeSet<LayerId>>, StackError> {
    layers.values().try_fold(
        BTreeMap::<LayerId, BTreeSet<LayerId>>::new(),
        |mut index, layer| {
            if let Some(parent_id) = &layer.parent {
                if parent_id == &layer.id {
                    return Err(StackError::SelfParent(layer.id.clone()));
                }
                if !layers.contains_key(parent_id) {
                    return Err(StackError::MissingParent {
                        layer: layer.id.clone(),
                        parent: parent_id.clone(),
                    });
                }
                index
                    .entry(parent_id.clone())
                    .or_default()
                    .insert(layer.id.clone());
            }
            Ok(index)
        },
    )
}

fn topological_sort(
    layers: &BTreeMap<LayerId, Layer>,
    children: &BTreeMap<LayerId, BTreeSet<LayerId>>,
) -> Result<Vec<LayerId>, StackError> {
    let mut in_degree: BTreeMap<LayerId, usize> = layers
        .iter()
        .map(|(id, layer)| (id.clone(), usize::from(layer.parent.is_some())))
        .collect();

    let mut ready: BTreeSet<LayerId> = in_degree
        .iter()
        .filter_map(|(id, &degree)| (degree == 0).then_some(id.clone()))
        .collect();

    let mut order = Vec::with_capacity(layers.len());

    while let Some(next_id) = ready.pop_first() {
        order.push(next_id.clone());
        if let Some(child_ids) = children.get(&next_id) {
            for child_id in child_ids {
                if let Some(degree) = in_degree.get_mut(child_id) {
                    *degree = degree.saturating_sub(1);
                    if *degree == 0 {
                        ready.insert(child_id.clone());
                    }
                }
            }
        }
    }

    if order.len() != layers.len() {
        let cycle_members: Vec<&str> = in_degree
            .iter()
            .filter_map(|(id, &degree)| (degree > 0).then_some(id.as_str()))
            .collect();
        return Err(StackError::Cycle(cycle_members.join(", ")));
    }

    Ok(order)
}

fn collect_descendant_ids(
    children: &BTreeMap<LayerId, BTreeSet<LayerId>>,
    root: &LayerId,
) -> BTreeSet<LayerId> {
    let direct: Vec<LayerId> = children
        .get(root)
        .into_iter()
        .flat_map(|set| set.iter().cloned())
        .collect();

    direct.into_iter().fold(BTreeSet::new(), |mut acc, child| {
        if acc.insert(child.clone()) {
            acc.extend(collect_descendant_ids(children, &child));
        }
        acc
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_layer(
        id: &str,
        branch: &str,
        base_branch: &str,
        parent: Option<&str>,
    ) -> Result<Layer, StackError> {
        Ok(Layer {
            id: LayerId::new(id)?,
            branch: branch.to_owned(),
            base_branch: base_branch.to_owned(),
            parent: parent.map(LayerId::new).transpose()?,
            pr_number: None,
            commit_oid: None,
            title: format!("Layer {id}"),
        })
    }

    #[test]
    fn orders_layers_topologically_and_finds_ancestors_and_descendants() -> Result<(), StackError> {
        let l3 = make_layer("c-tip", "feat/tip", "feat/mid", Some("b-mid"))?;
        let l1 = make_layer("a-base", "feat/base", "master", None)?;
        let l2 = make_layer("b-mid", "feat/mid", "feat/base", Some("a-base"))?;

        let graph = StackGraph::from_layers([l3, l1, l2])?;
        let ordered_ids: Vec<&str> = graph
            .topological_order()
            .into_iter()
            .map(|layer| layer.id.as_str())
            .collect();
        assert_eq!(ordered_ids, vec!["a-base", "b-mid", "c-tip"]);

        let tip_id = LayerId::new("c-tip")?;
        let ancestor_ids: Vec<&str> = graph
            .ancestors_of(&tip_id)
            .into_iter()
            .map(|layer| layer.id.as_str())
            .collect();
        assert_eq!(ancestor_ids, vec!["a-base", "b-mid"]);

        let base_id = LayerId::new("a-base")?;
        let descendant_ids: Vec<&str> = graph
            .descendants_of(&base_id)
            .into_iter()
            .map(|layer| layer.id.as_str())
            .collect();
        assert_eq!(descendant_ids, vec!["b-mid", "c-tip"]);

        assert!(graph.is_base_of_any_layer("feat/base"));
        assert!(!graph.is_base_of_any_layer("feat/tip"));
        Ok(())
    }

    #[test]
    fn rejects_cycles_and_missing_parents() -> Result<(), StackError> {
        let a = make_layer("a", "branch-a", "branch-b", Some("b"))?;
        let b = make_layer("b", "branch-b", "branch-a", Some("a"))?;
        assert!(matches!(
            StackGraph::from_layers([a, b]),
            Err(StackError::Cycle(_))
        ));

        let orphan = make_layer("orphan", "branch-o", "missing", Some("nope"))?;
        assert!(matches!(
            StackGraph::from_layers([orphan]),
            Err(StackError::MissingParent { .. })
        ));
        Ok(())
    }
}
