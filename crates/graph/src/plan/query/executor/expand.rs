//! Expand and `ExpandFilter` execution (CSR traversal, federation, equality index).

use gleaph_graph_kernel::entry::TaggedEdgeLabelId;
use std::collections::BTreeMap;

use crate::facade::topology::CanonicalEdgeOccurrence;
use gleaph_graph_kernel::entry::EdgeOrientation;
use gleaph_graph_kernel::entry::VertexId;
use gleaph_graph_kernel::entry::{Edge, EdgeSlotIndex, EdgeTarget, PropertyId, VertexRef};
use gleaph_graph_kernel::federation::GlobalVertexId;
use leaph_gql::types::{EdgeDirection, LabelExpr};
use leaph_gql::{Value, value_to_index_key_bytes};
use leaph_gql_planner::plan::{EdgeInlinePropertyPredicate, EdgeInlineVectorPredicate, PlanOp};
use leaph_gql_planner::plan::{ScanValue, Str};

use super::super::error::PlanQueryError;
use super::super::row::{Bound, PlanRow};
use super::bindings::EdgeBinding;
use super::{
    PlanBinding, edge_to_projected_record, resolve_edge_equality_probe_payloads, row_matches_all,
    vertex_binding_for_projection,
};
use crate::facade::{EdgeHandle, GraphStore, canonical_undirected_owner};

/// The fields `PlanOp::Expand` and `PlanOp::ExpandFilter` spell identically, in the shapes the bodies read.
///
/// The dispatcher used to destructure the op and re-spell all of these as arguments to two functions, so adding a field to
/// `PlanOp::Expand` meant editing two signatures and their call sites by hand. Both variants are matched together here, which keeps
/// the compiler checking that they really do carry these fields with these types - the one dimension they differ in (the fused
/// variant's destination predicate) stays a caller argument.
pub(crate) struct ExpandCommon<'a> {
    pub(crate) src: &'a Str,
    pub(crate) edge: &'a Str,
    pub(crate) dst: &'a Str,
    pub(crate) direction: EdgeDirection,
    pub(crate) label: Option<&'a str>,
    pub(crate) label_expr: Option<&'a LabelExpr>,
    pub(crate) var_len: Option<&'a leaph_gql_planner::plan::VarLenSpec>,
    pub(crate) indexed_edge_equality: Option<&'a (Str, ScanValue)>,
    pub(crate) edge_inline_property_predicate: Option<&'a EdgeInlinePropertyPredicate>,
    pub(crate) edge_inline_vector_predicate: Option<&'a EdgeInlineVectorPredicate>,
    pub(crate) edge_property_projection: Option<&'a [Str]>,
    pub(crate) dst_property_projection: Option<&'a [Str]>,
    pub(crate) hop_aux_binding: Option<&'a Str>,
    pub(crate) emit_edge_binding: bool,
    pub(crate) near_group_var: Option<&'a Str>,
    pub(crate) far_group_var: Option<&'a Str>,
    pub(crate) path_var: Option<&'a Str>,
    pub(crate) emit_path_binding: bool,
}

pub(crate) fn expand_common(op: &PlanOp) -> ExpandCommon<'_> {
    let (
        src,
        edge,
        dst,
        direction,
        label,
        label_expr,
        var_len,
        indexed_edge_equality,
        edge_inline_property_predicate,
        edge_inline_vector_predicate,
        edge_property_projection,
        dst_property_projection,
        hop_aux_binding,
        emit_edge_binding,
        near_group_var,
        far_group_var,
        path_var,
        emit_path_binding,
    ) = match op {
        PlanOp::Expand {
            src,
            edge,
            dst,
            direction,
            label,
            label_expr,
            var_len,
            indexed_edge_equality,
            edge_inline_property_predicate,
            edge_inline_vector_predicate,
            edge_property_projection,
            dst_property_projection,
            hop_aux_binding,
            emit_edge_binding,
            near_group_var,
            far_group_var,
            path_var,
            emit_path_binding,
            ordered_by: _,
        }
        | PlanOp::ExpandFilter {
            src,
            edge,
            dst,
            direction,
            label,
            label_expr,
            var_len,
            indexed_edge_equality,
            edge_inline_property_predicate,
            edge_inline_vector_predicate,
            edge_property_projection,
            dst_property_projection,
            hop_aux_binding,
            emit_edge_binding,
            near_group_var,
            far_group_var,
            path_var,
            emit_path_binding,
            ..
        } => (
            src,
            edge,
            dst,
            direction,
            label,
            label_expr,
            var_len,
            indexed_edge_equality,
            edge_inline_property_predicate,
            edge_inline_vector_predicate,
            edge_property_projection,
            dst_property_projection,
            hop_aux_binding,
            emit_edge_binding,
            near_group_var,
            far_group_var,
            path_var,
            emit_path_binding,
        ),
        _ => unreachable!("expand_common is called for the two expansion variants"),
    };
    ExpandCommon {
        src,
        edge,
        dst,
        direction: *direction,
        label: label.as_deref(),
        label_expr: label_expr.as_ref(),
        var_len: var_len.as_ref(),
        indexed_edge_equality: indexed_edge_equality.as_ref(),
        edge_inline_property_predicate: edge_inline_property_predicate.as_ref(),
        edge_inline_vector_predicate: edge_inline_vector_predicate.as_ref(),
        edge_property_projection: edge_property_projection.as_deref(),
        dst_property_projection: dst_property_projection.as_deref(),
        hop_aux_binding: hop_aux_binding.as_ref(),
        emit_edge_binding: *emit_edge_binding,
        near_group_var: near_group_var.as_ref(),
        far_group_var: far_group_var.as_ref(),
        path_var: path_var.as_ref(),
        emit_path_binding: *emit_path_binding,
    }
}

fn canonical_forward_owner_for_expand(
    store: &GraphStore,
    probe_vertex_id: VertexId,
    direction: EdgeDirection,
    edge: &Edge,
) -> Result<VertexId, PlanQueryError> {
    Ok(match direction {
        EdgeDirection::PointingRight => probe_vertex_id,
        EdgeDirection::PointingLeft => store.edge_sidecar_owner_from_in_row(probe_vertex_id, edge),
        EdgeDirection::Undirected => {
            canonical_undirected_owner(probe_vertex_id, edge.neighbor_vid())
        }
        other => return Err(PlanQueryError::UnsupportedDirection(other)),
    })
}

/// Builds the orientation-aware physical occurrence for an expanded edge before
/// `CounterpartScan` canonicalization.
fn canonical_edge_occurrence_for_expand(
    probe_vertex_id: VertexId,
    direction: EdgeDirection,
    edge: &Edge,
) -> Result<CanonicalEdgeOccurrence, PlanQueryError> {
    canonical_edge_occurrence_for_slot(
        probe_vertex_id,
        direction,
        TaggedEdgeLabelId::from_raw(edge.label_id),
        edge.target,
        edge.edge_slot_index,
    )
}

fn canonical_edge_occurrence_for_slot(
    probe_vertex_id: VertexId,
    direction: EdgeDirection,
    label_id: TaggedEdgeLabelId,
    target: VertexRef,
    slot_index: EdgeSlotIndex,
) -> Result<CanonicalEdgeOccurrence, PlanQueryError> {
    Ok(match direction {
        EdgeDirection::PointingRight | EdgeDirection::Undirected => CanonicalEdgeOccurrence {
            orientation: EdgeOrientation::Forward,
            owner_vertex_id: probe_vertex_id,
            label_id,
            target,
            slot_index,
        },
        EdgeDirection::PointingLeft => CanonicalEdgeOccurrence {
            orientation: EdgeOrientation::Reverse,
            owner_vertex_id: probe_vertex_id,
            label_id,
            target,
            slot_index,
        },
        other => return Err(PlanQueryError::UnsupportedDirection(other)),
    })
}
/// Builds an expand edge binding from an edge already returned by CSR traversal.
///
/// Prefer this over [`edge_binding_for_expand`] on hot scan paths: the lookup variant
/// re-scans the label bucket to refetch the same slot.
pub(crate) fn edge_binding_for_scanned_expand(
    store: &GraphStore,
    probe_vertex_id: VertexId,
    direction: EdgeDirection,
    edge: Edge,
) -> Result<EdgeBinding, PlanQueryError> {
    let owner_vertex_id =
        canonical_forward_owner_for_expand(store, probe_vertex_id, direction, &edge)?;
    let handle = EdgeHandle::seen_from(probe_vertex_id, owner_vertex_id, &edge);
    // The traversal handle identifies the row that was actually scanned. Reverse and
    // undirected rows need a counterpart scan only if a later sidecar read asks for
    // the canonical owner; topology and inline-property paths stay scan-only.
    match direction {
        EdgeDirection::PointingRight => Ok(EdgeBinding::from_edge(handle, edge)),
        EdgeDirection::PointingLeft | EdgeDirection::Undirected => {
            let occurrence =
                canonical_edge_occurrence_for_expand(probe_vertex_id, direction, &edge)?;
            Ok(EdgeBinding::from_edge(handle, edge).with_canonical_occurrence(occurrence))
        }
        other => Err(PlanQueryError::UnsupportedDirection(other)),
    }
}

pub(crate) fn edge_binding_for_expand(
    store: &GraphStore,
    probe_vertex_id: VertexId,
    direction: EdgeDirection,
    edge: Edge,
) -> Result<EdgeBinding, PlanQueryError> {
    let owner_vertex_id =
        canonical_forward_owner_for_expand(store, probe_vertex_id, direction, &edge)?;
    let handle = EdgeHandle::seen_from(probe_vertex_id, owner_vertex_id, &edge);
    let record = store
        .find_outgoing_edge_record(handle)
        .map_err(PlanQueryError::from)?
        .unwrap_or_else(|| edge.clone());
    Ok(EdgeBinding::from_edge(handle, record))
}

fn push_expand_candidate(
    out: &mut Vec<(ExpandDst, EdgeBinding)>,
    store: &GraphStore,
    probe_vertex_id: VertexId,
    direction: EdgeDirection,
    edge_dst: ExpandDst,
    edge: Edge,
) -> Result<(), PlanQueryError> {
    out.push((
        edge_dst,
        edge_binding_for_scanned_expand(store, probe_vertex_id, direction, edge)?,
    ));
    Ok(())
}

fn push_scanned_value_expand_candidate(
    out: &mut Vec<(ExpandDst, EdgeBinding)>,
    store: &GraphStore,
    probe_vertex_id: VertexId,
    direction: EdgeDirection,
    edge_dst: ExpandDst,
    edge: Edge,
) -> Result<(), PlanQueryError> {
    out.push((
        edge_dst,
        edge_binding_for_scanned_expand(store, probe_vertex_id, direction, edge)?,
    ));
    Ok(())
}

pub(crate) fn expand_accepts_remote_dst(
    dst_only_prefilter: bool,
    dst_property_projection: Option<&[Str]>,
) -> bool {
    !dst_only_prefilter && dst_property_projection.is_none_or(<[std::sync::Arc<str>]>::is_empty)
}

/// What an expand does with a row whose destination lives on another shard.
pub(crate) enum ForeignDsts<'a> {
    /// Keep the row here, its destination a remote vertex this shard cannot read.
    Here,
    /// Hand the row, unfiltered, to a walk that takes it to the destination's shard (ADR 0162).
    HandOff(&'a mut Vec<PlanRow>),
}

/// One vertex as a pattern variable denotes it: local to this shard, or a remote vertex reached
/// through a shard-local remote ref. [`super::super::row::PlanRow::bind`] unifies vertex
/// variables by this identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExpandDst {
    Local(VertexId),
    Remote(GlobalVertexId),
}

impl ExpandDst {
    /// Resolves an edge's counterpart endpoint into an expand destination.
    ///
    /// This is the single edge-yield chokepoint for the query executor (every
    /// expand/WCOJ/var-len/path candidate routes through it), so it also enforces
    /// the ADR-0021 read gate: a local counterpart that is tombstoned and still
    /// mid-purge resolves to `Ok(None)` (skip), hiding dangling back-edges to a
    /// `DETACH DELETE`d super-node. Callers already treat `Ok(None)` as "no
    /// candidate", so no call-site changes are needed. Steady state (no in-flight
    /// purge) costs one branch via `vertex_hidden_by_pending_purge`'s empty-set
    /// short-circuit. Edge-binding scans that bypass this chokepoint (the
    /// edge-property index scan) gate explicitly.
    pub(crate) fn from_edge(edge: &Edge) -> Result<Option<Self>, PlanQueryError> {
        match edge.edge_target() {
            Some(EdgeTarget::Local(vertex_id)) => {
                if crate::facade::vertex_hidden_by_pending_purge(vertex_id) {
                    Ok(None)
                } else {
                    Ok(Some(Self::Local(vertex_id)))
                }
            }
            // ADR 0161: the edge's other end is a proxy; the row names the vertex it stands for,
            // and the walk goes on on that vertex's shard. A detaching proxy hides its edges.
            Some(EdgeTarget::Remote(handle)) => {
                let proxy = VertexId::from(handle.raw());
                if crate::facade::vertex_hidden_by_pending_purge(proxy) {
                    return Ok(None);
                }
                crate::facade::topology::proxy::remote_of(handle)
                    .map(|remote| Some(Self::Remote(remote)))
                    .ok_or(PlanQueryError::UnsupportedOp(
                        "expand to a remote handle that names no proxy",
                    ))
            }
            None => Ok(None),
        }
    }

    pub(crate) fn requires_local_vertex_data(self) -> bool {
        matches!(self, Self::Local(_))
    }
}

pub(crate) fn expand_dst_binding(
    store: &GraphStore,
    execution: &crate::gql_execution_context::GqlExecutionContext,
    dst: ExpandDst,
    dst_property_projection: Option<&[Str]>,
) -> Result<PlanBinding, PlanQueryError> {
    match dst {
        ExpandDst::Local(vertex_id) => {
            vertex_binding_for_projection(store, execution, vertex_id, dst_property_projection)
        }
        ExpandDst::Remote(vertex_id) => {
            if dst_property_projection.is_some_and(|props| !props.is_empty()) {
                return Err(PlanQueryError::InvalidExpressionValue {
                    expression: "property projection on remote vertex binding".into(),
                });
            }
            Ok(PlanBinding::RemoteVertex(vertex_id))
        }
    }
}

/// What one expanded row is built against: the store and execution it resolves through, the row it forks from, the binding keys it
/// writes, and the projections it applies.
///
/// Nine of these were positional arguments of both row builders (`build_expanded_row` and, in the var-length path,
/// `build_var_len_row`) - four `Option<&str>` keys in a row, two of them projections, so a call site could write the edge binding into
/// the destination slot and nothing would fail until a projection came back empty.
#[derive(Clone, Copy)]
pub(crate) struct RowBuildContext<'a> {
    pub(crate) store: &'a GraphStore,
    pub(crate) execution: &'a crate::gql_execution_context::GqlExecutionContext,
    pub(crate) row: &'a PlanRow,
    pub(crate) edge_key: Option<&'a str>,
    pub(crate) hop_aux_key: Option<&'a str>,
    pub(crate) dst_key: &'a str,
    pub(crate) edge_property_projection: Option<&'a [Str]>,
    pub(crate) dst_property_projection: Option<&'a [Str]>,
}

pub(crate) fn build_expanded_row(
    arena: Option<&mut super::super::arena::QueryArena>,
    context: RowBuildContext<'_>,
    dst: ExpandDst,
    edge_binding: EdgeBinding,
) -> Result<Option<PlanRow>, PlanQueryError> {
    let RowBuildContext {
        store,
        execution,
        row,
        edge_key,
        hop_aux_key,
        dst_key,
        edge_property_projection,
        dst_property_projection,
    } = context;
    let dst_binding = expand_dst_binding(store, execution, dst, dst_property_projection)?;
    let dst_binding = Bound::vertex(dst, dst_binding);
    let hop_aux_binding = hop_aux_key.map(|key| {
        (
            key,
            Bound::from(PlanBinding::Value(
                crate::plan::query::executor::bindings::hop_aux_scalar(&edge_binding),
            )),
        )
    });
    let expanded = if let Some(edge_key) = edge_key {
        let edge_plan_binding = if edge_property_projection.is_some_and(|props| !props.is_empty()) {
            PlanBinding::Value(edge_to_projected_record(
                store,
                execution,
                edge_binding,
                edge_property_projection.unwrap(),
            )?)
        } else {
            PlanBinding::Edge(edge_binding)
        };
        let mut pairs = vec![(edge_key, edge_plan_binding.into()), (dst_key, dst_binding)];
        if let Some((key, binding)) = hop_aux_binding {
            pairs.push((key, binding));
        }
        match arena {
            Some(arena) => row.bind_with_arena(arena, pairs),
            None => row.bind(pairs),
        }
    } else {
        let mut pairs = vec![(dst_key, dst_binding)];
        if let Some((key, binding)) = hop_aux_binding {
            pairs.push((key, binding));
        }
        match arena {
            Some(arena) => row.bind_with_arena(arena, pairs),
            None => row.bind(pairs),
        }
    };
    Ok(expanded)
}

/// An indexed edge equality resolved once per expansion: the property it reads and the key bytes it accepts.
///
/// An IN-list bound matches when the stored bytes equal any element payload; a Null-only bound (or an empty list)
/// matches nothing, and so does a property the catalog does not know - both prepare to `None`.
pub(super) struct PreparedEdgeEquality {
    property_id: PropertyId,
    expected: Vec<Vec<u8>>,
}

impl PreparedEdgeEquality {
    pub(super) fn prepare(
        execution: &crate::gql_execution_context::GqlExecutionContext,
        parameters: &BTreeMap<String, Value>,
        property: &str,
        scan_value: &ScanValue,
    ) -> Result<Option<Self>, PlanQueryError> {
        let Some(property_id) = execution.resolved_property_id(property) else {
            return Ok(None);
        };
        let probes = resolve_edge_equality_probe_payloads(scan_value, parameters)?;
        let expected: Vec<Vec<u8>> = probes.into_iter().flatten().collect();
        Ok((!expected.is_empty()).then_some(Self {
            property_id,
            expected,
        }))
    }

    /// Whether `edge`, seen from `probe_vertex_id` in `direction`, stores an accepted value.
    pub(super) fn matches(
        &self,
        store: &GraphStore,
        probe_vertex_id: VertexId,
        direction: EdgeDirection,
        edge: &Edge,
    ) -> Result<bool, PlanQueryError> {
        let owner_vertex_id =
            canonical_forward_owner_for_expand(store, probe_vertex_id, direction, edge)?;
        let handle = EdgeHandle::seen_from(probe_vertex_id, owner_vertex_id, edge);
        let Some(actual) = store.edge_property_at_canonical_handle(handle, self.property_id) else {
            return Ok(false);
        };
        let actual_bytes = value_to_index_key_bytes(&actual).map_err(|_| {
            PlanQueryError::InvalidExpressionValue {
                expression: "indexed edge equality value encoding".to_owned(),
            }
        })?;
        Ok(actual_bytes.is_some_and(|bytes| {
            self.expected
                .iter()
                .any(|expected| bytes == expected.as_slice())
        }))
    }
}

/// An edge's owner, label, target and slot: the key a set of index postings is matched by.
fn equality_index_multi_key(handle: EdgeHandle) -> (u32, u16, u32, u32) {
    (
        u32::from(handle.owner_vertex_id),
        handle.label_id.raw(),
        handle.target.raw(),
        handle.slot_index.raw(),
    )
}

mod candidates;
mod predicates;

pub(crate) use candidates::{
    CandidateFilters, CandidateScan, ExpandCandidate, expand_candidates_for_expand_op_into,
    expand_candidates_into,
};

#[cfg(test)]
mod tests;

mod execute;
mod label_expr;
mod ordered;
mod var_len;
pub(crate) use execute::execute_expand;
pub(crate) use label_expr::edge_binding_matches_label_expr;
pub(crate) use ordered::OrderedExpandTop;
pub(crate) use var_len::{
    Crossing, ElementValues, Trail, TrailKeys, TrailPart, VarLenCrossings, VarLenEnv, VarLenSink,
    VarLenStart, collect_var_len_expand_rows, continue_var_len_expand, execute_var_len_expand,
    extend_trail,
};
