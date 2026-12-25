use super::error::PlanMutationError;
use super::expr_evaluator::{MutationPropertyExprEvaluation, MutationPropertyExprEvaluator};
use super::gleaph_finalize;
use crate::declared_numbers::{keep_edge_values, keep_vertex_values};
use crate::edge_inline_property_scalar_codec::encode_edge_inline_property_scalar;
#[cfg(test)]
use crate::facade::GraphStoreError;
use crate::facade::mutation_executor::{GraphMutationExecutor, insert_vertex_with_async};
#[cfg(test)]
use crate::facade::topology::CounterpartLookupError;
use crate::facade::{EdgeHandle, GraphStore};
use crate::gql_execution_context::GqlExecutionContext;
use crate::plan::query::validate_and_decode_inline_struct;
use crate::property::{ensure_persistable, ensure_property_id};
use gleaph_gql_ic::{UniqueKeyOutcome, encode_unique_value};
use gleaph_gql_integration::write_walk::is_mutation_op;
pub use gleaph_gql_integration::write_walk::read_prefix_len;
use gleaph_graph_kernel::entry::EdgeInlinePropertyProfile;
use gleaph_graph_kernel::entry::{ConstraintNameId, EdgeLabelId, PropertyId, VertexLabelId};
use gleaph_graph_kernel::entry::{Edge, VertexId};
use gleaph_graph_kernel::entry::{EdgeOrder, EdgeOrientation};
use gleaph_graph_kernel::federation::{ElementIdEncodingKey, GlobalVertexId};
use gleaph_graph_kernel::plan_exec::{
    ConstrainedPropertyDispatch, LabelStatsDelta, MutationId, ResolvedEdgeLabel,
    ResolvedInlineSchema, ResolvedInlineStructField,
};
use leaph_gql::Value;
use leaph_gql::ast::{Expr, ExprKind, PropertyMapWrite};
use leaph_gql::types::EdgeDirection;
use leaph_gql_planner::plan::{
    MergeBy, PhysicalPlan, PlanOp, ProjectColumn, PropertyAssignment, RemovePlanItem, SetPlanItem,
    Str,
};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

/// Runs the mutation operators of a physical plan against a graph.
pub trait PlanMutationExecutor {
    /// Execute every op of `plan` with no parameters and return the resulting bindings.
    ///
    /// # Errors
    ///
    /// Returns a [`PlanMutationError`] for an unsupported operator or item, an unbound
    /// variable, a missing parameter or Router-resolved name, an invalid property value or
    /// expression, or a [`PlanMutationError::Store`] failure.
    fn execute_plan_mutations(
        &self,
        plan: &PhysicalPlan,
        execution: GqlExecutionContext,
    ) -> Result<PlanMutationBindings, PlanMutationError>;
}

/// One constrained value a delete/remove frees, captured before the canonical write so the value
/// and the owning element id are still readable (ADR 0030). `encoded_value` is the
/// canonical key the Router reserved for the matching `Acquire`, so the Router's `Release`
/// reconciliation keys the same reservation and matches it by `owner_element_id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingUniqueRelease {
    /// Constraint the freed value belongs to.
    pub constraint_id: ConstraintNameId,
    /// Canonical encoded key of the freed value.
    pub encoded_value: Vec<u8>,
    /// Encoded element id of the element that owned the value.
    pub owner_element_id: Vec<u8>,
}

/// What a mutation segment produced: its variable bindings and the bookkeeping the caller
/// journals and emits afterwards.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlanMutationBindings {
    /// Vertex variables bound by the segment (inserted or seeded), by variable name.
    pub vertices: BTreeMap<String, VertexId>,
    /// Edge variables bound by the segment, by variable name.
    pub edges: BTreeMap<String, EdgeHandle>,
    /// Other variables of the current row (`LET`, projected values), by variable name: what a
    /// written value or a `FILTER` may read besides the elements.
    pub values: BTreeMap<String, Value>,
    /// Elements of other shards the row's read prefix walked through (ADR 0168), by variable
    /// name: what a written value may read, never what the segment writes.
    pub carried: BTreeMap<String, crate::plan::query::PlanBinding>,
    /// Net per-label vertex and edge count changes of the segment.
    pub label_stats_delta: LabelStatsDelta,
    /// `CALL ... YIELD` columns from Gleaph finalize procedures in this plan.
    pub procedure_yields: BTreeMap<String, Value>,
    /// Last scalar rows produced by projecting procedure yields.
    pub procedure_rows: Vec<BTreeMap<String, Value>>,
    /// Vertices created by `InsertVertex` ops in this segment, in execution order. Used by the
    /// cross-shard uniqueness `Acquire` emit (ADR 0030) so an anonymous `CREATE (:L {..})`
    /// (no variable binding) still exposes its canonical element id.
    pub created_vertices: Vec<VertexId>,
    /// Constrained values freed by deletes/removes in this segment, in execution order, captured
    /// **before** the canonical delete so the property value and owner element id are still readable
    /// (ADR 0030). The `Release` emit (`emit_unique_releases`) pins one receipt per entry.
    pub released_unique_values: Vec<PendingUniqueRelease>,
    /// Like `released_unique_values` but for `ShardLocalGlobal` constraints (ADR 0030):
    /// these are freed directly in the owning shard's local unique table (owner-matched) rather than
    /// pinned as outbox `Release` receipts.
    pub released_local_unique_values: Vec<PendingUniqueRelease>,
    forward_edge_insert_counts: BTreeMap<VertexId, u32>,
    /// Forward hubs from this DML batch (sources with enough edge inserts).
    pub hot_forward_vertices: Vec<VertexId>,
}

impl PlanMutationBindings {
    /// Test-only constructor: a bindings value carrying just the created-vertex list, used to
    /// exercise the ADR 0030 `Acquire` emit without running a full mutation segment (the
    /// `forward_edge_insert_counts` field is module-private, so external test modules cannot use a
    /// struct literal).
    #[cfg(test)]
    pub(crate) fn with_created_vertices_for_test(created_vertices: Vec<VertexId>) -> Self {
        Self {
            created_vertices,
            ..Default::default()
        }
    }

    /// Test-only constructor carrying just the captured release list, to exercise the ADR 0030
    /// `Release` emit without running a full delete segment.
    #[cfg(test)]
    pub(crate) fn with_released_unique_values_for_test(
        released_unique_values: Vec<PendingUniqueRelease>,
    ) -> Self {
        Self {
            released_unique_values,
            ..Default::default()
        }
    }

    fn add_vertex_label_delta(&mut self, label: VertexLabelId, delta: i64) {
        self.label_stats_delta.add_vertex(label, delta);
    }

    fn add_edge_label_delta(&mut self, label: EdgeLabelId, delta: i64) {
        self.label_stats_delta.add_edge(label, delta);
    }
}

impl PlanMutationExecutor for GraphStore {
    fn execute_plan_mutations(
        &self,
        plan: &PhysicalPlan,
        execution: GqlExecutionContext,
    ) -> Result<PlanMutationBindings, PlanMutationError> {
        execute_ops(self, plan.ops(), &BTreeMap::new(), execution)
    }
}

/// Execute `ops` synchronously once, with no seed bindings, under mutation id zero.
///
/// # Errors
///
/// Returns a [`PlanMutationError`] for an unsupported operator or item, an unbound variable, a
/// missing parameter or Router-resolved name, an invalid property value or expression, or a
/// [`PlanMutationError::Store`] failure. Writes made before the error are not undone here; the
/// IC message rollback discards them.
pub fn execute_ops(
    store: &GraphStore,
    ops: &[PlanOp],
    parameters: &BTreeMap<String, Value>,
    execution: GqlExecutionContext,
) -> Result<PlanMutationBindings, PlanMutationError> {
    let mut bindings = PlanMutationBindings::default();
    pollster::block_on(execute_ops_with_bindings_async(
        store,
        ops,
        parameters,
        execution,
        &mut bindings,
        Some(MutationId::ZERO),
    ))?;
    Ok(bindings)
}

fn execute_ops_with_bindings(
    store: &GraphStore,
    ops: &[PlanOp],
    parameters: &BTreeMap<String, Value>,
    execution: GqlExecutionContext,
    bindings: &mut PlanMutationBindings,
) -> Result<(), PlanMutationError> {
    // Host/test adapter for the one mutation executor. Production drives the async path; a
    // second hand-written dispatch here would drift from the async arms (the previous copy
    // already did for reverse-edge bookkeeping).
    pollster::block_on(execute_ops_with_bindings_async(
        store,
        ops,
        parameters,
        execution,
        bindings,
        Some(MutationId::ZERO),
    ))
}

/// Apply the mutation ops in order against pre-seeded `bindings`, **without** finalizing
/// hot-forward accounting. Read-prefix ops are skipped here: matched variables are bound in
/// the read phase before this canonical segment and supplied via `bindings` (see
/// [`execute_mutation_tail_async`]).
pub(crate) async fn apply_mutation_ops_async(
    store: &GraphStore,
    ops: &[PlanOp],
    parameters: &BTreeMap<String, Value>,
    execution: GqlExecutionContext,
    bindings: &mut PlanMutationBindings,
    mutation_id: Option<MutationId>,
) -> Result<(), PlanMutationError> {
    let mutation_id = mutation_id.unwrap_or(0.into());
    declare_vertex_columns(store, &execution)?;
    let evaluator = MutationPropertyExprEvaluator::new(parameters, execution.caller);
    for (at, op) in ops.iter().enumerate() {
        match op {
            PlanOp::InsertVertex {
                variable,
                labels,
                properties,
            } => {
                let properties =
                    assignments_read(store, parameters, &execution, bindings, properties)?;
                let properties = evaluator.resolve_assignments(&properties)?;
                let label_ids = resolve_vertex_labels(&execution, labels)?;
                let mut property_ids = resolve_mutation_properties(&execution, properties)?;
                keep_vertex_values(execution.declared_numbers(), &label_ids, &mut property_ids);
                let unique_labels = label_ids.iter().copied().collect::<BTreeSet<_>>();
                let vertex_id =
                    insert_vertex_with_async(store, label_ids, property_ids, mutation_id).await?;
                for label_id in unique_labels {
                    bindings.add_vertex_label_delta(label_id, 1);
                }
                bindings.created_vertices.push(vertex_id);
                if let Some(variable) = variable {
                    bindings.vertices.insert(variable.to_string(), vertex_id);
                }
            }
            PlanOp::InsertEdge {
                variable,
                src,
                dst,
                direction,
                labels,
                properties,
            } => {
                let src_end = edge_end(bindings, src)?;
                let dst_end = edge_end(bindings, dst)?;
                let properties =
                    assignments_read(store, parameters, &execution, bindings, properties)?;
                let properties = evaluator.resolve_assignments(&properties)?;
                let resolved_label = resolve_edge_label(&execution, labels.first())?;
                let mut property_ids = resolve_mutation_properties(&execution, properties)?;
                keep_edge_values(
                    execution.declared_numbers(),
                    resolved_label,
                    &mut property_ids,
                );
                let (inline_property, sidecar_properties) =
                    classify_edge_assignments(&execution, resolved_label, property_ids)?;
                let (src_id, dst_id) = match (src_end, dst_end) {
                    (EdgeEnd::Local(src_id), EdgeEnd::Local(dst_id)) => (src_id, dst_id),
                    (src_end, dst_end) => {
                        // ADR 0168: an end another shard holds, which the read prefix walked to.
                        let (from, to) = match direction {
                            EdgeDirection::PointingLeft => (dst_end, src_end),
                            EdgeDirection::PointingRight | EdgeDirection::Undirected => {
                                (src_end, dst_end)
                            }
                            other => return Err(PlanMutationError::UnsupportedDirection(*other)),
                        };
                        let Some(handle) = insert_edge_across(
                            store,
                            &execution,
                            EdgeAcross {
                                ends: (from, to),
                                undirected: Directedness::of(*direction),
                                label: resolved_label,
                                inline_property: inline_property.as_ref(),
                            },
                            sidecar_properties,
                            mutation_id,
                        )?
                        else {
                            continue;
                        };
                        if let Some(label_id) = resolved_label {
                            bindings.add_edge_label_delta(label_id, 1);
                        }
                        if let Some(variable) = variable {
                            bindings.edges.insert(variable.to_string(), handle);
                        }
                        continue;
                    }
                };
                let (from, to) = match direction {
                    EdgeDirection::PointingLeft => (dst_id, src_id),
                    EdgeDirection::PointingRight | EdgeDirection::Undirected => (src_id, dst_id),
                    other => return Err(PlanMutationError::UnsupportedDirection(*other)),
                };
                check_edge_endpoints(store, &execution, resolved_label, from, to)?;
                let handle = match direction {
                    EdgeDirection::PointingRight => insert_directed_edge_with_inline(
                        store,
                        src_id,
                        dst_id,
                        resolved_label,
                        inline_property.as_ref(),
                        sidecar_properties,
                        mutation_id,
                    )?,
                    EdgeDirection::PointingLeft => insert_directed_edge_with_inline(
                        store,
                        dst_id,
                        src_id,
                        resolved_label,
                        inline_property.as_ref(),
                        sidecar_properties,
                        mutation_id,
                    )?,
                    EdgeDirection::Undirected => insert_undirected_edge_with_inline(
                        store,
                        src_id,
                        dst_id,
                        resolved_label,
                        inline_property.as_ref(),
                        sidecar_properties,
                        mutation_id,
                    )?,
                    other => return Err(PlanMutationError::UnsupportedDirection(*other)),
                };
                if let Some(label_id) = resolved_label {
                    bindings.add_edge_label_delta(label_id, 1);
                }
                if let Some(variable) = variable {
                    bindings.edges.insert(variable.to_string(), handle);
                }
                record_forward_edge_insert(
                    bindings,
                    inserted_forward_owner(direction, src_id, dst_id)
                        .expect("supported edge direction has a forward owner"),
                );
            }
            PlanOp::UseGraph {
                sub_plan: Some(sub_plan),
                ..
            } => {
                Box::pin(apply_mutation_ops_async(
                    store,
                    sub_plan,
                    parameters,
                    execution.clone(),
                    bindings,
                    Some(mutation_id),
                ))
                .await?;
            }
            PlanOp::SetProperties { items } => {
                let items = written_here(items, bindings, set_item_variable);
                let items = &*set_items_read(store, parameters, &execution, bindings, &items)?;
                let mut at = 0;
                while at < items.len() {
                    let end = set_property_run_end(items, at, &execution, bindings);
                    if end > at + 1 {
                        execute_set_property_run(
                            store,
                            &items[at..end],
                            &execution,
                            &evaluator,
                            bindings,
                            mutation_id,
                        )?;
                        at = end;
                    } else {
                        execute_set_item(
                            store,
                            &items[at],
                            &execution,
                            &evaluator,
                            bindings,
                            mutation_id,
                        )?;
                        at += 1;
                    }
                }
            }
            PlanOp::RemoveProperties { items } => {
                for item in written_here(items, bindings, remove_item_variable).iter() {
                    execute_remove_item(store, item, &execution, bindings, mutation_id)?;
                }
            }
            // ADR 0168: another shard deletes its own element of the row.
            PlanOp::DeleteVertex { variable }
            | PlanOp::DetachDeleteVertex { variable }
            | PlanOp::DeleteEdge { variable }
                if bindings.carried.contains_key(variable.as_ref()) => {}
            PlanOp::DeleteVertex { variable } => {
                let vertex_id = *bindings.vertices.get(variable.as_ref()).ok_or_else(|| {
                    PlanMutationError::MissingVertexBinding {
                        variable: variable.to_string(),
                    }
                })?;
                collect_vertex_delete_label_deltas(
                    store,
                    &crate::element_id_encoding::resolve_or_host_fixture(
                        execution.element_id_encoding_key(),
                    ),
                    vertex_id,
                    false,
                    &execution.constrained_properties,
                    &execution.local_constrained_properties,
                    bindings,
                )?;
                store.delete_vertex_with_mutation_id(vertex_id, mutation_id)?;
                bindings.vertices.remove(variable.as_ref());
            }
            PlanOp::DetachDeleteVertex { variable } => {
                let vertex_id = *bindings.vertices.get(variable.as_ref()).ok_or_else(|| {
                    PlanMutationError::MissingVertexBinding {
                        variable: variable.to_string(),
                    }
                })?;
                collect_vertex_delete_label_deltas(
                    store,
                    &crate::element_id_encoding::resolve_or_host_fixture(
                        execution.element_id_encoding_key(),
                    ),
                    vertex_id,
                    true,
                    &execution.constrained_properties,
                    &execution.local_constrained_properties,
                    bindings,
                )?;
                store.detach_delete_vertex_with_mutation_id(vertex_id, mutation_id)?;
                bindings.vertices.remove(variable.as_ref());
            }
            PlanOp::DeleteEdge { variable } => {
                let handle = *bindings.edges.get(variable.as_ref()).ok_or_else(|| {
                    PlanMutationError::MissingElementBinding {
                        variable: variable.to_string(),
                    }
                })?;
                if let Some(label_id) = edge_label_delta_for_handle(store, handle) {
                    bindings.add_edge_label_delta(label_id, -1);
                }
                store.delete_edge_by_handle_with_mutation_id(handle, mutation_id)?;
                bindings.edges.remove(variable.as_ref());
            }
            PlanOp::Project { columns, .. } | PlanOp::Materialize { columns, .. } => {
                project_procedure_yields(columns, bindings)?;
            }
            PlanOp::CallProcedure {
                name,
                args,
                yield_columns,
                optional,
            } => gleaph_finalize::execute_call_procedure(
                store,
                name,
                args,
                yield_columns.as_deref(),
                *optional,
                bindings,
            )?,
            PlanOp::Filter { condition } => {
                let holds = row_reader(store, parameters, &execution, bindings)
                    .and_then(|reader| reader.holds(condition))
                    .map_err(|err| PlanMutationError::Filter(Box::new(err)))?;
                if !holds {
                    // The row is dropped: no later statement of the tail sees it.
                    return Ok(());
                }
            }
            PlanOp::DistinctEdges { edges } => {
                let mut seen = Vec::with_capacity(edges.len());
                for handle in edges
                    .iter()
                    .filter_map(|name| bindings.edges.get(name.as_ref()))
                {
                    if seen.contains(handle) {
                        // The row binds one edge twice: drop it, as the read phase does.
                        return Ok(());
                    }
                    seen.push(*handle);
                }
            }
            PlanOp::Merge {
                by: MergeBy::Pattern,
                matcher,
                on_match,
                on_create,
            } => {
                let rest = ops.get(at + 1..).unwrap_or_default();
                return Box::pin(apply_merge_async(
                    store,
                    MergeOps {
                        matcher,
                        on_match,
                        on_create,
                        rest,
                    },
                    parameters,
                    execution,
                    bindings,
                    mutation_id,
                ))
                .await;
            }
            PlanOp::Merge {
                by: MergeBy::Keys { .. },
                ..
            } => return Err(PlanMutationError::UnsupportedOp("INSERT … ON CONFLICT")),
            other if !is_mutation_op(other) => {}
            other => return Err(PlanMutationError::UnsupportedOp(plan_op_name(other))),
        }
    }
    Ok(())
}

/// The parts of a `MERGE` and the ops of its statement after it.
struct MergeOps<'p> {
    matcher: &'p [PlanOp],
    on_match: &'p [PlanOp],
    on_create: &'p [PlanOp],
    rest: &'p [PlanOp],
}

/// Run a `MERGE` on the current row: read its pattern from the store as the writes before it
/// left it, then either create it (`on_create`) or continue once per match (`on_match`), and
/// run `rest` of the statement on each resulting row. The matcher reads the store, so a pattern
/// an earlier row created is found rather than created twice.
async fn apply_merge_async(
    store: &GraphStore,
    merge: MergeOps<'_>,
    parameters: &BTreeMap<String, Value>,
    execution: GqlExecutionContext,
    bindings: &mut PlanMutationBindings,
    mutation_id: MutationId,
) -> Result<(), PlanMutationError> {
    let merge_error = |err| PlanMutationError::Merge(Box::new(err));
    let matches = match walked_match(merge.matcher, bindings) {
        // ADR 0172: the walk read the pattern on every shard before the write.
        WalkedMatch::Matched => {
            let tail = merge_tail(merge.on_match, merge.rest);
            return Box::pin(apply_mutation_ops_async(
                store,
                &tail,
                parameters,
                execution,
                bindings,
                Some(mutation_id),
            ))
            .await;
        }
        WalkedMatch::Unmatched => row_reader(store, parameters, &execution, bindings)
            .map_err(merge_error)?
            .matches_here(merge.matcher, execution.clone())
            .await
            .map_err(merge_error)?,
        WalkedMatch::NotWalked => {
            let matcher = from_held_end(merge.matcher, bindings);
            row_reader(store, parameters, &execution, bindings)
                .map_err(merge_error)?
                .matches(&matcher, execution.clone())
                .await
                .map_err(merge_error)?
        }
    };
    if matches.is_empty() {
        let tail = merge_tail(merge.on_create, merge.rest);
        return Box::pin(apply_mutation_ops_async(
            store,
            &tail,
            parameters,
            execution,
            bindings,
            Some(mutation_id),
        ))
        .await;
    }
    let base = SeededMutationRow {
        vertices: bindings.vertices.clone(),
        edges: bindings.edges.clone(),
        values: bindings.values.clone(),
        carried: bindings.carried.clone(),
    };
    let tail = merge_tail(merge.on_match, merge.rest);
    for found in &matches {
        let found = SeededMutationRow::from_row(found);
        bindings.vertices.clone_from(&base.vertices);
        bindings.edges.clone_from(&base.edges);
        bindings.values.clone_from(&base.values);
        bindings.vertices.extend(found.vertices);
        bindings.edges.extend(found.edges);
        bindings.values.extend(found.values);
        Box::pin(apply_mutation_ops_async(
            store,
            &tail,
            parameters,
            execution.clone(),
            bindings,
            Some(mutation_id),
        ))
        .await?;
    }
    Ok(())
}

/// What the walk before a write made of a `MERGE` that creates its far end (ADR 0172).
enum WalkedMatch {
    /// The walk matched the pattern on some shard and bound it on the row.
    Matched,
    /// No shard matched it: only this shard's own elements are left to read, at write time.
    Unmatched,
    /// The pattern was not read by a walk.
    NotWalked,
}

/// What the walk made of `matcher` on the row `bindings` holds. An unmatched pattern's variables
/// are null on the row: they are cleared for the `MERGE` to bind.
fn walked_match(matcher: &[PlanOp], bindings: &mut PlanMutationBindings) -> WalkedMatch {
    let Some((_, edge, dst, _)) = matcher
        .first()
        .and_then(gleaph_gql_integration::write_walk::hop)
    else {
        return WalkedMatch::NotWalked;
    };
    if bindings.edges.contains_key(edge) || bindings.carried.contains_key(edge) {
        return WalkedMatch::Matched;
    }
    if bindings.values.get(edge) != Some(&Value::Null) {
        return WalkedMatch::NotWalked;
    }
    for variable in [edge, dst] {
        if bindings.values.get(variable) == Some(&Value::Null) {
            bindings.values.remove(variable);
        }
    }
    WalkedMatch::Unmatched
}

/// A `MERGE` pattern read from the end this shard holds: an edge `MERGE` whose pattern starts at
/// a vertex another shard carried, while its other end is this shard's, is read from that other
/// end, against the edge (ADR 0171). The edge's home shard writes it and holds one of its ends.
fn from_held_end<'p>(matcher: &'p [PlanOp], bindings: &PlanMutationBindings) -> Cow<'p, [PlanOp]> {
    let Some((src, _, dst, _)) = gleaph_gql_integration::write_walk::merged_edge(matcher)
        .and_then(gleaph_gql_integration::write_walk::hop)
    else {
        return Cow::Borrowed(matcher);
    };
    if !bindings.carried.contains_key(src) || bindings.carried.contains_key(dst) {
        return Cow::Borrowed(matcher);
    }
    let mut flipped = matcher.to_vec();
    if let Some(
        PlanOp::Expand {
            src,
            dst,
            direction,
            ..
        }
        | PlanOp::ExpandFilter {
            src,
            dst,
            direction,
            ..
        },
    ) = flipped.first_mut()
    {
        std::mem::swap(src, dst);
        // `merged_edge` admits only right, left and undirected.
        *direction = match *direction {
            EdgeDirection::PointingLeft => EdgeDirection::PointingRight,
            EdgeDirection::PointingRight => EdgeDirection::PointingLeft,
            other => other,
        };
    }
    Cow::Owned(flipped)
}

/// The ops a `MERGE` row runs: its `actions`, then the rest of the statement.
fn merge_tail(actions: &[PlanOp], rest: &[PlanOp]) -> Vec<PlanOp> {
    actions.iter().chain(rest).cloned().collect()
}

async fn execute_ops_with_bindings_async(
    store: &GraphStore,
    ops: &[PlanOp],
    parameters: &BTreeMap<String, Value>,
    execution: GqlExecutionContext,
    bindings: &mut PlanMutationBindings,
    mutation_id: Option<MutationId>,
) -> Result<(), PlanMutationError> {
    Box::pin(apply_mutation_ops_async(
        store,
        ops,
        parameters,
        execution,
        bindings,
        mutation_id,
    ))
    .await?;
    finish_hot_forward_vertices(bindings);
    Ok(())
}

/// A reader of the current row of `bindings`.
fn row_reader<'a>(
    store: &'a GraphStore,
    parameters: &'a BTreeMap<String, Value>,
    execution: &'a GqlExecutionContext,
    bindings: &PlanMutationBindings,
) -> Result<crate::plan::query::MutationRowReader<'a>, crate::plan::query::PlanQueryError> {
    crate::plan::query::MutationRowReader::new(
        store,
        parameters,
        execution,
        crate::plan::query::MutationRow {
            vertices: &bindings.vertices,
            edges: &bindings.edges,
            values: &bindings.values,
            carried: &bindings.carried,
        },
    )
}

/// Whether `value` reads the row: a value that names no variable is left for the mutation
/// evaluator. A list comprehension or list predicate binds a variable of its own, and a Cypher
/// function is evaluated by the row reader only, so a value holding one reads the row too.
fn reads_row(value: &Expr) -> bool {
    !leaph_gql_planner::collect_expr_variables(value).is_empty() || binds_elements(value)
}

/// Whether `expr` holds a list comprehension, list predicate, `reduce` or Cypher function call,
/// which only the row reader evaluates.
fn binds_elements(expr: &Expr) -> bool {
    #[cfg(feature = "cypher")]
    match &expr.kind {
        ExprKind::ListComprehension { .. }
        | ExprKind::ListPredicate { .. }
        | ExprKind::Reduce { .. } => return true,
        ExprKind::FunctionCall { name, distinct, .. }
            if leaph_gql::ast::CypherFunction::of_call(name, *distinct).is_some() =>
        {
            return true;
        }
        _ => {}
    }
    let mut found = false;
    leaph_gql_planner::for_each_immediate_child_expr(expr, |child| {
        found |= binds_elements(child);
    });
    found
}

/// The literal `value`, written to `property`, reads from the row now, so every value of one
/// statement sees the row as it was before the statement.
fn read_row_value(
    reader: &crate::plan::query::MutationRowReader<'_>,
    property: &str,
    value: &Expr,
) -> Result<Expr, PlanMutationError> {
    let read = reader
        .value(value)
        .map_err(|error| row_value_error(property, error))?;
    Ok(Expr::new(ExprKind::Literal(read)))
}

fn row_value_error(property: &str, error: crate::plan::query::PlanQueryError) -> PlanMutationError {
    PlanMutationError::RowValue {
        property: property.to_owned(),
        error: Box::new(error),
    }
}

/// `items` with every value that reads the row replaced by what it reads (see
/// [`read_row_value`]); borrowed unchanged when none does.
fn set_items_read<'i>(
    store: &GraphStore,
    parameters: &BTreeMap<String, Value>,
    execution: &GqlExecutionContext,
    bindings: &PlanMutationBindings,
    items: &'i [SetPlanItem],
) -> Result<Cow<'i, [SetPlanItem]>, PlanMutationError> {
    let value_of = |item: &SetPlanItem| match item {
        SetPlanItem::Property { value, .. } | SetPlanItem::AllProperties { value, .. } => {
            Some(value.clone())
        }
        SetPlanItem::Label { .. } => None,
    };
    if !items
        .iter()
        .filter_map(value_of)
        .any(|value| reads_row(&value))
    {
        return Ok(Cow::Borrowed(items));
    }
    let reader = row_reader(store, parameters, execution, bindings)
        .map_err(|error| row_value_error("SET", error))?;
    items
        .iter()
        .map(|item| {
            Ok(match item {
                SetPlanItem::Property {
                    variable,
                    property,
                    value,
                } if reads_row(value) => SetPlanItem::Property {
                    variable: variable.clone(),
                    property: property.clone(),
                    value: read_row_value(&reader, property, value)?,
                },
                SetPlanItem::AllProperties {
                    variable,
                    value,
                    write,
                } if reads_row(value) => SetPlanItem::AllProperties {
                    variable: variable.clone(),
                    value: read_row_value(&reader, variable, value)?,
                    write: *write,
                },
                other => other.clone(),
            })
        })
        .collect::<Result<Vec<_>, PlanMutationError>>()
        .map(Cow::Owned)
}

/// `properties` with every value that reads the row replaced by what it reads (see
/// [`read_row_value`]); borrowed unchanged when none does.
fn assignments_read<'i>(
    store: &GraphStore,
    parameters: &BTreeMap<String, Value>,
    execution: &GqlExecutionContext,
    bindings: &PlanMutationBindings,
    properties: &'i [PropertyAssignment],
) -> Result<Cow<'i, [PropertyAssignment]>, PlanMutationError> {
    if !properties
        .iter()
        .any(|assignment| reads_row(&assignment.value))
    {
        return Ok(Cow::Borrowed(properties));
    }
    let reader = row_reader(store, parameters, execution, bindings)
        .map_err(|error| row_value_error("INSERT", error))?;
    properties
        .iter()
        .map(|assignment| {
            let mut assignment = assignment.clone();
            if reads_row(&assignment.value) {
                assignment.value = read_row_value(&reader, &assignment.name, &assignment.value)?;
            }
            Ok(assignment)
        })
        .collect::<Result<Vec<_>, PlanMutationError>>()
        .map(Cow::Owned)
}

/// One read-phase binding row projected to the vertex/edge handles a mutation tail can seed.
#[derive(Clone, Debug, Default)]
pub struct SeededMutationRow {
    /// Vertex variables bound by the read phase, by variable name.
    pub vertices: BTreeMap<String, VertexId>,
    /// Edge variables bound by the read phase, by variable name.
    pub edges: BTreeMap<String, EdgeHandle>,
    /// Other variables bound by the read phase (`LET`, projected values), by variable name.
    pub values: BTreeMap<String, Value>,
    /// Elements of other shards the read phase walked through (ADR 0168), by variable name.
    pub carried: BTreeMap<String, crate::plan::query::PlanBinding>,
}

impl SeededMutationRow {
    /// The vertex, edge and value bindings of a read-phase `row`.
    #[must_use]
    pub fn from_row(row: &crate::plan::query::PlanRow) -> Self {
        let mut seed = Self::default();
        for (name, binding) in row.iter() {
            match binding {
                crate::plan::query::PlanBinding::Vertex(vertex_id) => {
                    seed.vertices.insert(name.to_string(), *vertex_id);
                }
                crate::plan::query::PlanBinding::Edge(edge) => {
                    seed.edges.insert(name.to_string(), edge.handle);
                }
                crate::plan::query::PlanBinding::Value(value) => {
                    seed.values.insert(name.to_string(), value.clone());
                }
                crate::plan::query::PlanBinding::RemoteVertex(_)
                | crate::plan::query::PlanBinding::Carried(_) => {
                    seed.carried.insert(name.to_string(), binding.clone());
                }
                _ => {}
            }
        }
        seed
    }
}

/// Run a plan's mutation tail once per read-phase seed row (ADR 0029 canonical segment).
///
/// `seed_rows` are the binding rows produced by the plan's read prefix, already executed
/// (with index access) in the read phase. An empty slice means the statement has no read
/// prefix (e.g. a bare `INSERT`): the ops run once with no pre-bound variables. Variable
/// bindings reset per row; label-stats and hot-forward accounting accumulate across the
/// whole batch, which executes as a single shard-local segment with no inter-canister
/// `await` between writes.
///
/// # Errors
///
/// Returns a [`PlanMutationError`] for an unsupported operator or item, an unbound variable, a
/// missing parameter or Router-resolved name, an invalid property value or expression, or a
/// [`PlanMutationError::Store`] failure. Writes made before the error are not undone here; the
/// IC message rollback discards them.
pub async fn execute_mutation_tail_async(
    store: &GraphStore,
    mutation_ops: &[PlanOp],
    seed_rows: &[SeededMutationRow],
    parameters: &BTreeMap<String, Value>,
    execution: GqlExecutionContext,
    mutation_id: Option<MutationId>,
) -> Result<PlanMutationBindings, PlanMutationError> {
    let mut bindings = PlanMutationBindings::default();
    if seed_rows.is_empty() {
        Box::pin(apply_mutation_ops_async(
            store,
            mutation_ops,
            parameters,
            execution,
            &mut bindings,
            mutation_id,
        ))
        .await?;
    } else {
        for row in seed_rows {
            bindings.vertices = row.vertices.clone();
            bindings.edges = row.edges.clone();
            bindings.values = row.values.clone();
            bindings.carried = row.carried.clone();
            Box::pin(apply_mutation_ops_async(
                store,
                mutation_ops,
                parameters,
                execution.clone(),
                &mut bindings,
                mutation_id,
            ))
            .await?;
        }
    }
    finish_hot_forward_vertices(&mut bindings);
    Ok(bindings)
}

/// The end of the run of `SET v.p = value` items from `at` that write one element's stored
/// properties with values referencing no variable: such a run reads nothing it writes, so it can
/// be written in one rewrite of the element's bucket. A run of one is no run.
fn set_property_run_end(
    items: &[SetPlanItem],
    at: usize,
    execution: &GqlExecutionContext,
    bindings: &PlanMutationBindings,
) -> usize {
    let batchable = |item: &SetPlanItem, target: &str| -> bool {
        let SetPlanItem::Property {
            variable,
            property,
            value,
        } = item
        else {
            return false;
        };
        if variable.as_ref() != target
            || !leaph_gql_planner::collect_expr_variables(value).is_empty()
        {
            return false;
        }
        if bindings.vertices.contains_key(variable.as_ref()) {
            return true;
        }
        let Some(edge) = bindings.edges.get(variable.as_ref()) else {
            return false;
        };
        resolve_property_id(execution, top_level_property(property.as_ref())).is_ok_and(
            |property_id| {
                !is_inline_edge_property(execution, *edge, property_id)
                    && reject_struct_inline_mutation(execution, *edge).is_ok()
            },
        )
    };
    let SetPlanItem::Property { variable, .. } = &items[at] else {
        return at + 1;
    };
    let target = variable.as_ref();
    items[at..]
        .iter()
        .position(|item| !batchable(item, target))
        .map_or(items.len(), |len| at + len)
        .max(at + 1)
}

/// Writes a run [`set_property_run_end`] found: evaluates each value in turn, then writes them
/// together. A value failing to evaluate ends the run there, after the ones before it are
/// written, as writing each in turn would.
fn execute_set_property_run(
    store: &GraphStore,
    run: &[SetPlanItem],
    execution: &GqlExecutionContext,
    evaluator: &impl MutationPropertyExprEvaluation,
    bindings: &mut PlanMutationBindings,
    mutation_id: MutationId,
) -> Result<(), PlanMutationError> {
    let mut values = Vec::with_capacity(run.len());
    let mut failed = None;
    let mut variable_name = "";
    for item in run {
        let SetPlanItem::Property {
            variable,
            property,
            value,
        } = item
        else {
            unreachable!("a property run holds property items");
        };
        variable_name = variable.as_ref();
        let evaluated = evaluator.eval(property.as_ref(), value).and_then(|value| {
            resolve_property_id(execution, top_level_property(property.as_ref()))
                .map(|property_id| (property_id, value))
        });
        match evaluated {
            Ok(pair) => values.push(pair),
            Err(error) => {
                failed = Some(error);
                break;
            }
        }
    }
    if let Some(vertex_id) = bindings.vertices.get(variable_name) {
        keep_stored_vertex_values(store, execution, *vertex_id, &mut values);
        store.set_vertex_properties_with_mutation_id(*vertex_id, values, mutation_id)?;
    } else if let Some(edge) = bindings.edges.get(variable_name) {
        keep_stored_edge_values(execution, *edge, &mut values);
        store.set_edge_properties_with_mutation_id(
            edge.occurrence(EdgeOrientation::Forward),
            values,
            mutation_id,
        )?;
    }
    failed.map_or(Ok(()), Err)
}

fn execute_set_item(
    store: &GraphStore,
    item: &SetPlanItem,
    execution: &GqlExecutionContext,
    evaluator: &impl MutationPropertyExprEvaluation,
    bindings: &mut PlanMutationBindings,
    mutation_id: MutationId,
) -> Result<(), PlanMutationError> {
    match item {
        SetPlanItem::Property {
            variable,
            property,
            value,
        } => {
            let value = evaluator.eval(property.as_ref(), value)?;
            let property_id =
                resolve_property_id(execution, top_level_property(property.as_ref()))?;
            let mut written = [(property_id, value)];

            if let Some(vertex_id) = bindings.vertices.get(variable.as_ref()) {
                keep_stored_vertex_values(store, execution, *vertex_id, &mut written);
                let [(property_id, value)] = written;
                store.set_vertex_property_with_mutation_id(
                    *vertex_id,
                    property_id,
                    value,
                    mutation_id,
                )?;
                return Ok(());
            }

            if let Some(edge) = bindings.edges.get(variable.as_ref()) {
                keep_stored_edge_values(execution, *edge, &mut written);
                let [(property_id, value)] = written;
                if is_inline_edge_property(execution, *edge, property_id) {
                    let inline_property_bytes = encode_inline_edge_property(
                        store,
                        execution,
                        *edge,
                        property.as_ref(),
                        property_id,
                        &value,
                    )?;
                    store.update_edge_inline_property_at_handle_with_mutation_id(
                        *edge,
                        &inline_property_bytes,
                        mutation_id,
                    )?;
                } else {
                    reject_struct_inline_mutation(execution, *edge)?;
                    store.set_edge_property_with_mutation_id(
                        edge.occurrence(EdgeOrientation::Forward),
                        property_id,
                        value,
                        mutation_id,
                    )?;
                }
                return Ok(());
            }

            Err(PlanMutationError::MissingElementBinding {
                variable: variable.to_string(),
            })
        }
        SetPlanItem::AllProperties {
            variable,
            value,
            write: PropertyMapWrite::Replace,
        } => execute_set_all_properties(
            store,
            variable,
            value,
            execution,
            evaluator,
            bindings,
            mutation_id,
        ),
        SetPlanItem::AllProperties {
            variable,
            value,
            write: PropertyMapWrite::Merge,
        } => {
            // `SET v += map`: each property the map names is set as `SET v.k = x` sets it; the
            // others are kept.
            let Value::Record(fields) = evaluator.eval(variable.as_ref(), value)? else {
                return Err(PlanMutationError::InvalidPropertyReplacement {
                    variable: variable.to_string(),
                });
            };
            for (property, value) in fields {
                execute_set_item(
                    store,
                    &SetPlanItem::Property {
                        variable: variable.clone(),
                        property: property.as_str().into(),
                        value: Expr::new(ExprKind::Literal(value)),
                    },
                    execution,
                    evaluator,
                    bindings,
                    mutation_id,
                )?;
            }
            Ok(())
        }
        SetPlanItem::Label { variable, label } => {
            let label_id = execution
                .resolved_vertex_label_id(label.as_ref())
                .ok_or_else(|| PlanMutationError::MissingResolvedLabel {
                    namespace: "node",
                    name: label.to_string(),
                })?;

            if let Some(vertex_id) = bindings.vertices.get(variable.as_ref()) {
                if !store.vertex_exists(*vertex_id) {
                    return Err(PlanMutationError::MissingVertexBinding {
                        variable: variable.to_string(),
                    });
                }
                let had_label = store.vertex_has_label(*vertex_id, label_id);
                store.add_vertex_label_with_mutation_id(*vertex_id, label_id, mutation_id)?;
                if !had_label {
                    bindings.add_vertex_label_delta(label_id, 1);
                }
                return Ok(());
            }

            if bindings.edges.contains_key(variable.as_ref()) {
                return Err(PlanMutationError::UnsupportedSetItem("EdgeLabel"));
            }

            Err(PlanMutationError::MissingElementBinding {
                variable: variable.to_string(),
            })
        }
    }
}

fn execute_set_all_properties(
    store: &GraphStore,
    variable: &Str,
    value: &Expr,
    execution: &GqlExecutionContext,
    evaluator: &impl MutationPropertyExprEvaluation,
    bindings: &mut PlanMutationBindings,
    mutation_id: MutationId,
) -> Result<(), PlanMutationError> {
    let fields = match evaluator.eval(variable.as_ref(), value)? {
        Value::Record(fields) => fields,
        _ => {
            return Err(PlanMutationError::InvalidPropertyReplacement {
                variable: variable.to_string(),
            });
        }
    };

    if let Some(vertex_id) = bindings.vertices.get(variable.as_ref()) {
        for (property_id, _) in store.vertex_properties(*vertex_id) {
            store.remove_vertex_property_with_mutation_id(*vertex_id, property_id, mutation_id)?;
        }
        let mut values = resolve_mutation_properties(execution, fields)?;
        keep_stored_vertex_values(store, execution, *vertex_id, &mut values);
        for (property_id, value) in values {
            store.set_vertex_property_with_mutation_id(
                *vertex_id,
                property_id,
                value,
                mutation_id,
            )?;
        }
        return Ok(());
    }

    if let Some(edge) = bindings.edges.get(variable.as_ref()) {
        let (inline_property_bytes, sidecar_fields) =
            prepare_edge_record_replacement(execution, *edge, fields)?;
        for (property_id, _) in store.edge_properties(edge.occurrence(EdgeOrientation::Forward))? {
            store.remove_edge_property_with_mutation_id(
                edge.occurrence(EdgeOrientation::Forward),
                property_id,
                mutation_id,
            )?;
        }
        if let Some(bytes) = inline_property_bytes {
            store.update_edge_inline_property_at_handle_with_mutation_id(
                *edge,
                &bytes,
                mutation_id,
            )?;
        }
        for (property_id, value) in sidecar_fields {
            store.set_edge_property_with_mutation_id(
                edge.occurrence(EdgeOrientation::Forward),
                property_id,
                value,
                mutation_id,
            )?;
        }
        return Ok(());
    }

    Err(PlanMutationError::MissingElementBinding {
        variable: variable.to_string(),
    })
}

/// Makes the `values` about to be set on the stored vertex `vertex_id` what the shard keeps, by
/// the types that the vertex's labels declare.
fn keep_stored_vertex_values(
    store: &GraphStore,
    execution: &GqlExecutionContext,
    vertex_id: VertexId,
    values: &mut [(PropertyId, Value)],
) {
    let declared = execution.declared_numbers();
    if !declared.is_empty() {
        keep_vertex_values(declared, &store.vertex_labels(vertex_id), values);
    }
}

/// [`keep_stored_vertex_values`] for the stored edge `edge`.
fn keep_stored_edge_values(
    execution: &GqlExecutionContext,
    edge: EdgeHandle,
    values: &mut [(PropertyId, Value)],
) {
    let label = crate::facade::catalog_edge_label_from_wire(edge.label_id);
    keep_edge_values(execution.declared_numbers(), label, values);
}

fn execute_remove_item(
    store: &GraphStore,
    item: &RemovePlanItem,
    execution: &GqlExecutionContext,
    bindings: &mut PlanMutationBindings,
    mutation_id: MutationId,
) -> Result<(), PlanMutationError> {
    match item {
        RemovePlanItem::Property { variable, property } => {
            let Some(property_id) =
                execution.resolved_property_id(top_level_property(property.as_ref()))
            else {
                return Ok(());
            };

            if let Some(vertex_id) = bindings.vertices.get(variable.as_ref()).copied() {
                // ADR 0030: removing a constrained property frees its reserved
                // value — capture the `Release` (federated outbox, and `ShardLocalGlobal` local
                // table) before the value is gone. Owner resolution is shared across both passes.
                if !execution.constrained_properties.is_empty()
                    || !execution.local_constrained_properties.is_empty()
                {
                    let element_id_key = crate::element_id_encoding::resolve_or_host_fixture(
                        execution.element_id_encoding_key(),
                    );
                    let mut owner_cache: Option<Vec<u8>> = None;
                    capture_remove_property_releases(
                        store,
                        &element_id_key,
                        vertex_id,
                        property_id,
                        &execution.constrained_properties,
                        &mut owner_cache,
                        &mut bindings.released_unique_values,
                    );
                    capture_remove_property_releases(
                        store,
                        &element_id_key,
                        vertex_id,
                        property_id,
                        &execution.local_constrained_properties,
                        &mut owner_cache,
                        &mut bindings.released_local_unique_values,
                    );
                }
                store.remove_vertex_property_with_mutation_id(
                    vertex_id,
                    property_id,
                    mutation_id,
                )?;
                return Ok(());
            }

            if let Some(edge) = bindings.edges.get(variable.as_ref()) {
                reject_struct_inline_mutation(execution, *edge)?;
                if is_inline_edge_property(execution, *edge, property_id) {
                    return Err(PlanMutationError::CannotRemoveInlineProperty {
                        property: property.to_string(),
                    });
                }
                store.remove_edge_property_with_mutation_id(
                    edge.occurrence(EdgeOrientation::Forward),
                    property_id,
                    mutation_id,
                )?;
                return Ok(());
            }

            Err(PlanMutationError::MissingElementBinding {
                variable: variable.to_string(),
            })
        }
        RemovePlanItem::Label { variable, label } => {
            let label_id = execution
                .resolved_vertex_label_id(label.as_ref())
                .ok_or_else(|| PlanMutationError::MissingResolvedLabel {
                    namespace: "node",
                    name: label.to_string(),
                })?;

            if let Some(vertex_id) = bindings.vertices.get(variable.as_ref()).copied() {
                if !store.vertex_exists(vertex_id) {
                    return Err(PlanMutationError::MissingVertexBinding {
                        variable: variable.to_string(),
                    });
                }
                let had_label = store.vertex_has_label(vertex_id, label_id);
                if had_label {
                    check_label_removal(store, execution, vertex_id, label_id)?;
                }
                // Capture the pre-removal label set only when the label was present, so the label-loss
                // vector dispatch can compute the remaining labels (ADR 0064).
                let old_labels = had_label.then(|| store.vertex_labels(vertex_id));
                // ADR 0030: dropping a label removes the applicability of its
                // `(label, property)` constraints — capture each freed value before the label is
                // gone (only when the vertex actually carried the label).
                if had_label
                    && (!execution.constrained_properties.is_empty()
                        || !execution.local_constrained_properties.is_empty())
                {
                    let element_id_key = crate::element_id_encoding::resolve_or_host_fixture(
                        execution.element_id_encoding_key(),
                    );
                    let mut owner_cache: Option<Vec<u8>> = None;
                    capture_remove_label_releases(
                        store,
                        &element_id_key,
                        vertex_id,
                        label_id,
                        &execution.constrained_properties,
                        &mut owner_cache,
                        &mut bindings.released_unique_values,
                    );
                    capture_remove_label_releases(
                        store,
                        &element_id_key,
                        vertex_id,
                        label_id,
                        &execution.local_constrained_properties,
                        &mut owner_cache,
                        &mut bindings.released_local_unique_values,
                    );
                }
                store.remove_vertex_label_with_mutation_id(vertex_id, label_id, mutation_id)?;
                if had_label {
                    bindings.add_vertex_label_delta(label_id, -1);
                    // ADR 0064: dispatch a vector remove for each index the vertex
                    // fell out of (the removed label was in the index's label set and no remaining
                    // label intersects it).
                    let remaining: Vec<_> = old_labels
                        .expect("old_labels captured when had_label")
                        .iter()
                        .copied()
                        .filter(|l| *l != label_id)
                        .collect();
                    crate::index::vector_dispatch::dispatch_vertex_removes_for_label_loss(
                        vertex_id,
                        label_id,
                        &remaining,
                        mutation_id.raw(),
                    );
                }
                return Ok(());
            }

            if bindings.edges.contains_key(variable.as_ref()) {
                return Err(PlanMutationError::UnsupportedRemoveItem("EdgeLabel"));
            }

            Err(PlanMutationError::MissingElementBinding {
                variable: variable.to_string(),
            })
        }
    }
}

/// The physical forward owner of an edge this executor just inserted.
///
/// Directed edges store their forward occurrence at the declared source (or at `dst` for
/// `<-`), while an undirected edge stores it at the canonical endpoint. Counting the plan's
/// `src` instead targets the wrong vertex for reverse and undirected inserts.
fn inserted_forward_owner(
    direction: &EdgeDirection,
    src_id: VertexId,
    dst_id: VertexId,
) -> Option<VertexId> {
    match direction {
        EdgeDirection::PointingRight => Some(src_id),
        EdgeDirection::PointingLeft => Some(dst_id),
        EdgeDirection::Undirected => {
            Some(crate::facade::canonical_undirected_owner(src_id, dst_id))
        }
        _ => None,
    }
}

fn record_forward_edge_insert(bindings: &mut PlanMutationBindings, src_id: VertexId) {
    *bindings
        .forward_edge_insert_counts
        .entry(src_id)
        .or_insert(0) += 1;
}

fn finish_hot_forward_vertices(bindings: &mut PlanMutationBindings) {
    use gleaph_graph_kernel::federation::HOT_FORWARD_EDGE_INSERT_THRESHOLD;

    bindings.hot_forward_vertices = bindings
        .forward_edge_insert_counts
        .iter()
        .filter(|(_, count)| **count >= HOT_FORWARD_EDGE_INSERT_THRESHOLD)
        .map(|(vid, _)| *vid)
        .collect();
    bindings
        .hot_forward_vertices
        .sort_by_key(|vid| u32::from(*vid));
    bindings.hot_forward_vertices.dedup();
}

fn project_procedure_yields(
    columns: &[ProjectColumn],
    bindings: &mut PlanMutationBindings,
) -> Result<(), PlanMutationError> {
    if bindings.procedure_yields.is_empty() {
        return Ok(());
    }

    let mut row = BTreeMap::new();
    if columns.is_empty() {
        row.extend(bindings.procedure_yields.clone());
    } else {
        for column in columns {
            let (default_name, value) = procedure_yield_projection_value(&column.expr, bindings)?;
            let name = column.alias.as_ref().map_or(default_name, Str::to_string);
            row.insert(name, value);
        }
    }
    bindings.procedure_rows = vec![row];
    Ok(())
}

fn procedure_yield_projection_value(
    expr: &Expr,
    bindings: &PlanMutationBindings,
) -> Result<(String, Value), PlanMutationError> {
    match &expr.kind {
        ExprKind::Variable(name) => bindings
            .procedure_yields
            .get(name)
            .cloned()
            .map(|value| (name.clone(), value))
            .ok_or_else(|| PlanMutationError::MissingProcedureYield {
                variable: name.clone(),
            }),
        ExprKind::Literal(value) => Ok(("expr".to_owned(), value.clone())),
        _ => Err(PlanMutationError::UnsupportedExpression {
            property: "CALL YIELD".to_owned(),
        }),
    }
}

fn plan_op_name(op: &PlanOp) -> &'static str {
    match op {
        PlanOp::SetProperties { .. } => "SetProperties",
        PlanOp::RemoveProperties { .. } => "RemoveProperties",
        PlanOp::DeleteVertex { .. } => "DeleteVertex",
        PlanOp::DetachDeleteVertex { .. } => "DetachDeleteVertex",
        PlanOp::DeleteEdge { .. } => "DeleteEdge",
        PlanOp::CallProcedure { .. } => "CallProcedure",
        PlanOp::Merge { .. } => "Merge",
        _ => "PlanOp",
    }
}

fn edge_label_delta_for_handle(store: &GraphStore, handle: EdgeHandle) -> Option<EdgeLabelId> {
    let canonical = store.canonical_edge_handle_for_sidecar(handle);
    crate::facade::catalog_edge_label_from_wire(canonical.label_id)
}

fn collect_vertex_delete_label_deltas(
    store: &GraphStore,
    element_id_key: &ElementIdEncodingKey,
    vertex_id: VertexId,
    include_incident_edges: bool,
    constrained: &[ConstrainedPropertyDispatch],
    local_constrained: &[ConstrainedPropertyDispatch],
    bindings: &mut PlanMutationBindings,
) -> Result<(), PlanMutationError> {
    if store.vertex_exists(vertex_id) {
        let labels = store.vertex_labels(vertex_id);
        for &label_id in &labels {
            bindings.add_vertex_label_delta(label_id, -1);
        }
        // ADR 0030: capture the freed values for both the federated (outbox
        // `Release`) and `ShardLocalGlobal` (local-table) paths. The owner element id is resolved
        // once per vertex and shared across both passes.
        let mut owner_cache: Option<Vec<u8>> = None;
        if !constrained.is_empty() {
            collect_vertex_release_effects(
                store,
                element_id_key,
                vertex_id,
                &labels,
                constrained,
                &mut owner_cache,
                &mut bindings.released_unique_values,
            );
        }
        if !local_constrained.is_empty() {
            collect_vertex_release_effects(
                store,
                element_id_key,
                vertex_id,
                &labels,
                local_constrained,
                &mut owner_cache,
                &mut bindings.released_local_unique_values,
            );
        }
    }
    if include_incident_edges {
        collect_detach_delete_edge_label_deltas(store, vertex_id, bindings)?;
    }
    Ok(())
}

/// Captures the `Release` effects a constrained vertex delete frees (ADR 0030), **before**
/// the canonical delete so the property value and owner element id are still readable. Every
/// constraint applicable to the vertex (the vertex carries the constrained label) frees its value.
fn collect_vertex_release_effects(
    store: &GraphStore,
    element_id_key: &ElementIdEncodingKey,
    vertex_id: VertexId,
    labels: &[VertexLabelId],
    constrained: &[ConstrainedPropertyDispatch],
    owner_cache: &mut Option<Vec<u8>>,
    out: &mut Vec<PendingUniqueRelease>,
) {
    let label_set: BTreeSet<VertexLabelId> = labels.iter().copied().collect();
    for entry in constrained {
        if label_set.contains(&entry.vertex_label_id) {
            capture_constrained_release(store, element_id_key, vertex_id, entry, owner_cache, out);
        }
    }
}

/// Captures the `Release` for a `REMOVE n.prop` on a constrained property (ADR 0030), for
/// each constraint on `(a label the vertex carries, property_id)`. Called before the property value
/// is removed.
fn capture_remove_property_releases(
    store: &GraphStore,
    element_id_key: &ElementIdEncodingKey,
    vertex_id: VertexId,
    property_id: PropertyId,
    constrained: &[ConstrainedPropertyDispatch],
    owner_cache: &mut Option<Vec<u8>>,
    out: &mut Vec<PendingUniqueRelease>,
) {
    if !store.vertex_exists(vertex_id) {
        return;
    }
    let label_set: BTreeSet<VertexLabelId> = store.vertex_labels(vertex_id).into_iter().collect();
    for entry in constrained {
        if entry.property_id == property_id && label_set.contains(&entry.vertex_label_id) {
            capture_constrained_release(store, element_id_key, vertex_id, entry, owner_cache, out);
        }
    }
}

/// Captures the `Release`s a `REMOVE n:Label` frees (ADR 0030): each constraint on
/// `(label_id, property)` no longer applies once the label is dropped, so its reserved value (if the
/// vertex still holds the property) is freed. Called before the label is removed.
fn capture_remove_label_releases(
    store: &GraphStore,
    element_id_key: &ElementIdEncodingKey,
    vertex_id: VertexId,
    label_id: VertexLabelId,
    constrained: &[ConstrainedPropertyDispatch],
    owner_cache: &mut Option<Vec<u8>>,
    out: &mut Vec<PendingUniqueRelease>,
) {
    for entry in constrained {
        if entry.vertex_label_id == label_id {
            capture_constrained_release(store, element_id_key, vertex_id, entry, owner_cache, out);
        }
    }
}

/// Records one pending `Release` for a constrained value, reading the value and owner element id
/// before the canonical mutation removes them (ADR 0030). The `encoded_value` is the
/// canonical key the Router reserved for the matching `Acquire`, so the Router's reconciliation keys
/// the same reservation and matches it by `owner_element_id`. No-op when the property is absent or
/// NULL/non-keyable (no value was ever reserved). `owner_cache` resolves the owner once per element.
/// A constrained vertex whose owner element id is unavailable is an invariant violation and traps,
/// rolling back the atomic segment rather than emitting a release the Router can never match.
fn capture_constrained_release(
    store: &GraphStore,
    element_id_key: &ElementIdEncodingKey,
    vertex_id: VertexId,
    entry: &ConstrainedPropertyDispatch,
    owner_cache: &mut Option<Vec<u8>>,
    out: &mut Vec<PendingUniqueRelease>,
) {
    let Some(value) = store.vertex_property(vertex_id, entry.property_id) else {
        return;
    };
    let encoded_value = match encode_unique_value(&value) {
        UniqueKeyOutcome::Claim(bytes) => bytes,
        UniqueKeyOutcome::NoClaim | UniqueKeyOutcome::Rejected(_) => return,
    };
    let owner = owner_cache.get_or_insert_with(|| {
        store
            .path_vertex_element_id(element_id_key, vertex_id)
            .map_or_else(
                || {
                    unique_release_trap(
                        "owner element id unavailable for a constrained vertex being modified",
                    )
                },
                |id| id.to_bytes().to_vec(),
            )
    });
    out.push(PendingUniqueRelease {
        constraint_id: entry.constraint_id,
        encoded_value,
        owner_element_id: owner.clone(),
    });
}

fn unique_release_trap(message: &str) -> ! {
    let message =
        format!("unique-effect Release capture failed inside DML atomic section: {message}");
    #[cfg(target_family = "wasm")]
    {
        ic_cdk::trap(&message);
    }
    #[cfg(not(target_family = "wasm"))]
    {
        panic!("{message}");
    }
}

fn collect_detach_delete_edge_label_deltas(
    store: &GraphStore,
    vertex_id: VertexId,
    bindings: &mut PlanMutationBindings,
) -> Result<(), PlanMutationError> {
    // An edge is its owner, label, other end and rank: a self-loop is seen from both sides once.
    let mut seen = BTreeSet::new();
    let mut visit = |owner: VertexId, label_raw: u16, other: VertexId, rank: u32| {
        if seen.insert((u32::from(owner), label_raw, u32::from(other), rank))
            && let Some(label_id) = crate::facade::catalog_edge_label_from_wire(
                gleaph_graph_kernel::entry::TaggedEdgeLabelId::from_raw(label_raw),
            )
        {
            bindings.add_edge_label_delta(label_id, -1);
        }
    };

    store.for_each_directed_out_edges(vertex_id, EdgeOrder::Ascending, |edge| {
        visit(
            vertex_id,
            edge.label_id,
            edge.neighbor_vid(),
            edge.edge_slot_index.raw(),
        );
    })?;
    store.for_each_directed_in_edges(vertex_id, EdgeOrder::Ascending, |edge| {
        visit(
            edge.neighbor_vid(),
            edge.label_id,
            vertex_id,
            edge.edge_slot_index.raw(),
        );
    })?;
    store.for_each_undirected_edges(vertex_id, EdgeOrder::Ascending, |edge| {
        let (owner, other) = if u32::from(vertex_id) <= u32::from(edge.neighbor_vid()) {
            (vertex_id, edge.neighbor_vid())
        } else {
            (edge.neighbor_vid(), vertex_id)
        };
        visit(owner, edge.label_id, other, edge.edge_slot_index.raw());
    })?;
    Ok(())
}

/// Packed fixed-width inline property bytes plus the profile used to encode them.
#[derive(Clone, Debug)]
struct InlineScalarProperty {
    inline_property_bytes: Vec<u8>,
    inline_property_profile: EdgeInlinePropertyProfile,
}

/// Preflight every sidecar property: reserved property ids are rejected and the value must be
/// encodable as binary bytes. Failures are reported before any canonical adjacency or inline property bytes write
/// so invalid sidecar values cannot leave a partially initialized edge or a torn replacement.
fn validate_sidecar_properties(
    execution: &GqlExecutionContext,
    sidecar: Vec<(PropertyId, Value)>,
) -> Result<Vec<(PropertyId, Value)>, PlanMutationError> {
    for (property_id, value) in &sidecar {
        ensure_property_id(*property_id).map_err(|_| {
            PlanMutationError::InvalidSidecarPropertyValue {
                property: property_name_or_id(execution, *property_id),
                reason: "reserved property id".to_owned(),
            }
        })?;
        ensure_persistable(value).map_err(|err| {
            PlanMutationError::InvalidSidecarPropertyValue {
                property: property_name_or_id(execution, *property_id),
                reason: err.to_string(),
            }
        })?;
    }
    Ok(sidecar)
}

/// Classify evaluated edge-property assignments into at most one inline scalar property bytes plus the
/// remaining sidecar assignments. Rejects duplicate inline assignments, missing required inline
/// values, and `NULL`.
fn classify_edge_assignments(
    execution: &GqlExecutionContext,
    label: Option<EdgeLabelId>,
    assignments: Vec<(PropertyId, Value)>,
) -> Result<(Option<InlineScalarProperty>, Vec<(PropertyId, Value)>), PlanMutationError> {
    let Some(label_id) = label else {
        return Ok((None, validate_sidecar_properties(execution, assignments)?));
    };
    let Some(inline_schema) = execution.resolved_edge_label_inline_schema(label_id) else {
        return Ok((None, validate_sidecar_properties(execution, assignments)?));
    };

    let inline_property_id = inline_schema.property_id();
    let profile = execution.resolved_edge_inline_property_profile(label_id);

    let mut inline_property: Option<Value> = None;
    let mut sidecar = Vec::new();
    for (property_id, value) in assignments {
        if property_id == inline_property_id {
            if inline_property.is_some() {
                return Err(PlanMutationError::DuplicateInlinePropertyAssignment {
                    property: property_name_or_id(execution, inline_property_id),
                });
            }
            inline_property = Some(value);
        } else {
            sidecar.push((property_id, value));
        }
    }

    let Some(value) = inline_property else {
        if inline_schema.is_struct() {
            return Err(PlanMutationError::UnsupportedInlineStructMutation {
                label: label_name_or_id(execution, label_id),
                property: property_name_or_id(execution, inline_property_id),
            });
        }
        return Err(PlanMutationError::MissingRequiredInlineProperty {
            label: label_name_or_id(execution, label_id),
            property: property_name_or_id(execution, inline_property_id),
        });
    };

    if matches!(value, Value::Null) {
        return Err(PlanMutationError::NullInlineProperty {
            property: property_name_or_id(execution, inline_property_id),
        });
    }

    let inline_property_bytes = match inline_schema {
        ResolvedInlineSchema::Scalar { .. } => encode_edge_inline_property_scalar(&profile, &value)
            .map_err(|err| PlanMutationError::InvalidInlinePropertyValue {
                property: property_name_or_id(execution, inline_property_id),
                reason: err.to_string(),
            })?,
        ResolvedInlineSchema::Struct { fields, .. } => encode_inline_struct_value(
            &fields,
            &value,
            &profile,
            &property_name_or_id(execution, inline_property_id),
        )?,
    };

    Ok((
        Some(InlineScalarProperty {
            inline_property_bytes,
            inline_property_profile: profile,
        }),
        validate_sidecar_properties(execution, sidecar)?,
    ))
}

/// Returns `true` when `property_id` is the Router-resolved inline property (Scalar or Struct top-level)
/// for the edge label carried by `handle`. Callers that handle mutations must still reject Struct
/// schemas themselves; this helper only tests the top-level inline property identity.
fn is_inline_edge_property(
    execution: &GqlExecutionContext,
    handle: EdgeHandle,
    property_id: PropertyId,
) -> bool {
    let Some(label_id) = crate::facade::catalog_edge_label_from_wire(handle.label_id) else {
        return false;
    };
    execution
        .resolved_edge_label_inline_schema(label_id)
        .is_some_and(|schema| schema.property_id() == property_id)
}

fn top_level_property(property: &str) -> &str {
    property.split('.').next().unwrap_or(property)
}

fn reject_struct_inline_mutation(
    execution: &GqlExecutionContext,
    handle: EdgeHandle,
) -> Result<(), PlanMutationError> {
    let Some(label_id) = crate::facade::catalog_edge_label_from_wire(handle.label_id) else {
        return Ok(());
    };
    let Some(schema) = execution.resolved_edge_label_inline_schema(label_id) else {
        return Ok(());
    };
    if schema.is_struct() {
        return Err(PlanMutationError::UnsupportedInlineStructMutation {
            label: label_name_or_id(execution, label_id),
            property: property_name_or_id(execution, schema.property_id()),
        });
    }
    Ok(())
}

/// Rejects any mutation on an edge whose resolved inline schema is Struct.
///
/// Scalar labels allow ordinary mutation; non-inline labels allow sidecar mutation. This is the
/// label-wide fail-closed gate used by per-property SET/REMOVE before checking whether the requested
/// property equals the top-level inline property.
/// Encode a single inline property value for an existing edge, failing closed on any schema or
/// value mismatch.
fn encode_inline_edge_property(
    store: &GraphStore,
    execution: &GqlExecutionContext,
    handle: EdgeHandle,
    property_path: &str,
    property_id: PropertyId,
    value: &Value,
) -> Result<Vec<u8>, PlanMutationError> {
    let Some(label_id) = crate::facade::catalog_edge_label_from_wire(handle.label_id) else {
        return Err(PlanMutationError::InvalidInlinePropertyValue {
            property: property_name_or_id(execution, property_id),
            reason: "edge label has no inline schema".to_owned(),
        });
    };
    let Some(inline_schema) = execution.resolved_edge_label_inline_schema(label_id) else {
        return Err(PlanMutationError::InvalidInlinePropertyValue {
            property: property_name_or_id(execution, property_id),
            reason: "edge label has no inline schema".to_owned(),
        });
    };
    if inline_schema.property_id() != property_id {
        return Err(PlanMutationError::InvalidInlinePropertyValue {
            property: property_name_or_id(execution, property_id),
            reason: "property is not the inline scalar for this edge label".to_owned(),
        });
    }
    if matches!(value, Value::Null) {
        return Err(PlanMutationError::NullInlineProperty {
            property: property_name_or_id(execution, property_id),
        });
    }
    let profile = execution.resolved_edge_inline_property_profile(label_id);
    match inline_schema {
        ResolvedInlineSchema::Scalar { .. } => {
            if property_path.contains('.') {
                return Err(PlanMutationError::InvalidInlinePropertyValue {
                    property: property_path.to_owned(),
                    reason: "scalar inline property has no nested fields".into(),
                });
            }
            encode_edge_inline_property_scalar(&profile, value).map_err(|err| {
                PlanMutationError::InvalidInlinePropertyValue {
                    property: property_name_or_id(execution, property_id),
                    reason: err.to_string(),
                }
            })
        }
        ResolvedInlineSchema::Struct { fields, .. } => {
            let relative = property_path
                .split_once('.')
                .map_or("", |(_, relative)| relative);
            let struct_value = if relative.is_empty() {
                value.clone()
            } else {
                let edge_record = store.find_outgoing_edge_record(handle)?.ok_or_else(|| {
                    PlanMutationError::MissingElementBinding {
                        variable: property_path.to_owned(),
                    }
                })?;
                let current = validate_and_decode_inline_struct(
                    handle.label_id.raw(),
                    edge_record.inline_property.as_slice(),
                    &fields,
                )
                .map_err(|err| PlanMutationError::InvalidInlinePropertyValue {
                    property: property_path.to_owned(),
                    reason: err.to_string(),
                })?;
                let mut current = current;
                set_inline_record_field(&mut current, relative, value.clone())?;
                current
            };
            encode_inline_struct_value(&fields, &struct_value, &profile, property_path)
        }
    }
}

fn set_inline_record_field(
    value: &mut Value,
    path: &str,
    replacement: Value,
) -> Result<(), PlanMutationError> {
    let mut parts = path.split('.');
    let head = parts.next().unwrap_or_default();
    let Value::Record(record) = value else {
        return Err(PlanMutationError::InvalidInlinePropertyValue {
            property: path.to_owned(),
            reason: "inline struct value is not a record".into(),
        });
    };
    let Some(field) = record.iter_mut().find(|(name, _)| name == head) else {
        return Err(PlanMutationError::InvalidInlinePropertyValue {
            property: path.to_owned(),
            reason: "inline struct field does not exist".into(),
        });
    };
    if let Some(tail) = parts.next() {
        let mut nested = tail.to_owned();
        for part in parts {
            nested.push('.');
            nested.push_str(part);
        }
        set_inline_record_field(&mut field.1, &nested, replacement)
    } else {
        if matches!(replacement, Value::Null) {
            return Err(PlanMutationError::NullInlineProperty {
                property: path.to_owned(),
            });
        }
        field.1 = replacement;
        Ok(())
    }
}

fn encode_inline_struct_value(
    fields: &[ResolvedInlineStructField],
    value: &Value,
    profile: &EdgeInlinePropertyProfile,
    property: &str,
) -> Result<Vec<u8>, PlanMutationError> {
    let mut bytes = vec![0; usize::from(profile.required_byte_width())];
    for field in fields {
        let Some(field_value) = crate::property::record_value_at_dotted_path(value, &field.name)
        else {
            return Err(PlanMutationError::InvalidInlinePropertyValue {
                property: property.to_owned(),
                reason: format!("missing inline struct field `{}`", field.name),
            });
        };
        let encoded =
            encode_edge_inline_property_scalar(&field.profile, field_value).map_err(|err| {
                PlanMutationError::InvalidInlinePropertyValue {
                    property: property.to_owned(),
                    reason: format!("field `{}`: {err}", field.name),
                }
            })?;
        let start = usize::from(field.byte_offset);
        let end = start + encoded.len();
        if end > bytes.len() {
            return Err(PlanMutationError::InvalidInlinePropertyValue {
                property: property.to_owned(),
                reason: "inline struct field exceeds byte width".into(),
            });
        }
        bytes[start..end].copy_from_slice(&encoded);
    }
    Ok(bytes)
}

/// Preflight an all-properties replacement on a bound edge: resolve ids, classify the inline
/// scalar, encode it, and return the sidecar replacement list. No storage write occurs here.
fn prepare_edge_record_replacement(
    execution: &GqlExecutionContext,
    edge: EdgeHandle,
    fields: Vec<(String, Value)>,
) -> Result<(Option<Vec<u8>>, Vec<(PropertyId, Value)>), PlanMutationError> {
    let label = crate::facade::catalog_edge_label_from_wire(edge.label_id);
    let inline = label.and_then(|label_id| execution.resolved_edge_label_inline_schema(label_id));

    let mut inline_property: Option<Value> = None;
    let mut sidecar = Vec::new();

    let mut values = resolve_mutation_properties(execution, fields)?;
    keep_edge_values(execution.declared_numbers(), label, &mut values);
    for (property_id, value) in values {
        if let Some(ref schema) = inline
            && property_id == schema.property_id()
        {
            if inline_property.is_some() {
                return Err(PlanMutationError::DuplicateInlinePropertyAssignment {
                    property: property_name_or_id(execution, schema.property_id()),
                });
            }
            inline_property = Some(value);
            continue;
        }
        sidecar.push((property_id, value));
    }

    let inline_property_bytes = if let Some(schema) = inline {
        let expected_inline_id = schema.property_id();
        let profile = execution.resolved_edge_inline_property_profile(label.unwrap());
        let Some(value) = inline_property else {
            if schema.is_struct() {
                return Err(PlanMutationError::UnsupportedInlineStructMutation {
                    label: label
                        .and_then(|id| execution.resolved_edge_label_name(id))
                        .unwrap_or_default(),
                    property: property_name_or_id(execution, expected_inline_id),
                });
            }
            return Err(PlanMutationError::MissingRequiredInlineProperty {
                label: label
                    .and_then(|id| execution.resolved_edge_label_name(id))
                    .unwrap_or_default(),
                property: property_name_or_id(execution, expected_inline_id),
            });
        };
        if matches!(value, Value::Null) {
            return Err(PlanMutationError::NullInlineProperty {
                property: property_name_or_id(execution, expected_inline_id),
            });
        }
        Some(match schema {
            ResolvedInlineSchema::Scalar { .. } => {
                encode_edge_inline_property_scalar(&profile, &value).map_err(|err| {
                    PlanMutationError::InvalidInlinePropertyValue {
                        property: property_name_or_id(execution, expected_inline_id),
                        reason: err.to_string(),
                    }
                })?
            }
            ResolvedInlineSchema::Struct { fields, .. } => encode_inline_struct_value(
                &fields,
                &value,
                &profile,
                &property_name_or_id(execution, expected_inline_id),
            )?,
        })
    } else {
        None
    };

    Ok((
        inline_property_bytes,
        validate_sidecar_properties(execution, sidecar)?,
    ))
}

fn insert_directed_edge_with_inline(
    store: &GraphStore,
    source: VertexId,
    target: VertexId,
    label: Option<EdgeLabelId>,
    inline_property: Option<&InlineScalarProperty>,
    sidecar_properties: Vec<(PropertyId, Value)>,
    mutation_id: MutationId,
) -> Result<EdgeHandle, PlanMutationError> {
    if let Some(inline_property_bytes) = inline_property {
        GraphMutationExecutor::insert_directed_edge_with_inline_property_bytes(
            store,
            source,
            target,
            label,
            &inline_property_bytes.inline_property_bytes,
            sidecar_properties,
            mutation_id,
        )
        .map_err(PlanMutationError::from)
    } else {
        GraphMutationExecutor::insert_directed_edge_with(
            store,
            source,
            target,
            label,
            sidecar_properties,
            mutation_id,
        )
        .map_err(PlanMutationError::from)
    }
}

fn insert_undirected_edge_with_inline(
    store: &GraphStore,
    endpoint_a: VertexId,
    endpoint_b: VertexId,
    label: Option<EdgeLabelId>,
    inline_property: Option<&InlineScalarProperty>,
    sidecar_properties: Vec<(PropertyId, Value)>,
    mutation_id: MutationId,
) -> Result<EdgeHandle, PlanMutationError> {
    if let Some(inline_property_bytes) = inline_property {
        GraphMutationExecutor::insert_undirected_edge_with_inline_property_bytes(
            store,
            endpoint_a,
            endpoint_b,
            label,
            &inline_property_bytes.inline_property_bytes,
            sidecar_properties,
            mutation_id,
        )
        .map_err(PlanMutationError::from)
    } else {
        GraphMutationExecutor::insert_undirected_edge_with(
            store,
            endpoint_a,
            endpoint_b,
            label,
            sidecar_properties,
            mutation_id,
        )
        .map_err(PlanMutationError::from)
    }
}

/// Gives each property the Router resolved as inline on vertices its column before anything is
/// written, so its values go there (ADR 0150).
fn declare_vertex_columns(
    store: &GraphStore,
    execution: &GqlExecutionContext,
) -> Result<(), PlanMutationError> {
    for column in &execution.vertex_columns {
        store.declare_vertex_column(column.property_id, column.profile.clone())?;
    }
    Ok(())
}

fn property_name_or_id(execution: &GqlExecutionContext, property_id: PropertyId) -> String {
    execution
        .resolved_properties
        .as_ref()
        .and_then(|table| table.name(property_id))
        .map_or_else(|| property_id.raw().to_string(), str::to_owned)
}

fn label_name_or_id(execution: &GqlExecutionContext, label_id: EdgeLabelId) -> String {
    execution
        .resolved_edge_label_name(label_id)
        .unwrap_or_else(|| label_id.raw().to_string())
}

fn resolve_vertex_labels(
    execution: &GqlExecutionContext,
    labels: &[leaph_gql_planner::NodeLabelRef],
) -> Result<Vec<VertexLabelId>, PlanMutationError> {
    labels
        .iter()
        .map(|label| {
            execution
                .resolved_vertex_label_id(label.as_ref())
                .ok_or_else(|| PlanMutationError::MissingResolvedLabel {
                    namespace: "node",
                    name: label.to_string(),
                })
        })
        .collect()
}

/// Refuses an edge with `label` from `from` to `to` that the graph type does not let the label
/// connect (the endpoints the Router resolved into the label's entry).
/// An end of an edge a row inserts: a vertex of this shard, or a vertex of another shard the
/// write's read prefix walked to (ADR 0168), with the labels it carried when it carried them.
enum EdgeEnd<'a> {
    Local(VertexId),
    Remote(GlobalVertexId, Option<&'a [VertexLabelId]>),
}

fn edge_end<'a>(
    bindings: &'a PlanMutationBindings,
    variable: &str,
) -> Result<EdgeEnd<'a>, PlanMutationError> {
    if let Some(vertex) = bindings.vertices.get(variable) {
        return Ok(EdgeEnd::Local(*vertex));
    }
    match bindings.carried.get(variable) {
        Some(crate::plan::query::PlanBinding::RemoteVertex(vertex)) => {
            Ok(EdgeEnd::Remote(*vertex, None))
        }
        Some(crate::plan::query::PlanBinding::Carried(element)) => element
            .vertex()
            .map(|vertex| EdgeEnd::Remote(vertex, Some(element.labels())))
            .ok_or_else(|| PlanMutationError::MissingVertexBinding {
                variable: variable.to_owned(),
            }),
        _ => Err(PlanMutationError::MissingVertexBinding {
            variable: variable.to_owned(),
        }),
    }
}

/// Whether an inserted edge has a direction.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Directedness {
    Directed,
    Undirected,
}

impl Directedness {
    const fn of(direction: EdgeDirection) -> Self {
        match direction {
            EdgeDirection::Undirected => Self::Undirected,
            _ => Self::Directed,
        }
    }
}

/// An edge a row inserts between a vertex of this shard and one of another shard.
struct EdgeAcross<'a> {
    /// Its source and target (its two ends when undirected).
    ends: (EdgeEnd<'a>, EdgeEnd<'a>),
    undirected: Directedness,
    label: Option<EdgeLabelId>,
    inline_property: Option<&'a InlineScalarProperty>,
}

/// Insert the home copy of an edge across shards here, pinning its mirror for the other shard
/// (ADR 0161). The write's rows come to the shard of the edge's home copy (ADR 0168).
fn insert_edge_across(
    store: &GraphStore,
    execution: &GqlExecutionContext,
    edge: EdgeAcross<'_>,
    sidecar_properties: Vec<(PropertyId, Value)>,
    mutation_id: MutationId,
) -> Result<Option<EdgeHandle>, PlanMutationError> {
    use crate::facade::RemoteEdgeEnds;
    let (from, to) = edge.ends;
    let labels = |end: &EdgeEnd<'_>| match end {
        EdgeEnd::Local(vertex) => Some(store.vertex_labels(*vertex)),
        EdgeEnd::Remote(_, labels) => labels.map(<[VertexLabelId]>::to_vec),
    };
    if let Some(entry) = edge
        .label
        .and_then(|label| execution.resolved_edge_label(label))
        && !entry.endpoints.is_empty()
    {
        let (Some(from_labels), Some(to_labels)) = (labels(&from), labels(&to)) else {
            return Err(PlanMutationError::UnsupportedOp(
                "an edge whose label constrains its ends needs the labels of the end on another \
                 shard",
            ));
        };
        if !entry.admits(&from_labels, &to_labels) {
            return Err(PlanMutationError::EdgeEndpointLabels {
                edge_label: entry.name.clone(),
            });
        }
    }
    let ends = match (edge.undirected, from, to) {
        (Directedness::Directed, EdgeEnd::Local(source), EdgeEnd::Remote(target, _)) => {
            RemoteEdgeEnds::Outgoing { source, target }
        }
        (Directedness::Directed, EdgeEnd::Remote(source, _), EdgeEnd::Local(target)) => {
            RemoteEdgeEnds::Incoming { source, target }
        }
        (Directedness::Undirected, EdgeEnd::Local(local), EdgeEnd::Remote(remote, _))
        | (Directedness::Undirected, EdgeEnd::Remote(remote, _), EdgeEnd::Local(local)) => {
            RemoteEdgeEnds::Undirected { local, remote }
        }
        // Both ends live elsewhere: the shard of its home copy inserts it.
        _ => return Ok(None),
    };
    if !store.holds_home_copy(ends) {
        // The shard of its home copy, which the row also went to, inserts it.
        return Ok(None);
    }
    let bytes = edge
        .inline_property
        .map_or(&[][..], |property| &property.inline_property_bytes[..]);
    let (handle, _) =
        store.insert_remote_edge(ends, edge.label, bytes, sidecar_properties, mutation_id)?;
    Ok(Some(handle))
}

/// The items of a write that change elements of this shard: another shard the row went to
/// writes the elements it carried here (ADR 0168).
fn written_here<'i, T: Clone>(
    items: &'i [T],
    bindings: &PlanMutationBindings,
    variable: fn(&T) -> &str,
) -> Cow<'i, [T]> {
    if items
        .iter()
        .all(|item| !bindings.carried.contains_key(variable(item)))
    {
        return Cow::Borrowed(items);
    }
    Cow::Owned(
        items
            .iter()
            .filter(|item| !bindings.carried.contains_key(variable(item)))
            .cloned()
            .collect(),
    )
}

fn set_item_variable(item: &SetPlanItem) -> &str {
    let (SetPlanItem::Property { variable, .. }
    | SetPlanItem::AllProperties { variable, .. }
    | SetPlanItem::Label { variable, .. }) = item;
    variable.as_ref()
}

fn remove_item_variable(item: &RemovePlanItem) -> &str {
    let (RemovePlanItem::Property { variable, .. } | RemovePlanItem::Label { variable, .. }) = item;
    variable.as_ref()
}

fn check_edge_endpoints(
    store: &GraphStore,
    execution: &GqlExecutionContext,
    label: Option<EdgeLabelId>,
    from: VertexId,
    to: VertexId,
) -> Result<(), PlanMutationError> {
    let Some(entry) = label.and_then(|label| execution.resolved_edge_label(label)) else {
        return Ok(());
    };
    if entry.endpoints.is_empty()
        || entry.admits(&store.vertex_labels(from), &store.vertex_labels(to))
    {
        return Ok(());
    }
    Err(PlanMutationError::EdgeEndpointLabels {
        edge_label: entry.name.clone(),
    })
}

/// Refuses taking `label` off `vertex` when an edge at the vertex would then connect vertices
/// its label's graph type does not allow. Only the edge labels whose endpoints name `label` are
/// looked at; an edge to a vertex on another shard is not, since its labels are not here.
fn check_label_removal(
    store: &GraphStore,
    execution: &GqlExecutionContext,
    vertex: VertexId,
    label: VertexLabelId,
) -> Result<(), PlanMutationError> {
    let Some(table) = &execution.resolved_labels else {
        return Ok(());
    };
    let constrained: Vec<&ResolvedEdgeLabel> = table
        .edges()
        .iter()
        .filter(|entry| entry.endpoints.iter().any(|pair| pair.mentions(label)))
        .collect();
    if constrained.is_empty() {
        return Ok(());
    }
    let remaining: Vec<VertexLabelId> = store
        .vertex_labels(vertex)
        .into_iter()
        .filter(|kept| *kept != label)
        .collect();
    let rule = |edge: &Edge| {
        let id = EdgeLabelId::from_raw(edge.label_id);
        constrained.iter().copied().find(|entry| entry.id == id)
    };
    let neighbour = |edge: &Edge| {
        (!edge.target.is_remote() && !edge.target.is_tombstone())
            .then(|| store.vertex_labels(edge.target.local_id()))
    };
    let broken = |entry: &ResolvedEdgeLabel| PlanMutationError::EdgeEndpointLabels {
        edge_label: entry.name.clone(),
    };
    for edge in store.directed_out_edges(vertex)? {
        if let (Some(entry), Some(other)) = (rule(&edge), neighbour(&edge))
            && !entry.admits(&remaining, &other)
        {
            return Err(broken(entry));
        }
    }
    for edge in store
        .directed_in_edges(vertex)?
        .into_iter()
        .chain(store.undirected_edges(vertex)?)
    {
        if let (Some(entry), Some(other)) = (rule(&edge), neighbour(&edge))
            && !entry.admits(&other, &remaining)
        {
            return Err(broken(entry));
        }
    }
    Ok(())
}

fn resolve_edge_label(
    execution: &GqlExecutionContext,
    label: Option<&leaph_gql_planner::EdgeLabelRef>,
) -> Result<Option<EdgeLabelId>, PlanMutationError> {
    label
        .map(|label| {
            execution
                .resolved_edge_label_id(label.as_ref())
                .ok_or_else(|| PlanMutationError::MissingResolvedLabel {
                    namespace: "edge",
                    name: label.to_string(),
                })
        })
        .transpose()
}

fn resolve_property_id(
    execution: &GqlExecutionContext,
    name: &str,
) -> Result<PropertyId, PlanMutationError> {
    execution
        .resolved_property_id(name)
        .ok_or_else(|| PlanMutationError::MissingResolvedProperty {
            name: name.to_owned(),
        })
}

fn resolve_mutation_properties(
    execution: &GqlExecutionContext,
    properties: impl IntoIterator<Item = (impl AsRef<str>, Value)>,
) -> Result<Vec<(PropertyId, Value)>, PlanMutationError> {
    properties
        .into_iter()
        .map(|(name, value)| resolve_property_id(execution, name.as_ref()).map(|id| (id, value)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::EdgeHandle;
    use super::*;
    use crate::facade::canonical_undirected_owner;
    use crate::gql_execution_context::GqlExecutionContext;
    use crate::test_labels::install_test_edge_inline_property_profile;
    use gleaph_graph_kernel::entry::{EdgeSlotIndex, PropertyId, TaggedEdgeLabelId};
    use leaph_gql::ast::{BinaryOp, CmpOp, Expr, ExprKind, TruthValue, UnaryOp};
    use leaph_gql::{ExtensionValue, Value};
    use leaph_gql_planner::plan::PropertyAssignment;
    use std::{any::Any, fmt};

    /// A write declares the vertex columns the Router resolved before it writes, so the value
    /// goes to the column.
    #[test]
    fn a_write_declares_its_vertex_columns_first() {
        use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
        use gleaph_graph_kernel::plan_exec::{
            ResolvedProperty, ResolvedPropertyTable, ResolvedVertexColumn,
        };

        let store = GraphStore::new();
        let population = PropertyId::from_raw(77);
        let execution = GqlExecutionContext {
            resolved_properties: Some(
                gleaph_graph_kernel::name_index::PropertyIndex::try_from(ResolvedPropertyTable {
                    properties: vec![ResolvedProperty {
                        name: "population".into(),
                        id: population,
                    }],
                    declared_numbers: vec![],
                })
                .expect("properties"),
            ),
            vertex_columns: vec![ResolvedVertexColumn {
                property_id: population,
                profile: EdgeInlinePropertyProfile {
                    byte_width: 8,
                    encoding: EdgeInlinePropertyEncoding::RawI64,
                },
            }],
            ..GqlExecutionContext::default()
        };
        let plan = PhysicalPlan::from_ops(vec![PlanOp::InsertVertex {
            variable: Some("c".into()),
            labels: vec!["City".into()],
            properties: vec![PropertyAssignment {
                name: "population".into(),
                value: Expr::new(ExprKind::Literal(Value::Int64(1_400))),
            }],
        }]);
        let bindings = store
            .execute_plan_mutations(&plan, execution)
            .expect("execute plan mutations");
        assert!(
            crate::facade::stable::VERTEX_COLUMNS
                .with_borrow(|columns| columns.get(population).is_some()),
            "the column is declared"
        );
        assert_eq!(
            store.vertex_property(bindings.vertices["c"], population),
            Some(Value::Int64(1_400))
        );
    }

    #[test]
    fn executes_insert_vertex_and_edge_ops() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec!["Person".into()],
                properties: vec![PropertyAssignment {
                    name: "name".into(),
                    value: Expr::new(ExprKind::Literal(Value::Text("Alice".into()))),
                }],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec!["Person".into()],
                properties: vec![PropertyAssignment {
                    name: "name".into(),
                    value: Expr::new(ExprKind::Literal(Value::Text("Bob".into()))),
                }],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["KNOWS".into()],
                properties: vec![PropertyAssignment {
                    name: "since".into(),
                    value: Expr::new(ExprKind::Literal(Value::Int64(2026))),
                }],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("execute plan mutations");

        let a = bindings.vertices["a"];
        let b = bindings.vertices["b"];
        let edge = bindings.edges["e"];
        let name = crate::test_labels::property_id_for_name("name");
        let since = crate::test_labels::property_id_for_name("since");

        assert_eq!(
            store.vertex_property(a, name),
            Some(Value::Text("Alice".into()))
        );
        assert_eq!(edge.owner_vertex_id, a);
        assert_eq!(
            store
                .edge_property(edge.occurrence(EdgeOrientation::Forward), since)
                .unwrap(),
            Some(Value::Int64(2026))
        );
        assert!(
            store
                .directed_out_edges(a)
                .unwrap()
                .iter()
                .any(|candidate| {
                    candidate.neighbor_vid() == b
                        && candidate.edge_slot_index
                            == EdgeSlotIndex::from_raw(edge.slot_index.raw())
                })
        );
    }

    #[test]
    fn parameters_can_supply_property_values() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![PlanOp::InsertVertex {
            variable: Some("n".into()),
            labels: vec!["Person".into()],
            properties: vec![PropertyAssignment {
                name: "name".into(),
                value: Expr::new(ExprKind::Parameter("name".into())),
            }],
        }]);
        let mut parameters = BTreeMap::new();
        parameters.insert("name".to_owned(), Value::Text("Ada".into()));

        let bindings = execute_ops(
            &store,
            plan.ops(),
            &parameters,
            GqlExecutionContext::default(),
        )
        .expect("execute with params");
        let property = crate::test_labels::property_id_for_name("name");

        assert_eq!(
            store.vertex_property(bindings.vertices["n"], property),
            Some(Value::Text("Ada".into()))
        );
    }

    #[test]
    fn set_properties_updates_vertex_and_edge_bindings() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec![],
                properties: vec![],
            },
            PlanOp::SetProperties {
                items: vec![
                    SetPlanItem::Property {
                        variable: "a".into(),
                        property: "name".into(),
                        value: Expr::new(ExprKind::Literal(Value::Text("Alice".into()))),
                    },
                    SetPlanItem::Property {
                        variable: "e".into(),
                        property: "weight".into(),
                        value: Expr::new(ExprKind::Literal(Value::Int64(7))),
                    },
                ],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("execute set properties");
        let name = crate::test_labels::property_id_for_name("name");
        let weight = crate::test_labels::property_id_for_name("weight");
        let edge = bindings.edges["e"];

        assert_eq!(
            store.vertex_property(bindings.vertices["a"], name),
            Some(Value::Text("Alice".into()))
        );
        assert_eq!(
            store
                .edge_property(edge.occurrence(EdgeOrientation::Forward), weight)
                .unwrap(),
            Some(Value::Int64(7))
        );
    }

    #[test]
    fn remove_properties_removes_vertex_and_edge_properties() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![PropertyAssignment {
                    name: "name".into(),
                    value: Expr::new(ExprKind::Literal(Value::Text("Alice".into()))),
                }],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec![],
                properties: vec![PropertyAssignment {
                    name: "weight".into(),
                    value: Expr::new(ExprKind::Literal(Value::Int64(7))),
                }],
            },
            PlanOp::RemoveProperties {
                items: vec![
                    RemovePlanItem::Property {
                        variable: "a".into(),
                        property: "name".into(),
                    },
                    RemovePlanItem::Property {
                        variable: "e".into(),
                        property: "weight".into(),
                    },
                    RemovePlanItem::Property {
                        variable: "a".into(),
                        property: "missing_property_is_noop".into(),
                    },
                ],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("execute remove properties");
        let name = crate::test_labels::property_id_for_name("name");
        let weight = crate::test_labels::property_id_for_name("weight");
        let edge = bindings.edges["e"];

        assert_eq!(store.vertex_property(bindings.vertices["a"], name), None);
        assert_eq!(
            store
                .edge_property(edge.occurrence(EdgeOrientation::Forward), weight)
                .unwrap(),
            None
        );
    }

    #[test]
    fn set_all_properties_replaces_vertex_properties() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![
                    PropertyAssignment {
                        name: "name".into(),
                        value: Expr::new(ExprKind::Literal(Value::Text("Alice".into()))),
                    },
                    PropertyAssignment {
                        name: "stale".into(),
                        value: Expr::new(ExprKind::Literal(Value::Bool(true))),
                    },
                ],
            },
            PlanOp::SetProperties {
                items: vec![SetPlanItem::AllProperties {
                    variable: "a".into(),
                    value: Expr::new(ExprKind::RecordLiteral(vec![
                        (
                            "name".into(),
                            Expr::new(ExprKind::Literal(Value::Text("Bob".into()))),
                        ),
                        ("age".into(), Expr::new(ExprKind::Literal(Value::Int64(42)))),
                    ])),
                    write: PropertyMapWrite::Replace,
                }],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("execute set all properties");
        let vertex_id = bindings.vertices["a"];
        let name = crate::test_labels::property_id_for_name("name");
        let age = crate::test_labels::property_id_for_name("age");
        let stale = crate::test_labels::property_id_for_name("stale");

        assert_eq!(
            store.vertex_property(vertex_id, name),
            Some(Value::Text("Bob".into()))
        );
        assert_eq!(
            store.vertex_property(vertex_id, age),
            Some(Value::Int64(42))
        );
        assert_eq!(store.vertex_property(vertex_id, stale), None);
    }

    #[test]
    fn set_all_properties_replaces_edge_properties() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec![],
                properties: vec![
                    PropertyAssignment {
                        name: "weight".into(),
                        value: Expr::new(ExprKind::Literal(Value::Int64(7))),
                    },
                    PropertyAssignment {
                        name: "stale".into(),
                        value: Expr::new(ExprKind::Literal(Value::Text("old".into()))),
                    },
                ],
            },
            PlanOp::SetProperties {
                items: vec![SetPlanItem::AllProperties {
                    variable: "e".into(),
                    value: Expr::new(ExprKind::RecordLiteral(vec![(
                        "weight".into(),
                        Expr::new(ExprKind::Literal(Value::Int64(9))),
                    )])),
                    write: PropertyMapWrite::Replace,
                }],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("execute edge set all properties");
        let edge = bindings.edges["e"];
        let weight = crate::test_labels::property_id_for_name("weight");
        let stale = crate::test_labels::property_id_for_name("stale");

        assert_eq!(
            store
                .edge_property(edge.occurrence(EdgeOrientation::Forward), weight)
                .unwrap(),
            Some(Value::Int64(9))
        );
        assert_eq!(
            store
                .edge_property(edge.occurrence(EdgeOrientation::Forward), stale)
                .unwrap(),
            None
        );
    }

    #[test]
    fn set_runs_write_each_property_with_the_last_value_winning() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("v".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("w".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "v".into(),
                dst: "w".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec![],
                properties: vec![],
            },
            PlanOp::SetProperties {
                items: vec![
                    SetPlanItem::Property {
                        variable: "v".into(),
                        property: "run_a".into(),
                        value: Expr::new(ExprKind::Literal(Value::Int64(1))),
                    },
                    SetPlanItem::Property {
                        variable: "v".into(),
                        property: "run_b".into(),
                        value: Expr::new(ExprKind::Literal(Value::Text("two".into()))),
                    },
                    SetPlanItem::Property {
                        variable: "v".into(),
                        property: "run_a".into(),
                        value: Expr::new(ExprKind::Literal(Value::Int64(3))),
                    },
                    SetPlanItem::Property {
                        variable: "e".into(),
                        property: "run_a".into(),
                        value: Expr::new(ExprKind::Literal(Value::Int64(4))),
                    },
                    SetPlanItem::Property {
                        variable: "e".into(),
                        property: "run_b".into(),
                        value: Expr::new(ExprKind::Literal(Value::Int64(5))),
                    },
                ],
            },
        ]);
        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("execute set runs");
        let id = |name| crate::test_labels::property_id_for_name(name);
        let vertex = bindings.vertices["v"];
        assert_eq!(
            store.vertex_property(vertex, id("run_a")),
            Some(Value::Int64(3))
        );
        assert_eq!(
            store.vertex_property(vertex, id("run_b")),
            Some(Value::Text("two".into()))
        );
        let edge = bindings.edges["e"].occurrence(EdgeOrientation::Forward);
        assert_eq!(
            store.edge_property(edge, id("run_a")).unwrap(),
            Some(Value::Int64(4))
        );
        assert_eq!(
            store.edge_property(edge, id("run_b")).unwrap(),
            Some(Value::Int64(5))
        );
    }

    #[test]
    fn set_all_properties_empty_record_clears_properties() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![PropertyAssignment {
                    name: "name".into(),
                    value: Expr::new(ExprKind::Literal(Value::Text("Alice".into()))),
                }],
            },
            PlanOp::SetProperties {
                items: vec![SetPlanItem::AllProperties {
                    variable: "a".into(),
                    value: Expr::new(ExprKind::RecordLiteral(vec![])),
                    write: PropertyMapWrite::Replace,
                }],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("execute set empty properties");
        let vertex_id = bindings.vertices["a"];

        assert!(store.vertex_properties(vertex_id).is_empty());
    }

    #[test]
    fn set_all_properties_rejects_non_record_value() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::SetProperties {
                items: vec![SetPlanItem::AllProperties {
                    variable: "a".into(),
                    value: Expr::new(ExprKind::Literal(Value::Int64(1))),
                    write: PropertyMapWrite::Replace,
                }],
            },
        ]);

        let err = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect_err("non-record replacement should fail");

        assert!(matches!(
            err,
            PlanMutationError::InvalidPropertyReplacement { variable } if variable == "a"
        ));
    }

    #[test]
    fn set_and_remove_vertex_labels() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec!["Person".into()],
                properties: vec![],
            },
            PlanOp::SetProperties {
                items: vec![SetPlanItem::Label {
                    variable: "a".into(),
                    label: "Employee".into(),
                }],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("execute set label");
        let person = crate::test_labels::vertex_label_id_for_name("Person");
        let employee = crate::test_labels::vertex_label_id_for_name("Employee");
        let vertex_id = bindings.vertices["a"];

        let labels = store.vertex_labels(vertex_id);
        assert!(labels.contains(&person));
        assert!(labels.contains(&employee));
        assert_eq!(labels.len(), 2);

        let remove = PhysicalPlan::from_ops(vec![PlanOp::RemoveProperties {
            items: vec![
                RemovePlanItem::Label {
                    variable: "a".into(),
                    label: "Person".into(),
                },
                RemovePlanItem::Label {
                    variable: "a".into(),
                    label: "MissingLabelIsNoop".into(),
                },
            ],
        }]);
        let mut existing_bindings = bindings;
        execute_ops_with_bindings(
            &store,
            remove.ops(),
            &BTreeMap::new(),
            GqlExecutionContext::default(),
            &mut existing_bindings,
        )
        .expect("execute remove label");

        assert_eq!(store.vertex_labels(vertex_id), vec![employee]);
    }

    #[test]
    fn remove_label_dispatches_vector_remove_for_fell_out_index() {
        let store = GraphStore::new();
        store
            .set_federation_routing(Some(crate::facade::FederationRouting {
                router_canister: candid::Principal::management_canister(),
                index_canister: candid::Principal::management_canister(),
                shard_id: gleaph_graph_kernel::federation::ShardId::new(0),
                vector_canister: Some(candid::Principal::management_canister()),
                text_targets: Default::default(),
            }))
            .expect("set routing");
        crate::index::vector_pending::clear_pending();

        let plan = PhysicalPlan::from_ops(vec![PlanOp::InsertVertex {
            variable: Some("a".into()),
            labels: vec!["Person".into()],
            properties: vec![],
        }]);
        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("insert vertex");
        let person = crate::test_labels::vertex_label_id_for_name("Person");

        // Inject a vector catalog with an index scoped to the "Person" label (ADR 0064).
        // Removing the label makes the vertex fall out of that index.
        let _guard = crate::index::vector_catalog_context::enter_indexed(&[
            gleaph_graph_kernel::vector_index::IndexedEmbeddingSpec {
                embedding_name_id: 1,
                index_id: 7,
                kind: gleaph_graph_kernel::vector_index::VectorIndexKind::IvfFlat,
                metric: gleaph_graph_kernel::vector_index::VectorMetric::L2Squared,
                encoding: gleaph_graph_kernel::vector_index::VectorEncoding::F32,
                dims: 2,
                labels: vec![person],
                late: None,
            },
        ]);

        let remove = PhysicalPlan::from_ops(vec![PlanOp::RemoveProperties {
            items: vec![RemovePlanItem::Label {
                variable: "a".into(),
                label: "Person".into(),
            }],
        }]);
        let mut existing_bindings = bindings;
        execute_ops_with_bindings(
            &store,
            remove.ops(),
            &BTreeMap::new(),
            GqlExecutionContext::default(),
            &mut existing_bindings,
        )
        .expect("execute remove label");

        let ops = crate::index::vector_pending::pending_snapshot();
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].index_id, 7);
        assert!(ops[0].remove);
        assert!(ops[0].bytes.is_empty());
        crate::index::vector_pending::clear_pending();
        store.set_federation_routing(None).expect("clear routing");
    }

    #[test]
    fn label_stats_delta_tracks_vertex_and_edge_inserts() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec!["TelemetryPerson".into()],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec!["TelemetryPerson".into()],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["TelemetryRel".into()],
                properties: vec![],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("execute insert telemetry plan");
        assert_eq!(
            bindings.label_stats_delta.vertex,
            vec![(
                crate::test_labels::vertex_label_id_for_name("TelemetryPerson"),
                2
            )]
        );
        assert_eq!(
            bindings.label_stats_delta.edge,
            vec![(
                crate::test_labels::edge_label_id_for_name("TelemetryRel"),
                1
            )]
        );
    }

    #[test]
    fn label_stats_delta_tracks_set_remove_and_noops() {
        let store = GraphStore::new();
        let vertex_id = store
            .insert_vertex_named(["TelemetryBase"], Vec::<(&str, Value)>::new())
            .expect("insert vertex");
        let mut bindings = PlanMutationBindings::default();
        bindings.vertices.insert("a".into(), vertex_id);
        let ops = vec![
            PlanOp::SetProperties {
                items: vec![
                    SetPlanItem::Label {
                        variable: "a".into(),
                        label: "TelemetryAdded".into(),
                    },
                    SetPlanItem::Label {
                        variable: "a".into(),
                        label: "TelemetryAdded".into(),
                    },
                ],
            },
            PlanOp::RemoveProperties {
                items: vec![
                    RemovePlanItem::Label {
                        variable: "a".into(),
                        label: "TelemetryBase".into(),
                    },
                    RemovePlanItem::Label {
                        variable: "a".into(),
                        label: "TelemetryMissing".into(),
                    },
                ],
            },
        ];

        execute_ops_with_bindings(
            &store,
            &ops,
            &BTreeMap::new(),
            GqlExecutionContext::default(),
            &mut bindings,
        )
        .expect("execute set/remove telemetry ops");
        assert_eq!(
            bindings.label_stats_delta.vertex,
            vec![
                (
                    crate::test_labels::vertex_label_id_for_name("TelemetryAdded"),
                    1
                ),
                (
                    crate::test_labels::vertex_label_id_for_name("TelemetryBase"),
                    -1
                ),
            ]
        );
        assert!(bindings.label_stats_delta.edge.is_empty());
    }

    #[test]
    fn label_stats_delta_tracks_delete_edge() {
        let store = GraphStore::new();
        let a = store
            .insert_vertex_named(["TelemetryDeleteA"], Vec::<(&str, Value)>::new())
            .expect("insert a");
        let b = store
            .insert_vertex_named(["TelemetryDeleteB"], Vec::<(&str, Value)>::new())
            .expect("insert b");
        let edge = store
            .insert_directed_edge_named(
                a,
                b,
                Some("TelemetryDeleteRel"),
                Vec::<(&str, Value)>::new(),
            )
            .expect("insert edge");
        let mut bindings = PlanMutationBindings::default();
        bindings.edges.insert("e".into(), edge);

        execute_ops_with_bindings(
            &store,
            &[PlanOp::DeleteEdge {
                variable: "e".into(),
            }],
            &BTreeMap::new(),
            GqlExecutionContext::default(),
            &mut bindings,
        )
        .expect("delete edge telemetry");
        assert_eq!(
            bindings.label_stats_delta.edge,
            vec![(
                crate::test_labels::edge_label_id_for_name("TelemetryDeleteRel"),
                -1
            )]
        );
    }

    #[test]
    fn label_stats_delta_tracks_detach_delete_vertex_and_incident_edges() {
        let store = GraphStore::new();
        let a = store
            .insert_vertex_named(["TelemetryDetachA"], Vec::<(&str, Value)>::new())
            .expect("insert a");
        let b = store
            .insert_vertex_named(["TelemetryDetachB"], Vec::<(&str, Value)>::new())
            .expect("insert b");
        store
            .insert_directed_edge_named(
                a,
                b,
                Some("TelemetryDetachRel"),
                Vec::<(&str, Value)>::new(),
            )
            .expect("a->b");
        let mut bindings = PlanMutationBindings::default();
        bindings.vertices.insert("a".into(), a);

        execute_ops_with_bindings(
            &store,
            &[PlanOp::DetachDeleteVertex {
                variable: "a".into(),
            }],
            &BTreeMap::new(),
            GqlExecutionContext::default(),
            &mut bindings,
        )
        .expect("detach delete telemetry");
        assert_eq!(
            bindings.label_stats_delta.vertex,
            vec![(
                crate::test_labels::vertex_label_id_for_name("TelemetryDetachA"),
                -1
            )]
        );
        assert_eq!(
            bindings.label_stats_delta.edge,
            vec![(
                crate::test_labels::edge_label_id_for_name("TelemetryDetachRel"),
                -1
            )]
        );
    }

    #[test]
    fn delete_captures_release_for_constrained_property() {
        let store = GraphStore::new();
        let vid = store
            .insert_vertex_named(["RelUser"], vec![("email", Value::Text("a@x".into()))])
            .expect("insert constrained vertex");
        let expected_owner = store
            .path_vertex_element_id(&ElementIdEncodingKey::host_test_fixture(), vid)
            .expect("owner id")
            .to_bytes()
            .to_vec();
        let constrained = vec![ConstrainedPropertyDispatch {
            vertex_label_id: crate::test_labels::vertex_label_id_for_name("RelUser"),
            property_id: crate::test_labels::property_id_for_name("email"),
            constraint_id: ConstraintNameId::from_raw(1),
        }];
        let mut bindings = PlanMutationBindings::default();

        collect_vertex_delete_label_deltas(
            &store,
            &ElementIdEncodingKey::host_test_fixture(),
            vid,
            false,
            &constrained,
            &[],
            &mut bindings,
        )
        .expect("collect release");

        let expected_value = match encode_unique_value(&Value::Text("a@x".into())) {
            UniqueKeyOutcome::Claim(bytes) => bytes,
            other => panic!("expected a claim, got {other:?}"),
        };
        assert_eq!(bindings.released_unique_values.len(), 1);
        let release = &bindings.released_unique_values[0];
        assert_eq!(release.constraint_id, ConstraintNameId::from_raw(1));
        assert_eq!(
            release.encoded_value, expected_value,
            "release must carry the same canonical key the Acquire reserved"
        );
        assert_eq!(
            release.owner_element_id, expected_owner,
            "release owner must be the deleted vertex's canonical id"
        );
    }

    #[test]
    fn delete_of_absent_constrained_property_captures_no_release() {
        // The vertex carries the constrained label but not the constrained property, so no value was
        // ever reserved — nothing to release.
        let store = GraphStore::new();
        let vid = store
            .insert_vertex_named(["RelUser2"], vec![("name", Value::Text("x".into()))])
            .expect("insert");
        let constrained = vec![ConstrainedPropertyDispatch {
            vertex_label_id: crate::test_labels::vertex_label_id_for_name("RelUser2"),
            property_id: crate::test_labels::property_id_for_name("email"),
            constraint_id: ConstraintNameId::from_raw(1),
        }];
        let mut bindings = PlanMutationBindings::default();

        collect_vertex_delete_label_deltas(
            &store,
            &ElementIdEncodingKey::host_test_fixture(),
            vid,
            false,
            &constrained,
            &[],
            &mut bindings,
        )
        .expect("collect");

        assert!(
            bindings.released_unique_values.is_empty(),
            "absent constrained property must not capture a release"
        );
    }

    #[test]
    fn remove_property_captures_release_for_constrained_value() {
        // ADR 0030: `REMOVE n.email` on a constrained property frees its reserved value.
        let store = GraphStore::new();
        let vid = store
            .insert_vertex_named(
                ["RelRemoveProp"],
                vec![("email", Value::Text("a@x".into()))],
            )
            .expect("insert constrained vertex");
        let expected_owner = store
            .path_vertex_element_id(&ElementIdEncodingKey::host_test_fixture(), vid)
            .expect("owner id")
            .to_bytes()
            .to_vec();
        let email = crate::test_labels::property_id_for_name("email");
        let constrained = vec![ConstrainedPropertyDispatch {
            vertex_label_id: crate::test_labels::vertex_label_id_for_name("RelRemoveProp"),
            property_id: email,
            constraint_id: ConstraintNameId::from_raw(7),
        }];
        let mut bindings = PlanMutationBindings::default();

        let mut owner_cache: Option<Vec<u8>> = None;
        capture_remove_property_releases(
            &store,
            &ElementIdEncodingKey::host_test_fixture(),
            vid,
            email,
            &constrained,
            &mut owner_cache,
            &mut bindings.released_unique_values,
        );

        assert_eq!(bindings.released_unique_values.len(), 1);
        let release = &bindings.released_unique_values[0];
        assert_eq!(release.constraint_id, ConstraintNameId::from_raw(7));
        assert_eq!(release.owner_element_id, expected_owner);
    }

    #[test]
    fn remove_property_for_unconstrained_label_captures_no_release() {
        // The vertex holds `email` but not the label the constraint is defined on, so the value was
        // never reserved under this constraint — removing it frees nothing.
        let store = GraphStore::new();
        let vid = store
            .insert_vertex_named(
                ["RelRemovePropOther"],
                vec![("email", Value::Text("a@x".into()))],
            )
            .expect("insert");
        let email = crate::test_labels::property_id_for_name("email");
        let constrained = vec![ConstrainedPropertyDispatch {
            vertex_label_id: crate::test_labels::vertex_label_id_for_name("SomeOtherLabel"),
            property_id: email,
            constraint_id: ConstraintNameId::from_raw(7),
        }];
        let mut bindings = PlanMutationBindings::default();

        let mut owner_cache: Option<Vec<u8>> = None;
        capture_remove_property_releases(
            &store,
            &ElementIdEncodingKey::host_test_fixture(),
            vid,
            email,
            &constrained,
            &mut owner_cache,
            &mut bindings.released_unique_values,
        );

        assert!(bindings.released_unique_values.is_empty());
    }

    #[test]
    fn remove_label_captures_release_for_each_dropped_constraint() {
        // ADR 0030: dropping a label removes its `(label, property)` constraints, freeing
        // the value the vertex still holds.
        let store = GraphStore::new();
        let vid = store
            .insert_vertex_named(
                ["RelRemoveLabel"],
                vec![("email", Value::Text("a@x".into()))],
            )
            .expect("insert constrained vertex");
        let expected_owner = store
            .path_vertex_element_id(&ElementIdEncodingKey::host_test_fixture(), vid)
            .expect("owner id")
            .to_bytes()
            .to_vec();
        let label = crate::test_labels::vertex_label_id_for_name("RelRemoveLabel");
        let constrained = vec![ConstrainedPropertyDispatch {
            vertex_label_id: label,
            property_id: crate::test_labels::property_id_for_name("email"),
            constraint_id: ConstraintNameId::from_raw(9),
        }];
        let mut bindings = PlanMutationBindings::default();

        let mut owner_cache: Option<Vec<u8>> = None;
        capture_remove_label_releases(
            &store,
            &ElementIdEncodingKey::host_test_fixture(),
            vid,
            label,
            &constrained,
            &mut owner_cache,
            &mut bindings.released_unique_values,
        );

        assert_eq!(bindings.released_unique_values.len(), 1);
        assert_eq!(
            bindings.released_unique_values[0].owner_element_id,
            expected_owner
        );
    }

    #[test]
    fn remove_label_without_the_property_captures_no_release() {
        // Dropping the constrained label when the vertex never held the constrained property frees
        // nothing (no value was ever reserved).
        let store = GraphStore::new();
        let vid = store
            .insert_vertex_named(
                ["RelRemoveLabelNoProp"],
                vec![("name", Value::Text("x".into()))],
            )
            .expect("insert");
        let label = crate::test_labels::vertex_label_id_for_name("RelRemoveLabelNoProp");
        let constrained = vec![ConstrainedPropertyDispatch {
            vertex_label_id: label,
            property_id: crate::test_labels::property_id_for_name("email"),
            constraint_id: ConstraintNameId::from_raw(9),
        }];
        let mut bindings = PlanMutationBindings::default();

        let mut owner_cache: Option<Vec<u8>> = None;
        capture_remove_label_releases(
            &store,
            &ElementIdEncodingKey::host_test_fixture(),
            vid,
            label,
            &constrained,
            &mut owner_cache,
            &mut bindings.released_unique_values,
        );

        assert!(bindings.released_unique_values.is_empty());
    }

    #[test]
    fn label_stats_delta_collects_all_incident_edges_before_detach_delete() {
        let store = GraphStore::new();
        let a = store
            .insert_vertex_named(["TelemetryDetachCollectA"], Vec::<(&str, Value)>::new())
            .expect("insert a");
        let b = store
            .insert_vertex_named(["TelemetryDetachCollectB"], Vec::<(&str, Value)>::new())
            .expect("insert b");
        store
            .insert_directed_edge_named(
                a,
                b,
                Some("TelemetryDetachCollectRel"),
                Vec::<(&str, Value)>::new(),
            )
            .expect("a->b");
        store
            .insert_directed_edge_named(
                b,
                a,
                Some("TelemetryDetachCollectRel"),
                Vec::<(&str, Value)>::new(),
            )
            .expect("b->a");
        store
            .insert_undirected_edge_named(
                a,
                b,
                Some("TelemetryDetachCollectRel"),
                Vec::<(&str, Value)>::new(),
            )
            .expect("a-b");
        let mut bindings = PlanMutationBindings::default();

        collect_vertex_delete_label_deltas(
            &store,
            &ElementIdEncodingKey::host_test_fixture(),
            a,
            true,
            &[],
            &[],
            &mut bindings,
        )
        .expect("collect detach delete telemetry");

        assert_eq!(
            bindings.label_stats_delta.vertex,
            vec![(
                crate::test_labels::vertex_label_id_for_name("TelemetryDetachCollectA"),
                -1
            )]
        );
        assert_eq!(
            bindings.label_stats_delta.edge,
            vec![(
                crate::test_labels::edge_label_id_for_name("TelemetryDetachCollectRel"),
                -3
            )]
        );
    }

    #[test]
    fn evaluates_simple_arithmetic_property_expressions() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![PlanOp::InsertVertex {
            variable: Some("n".into()),
            labels: vec![],
            properties: vec![
                PropertyAssignment {
                    name: "score".into(),
                    value: Expr::new(ExprKind::BinaryOp {
                        left: Box::new(Expr::new(ExprKind::Literal(Value::Int64(4)))),
                        op: BinaryOp::Mul,
                        right: Box::new(Expr::new(ExprKind::BinaryOp {
                            left: Box::new(Expr::new(ExprKind::Parameter("base".into()))),
                            op: BinaryOp::Add,
                            right: Box::new(Expr::new(ExprKind::Literal(Value::Int64(3)))),
                        })),
                    }),
                },
                PropertyAssignment {
                    name: "name".into(),
                    value: Expr::new(ExprKind::BinaryOp {
                        left: Box::new(Expr::new(ExprKind::Literal(Value::Text("Ada".into())))),
                        op: BinaryOp::Add,
                        right: Box::new(Expr::new(ExprKind::Literal(Value::Text(
                            " Lovelace".into(),
                        )))),
                    }),
                },
                PropertyAssignment {
                    name: "negative".into(),
                    value: Expr::new(ExprKind::UnaryOp {
                        op: UnaryOp::Neg,
                        expr: Box::new(Expr::new(ExprKind::Literal(Value::Int64(9)))),
                    }),
                },
            ],
        }]);
        let mut parameters = BTreeMap::new();
        parameters.insert("base".to_owned(), Value::Int64(2));

        let bindings = execute_ops(
            &store,
            plan.ops(),
            &parameters,
            GqlExecutionContext::default(),
        )
        .expect("execute arithmetic");
        let vertex = bindings.vertices["n"];
        let score = crate::test_labels::property_id_for_name("score");
        let name = crate::test_labels::property_id_for_name("name");
        let negative = crate::test_labels::property_id_for_name("negative");

        assert_eq!(store.vertex_property(vertex, score), Some(Value::Int64(20)));
        assert_eq!(
            store.vertex_property(vertex, name),
            Some(Value::Text("Ada Lovelace".into()))
        );
        assert_eq!(
            store.vertex_property(vertex, negative),
            Some(Value::Int64(-9))
        );
    }

    #[test]
    fn preserves_decimal_arithmetic() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![PlanOp::InsertVertex {
            variable: Some("n".into()),
            labels: vec![],
            properties: vec![
                PropertyAssignment {
                    name: "price".into(),
                    value: Expr::new(ExprKind::BinaryOp {
                        left: Box::new(Expr::new(ExprKind::Literal(Value::Decimal(
                            "10.50".parse().expect("decimal"),
                        )))),
                        op: BinaryOp::Add,
                        right: Box::new(Expr::new(ExprKind::Literal(Value::Int64(2)))),
                    }),
                },
                PropertyAssignment {
                    name: "ratio".into(),
                    value: Expr::new(ExprKind::BinaryOp {
                        left: Box::new(Expr::new(ExprKind::Literal(Value::Decimal(
                            "1.00".parse().expect("decimal"),
                        )))),
                        op: BinaryOp::Div,
                        right: Box::new(Expr::new(ExprKind::Literal(Value::Int64(4)))),
                    }),
                },
                PropertyAssignment {
                    name: "negative".into(),
                    value: Expr::new(ExprKind::UnaryOp {
                        op: UnaryOp::Neg,
                        expr: Box::new(Expr::new(ExprKind::Literal(Value::Decimal(
                            "3.25".parse().expect("decimal"),
                        )))),
                    }),
                },
            ],
        }]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("execute decimal arithmetic");
        let vertex = bindings.vertices["n"];
        let price = crate::test_labels::property_id_for_name("price");
        let ratio = crate::test_labels::property_id_for_name("ratio");
        let negative = crate::test_labels::property_id_for_name("negative");

        assert_eq!(
            store.vertex_property(vertex, price),
            Some(Value::Decimal("12.5".parse().expect("decimal")))
        );
        assert_eq!(
            store.vertex_property(vertex, ratio),
            Some(Value::Decimal("0.25".parse().expect("decimal")))
        );
        assert_eq!(
            store.vertex_property(vertex, negative),
            Some(Value::Decimal("-3.25".parse().expect("decimal")))
        );
    }

    #[test]
    fn evaluates_boolean_comparison_and_constructed_values() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![PlanOp::InsertVertex {
            variable: Some("n".into()),
            labels: vec![],
            properties: vec![
                PropertyAssignment {
                    name: "logic".into(),
                    value: Expr::new(ExprKind::Or(
                        Box::new(Expr::new(ExprKind::And(
                            Box::new(Expr::new(ExprKind::Literal(Value::Bool(true)))),
                            Box::new(Expr::new(ExprKind::Literal(Value::Null))),
                        ))),
                        Box::new(Expr::new(ExprKind::Compare {
                            left: Box::new(Expr::new(ExprKind::Literal(Value::Int64(3)))),
                            op: CmpOp::Lt,
                            right: Box::new(Expr::new(ExprKind::Literal(Value::Int64(4)))),
                        })),
                    )),
                },
                PropertyAssignment {
                    name: "is_unknown".into(),
                    value: Expr::new(ExprKind::IsTruth {
                        expr: Box::new(Expr::new(ExprKind::Literal(Value::Null))),
                        value: TruthValue::Unknown,
                        negated: false,
                    }),
                },
                PropertyAssignment {
                    name: "nickname".into(),
                    value: Expr::new(ExprKind::Coalesce(vec![
                        Expr::new(ExprKind::Literal(Value::Null)),
                        Expr::new(ExprKind::Literal(Value::Text("Ada".into()))),
                    ])),
                },
                PropertyAssignment {
                    name: "list".into(),
                    value: Expr::new(ExprKind::ListLiteral(vec![
                        Expr::new(ExprKind::Literal(Value::Int64(1))),
                        Expr::new(ExprKind::Literal(Value::Text("two".into()))),
                    ])),
                },
                PropertyAssignment {
                    name: "record".into(),
                    value: Expr::new(ExprKind::RecordLiteral(vec![(
                        "ok".into(),
                        Expr::new(ExprKind::Literal(Value::Bool(true))),
                    )])),
                },
                PropertyAssignment {
                    name: "bytes".into(),
                    value: Expr::new(ExprKind::Concat(
                        Box::new(Expr::new(ExprKind::Literal(Value::Bytes(vec![1, 2])))),
                        Box::new(Expr::new(ExprKind::Literal(Value::Bytes(vec![3])))),
                    )),
                },
            ],
        }]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("execute constructed values");
        let vertex = bindings.vertices["n"];
        let logic = crate::test_labels::property_id_for_name("logic");
        let is_unknown = crate::test_labels::property_id_for_name("is_unknown");
        let nickname = crate::test_labels::property_id_for_name("nickname");
        let list = crate::test_labels::property_id_for_name("list");
        let record = crate::test_labels::property_id_for_name("record");
        let bytes = crate::test_labels::property_id_for_name("bytes");

        assert_eq!(
            store.vertex_property(vertex, logic),
            Some(Value::Bool(true))
        );
        assert_eq!(
            store.vertex_property(vertex, is_unknown),
            Some(Value::Bool(true))
        );
        assert_eq!(
            store.vertex_property(vertex, nickname),
            Some(Value::Text("Ada".into()))
        );
        assert_eq!(
            store.vertex_property(vertex, list),
            Some(Value::List(vec![
                Value::Int64(1),
                Value::Text("two".into())
            ]))
        );
        assert_eq!(
            store.vertex_property(vertex, record),
            Some(Value::Record(vec![("ok".into(), Value::Bool(true))]))
        );
        assert_eq!(
            store.vertex_property(vertex, bytes),
            Some(Value::Bytes(vec![1, 2, 3]))
        );
    }

    #[test]
    fn delete_vertex_fails_when_vertex_has_incident_edges() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: None,
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec![],
                properties: vec![],
            },
            PlanOp::DeleteVertex {
                variable: "a".into(),
            },
        ]);

        let err = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect_err("delete vertex with edges should fail");
        assert!(matches!(
            err,
            PlanMutationError::Store(GraphStoreError::VertexNotDetached { .. })
        ));
    }

    #[test]
    fn delete_vertex_succeeds_for_isolated_vertex() {
        let store = GraphStore::new();
        let before = store.vertex_count();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![PropertyAssignment {
                    name: "k".into(),
                    value: Expr::new(ExprKind::Literal(Value::Int64(1))),
                }],
            },
            PlanOp::DeleteVertex {
                variable: "a".into(),
            },
        ]);

        store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("delete isolated vertex");
        let vid = VertexId::from(before);
        let k = crate::test_labels::property_id_for_name("k");
        assert_eq!(store.vertex_property(vid, k), None);
    }

    #[test]
    fn detach_delete_vertex_clears_incident_edge_sidecars() {
        let store = GraphStore::new();
        let before_a = store.vertex_count();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec![],
                properties: vec![PropertyAssignment {
                    name: "w".into(),
                    value: Expr::new(ExprKind::Literal(Value::Int64(2))),
                }],
            },
            PlanOp::DetachDeleteVertex {
                variable: "a".into(),
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("detach delete vertex");
        let b = bindings.vertices["b"];
        let w = crate::test_labels::property_id_for_name("w");
        let e = bindings.edges["e"];

        // After the incident edge was deleted the original occurrence is stale;
        // fail-closed resolution returns SourceNotFound instead of returning None.
        assert!(
            matches!(
                store.edge_property(e.occurrence(EdgeOrientation::Forward), w),
                Err(GraphStoreError::CounterpartLookup(
                    CounterpartLookupError::SourceNotFound(_)
                ))
            ),
            "stale edge handle must fail closed after detach delete"
        );
        assert!(store.directed_in_edges(b).expect("in edges").is_empty());
        assert!(store.directed_out_edges(b).expect("out edges").is_empty());

        let deleted = VertexId::from(before_a);
        assert!(
            matches!(
                store.directed_out_edges(deleted),
                Err(GraphStoreError::Graph(
                    crate::facade::topology::TopologyError::VertexOutOfRange { vid, .. }
                )) if vid == deleted
            ) || store.directed_out_edges(deleted).unwrap().is_empty(),
            "deleted vertex should not expose outgoing edges"
        );
    }

    #[test]
    fn delete_edge_removes_directed_edge_and_properties() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec![],
                properties: vec![PropertyAssignment {
                    name: "w".into(),
                    value: Expr::new(ExprKind::Literal(Value::Int64(5))),
                }],
            },
            PlanOp::DeleteEdge {
                variable: "e".into(),
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("delete directed edge");
        let a = bindings.vertices["a"];
        assert!(!bindings.edges.contains_key("e"));

        assert!(
            store
                .directed_out_edges(a)
                .expect("out edges after delete")
                .is_empty()
        );
        // After the edge is deleted the original occurrence is stale; fail-closed
        // resolution returns SourceNotFound instead of silently reading an empty vec.
        assert!(
            matches!(
                store.edge_properties(
                    EdgeHandle::at_slot(
                        a,
                        TaggedEdgeLabelId::from_raw(0),
                        gleaph_graph_kernel::entry::VertexRef::local(a),
                        1,
                    )
                    .occurrence(EdgeOrientation::Forward)
                ),
                Err(GraphStoreError::CounterpartLookup(
                    CounterpartLookupError::SourceNotFound(_)
                ))
            ),
            "stale edge handle must fail closed after delete"
        );
    }

    #[test]
    fn delete_edge_removes_undirected_edge_and_properties() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::Undirected,
                labels: vec![],
                properties: vec![PropertyAssignment {
                    name: "w".into(),
                    value: Expr::new(ExprKind::Literal(Value::Int64(9))),
                }],
            },
            PlanOp::DeleteEdge {
                variable: "e".into(),
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("delete undirected edge");
        let low = bindings.vertices["a"];
        let high = bindings.vertices["b"];
        let owner = canonical_undirected_owner(low, high);

        assert!(store.directed_out_edges(low).unwrap().is_empty());
        assert!(store.directed_out_edges(high).unwrap().is_empty());
        // After the edge is deleted the original occurrence is stale; fail-closed
        // resolution returns SourceNotFound instead of silently reading an empty vec.
        assert!(
            matches!(
                store.edge_properties(
                    EdgeHandle::at_slot(
                        owner,
                        TaggedEdgeLabelId::from_raw(0),
                        gleaph_graph_kernel::entry::VertexRef::local(owner),
                        1,
                    )
                    .occurrence(EdgeOrientation::Forward)
                ),
                Err(GraphStoreError::CounterpartLookup(
                    CounterpartLookupError::SourceNotFound(_)
                ))
            ),
            "stale edge handle must fail closed after delete"
        );
    }

    #[test]
    fn tracks_hot_forward_vertices_from_repeated_edge_inserts() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("src".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("dst1".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("dst2".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: None,
                src: "src".into(),
                dst: "dst1".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: None,
                src: "src".into(),
                dst: "dst2".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec![],
                properties: vec![],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("insert hub edges");
        let src = bindings.vertices["src"];
        assert_eq!(bindings.hot_forward_vertices, vec![src]);
    }

    #[test]
    fn reverse_edge_inserts_heat_the_physical_owner_not_the_plan_source() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("src".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("dst".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: None,
                src: "src".into(),
                dst: "dst".into(),
                direction: EdgeDirection::PointingLeft,
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: None,
                src: "src".into(),
                dst: "dst".into(),
                direction: EdgeDirection::PointingLeft,
                labels: vec![],
                properties: vec![],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("insert reverse hub edges");
        assert_eq!(
            bindings.hot_forward_vertices,
            vec![bindings.vertices["dst"]]
        );
    }

    #[test]
    fn undirected_edge_inserts_heat_the_canonical_owner() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: None,
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::Undirected,
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: None,
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::Undirected,
                labels: vec![],
                properties: vec![],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("insert undirected hub edges");
        let a = bindings.vertices["a"];
        let b = bindings.vertices["b"];
        assert_eq!(bindings.hot_forward_vertices, vec![a.max(b)]);
    }

    fn vertex_list_expr(var: &str) -> Expr {
        Expr::new(ExprKind::FunctionCall {
            name: leaph_gql::ast::ObjectName {
                parts: vec!["GLEAPH".into(), "VERTEX_LIST".into()],
            },
            args: vec![Expr::var(var)],
            distinct: false,
        })
    }

    fn empty_vertex_list_expr() -> Expr {
        Expr::new(ExprKind::FunctionCall {
            name: leaph_gql::ast::ObjectName {
                parts: vec!["GLEAPH".into(), "VERTEX_LIST".into()],
            },
            args: vec![],
            distinct: false,
        })
    }

    #[test]
    fn call_finalize_bulk_ingest_preserves_hot_forward_inline_properties() {
        use crate::facade::topology::EdgeInlinePropertyBatchScratch;
        use leaph_gql_planner::plan::YieldColumn;

        let store = GraphStore::new();
        let src = setup_finalize_call_hub_graph(&store);
        let mut bindings = PlanMutationBindings::default();
        bindings.vertices.insert("src".into(), src);

        execute_ops_with_bindings(
            &store,
            &[PlanOp::CallProcedure {
                name: vec!["GLEAPH".into(), "FINALIZE_BULK_INGEST".into()],
                args: vec![vertex_list_expr("src"), empty_vertex_list_expr()],
                yield_columns: Some(vec![YieldColumn {
                    name: "queued_forward".into(),
                    alias: None,
                }]),
                optional: false,
            }],
            &BTreeMap::new(),
            GqlExecutionContext::default(),
            &mut bindings,
        )
        .expect("finalize via CALL");
        assert_eq!(
            bindings.procedure_yields.get("queued_forward"),
            Some(&Value::Int64(1))
        );

        let road = crate::test_labels::edge_label_id_for_name("GqlFinalizeRoad");
        let mut scratch = EdgeInlinePropertyBatchScratch::default();
        let mut edge_count = 0;
        store
            .visit_directed_out_edge_inline_property_batches_for_label(
                src,
                road,
                EdgeOrder::Descending,
                &mut scratch,
                |batch| edge_count += batch.edges.len(),
            )
            .expect("inline property batches");
        assert_eq!(edge_count, 48);
    }

    fn setup_finalize_call_hub_graph(store: &GraphStore) -> VertexId {
        use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};

        let src = store.insert_vertex().expect("src");
        let hub = store.insert_vertex().expect("hub");
        let label = crate::test_labels::edge_label_id_for_name("GqlFinalizeRoad");
        install_test_edge_inline_property_profile(
            label,
            EdgeInlinePropertyProfile {
                byte_width: 2,
                encoding: EdgeInlinePropertyEncoding::RawU16,
            },
        );

        let mut prefixes = Vec::new();
        for _ in 0..48 {
            prefixes.push(store.insert_vertex().expect("prefix"));
        }
        for &prefix in &prefixes {
            store
                .insert_directed_edge_with_inline_property_bytes(
                    prefix,
                    hub,
                    Some(label),
                    &1u16.to_le_bytes(),
                )
                .expect("prefix->hub");
        }
        for (i, &prefix) in prefixes.iter().enumerate() {
            store
                .insert_directed_edge_with_inline_property_bytes(
                    src,
                    prefix,
                    Some(label),
                    &((i % 10) as u16 + 1).to_le_bytes(),
                )
                .expect("src->prefix");
        }
        src
    }

    #[test]
    fn call_drain_deferred_maintenance_records_yield_columns() {
        use leaph_gql_planner::plan::{ProjectColumn, YieldColumn};

        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::CallProcedure {
                name: vec!["GLEAPH".into(), "DRAIN_DEFERRED_MAINTENANCE".into()],
                args: vec![],
                yield_columns: Some(vec![YieldColumn {
                    name: "remaining_queue_len".into(),
                    alias: None,
                }]),
                optional: false,
            },
            PlanOp::Project {
                columns: vec![ProjectColumn {
                    expr: Expr::var("remaining_queue_len"),
                    alias: Some("remaining".into()),
                }],
                distinct: false,
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("drain via CALL");
        assert_eq!(
            bindings.procedure_yields.get("remaining_queue_len"),
            Some(&Value::Int64(0))
        );
        assert_eq!(
            bindings.procedure_rows,
            vec![BTreeMap::from([("remaining".into(), Value::Int64(0))])]
        );
    }

    #[test]
    fn call_procedure_rejects_unknown_gleaph_procedure() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![PlanOp::CallProcedure {
            name: vec!["db".into(), "labels".into()],
            args: vec![],
            yield_columns: None,
            optional: false,
        }]);

        let err = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect_err("unknown procedure");
        assert!(matches!(
            err,
            PlanMutationError::UnknownGleaphProcedure { name } if name == "db.labels"
        ));
    }
    // --- Inline edge scalar mutation packing (ADR 0034) ---

    fn install_inline_road_fixture() -> (EdgeLabelId, PropertyId) {
        use gleaph_graph_kernel::entry::EdgeInlinePropertyEncoding;

        let label = crate::test_labels::edge_label_id_for_name("InlineRoad");
        let property = crate::test_labels::property_id_for_name("distance");
        install_test_edge_inline_property_profile(
            label,
            EdgeInlinePropertyProfile {
                byte_width: 2,
                encoding: EdgeInlinePropertyEncoding::RawU16,
            },
        );
        crate::test_labels::install_test_edge_inline_property(label, property);
        (label, property)
    }

    fn find_in_edge_inline_property(
        store: &GraphStore,
        target: VertexId,
        source: VertexId,
    ) -> Option<Vec<u8>> {
        store
            .directed_in_edges(target)
            .ok()?
            .into_iter()
            .find(|edge| edge.neighbor_vid() == source)
            .map(|edge| edge.edge_inline_property_bytes().to_vec())
    }

    fn find_out_edge_inline_property(
        store: &GraphStore,
        source: VertexId,
        target: VertexId,
    ) -> Option<Vec<u8>> {
        store
            .directed_out_edges(source)
            .ok()?
            .into_iter()
            .find(|edge| edge.neighbor_vid() == target)
            .map(|edge| edge.edge_inline_property_bytes().to_vec())
    }

    fn find_undirected_edge_inline_property(
        store: &GraphStore,
        endpoint: VertexId,
        other: VertexId,
    ) -> Option<Vec<u8>> {
        store
            .undirected_edges(endpoint)
            .ok()?
            .into_iter()
            .find(|edge| edge.neighbor_vid() == other)
            .map(|edge| edge.edge_inline_property_bytes().to_vec())
    }

    fn inline_edge_scalar_insert_directed() {
        let store = GraphStore::new();
        let (_road_label, _distance) = install_inline_road_fixture();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["InlineRoad".into()],
                properties: vec![PropertyAssignment {
                    name: "distance".into(),
                    value: Expr::new(ExprKind::Literal(Value::Int64(7))),
                }],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("insert inline edge");
        let a = bindings.vertices["a"];
        let b = bindings.vertices["b"];

        assert_eq!(
            find_out_edge_inline_property(&store, a, b),
            Some(7u16.to_le_bytes().to_vec())
        );
        // Sidecar must not contain the inline property.
        assert_eq!(
            store
                .edge_properties(bindings.edges["e"].occurrence(EdgeOrientation::Forward))
                .unwrap(),
            Vec::new()
        );
    }

    #[test]
    fn inline_edge_scalar_insert_pointing_left() {
        let store = GraphStore::new();
        let (_road_label, _) = install_inline_road_fixture();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingLeft,
                labels: vec!["InlineRoad".into()],
                properties: vec![PropertyAssignment {
                    name: "distance".into(),
                    value: Expr::new(ExprKind::Literal(Value::Int64(7))),
                }],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("insert inline edge left");
        let a = bindings.vertices["a"];
        let b = bindings.vertices["b"];

        // Logical direction is b -> a; physical reverse mirror carries the inline property bytes too.
        assert_eq!(
            find_out_edge_inline_property(&store, b, a),
            Some(7u16.to_le_bytes().to_vec())
        );
    }

    #[test]
    fn inline_edge_scalar_insert_undirected() {
        let store = GraphStore::new();
        let (_road_label, _) = install_inline_road_fixture();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::Undirected,
                labels: vec!["InlineRoad".into()],
                properties: vec![PropertyAssignment {
                    name: "distance".into(),
                    value: Expr::new(ExprKind::Literal(Value::Int64(7))),
                }],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("insert inline undirected edge");
        let a = bindings.vertices["a"];
        let b = bindings.vertices["b"];

        assert_eq!(
            find_undirected_edge_inline_property(&store, a, b),
            Some(7u16.to_le_bytes().to_vec())
        );
        assert_eq!(
            find_undirected_edge_inline_property(&store, b, a),
            Some(7u16.to_le_bytes().to_vec())
        );
    }

    #[test]
    fn inline_edge_scalar_set_updates_mirrors() {
        let store = GraphStore::new();
        let (_road_label, _distance) = install_inline_road_fixture();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["InlineRoad".into()],
                properties: vec![PropertyAssignment {
                    name: "distance".into(),
                    value: Expr::new(ExprKind::Literal(Value::Int64(7))),
                }],
            },
            PlanOp::SetProperties {
                items: vec![SetPlanItem::Property {
                    variable: "e".into(),
                    property: "distance".into(),
                    value: Expr::new(ExprKind::Literal(Value::Int64(9))),
                }],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("set inline property");
        let a = bindings.vertices["a"];
        let b = bindings.vertices["b"];

        assert_eq!(
            find_out_edge_inline_property(&store, a, b),
            Some(9u16.to_le_bytes().to_vec())
        );
        // Reverse mirror was updated by the same commit.
        assert_eq!(
            find_in_edge_inline_property(&store, b, a),
            Some(9u16.to_le_bytes().to_vec())
        );
        assert_eq!(
            store
                .edge_properties(bindings.edges["e"].occurrence(EdgeOrientation::Forward))
                .unwrap(),
            Vec::new()
        );
    }

    #[test]
    fn inline_edge_scalar_insert_mixed_sidecar() {
        let store = GraphStore::new();
        let (_road_label, _distance) = install_inline_road_fixture();
        let note = crate::test_labels::property_id_for_name("note");
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["InlineRoad".into()],
                properties: vec![
                    PropertyAssignment {
                        name: "distance".into(),
                        value: Expr::new(ExprKind::Literal(Value::Int64(7))),
                    },
                    PropertyAssignment {
                        name: "note".into(),
                        value: Expr::new(ExprKind::Literal(Value::Text("hello".into()))),
                    },
                ],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("insert mixed inline edge");
        let a = bindings.vertices["a"];
        let b = bindings.vertices["b"];

        assert_eq!(
            find_out_edge_inline_property(&store, a, b),
            Some(7u16.to_le_bytes().to_vec())
        );
        let sidecar = store
            .edge_properties(bindings.edges["e"].occurrence(EdgeOrientation::Forward))
            .unwrap();
        assert_eq!(sidecar, vec![(note, Value::Text("hello".into()))]);
    }

    #[test]
    fn inline_edge_scalar_missing_aborts_insert() {
        let store = GraphStore::new();
        let (_road_label, _) = install_inline_road_fixture();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["InlineRoad".into()],
                properties: vec![],
            },
        ]);

        let err = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect_err("missing inline property bytes");
        assert!(
            matches!(err, PlanMutationError::MissingRequiredInlineProperty { .. }),
            "got {err:?}"
        );
        // No edge should have been created.
        assert!(
            store
                .directed_out_edges(VertexId::from(0u32))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn inline_edge_scalar_duplicate_aborts_insert() {
        let store = GraphStore::new();
        let (_road_label, _) = install_inline_road_fixture();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["InlineRoad".into()],
                properties: vec![
                    PropertyAssignment {
                        name: "distance".into(),
                        value: Expr::new(ExprKind::Literal(Value::Int64(7))),
                    },
                    PropertyAssignment {
                        name: "distance".into(),
                        value: Expr::new(ExprKind::Literal(Value::Int64(8))),
                    },
                ],
            },
        ]);

        let err = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect_err("duplicate inline property bytes");
        assert!(
            matches!(
                err,
                PlanMutationError::DuplicateInlinePropertyAssignment { .. }
            ),
            "got {err:?}"
        );
    }

    #[test]
    fn inline_edge_scalar_null_aborts_insert() {
        let store = GraphStore::new();
        let (_road_label, _) = install_inline_road_fixture();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["InlineRoad".into()],
                properties: vec![PropertyAssignment {
                    name: "distance".into(),
                    value: Expr::new(ExprKind::Literal(Value::Null)),
                }],
            },
        ]);

        let err = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect_err("null inline property bytes");
        assert!(
            matches!(err, PlanMutationError::NullInlineProperty { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn inline_edge_scalar_overflow_aborts_insert() {
        let store = GraphStore::new();
        let (_road_label, _) = install_inline_road_fixture();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["InlineRoad".into()],
                properties: vec![PropertyAssignment {
                    name: "distance".into(),
                    value: Expr::new(ExprKind::Literal(Value::Int64(65536))),
                }],
            },
        ]);

        let err = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect_err("overflow inline property bytes");
        assert!(
            matches!(err, PlanMutationError::InvalidInlinePropertyValue { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn inline_edge_scalar_all_properties_replacement() {
        let store = GraphStore::new();
        let (_road_label, _distance) = install_inline_road_fixture();
        let note = crate::test_labels::property_id_for_name("note");
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["InlineRoad".into()],
                properties: vec![
                    PropertyAssignment {
                        name: "distance".into(),
                        value: Expr::new(ExprKind::Literal(Value::Int64(7))),
                    },
                    PropertyAssignment {
                        name: "note".into(),
                        value: Expr::new(ExprKind::Literal(Value::Text("old".into()))),
                    },
                ],
            },
            PlanOp::SetProperties {
                items: vec![SetPlanItem::AllProperties {
                    variable: "e".into(),
                    value: Expr::new(ExprKind::RecordLiteral(vec![
                        (
                            "distance".into(),
                            Expr::new(ExprKind::Literal(Value::Int64(9))),
                        ),
                        (
                            "note".into(),
                            Expr::new(ExprKind::Literal(Value::Text("new".into()))),
                        ),
                    ])),
                    write: PropertyMapWrite::Replace,
                }],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("replace edge properties");
        let a = bindings.vertices["a"];
        let b = bindings.vertices["b"];

        assert_eq!(
            find_out_edge_inline_property(&store, a, b),
            Some(9u16.to_le_bytes().to_vec())
        );
        let sidecar = store
            .edge_properties(bindings.edges["e"].occurrence(EdgeOrientation::Forward))
            .unwrap();
        assert_eq!(sidecar, vec![(note, Value::Text("new".into()))]);
    }

    #[test]
    fn inline_edge_scalar_remove_rejects() {
        let store = GraphStore::new();
        let (_road_label, _) = install_inline_road_fixture();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["InlineRoad".into()],
                properties: vec![PropertyAssignment {
                    name: "distance".into(),
                    value: Expr::new(ExprKind::Literal(Value::Int64(7))),
                }],
            },
            PlanOp::RemoveProperties {
                items: vec![RemovePlanItem::Property {
                    variable: "e".into(),
                    property: "distance".into(),
                }],
            },
        ]);

        let err = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect_err("remove inline property");
        assert!(
            matches!(
                err,
                PlanMutationError::CannotRemoveInlineProperty { ref property } if property == "distance"
            ),
            "got {err:?}"
        );
        // InlinePropertyBytes unchanged.
        let a = VertexId::from(0u32);
        let b = VertexId::from(1u32);
        assert_eq!(
            find_out_edge_inline_property(&store, a, b),
            Some(7u16.to_le_bytes().to_vec())
        );
    }

    #[test]
    fn inline_edge_scalar_non_inline_label_sidecar() {
        let store = GraphStore::new();
        let _plain_label = crate::test_labels::edge_label_id_for_name("PlainRoad");
        let weight = crate::test_labels::property_id_for_name("weight");
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["PlainRoad".into()],
                properties: vec![PropertyAssignment {
                    name: "weight".into(),
                    value: Expr::new(ExprKind::Literal(Value::Int64(7))),
                }],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("insert plain edge");
        let a = bindings.vertices["a"];
        let b = bindings.vertices["b"];

        // No inline property profile installed, so the edge is inserted with empty inline property bytes.
        assert_eq!(
            find_out_edge_inline_property(&store, a, b),
            Some(Vec::new())
        );
        assert_eq!(
            store
                .edge_properties(bindings.edges["e"].occurrence(EdgeOrientation::Forward))
                .unwrap(),
            vec![(weight, Value::Int64(7))]
        );
    }
    /// Extension value that deliberately cannot be persisted to the primary store. Used to prove
    /// that invalid sidecar values fail closed before any edge/inline-property-bytes write.
    #[derive(Debug, Clone)]
    struct UnpersistableSidecarExtension;

    impl fmt::Display for UnpersistableSidecarExtension {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "UnpersistableSidecarExtension")
        }
    }

    impl ExtensionValue for UnpersistableSidecarExtension {
        fn type_name(&self) -> &'static str {
            "unpersistable_sidecar"
        }

        fn clone_box(&self) -> Box<dyn ExtensionValue> {
            Box::new(self.clone())
        }

        fn eq_ext(&self, _other: &dyn ExtensionValue) -> bool {
            false
        }

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    fn unpersistable_value() -> Value {
        Value::Extension(Box::new(UnpersistableSidecarExtension))
    }

    #[test]
    fn inline_edge_scalar_unpersistable_sidecar_aborts_insert() {
        let store = GraphStore::new();
        let (_road_label, _distance) = install_inline_road_fixture();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["InlineRoad".into()],
                properties: vec![
                    PropertyAssignment {
                        name: "distance".into(),
                        value: Expr::new(ExprKind::Literal(Value::Int64(7))),
                    },
                    PropertyAssignment {
                        name: "note".into(),
                        value: Expr::new(ExprKind::Literal(unpersistable_value())),
                    },
                ],
            },
        ]);

        let err = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect_err("unpersistable sidecar value");
        assert!(
            matches!(err, PlanMutationError::InvalidSidecarPropertyValue { .. }),
            "got {err:?}"
        );

        // Vertices were created, but no edge or inline property bytes must exist.
        let a = VertexId::from(0u32);
        let b = VertexId::from(1u32);
        assert_eq!(find_out_edge_inline_property(&store, a, b), None);
        assert!(store.directed_out_edges(a).unwrap().is_empty());
    }

    #[test]
    fn inline_edge_scalar_unpersistable_sidecar_aborts_replacement() {
        let store = GraphStore::new();
        let (_road_label, _distance) = install_inline_road_fixture();
        let note = crate::test_labels::property_id_for_name("note");

        let insert_plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["InlineRoad".into()],
                properties: vec![
                    PropertyAssignment {
                        name: "distance".into(),
                        value: Expr::new(ExprKind::Literal(Value::Int64(7))),
                    },
                    PropertyAssignment {
                        name: "note".into(),
                        value: Expr::new(ExprKind::Literal(Value::Text("old".into()))),
                    },
                ],
            },
        ]);

        let bindings = store
            .execute_plan_mutations(&insert_plan, GqlExecutionContext::default())
            .expect("insert edge with sidecar");
        let a = bindings.vertices["a"];
        let b = bindings.vertices["b"];
        let edge_handle = bindings.edges["e"];

        let replace_ops = vec![PlanOp::SetProperties {
            items: vec![SetPlanItem::AllProperties {
                variable: "e".into(),
                value: Expr::new(ExprKind::RecordLiteral(vec![
                    (
                        "distance".into(),
                        Expr::new(ExprKind::Literal(Value::Int64(9))),
                    ),
                    (
                        "note".into(),
                        Expr::new(ExprKind::Literal(unpersistable_value())),
                    ),
                ])),
                write: PropertyMapWrite::Replace,
            }],
        }];
        let parameters = BTreeMap::<String, Value>::new();
        let mut replace_bindings = PlanMutationBindings::default();
        replace_bindings.vertices.insert("a".into(), a);
        replace_bindings.vertices.insert("b".into(), b);
        replace_bindings.edges.insert("e".into(), edge_handle);

        let err = execute_ops_with_bindings(
            &store,
            &replace_ops,
            &parameters,
            GqlExecutionContext::default(),
            &mut replace_bindings,
        )
        .expect_err("unpersistable sidecar value during replacement");
        assert!(
            matches!(err, PlanMutationError::InvalidSidecarPropertyValue { .. }),
            "got {err:?}"
        );

        // Both inline property bytes and sidecar must remain unchanged.
        assert_eq!(
            find_out_edge_inline_property(&store, a, b),
            Some(7u16.to_le_bytes().to_vec())
        );
        assert_eq!(
            store
                .edge_properties(edge_handle.occurrence(EdgeOrientation::Forward))
                .unwrap(),
            vec![(note, Value::Text("old".into()))]
        );
    }

    // --- Inline edge STRUCT mutation must stay fail-closed (ADR 0034) ---

    fn install_inline_struct_road_fixture() -> (EdgeLabelId, PropertyId) {
        use gleaph_graph_kernel::entry::EdgeInlinePropertyEncoding;

        let label = crate::test_labels::edge_label_id_for_name("InlineStructRoad");
        let property = crate::test_labels::property_id_for_name("stats");
        install_test_edge_inline_property_profile(
            label,
            EdgeInlinePropertyProfile {
                byte_width: 16,
                encoding: EdgeInlinePropertyEncoding::RawBytes,
            },
        );
        crate::test_labels::install_test_edge_inline_struct_property(
            label,
            property,
            vec![
                (
                    "score".to_string(),
                    0,
                    EdgeInlinePropertyProfile {
                        byte_width: 4,
                        encoding: EdgeInlinePropertyEncoding::F32,
                    },
                ),
                (
                    "confidence".to_string(),
                    4,
                    EdgeInlinePropertyProfile {
                        byte_width: 4,
                        encoding: EdgeInlinePropertyEncoding::F32,
                    },
                ),
                (
                    "updated_at".to_string(),
                    8,
                    EdgeInlinePropertyProfile {
                        byte_width: 8,
                        encoding: EdgeInlinePropertyEncoding::RawU64,
                    },
                ),
            ],
        );
        (label, property)
    }

    fn pack_stats_inline_property(score: f32, confidence: f32, updated_at: u64) -> Vec<u8> {
        let mut inline_property = Vec::with_capacity(16);
        inline_property.extend_from_slice(&score.to_le_bytes());
        inline_property.extend_from_slice(&confidence.to_le_bytes());
        inline_property.extend_from_slice(&updated_at.to_le_bytes());
        inline_property
    }

    fn insert_inline_struct_edge(
        store: &GraphStore,
        label: EdgeLabelId,
    ) -> (VertexId, VertexId, EdgeHandle) {
        let a = store.insert_vertex().expect("a");
        let b = store.insert_vertex().expect("b");
        let handle = store
            .insert_directed_edge_with_inline_property_bytes(
                a,
                b,
                Some(label),
                &pack_stats_inline_property(3.5, 0.75, 1_700_000_000),
            )
            .expect("edge");
        (a, b, handle)
    }

    #[test]
    fn inline_edge_struct_insert_accepts_full_record() {
        let store = GraphStore::new();
        let (_label, _property) = install_inline_struct_road_fixture();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["InlineStructRoad".into()],
                properties: vec![PropertyAssignment {
                    name: "stats".into(),
                    value: Expr::new(ExprKind::RecordLiteral(vec![
                        (
                            "score".into(),
                            Expr::new(ExprKind::Literal(Value::Float64(3.5))),
                        ),
                        (
                            "confidence".into(),
                            Expr::new(ExprKind::Literal(Value::Float64(0.75))),
                        ),
                        (
                            "updated_at".into(),
                            Expr::new(ExprKind::Literal(Value::Uint64(1_700_000_000))),
                        ),
                    ])),
                }],
            },
        ]);

        store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect("struct insert should pack the full record");
    }

    #[test]
    fn inline_edge_struct_set_accepts_full_record() {
        let store = GraphStore::new();
        let (label, _property) = install_inline_struct_road_fixture();
        let (a, b, handle) = insert_inline_struct_edge(&store, label);

        let ops = vec![PlanOp::SetProperties {
            items: vec![SetPlanItem::Property {
                variable: "e".into(),
                property: "stats".into(),
                value: Expr::new(ExprKind::RecordLiteral(vec![
                    (
                        "score".into(),
                        Expr::new(ExprKind::Literal(Value::Float64(9.0))),
                    ),
                    (
                        "confidence".into(),
                        Expr::new(ExprKind::Literal(Value::Float64(0.5))),
                    ),
                    (
                        "updated_at".into(),
                        Expr::new(ExprKind::Literal(Value::Uint64(1_700_000_001))),
                    ),
                ])),
            }],
        }];
        let parameters = BTreeMap::<String, Value>::new();
        let mut bindings = PlanMutationBindings::default();
        bindings.vertices.insert("a".into(), a);
        bindings.vertices.insert("b".into(), b);
        bindings.edges.insert("e".into(), handle);

        execute_ops_with_bindings(
            &store,
            &ops,
            &parameters,
            GqlExecutionContext::default(),
            &mut bindings,
        )
        .expect("struct SET should repack the full record");
    }

    #[test]
    fn inline_edge_struct_field_set_updates_only_target_field() {
        let store = GraphStore::new();
        let (label, _property) = install_inline_struct_road_fixture();
        let (a, b, handle) = insert_inline_struct_edge(&store, label);
        let ops = vec![PlanOp::SetProperties {
            items: vec![SetPlanItem::Property {
                variable: "e".into(),
                property: "stats.score".into(),
                value: Expr::new(ExprKind::Literal(Value::Float64(9.0))),
            }],
        }];
        let parameters = BTreeMap::<String, Value>::new();
        let mut bindings = PlanMutationBindings::default();
        bindings.vertices.insert("a".into(), a);
        bindings.vertices.insert("b".into(), b);
        bindings.edges.insert("e".into(), handle);

        execute_ops_with_bindings(
            &store,
            &ops,
            &parameters,
            GqlExecutionContext::default(),
            &mut bindings,
        )
        .expect("struct field SET should read-modify-write the inline bytes");
        let mut expected = pack_stats_inline_property(9.0, 0.75, 1_700_000_000);
        assert_eq!(
            find_out_edge_inline_property(&store, a, b),
            Some(std::mem::take(&mut expected))
        );
    }

    #[test]
    fn inline_edge_struct_remove_rejects() {
        let store = GraphStore::new();
        let (label, _property) = install_inline_struct_road_fixture();
        let (a, b, handle) = insert_inline_struct_edge(&store, label);

        let ops = vec![PlanOp::RemoveProperties {
            items: vec![RemovePlanItem::Property {
                variable: "e".into(),
                property: "stats".into(),
            }],
        }];
        let parameters = BTreeMap::<String, Value>::new();
        let mut bindings = PlanMutationBindings::default();
        bindings.vertices.insert("a".into(), a);
        bindings.vertices.insert("b".into(), b);
        bindings.edges.insert("e".into(), handle);

        let err = execute_ops_with_bindings(
            &store,
            &ops,
            &parameters,
            GqlExecutionContext::default(),
            &mut bindings,
        )
        .expect_err("struct remove must fail closed");
        assert!(
            matches!(
                err,
                PlanMutationError::UnsupportedInlineStructMutation { .. }
            ),
            "got {err:?}"
        );
    }

    #[test]
    fn inline_edge_struct_all_properties_replacement_accepts_full_record() {
        let store = GraphStore::new();
        let (label, _property) = install_inline_struct_road_fixture();
        let (a, b, handle) = insert_inline_struct_edge(&store, label);

        let ops = vec![PlanOp::SetProperties {
            items: vec![SetPlanItem::AllProperties {
                variable: "e".into(),
                value: Expr::new(ExprKind::RecordLiteral(vec![(
                    "stats".into(),
                    Expr::new(ExprKind::RecordLiteral(vec![
                        (
                            "score".into(),
                            Expr::new(ExprKind::Literal(Value::Float64(9.0))),
                        ),
                        (
                            "confidence".into(),
                            Expr::new(ExprKind::Literal(Value::Float64(0.5))),
                        ),
                        (
                            "updated_at".into(),
                            Expr::new(ExprKind::Literal(Value::Uint64(1_700_000_001))),
                        ),
                    ])),
                )])),
                write: PropertyMapWrite::Replace,
            }],
        }];
        let parameters = BTreeMap::<String, Value>::new();
        let mut bindings = PlanMutationBindings::default();
        bindings.vertices.insert("a".into(), a);
        bindings.vertices.insert("b".into(), b);
        bindings.edges.insert("e".into(), handle);

        execute_ops_with_bindings(
            &store,
            &ops,
            &parameters,
            GqlExecutionContext::default(),
            &mut bindings,
        )
        .expect("struct all-properties replacement should repack the full record");
    }

    // A wrong implementation could still allow sidecar-only mutations on an InlineStruct label.
    // The label-wide schema must reject any mutation path, even when the assignment list never
    // names the top-level struct property.
    #[test]
    fn inline_edge_struct_insert_with_sidecar_only_rejects() {
        let store = GraphStore::new();
        let (_label, _property) = install_inline_struct_road_fixture();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::InsertVertex {
                variable: Some("a".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertVertex {
                variable: Some("b".into()),
                labels: vec![],
                properties: vec![],
            },
            PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["InlineStructRoad".into()],
                properties: vec![PropertyAssignment {
                    name: "note".into(),
                    value: Expr::new(ExprKind::Literal(Value::Text("sidecar".into()))),
                }],
            },
        ]);

        let err = store
            .execute_plan_mutations(&plan, GqlExecutionContext::default())
            .expect_err("struct sidecar-only insert must fail closed");
        assert!(
            matches!(
                err,
                PlanMutationError::UnsupportedInlineStructMutation { .. }
            ),
            "got {err:?}"
        );
    }

    #[test]
    fn inline_edge_struct_all_props_replacement_sidecar_only_rejects() {
        let store = GraphStore::new();
        let (label, _property) = install_inline_struct_road_fixture();
        let (a, b, handle) = insert_inline_struct_edge(&store, label);

        let note_property_id = resolve_property_id_or_name(&store, "note");
        store
            .set_edge_property(
                handle.occurrence(EdgeOrientation::Forward),
                note_property_id,
                Value::Text("old".into()),
            )
            .expect("seed sidecar value");

        let ops = vec![PlanOp::SetProperties {
            items: vec![SetPlanItem::AllProperties {
                variable: "e".into(),
                value: Expr::new(ExprKind::RecordLiteral(vec![(
                    "note".into(),
                    Expr::new(ExprKind::Literal(Value::Text("sidecar".into()))),
                )])),
                write: PropertyMapWrite::Replace,
            }],
        }];
        let parameters = BTreeMap::<String, Value>::new();
        let mut bindings = PlanMutationBindings::default();
        bindings.vertices.insert("a".into(), a);
        bindings.vertices.insert("b".into(), b);
        bindings.edges.insert("e".into(), handle);

        let err = execute_ops_with_bindings(
            &store,
            &ops,
            &parameters,
            GqlExecutionContext::default(),
            &mut bindings,
        )
        .expect_err("struct sidecar-only all-properties replacement must fail closed");
        assert!(
            matches!(
                err,
                PlanMutationError::UnsupportedInlineStructMutation { .. }
            ),
            "got {err:?}"
        );

        // Existing sidecar value must survive: preflight rejected the replacement before removing
        // any property.
        assert_eq!(
            store
                .edge_properties(handle.occurrence(EdgeOrientation::Forward))
                .unwrap(),
            vec![(note_property_id, Value::Text("old".into()))]
        );
    }

    // `SetPlanItem::Property` with a sidecar (non-inline) property on an InlineStruct label must
    // still fail closed at the label-wide schema gate, before it can reach `set_edge_property`.
    #[test]
    fn inline_edge_struct_set_sidecar_only_rejects() {
        let store = GraphStore::new();
        let (label, _property) = install_inline_struct_road_fixture();
        let (a, b, handle) = insert_inline_struct_edge(&store, label);

        // sidecar property "note" is not the top-level inline property "stats"
        store
            .set_edge_property(
                handle.occurrence(EdgeOrientation::Forward),
                resolve_property_id_or_name(&store, "note"),
                Value::Text("old".into()),
            )
            .expect("seed sidecar value");

        let ops = vec![PlanOp::SetProperties {
            items: vec![SetPlanItem::Property {
                variable: "e".into(),
                property: "note".into(),
                value: Expr::new(ExprKind::Literal(Value::Text("new".into()))),
            }],
        }];
        let parameters = BTreeMap::<String, Value>::new();
        let mut bindings = PlanMutationBindings::default();
        bindings.vertices.insert("a".into(), a);
        bindings.vertices.insert("b".into(), b);
        bindings.edges.insert("e".into(), handle);

        let err = execute_ops_with_bindings(
            &store,
            &ops,
            &parameters,
            GqlExecutionContext::default(),
            &mut bindings,
        )
        .expect_err("struct sidecar-only SET must fail closed");
        assert!(
            matches!(
                err,
                PlanMutationError::UnsupportedInlineStructMutation { .. }
            ),
            "got {err:?}"
        );

        // Sidecar value must be untouched: the mutation failed before any store write.
        assert_eq!(
            store
                .edge_properties(handle.occurrence(EdgeOrientation::Forward))
                .unwrap(),
            vec![(
                resolve_property_id_or_name(&store, "note"),
                Value::Text("old".into())
            )]
        );
    }

    fn resolve_property_id_or_name(_store: &GraphStore, name: &str) -> PropertyId {
        // Properties are resolved through the default test catalog by name.
        crate::test_labels::property_id_for_name(name)
    }

    // `RemovePlanItem::Property` with a sidecar property on an InlineStruct label must also fail
    // closed; it cannot fall through to `remove_edge_property`.
    #[test]
    fn inline_edge_struct_remove_sidecar_only_rejects() {
        let store = GraphStore::new();
        let (label, _property) = install_inline_struct_road_fixture();
        let (a, b, handle) = insert_inline_struct_edge(&store, label);

        let note_property_id = resolve_property_id_or_name(&store, "note");
        store
            .set_edge_property(
                handle.occurrence(EdgeOrientation::Forward),
                note_property_id,
                Value::Text("old".into()),
            )
            .expect("seed sidecar value");

        let ops = vec![PlanOp::RemoveProperties {
            items: vec![RemovePlanItem::Property {
                variable: "e".into(),
                property: "note".into(),
            }],
        }];
        let parameters = BTreeMap::<String, Value>::new();
        let mut bindings = PlanMutationBindings::default();
        bindings.vertices.insert("a".into(), a);
        bindings.vertices.insert("b".into(), b);
        bindings.edges.insert("e".into(), handle);

        let err = execute_ops_with_bindings(
            &store,
            &ops,
            &parameters,
            GqlExecutionContext::default(),
            &mut bindings,
        )
        .expect_err("struct sidecar-only REMOVE must fail closed");
        assert!(
            matches!(
                err,
                PlanMutationError::UnsupportedInlineStructMutation { .. }
            ),
            "got {err:?}"
        );

        // Sidecar value must survive: removal failed before touching the store.
        assert_eq!(
            store
                .edge_properties(handle.occurrence(EdgeOrientation::Forward))
                .unwrap(),
            vec![(note_property_id, Value::Text("old".into()))]
        );
    }

    // --- GAP-2026-07-29-004: inline mutation contracts for NULL and non-indexable values ---
    //
    // A failed SET must reject before the first stable write so no stale inline posting can
    // outlive the rejected value: the old bytes stay canonical and index maintenance never
    // observes a transition that did not happen.

    fn set_inline_property_ops(property: &str, value: Value) -> Vec<PlanOp> {
        vec![PlanOp::SetProperties {
            items: vec![SetPlanItem::Property {
                variable: "e".into(),
                property: property.into(),
                value: Expr::new(ExprKind::Literal(value)),
            }],
        }]
    }

    fn set_inline_property_err(
        store: &GraphStore,
        ops: &[PlanOp],
        handle: EdgeHandle,
    ) -> PlanMutationError {
        let parameters = BTreeMap::<String, Value>::new();
        let mut bindings = PlanMutationBindings::default();
        bindings
            .vertices
            .insert("a".into(), store.insert_vertex().expect("a"));
        bindings
            .vertices
            .insert("b".into(), store.insert_vertex().expect("b"));
        bindings.edges.insert("e".into(), handle);
        execute_ops_with_bindings(
            store,
            ops,
            &parameters,
            GqlExecutionContext::default(),
            &mut bindings,
        )
        .expect_err("rejected inline SET")
    }

    #[test]
    fn inline_edge_scalar_set_null_aborts_without_write() {
        let store = GraphStore::new();
        let (label, _property) = install_inline_road_fixture();
        let a = store.insert_vertex().expect("a");
        let b = store.insert_vertex().expect("b");
        let handle = store
            .insert_directed_edge_with_inline_property_bytes(a, b, Some(label), &[7, 0])
            .expect("edge");

        let err = set_inline_property_err(
            &store,
            &set_inline_property_ops("distance", Value::Null),
            handle,
        );
        assert!(
            matches!(err, PlanMutationError::NullInlineProperty { .. }),
            "got {err:?}"
        );
        // The previous value stays canonical; nothing replaced it.
        assert_eq!(
            find_out_edge_inline_property(&store, a, b),
            Some(vec![7, 0]),
            "failed NULL SET must not disturb the stored inline bytes"
        );
    }

    #[test]
    fn inline_edge_struct_set_missing_field_aborts_without_write() {
        let store = GraphStore::new();
        let (label, _property) = install_inline_struct_road_fixture();
        let (a, b, handle) = insert_inline_struct_edge(&store, label);

        // Shape change: the record omits `updated_at`, which the schema still indexes.
        let err = set_inline_property_err(
            &store,
            &set_inline_property_ops(
                "stats",
                Value::Record(vec![
                    ("score".into(), Value::Float32(1.0)),
                    ("confidence".into(), Value::Float32(0.5)),
                ]),
            ),
            handle,
        );
        assert!(
            matches!(err, PlanMutationError::InvalidInlinePropertyValue { .. }),
            "got {err:?}"
        );
        assert_eq!(
            find_out_edge_inline_property(&store, a, b),
            Some(pack_stats_inline_property(3.5, 0.75, 1_700_000_000)),
            "failed struct SET must keep every leaf byte, so leaf postings cannot go stale"
        );
    }

    #[test]
    fn inline_edge_struct_set_null_leaf_aborts_without_write() {
        let store = GraphStore::new();
        let (label, _property) = install_inline_struct_road_fixture();
        let (a, b, handle) = insert_inline_struct_edge(&store, label);

        let err = set_inline_property_err(
            &store,
            &set_inline_property_ops(
                "stats",
                Value::Record(vec![
                    ("score".into(), Value::Float32(2.0)),
                    ("confidence".into(), Value::Null),
                    ("updated_at".into(), Value::Uint64(5)),
                ]),
            ),
            handle,
        );
        assert!(
            matches!(err, PlanMutationError::InvalidInlinePropertyValue { .. }),
            "got {err:?}"
        );
        assert_eq!(
            find_out_edge_inline_property(&store, a, b),
            Some(pack_stats_inline_property(3.5, 0.75, 1_700_000_000)),
            "NULL leaf rejection must preserve all stored leaves"
        );
    }
}
