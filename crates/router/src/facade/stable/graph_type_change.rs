//! Data checks for changing a graph type in place (ADR 0146).
//!
//! The catalog checks that a changed declaration is a valid graph type; this module checks that
//! a graph's data allows the change before anything is written. A change is free (a new type, a
//! nullable property, a default, dropping `NOT NULL`), depends on the data (`NOT NULL` and
//! `INLINE` need a label with no live elements), or drops a declaration and leaves the values
//! as undeclared properties.

use gleaph_graph_kernel::entry::GraphId;
use leaph_gql::ast::{
    ElementTypeRef, GraphTypeAlteration, GraphTypeDefinition, GraphTypeElement, PropertyChange,
    PropertyDef,
};
use leaph_gql::validate::elements_named;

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
        GraphTypeAlteration::AlterProperty {
            change:
                PropertyChange::SetDefault(_)
                | PropertyChange::DropDefault
                | PropertyChange::DropNotNull,
            ..
        }
        | GraphTypeAlteration::AddElement(_)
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
        let (labels, live) = match named {
            GraphTypeElement::Node(node) => (
                node.label_set.as_ref(),
                live_vertices as fn(&RouterStore, GraphId, &str) -> u64,
            ),
            GraphTypeElement::Edge(edge) => (edge.label_set.as_ref(), live_edges as _),
        };
        for label in labels.into_iter().flat_map(|set| set.labels.iter()) {
            let count = live(store, graph_id, label);
            if count > 0 {
                return Err(RouterError::InvalidArgument(format!(
                    "property `{property}` cannot become NOT NULL or INLINE while label \
                     `{label}` has {count} live element(s); declare it nullable or empty the \
                     label first"
                )));
            }
        }
    }
    Ok(())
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
