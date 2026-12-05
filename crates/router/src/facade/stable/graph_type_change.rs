//! Data checks for changing a graph type in place (ADR 0146).
//!
//! The catalog checks that a changed declaration is a valid graph type; this module checks that
//! a graph's data allows the change before anything is written. A change is free (a new type, a
//! nullable property, a default, dropping `NOT NULL`), depends on the data (`NOT NULL` and
//! `INLINE` need a label with no live elements), or drops a declaration and leaves the values
//! as undeclared properties.

use std::collections::BTreeSet;

use gleaph_graph_kernel::entry::{GraphId, PropertyId, VertexLabelId};
use leaph_gql::Value;
use leaph_gql::ast::{
    ElementTypeRef, Expr, ExprKind, GraphTypeAlteration, GraphTypeDefinition, GraphTypeElement,
    PropertyChange, PropertyDef, UnaryOp,
};
use leaph_gql::validate::elements_named;

use super::default_fills::{self, DefaultFillJob, DefaultFillStage};
use crate::facade::store::RouterStore;
use crate::state::RouterError;

/// Refuses `alterations` of `before` when `graph_id`'s data does not allow them, and returns the
/// definition they lead to.
pub(crate) fn check_graph_allows(
    store: &RouterStore,
    graph_id: GraphId,
    before: &GraphTypeDefinition,
    alterations: &[GraphTypeAlteration],
) -> Result<GraphTypeDefinition, RouterError> {
    let mut current = before.clone();
    for alteration in alterations {
        check_one(store, graph_id, &current, alteration)?;
        current = leaph_gql::validate::alter_graph_type(&current, std::slice::from_ref(alteration))
            .map_err(|error| RouterError::InvalidArgument(error.to_string()))?;
    }
    refuse_node_inline(&current)?;
    RouterStore::preflight_graph_type_vocabulary(graph_id, &current)?;
    super::graph_type_catalog::reject_changed_policies_with_live_edges(
        store, graph_id, before, &current,
    )?;
    Ok(current)
}

/// Refuses an `INLINE` node property: Gleaph has no storage for inline vertex values yet (the
/// per-label fixed-width columns of the SQL/PGQ design), so the declaration would promise a
/// layout nothing keeps.
pub(crate) fn refuse_node_inline(definition: &GraphTypeDefinition) -> Result<(), RouterError> {
    for element in &definition.elements {
        let GraphTypeElement::Node(node) = element else {
            continue;
        };
        if let Some(property) = node.properties.iter().find(|property| property.inline) {
            return Err(RouterError::InvalidArgument(format!(
                "node property `{}` is declared INLINE, which Gleaph does not store yet",
                property.name
            )));
        }
    }
    Ok(())
}

fn check_one(
    store: &RouterStore,
    graph_id: GraphId,
    current: &GraphTypeDefinition,
    alteration: &GraphTypeAlteration,
) -> Result<(), RouterError> {
    match alteration {
        GraphTypeAlteration::AddProperty { element, property } => {
            if needs_empty_label(property) {
                refuse_live_elements(store, graph_id, current, element, &property.name)?;
            }
            Ok(())
        }
        GraphTypeAlteration::AlterProperty {
            element,
            property,
            change: PropertyChange::SetNotNull,
        } => refuse_live_elements(store, graph_id, current, element, property),
        // Declaring a label that already has elements (an open graph's first `CREATE TABLE`)
        // holds them to the new type's NOT NULL and INLINE properties.
        GraphTypeAlteration::AddElement(element) => {
            let (labels, properties) = match element {
                GraphTypeElement::Node(node) => (node.label_set.as_ref(), &node.properties),
                GraphTypeElement::Edge(edge) => (edge.label_set.as_ref(), &edge.properties),
            };
            let Some(property) = properties
                .iter()
                .find(|property| needs_empty_label(property))
            else {
                return Ok(());
            };
            let live = live_count(element);
            for label in labels.into_iter().flat_map(|set| set.labels.iter()) {
                refuse_live_label(live(store, graph_id, label), label, &property.name)?;
            }
            Ok(())
        }
        GraphTypeAlteration::AlterProperty {
            change:
                PropertyChange::SetDefault(_)
                | PropertyChange::DropDefault
                | PropertyChange::DropNotNull,
            ..
        }
        | GraphTypeAlteration::DropElement(_)
        | GraphTypeAlteration::DropProperty { .. } => Ok(()),
    }
}

/// A new property every existing element would have to satisfy: `NOT NULL` (old elements have
/// no value) or `INLINE` (old elements have no slot for it).
const fn needs_empty_label(property: &PropertyDef) -> bool {
    property.not_null || property.inline
}

fn refuse_live_elements(
    store: &RouterStore,
    graph_id: GraphId,
    current: &GraphTypeDefinition,
    element: &ElementTypeRef,
    property: &str,
) -> Result<(), RouterError> {
    for named in elements_named(current, element) {
        let labels = match named {
            GraphTypeElement::Node(node) => node.label_set.as_ref(),
            GraphTypeElement::Edge(edge) => edge.label_set.as_ref(),
        };
        let live = live_count(named);
        for label in labels.into_iter().flat_map(|set| set.labels.iter()) {
            refuse_live_label(live(store, graph_id, label), label, property)?;
        }
    }
    Ok(())
}

/// How to count the live elements of a label of `element`'s kind.
fn live_count(element: &GraphTypeElement) -> fn(&RouterStore, GraphId, &str) -> u64 {
    match element {
        GraphTypeElement::Node(_) => live_vertices,
        GraphTypeElement::Edge(_) => live_edges,
    }
}

fn refuse_live_label(count: u64, label: &str, property: &str) -> Result<(), RouterError> {
    if count == 0 {
        return Ok(());
    }
    Err(RouterError::InvalidArgument(format!(
        "property `{property}` cannot be NOT NULL or INLINE while label `{label}` has {count} live \
         element(s); declare it nullable or empty the label first"
    )))
}

fn live_vertices(store: &RouterStore, graph_id: GraphId, label: &str) -> u64 {
    store
        .lookup_vertex_label_id(graph_id, label)
        .map_or(0, |id| store.vertex_label_stats(graph_id, id).live_count)
}

fn live_edges(store: &RouterStore, graph_id: GraphId, label: &str) -> u64 {
    store
        .lookup_edge_label_id(graph_id, label)
        .map_or(0, |id| store.edge_label_stats(graph_id, id).live_count)
}

/// What committing a type change asks of the default fills (ADR 0149).
#[derive(Debug, Default)]
pub(crate) struct FillChanges {
    /// Declarations whose fills stop: the property or its label left the type.
    stop: Vec<Declared>,
    /// New declarations with a default on a label that has vertices, with the default as
    /// `Value` binary bytes.
    start: Vec<(Declared, Vec<u8>)>,
}

/// One property declared on one node label of one graph.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Declared {
    graph_id: GraphId,
    label: String,
    property: String,
}

impl FillChanges {
    /// Records the fills that changing `graph_id`'s type from `before` to `after` starts and
    /// stops. A node property newly declared with a default on a label that has live vertices
    /// starts a fill of those vertices; the default must then be a literal, and the label the
    /// node type's only one. An edge property newly declared with a default is refused while the
    /// label has live edges. A declaration that leaves the type stops its fills, including one
    /// this block started.
    pub(crate) fn plan(
        &mut self,
        store: &RouterStore,
        graph_id: GraphId,
        before: &GraphTypeDefinition,
        after: &GraphTypeDefinition,
    ) -> Result<(), RouterError> {
        let had = declared_node_properties(before);
        let has = declared_node_properties(after);
        for (label, property) in had.difference(&has) {
            let gone = Declared {
                graph_id,
                label: label.clone(),
                property: property.clone(),
            };
            self.start.retain(|(started, _)| *started != gone);
            self.stop.push(gone);
        }
        for element in &after.elements {
            match element {
                GraphTypeElement::Node(node) => {
                    let labels: Vec<&String> = node
                        .label_set
                        .iter()
                        .flat_map(|set| set.labels.iter())
                        .collect();
                    for property in &node.properties {
                        let Some(default) = &property.default_value else {
                            continue;
                        };
                        let new_on: Vec<&String> = labels
                            .iter()
                            .copied()
                            .filter(|label| {
                                !had.contains(&((*label).clone(), property.name.clone()))
                                    && live_vertices(store, graph_id, label) > 0
                            })
                            .collect();
                        if new_on.is_empty() {
                            continue;
                        }
                        let [label] = labels.as_slice() else {
                            return Err(refuse_fill(
                                &property.name,
                                new_on[0],
                                "its node type has more than one label",
                            ));
                        };
                        let value = literal(default)
                            .ok_or_else(|| {
                                refuse_fill(&property.name, label, "its default is not a literal")
                            })?
                            .to_binary_bytes()
                            .map_err(|error| {
                                RouterError::InvalidArgument(format!(
                                    "default of `{}` does not encode: {error}",
                                    property.name
                                ))
                            })?;
                        self.start.push((
                            Declared {
                                graph_id,
                                label: (*label).clone(),
                                property: property.name.clone(),
                            },
                            value,
                        ));
                    }
                }
                GraphTypeElement::Edge(edge) => {
                    let had_edge = declared_edge_properties(before);
                    for property in edge.properties.iter().filter(|p| p.default_value.is_some()) {
                        for label in edge.label_set.iter().flat_map(|set| set.labels.iter()) {
                            if !had_edge.contains(&(label.clone(), property.name.clone()))
                                && live_edges(store, graph_id, label) > 0
                            {
                                return Err(refuse_fill(
                                    &property.name,
                                    label,
                                    "existing edges cannot take a default yet",
                                ));
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Stops and enqueues the planned fills once the catalog has committed, with the graph's
    /// shards as they are now. The commit interned every label and property it declares, so a
    /// name that does not resolve has no vertices to fill.
    pub(crate) fn commit(self, store: &RouterStore) {
        for gone in &self.stop {
            if let Some((label, property)) = resolve(store, gone) {
                default_fills::abort(gone.graph_id, label, property);
            }
        }
        let changed = !self.stop.is_empty() || !self.start.is_empty();
        for (declared, value) in self.start {
            let Some((label, property)) = resolve(store, &declared) else {
                continue;
            };
            let Ok(shards) = super::graph_catalog::list_shards_for_graph_id(declared.graph_id)
            else {
                continue;
            };
            default_fills::enqueue(DefaultFillJob {
                graph_id: declared.graph_id,
                label,
                property,
                value,
                stage: DefaultFillStage::Filling,
                pending: shards
                    .into_iter()
                    .map(|shard| shard.graph_canister)
                    .collect(),
            });
        }
        if changed {
            crate::recovery::arm_if_needed();
        }
    }
}

fn resolve(store: &RouterStore, declared: &Declared) -> Option<(VertexLabelId, PropertyId)> {
    let label = store
        .lookup_vertex_label_id(declared.graph_id, &declared.label)
        .ok()?;
    let property = store
        .lookup_property_id(declared.graph_id, &declared.property)
        .ok()?;
    Some((label, property))
}

fn refuse_fill(property: &str, label: &str, why: &str) -> RouterError {
    RouterError::InvalidArgument(format!(
        "property `{property}` cannot get a default for the existing elements of label \
         `{label}`: {why}"
    ))
}

/// The value of a literal default: a literal, possibly parenthesized or negated.
fn literal(expr: &Expr) -> Option<Value> {
    match &expr.kind {
        ExprKind::Literal(value) => Some(value.clone()),
        ExprKind::Paren(inner) => literal(inner),
        ExprKind::UnaryOp {
            op: UnaryOp::Neg,
            expr,
        } => match literal(expr)? {
            Value::Int64(value) => value.checked_neg().map(Value::Int64),
            Value::Float64(value) => Some(Value::Float64(-value)),
            _ => None,
        },
        _ => None,
    }
}

/// Every (label, property) a node type of `definition` declares.
fn declared_node_properties(definition: &GraphTypeDefinition) -> BTreeSet<(String, String)> {
    let mut declared = BTreeSet::new();
    for element in &definition.elements {
        if let GraphTypeElement::Node(node) = element {
            for label in node.label_set.iter().flat_map(|set| set.labels.iter()) {
                for property in &node.properties {
                    declared.insert((label.clone(), property.name.clone()));
                }
            }
        }
    }
    declared
}

/// Every (label, property) an edge type of `definition` declares.
fn declared_edge_properties(definition: &GraphTypeDefinition) -> BTreeSet<(String, String)> {
    let mut declared = BTreeSet::new();
    for element in &definition.elements {
        if let GraphTypeElement::Edge(edge) = element {
            for label in edge.label_set.iter().flat_map(|set| set.labels.iter()) {
                for property in &edge.properties {
                    declared.insert((label.clone(), property.name.clone()));
                }
            }
        }
    }
    declared
}
