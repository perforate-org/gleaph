use gleaph_graph_kernel::entry::TaggedEdgeLabelId;
use std::collections::BTreeMap;

use candid::Principal;
use gleaph_graph_kernel::entry::Edge;
use gleaph_graph_kernel::entry::VertexId;
use leaph_gql::Value;
use leaph_gql::ast::Expr;
use leaph_gql_planner::plan::{AggregateSpec, PlanOp};

use crate::facade::GraphStore;
use crate::gql_execution_context::{GqlExecutionContext, ScanPosition};
use crate::plan::query::error::PlanQueryError;
use crate::plan::query::executor::context::QueryExprEvaluator;
use crate::plan::query::executor::distinct_edges::binds_distinct_edges;
use crate::plan::query::executor::expand::{
    EdgeEqualityStreamFilter, ExpandDst, build_expanded_row, collect_var_len_expand_rows,
    csr_offset_fast_path_for_expand, edge_binding_for_scanned_expand,
    edge_binding_matches_label_expr, edge_equality_stream_filter, edge_matches_label_expr,
    edge_matches_stream_filter, expand_accepts_remote_dst, expand_candidates_for_expand_op_into,
    visit_csr_expand_fast_path,
};
use crate::plan::query::executor::expand::{ExpandCommon, expand_common};
use crate::plan::query::executor::{
    EdgeSequenceOrder, PlanBinding, dst_filter_is_dst_vertex_only, ensure_simple_expand,
    ensure_var_len_expand, limit_value, project_row, row_matches_all,
    vertex_row_matches_dst_filters,
};
use crate::plan::query::row::PlanRow;

struct LimitedRows {
    offset_remaining: usize,
    take_remaining: usize,
    rows: Vec<PlanRow>,
    /// A paged read's leading scan (ADR 0158); `None` for every other walk.
    page: Option<PageScan>,
}

/// Where a paged read's leading scan is: where it resumes, and the vertex the latest rows came
/// from.
struct PageScan {
    resume: Option<ScanPosition>,
    /// The seed variable whose vertex each initial row is anchored on; `None` when the leading
    /// scan anchors the page.
    seeds: Option<String>,
    /// The vertex being scanned, the rows of it the page skipped, and the rows it took.
    anchor: Option<VertexId>,
    skipped: u32,
    taken: u32,
    budget: ScanBudget,
}

/// Vertices one page may anchor on, so a filter few vertices pass cannot make one page scan the
/// whole label: past them the page ends with the rows it has, and the cursor goes on from there.
pub(crate) const PAGE_ANCHOR_BUDGET: u32 = 16_384;

/// How many more vertices a page may anchor on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScanBudget {
    Left(u32),
    /// The page wanted another vertex and had none left: it ends short of its `LIMIT`.
    Spent,
}

impl PageScan {
    fn new(resume: Option<ScanPosition>, seeds: Option<String>) -> Self {
        Self {
            resume,
            seeds,
            anchor: None,
            skipped: 0,
            taken: 0,
            budget: ScanBudget::Left(PAGE_ANCHOR_BUDGET),
        }
    }

    /// The scan moves to `anchor`: the rows of it to skip, those an earlier page returned; `None`
    /// when the page has anchored on as many vertices as it may, and ends before this one.
    fn enter(&mut self, anchor: VertexId) -> Option<u32> {
        let ScanBudget::Left(left) = self.budget else {
            return None;
        };
        let Some(left) = left.checked_sub(1) else {
            self.budget = ScanBudget::Spent;
            return None;
        };
        self.budget = ScanBudget::Left(left);
        self.anchor = Some(anchor);
        self.skipped = self
            .resume
            .filter(|resume| resume.anchor == anchor)
            .map_or(0, |resume| resume.rows);
        self.taken = 0;
        Some(self.skipped)
    }

    /// Whether the page ended because it ran out of vertices to anchor on.
    fn is_spent(&self) -> bool {
        self.budget == ScanBudget::Spent
    }

    /// The position after the last row the page took.
    fn position(&self) -> Option<ScanPosition> {
        Some(ScanPosition {
            anchor: self.anchor?,
            rows: self.skipped.saturating_add(self.taken),
        })
    }
}

impl LimitedRows {
    fn new(offset: usize, count: usize) -> Self {
        Self {
            offset_remaining: offset,
            take_remaining: count,
            rows: Vec::new(),
            page: None,
        }
    }

    fn is_done(&self) -> bool {
        self.take_remaining == 0
    }

    fn push(&mut self, row: PlanRow) -> bool {
        if self.offset_remaining > 0 {
            self.offset_remaining -= 1;
            return false;
        }
        if self.take_remaining == 0 {
            return true;
        }
        self.rows.push(row);
        if let Some(page) = &mut self.page {
            page.taken = page.taken.saturating_add(1);
        }
        self.take_remaining -= 1;
        self.take_remaining == 0
    }
}

/// One source of truth for operators that emit exactly one row per input row. Both the
/// streaming-prefix admission and the CSR early-stop guard use this predicate; keeping a
/// second hand-maintained list is how `KeepBindings` previously diverged.
fn streaming_op_preserves_row_cardinality(op: &PlanOp) -> bool {
    match op {
        PlanOp::Project { distinct, .. } => !distinct,
        PlanOp::Let { .. } | PlanOp::KeepBindings { .. } => true,
        _ => false,
    }
}

fn streaming_ops_preserve_row_cardinality_after(ops: &[PlanOp], start: usize) -> bool {
    ops[start..]
        .iter()
        .all(streaming_op_preserves_row_cardinality)
}

pub(crate) fn limited_streaming_prefix_limit_idx(
    ops: &[PlanOp],
    start_idx: usize,
) -> Option<usize> {
    for (idx, op) in ops.iter().enumerate().skip(start_idx) {
        match op {
            PlanOp::Limit { count: Some(_), .. } => return Some(idx),
            PlanOp::Limit { count: None, .. } => return None,
            op if streaming_prefix_op_supported(op) => {}
            _ => return None,
        }
    }
    None
}

fn streaming_prefix_op_supported(op: &PlanOp) -> bool {
    matches!(
        op,
        PlanOp::NodeScan { .. }
            | PlanOp::PropertyFilter { .. }
            | PlanOp::Filter { .. }
            | PlanOp::DistinctEdges { .. }
            | PlanOp::Expand { .. }
            | PlanOp::ExpandFilter { .. }
    ) || streaming_op_preserves_row_cardinality(op)
}

pub(crate) fn execute_limited_streaming_prefix(
    store: &GraphStore,
    ops: &[PlanOp],
    initial_rows: Vec<PlanRow>,
    parameters: &BTreeMap<String, Value>,
    caller: Option<Principal>,
    execution: &GqlExecutionContext,
    aggregate_specs: Option<&[AggregateSpec]>,
) -> Result<super::LimitedStreamingPrefixResult, PlanQueryError> {
    let walk = PrefixWalk {
        store,
        parameters,
        caller,
        execution,
        aggregate_specs,
    };
    walk.run(ops, initial_rows, None).map(|(result, _)| result)
}

/// A paged read's first page or its next one (ADR 0158): the plan's leading vertex scan and the
/// streaming ops up to its `LIMIT`, run from `resume`.
pub(crate) struct PagePrefix {
    /// The page's rows, before the ops after the `LIMIT`.
    pub(crate) rows: Vec<PlanRow>,
    /// Where the page ended, when it filled its `LIMIT`: more rows may follow.
    pub(crate) next: Option<ScanPosition>,
    /// The index of the first op after the `LIMIT`.
    pub(crate) rest: usize,
}

/// What a page's rows come from (ADR 0158).
#[derive(Clone, Copy, Debug)]
pub(crate) enum PageSource<'a> {
    /// The plan's leading vertex scan, over this shard's label postings.
    LeadingScan,
    /// The Router's seed rows, one per index posting in index order, binding this variable.
    Seeds(&'a str),
}

/// Runs the leading streaming prefix of `ops` as one page (ADR 0158).
///
/// # Errors
///
/// [`PlanQueryError::NotPageable`] when the plan does not start with a vertex scan (or, seeded,
/// with rows) that stream to a `LIMIT` without `OFFSET`, and what the walk returns.
pub(crate) fn execute_page_prefix(
    store: &GraphStore,
    ops: &[PlanOp],
    initial_rows: Vec<PlanRow>,
    parameters: &BTreeMap<String, Value>,
    execution: &GqlExecutionContext,
    page: (PageSource<'_>, Option<ScanPosition>),
) -> Result<PagePrefix, PlanQueryError> {
    let (source, resume) = page;
    if matches!(source, PageSource::LeadingScan)
        && !matches!(ops.first(), Some(PlanOp::NodeScan { .. }))
    {
        return Err(PlanQueryError::NotPageable(
            "the query must start by matching vertices by label or from one property index",
        ));
    }
    let Some(limit_idx) = limited_streaming_prefix_limit_idx(ops, 0) else {
        return Err(PlanQueryError::NotPageable(
            "the query needs a LIMIT that rows reach in scan order (no ORDER BY, aggregate or DISTINCT before it)",
        ));
    };
    let prefix = ops.get(..=limit_idx).unwrap_or_default();
    if matches!(
        prefix.last(),
        Some(PlanOp::Limit {
            offset: Some(_),
            ..
        })
    ) {
        return Err(PlanQueryError::NotPageable(
            "a paged query takes no OFFSET: the cursor says where the page starts",
        ));
    }
    let walk = PrefixWalk {
        store,
        parameters,
        caller: execution.caller,
        execution,
        aggregate_specs: None,
    };
    let page = PageScan::new(
        resume,
        match source {
            PageSource::LeadingScan => None,
            PageSource::Seeds(variable) => Some(variable.to_owned()),
        },
    );
    let (result, next) = walk.run(prefix, initial_rows, Some(page))?;
    Ok(PagePrefix {
        rows: result.rows,
        next,
        rest: limit_idx.saturating_add(1),
    })
}

/// What a limited streaming walk reads besides its ops and rows.
struct PrefixWalk<'a> {
    store: &'a GraphStore,
    parameters: &'a BTreeMap<String, Value>,
    caller: Option<Principal>,
    execution: &'a GqlExecutionContext,
    aggregate_specs: Option<&'a [AggregateSpec]>,
}

impl PrefixWalk<'_> {
    /// Streams `initial_rows` through `ops` (ending in their `LIMIT`); with `page`, also where the
    /// page ended when it filled the `LIMIT`.
    fn run(
        &self,
        ops: &[PlanOp],
        initial_rows: Vec<PlanRow>,
        page: Option<PageScan>,
    ) -> Result<(super::LimitedStreamingPrefixResult, Option<ScanPosition>), PlanQueryError> {
        let Some((PlanOp::Limit { count, offset }, streaming_ops)) = ops.split_last() else {
            return Ok((
                super::LimitedStreamingPrefixResult {
                    rows: initial_rows,
                    clears_active_aggregate: false,
                },
                None,
            ));
        };
        let execution = self.execution;
        let evaluator = QueryExprEvaluator {
            store: self.store,
            parameters: self.parameters,
            aggregate_specs: self.aggregate_specs,
            caller: self.caller,
            resolved_labels: execution.resolved_labels.as_ref(),
            resolved_properties: execution.resolved_properties.as_ref(),
            element_id_key: crate::element_id_encoding::resolve_or_host_fixture(
                execution.element_id_encoding_key(),
            ),
        };
        let offset = match offset {
            Some(expr) => limit_value(&evaluator.eval_expr(&PlanRow::new(), expr)?)?,
            None => 0,
        };
        let count = match count {
            Some(expr) => limit_value(&evaluator.eval_expr(&PlanRow::new(), expr)?)?,
            None => {
                return Ok((
                    super::LimitedStreamingPrefixResult {
                        rows: initial_rows,
                        clears_active_aggregate: false,
                    },
                    None,
                ));
            }
        };
        let mut sink = LimitedRows::new(offset, count);
        sink.page = page;
        let mut clears_active_aggregate = false;
        if !sink.is_done() {
            let at = OpAt {
                ops: streaming_ops,
                op_idx: 0,
            };
            let mut out = StreamOut {
                sink: &mut sink,
                clears_active_aggregate: &mut clears_active_aggregate,
            };
            for row in initial_rows {
                // A seeded page anchors on each seed row's vertex, as a scanned one does on each
                // scanned vertex.
                if let Some(page) = &mut out.sink.page
                    && let Some(variable) = page.seeds.as_deref()
                    && let Some(PlanBinding::Vertex(vertex)) = row.get(variable)
                {
                    let Some(skip) = page.enter(*vertex) else {
                        break;
                    };
                    out.sink.offset_remaining = skip.try_into().unwrap_or(usize::MAX);
                }
                if stream_row_through_ops(at, &mut out, row, execution, &evaluator)? {
                    break;
                }
            }
        }
        // A page that filled its `LIMIT` or spent its vertex budget may have more rows after it.
        let next = sink
            .page
            .as_ref()
            .filter(|page| sink.is_done() || page.is_spent())
            .and_then(PageScan::position);
        Ok((
            super::LimitedStreamingPrefixResult {
                rows: sink.rows,
                clears_active_aggregate,
            },
            next,
        ))
    }
}

/// The op list plus the position the walk is at, passed **by value** so advancing cannot leak between calls.
///
/// A previous attempt bundled the position into a shared `&mut` cursor and advanced it in place; the walk then reused a position
/// another call had moved, and three LIMIT/OFFSET tests caught it. A copy with an explicit `next` makes that impossible: every call
/// sees the position it was given.
#[derive(Clone, Copy)]
struct OpAt<'a> {
    ops: &'a [PlanOp],
    op_idx: usize,
}

impl<'a> OpAt<'a> {
    fn next(self) -> Self {
        Self {
            ops: self.ops,
            op_idx: self.op_idx + 1,
        }
    }

    fn current(self) -> Option<&'a PlanOp> {
        self.ops.get(self.op_idx)
    }
}

/// Where a streaming walk's rows go, and whether the active aggregate was cleared.
///
/// These two travel together through every level of the walk and are the only `&mut` state it carries, so they are one value.
struct StreamOut<'a> {
    sink: &'a mut LimitedRows,
    clears_active_aggregate: &'a mut bool,
}

fn stream_row_through_ops(
    at: OpAt<'_>,
    out: &mut StreamOut<'_>,
    row: PlanRow,
    execution: &GqlExecutionContext,
    evaluator: &QueryExprEvaluator<'_>,
) -> Result<bool, PlanQueryError> {
    // The op now comes from the position value, and the store/parameters/caller from the evaluator - the dispatcher used to take
    // all of them a second time.
    let Some(op) = at.current() else {
        return Ok(out.sink.push(row));
    };
    match op {
        PlanOp::NodeScan { .. } => stream_node_scan(at, out, row, execution, evaluator),
        PlanOp::PropertyFilter { predicates, .. } => {
            if row_matches_all(evaluator, &row, predicates)? {
                stream_row_through_ops(at.next(), out, row, execution, evaluator)
            } else {
                Ok(false)
            }
        }
        PlanOp::Let { bindings } => {
            let mut row = row;
            for binding in bindings {
                let value = evaluator.eval_expr(&row, &binding.value)?;
                row.introduce(binding.variable.clone(), PlanBinding::Value(value))?;
            }
            stream_row_through_ops(at.next(), out, row, execution, evaluator)
        }
        PlanOp::Filter { condition } => {
            if row_matches_all(evaluator, &row, std::slice::from_ref(condition))? {
                stream_row_through_ops(at.next(), out, row, execution, evaluator)
            } else {
                Ok(false)
            }
        }
        PlanOp::DistinctEdges { edges } => {
            if binds_distinct_edges(evaluator.store, &row, edges)? {
                stream_row_through_ops(at.next(), out, row, execution, evaluator)
            } else {
                Ok(false)
            }
        }
        PlanOp::Project { columns, distinct } => {
            debug_assert!(!distinct);
            let projected = project_row(evaluator, &row, columns)?;
            *out.clears_active_aggregate = true;
            stream_row_through_ops(at.next(), out, projected, execution, evaluator)
        }
        PlanOp::Expand { var_len, .. } => {
            if var_len.is_some() {
                ensure_var_len_expand()?;
                stream_var_len_expand(op, at, out, row, &[], execution, evaluator)
            } else {
                ensure_simple_expand(var_len)?;
                stream_expand(op, at, out, row, &[], execution, evaluator)
            }
        }
        PlanOp::ExpandFilter {
            var_len,
            dst_filter,
            ..
        } => {
            // The fused variant differs from `Expand` in exactly one dimension: its destination predicate.
            if var_len.is_some() {
                ensure_var_len_expand()?;
                stream_var_len_expand(op, at, out, row, dst_filter, execution, evaluator)
            } else {
                ensure_simple_expand(var_len)?;
                stream_expand(op, at, out, row, dst_filter, execution, evaluator)
            }
        }
        _ => unreachable!("limited streaming prefix only contains supported operators"),
    }
}

fn stream_node_scan(
    at: OpAt<'_>,
    out: &mut StreamOut<'_>,
    row: PlanRow,
    execution: &GqlExecutionContext,
    evaluator: &QueryExprEvaluator<'_>,
) -> Result<bool, PlanQueryError> {
    let op = at
        .current()
        .expect("stream_node_scan is called for an op in the list");
    let PlanOp::NodeScan {
        variable, label, ..
    } = op
    else {
        unreachable!("stream_node_scan is called for PlanOp::NodeScan")
    };

    // The evaluator owns the store; taking it again let a caller disagree with its own evaluator.
    let store = evaluator.store;
    let label = label.as_deref();
    let label_id = match label {
        Some(label) => execution
            .resolved_vertex_label_id(label)
            .map(Some)
            .ok_or_else(|| PlanQueryError::MissingResolvedLabel {
                namespace: "node",
                name: label.to_owned(),
            })?,
        None => None,
    };

    // A paged read's leading scan starts where the previous page ended and skips, of that vertex,
    // the rows that page returned; the sink's OFFSET does the skipping, as it does for `OFFSET`.
    let paged = at.op_idx == 0
        && out
            .sink
            .page
            .as_ref()
            .is_some_and(|page| page.seeds.is_none());
    let from = out
        .sink
        .page
        .as_ref()
        .filter(|_| paged)
        .and_then(|page| page.resume)
        .map_or_else(VertexId::default, |resume| resume.anchor);
    for vertex_id in super::node_scan_vertices(store, &row, variable, label_id, None, from) {
        let Some(scanned) = row.bind([(variable.as_ref(), PlanBinding::Vertex(vertex_id).into())])
        else {
            continue;
        };
        if paged && let Some(page) = &mut out.sink.page {
            let Some(skip) = page.enter(vertex_id) else {
                return Ok(true);
            };
            out.sink.offset_remaining = skip.try_into().unwrap_or(usize::MAX);
        }
        if stream_row_through_ops(at.next(), out, scanned, execution, evaluator)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn local_vertex_binding_for_limited_streaming_expand(
    row: &PlanRow,
    variable: &str,
) -> Result<Option<VertexId>, PlanQueryError> {
    match row.get(variable) {
        Some(PlanBinding::Value(Value::Null)) => Ok(None),
        Some(PlanBinding::Vertex(vertex_id)) => Ok(Some(*vertex_id)),
        Some(PlanBinding::RemoteVertex(_)) => Err(PlanQueryError::UnsupportedOp(
            super::LIMITED_STREAMING_REMOTE_EXPAND_SOURCE,
        )),
        Some(_) | None => Err(PlanQueryError::MissingBinding {
            variable: variable.to_owned(),
        }),
    }
}

fn stream_var_len_expand(
    op: &PlanOp,
    at: OpAt<'_>,
    out: &mut StreamOut<'_>,
    row: PlanRow,
    dst_filter: &[Expr],
    execution: &GqlExecutionContext,
    evaluator: &QueryExprEvaluator<'_>,
) -> Result<bool, PlanQueryError> {
    // The collector reads the op itself; this entry only needs what it passes to it.
    let ExpandCommon { src, label, .. } = expand_common(op);
    let store = evaluator.store;
    let parameters = evaluator.parameters;

    // `caller` reached this function only to be handed to `stream_row_through_ops`, which now reads it from the evaluator.
    if row
        .get(src.as_ref())
        .is_some_and(|binding| matches!(binding, PlanBinding::RemoteVertex(_)))
    {
        return Err(PlanQueryError::UnsupportedOp("Expand.var_len.remote"));
    }
    let label_id = match label {
        Some(label) => execution
            .resolved_edge_label_id(label)
            .map(Some)
            .ok_or_else(|| PlanQueryError::MissingResolvedLabel {
                namespace: "edge",
                name: label.to_owned(),
            })?,
        None => None,
    };
    let Some(src_id) = local_vertex_binding_for_limited_streaming_expand(&row, src.as_ref())?
    else {
        return Ok(false);
    };
    let mut expanded_rows = Vec::new();
    collect_var_len_expand_rows(
        op,
        &crate::plan::query::executor::expand::VarLenEnv {
            store,
            execution,
            parameters,
            caller: execution.caller,
        },
        &row,
        src_id,
        label_id,
        dst_filter,
        &mut expanded_rows,
    )?;
    let mut any = false;
    for expanded in expanded_rows {
        if stream_row_through_ops(at.next(), out, expanded, execution, evaluator)? {
            any = true;
        }
    }
    Ok(any)
}

fn stream_expand(
    op: &PlanOp,
    at: OpAt<'_>,
    out: &mut StreamOut<'_>,
    row: PlanRow,
    dst_filter: &[Expr],
    execution: &GqlExecutionContext,
    evaluator: &QueryExprEvaluator<'_>,
) -> Result<bool, PlanQueryError> {
    let ExpandCommon {
        src,
        edge,
        dst,
        direction,
        label,
        label_expr,
        indexed_edge_equality,
        edge_inline_property_predicate,
        edge_inline_vector_predicate,
        edge_property_projection,
        dst_property_projection,
        hop_aux_binding,
        emit_edge_binding,
        ..
    } = expand_common(op);
    let sequence_order = EdgeSequenceOrder::Ascending;
    let store = evaluator.store;
    let parameters = evaluator.parameters;
    let caller = evaluator.caller;

    let label_id = match label {
        Some(label) => execution
            .resolved_edge_label_id(label)
            .map(Some)
            .ok_or_else(|| PlanQueryError::MissingResolvedLabel {
                namespace: "edge",
                name: label.to_owned(),
            })?,
        None => None,
    };

    let Some(src_id) = local_vertex_binding_for_limited_streaming_expand(&row, src.as_ref())?
    else {
        return Ok(false);
    };
    let dst_only_prefilter = dst_filter_is_dst_vertex_only(dst_filter, dst.as_ref());
    let edge_key = emit_edge_binding.then(|| edge.to_string());
    let hop_aux_key = hop_aux_binding.map(AsRef::as_ref);
    let dst_key = dst.to_string();
    let csr_expand_fast_path = (edge_inline_property_predicate.is_none()
        && edge_inline_vector_predicate.is_none())
    .then(|| csr_offset_fast_path_for_expand(direction, label_id, sequence_order))
    .flatten();

    let csr_offset_fast_path = (indexed_edge_equality.is_none()
        && edge_inline_property_predicate.is_none()
        && edge_inline_vector_predicate.is_none()
        && dst_filter.is_empty()
        && !matches!(
            row.get(dst.as_ref()),
            Some(PlanBinding::Vertex(_) | PlanBinding::RemoteVertex(_))
        )
        && streaming_ops_preserve_row_cardinality_after(at.ops, at.op_idx + 1))
    .then_some(csr_expand_fast_path)
    .flatten();

    if let Some(fast_path) = csr_offset_fast_path {
        let mut offset_slot = out.sink.offset_remaining;
        let mut visit = |edge: Edge| {
            #[cfg(test)]
            super::EDGE_STREAM_VISITS.with(|visits| visits.set(visits.get() + 1));
            // `skip_then_visit_each_*` applies the global OFFSET inside the CSR iterator; clear
            // the sink-side skip before downstream `LimitedRows::push`.
            out.sink.offset_remaining = 0;
            if let Some(expr) = label_expr
                && !edge_matches_label_expr(execution, expr, &edge)
            {
                return Ok(false);
            }
            let Some(edge_dst) = ExpandDst::from_edge(&edge)? else {
                return Ok(false);
            };
            if !expand_accepts_remote_dst(dst_only_prefilter, dst_property_projection)
                && !edge_dst.requires_local_vertex_data()
            {
                return Ok(false);
            }
            let edge_binding = edge_binding_for_scanned_expand(store, src_id, direction, edge)?;
            let expanded = build_expanded_row(
                None,
                crate::plan::query::executor::expand::RowBuildContext {
                    store,
                    execution,
                    row: &row,
                    edge_key: edge_key.as_deref(),
                    hop_aux_key,
                    dst_key: dst_key.as_str(),
                    edge_property_projection,
                    dst_property_projection,
                },
                edge_dst,
                edge_binding,
            )?;
            let Some(expanded) = expanded else {
                return Ok(false);
            };
            stream_row_through_ops(at.next(), out, expanded, execution, evaluator)
        };
        let res =
            visit_csr_expand_fast_path(store, src_id, fast_path, &mut offset_slot, &mut visit);
        out.sink.offset_remaining = offset_slot;
        return match res {
            Ok(Ok(done)) => Ok(done),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(e.into()),
        };
    }

    if let Some(fast_path) = csr_expand_fast_path {
        let edge_equality_filter = edge_equality_stream_filter(
            None,
            execution,
            indexed_edge_equality,
            parameters,
            label_id.map(gleaph_graph_kernel::entry::EdgeLabelId::raw),
        )?;
        if matches!(edge_equality_filter, EdgeEqualityStreamFilter::NoMatches) {
            return Ok(false);
        }
        let mut offset_slot = 0;
        let mut visit = |edge: Edge| {
            #[cfg(test)]
            super::EDGE_STREAM_VISITS.with(|visits| visits.set(visits.get() + 1));
            if let Some(expr) = label_expr
                && !edge_matches_label_expr(execution, expr, &edge)
            {
                return Ok(false);
            }
            let Some(edge_dst) = ExpandDst::from_edge(&edge)? else {
                return Ok(false);
            };
            let label_id = edge.label_id;
            let slot_index = edge.edge_slot_index;
            let edge_binding = edge_binding_for_scanned_expand(store, src_id, direction, edge)?;
            if !edge_matches_stream_filter(
                store,
                &edge_equality_filter,
                direction,
                src_id,
                edge_binding.handle.owner_vertex_id,
                TaggedEdgeLabelId::from_raw(label_id),
                slot_index,
            )? {
                return Ok(false);
            }
            if !row.admits_vertex(dst.as_ref(), edge_dst) {
                return Ok(false);
            }
            if let ExpandDst::Local(dst_id) = edge_dst {
                if dst_only_prefilter
                    && !vertex_row_matches_dst_filters(
                        store, parameters, dst, dst_id, dst_filter, caller, execution,
                    )?
                {
                    return Ok(false);
                }
            } else if !expand_accepts_remote_dst(dst_only_prefilter, dst_property_projection) {
                return Ok(false);
            }
            let expanded = build_expanded_row(
                None,
                crate::plan::query::executor::expand::RowBuildContext {
                    store,
                    execution,
                    row: &row,
                    edge_key: edge_key.as_deref(),
                    hop_aux_key,
                    dst_key: dst_key.as_str(),
                    edge_property_projection,
                    dst_property_projection,
                },
                edge_dst,
                edge_binding,
            )?;
            let Some(expanded) = expanded else {
                return Ok(false);
            };
            if !dst_only_prefilter && !row_matches_all(evaluator, &expanded, dst_filter)? {
                return Ok(false);
            }
            stream_row_through_ops(at.next(), out, expanded, execution, evaluator)
        };
        let res =
            visit_csr_expand_fast_path(store, src_id, fast_path, &mut offset_slot, &mut visit);
        return match res {
            Ok(Ok(done)) => Ok(done),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(e.into()),
        };
    }

    let mut candidates = Vec::new();
    expand_candidates_for_expand_op_into(
        crate::plan::query::executor::expand::CandidateScan {
            store,
            execution,
            src_id,
            direction,
            sequence_order: EdgeSequenceOrder::Ascending,
        },
        crate::plan::query::executor::expand::CandidateFilters {
            indexed_edge_equality,
            edge_inline_property_predicate,
            edge_inline_vector_predicate,
            parameters,
        },
        label_id,
        label_expr,
        &mut candidates,
    )?;
    for (edge_dst, edge_binding) in candidates.iter().cloned() {
        if let Some(expr) = label_expr
            && !edge_binding_matches_label_expr(execution, expr, &edge_binding)
        {
            continue;
        }
        if !row.admits_vertex(dst.as_ref(), edge_dst) {
            continue;
        }
        if let ExpandDst::Local(dst_id) = edge_dst {
            if dst_only_prefilter
                && !vertex_row_matches_dst_filters(
                    store, parameters, dst, dst_id, dst_filter, caller, execution,
                )?
            {
                continue;
            }
        } else if !expand_accepts_remote_dst(dst_only_prefilter, dst_property_projection) {
            continue;
        }
        let expanded = build_expanded_row(
            None,
            crate::plan::query::executor::expand::RowBuildContext {
                store,
                execution,
                row: &row,
                edge_key: edge_key.as_deref(),
                hop_aux_key,
                dst_key: dst_key.as_str(),
                edge_property_projection,
                dst_property_projection,
            },
            edge_dst,
            edge_binding,
        )?;
        let Some(expanded) = expanded else {
            continue;
        };
        if !dst_only_prefilter && !row_matches_all(evaluator, &expanded, dst_filter)? {
            continue;
        }
        if stream_row_through_ops(at.next(), out, expanded, execution, evaluator)? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_preserving_operators_share_one_predicate() {
        let keep = PlanOp::KeepBindings {
            bindings: Vec::new(),
        };
        assert!(streaming_op_preserves_row_cardinality(&keep));
        assert!(streaming_prefix_op_supported(&keep));
        assert!(streaming_ops_preserve_row_cardinality_after(
            std::slice::from_ref(&keep),
            0
        ));

        let distinct = PlanOp::Project {
            columns: Vec::new(),
            distinct: true,
        };
        assert!(!streaming_op_preserves_row_cardinality(&distinct));
        assert!(!streaming_prefix_op_supported(&distinct));
    }
}
