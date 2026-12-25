//! Plan operator dispatch (`execute_ops_from`).

use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;

use gleaph_graph_kernel::federation::ElementIdEncodingKey;
use gleaph_graph_kernel::index::MAX_POSTING_PAGE_HITS;

use crate::federation::FederationPort;
use gleaph_graph_kernel::plan_exec::ResolvedSearchWire;
use gleaph_graph_kernel::vector_index::MAX_VECTOR_SEARCH_TOP_K;
use leaph_gql::Value;
use leaph_gql_planner::plan::{InlineProcedureScope, KeyOrder, PhysicalPlan, PlanOp};

#[cfg(all(feature = "canbench", target_family = "wasm"))]
use canbench_rs::bench_scope;

use super::super::aggregate;
use super::super::error::PlanQueryError;
use super::super::row::PlanRow;
use super::context::ExecuteCtx;
use super::distinct_edges::binds_distinct_edges;
use super::expand::{
    ForeignDsts, OrderedExpandTop, VarLenCrossings, execute_expand, execute_var_len_expand,
};
use super::for_loop::execute_for;
use super::join::{execute_cartesian_product, execute_hash_join, merge_rows};
use super::path::execute_shortest_path;
use super::scan::{
    LIMITED_STREAMING_REMOTE_EXPAND_SOURCE, OrderedRange, ScanFilter,
    execute_conditional_index_scan, execute_edge_bind_endpoints, execute_edge_index_scan,
    execute_index_intersection, execute_index_scan, execute_index_union,
    execute_limited_streaming_prefix, execute_node_scan, limited_streaming_prefix_limit_idx,
    ordered_range,
};
use super::search_chain;
use super::set_operation::execute_set_operation;
use super::wcoj::execute_wcoj;
use super::{
    PlanBinding, binding_to_value, dedup_rows, ensure_simple_expand, ensure_var_len_expand,
    limit_value, plan_op_name, project_row, row_matches_all, sort_rows, topk_ordered_input,
};

/// Validate and build the invocation-local lookup for a Router-resolved non-leading `SEARCH`.
///
/// The wire is bounded by `MAX_VECTOR_SEARCH_TOP_K` at the Router, so this is O(hits) and the
/// resulting map size is capped. This function re-checks the bound at the Graph ingress as a
/// fail-closed guard against oversized or malicious payloads.
fn build_search_lookup(
    search_binding: &str,
    search_alias: &str,
    wire: &ResolvedSearchWire,
) -> Result<BTreeMap<u32, f64>, PlanQueryError> {
    if wire.vertex_hits.len() > MAX_VECTOR_SEARCH_TOP_K as usize {
        return Err(PlanQueryError::InvalidExpressionValue {
            expression: format!(
                "resolved SEARCH has {} hits, exceeding the maximum allowed {}",
                wire.vertex_hits.len(),
                MAX_VECTOR_SEARCH_TOP_K
            ),
        });
    }
    if wire.binding != search_binding {
        return Err(PlanQueryError::InvalidExpressionValue {
            expression: format!(
                "resolved SEARCH binding '{}' does not match plan binding '{}'",
                wire.binding, search_binding
            ),
        });
    }
    if wire.output_alias != search_alias {
        return Err(PlanQueryError::InvalidExpressionValue {
            expression: format!(
                "resolved SEARCH alias '{}' does not match plan alias '{}'",
                wire.output_alias, search_alias
            ),
        });
    }
    if wire.binding.is_empty() || wire.output_alias.is_empty() {
        return Err(PlanQueryError::InvalidExpressionValue {
            expression: "resolved SEARCH binding and alias must be non-empty".into(),
        });
    }
    let mut lookup = BTreeMap::new();
    for hit in &wire.vertex_hits {
        if !hit.value.is_finite() {
            return Err(PlanQueryError::InvalidExpressionValue {
                expression: format!(
                    "resolved SEARCH value for vertex {} is non-finite",
                    hit.local_vertex_id
                ),
            });
        }
        if lookup.insert(hit.local_vertex_id, hit.value).is_some() {
            return Err(PlanQueryError::InvalidExpressionValue {
                expression: format!(
                    "resolved SEARCH contains duplicate vertex id {}",
                    hit.local_vertex_id
                ),
            });
        }
    }
    Ok(lookup)
}

pub(crate) async fn execute_ops(
    ctx: &ExecuteCtx<'_>,
    ops: &[PlanOp],
) -> Result<Vec<PlanRow>, PlanQueryError> {
    execute_ops_from(ctx, ops, vec![PlanRow::new()]).await
}

/// Variables that operators in `ops` may bind (used to NULL-pad `OptionalMatch` miss rows).
///
/// Downstream mandatory [`Expand`] / [`ShortestPath`] ops skip rows whose traversal
/// endpoints are null-padded optional bindings instead of failing in [`vertex_binding`].
pub(super) fn subplan_written_vars(ops: &[PlanOp]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for op in ops {
        extend_subplan_written_vars_from_op(op, &mut out);
    }
    out
}

fn extend_subplan_written_vars_from_op(op: &PlanOp, out: &mut BTreeSet<String>) {
    match op {
        PlanOp::NodeScan { variable, .. }
        | PlanOp::IndexScan { variable, .. }
        | PlanOp::EdgeIndexScan { variable, .. }
        | PlanOp::IndexIntersection { variable, .. }
        | PlanOp::IndexUnion { variable, .. }
        | PlanOp::TextScan { variable, .. } => {
            out.insert(variable.to_string());
        }
        PlanOp::ConditionalIndexScan {
            candidates,
            fallback_variable,
            ..
        } => {
            out.insert(fallback_variable.to_string());
            for c in candidates {
                out.insert(c.variable.to_string());
            }
        }
        PlanOp::EdgeBindEndpoints {
            edge,
            near,
            far,
            hop_aux_binding,
            ..
        } => {
            out.insert(edge.to_string());
            out.insert(near.to_string());
            out.insert(far.to_string());
            if let Some(h) = hop_aux_binding {
                out.insert(h.to_string());
            }
            // When EdgeBindEndpoints execution is implemented, `far` must honor
            // `PlanRow::admits_vertex` if `far` is already vertex-bound.
        }
        PlanOp::Expand {
            edge,
            dst,
            hop_aux_binding,
            var_len,
            path_var,
            ..
        }
        | PlanOp::ExpandFilter {
            edge,
            dst,
            hop_aux_binding,
            var_len,
            path_var,
            ..
        } => {
            out.insert(edge.to_string());
            out.insert(dst.to_string());
            if let Some(h) = hop_aux_binding {
                out.insert(h.to_string());
            }
            if var_len.is_some()
                && let Some(p) = path_var
            {
                out.insert(p.to_string());
            }
        }
        PlanOp::ShortestPath { edge, path_var, .. } => {
            out.insert(edge.to_string());
            if let Some(p) = path_var {
                out.insert(p.to_string());
            }
        }
        PlanOp::Let { bindings } => {
            for b in bindings {
                out.insert(b.variable.clone());
            }
        }
        PlanOp::For {
            variable,
            ordinality,
            ..
        } => {
            out.insert(variable.to_string());
            if let Some(o) = ordinality {
                out.insert(o.to_string());
            }
        }
        PlanOp::Search { output, .. } => {
            out.insert(output.alias.to_string());
        }
        PlanOp::WorstCaseOptimalJoin { variables, edges } => {
            for v in variables {
                out.insert(v.to_string());
            }
            for e in edges {
                out.insert(e.variable.to_string());
                if let Some(h) = &e.hop_aux_binding {
                    out.insert(h.to_string());
                }
            }
        }
        PlanOp::OptionalMatch { sub_plan }
        | PlanOp::UseGraph {
            sub_plan: Some(sub_plan),
            ..
        } => {
            for child in sub_plan {
                extend_subplan_written_vars_from_op(child, out);
            }
        }
        PlanOp::UseGraph { sub_plan: None, .. } => {}
        // The pattern's elements are bound by a match or by the inserts.
        PlanOp::Merge {
            matcher, on_create, ..
        } => {
            for child in matcher.iter().chain(on_create) {
                extend_subplan_written_vars_from_op(child, out);
            }
        }
        PlanOp::HashJoin { left, right, .. } | PlanOp::CartesianProduct { left, right } => {
            for child in left {
                extend_subplan_written_vars_from_op(child, out);
            }
            for child in right {
                extend_subplan_written_vars_from_op(child, out);
            }
        }
        PlanOp::InlineProcedureCall { sub_plan, .. } => {
            for child in sub_plan.ops() {
                extend_subplan_written_vars_from_op(child, out);
            }
        }
        PlanOp::SetOperation { right, .. } => {
            for child in right.ops() {
                extend_subplan_written_vars_from_op(child, out);
            }
        }
        PlanOp::InsertVertex { variable, .. } => {
            if let Some(v) = variable {
                out.insert(v.to_string());
            }
        }
        PlanOp::InsertEdge { variable, .. } => {
            if let Some(v) = variable {
                out.insert(v.to_string());
            }
        }
        PlanOp::PropertyFilter { .. }
        | PlanOp::Filter { .. }
        | PlanOp::CallProcedure { .. }
        | PlanOp::Aggregate { .. }
        | PlanOp::Sort { .. }
        | PlanOp::Limit { .. }
        | PlanOp::TopK { .. }
        | PlanOp::SetProperties { .. }
        | PlanOp::RemoveProperties { .. }
        | PlanOp::DeleteVertex { .. }
        | PlanOp::DetachDeleteVertex { .. }
        | PlanOp::DeleteEdge { .. }
        // SemiApply emits its input rows unchanged: chain bindings are existential
        // probes that never surface as row writes ([ADR 0082]).
        | PlanOp::SemiApply { .. } => {}
        // A projection narrows the row; it binds no new name.
        | PlanOp::KeepBindings { .. } => {}
        // Edge-disjointness only drops rows.
        PlanOp::DistinctEdges { .. } => {}
        PlanOp::Project { columns, .. } | PlanOp::Materialize { columns, .. } => {
            for col in columns {
                if let Some(alias) = &col.alias {
                    out.insert(alias.to_string());
                }
            }
        }
    }
}

fn ops_contain_set_operation(ops: &[PlanOp]) -> bool {
    ops.iter().any(op_contains_set_operation)
}

fn op_contains_set_operation(op: &PlanOp) -> bool {
    match op {
        PlanOp::SetOperation { .. } => true,
        PlanOp::OptionalMatch { sub_plan }
        | PlanOp::UseGraph {
            sub_plan: Some(sub_plan),
            ..
        } => ops_contain_set_operation(sub_plan),
        PlanOp::UseGraph { sub_plan: None, .. } => false,
        PlanOp::HashJoin { left, right, .. } | PlanOp::CartesianProduct { left, right } => {
            ops_contain_set_operation(left) || ops_contain_set_operation(right)
        }
        PlanOp::InlineProcedureCall { sub_plan, .. } => ops_contain_set_operation(sub_plan.ops()),
        _ => false,
    }
}

async fn execute_optional_match(
    ctx: &ExecuteCtx<'_>,
    rows: Vec<PlanRow>,
    sub_plan: &[PlanOp],
    written: &BTreeSet<String>,
) -> Result<Vec<PlanRow>, PlanQueryError> {
    let mut out = Vec::new();
    for row in rows {
        let extended = execute_ops_from(ctx, sub_plan, vec![row.clone()]).await?;
        if extended.is_empty() {
            let mut padded = row;
            padded.pad_unbound_with_null(written);
            out.push(padded);
        } else {
            out.extend(extended);
        }
    }
    Ok(out)
}

/// Correlated semi-join execution ([ADR 0082]): probe the bounded chain once per
/// input row with that row's bindings visible (correlation on `source`), and keep the
/// input row iff ≥ 1 chain match exists. Survivors are emitted unchanged — never
/// duplicated per extra match, never null-padded, never extended with chain bindings.
///
/// The chain executes shard-locally through ordinary plan machinery exactly like
/// [`execute_optional_match`]; it inherits the same shard-local traversal boundary.
async fn execute_semi_apply(
    ctx: &ExecuteCtx<'_>,
    rows: Vec<PlanRow>,
    sub_plan: &[PlanOp],
) -> Result<Vec<PlanRow>, PlanQueryError> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let matches = execute_ops_from(ctx, sub_plan, vec![row.clone()]).await?;
        if !matches.is_empty() {
            out.push(row);
        }
    }
    Ok(out)
}

fn inline_seed_row(row: &PlanRow, scope: &InlineProcedureScope) -> Result<PlanRow, PlanQueryError> {
    match scope {
        InlineProcedureScope::ImplicitAll => Ok(row.clone()),
        InlineProcedureScope::Explicit(vars) => {
            let mut seed = PlanRow::new();
            for v in vars {
                match row.get(v.as_ref()) {
                    Some(binding) => {
                        seed.introduce(v.to_string(), binding.clone())?;
                    }
                    None => {
                        return Err(PlanQueryError::MissingBinding {
                            variable: v.to_string(),
                        });
                    }
                }
            }
            Ok(seed)
        }
    }
}

fn merge_inline_rows(
    store: &crate::facade::GraphStore,
    key: &ElementIdEncodingKey,
    outer: &PlanRow,
    inner: PlanRow,
) -> Result<PlanRow, PlanQueryError> {
    if let Some(merged) = merge_rows(outer, &inner) {
        return Ok(merged);
    }

    let mut merged = outer.clone();
    for (name, inner_binding) in inner.iter() {
        match outer.get(name) {
            Some(outer_binding)
                if inline_bindings_match(store, key, outer_binding, inner_binding)? => {}
            Some(_) => {
                return Err(PlanQueryError::InvalidExpressionValue {
                    expression: "inline CALL: conflicting bindings on merge".into(),
                });
            }
            None => merged.introduce(name.to_string(), inner_binding.clone())?,
        }
    }
    Ok(merged)
}

fn inline_bindings_match(
    store: &crate::facade::GraphStore,
    key: &ElementIdEncodingKey,
    left: &PlanBinding,
    right: &PlanBinding,
) -> Result<bool, PlanQueryError> {
    if left == right {
        return Ok(true);
    }
    // Element identity: names do not matter.
    let names = crate::plan::ElementNames::default();
    Ok(binding_to_value(store, key, names, left)? == binding_to_value(store, key, names, right)?)
}

async fn execute_inline_procedure_call(
    ctx: &ExecuteCtx<'_>,
    rows: Vec<PlanRow>,
    sub_plan: &PhysicalPlan,
    scope: &InlineProcedureScope,
    optional: bool,
) -> Result<Vec<PlanRow>, PlanQueryError> {
    let optional_padding_vars = inline_output_vars(sub_plan);
    let mut out = Vec::new();
    for outer_row in rows {
        let seed = inline_seed_row(&outer_row, scope)?;
        let sub_rows = execute_ops_from(ctx, sub_plan.ops(), vec![seed]).await?;
        if sub_rows.is_empty() {
            if optional {
                let mut padded = outer_row;
                padded.pad_unbound_with_null(&optional_padding_vars);
                out.push(padded);
            }
        } else {
            let key = crate::element_id_encoding::resolve_or_host_fixture(
                ctx.execution.element_id_encoding_key(),
            );
            for inner in sub_rows {
                out.push(merge_inline_rows(ctx.store, &key, &outer_row, inner)?);
            }
        }
    }
    Ok(out)
}

fn inline_output_vars(sub_plan: &PhysicalPlan) -> BTreeSet<String> {
    if !sub_plan.output().hydrates_all_row_bindings() {
        return sub_plan
            .output()
            .columns
            .iter()
            .map(|col| col.name.to_string())
            .collect();
    }
    subplan_written_vars(sub_plan.ops())
}

fn limited_streaming_prefix_expand_count(ops: &[PlanOp]) -> usize {
    ops.iter()
        .filter(|op| matches!(op, PlanOp::Expand { .. } | PlanOp::ExpandFilter { .. }))
        .count()
}

fn limited_streaming_prefix_has_remote_expand_source(ops: &[PlanOp], rows: &[PlanRow]) -> bool {
    ops.iter().any(|op| {
        let src = match op {
            PlanOp::Expand { src, .. } | PlanOp::ExpandFilter { src, .. } => src,
            _ => return false,
        };
        rows.iter()
            .any(|row| matches!(row.get(src.as_ref()), Some(PlanBinding::RemoteVertex(_))))
    })
}

/// The `TopK` a plan's leading index scan feeds in the scan's key order, with only row filters
/// between them: what the scan need read no further than the top rows for.
fn ordered_index_top(ops: &[PlanOp]) -> Option<usize> {
    let Some(PlanOp::IndexScan {
        ordered_by_sort: Some(_),
        ..
    }) = ops.first()
    else {
        return None;
    };
    let top = 1 + ops
        .get(1..)?
        .iter()
        .position(|op| !matches!(op, PlanOp::PropertyFilter { .. } | PlanOp::Filter { .. }))?;
    let PlanOp::TopK { order_by, .. } = ops.get(top)? else {
        return None;
    };
    leaph_gql_planner::ordered_delivery::index_ordered_delivery_active(&ops[..top], order_by)
        .map(|_| top)
}

/// Runs a plan's leading index scan and the row filters after it up to the `TopK` at `top`,
/// reading the index a page at a time in the delivered order and stopping once the filtered rows
/// fill the `TopK`'s offset and limit. The rows a full read would put first come first here too,
/// so the `TopK` keeps the same rows.
///
/// `None` when the scan is not one pageable range; the plan then runs as usual.
async fn execute_ordered_index_top(
    ctx: &ExecuteCtx<'_>,
    rows: &[PlanRow],
    ops: &[PlanOp],
    top: usize,
) -> Result<Option<Vec<PlanRow>>, PlanQueryError> {
    let (
        Some(PlanOp::IndexScan {
            variable,
            property,
            value,
            cmp,
            ordered_by_sort: Some(delivery),
            ..
        }),
        Some(PlanOp::TopK { k, offset, .. }),
        Some(ix),
    ) = (ops.first(), ops.get(top), ctx.index)
    else {
        return Ok(None);
    };
    let wanted = top_k_wanted(ctx, k, offset.as_ref())?;
    if wanted == 0 {
        return Ok(Some(Vec::new()));
    }
    let mut limit = u32::try_from(wanted)
        .unwrap_or(MAX_POSTING_PAGE_HITS)
        .clamp(MIN_ORDERED_PAGE_HITS, MAX_POSTING_PAGE_HITS);
    let mut request = match ordered_range(ctx, property, value, *cmp, limit)? {
        OrderedRange::Pages(request) => request,
        OrderedRange::Empty => return Ok(Some(Vec::new())),
        OrderedRange::Whole => return Ok(None),
    };
    let filters = &ops[1..top];
    let mut kept = Vec::new();
    loop {
        let page = ix.lookup_range_page(&request, delivery.order).await?;
        let bound = ctx
            .federation
            .bind_index_hits(ctx.store, rows, variable, &page.hits);
        kept.extend(execute_ops_from(ctx, filters, bound).await?);
        if page.done || kept.len() >= wanted {
            break;
        }
        let Some(next) = page.next else {
            break;
        };
        // A filter few rows pass, or hits of other shards, leave the rows short: read on in
        // growing pages.
        limit = limit.saturating_mul(2).min(MAX_POSTING_PAGE_HITS);
        request.after = Some(next);
        request.limit = limit;
    }
    Ok(Some(kept))
}

/// The rows a `TopK` with limit `k` after `offset` keeps or skips: what an ordered read must
/// deliver before it may stop.
pub(super) fn top_k_wanted(
    ctx: &ExecuteCtx<'_>,
    k: &leaph_gql::ast::Expr,
    offset: Option<&leaph_gql::ast::Expr>,
) -> Result<usize, PlanQueryError> {
    let evaluator = ctx.expr_evaluator(None);
    Ok(match offset {
        Some(expr) => limit_value(&evaluator.eval_expr(&PlanRow::new(), expr)?)?,
        None => 0,
    }
    .saturating_add(limit_value(&evaluator.eval_expr(&PlanRow::new(), k)?)?))
}

/// The smallest index page an ordered top read asks for, so a small `LIMIT` behind a selective
/// filter does not cost a call per row.
const MIN_ORDERED_PAGE_HITS: u32 = 64;

pub(crate) fn execute_ops_from<'a>(
    ctx: &'a ExecuteCtx<'a>,
    ops: &'a [PlanOp],
    initial_rows: Vec<PlanRow>,
) -> Pin<Box<dyn Future<Output = Result<Vec<PlanRow>, PlanQueryError>> + 'a>> {
    Box::pin(async move {
        let store = ctx.store;
        let parameters = ctx.parameters;
        let set_operation_input = ops_contain_set_operation(ops).then(|| initial_rows.clone());
        let mut rows = initial_rows;
        // Index of the nearest preceding `PlanOp::Aggregate` for resolving
        // `ExprKind::Aggregate` in post-aggregate ops (e.g. `HAVING`).
        let mut active_aggregate_op_idx: Option<usize> = None;

        let mut op_idx = 0;
        while op_idx < ops.len() {
            let op = &ops[op_idx];
            let aggregate_specs = active_aggregate_op_idx.and_then(|idx| match &ops[idx] {
                PlanOp::Aggregate { aggregates, .. } => Some(aggregates.as_slice()),
                _ => None,
            });
            let evaluator = ctx.expr_evaluator(aggregate_specs);
            if op_idx == 0
                && let Some(top) = ordered_index_top(ops)
                && let Some(taken) = execute_ordered_index_top(ctx, &rows, ops, top).await?
            {
                rows = taken;
                op_idx = top;
                continue;
            }
            if let Some(ordered) = OrderedExpandTop::find(ctx, ops, op_idx) {
                rows = ordered.execute(ctx, rows, ops).await?;
                op_idx = ordered.top();
                continue;
            }
            if let Some(limit_idx) = limited_streaming_prefix_limit_idx(ops, op_idx) {
                let prefix_ops = &ops[op_idx..=limit_idx];
                let expand_count = limited_streaming_prefix_expand_count(prefix_ops);
                if expand_count > 0
                    && limited_streaming_prefix_has_remote_expand_source(prefix_ops, &rows)
                {
                    // Remote expand sources need async placement/federated routing; execute the
                    // regular async operator path below.
                } else if expand_count > 1 {
                    // A later expand in the same prefix may see a remote vertex emitted by an
                    // earlier expand, so keep the original rows available for async fallback.
                    let streaming_input = rows;
                    let result = execute_limited_streaming_prefix(
                        ctx.store,
                        prefix_ops,
                        streaming_input.clone(),
                        ctx.parameters,
                        ctx.caller(),
                        &ctx.execution,
                        aggregate_specs,
                    );
                    match result {
                        Ok(result) => {
                            rows = result.rows;
                            if result.clears_active_aggregate {
                                active_aggregate_op_idx = None;
                            }
                            op_idx = limit_idx + 1;
                            continue;
                        }
                        Err(PlanQueryError::UnsupportedOp(op))
                            if op == LIMITED_STREAMING_REMOTE_EXPAND_SOURCE =>
                        {
                            rows = streaming_input;
                        }
                        Err(err) => return Err(err),
                    }
                } else {
                    let result = execute_limited_streaming_prefix(
                        ctx.store,
                        prefix_ops,
                        rows,
                        ctx.parameters,
                        ctx.caller(),
                        &ctx.execution,
                        aggregate_specs,
                    )?;
                    rows = result.rows;
                    if result.clears_active_aggregate {
                        active_aggregate_op_idx = None;
                    }
                    op_idx = limit_idx + 1;
                    continue;
                }
            }
            rows = match op {
                PlanOp::NodeScan {
                    variable,
                    label,
                    property_projection: _,
                } => {
                    // The property filter right after the scan may narrow it by a vertex column.
                    let filter = match ops.get(op_idx + 1) {
                        Some(PlanOp::PropertyFilter { predicates, .. }) => Some(ScanFilter {
                            predicates,
                            parameters,
                        }),
                        _ => None,
                    };
                    execute_node_scan(
                        store,
                        rows,
                        (variable, label.as_deref()),
                        &ctx.execution,
                        filter,
                    )?
                }
                PlanOp::IndexScan {
                    variable,
                    property,
                    value,
                    cmp,
                    property_projection: _,
                    ordered_by_sort,
                } => {
                    let order = ordered_by_sort
                        .as_ref()
                        .map_or(KeyOrder::Ascending, |delivery| delivery.order);
                    execute_index_scan(
                        ctx,
                        rows,
                        variable.as_ref(),
                        property.as_ref(),
                        value,
                        *cmp,
                        order,
                    )
                    .await?
                }
                PlanOp::ConditionalIndexScan {
                    candidates,
                    fallback_label,
                    fallback_variable,
                    property_projection: _,
                } => {
                    execute_conditional_index_scan(
                        ctx,
                        rows,
                        candidates,
                        fallback_label.as_deref(),
                        fallback_variable,
                    )
                    .await?
                }
                PlanOp::IndexIntersection {
                    variable,
                    scans,
                    property_projection: _,
                } => execute_index_intersection(ctx, rows, variable.as_ref(), scans).await?,
                PlanOp::IndexUnion {
                    variable,
                    arms,
                    property_projection: _,
                } => execute_index_union(ctx, rows, variable.as_ref(), arms).await?,
                PlanOp::EdgeIndexScan {
                    variable,
                    property,
                    value,
                    cmp,
                    property_projection: _,
                } => execute_edge_index_scan(crate::plan::query::executor::scan::EdgeIndexScan {
                    store,
                    index: ctx.index,
                    execution: &ctx.execution,
                    rows,
                    variable,
                    property,
                    scan_value: value,
                    cmp: *cmp,
                    parameters,
                })?,
                PlanOp::EdgeBindEndpoints {
                    edge,
                    near,
                    far,
                    direction,
                    label,
                    near_property_projection,
                    far_property_projection,
                    hop_aux_binding,
                } => execute_edge_bind_endpoints(
                    store,
                    &ctx.execution,
                    rows,
                    crate::plan::query::executor::scan::EdgeBindEndpoints {
                        edge,
                        near,
                        far,
                        direction: *direction,
                        label: label.as_deref(),
                        near_property_projection: near_property_projection.as_deref(),
                        far_property_projection: far_property_projection.as_deref(),
                        hop_aux_binding: hop_aux_binding.as_ref(),
                    },
                )?,
                PlanOp::PropertyFilter { predicates, .. } => rows
                    .into_iter()
                    .filter_map(|row| match row_matches_all(&evaluator, &row, predicates) {
                        Ok(true) => Some(Ok(row)),
                        Ok(false) => None,
                        Err(err) => Some(Err(err)),
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                PlanOp::Let { bindings } => rows
                    .into_iter()
                    .map(|mut row| -> Result<PlanRow, PlanQueryError> {
                        for binding in bindings {
                            let value = evaluator.eval_expr(&row, &binding.value)?;
                            row.introduce(binding.variable.clone(), PlanBinding::Value(value))?;
                        }
                        Ok(row)
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                PlanOp::For {
                    variable,
                    list,
                    ordinality,
                    offset_keyword,
                } => execute_for(
                    &evaluator,
                    rows,
                    variable.as_ref(),
                    list,
                    ordinality.as_deref(),
                    *offset_keyword,
                )?,
                PlanOp::DistinctEdges { edges } => rows
                    .into_iter()
                    .filter_map(|row| match binds_distinct_edges(ctx.store, &row, edges) {
                        Ok(true) => Some(Ok(row)),
                        Ok(false) => None,
                        Err(err) => Some(Err(err)),
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                PlanOp::Filter { condition } => rows
                    .into_iter()
                    .filter_map(|row| {
                        match row_matches_all(&evaluator, &row, std::slice::from_ref(condition)) {
                            Ok(true) => Some(Ok(row)),
                            Ok(false) => None,
                            Err(err) => Some(Err(err)),
                        }
                    })
                    .collect::<Result<Vec<_>, _>>()?,
                PlanOp::Expand { var_len, .. } => {
                    // The op is handed over whole; the arm used to re-spell its fields into both callees.
                    if var_len.is_some() {
                        ensure_var_len_expand()?;
                        execute_var_len_expand(op, ctx, rows, &[], VarLenCrossings::Stop).await?
                    } else {
                        ensure_simple_expand(var_len)?;
                        execute_expand(op, ctx, rows, &[], ForeignDsts::Here).await?
                    }
                }
                PlanOp::ExpandFilter {
                    var_len,
                    dst_filter,
                    ..
                } => {
                    if var_len.is_some() {
                        ensure_var_len_expand()?;
                        execute_var_len_expand(op, ctx, rows, dst_filter, VarLenCrossings::Stop)
                            .await?
                    } else {
                        ensure_simple_expand(var_len)?;
                        execute_expand(op, ctx, rows, dst_filter, ForeignDsts::Here).await?
                    }
                }
                PlanOp::ShortestPath { .. } => {
                    execute_shortest_path(op, ctx, rows, &ops[op_idx + 1..]).await?
                }
                PlanOp::Aggregate {
                    group_by,
                    aggregates,
                } => {
                    let agg_evaluator = ctx.expr_evaluator(None);
                    let out =
                        aggregate::execute_aggregate(rows, group_by, aggregates, &agg_evaluator)?;
                    active_aggregate_op_idx = Some(op_idx);
                    out
                }
                PlanOp::Project { columns, distinct } => {
                    #[cfg(all(feature = "canbench", target_family = "wasm"))]
                    let _scope = bench_scope("plan_op_project");
                    let proj_evaluator = ctx.expr_evaluator(aggregate_specs);
                    let mut projected = rows
                        .iter()
                        .map(|row| project_row(&proj_evaluator, row, columns))
                        .collect::<Result<Vec<_>, _>>()?;
                    if *distinct {
                        dedup_rows(&mut projected);
                    }
                    active_aggregate_op_idx = None;
                    projected
                }
                PlanOp::Limit { count, offset } => {
                    let offset = match offset {
                        Some(expr) => limit_value(&evaluator.eval_expr(&PlanRow::new(), expr)?)?,
                        None => 0,
                    };
                    let count = match count {
                        Some(expr) => {
                            Some(limit_value(&evaluator.eval_expr(&PlanRow::new(), expr)?)?)
                        }
                        None => None,
                    };
                    rows.into_iter()
                        .skip(offset)
                        .take(count.unwrap_or(usize::MAX))
                        .collect()
                }
                PlanOp::Sort { order_by } => sort_rows(&evaluator, rows, order_by)?,
                PlanOp::TopK {
                    order_by,
                    k,
                    offset,
                } => {
                    let offset = match offset {
                        Some(expr) => limit_value(&evaluator.eval_expr(&PlanRow::new(), expr)?)?,
                        None => 0,
                    };
                    let k = limit_value(&evaluator.eval_expr(&PlanRow::new(), k)?)?;
                    // When the pipeline prefix delivers rows ascending by
                    // this TopK's single key, stop consuming at the tie-group boundary
                    // past the survivors instead of materializing a full sort.
                    if leaph_gql_planner::ordered_delivery::index_ordered_delivery_active(
                        &ops[..op_idx],
                        order_by,
                    )
                    .is_some()
                    {
                        topk_ordered_input(&evaluator, rows, order_by, k, offset)?
                    } else {
                        sort_rows(&evaluator, rows, order_by)?
                            .into_iter()
                            .skip(offset)
                            .take(k)
                            .collect()
                    }
                }
                PlanOp::Materialize { columns, distinct } => {
                    let mut materialized = rows
                        .iter()
                        .map(|row| project_row(&evaluator, row, columns))
                        .collect::<Result<Vec<_>, _>>()?;
                    if *distinct {
                        dedup_rows(&mut materialized);
                    }
                    materialized
                }
                PlanOp::KeepBindings { bindings } => {
                    // ISO/IEC 39075:2024 16.3: the yield clause projects the binding table. Kept
                    // bindings keep their values; the pattern's other variables are dropped so
                    // later parts and the emitted row cannot see them.
                    let keep: BTreeSet<&str> = bindings.iter().map(AsRef::as_ref).collect();
                    rows.into_iter()
                        .map(|row| {
                            let mut kept = row.into_btree_map();
                            kept.retain(|name, _| keep.contains(name.as_str()));
                            PlanRow::from(kept)
                        })
                        .collect()
                }
                PlanOp::UseGraph {
                    graph_name: _,
                    sub_plan: Some(sub_plan),
                } => {
                    // v1 has a single physical GraphStore; USE scopes its sub-plan
                    // but does not route to a separate graph store yet.
                    execute_ops_from(ctx, sub_plan, rows).await?
                }
                PlanOp::UseGraph {
                    graph_name: _,
                    sub_plan: None,
                } => {
                    // Same single-store v1 behavior: a bare USE marker is metadata.
                    rows
                }
                PlanOp::CartesianProduct { left, right } => {
                    execute_cartesian_product(ctx, rows, left, right).await?
                }
                PlanOp::HashJoin {
                    left,
                    right,
                    join_keys,
                } => execute_hash_join(ctx, rows, left, right, join_keys).await?,
                PlanOp::WorstCaseOptimalJoin { variables, edges } => {
                    execute_wcoj(ctx, rows, variables, edges).await?
                }
                PlanOp::OptionalMatch { sub_plan } => {
                    let written = subplan_written_vars(sub_plan);
                    execute_optional_match(ctx, rows, sub_plan, &written).await?
                }
                PlanOp::SemiApply { sub_plan, .. } => {
                    execute_semi_apply(ctx, rows, sub_plan).await?
                }
                PlanOp::Search {
                    binding,
                    provider: _,
                    output,
                } => {
                    let Some(wire) = ctx.execution.resolved_search.as_ref() else {
                        return Err(PlanQueryError::UnsupportedOp(
                            "SEARCH is parsed and planned but Router lowering is not implemented yet",
                        ));
                    };
                    let mut lookup =
                        build_search_lookup(binding.as_ref(), output.alias.as_ref(), wire)?;
                    // ADR 0092: evaluate the lowered authorization chain per dispatched
                    // candidate seed BEFORE the prefix join. Dead seeds are dropped from
                    // the join lookup (they never join) and the per-shard survival counts
                    // are recorded as the execution receipt.
                    let receipt = search_chain::evaluate_search_chain_survivors(
                        ctx,
                        ops,
                        op_idx,
                        binding.as_ref(),
                        wire,
                        &mut lookup,
                    )
                    .await?;
                    {
                        let mut slot = ctx.search_chain_receipt.borrow_mut();
                        if slot.is_some() {
                            return Err(PlanQueryError::UnsupportedOp(
                                "SEARCH receipt already recorded: exactly one SEARCH binding per query (ADR 0092)",
                            ));
                        }
                        *slot = Some(receipt);
                    }
                    rows.into_iter()
                        .filter_map(|row| match row.get(binding.as_ref()) {
                            None => None,
                            Some(PlanBinding::Vertex(vertex_id)) => {
                                let local_id = u32::from(*vertex_id);
                                lookup.get(&local_id).map(|&value| {
                                    let mut out = row.clone();
                                    out.introduce(
                                        output.alias.to_string(),
                                        PlanBinding::Value(Value::Float64(value)),
                                    )?;
                                    Ok(out)
                                })
                            }
                            Some(_) => Some(Err(PlanQueryError::InvalidExpressionValue {
                                expression: format!("SEARCH binding '{binding}' is not a vertex"),
                            })),
                        })
                        .collect::<Result<Vec<_>, _>>()?
                }
                PlanOp::InlineProcedureCall {
                    sub_plan,
                    scope,
                    optional,
                } => execute_inline_procedure_call(ctx, rows, sub_plan, scope, *optional).await?,
                PlanOp::SetOperation { op, right } => {
                    let right_input = set_operation_input
                        .clone()
                        .expect("set operation input must exist when executing SetOperation");
                    execute_set_operation(ctx, rows, *op, right, right_input).await?
                }
                other if other.is_dml() => {
                    return Err(PlanQueryError::UnsupportedOp(plan_op_name(other)));
                }
                other => return Err(PlanQueryError::UnsupportedOp(plan_op_name(other))),
            };
            op_idx += 1;
        }

        Ok(rows)
    })
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use gleaph_graph_kernel::vector_index::MAX_VECTOR_SEARCH_TOP_K;

    #[test]
    fn executes_planner_use_graph_as_single_store_pass_through() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["PlannerQueryUseGraph"],
                [("name", Value::Text("Planner UseGraph".into()))],
            )
            .expect("insert vertex");
        let plan = plan_gql("USE myGraph MATCH (n:PlannerQueryUseGraph) RETURN n.name AS name");

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute planned query");

        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("name"),
            Some(&Value::Text("Planner UseGraph".into()))
        );
    }

    #[test]
    fn executes_a_graph_pattern_binding_table_projection() {
        let store = GraphStore::new();
        for name in ["Keep Bindings A", "Keep Bindings B"] {
            store
                .insert_vertex_named(
                    ["PlannerKeepBindings"],
                    [("name", Value::Text(name.into()))],
                )
                .expect("insert vertex");
        }
        // `YIELD n` keeps only `n`; the pattern's edge/path variables would be dropped if present.
        let plan = plan_gql("MATCH (n:PlannerKeepBindings) YIELD n RETURN n.name AS name");

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute planned query");

        assert_eq!(result.rows.len(), 2);
    }

    #[test]
    fn a_projected_away_binding_is_not_readable() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["PlannerKeepBindingsDrop"],
                [("name", Value::Text("dropped".into()))],
            )
            .expect("insert vertex");
        // The projection keeps `other`, so reading `n` after it must fail: ISO 16.3's yield clause
        // drops the pattern's unyielded variables instead of leaving them readable.
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("PlannerKeepBindingsDrop".into()),
                property_projection: None,
            },
            PlanOp::KeepBindings {
                bindings: vec!["other".into()],
            },
            PlanOp::Project {
                columns: vec![ProjectColumn {
                    expr: Expr::new(ExprKind::Variable("n".into())),
                    alias: Some("name".into()),
                }],
                distinct: false,
            },
        ]);

        let error = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect_err("a dropped binding must not be readable");
        assert!(
            matches!(error, PlanQueryError::MissingBinding { .. }),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn executes_planner_cartesian_product_for_independent_matches() {
        let store = GraphStore::new();
        for name in ["Planner CP Alice", "Planner CP Bob"] {
            store
                .insert_vertex_named(
                    ["PlannerQueryCartesianPerson"],
                    [("name", Value::Text(name.into()))],
                )
                .expect("insert person");
        }
        for city in ["Planner CP Tokyo", "Planner CP Paris"] {
            store
                .insert_vertex_named(
                    ["PlannerQueryCartesianCity"],
                    [("name", Value::Text(city.into()))],
                )
                .expect("insert city");
        }
        let plan = plan_gql(
            "MATCH (a:PlannerQueryCartesianPerson) MATCH (b:PlannerQueryCartesianCity) \
             RETURN a.name AS person, b.name AS city",
        );
        assert!(
            plan.ops()
                .iter()
                .any(|op| matches!(op, PlanOp::CartesianProduct { .. }))
        );

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute planned query");

        assert_eq!(result.rows.len(), 4);
        assert!(result.rows.iter().any(|row| {
            row.get("person") == Some(&Value::Text("Planner CP Alice".into()))
                && row.get("city") == Some(&Value::Text("Planner CP Tokyo".into()))
        }));
        assert!(result.rows.iter().any(|row| {
            row.get("person") == Some(&Value::Text("Planner CP Bob".into()))
                && row.get("city") == Some(&Value::Text("Planner CP Paris".into()))
        }));
    }

    #[test]
    fn optional_match_planner_null_padding_when_no_edge() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["OptMatchA"], [("name", Value::Text("solo".into()))])
            .expect("insert vertex");
        let gql = "MATCH (n:OptMatchA) OPTIONAL MATCH (n)-[e:OptMatchRel]->(m:OptMatchB) \
                   RETURN n.name AS nn, m.name AS mn";
        let plan = plan_gql(gql);
        assert!(
            plan.ops()
                .iter()
                .any(|op| matches!(op, PlanOp::OptionalMatch { .. })),
            "expected OptionalMatch in plan: {:?}",
            plan.ops()
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute optional match");

        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("nn"), Some(&Value::Text("solo".into())));
        assert_eq!(result.rows[0].get("mn"), Some(&Value::Null));
    }

    #[test]
    fn optional_match_planner_returns_m_when_edge_exists() {
        let store = GraphStore::new();
        let n = store
            .insert_vertex_named(["OptMatchA2"], [("name", Value::Text("a".into()))])
            .expect("insert n");
        let m = store
            .insert_vertex_named(["OptMatchB2"], [("name", Value::Text("buddy".into()))])
            .expect("insert m");
        store
            .insert_directed_edge_named(n, m, Some("OptMatchRel2"), Vec::<(&str, Value)>::new())
            .expect("insert edge");
        let gql = "MATCH (n:OptMatchA2) OPTIONAL MATCH (n)-[e:OptMatchRel2]->(m:OptMatchB2) \
                   RETURN m.name AS mn";
        let plan = plan_gql(gql);
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute optional match");

        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("mn"), Some(&Value::Text("buddy".into())));
    }

    #[test]
    fn optional_match_leading_empty_graph_null_binds_pattern_var() {
        let store = GraphStore::new();
        let gql = "OPTIONAL MATCH (n:OptMatchLeading) RETURN n IS NULL AS is_n_null";
        let plan = plan_gql(gql);
        assert!(
            plan.ops()
                .iter()
                .any(|op| matches!(op, PlanOp::OptionalMatch { .. })),
            "expected OptionalMatch: {:?}",
            plan.ops()
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute leading optional");

        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("is_n_null"), Some(&Value::Bool(true)));
    }

    #[test]
    fn mandatory_match_after_optional_miss_drops_null_bound_rows() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["OptChainA"], Vec::<(&str, Value)>::new())
            .expect("insert a");
        store
            .insert_vertex_named(["OptChainB"], Vec::<(&str, Value)>::new())
            .expect("insert b");
        crate::test_labels::edge_label_id_for_name("OptChainRel");
        let gql = "MATCH (a:OptChainA) OPTIONAL MATCH (a)-[e:OptChainRel]->(b:OptChainB) \
                   MATCH (b)-[e2:OptChainRel]->(c:OptChainB) RETURN a, b, c";
        let plan = plan_gql(gql);
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("mandatory match after optional miss should not error");
        assert!(
            result.rows.is_empty(),
            "optional miss leaves b null; mandatory follow-on match should drop the row: {:?}",
            result.rows
        );
    }

    #[test]
    fn mandatory_match_after_optional_hit_continues_chain() {
        let store = GraphStore::new();
        let a = store
            .insert_vertex_named(["OptChainA2"], Vec::<(&str, Value)>::new())
            .expect("insert a");
        let b = store
            .insert_vertex_named(["OptChainB2"], Vec::<(&str, Value)>::new())
            .expect("insert b");
        let c = store
            .insert_vertex_named(["OptChainC2"], Vec::<(&str, Value)>::new())
            .expect("insert c");
        store
            .insert_directed_edge_named(a, b, Some("OptChainRel2"), Vec::<(&str, Value)>::new())
            .expect("a->b");
        store
            .insert_directed_edge_named(b, c, Some("OptChainRel2"), Vec::<(&str, Value)>::new())
            .expect("b->c");
        let gql = "MATCH (a:OptChainA2) OPTIONAL MATCH (a)-[e:OptChainRel2]->(b:OptChainB2) \
                   MATCH (b)-[e2:OptChainRel2]->(c:OptChainC2) RETURN a, b, c";
        let plan = plan_gql(gql);
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("mandatory match after optional hit");
        assert_eq!(result.rows.len(), 1);
    }

    #[test]
    fn rebound_node_label_is_enforced_without_rescan() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["RebindA"], Vec::<(&str, Value)>::new())
            .expect("insert a");
        let gql = "MATCH (a:RebindA) MATCH (a:RebindB) RETURN a";
        let plan = plan_gql(gql);
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("rebound label check");
        assert!(
            result.rows.is_empty(),
            "vertex labeled RebindA must not satisfy rebound RebindB match: {:?}",
            result.rows
        );
    }

    #[test]
    fn rebound_label_succeeds_when_vertex_has_both_labels() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["DualA", "DualB"], Vec::<(&str, Value)>::new())
            .expect("insert dual-label vertex");
        let gql = "MATCH (a:DualA) MATCH (a:DualB) RETURN a";
        let plan = plan_gql(gql);
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("dual-label rebound");
        assert_eq!(
            result.rows.len(),
            1,
            "vertex with both labels must satisfy sequential label matches: {:?}",
            result.rows
        );
    }

    // Manual NodeScan + PropertyFilter plans: `plan_gql` may emit IndexScan for inline
    // label properties, which fails in tests without an index client.    #[test]
    fn rebound_inline_property_fails_when_value_mismatches() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["PropRebindA"], [("nick", Value::Text("x".into()))])
            .expect("insert a");
        let nick_eq = |value: &str| {
            Expr::new(ExprKind::Compare {
                left: Box::new(Expr::new(ExprKind::PropertyAccess {
                    expr: Box::new(Expr::var("a")),
                    property: "nick".into(),
                })),
                op: CmpOp::Eq,
                right: Box::new(Expr::new(ExprKind::Literal(Value::Text(value.into())))),
            })
        };
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "a".into(),
                label: Some("PropRebindA".into()),
                property_projection: None,
            },
            PlanOp::PropertyFilter {
                predicates: vec![nick_eq("x")],
                stage: 0,
            },
            PlanOp::PropertyFilter {
                predicates: vec![nick_eq("y")],
                stage: 0,
            },
            PlanOp::Project {
                columns: vec![project(var("a"), "a")],
                distinct: false,
            },
        ]);
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("rebound inline property mismatch");
        assert!(
            result.rows.is_empty(),
            "stricter rebound property must filter mismatched rows: {:?}",
            result.rows
        );
    }

    #[test]
    fn rebound_inline_property_succeeds_when_value_matches() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["PropRebindB"], [("nick", Value::Text("same".into()))])
            .expect("insert a");
        let nick_eq = Expr::new(ExprKind::Compare {
            left: Box::new(Expr::new(ExprKind::PropertyAccess {
                expr: Box::new(Expr::var("a")),
                property: "nick".into(),
            })),
            op: CmpOp::Eq,
            right: Box::new(Expr::new(ExprKind::Literal(Value::Text("same".into())))),
        });
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "a".into(),
                label: Some("PropRebindB".into()),
                property_projection: None,
            },
            PlanOp::PropertyFilter {
                predicates: vec![nick_eq.clone()],
                stage: 0,
            },
            PlanOp::PropertyFilter {
                predicates: vec![nick_eq],
                stage: 0,
            },
            PlanOp::Project {
                columns: vec![project(var("a"), "a")],
                distinct: false,
            },
        ]);
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("rebound inline property match");
        assert_eq!(result.rows.len(), 1);
    }

    #[test]
    fn optional_match_manual_null_padding_edge_and_dst() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["OptManualN"], Vec::<(&str, Value)>::new())
            .expect("insert n");
        let expand = PlanOp::Expand {
            ordered_by: None,
            src: "n".into(),
            edge: "e".into(),
            dst: "m".into(),
            direction: EdgeDirection::PointingRight,
            label: Some("OptManualRel".into()),
            label_expr: None,
            var_len: None,
            indexed_edge_equality: None,
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            edge_property_projection: None,
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: true,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        };
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("OptManualN".into()),
                property_projection: None,
            },
            PlanOp::OptionalMatch {
                sub_plan: vec![expand],
            },
            PlanOp::Project {
                columns: vec![
                    project(Expr::new(ExprKind::IsNull(Box::new(var("e")))), "e_null"),
                    project(Expr::new(ExprKind::IsNull(Box::new(var("m")))), "m_null"),
                ],
                distinct: false,
            },
        ]);

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute manual optional");

        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("e_null"), Some(&Value::Bool(true)));
        assert_eq!(result.rows[0].get("m_null"), Some(&Value::Bool(true)));
    }

    #[test]
    fn optional_match_inline_property_on_null_edge_returns_null() {
        let store = GraphStore::new();
        let label_id = crate::test_labels::edge_label_id_for_name("NullWgtRel");
        crate::test_labels::install_test_edge_inline_property_profile(
            label_id,
            gleaph_graph_kernel::entry::EdgeInlinePropertyProfile {
                byte_width: 2,
                encoding: gleaph_graph_kernel::entry::EdgeInlinePropertyEncoding::RawU16,
            },
        );
        crate::test_labels::install_test_edge_inline_property(
            label_id,
            crate::test_labels::property_id_for_name("distance"),
        );
        store
            .insert_vertex_named(["NullWgtN"], Vec::<(&str, Value)>::new())
            .expect("insert n");
        let gql = "MATCH (n:NullWgtN) OPTIONAL MATCH (n)-[e:NullWgtRel]->(m) \
                   RETURN e.distance AS w";
        let plan = plan_gql(gql);
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("inline property on optional miss should return null");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("w"), Some(&Value::Null));
    }

    #[test]
    fn executes_union_all_composite_query() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["SetOpUnionA"], [("name", Value::Text("alpha".into()))])
            .expect("insert a");
        store
            .insert_vertex_named(["SetOpUnionB"], [("name", Value::Text("beta".into()))])
            .expect("insert b");
        let plan = plan_statement_gql(
            "MATCH (n:SetOpUnionA) RETURN n.name AS name \
             UNION ALL \
             MATCH (m:SetOpUnionB) RETURN m.name AS name",
        );
        assert!(
            plan.ops()
                .iter()
                .any(|op| matches!(op, PlanOp::SetOperation { .. })),
            "expected SetOperation: {:?}",
            plan.ops()
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("union all");
        assert_eq!(result.rows.len(), 2);
        let names: Vec<_> = result
            .rows
            .iter()
            .filter_map(|r| r.get("name"))
            .cloned()
            .collect();
        assert!(names.contains(&Value::Text("alpha".into())));
        assert!(names.contains(&Value::Text("beta".into())));
    }

    #[test]
    fn executes_union_distinct_dedups_matching_rows() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["SetOpDistinct"], [("k", Value::Int64(1))])
            .expect("insert");
        let plan = plan_statement_gql(
            "MATCH (n:SetOpDistinct) RETURN n.k AS k \
             UNION \
             MATCH (m:SetOpDistinct) RETURN m.k AS k",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("union distinct");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("k"), Some(&Value::Int64(1)));
    }

    #[test]
    fn executes_union_distinct_dedups_projected_vertex_rows() {
        let store = GraphStore::new();
        let vertex = store
            .insert_vertex_named(["SetOpVertexDistinct"], [("k", Value::Int64(1))])
            .expect("insert");
        let plan = plan_statement_gql(
            "MATCH (n:SetOpVertexDistinct) RETURN n \
             UNION \
             MATCH (m:SetOpVertexDistinct) RETURN m AS n",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("union distinct");
        assert_eq!(result.rows.len(), 1);
        let Value::Record(record) = result.rows[0].get("n").expect("n") else {
            panic!("expected vertex record");
        };
        assert_eq!(
            record
                .iter()
                .find_map(|(key, value)| (key == "id").then_some(value)),
            Some(&Value::Uint64(u64::from(vertex)))
        );
    }

    #[test]
    fn executes_except_removes_right_branch_rows() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["SetOpExceptL"], [("k", Value::Int64(1))])
            .expect("left");
        store
            .insert_vertex_named(["SetOpExceptR"], [("k", Value::Int64(2))])
            .expect("right");
        let plan = plan_statement_gql(
            "MATCH (n:SetOpExceptL) RETURN n.k AS k \
             EXCEPT \
             MATCH (m:SetOpExceptR) RETURN m.k AS k",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("except");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("k"), Some(&Value::Int64(1)));
    }

    #[test]
    fn executes_except_distinct_dedups_left_branch_rows() {
        let store = GraphStore::new();
        for _ in 0..2 {
            store
                .insert_vertex_named(["SetOpExceptDup"], [("k", Value::Int64(1))])
                .expect("left");
        }
        let plan = plan_statement_gql(
            "MATCH (n:SetOpExceptDup) RETURN n.k AS k \
             EXCEPT \
             MATCH (m:SetOpExceptMissing) RETURN m.k AS k",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("except distinct");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("k"), Some(&Value::Int64(1)));
    }

    #[test]
    fn executes_intersect_all_preserves_multiplicity() {
        let store = GraphStore::new();
        for _ in 0..2 {
            store
                .insert_vertex_named(["SetOpIntersect"], [("k", Value::Int64(7))])
                .expect("insert");
        }
        let plan = plan_statement_gql(
            "MATCH (n:SetOpIntersect) RETURN n.k AS k \
             INTERSECT ALL \
             MATCH (m:SetOpIntersect) RETURN m.k AS k",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("intersect all");
        assert_eq!(result.rows.len(), 2);
    }

    #[test]
    fn executes_otherwise_returns_left_when_non_empty() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["OtherwiseLeft"],
                [("name", Value::Text("left-only".into()))],
            )
            .expect("insert left");
        store
            .insert_vertex_named(
                ["OtherwiseRight"],
                [("name", Value::Text("right-fallback".into()))],
            )
            .expect("insert right");
        let plan = plan_statement_gql(
            "MATCH (n:OtherwiseLeft) RETURN n.name AS name \
             OTHERWISE \
             MATCH (m:OtherwiseRight) RETURN m.name AS name",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("otherwise non-empty left");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("name"),
            Some(&Value::Text("left-only".into()))
        );
    }

    #[test]
    fn executes_otherwise_falls_back_when_left_empty() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["OtherwiseRightOnly"],
                [("name", Value::Text("fallback".into()))],
            )
            .expect("insert right");
        let plan = plan_statement_gql(
            "MATCH (n:OtherwiseMissing) RETURN n.name AS name \
             OTHERWISE \
             MATCH (m:OtherwiseRightOnly) RETURN m.name AS name",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("otherwise empty left");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("name"),
            Some(&Value::Text("fallback".into()))
        );
    }

    #[test]
    fn executes_chained_otherwise_reaches_third_branch() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["OtherwisePresentC"],
                [("name", Value::Text("third".into()))],
            )
            .expect("insert third");
        let plan = plan_statement_gql(
            "MATCH (n:OtherwiseMissingA) RETURN n.name AS name \
             OTHERWISE \
             MATCH (m:OtherwiseMissingB) RETURN m.name AS name \
             OTHERWISE \
             MATCH (p:OtherwisePresentC) RETURN p.name AS name",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("chained otherwise");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("name"),
            Some(&Value::Text("third".into()))
        );
    }

    #[test]
    fn executes_for_literal_list() {
        let store = GraphStore::new();
        let plan = plan_gql("FOR x IN [1, 2, 3] RETURN x");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("for literal");
        assert_eq!(result.rows.len(), 3);
        assert_eq!(result.rows[0].get("x"), Some(&Value::Int64(1)));
        assert_eq!(result.rows[2].get("x"), Some(&Value::Int64(3)));
    }

    #[test]
    fn executes_for_with_ordinality() {
        let store = GraphStore::new();
        let plan = plan_gql("FOR x IN [10, 20] WITH ORDINALITY i RETURN x, i");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("for ordinality");
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0].get("i"), Some(&Value::Int64(1)));
        assert_eq!(result.rows[1].get("i"), Some(&Value::Int64(2)));
    }

    #[test]
    fn executes_for_with_offset() {
        let store = GraphStore::new();
        let plan = plan_gql("FOR x IN [10, 20] WITH OFFSET o RETURN x, o");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("for offset");
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0].get("o"), Some(&Value::Int64(0)));
        assert_eq!(result.rows[1].get("o"), Some(&Value::Int64(1)));
    }

    #[test]
    fn executes_for_empty_list_returns_no_rows() {
        let store = GraphStore::new();
        let plan = plan_gql("FOR x IN [] RETURN x");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("for empty");
        assert!(result.rows.is_empty());
    }

    #[test]
    fn executes_for_after_match_expands_list_property() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["ForTagsNode"],
                [(
                    "tags",
                    Value::List(vec![Value::Text("x".into()), Value::Text("y".into())]),
                )],
            )
            .expect("insert");
        let plan = plan_gql("MATCH (n:ForTagsNode) FOR t IN n.tags RETURN t");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("for after match");
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0].get("t"), Some(&Value::Text("x".into())));
        assert_eq!(result.rows[1].get("t"), Some(&Value::Text("y".into())));
    }

    #[test]
    fn inline_basic_correlated_call_returns_projected_binding() {
        let store = GraphStore::new();
        let vertex = store
            .insert_vertex_named(["InlineBasic"], Vec::<(&str, Value)>::new())
            .expect("insert");
        let plan = plan_gql("MATCH (n:InlineBasic) CALL { RETURN n AS x } RETURN x");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("inline basic");
        assert_eq!(result.rows.len(), 1);
        let Value::Record(record) = result.rows[0].get("x").expect("x") else {
            panic!("expected vertex record for x");
        };
        assert_eq!(
            record
                .iter()
                .find_map(|(key, value)| (key == "id").then_some(value)),
            Some(&Value::Uint64(u64::from(vertex)))
        );
    }

    #[test]
    fn inline_call_expands_row_cardinality() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["InlineFor"], [("name", Value::Text("for-node".into()))])
            .expect("insert");
        let plan = plan_gql(
            "MATCH (n:InlineFor) CALL { FOR x IN [1, 2] RETURN x } RETURN n.name AS name, x",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("inline for");
        assert_eq!(result.rows.len(), 2);
        assert_eq!(
            result.rows[0].get("name"),
            Some(&Value::Text("for-node".into()))
        );
        assert_eq!(result.rows[1].get("name"), result.rows[0].get("name"));
        assert_eq!(result.rows[0].get("x"), Some(&Value::Int64(1)));
        assert_eq!(result.rows[1].get("x"), Some(&Value::Int64(2)));
    }

    #[test]
    fn inline_call_filters_outer_row_when_subquery_empty() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["InlineEmpty"], Vec::<(&str, Value)>::new())
            .expect("insert");
        let plan = plan_gql(
            "MATCH (n:InlineEmpty) CALL { MATCH (m:DefinitelyMissing) RETURN m } RETURN n",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("inline empty subquery");
        assert!(result.rows.is_empty());
    }

    #[test]
    fn inline_scoped_call_reads_listed_variable() {
        let store = GraphStore::new();
        let vertex = store
            .insert_vertex_named(["InlineScope"], Vec::<(&str, Value)>::new())
            .expect("insert");
        let plan = plan_gql("MATCH (n:InlineScope) CALL (n) { RETURN n AS x } RETURN x");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("inline scoped");
        assert_eq!(result.rows.len(), 1);
        let Value::Record(record) = result.rows[0].get("x").expect("x") else {
            panic!("expected vertex record for x");
        };
        assert_eq!(
            record
                .iter()
                .find_map(|(key, value)| (key == "id").then_some(value)),
            Some(&Value::Uint64(u64::from(vertex)))
        );
    }

    #[test]
    fn inline_explicit_empty_scope_runs_independent_subquery() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["InlineEmptyScope"], Vec::<(&str, Value)>::new())
            .expect("insert");
        let plan = plan_gql("MATCH (n:InlineEmptyScope) CALL () { RETURN 1 AS x } RETURN n, x");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("inline explicit empty scope");
        assert_eq!(result.rows.len(), 1);
        assert!(result.rows[0].contains_key("n"));
        assert_eq!(result.rows[0].get("x"), Some(&Value::Int64(1)));
    }

    #[test]
    fn inline_return_star_preserves_outer_bindings() {
        let store = GraphStore::new();
        let vertex = store
            .insert_vertex_named(["InlineReturnStar"], Vec::<(&str, Value)>::new())
            .expect("insert");
        let plan = plan_gql("MATCH (n:InlineReturnStar) CALL { RETURN * } RETURN n");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("inline return star");
        assert_eq!(result.rows.len(), 1);
        let Value::Record(record) = result.rows[0].get("n").expect("n") else {
            panic!("expected vertex record for n");
        };
        assert_eq!(
            record
                .iter()
                .find_map(|(key, value)| (key == "id").then_some(value)),
            Some(&Value::Uint64(u64::from(vertex)))
        );
    }

    #[test]
    fn inline_scoped_return_star_preserves_outer_bindings() {
        let store = GraphStore::new();
        let vertex = store
            .insert_vertex_named(["InlineScopedReturnStar"], Vec::<(&str, Value)>::new())
            .expect("insert");
        let plan = plan_gql("MATCH (n:InlineScopedReturnStar) CALL (n) { RETURN * } RETURN n");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("inline scoped return star");
        assert_eq!(result.rows.len(), 1);
        let Value::Record(record) = result.rows[0].get("n").expect("n") else {
            panic!("expected vertex record for n");
        };
        assert_eq!(
            record
                .iter()
                .find_map(|(key, value)| (key == "id").then_some(value)),
            Some(&Value::Uint64(u64::from(vertex)))
        );
    }

    #[test]
    fn inline_composite_union_reads_outer_binding() {
        let store = GraphStore::new();
        let vertex = store
            .insert_vertex_named(["InlineUnion"], Vec::<(&str, Value)>::new())
            .expect("insert");
        let plan =
            plan_gql("MATCH (n:InlineUnion) CALL { RETURN n AS x UNION RETURN n AS x } RETURN x");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("inline union");
        assert_eq!(result.rows.len(), 1);
        let Value::Record(record) = result.rows[0].get("x").expect("x") else {
            panic!("expected vertex record for x");
        };
        assert_eq!(
            record
                .iter()
                .find_map(|(key, value)| (key == "id").then_some(value)),
            Some(&Value::Uint64(u64::from(vertex)))
        );
    }

    #[test]
    fn inline_otherwise_falls_back_to_outer_binding() {
        let store = GraphStore::new();
        let vertex = store
            .insert_vertex_named(["InlineOtherwise"], Vec::<(&str, Value)>::new())
            .expect("insert");
        let plan = plan_gql(
            "MATCH (n:InlineOtherwise) CALL { \
             MATCH (m:MissingInlineOtherwise) RETURN m AS x \
             OTHERWISE \
             RETURN n AS x \
             } RETURN x",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("inline otherwise");
        assert_eq!(result.rows.len(), 1);
        let Value::Record(record) = result.rows[0].get("x").expect("x") else {
            panic!("expected vertex record for x");
        };
        assert_eq!(
            record
                .iter()
                .find_map(|(key, value)| (key == "id").then_some(value)),
            Some(&Value::Uint64(u64::from(vertex)))
        );
    }

    #[test]
    fn inline_optional_call_null_pads_subquery_bindings() {
        let store = GraphStore::new();
        let vertex = store
            .insert_vertex_named(["InlineOptional"], Vec::<(&str, Value)>::new())
            .expect("insert");
        let plan = plan_gql(
            "MATCH (n:InlineOptional) OPTIONAL CALL { \
             MATCH (m:MissingOptionalInline) RETURN m AS x \
             } RETURN n, x",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("inline optional");
        assert_eq!(result.rows.len(), 1);
        let Value::Record(record) = result.rows[0].get("n").expect("n") else {
            panic!("expected vertex record for n");
        };
        assert_eq!(
            record
                .iter()
                .find_map(|(key, value)| (key == "id").then_some(value)),
            Some(&Value::Uint64(u64::from(vertex)))
        );
        assert_eq!(result.rows[0].get("x"), Some(&Value::Null));
    }

    #[test]
    fn inline_optional_call_does_not_export_internal_match_bindings() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["InlineOptionalNoLeak"], Vec::<(&str, Value)>::new())
            .expect("insert");
        let plan = plan_gql(
            "MATCH (n:InlineOptionalNoLeak) OPTIONAL CALL { \
             MATCH (m:MissingOptionalInlineNoLeak) RETURN m AS x \
             } RETURN *",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("inline optional no leak");
        assert_eq!(result.rows.len(), 1);
        assert!(result.rows[0].contains_key("n"));
        assert_eq!(result.rows[0].get("x"), Some(&Value::Null));
        assert!(
            !result.rows[0].contains_key("m"),
            "internal MATCH variable must not leak from OPTIONAL CALL miss: {:?}",
            result.rows[0]
        );
    }

    #[test]
    fn search_join_empty_resolved_relation_runs_remaining_plan() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["EmptySearchDoc"], [("title", Value::Text("any".into()))])
            .expect("insert any");

        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "d".into(),
                label: Some("EmptySearchDoc".into()),
                property_projection: None,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: Expr::var("query"),
                    limit: Expr::int(10),
                    filter: None,
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind: SearchOutputKind::Score,
                    alias: "similarity".into(),
                },
            },
            PlanOp::Aggregate {
                group_by: Vec::new(),
                aggregates: vec![agg_spec(AggregateFunc::CountStar, None, false, Some("c"))],
            },
            PlanOp::Project {
                columns: vec![project(
                    Expr::new(ExprKind::Aggregate {
                        func: AggregateFunc::CountStar,
                        expr: None,
                        expr2: None,
                        distinct: false,
                        order_by: None,
                        filter: None,
                    }),
                    "c",
                )],
                distinct: false,
            },
        ]);

        let ctx = GqlExecutionContext {
            resolved_search: Some(ResolvedSearchWire {
                binding: "d".into(),
                output_alias: "similarity".into(),
                vertex_hits: Vec::new(),
            }),
            ..GqlExecutionContext::default()
        };

        let result = store
            .execute_plan_query(&plan, &params(), ctx)
            .expect("empty search relation must still execute remaining plan");
        assert_eq!(
            result.rows.len(),
            1,
            "global aggregate over empty join input must produce one row"
        );
        assert_eq!(
            result.rows[0].get("c"),
            Some(&Value::Int64(0)),
            "count over empty search join must be 0"
        );
    }

    #[test]
    fn search_join_filters_non_hits_and_binds_score() {
        let store = GraphStore::new();
        let hit = store
            .insert_vertex_named(["SearchJoinDoc"], [("title", Value::Text("hit".into()))])
            .expect("insert hit");
        store
            .insert_vertex_named(["SearchJoinDoc"], [("title", Value::Text("miss".into()))])
            .expect("insert miss");

        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "d".into(),
                label: Some("SearchJoinDoc".into()),
                property_projection: None,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: Expr::var("query"),
                    limit: Expr::int(10),
                    filter: None,
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind: SearchOutputKind::Score,
                    alias: "similarity".into(),
                },
            },
            PlanOp::Project {
                columns: vec![
                    project(prop("d", "title"), "title"),
                    project(var("similarity"), "similarity"),
                ],
                distinct: false,
            },
        ]);

        let ctx = GqlExecutionContext {
            resolved_search: Some(ResolvedSearchWire {
                binding: "d".into(),
                output_alias: "similarity".into(),
                vertex_hits: vec![ResolvedSearchVertexHitWire {
                    local_vertex_id: u32::from(hit),
                    value: 0.75,
                }],
            }),
            ..GqlExecutionContext::default()
        };

        let result = store
            .execute_plan_query(&plan, &params(), ctx)
            .expect("search join");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("title"),
            Some(&Value::Text("hit".into()))
        );
        assert_eq!(
            result.rows[0].get("similarity"),
            Some(&Value::Float64(0.75))
        );
    }

    #[test]
    fn search_join_preserves_row_multiplicity_for_same_hit() {
        let store = GraphStore::new();
        let d = store
            .insert_vertex_named(
                ["SearchMultiDoc"],
                [("title", Value::Text("shared".into()))],
            )
            .expect("insert d");
        let a1 = store
            .insert_vertex_named(
                ["SearchMultiAuthor"],
                [("name", Value::Text("alice".into()))],
            )
            .expect("insert a1");
        let a2 = store
            .insert_vertex_named(["SearchMultiAuthor"], [("name", Value::Text("bob".into()))])
            .expect("insert a2");
        store
            .insert_directed_edge_named(
                a1,
                d,
                Some("SearchMultiWrote"),
                Vec::<(&str, Value)>::new(),
            )
            .expect("edge a1->d");
        store
            .insert_directed_edge_named(
                a2,
                d,
                Some("SearchMultiWrote"),
                Vec::<(&str, Value)>::new(),
            )
            .expect("edge a2->d");

        let plan = plan_gql(
            "MATCH (a:SearchMultiAuthor)-[:SearchMultiWrote]->(d:SearchMultiDoc) \
             SEARCH d IN (VECTOR INDEX doc_vec FOR $query LIMIT 10) SCORE AS similarity \
             RETURN a.name AS author, similarity",
        );

        let ctx = GqlExecutionContext {
            resolved_search: Some(ResolvedSearchWire {
                binding: "d".into(),
                output_alias: "similarity".into(),
                vertex_hits: vec![ResolvedSearchVertexHitWire {
                    local_vertex_id: u32::from(d),
                    value: 0.9,
                }],
            }),
            ..GqlExecutionContext::default()
        };

        let result = store
            .execute_plan_query(&plan, &params(), ctx)
            .expect("search join multiplicity");
        assert_eq!(result.rows.len(), 2);
        let authors: Vec<_> = result
            .rows
            .iter()
            .map(|r| r.get("author").cloned().expect("author"))
            .collect();
        let mut expected = vec![Value::Text("alice".into()), Value::Text("bob".into())];
        expected.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        let mut got = authors.clone();
        got.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        assert_eq!(got, expected);
        for row in &result.rows {
            assert_eq!(row.get("similarity"), Some(&Value::Float64(0.9)));
        }
    }

    #[test]
    fn let_of_a_bound_pattern_variable_is_a_plan_error_not_an_overwrite() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["LetRebind"], [("name", Value::Text("a".into()))])
            .expect("insert vertex");
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("LetRebind".into()),
                property_projection: None,
            },
            PlanOp::Let {
                bindings: vec![LetBinding {
                    span: Span::DUMMY,
                    variable: "n".into(),
                    value: Expr::int(1),
                }],
            },
        ]);
        let err = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect_err("LET must not replace the bound vertex");
        assert!(
            matches!(err, PlanQueryError::VariableAlreadyBound { ref variable } if variable == "n"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn search_join_missing_binding_is_inner_join_miss() {
        let store = GraphStore::new();
        let plan = plan(vec![
            PlanOp::Let {
                bindings: vec![LetBinding {
                    span: Span::DUMMY,
                    variable: "other".into(),
                    value: Expr::int(1),
                }],
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: Expr::var("query"),
                    limit: Expr::int(10),
                    filter: None,
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind: SearchOutputKind::Score,
                    alias: "similarity".into(),
                },
            },
            PlanOp::Project {
                columns: vec![
                    project(var("other"), "other"),
                    project(var("similarity"), "similarity"),
                ],
                distinct: false,
            },
        ]);

        let ctx = GqlExecutionContext {
            resolved_search: Some(ResolvedSearchWire {
                binding: "d".into(),
                output_alias: "similarity".into(),
                vertex_hits: vec![ResolvedSearchVertexHitWire {
                    local_vertex_id: 999,
                    value: 0.5,
                }],
            }),
            ..GqlExecutionContext::default()
        };

        let result = store
            .execute_plan_query(&plan, &params(), ctx)
            .expect("search join miss");
        assert!(result.rows.is_empty());
    }

    #[test]
    fn search_join_non_vertex_binding_is_error() {
        let store = GraphStore::new();
        let plan = plan(vec![
            PlanOp::Let {
                bindings: vec![LetBinding {
                    span: Span::DUMMY,
                    variable: "d".into(),
                    value: Expr::int(1),
                }],
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: Expr::var("query"),
                    limit: Expr::int(10),
                    filter: None,
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind: SearchOutputKind::Score,
                    alias: "similarity".into(),
                },
            },
        ]);

        let ctx = GqlExecutionContext {
            resolved_search: Some(ResolvedSearchWire {
                binding: "d".into(),
                output_alias: "similarity".into(),
                vertex_hits: vec![ResolvedSearchVertexHitWire {
                    local_vertex_id: 1,
                    value: 0.5,
                }],
            }),
            ..GqlExecutionContext::default()
        };

        let err = store
            .execute_plan_query(&plan, &params(), ctx)
            .expect_err("search non-vertex binding");
        assert!(
            err.to_string().contains("is not a vertex"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn search_join_rejects_mismatched_context() {
        let store = GraphStore::new();
        let plan = plan(vec![PlanOp::Search {
            binding: "d".into(),
            provider: SearchProviderPlan::VectorIndex {
                text: None,
                index_name: vec!["doc_vec".into()],
                query: Expr::var("query"),
                limit: Expr::int(10),
                filter: None,
                expand: None,
                rerank: None,
            },
            output: SearchOutputPlan {
                kind: SearchOutputKind::Score,
                alias: "similarity".into(),
            },
        }]);

        let ctx = GqlExecutionContext {
            resolved_search: Some(ResolvedSearchWire {
                binding: "wrong".into(),
                output_alias: "similarity".into(),
                vertex_hits: Vec::new(),
            }),
            ..GqlExecutionContext::default()
        };

        let err = store
            .execute_plan_query(&plan, &params(), ctx)
            .expect_err("search mismatch");
        assert!(
            err.to_string().contains("does not match plan binding"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn search_join_rejects_duplicate_vertex_hits() {
        let store = GraphStore::new();
        let plan = plan(vec![PlanOp::Search {
            binding: "d".into(),
            provider: SearchProviderPlan::VectorIndex {
                text: None,
                index_name: vec!["doc_vec".into()],
                query: Expr::var("query"),
                limit: Expr::int(10),
                filter: None,
                expand: None,
                rerank: None,
            },
            output: SearchOutputPlan {
                kind: SearchOutputKind::Score,
                alias: "similarity".into(),
            },
        }]);

        let ctx = GqlExecutionContext {
            resolved_search: Some(ResolvedSearchWire {
                binding: "d".into(),
                output_alias: "similarity".into(),
                vertex_hits: vec![
                    ResolvedSearchVertexHitWire {
                        local_vertex_id: 7,
                        value: 0.1,
                    },
                    ResolvedSearchVertexHitWire {
                        local_vertex_id: 7,
                        value: 0.2,
                    },
                ],
            }),
            ..GqlExecutionContext::default()
        };

        let err = store
            .execute_plan_query(&plan, &params(), ctx)
            .expect_err("duplicate hits");
        assert!(
            err.to_string().contains("duplicate vertex id"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn search_join_rejects_non_finite_value() {
        let store = GraphStore::new();
        let plan = plan(vec![PlanOp::Search {
            binding: "d".into(),
            provider: SearchProviderPlan::VectorIndex {
                text: None,
                index_name: vec!["doc_vec".into()],
                query: Expr::var("query"),
                limit: Expr::int(10),
                filter: None,
                expand: None,
                rerank: None,
            },
            output: SearchOutputPlan {
                kind: SearchOutputKind::Score,
                alias: "similarity".into(),
            },
        }]);

        let ctx = GqlExecutionContext {
            resolved_search: Some(ResolvedSearchWire {
                binding: "d".into(),
                output_alias: "similarity".into(),
                vertex_hits: vec![ResolvedSearchVertexHitWire {
                    local_vertex_id: 7,
                    value: f64::NAN,
                }],
            }),
            ..GqlExecutionContext::default()
        };

        let err = store
            .execute_plan_query(&plan, &params(), ctx)
            .expect_err("non-finite value");
        assert!(
            err.to_string().contains("non-finite"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn search_join_without_context_fails_closed() {
        let store = GraphStore::new();
        let plan = plan(vec![PlanOp::Search {
            binding: "d".into(),
            provider: SearchProviderPlan::VectorIndex {
                text: None,
                index_name: vec!["doc_vec".into()],
                query: Expr::var("query"),
                limit: Expr::int(10),
                filter: None,
                expand: None,
                rerank: None,
            },
            output: SearchOutputPlan {
                kind: SearchOutputKind::Score,
                alias: "similarity".into(),
            },
        }]);

        let err = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect_err("search without context");
        assert!(
            err.to_string()
                .contains("Router lowering is not implemented yet"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn search_join_rejects_oversized_resolved_search() {
        let store = GraphStore::new();
        let d = store
            .insert_vertex_named(["OversizedDoc"], [("title", Value::Text("d".into()))])
            .expect("insert d");
        let oversized_hits: Vec<_> = (0..=MAX_VECTOR_SEARCH_TOP_K)
            .map(|i| ResolvedSearchVertexHitWire {
                local_vertex_id: u32::from(d) + i,
                value: 0.1 * f64::from(i),
            })
            .collect();
        let ctx = GqlExecutionContext {
            resolved_search: Some(ResolvedSearchWire {
                binding: "d".into(),
                output_alias: "distance".into(),
                vertex_hits: oversized_hits,
            }),
            ..Default::default()
        };
        let plan = plan(vec![PlanOp::Search {
            binding: "d".into(),
            provider: SearchProviderPlan::VectorIndex {
                text: None,
                index_name: vec!["doc_vec".into()],
                query: Expr::var("query"),
                limit: Expr::int(10),
                filter: None,
                expand: None,
                rerank: None,
            },
            output: SearchOutputPlan {
                kind: SearchOutputKind::Distance,
                alias: "distance".into(),
            },
        }]);

        let err = store
            .execute_plan_query(&plan, &params(), ctx)
            .expect_err("oversized resolved SEARCH must fail");
        assert!(
            err.to_string().contains("exceeding the maximum allowed"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn unsupported_operator_returns_stable_error() {
        let store = GraphStore::new();
        let cases = vec![
            (
                PlanOp::CallProcedure {
                    name: vec!["db".into(), "labels".into()],
                    args: Vec::new(),
                    yield_columns: None,
                    optional: false,
                },
                "CallProcedure",
            ),
            (
                PlanOp::Search {
                    binding: "d".into(),
                    provider: SearchProviderPlan::VectorIndex {
                        text: None,
                        index_name: vec!["document_embedding".into()],
                        query: Expr::var("query"),
                        limit: Expr::int(100),
                        filter: None,
                        expand: None,
                        rerank: None,
                    },
                    output: SearchOutputPlan {
                        kind: SearchOutputKind::Score,
                        alias: "similarity".into(),
                    },
                },
                "SEARCH is parsed and planned but Router lowering is not implemented yet",
            ),
        ];

        for (op, expected_name) in cases {
            let plan = plan(vec![op]);
            let err = store
                .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
                .expect_err("operator should be unsupported in v1");

            assert!(
                matches!(err, PlanQueryError::UnsupportedOp(name) if name == expected_name),
                "expected UnsupportedOp({expected_name}), got {err:?}"
            );
        }
    }

    // ──── SemiApply execution matrix ([ADR 0082]) ────

    use leaph_gql_planner::plan::SemiHop;

    /// Terminal conjunct `<variable>.principal_id = 'caller-x'`.
    fn principal_eq(variable: &str) -> Expr {
        Expr::new(ExprKind::Compare {
            left: Box::new(prop(variable, "principal_id")),
            op: CmpOp::Eq,
            right: Box::new(Expr::new(ExprKind::Literal(Value::Text(
                "caller-x".to_owned(),
            )))),
        })
    }

    fn is_labeled(variable: &str, label: &str) -> Expr {
        Expr::new(ExprKind::IsLabeled {
            expr: Box::new(var(variable)),
            label: LabelExpr::Name(label.into()),
            negated: false,
        })
    }

    /// One-hop chain `(d)-[:GRANTED_TO]->(a:Account)` carrying the terminal conjuncts.
    fn grant_chain_hop(dst_filter: Vec<Expr>) -> Vec<PlanOp> {
        vec![PlanOp::ExpandFilter {
            ordered_by: None,
            src: "d".into(),
            edge: "__chain_e1".into(),
            dst: "a".into(),
            direction: EdgeDirection::PointingRight,
            label: Some("GRANTED_TO".into()),
            label_expr: None,
            var_len: None,
            indexed_edge_equality: None,
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            dst_filter,
            edge_property_projection: None,
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: false,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        }]
    }

    fn semi_apply_doc_plan(sub_plan: Vec<PlanOp>) -> leaph_gql_planner::PhysicalPlan {
        let hops = vec![SemiHop {
            edge_label: "GRANTED_TO".into(),
            direction: EdgeDirection::PointingRight,
            dst_variable: "a".into(),
            dst_label: "Account".into(),
        }];
        plan(vec![
            PlanOp::NodeScan {
                variable: "d".into(),
                label: Some("SemiDoc".into()),
                property_projection: None,
            },
            PlanOp::SemiApply {
                source: "d".into(),
                hops,
                terminal_predicates: vec![],
                sub_plan,
            },
            PlanOp::Project {
                columns: vec![project(prop("d", "name"), "doc")],
                distinct: false,
            },
        ])
    }

    /// Fixture names → returned vertex ids: `d1` matches through `ax1`; `d2` has no
    /// `GRANTED_TO` edge; `d3` matches through two accounts (`ax2`, `ax3`); `d4`'s only
    /// grant points at an account failing the terminal predicate.
    fn semi_fixture(store: &GraphStore) -> (VertexId, VertexId, VertexId, VertexId) {
        let doc = |name: &str| {
            store
                .insert_vertex_named(["SemiDoc"], [("name", Value::Text(name.to_owned()))])
                .expect("insert doc")
        };
        let d1 = doc("d1");
        let d2 = doc("d2");
        let d3 = doc("d3");
        let d4 = doc("d4");
        let account = |principal: &str| {
            store
                .insert_vertex_named(
                    ["Account"],
                    [("principal_id", Value::Text(principal.to_owned()))],
                )
                .expect("insert account")
        };
        let ax1 = account("caller-x");
        let ax2 = account("caller-x");
        let ax3 = account("caller-x");
        let other = account("other");
        let edge = |src, dst| {
            store
                .insert_directed_edge_named(
                    src,
                    dst,
                    Some("GRANTED_TO"),
                    Vec::<(&str, Value)>::new(),
                )
                .expect("insert granted_to edge")
        };
        edge(d1, ax1);
        edge(d3, ax2);
        edge(d3, ax3);
        edge(d4, other);
        (d1, d2, d3, d4)
    }

    fn semi_doc_names(result: &PlanQueryResult) -> Vec<String> {
        result
            .rows
            .iter()
            .map(|row| match row.get("doc") {
                Some(Value::Text(name)) => name.clone(),
                other => panic!("unexpected binding {other:?}"),
            })
            .collect()
    }

    #[test]
    fn semi_apply_keeps_matching_rows_and_drops_non_matches_silently() {
        let store = GraphStore::new();
        let (_d1, _d2, _d3, _d4) = semi_fixture(&store);
        let sub_plan = grant_chain_hop(vec![is_labeled("a", "Account"), principal_eq("a")]);
        let result = store
            .execute_plan_query(
                &semi_apply_doc_plan(sub_plan),
                &params(),
                GqlExecutionContext::default(),
            )
            .expect("execute semi apply");
        assert_eq!(
            semi_doc_names(&result),
            ["d1", "d3"],
            "matching rows survive; non-matches are absent, never errors"
        );

        // Wrong-implementation probe: without the SemiApply the scan yields every row.
        let unfiltered = store
            .execute_plan_query(
                &plan(vec![
                    PlanOp::NodeScan {
                        variable: "d".into(),
                        label: Some("SemiDoc".into()),
                        property_projection: None,
                    },
                    PlanOp::Project {
                        columns: vec![project(prop("d", "name"), "doc")],
                        distinct: false,
                    },
                ]),
                &params(),
                GqlExecutionContext::default(),
            )
            .expect("plain scan");
        assert_eq!(unfiltered.rows.len(), 4);
    }

    #[test]
    fn semi_apply_multi_match_never_duplicates_the_input_row() {
        let store = GraphStore::new();
        let (_d1, _d2, _d3, _d4) = semi_fixture(&store);
        let sub_plan = grant_chain_hop(vec![principal_eq("a")]);
        let result = store
            .execute_plan_query(
                &semi_apply_doc_plan(sub_plan),
                &params(),
                GqlExecutionContext::default(),
            )
            .expect("execute semi apply");
        assert_eq!(
            semi_doc_names(&result),
            ["d1", "d3"],
            "two granting accounts on d3 must still yield one row"
        );
        // No chain bindings ever surface on output rows ([ADR 0082]).
        for row in &result.rows {
            assert!(row.get("a").is_none(), "chain binding leaked: {row:?}");
            assert!(row.get("__chain_e1").is_none());
        }
    }

    #[test]
    fn semi_apply_bounded_first_match_probe_preserves_results() {
        // Short-circuit shape: the Router bounds each probe at one proof row. Results
        // must be identical to the unbounded probe, including when an earlier candidate
        // fails the terminal predicate but a later one matches.
        let store = GraphStore::new();
        let (_d1, _d2, _d3, _d4) = semi_fixture(&store);
        let mut bounded = grant_chain_hop(vec![principal_eq("a")]);
        bounded.push(PlanOp::Limit {
            count: Some(Expr::int(1)),
            offset: None,
        });
        let unbounded = grant_chain_hop(vec![principal_eq("a")]);
        let run = |sub_plan: Vec<PlanOp>| {
            let result = store
                .execute_plan_query(
                    &semi_apply_doc_plan(sub_plan),
                    &params(),
                    GqlExecutionContext::default(),
                )
                .expect("bounded probe");
            semi_doc_names(&result)
        };
        assert_eq!(run(bounded), ["d1", "d3"]);
        assert_eq!(run(unbounded), ["d1", "d3"]);
    }

    /// A label guard (`NOT IsLabeled(a, L) OR ...`) passes a vertex of another label, but not a
    /// binding reduced to a record of properties: its labels are unknown, not absent.
    #[test]
    fn a_label_guard_needs_the_vertex_to_pass_a_row() {
        let store = GraphStore::new();
        semi_fixture(&store);
        let run = |projection: Option<Arc<[Str]>>, label| {
            let mut hop = grant_chain_hop(Vec::new());
            if let PlanOp::ExpandFilter {
                dst_property_projection,
                ..
            } = &mut hop[0]
            {
                *dst_property_projection = projection;
            }
            let mut ops = vec![PlanOp::NodeScan {
                variable: "d".into(),
                label: Some("SemiDoc".into()),
                property_projection: None,
            }];
            ops.extend(hop);
            ops.push(PlanOp::PropertyFilter {
                predicates: vec![Expr::new(ExprKind::Not(Box::new(is_labeled("a", label))))],
                stage: 0,
            });
            store
                .execute_plan_query(&plan(ops), &params(), GqlExecutionContext::default())
                .expect("guarded expansion")
                .rows
                .len()
        };
        let record = || Some(["principal_id".into()].into());
        assert_eq!(run(None, "SemiDoc"), 4, "accounts carry another label");
        assert_eq!(run(None, "Account"), 0);
        assert_eq!(run(record(), "SemiDoc"), 0, "a record has no known labels");
        assert_eq!(run(record(), "Account"), 0);
    }
}
