use gleaph_graph_kernel::name_index::LabelIndex;
use std::collections::BTreeMap;

use crate::facade::topology::EdgeInlinePropertyBatchScratch;
use gleaph_graph_kernel::entry::EdgeLabelId;
use leaph_gql::Value;
use leaph_gql::ast::Expr;
use leaph_gql::types::EdgeDirection;

use super::candidates::{expand_candidates_for_expand_op_into, expand_vector_dst_only_rows_into};
use super::label_expr::edge_binding_matches_label_expr;
use super::predicates::PreparedEdgeInlineVectorThreshold;
use super::{ExpandDst, ForeignDsts, build_expanded_row, expand_accepts_remote_dst};
use crate::federation::{TraversalExpandSource, resolve_traversal_expand_source};
use crate::plan::query::error::PlanQueryError;
use crate::plan::query::executor::context::ExecuteCtx;
use leaph_gql_planner::plan::PlanOp;

use crate::plan::query::executor::expand::{ExpandCommon, expand_common};
use crate::plan::query::executor::{
    dst_filter_is_dst_vertex_only, row_matches_all, vertex_row_matches_dst_filters,
};
use crate::plan::query::row::PlanRow;

pub(crate) async fn execute_expand(
    op: &PlanOp,
    ctx: &ExecuteCtx<'_>,
    rows: Vec<PlanRow>,
    dst_filter: &[Expr],
    mut foreign: ForeignDsts<'_>,
) -> Result<Vec<PlanRow>, PlanQueryError> {
    let ExpandCommon {
        src,
        dst,
        direction,
        label,
        label_expr,
        indexed_edge_equality,
        edge_inline_property_predicate,
        edge_inline_vector_predicate,
        dst_property_projection,
        ..
    } = expand_common(op);
    let execution = &ctx.execution;
    let store = ctx.store;
    let parameters = ctx.parameters;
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

    let emitter = ExpandEmitter::new(op, ctx, dst_filter);
    let ExpandEmitter {
        ref evaluator,
        dst_only_prefilter,
        ref dst_key,
        ..
    } = emitter;
    let prepared_vector_dst_only_predicate = prepare_vector_dst_only_expand_predicate(
        op,
        label_id,
        execution.resolved_labels.as_ref(),
        parameters,
    )?;
    let mut out = Vec::with_capacity(rows.len());
    let mut candidates = Vec::new();
    let mut vector_batch_scratch = EdgeInlinePropertyBatchScratch::default();
    let mut vector_matches = Vec::new();
    for row in rows {
        match resolve_traversal_expand_source(store, row.get(src.as_ref()), direction).await? {
            None => continue,
            Some(TraversalExpandSource::LocalCsr(src_id)) => {
                if let Some((edge_label_id, predicate)) =
                    prepared_vector_dst_only_predicate.as_ref()
                {
                    expand_vector_dst_only_rows_into(
                        &crate::plan::query::executor::expand::candidates::DstOnlyCtx {
                            execution,
                            row: &row,
                            dst,
                            dst_key: dst_key.as_str(),
                            dst_filter,
                            dst_only_prefilter,
                            dst_property_projection,
                            evaluator,
                        },
                        src_id,
                        direction,
                        *edge_label_id,
                        predicate,
                        &mut crate::plan::query::executor::expand::candidates::DstOnlySink {
                            out: &mut out,
                            scratch: &mut vector_batch_scratch,
                            matches: &mut vector_matches,
                        },
                    )?;
                    continue;
                }
                candidates.clear();
                expand_candidates_for_expand_op_into(
                    super::candidates::CandidateScan {
                        store,
                        execution,
                        src_id,
                        direction,
                        far_ends: row.far_ends(dst.as_ref()),
                    },
                    super::candidates::CandidateFilters {
                        indexed_edge_equality,
                        edge_inline_property_predicate,
                        edge_inline_vector_predicate,
                        parameters,
                    },
                    label_id,
                    label_expr,
                    &mut candidates,
                )?;
                emitter.emit(&row, candidates.iter().cloned(), &mut foreign, &mut out)?;
            }
        }
    }
    Ok(out)
}

/// Turns one source row's expansion candidates into rows: the label, destination and filter
/// checks and the row build that every simple expansion shares, however it found the edges.
pub(crate) struct ExpandEmitter<'a> {
    ctx: &'a ExecuteCtx<'a>,
    dst: &'a leaph_gql_planner::plan::Str,
    label_expr: Option<&'a leaph_gql::types::LabelExpr>,
    dst_filter: &'a [Expr],
    dst_only_prefilter: bool,
    evaluator: crate::plan::query::executor::context::QueryExprEvaluator<'a>,
    edge_key: Option<String>,
    hop_aux_key: Option<&'a str>,
    dst_key: String,
    edge_property_projection: Option<&'a [leaph_gql_planner::plan::Str]>,
    dst_property_projection: Option<&'a [leaph_gql_planner::plan::Str]>,
}

impl<'a> ExpandEmitter<'a> {
    pub(crate) fn new(op: &'a PlanOp, ctx: &'a ExecuteCtx<'a>, dst_filter: &'a [Expr]) -> Self {
        let ExpandCommon {
            edge,
            dst,
            label_expr,
            edge_property_projection,
            dst_property_projection,
            hop_aux_binding,
            emit_edge_binding,
            ..
        } = expand_common(op);
        Self {
            ctx,
            dst,
            label_expr,
            dst_filter,
            dst_only_prefilter: dst_filter_is_dst_vertex_only(dst_filter, dst.as_ref()),
            evaluator: ctx.expr_evaluator(None),
            edge_key: emit_edge_binding.then(|| edge.to_string()),
            hop_aux_key: hop_aux_binding.map(AsRef::as_ref),
            dst_key: dst.to_string(),
            edge_property_projection,
            dst_property_projection,
        }
    }

    /// Appends to `out` the rows `row` extends to through `candidates`, handing a row whose
    /// destination lives on another shard to `foreign`.
    pub(crate) fn emit(
        &self,
        row: &PlanRow,
        candidates: impl IntoIterator<
            Item = (
                ExpandDst,
                crate::plan::query::executor::bindings::EdgeBinding,
            ),
        >,
        foreign: &mut ForeignDsts<'_>,
        out: &mut Vec<PlanRow>,
    ) -> Result<(), PlanQueryError> {
        let store = self.ctx.store;
        let execution = &self.ctx.execution;
        let context = |dst_property_projection| super::RowBuildContext {
            store,
            execution,
            row,
            edge_key: self.edge_key.as_deref(),
            hop_aux_key: self.hop_aux_key,
            dst_key: self.dst_key.as_str(),
            edge_property_projection: self.edge_property_projection,
            dst_property_projection,
        };
        for (edge_dst, edge_binding) in candidates {
            if let Some(expr) = self.label_expr
                && !edge_binding_matches_label_expr(execution, expr, &edge_binding)
            {
                continue;
            }
            if !row.admits_vertex(self.dst.as_ref(), edge_dst) {
                continue;
            }
            if let ExpandDst::Local(dst_id) = edge_dst {
                if self.dst_only_prefilter
                    && !vertex_row_matches_dst_filters(
                        store,
                        self.ctx.parameters,
                        self.dst,
                        dst_id,
                        self.dst_filter,
                        self.ctx.caller(),
                        execution,
                    )?
                {
                    continue;
                }
            } else if let ForeignDsts::HandOff(arrived) = foreign {
                // The destination's filter and projection run where it lives.
                arrived.extend(build_expanded_row(
                    None,
                    context(None),
                    edge_dst,
                    edge_binding,
                )?);
                continue;
            } else if !expand_accepts_remote_dst(
                self.dst_only_prefilter,
                self.dst_property_projection,
            ) {
                continue;
            }
            let Some(expanded) = build_expanded_row(
                None,
                context(self.dst_property_projection),
                edge_dst,
                edge_binding,
            )?
            else {
                continue;
            };
            if !self.dst_only_prefilter
                && !row_matches_all(&self.evaluator, &expanded, self.dst_filter)?
            {
                continue;
            }
            out.push(expanded);
        }
        Ok(())
    }
}

/// The one plan-op shape that admits a fused destination-only vector predicate, prepared for this execution.
///
/// It reads the op for the reasons it declines: a binding, a projection or a predicate of a different kind each disqualify the
/// fused path, and those are op fields. That is the same projection the caller used, so a field added to `PlanOp::Expand` cannot be
/// ignored here.
fn prepare_vector_dst_only_expand_predicate(
    op: &PlanOp,
    label_id: Option<EdgeLabelId>,
    resolved_labels: Option<&LabelIndex>,
    parameters: &BTreeMap<String, Value>,
) -> Result<Option<(EdgeLabelId, PreparedEdgeInlineVectorThreshold)>, PlanQueryError> {
    let common = expand_common(op);
    if common.emit_edge_binding
        || common.hop_aux_binding.is_some()
        || common.indexed_edge_equality.is_some()
        || common.edge_inline_property_predicate.is_some()
        || common.edge_inline_vector_predicate.is_none()
        || common
            .edge_property_projection
            .is_some_and(|props| !props.is_empty())
        || !matches!(
            common.direction,
            EdgeDirection::PointingRight | EdgeDirection::PointingLeft
        )
    {
        return Ok(None);
    }
    let Some(edge_label_id) = label_id else {
        return Ok(None);
    };
    let Some(predicate) = PreparedEdgeInlineVectorThreshold::prepare(
        resolved_labels,
        edge_label_id,
        common.edge_inline_vector_predicate.expect("checked above"),
        parameters,
    )?
    else {
        return Ok(None);
    };
    Ok(Some((edge_label_id, predicate)))
}
