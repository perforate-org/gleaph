//! Shortest-path search (`ShortestPath` plan operator).

use super::path::search::PathQuery;
use gleaph_graph_kernel::entry::TaggedEdgeLabelId;
use std::rc::Rc;
use std::sync::Arc;

use gleaph_gql::Value;

use crate::facade::topology::EdgeInlinePropertyBatch;
use crate::facade::topology::EdgeInlinePropertyBatchScratch;
use gleaph_gql::types::EdgeDirection;
use gleaph_gql_planner::BindingLayout;
use gleaph_gql_planner::plan::{PlanOp, ShortestMode, ShortestPathCost, Str};
use gleaph_graph_kernel::entry::EdgeOrder;
use gleaph_graph_kernel::entry::VertexId;
use gleaph_graph_kernel::entry::{Edge, EdgeDirectedness, EdgeLabelId};

#[cfg(all(feature = "canbench", target_family = "wasm"))]
use canbench_rs::bench_scope;

use super::super::error::PlanQueryError;
use super::super::row::{Bound, PlanRow};
use super::bindings::EdgeBinding;
use super::context::ExecuteCtx;
use super::expand::{ExpandCandidate, ExpandDst, edge_binding_for_scanned_expand};
use crate::federation::resolve_traversal_expand_local_csr;

use super::PlanBinding;
use crate::facade::{GraphStore, GraphStoreError};

mod materialize;
mod search;
pub mod weighted;

pub(crate) use materialize::{
    catalog_label_from_lara, edge_element_id_bytes, local_shard_id, path_binding_to_value,
    vertex_element_id_bytes,
};
pub(crate) use search::shortest_paths_between;
pub(crate) use weighted::{weighted_shortest_can_use_hop_count, weighted_shortest_paths_between};

#[cfg(test)]
mod element_id_per_label;
#[cfg(test)]
mod tests;

#[derive(Clone, Debug)]
pub(crate) struct PathSearchNode {
    pub(crate) current: VertexId,
    pub(crate) previous: Option<usize>,
    pub(crate) edge: Option<EdgeBinding>,
    pub(crate) depth: u64,
}

/// Lazy path result from [`execute_shortest_path`]: shares [`Arc`] search state across many rows.
#[derive(Clone, Debug)]
pub struct PathBinding {
    pub(crate) shard_id: gleaph_graph_kernel::federation::ShardId,
    pub(crate) states: Arc<Vec<PathSearchNode>>,
    pub(crate) leaf_state_idx: usize,
}

impl PartialEq for PathBinding {
    fn eq(&self, other: &Self) -> bool {
        self.shard_id == other.shard_id
            && self.leaf_state_idx == other.leaf_state_idx
            && Arc::ptr_eq(&self.states, &other.states)
    }
}

impl Eq for PathBinding {}

impl PathBinding {
    pub(crate) fn materialize_cache_key(&self) -> (usize, usize) {
        (Arc::as_ptr(&self.states) as usize, self.leaf_state_idx)
    }
}

pub(crate) struct ShortestPathSearchResult {
    pub(crate) states: Vec<PathSearchNode>,
    pub(crate) found: Vec<usize>,
}

pub(crate) async fn execute_shortest_path(
    op: &PlanOp,
    ctx: &ExecuteCtx<'_>,
    rows: Vec<PlanRow>,
    remaining_ops: &[PlanOp],
) -> Result<Vec<PlanRow>, PlanQueryError> {
    // The op is the request: its ten fields used to be re-spelled as arguments by the dispatcher, so a new `ShortestPath` field
    // needed edits in two places. `remaining_ops` stays separate because it is the walk that follows this hop, not part of the op.
    let PlanOp::ShortestPath {
        src,
        dst,
        edge,
        path_var,
        emit_edge_binding,
        emit_path_binding,
        mode,
        direction,
        label,
        label_expr,
        var_len,
        cost,
    } = op
    else {
        unreachable!("execute_shortest_path is called for PlanOp::ShortestPath")
    };
    let execution = &ctx.execution;
    let parameters = ctx.parameters;
    let store = ctx.store;

    let label = label.as_deref();
    let label_expr = label_expr.as_ref();
    let direction = *direction;
    let mode = *mode;
    let emit_edge_binding = *emit_edge_binding;
    let emit_path_binding = *emit_path_binding;
    let var_len_ref = var_len;
    let label_id = if label_expr.is_some() {
        None
    } else {
        match label {
            Some(label) => execution
                .resolved_edge_label_id(label)
                .map(Some)
                .ok_or_else(|| PlanQueryError::MissingResolvedLabel {
                    namespace: "edge",
                    name: label.to_owned(),
                })?,
            None => None,
        }
    };

    let shard_id = local_shard_id(store);
    let store_hop_edges = emit_edge_binding || emit_path_binding;
    let mut out = Vec::new();
    for row in rows {
        let Some(src_id) =
            resolve_traversal_expand_local_csr(store, row.get(src.as_ref()), direction).await?
        else {
            continue;
        };
        let Some(dst_id) =
            resolve_traversal_expand_local_csr(store, row.get(dst.as_ref()), direction).await?
        else {
            continue;
        };
        let paths = match cost {
            ShortestPathCost::HopCount => shortest_paths_between(
                PathQuery {
                    store,
                    src: src_id,
                    dst: dst_id,
                    direction,
                    label_id,
                    label_expr,
                    execution,
                    var_len: var_len_ref,
                },
                mode,
                store_hop_edges,
                emit_edge_binding,
            )?,
            ShortestPathCost::EdgeCostExpr { edge_var, expr }
                if weighted_shortest_can_use_hop_count(mode, expr) =>
            {
                shortest_paths_between(
                    PathQuery {
                        store,
                        src: src_id,
                        dst: dst_id,
                        direction,
                        label_id,
                        label_expr,
                        execution,
                        var_len: var_len_ref,
                    },
                    mode,
                    store_hop_edges,
                    emit_edge_binding,
                )?
            }
            ShortestPathCost::EdgeCostExpr { edge_var, expr } => weighted_shortest_paths_between(
                crate::plan::query::executor::path::search::PathQuery {
                    store,
                    src: src_id,
                    dst: dst_id,
                    direction,
                    label_id,
                    label_expr,
                    execution,
                    var_len: var_len_ref,
                },
                crate::plan::query::executor::path::weighted::WeightedCostQuery {
                    edge_var: edge_var.as_ref(),
                    cost_expr: expr,
                    parameters,
                },
                mode,
                store_hop_edges,
                emit_edge_binding,
            )?,
        };
        let ShortestPathSearchResult { states, found } = paths;
        let edge_key = emit_edge_binding.then(|| edge.to_string());
        let path_key = emit_path_binding
            .then(|| path_var.as_ref().map(std::string::ToString::to_string))
            .flatten();
        let path_states = Arc::new(states);
        let path_only_rows = path_key.as_ref().is_some_and(|path_key| {
            super::super::live_vars::shortest_path_may_emit_path_only_rows(
                remaining_ops,
                path_key,
                src.as_ref(),
                dst.as_ref(),
                edge.as_ref(),
                emit_edge_binding,
            )
        });
        let path_only_layout = path_only_rows.then(|| {
            let path_key = path_key.as_ref().expect("path_only_rows implies path_key");
            Rc::new(BindingLayout::single(Str::from(path_key.as_str())))
        });
        if mode.emits_path_group() {
            if found.is_empty() {
                continue;
            }
            let path_group: Arc<[PathBinding]> = found
                .iter()
                .map(|&state_idx| PathBinding {
                    shard_id,
                    states: Arc::clone(&path_states),
                    leaf_state_idx: state_idx,
                })
                .collect();
            let edge_group: Arc<[EdgeBinding]> = found
                .iter()
                .filter_map(|&state_idx| path_states[state_idx].edge.clone())
                .collect();
            let path_group_binding = PlanBinding::PathGroup(path_group);
            let row = if path_only_rows {
                let path_key = path_key.as_ref().expect("path_only_rows implies path_key");
                PlanRow::with_layout_and_binding(
                    Rc::clone(path_only_layout.as_ref().expect("path_only_layout")),
                    path_key,
                    path_group_binding,
                )
            } else {
                let mut updates = Vec::with_capacity(2);
                if let Some(edge_key) = edge_key.as_deref() {
                    let edge_binding = if edge_group.is_empty() {
                        PlanBinding::Value(Value::Null)
                    } else {
                        PlanBinding::EdgeGroup(edge_group)
                    };
                    updates.push((edge_key, edge_binding.into()));
                }
                if let Some(path_key) = path_key.as_deref() {
                    updates.push((path_key, path_group_binding.into()));
                }
                let Some(row) = row.bind(updates) else {
                    continue;
                };
                row
            };
            out.push(row);
            continue;
        }
        out.reserve(found.len());
        for state_idx in found {
            let path_binding = PlanBinding::Path(PathBinding {
                shard_id,
                states: Arc::clone(&path_states),
                leaf_state_idx: state_idx,
            });
            let row = if path_only_rows {
                let path_key = path_key.as_ref().expect("path_only_rows implies path_key");
                PlanRow::with_layout_and_binding(
                    Rc::clone(path_only_layout.as_ref().expect("path_only_layout")),
                    path_key,
                    path_binding,
                )
            } else {
                let path_updates: Vec<(&str, Bound)> = {
                    let mut updates = Vec::with_capacity(2);
                    if let Some(edge_key) = edge_key.as_deref() {
                        let edge_binding = match &path_states[state_idx].edge {
                            Some(edge_binding) => PlanBinding::Edge(edge_binding.clone()),
                            None => PlanBinding::Value(Value::Null),
                        };
                        updates.push((edge_key, edge_binding.into()));
                    }
                    if let Some(path_key) = path_key.as_deref() {
                        updates.push((path_key, path_binding.into()));
                    }
                    updates
                };
                let Some(row) = row.bind(path_updates) else {
                    continue;
                };
                row
            };
            out.push(row);
            if matches!(mode, ShortestMode::AnyShortest) {
                break;
            }
        }
    }
    Ok(out)
}

/// Controls whether shortest-path expansion hydrates edge inline property bytes and reuses batch scratch.
pub(crate) struct ShortestExpandOptions<'a> {
    pub load_inline_property_bytes: bool,
    pub inline_property_scratch: Option<&'a mut EdgeInlinePropertyBatchScratch>,
}

/// Holds a catalog [`EdgeLabelId`] per shortest-path search; expansion uses directed/undirected
/// `GraphStore` APIs so wire MSB packing stays internal.
#[derive(Clone, Copy)]
pub(crate) enum ShortestFixedLabelExpand {
    Forward { label: EdgeLabelId },
    Reverse { label: EdgeLabelId },
    Undirected { label: EdgeLabelId },
}

impl ShortestFixedLabelExpand {
    pub(crate) fn new(
        direction: EdgeDirection,
        catalog: EdgeLabelId,
    ) -> Result<Self, PlanQueryError> {
        match direction {
            EdgeDirection::PointingRight => Ok(Self::Forward { label: catalog }),
            EdgeDirection::PointingLeft => Ok(Self::Reverse { label: catalog }),
            EdgeDirection::Undirected => Ok(Self::Undirected { label: catalog }),
            other => Err(PlanQueryError::UnsupportedDirection(other)),
        }
    }

    pub(crate) fn expand_into(
        self,
        store: &GraphStore,
        current: VertexId,
        out: &mut Vec<ExpandCandidate>,
        options: ShortestExpandOptions<'_>,
    ) -> Result<(), PlanQueryError> {
        match self {
            Self::Forward { label } => {
                #[cfg(all(feature = "canbench", target_family = "wasm"))]
                let _scope = bench_scope("shortest_fixed_expand_forward");
                let mut expand_err = None;
                let mut visit_edge = |edge: Edge| {
                    if expand_err.is_some() {
                        return;
                    }
                    if let Ok(Some(edge_dst @ ExpandDst::Local(_))) = ExpandDst::from_edge(&edge) {
                        match edge_binding_for_scanned_expand(
                            store,
                            current,
                            EdgeDirection::PointingRight,
                            edge,
                        ) {
                            Ok(binding) => out.push((edge_dst, binding)),
                            Err(err) => expand_err = Some(err),
                        }
                    }
                };
                if options.load_inline_property_bytes {
                    if let Some(scratch) = options.inline_property_scratch {
                        store.for_each_directed_out_edges_for_label_with_inline_property_bytes_reusing(
                            current,
                            label,
                            EdgeOrder::Ascending,
                            scratch,
                            &mut visit_edge,
                        )?;
                    } else {
                        store.for_each_directed_out_edges_for_label_with_inline_property_bytes(
                            current,
                            label,
                            EdgeOrder::Ascending,
                            &mut visit_edge,
                        )?;
                    }
                } else {
                    store.for_each_directed_out_edges_for_label_topology(
                        current,
                        label,
                        EdgeOrder::Ascending,
                        &mut visit_edge,
                    )?;
                }
                if let Some(err) = expand_err {
                    return Err(err);
                }
            }
            Self::Reverse { label } => {
                #[cfg(all(feature = "canbench", target_family = "wasm"))]
                let _scope = bench_scope("shortest_fixed_expand_reverse");
                let mut expand_err = None;
                let mut visit_edge = |edge: Edge| {
                    if expand_err.is_some() {
                        return;
                    }
                    if let Ok(Some(edge_dst @ ExpandDst::Local(_))) = ExpandDst::from_edge(&edge) {
                        match edge_binding_for_scanned_expand(
                            store,
                            current,
                            EdgeDirection::PointingLeft,
                            edge,
                        ) {
                            Ok(binding) => out.push((edge_dst, binding)),
                            Err(err) => expand_err = Some(err),
                        }
                    }
                };
                if options.load_inline_property_bytes {
                    if let Some(scratch) = options.inline_property_scratch {
                        store.for_each_directed_in_edges_for_label_with_inline_property_bytes_reusing(
                            current,
                            label,
                            EdgeOrder::Ascending,
                            scratch,
                            &mut visit_edge,
                        )?;
                    } else {
                        store.for_each_directed_in_edges_for_label_with_inline_property_bytes(
                            current,
                            label,
                            EdgeOrder::Ascending,
                            &mut visit_edge,
                        )?;
                    }
                } else {
                    store.for_each_directed_in_edges_for_label_topology(
                        current,
                        label,
                        EdgeOrder::Ascending,
                        &mut visit_edge,
                    )?;
                }
                if let Some(err) = expand_err {
                    return Err(err);
                }
            }
            Self::Undirected { label } => {
                #[cfg(all(feature = "canbench", target_family = "wasm"))]
                let _scope = bench_scope("shortest_fixed_expand_undirected");
                let mut expand_err = None;
                store.for_each_undirected_edges_for_label(
                    current,
                    label,
                    gleaph_graph_kernel::entry::EdgeOrder::Ascending,
                    |edge| {
                        if expand_err.is_some() {
                            return;
                        }
                        if let Ok(Some(edge_dst @ ExpandDst::Local(_))) =
                            ExpandDst::from_edge(&edge)
                        {
                            match edge_binding_for_scanned_expand(
                                store,
                                current,
                                EdgeDirection::Undirected,
                                edge,
                            ) {
                                Ok(binding) => out.push((edge_dst, binding)),
                                Err(err) => expand_err = Some(err),
                            }
                        }
                    },
                )?;
                if let Some(err) = expand_err {
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    /// Expands fixed-label edges while passing inline property bytes by reference (no `Edge` clone).
    pub(crate) fn expand_inline_property_byte_slices<Visit>(
        self,
        store: &GraphStore,
        current: VertexId,
        scratch: &mut EdgeInlinePropertyBatchScratch,
        mut visit: Visit,
    ) -> Result<(), PlanQueryError>
    where
        Visit: FnMut(&Edge, &[u8]) -> Result<(), PlanQueryError>,
    {
        match self {
            Self::Forward { label } => {
                #[cfg(all(feature = "canbench", target_family = "wasm"))]
                let _scope = bench_scope("shortest_fixed_expand_forward_slices");
                let mut expand_err = None;
                let mut visit_edge = |edge: &Edge, inline_property_bytes: &[u8]| {
                    if expand_err.is_some() {
                        return;
                    }
                    match visit(edge, inline_property_bytes) {
                        Ok(()) => {}
                        Err(err) => expand_err = Some(err),
                    }
                };
                store
                    .for_each_directed_out_edges_for_label_with_inline_property_byte_slices_reusing(
                        current,
                        label,
                        EdgeOrder::Ascending,
                        scratch,
                        &mut visit_edge,
                    )
                    .map_err(PlanQueryError::from)?;
                if let Some(err) = expand_err {
                    return Err(err);
                }
            }
            Self::Reverse { label } => {
                #[cfg(all(feature = "canbench", target_family = "wasm"))]
                let _scope = bench_scope("shortest_fixed_expand_reverse_slices");
                let mut expand_err = None;
                let mut visit_edge = |edge: &Edge, inline_property_bytes: &[u8]| {
                    if expand_err.is_some() {
                        return;
                    }
                    match visit(edge, inline_property_bytes) {
                        Ok(()) => {}
                        Err(err) => expand_err = Some(err),
                    }
                };
                store
                    .for_each_directed_in_edges_for_label_with_inline_property_byte_slices_reusing(
                        current,
                        label,
                        EdgeOrder::Ascending,
                        scratch,
                        &mut visit_edge,
                    )
                    .map_err(PlanQueryError::from)?;
                if let Some(err) = expand_err {
                    return Err(err);
                }
            }
            Self::Undirected { .. } => {
                return Err(PlanQueryError::UnsupportedOp(
                    "weighted shortest-path slice expand does not support undirected labels yet",
                ));
            }
        }
        Ok(())
    }

    /// Expands fixed-label edges in LARA inline property batches (dense slab bulk-read groups).
    pub(crate) fn expand_inline_property_batches<Visit>(
        self,
        store: &GraphStore,
        current: VertexId,
        scratch: &mut EdgeInlinePropertyBatchScratch,
        mut visit: Visit,
    ) -> Result<(), PlanQueryError>
    where
        Visit: for<'b> FnMut(&'b EdgeInlinePropertyBatch<'b>) -> Result<(), PlanQueryError>,
    {
        match self {
            Self::Forward { label } => {
                #[cfg(all(feature = "canbench", target_family = "wasm"))]
                let _scope = bench_scope("shortest_fixed_expand_forward_slices");
                let storage_label =
                    TaggedEdgeLabelId::from_raw(label.pack(EdgeDirectedness::Directed).raw());
                let mut expand_err = None;
                store
                    .visit_out_edge_inline_property_batches_for_label(
                        current,
                        storage_label,
                        EdgeOrder::Ascending,
                        scratch,
                        |batch| {
                            if expand_err.is_some() {
                                return;
                            }
                            match visit(&batch) {
                                Ok(()) => {}
                                Err(err) => expand_err = Some(err),
                            }
                        },
                    )
                    .map_err(GraphStoreError::from)
                    .map_err(PlanQueryError::from)?;
                if let Some(err) = expand_err {
                    return Err(err);
                }
            }
            Self::Reverse { label } => {
                #[cfg(all(feature = "canbench", target_family = "wasm"))]
                let _scope = bench_scope("shortest_fixed_expand_reverse_slices");
                let storage_label =
                    TaggedEdgeLabelId::from_raw(label.pack(EdgeDirectedness::Directed).raw());
                let mut expand_err = None;
                store
                    .visit_in_edge_inline_property_batches_for_label(
                        current,
                        storage_label,
                        EdgeOrder::Ascending,
                        scratch,
                        |batch| {
                            if expand_err.is_some() {
                                return;
                            }
                            match visit(&batch) {
                                Ok(()) => {}
                                Err(err) => expand_err = Some(err),
                            }
                        },
                    )
                    .map_err(GraphStoreError::from)
                    .map_err(PlanQueryError::from)?;
                if let Some(err) = expand_err {
                    return Err(err);
                }
            }
            Self::Undirected { .. } => {
                return Err(PlanQueryError::UnsupportedOp(
                    "weighted shortest-path batch expand does not support undirected labels yet",
                ));
            }
        }
        Ok(())
    }
}
