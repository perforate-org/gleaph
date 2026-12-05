//! GQL graph type catalog on router stable memory (ADR 0013).

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use gleaph_graph_catalog::{CatalogError, GraphNameLookup, object_name_key};
use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::plan_exec::EdgeOrderingPolicy;
use leaph_gql::ast::{
    AlteredType, GraphTypeDefinition, GraphTypeElement, GraphTypeSpec, Statement, StatementBlock,
};
use leaph_gql::type_check::{GraphTypePropertySchema, NoSchema, PropertySchema};
use leaph_gql::validate::SessionGraphSeed;

use super::ROUTER_GQL_GRAPH_CATALOG;
use super::ROUTER_GRAPH_TYPE_CATALOG;
use super::graph_catalog::lookup_graph_id;
use super::graph_type_change::FillChanges;
use super::graph_type_name_catalog::RouterGraphTypeLookup;
use crate::facade::store::RouterStore;
use crate::state::RouterError;

struct RouterGraphNameLookup;

impl GraphNameLookup for RouterGraphNameLookup {
    fn lookup_graph_id(&self, graph_name: &str) -> Option<GraphId> {
        lookup_graph_id(graph_name)
    }
}

pub(crate) fn catalog_error_to_router(err: CatalogError) -> RouterError {
    match err {
        CatalogError::GraphTypeExists(name) => RouterError::Conflict(name),
        CatalogError::GraphTypeNotFound(name) => RouterError::NotFound(name),
        CatalogError::GraphNotRegistered(name) => {
            RouterError::NotFound(format!("graph `{name}` is not registered"))
        }
        CatalogError::Unsupported(msg) => RouterError::InvalidArgument(msg),
        CatalogError::InvalidDefinition(msg) => RouterError::InvalidArgument(msg),
        CatalogError::IdExhausted(kind) => RouterError::IdExhausted(kind),
    }
}

pub(crate) fn block_has_catalog_ddl(block: &StatementBlock) -> bool {
    block.iter_statements().any(is_catalog_ddl_statement)
}

pub(crate) fn block_is_catalog_ddl_only(block: &StatementBlock) -> bool {
    block.iter_statements().all(is_catalog_ddl_statement)
}

fn is_catalog_ddl_statement(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::CreateGraphType(_)
            | Statement::CreateGraph(_)
            | Statement::DropGraphType(_)
            | Statement::DropGraph(_)
            | Statement::AlterGraphType(_)
    )
}

pub(crate) fn apply_catalog_statement_block(
    block: &StatementBlock,
    source: &str,
) -> Result<(), RouterError> {
    for stmt in block.iter_statements() {
        match stmt {
            Statement::CreateGraph(create) => {
                if let Some(GraphTypeSpec::Inline(definition)) = &create.graph_type {
                    validate_inline_graph_type_schemas(definition)?;
                    validate_edge_ordering_policies(definition)?;
                }
            }
            Statement::CreateGraphType(create) => {
                // A `LIKE` / `COPY OF` source has no definition to validate; the catalog rejects it.
                if let Some(definition) = create.nested_definition() {
                    validate_inline_graph_type_schemas(definition)?;
                    validate_edge_ordering_policies(definition)?;
                }
            }
            _ => {}
        }
    }
    enforce_policy_change_restrictions(block)?;
    let (altered_graphs, fills) = preflight_alter_graph_types(block)?;
    ROUTER_GRAPH_TYPE_CATALOG.with_borrow_mut(|type_catalog| {
        ROUTER_GQL_GRAPH_CATALOG.with_borrow_mut(|catalog| {
            let mut type_lookup = RouterGraphTypeLookup::new(type_catalog);
            catalog
                .apply_statement_block(block, source, &RouterGraphNameLookup, &mut type_lookup)
                .map_err(catalog_error_to_router)?;
            for stmt in block.iter_statements() {
                if let Statement::CreateGraph(create) = stmt {
                    let graph_name = object_name_key(&create.name);
                    if let Some(graph_id) = lookup_graph_id(&graph_name)
                        && let Some(definition) = catalog
                            .graph_type_definition_for_graph_id(graph_id)
                            .map_err(catalog_error_to_router)?
                    {
                        RouterStore::commit_intern_graph_type_vocabulary(graph_id, &definition)?;
                    }
                }
            }
            for graph_id in altered_graphs {
                if let Some(definition) = catalog
                    .graph_type_definition_for_graph_id(graph_id)
                    .map_err(catalog_error_to_router)?
                {
                    RouterStore::commit_intern_graph_type_vocabulary(graph_id, &definition)?;
                }
            }
            Ok(())
        })
    })?;
    fills.commit(&RouterStore::new());
    schema_changed();
    Ok(())
}

/// Drops every plan derived from the catalog as it was, so prepared operations and lowered
/// plans rebuild from their source against the changed types. Per-ingress plan caches never
/// outlive a catalog change, so they need nothing.
fn schema_changed() {
    crate::prepared::invalidate_all_prepared_caches();
    crate::policy_pushdown::invalidate_lowered_plan_cache();
}

/// Checks every `ALTER GRAPH TYPE` and `ALTER GRAPH` in `block`, in order, against the data of
/// each graph whose type changes, before the catalog changes; returns those graphs and the
/// default fills the change starts and stops (ADR 0149). A type or graph created earlier in the
/// same block is not yet in the catalog, so altering it there is refused.
pub(crate) fn preflight_alter_graph_types(
    block: &StatementBlock,
) -> Result<(Vec<GraphId>, FillChanges), RouterError> {
    let store = RouterStore::new();
    let mut altered: BTreeMap<AlteredKey, GraphTypeDefinition> = BTreeMap::new();
    let mut graphs = Vec::new();
    let mut fills = FillChanges::default();
    for stmt in block.iter_statements() {
        let Statement::AlterGraphType(alter) = stmt else {
            continue;
        };
        let (key, bound) = altered_target(&alter.target)?;
        let before = match altered.remove(&key) {
            Some(definition) => definition,
            None => current_definition(key, &alter.target)?,
        };
        let after = leaph_gql::validate::alter_graph_type(&before, &alter.alterations)
            .map_err(|error| RouterError::InvalidArgument(error.to_string()))?;
        super::graph_type_change::refuse_node_inline(&after)?;
        validate_inline_graph_type_schemas(&after)?;
        validate_edge_ordering_policies(&after)?;
        for graph_id in &bound {
            RouterStore::preflight_graph_type_vocabulary(*graph_id, &after)?;
            super::graph_type_change::check_graph_allows(
                &store,
                *graph_id,
                &before,
                &alter.alterations,
            )?;
            fills.plan(&store, *graph_id, &before, &after)?;
        }
        altered.insert(key, after);
        graphs.extend(bound);
    }
    Ok((graphs, fills))
}

/// The type an `ALTER` changes: a named type, or one graph's own.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AlteredKey {
    Named(gleaph_graph_kernel::entry::GraphTypeId),
    OfGraph(GraphId),
}

/// The key of the type `target` changes, and the graphs that see the change.
fn altered_target(target: &AlteredType) -> Result<(AlteredKey, Vec<GraphId>), RouterError> {
    let name = object_name_key(target.name());
    match target {
        AlteredType::Named(_) => {
            let type_id = ROUTER_GRAPH_TYPE_CATALOG
                .with_borrow(|catalog| catalog.get_id(&name))
                .ok_or_else(|| RouterError::NotFound(format!("graph type `{name}`")))?;
            let bound = ROUTER_GQL_GRAPH_CATALOG
                .with_borrow(|catalog| catalog.graphs_bound_to_type(type_id));
            Ok((AlteredKey::Named(type_id), bound))
        }
        AlteredType::OfGraph(_) => {
            let graph_id = lookup_graph_id(&name).ok_or_else(|| {
                RouterError::NotFound(format!("graph `{name}` is not registered"))
            })?;
            Ok((AlteredKey::OfGraph(graph_id), vec![graph_id]))
        }
    }
}

/// The stored type `key` names; a graph without a type of its own starts from an empty one.
fn current_definition(
    key: AlteredKey,
    target: &AlteredType,
) -> Result<GraphTypeDefinition, RouterError> {
    match key {
        AlteredKey::Named(type_id) => parsed_graph_type_definition_for_type_id(type_id)?
            .ok_or_else(|| {
                RouterError::NotFound(format!("graph type `{}`", object_name_key(target.name())))
            }),
        AlteredKey::OfGraph(graph_id) => Ok(parsed_graph_type_definition_for_graph_id(graph_id)?
            .unwrap_or(GraphTypeDefinition {
                span: leaph_gql::token::Span::DUMMY,
                elements: Vec::new(),
            })),
    }
}

/// Validates the per-label ordering policy declarations of a Graph Type definition
/// (ADR 0052): every `ORDER BY` key must be `INSERTION`, and a runtime label
/// declared by multiple edge elements must not carry conflicting policies. Runs
/// before any catalog mutation so an invalid definition fails closed without
/// partial state.
pub(crate) fn validate_edge_ordering_policies(
    definition: &GraphTypeDefinition,
) -> Result<(), RouterError> {
    let mut declared: BTreeMap<&str, Option<&str>> = BTreeMap::new();
    for element in &definition.elements {
        let GraphTypeElement::Edge(edge) = element else {
            continue;
        };
        let Some(label_set) = edge.label_set.as_ref() else {
            if edge.storage_order.is_some() {
                return Err(RouterError::InvalidArgument(
                    "edge ORDER BY clause requires LABEL(S) in the same declaration".into(),
                ));
            }
            continue;
        };
        let key = edge
            .storage_order
            .as_ref()
            .map(|clause| clause.key.as_str());
        for label in &label_set.labels {
            if let Some(prev) = declared.insert(label.as_str(), key)
                && prev != key
            {
                return Err(RouterError::InvalidArgument(format!(
                    "edge label '{label}' is declared with conflicting ORDER BY policies"
                )));
            }
            if let Some(k) = key
                && k != "INSERTION"
            {
                return Err(RouterError::InvalidArgument(format!(
                    "edge label '{label}' declares unsupported ORDER BY key '{k}'"
                )));
            }
        }
    }
    Ok(())
}

/// Resolves the ordering policy declared for `edge_label_name` inside
/// `definition` (ADR 0052). Returns `None` for undeclared labels;
/// unsupported `ORDER BY` keys and conflicting per-label declarations fail
/// closed. Shared by [`crate::facade::store::RouterStore::lookup_edge_ordering_policy`]
/// and the DDL-time policy-change check.
pub(crate) fn edge_ordering_policy_in_definition(
    definition: &GraphTypeDefinition,
    edge_label_name: &str,
) -> Result<Option<EdgeOrderingPolicy>, RouterError> {
    let mut found: Option<EdgeOrderingPolicy> = None;
    for element in &definition.elements {
        let GraphTypeElement::Edge(edge) = element else {
            continue;
        };
        let Some(label_set) = edge.label_set.as_ref() else {
            continue;
        };
        if !label_set
            .labels
            .iter()
            .any(|label| label == edge_label_name)
        {
            continue;
        }
        let policy = match edge
            .storage_order
            .as_ref()
            .map(|clause| clause.key.as_str())
        {
            Some("INSERTION") => EdgeOrderingPolicy::Insertion,
            Some(other) => {
                return Err(RouterError::InvalidArgument(format!(
                    "edge label '{edge_label_name}' declares unsupported ORDER BY key '{other}'"
                )));
            }
            None => EdgeOrderingPolicy::Unordered,
        };
        if let Some(prev) = found
            && prev != policy
        {
            return Err(RouterError::InvalidArgument(format!(
                "edge label '{edge_label_name}' is declared with conflicting ORDER BY policies"
            )));
        }
        found = Some(policy);
    }
    Ok(found)
}

/// ADR 0052: rejects a per-label ordering-policy change when the label has
/// live edges (aggregated `ROUTER_EDGE_LABEL_STATS` `live_count` > 0).
/// ADR 0034: rejects a conflicting inline-schema re-declaration — a
/// `CREATE GRAPH TYPE IF NOT EXISTS` / `OR REPLACE` (or a graph-level re-binding)
/// whose named inline schema differs from the stored record returns `Conflict`
/// instead of being silently skipped by the catalog's idempotent no-op. Runs
/// before any catalog mutation so the DDL fails closed without partial state.
///
/// The label-stats projection is Telemetry-class event-sourced state, so a
/// projection-lag window fails open in the initial implementation.
fn enforce_policy_change_restrictions(block: &StatementBlock) -> Result<(), RouterError> {
    let store = RouterStore::new();
    for stmt in block.iter_statements() {
        match stmt {
            Statement::CreateGraph(create) => {
                // A plain re-declaration of an existing graph name reaches the catalog
                // and fails with `GraphExists`; only the idempotent spellings reach the
                // silent-skip path and therefore need the stored-schema comparison.
                if !(create.if_not_exists || create.or_replace) {
                    continue;
                }
                let Some(GraphTypeSpec::Inline(new_definition)) = &create.graph_type else {
                    continue;
                };
                let graph_name = object_name_key(&create.name);
                let Some(graph_id) = lookup_graph_id(&graph_name) else {
                    continue;
                };
                let Some(old_definition) = parsed_graph_type_definition_for_graph_id(graph_id)?
                else {
                    continue;
                };
                RouterStore::preflight_graph_type_vocabulary(graph_id, new_definition)?;
                reject_changed_policies_with_live_edges(
                    &store,
                    graph_id,
                    &old_definition,
                    new_definition,
                )?;
            }
            Statement::CreateGraphType(create) => {
                if !(create.if_not_exists || create.or_replace) {
                    continue;
                }
                let type_name = object_name_key(&create.name);
                let Some(type_id) =
                    ROUTER_GRAPH_TYPE_CATALOG.with_borrow(|catalog| catalog.get_id(&type_name))
                else {
                    continue;
                };
                let graph_ids = ROUTER_GQL_GRAPH_CATALOG
                    .with_borrow(|catalog| catalog.graphs_bound_to_type(type_id));
                let Some(definition) = create.nested_definition() else {
                    continue;
                };
                for graph_id in graph_ids {
                    let Some(old_definition) = parsed_graph_type_definition_for_graph_id(graph_id)?
                    else {
                        continue;
                    };
                    RouterStore::preflight_graph_type_vocabulary(graph_id, definition)?;
                    if create.or_replace {
                        reject_changed_policies_with_live_edges(
                            &store,
                            graph_id,
                            &old_definition,
                            definition,
                        )?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn reject_changed_policies_with_live_edges(
    store: &RouterStore,
    graph_id: GraphId,
    old_definition: &GraphTypeDefinition,
    new_definition: &GraphTypeDefinition,
) -> Result<(), RouterError> {
    let mut labels: BTreeSet<&str> = BTreeSet::new();
    collect_edge_labels(old_definition, &mut labels);
    collect_edge_labels(new_definition, &mut labels);
    for label in labels {
        let old = edge_ordering_policy_in_definition(old_definition, label)?
            .unwrap_or(EdgeOrderingPolicy::Unordered);
        let new = edge_ordering_policy_in_definition(new_definition, label)?
            .unwrap_or(EdgeOrderingPolicy::Unordered);
        if old == new {
            continue;
        }
        // A label that was never interned for the graph cannot have live edges;
        // only interned labels reach the live-count check.
        let Ok(label_id) = store.lookup_edge_label_id(graph_id, label) else {
            continue;
        };
        let live_count = store.edge_label_stats(graph_id, label_id).live_count;
        if live_count > 0 {
            return Err(RouterError::InvalidArgument(format!(
                "edge label '{label}' changes its ORDER BY policy while it has {live_count} live edge(s); drop the edges first or keep the declared policy (ADR 0052)"
            )));
        }
    }
    Ok(())
}

fn collect_edge_labels<'a>(definition: &'a GraphTypeDefinition, out: &mut BTreeSet<&'a str>) {
    for element in &definition.elements {
        let GraphTypeElement::Edge(edge) = element else {
            continue;
        };
        let Some(label_set) = edge.label_set.as_ref() else {
            continue;
        };
        out.extend(label_set.labels.iter().map(String::as_str));
    }
}

/// Returns the parsed Graph Type definition bound to the graph, if any.
/// Parsed definitions are heap caches rebuilt from source strings (ADR 0013);
/// this is derived state and never a second source of truth.
pub(crate) fn parsed_graph_type_definition_for_graph_id(
    graph_id: GraphId,
) -> Result<Option<GraphTypeDefinition>, RouterError> {
    ROUTER_GQL_GRAPH_CATALOG.with_borrow(|catalog| {
        catalog
            .graph_type_definition_for_graph_id(graph_id)
            .map_err(catalog_error_to_router)
    })
}

/// Returns the canonical named graph-type definition for a stable type id. This read-only helper
/// is used by migration preflight before a `CREATE GRAPH ... TYPED` binding is inserted.
pub(crate) fn parsed_graph_type_definition_for_type_id(
    type_id: gleaph_graph_kernel::entry::GraphTypeId,
) -> Result<Option<GraphTypeDefinition>, RouterError> {
    ROUTER_GQL_GRAPH_CATALOG.with_borrow(|catalog| {
        catalog
            .graph_type_definition_for_type_id(type_id)
            .map_err(catalog_error_to_router)
    })
}

fn validate_inline_graph_type_schemas(definition: &GraphTypeDefinition) -> Result<(), RouterError> {
    super::graph_type_change::refuse_node_inline(definition)?;
    for element in &definition.elements {
        let GraphTypeElement::Edge(edge) = element else {
            continue;
        };
        let count = edge
            .properties
            .iter()
            .filter(|property| property.inline)
            .count();
        if count > 1 {
            return Err(RouterError::InvalidArgument(format!(
                "edge type `{}` declares more than one INLINE property",
                edge.name.as_deref().unwrap_or("<unnamed>")
            )));
        }
    }
    Ok(())
}

pub(crate) fn try_property_schema_for_graph_id(
    graph_id: GraphId,
) -> Result<Option<GraphTypePropertySchema>, RouterError> {
    ROUTER_GQL_GRAPH_CATALOG.with_borrow(|catalog| {
        catalog
            .try_property_schema_for_graph_id(graph_id)
            .map_err(catalog_error_to_router)
    })
}

/// Rebuild parsed graph-type definitions into heap caches after upgrade.
pub(crate) fn rebuild_caches_after_upgrade() {
    ROUTER_GQL_GRAPH_CATALOG.with_borrow(|catalog| {
        catalog.rebuild_caches_after_upgrade();
    });
}

/// Resolve the [`PropertySchema`] passed to the planner for one logical graph.
pub(crate) fn property_schema_for_planning<'a>(
    graph_id: GraphId,
    open: &'a NoSchema,
    typed: &'a mut Option<GraphTypePropertySchema>,
) -> Result<&'a dyn PropertySchema, RouterError> {
    *typed = try_property_schema_for_graph_id(graph_id)?;
    Ok(if let Some(schema) = typed {
        schema as &dyn PropertySchema
    } else {
        open as &dyn PropertySchema
    })
}

/// Schema-aware validation for the defocused ingress block (ADR 0013).
pub(crate) fn validate_block_schema_for_graph(
    block: &StatementBlock,
    seed: &SessionGraphSeed,
    graph_id: GraphId,
) -> Result<(), RouterError> {
    let open = NoSchema;
    let mut typed = None;
    let schema = property_schema_for_planning(graph_id, &open, &mut typed)?;
    leaph_gql::validate::validate_block_schema_with_seed(block, Some(seed), schema)
        .map_err(|e| RouterError::InvalidArgument(e.to_string()))
}
