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
    let execution = &ctx.execution;
    let store = ctx.store;
    let parameters = ctx.parameters;
    let caller = ctx.caller();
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

    let evaluator = ctx.expr_evaluator(None);
    let dst_only_prefilter = dst_filter_is_dst_vertex_only(dst_filter, dst.as_ref());
    let edge_key = emit_edge_binding.then(|| edge.to_string());
    let hop_aux_key = hop_aux_binding.map(AsRef::as_ref);
    let dst_key = dst.to_string();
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
                            evaluator: &evaluator,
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
                                store,
                                parameters,
                                dst,
                                dst_id,
                                dst_filter,
                                caller,
                                &ctx.execution,
                            )?
                        {
                            continue;
                        }
                    } else if let ForeignDsts::HandOff(arrived) = &mut foreign {
                        // The destination's filter and projection run where it lives.
                        let expanded = build_expanded_row(
                            None,
                            super::RowBuildContext {
                                store,
                                execution,
                                row: &row,
                                edge_key: edge_key.as_deref(),
                                hop_aux_key,
                                dst_key: dst_key.as_str(),
                                edge_property_projection,
                                dst_property_projection: None,
                            },
                            edge_dst,
                            edge_binding,
                        )?;
                        arrived.extend(expanded);
                        continue;
                    } else if !expand_accepts_remote_dst(
                        dst_only_prefilter,
                        dst_property_projection,
                    ) {
                        continue;
                    }
                    let expanded = build_expanded_row(
                        None,
                        super::RowBuildContext {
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
                    if !dst_only_prefilter && !row_matches_all(&evaluator, &expanded, dst_filter)? {
                        continue;
                    }
                    out.push(expanded);
                }
            }
        }
    }
    Ok(out)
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
