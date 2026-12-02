//! Leading-edge equality/range index scan and endpoint binding.

use gleaph_graph_kernel::entry::TaggedEdgeLabelId;
use std::collections::BTreeMap;

use gleaph_gql::Value;
use gleaph_gql::ValueIndexKeyError;
use gleaph_gql::ast::CmpOp;
use gleaph_gql::types::EdgeDirection;
use gleaph_gql_planner::plan::{ScanValue, Str};
use gleaph_graph_kernel::entry::{Edge, EdgeLabelId};
use gleaph_graph_kernel::index::MAX_INDEX_VALUE_KEY_BYTES;

use crate::facade::catalog_edge_label_from_wire;
use crate::facade::{EdgeHandle, GraphStore};
use crate::gql_execution_context::GqlExecutionContext;
use crate::index::edge_lookup;
use crate::index::lookup::PropertyIndexLookup;
use crate::plan::query::error::PlanQueryError;
use crate::plan::query::executor::bindings::{EdgeBinding, hop_aux_scalar};
use crate::plan::query::executor::expand::{ExpandDst, expand_dst_binding};
use crate::plan::query::executor::{PlanBinding, resolve_edge_equality_probe_payloads};
use crate::plan::query::row::{Bound, PlanRow};

fn property_id_for_scan(
    execution: &GqlExecutionContext,
    property_name: &str,
) -> Result<u32, PlanQueryError> {
    execution
        .resolved_property_id(property_name)
        .map(gleaph_graph_kernel::entry::PropertyId::raw)
        .ok_or_else(|| PlanQueryError::MissingResolvedProperty {
            name: property_name.to_owned(),
        })
}

fn edge_binding_from_posting(
    store: &GraphStore,
    owner_vertex_id: gleaph_graph_kernel::entry::VertexId,
    label_id: u16,
    slot_index: u32,
) -> Result<Option<EdgeBinding>, PlanQueryError> {
    let handle = EdgeHandle {
        owner_vertex_id,
        label_id: TaggedEdgeLabelId::from_raw(label_id),
        slot_index: slot_index.into(),
    };
    let Some(edge) = store.find_outgoing_edge_record(handle)? else {
        return Ok(None);
    };
    // ADR-0021 read gate: an edge-property index scan binds the edge directly
    // (no `ExpandDst::from_edge` chokepoint), so gate both endpoints here. Hide
    // the edge while either endpoint is a tombstoned vertex mid-purge.
    if crate::facade::vertex_hidden_by_pending_purge(owner_vertex_id)
        || crate::facade::vertex_hidden_by_pending_purge(edge.neighbor_vid())
    {
        return Ok(None);
    }
    Ok(Some(EdgeBinding::from_edge(handle, edge)))
}

fn expand_endpoints_for_direction(
    handle: EdgeHandle,
    edge: &Edge,
    direction: EdgeDirection,
) -> Result<Option<(ExpandDst, ExpandDst)>, PlanQueryError> {
    // `from_edge` gates the neighbor endpoint (ADR 0021); gate the owner endpoint
    // here too, so an edge bound before its owner entered the pending-purge set is
    // hidden once the purge is in flight.
    if crate::facade::vertex_hidden_by_pending_purge(handle.owner_vertex_id) {
        return Ok(None);
    }
    let neighbor = ExpandDst::from_edge(edge)?;
    let owner = ExpandDst::Local(handle.owner_vertex_id);
    let Some(neighbor) = neighbor else {
        return Ok(None);
    };
    Ok(Some(match direction {
        EdgeDirection::PointingRight | EdgeDirection::Undirected => (owner, neighbor),
        EdgeDirection::PointingLeft => (neighbor, owner),
        other => return Err(PlanQueryError::UnsupportedDirection(other)),
    }))
}

fn edge_binding_matches_label(
    binding: &EdgeBinding,
    label: Option<EdgeLabelId>,
) -> Result<bool, PlanQueryError> {
    let Some(expected) = label else {
        return Ok(true);
    };
    let wire = binding.handle.label_id;
    let catalog = catalog_edge_label_from_wire(wire);
    Ok(catalog == Some(expected))
}

/// One edge index scan: the graph it reads, the rows it starts from, and the predicate it resolves into postings.
///
/// The variable and the property are both `&Str` and sit adjacent, so a call site could scan the label's property on the other binding's
/// name; `scan_value` and `cmp` are the bound and its comparison.
pub(crate) struct EdgeIndexScan<'a> {
    pub(crate) store: &'a GraphStore,
    pub(crate) index: Option<&'a dyn PropertyIndexLookup>,
    pub(crate) execution: &'a GqlExecutionContext,
    pub(crate) rows: Vec<PlanRow>,
    pub(crate) variable: &'a Str,
    pub(crate) property: &'a Str,
    pub(crate) scan_value: &'a ScanValue,
    pub(crate) cmp: CmpOp,
    pub(crate) parameters: &'a BTreeMap<String, Value>,
}

pub(crate) fn execute_edge_index_scan(
    scan: EdgeIndexScan<'_>,
) -> Result<Vec<PlanRow>, PlanQueryError> {
    let EdgeIndexScan {
        store,
        index,
        execution,
        rows,
        variable,
        property,
        scan_value,
        cmp,
        parameters,
    } = scan;
    let property_id = gleaph_graph_kernel::entry::PropertyId::from_raw(property_id_for_scan(
        execution,
        property.as_ref(),
    )?);
    let postings = if let ScanValue::TextPrefix(pattern) = scan_value {
        if cmp != CmpOp::Eq {
            return Err(PlanQueryError::UnsupportedOp(
                "EdgeIndexScan(text-prefix scan with non-equality comparison)",
            ));
        }
        execute_edge_text_prefix_candidates(index, property_id, pattern, parameters)?
    } else if cmp == CmpOp::Eq {
        // An IN-list bound unions one equality probe per element; every other
        // scan value probes exactly one bound. Elements resolve independently
        // so a missing parameter fails closed instead of narrowing the union.
        let probes = resolve_edge_equality_probe_payloads(scan_value, parameters)?;
        let expected: Vec<Vec<u8>> = probes.into_iter().flatten().collect();
        match expected.as_slice() {
            // A Null bound (or an empty IN list) can never satisfy equality.
            [] => Vec::new(),
            [single] => {
                edge_lookup::lookup_edge_equal_local_sync(index, property_id, single, None)?
            }
            multiple => {
                edge_lookup::lookup_edge_equal_union_local(index, property_id, multiple, None)?
            }
        }
    } else {
        execute_edge_index_range_candidates(index, property_id, scan_value, cmp, parameters)?
    };
    if postings.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for row in rows {
        for posting in &postings {
            let Some(edge_binding) = edge_binding_from_posting(
                store,
                posting.owner_vertex_id,
                posting.label_id,
                posting.slot_index,
            )?
            else {
                continue;
            };
            out.extend(row.bind([(variable.as_ref(), PlanBinding::Edge(edge_binding).into())]));
        }
    }
    Ok(out)
}

/// Candidate postings for a one-sided range bound, mirroring the vertex scan contract:
/// a comparison-domain-clamped `Between` interval when the literal's domain is ordered, zero
/// candidates for an empty interval, and the filtered canonical-store superset (exactness
/// enforced by the plan's residual filter) for unsupported domains.
fn execute_edge_index_range_candidates(
    index: Option<&dyn PropertyIndexLookup>,
    property_id: gleaph_graph_kernel::entry::PropertyId,
    scan_value: &ScanValue,
    cmp: CmpOp,
    parameters: &BTreeMap<String, Value>,
) -> Result<Vec<edge_lookup::LocalEdgePosting>, PlanQueryError> {
    let value = super::index::resolve_scan_bound_value(scan_value, parameters)?;
    match gleaph_gql::value_index_key::range_bounds(&value, cmp) {
        Ok((low, high)) if low < high => {
            for bound in [&low, &high] {
                if bound.len() > MAX_INDEX_VALUE_KEY_BYTES {
                    return Err(PlanQueryError::InvalidExpressionValue {
                        expression: "index range bound exceeds maximum encoded size".to_owned(),
                    });
                }
            }
            pollster::block_on(edge_lookup::lookup_edge_range_local(
                index,
                property_id,
                &low,
                &high,
                None,
            ))
        }
        // The domain-clamped interval is empty: no posting can satisfy the comparison.
        Ok(_) => Ok(Vec::new()),
        // Unsupported comparison domain (Bool/List/Record/Path/Extension/Duration): do not
        // push down; the plan's residual filter enforces the predicate over the candidates.
        Err(ValueIndexKeyError::UnsupportedRangeDomain) => Ok(
            edge_lookup::lookup_edge_range_fallback_local(property_id, None),
        ),
        Err(err) => Err(PlanQueryError::InvalidExpressionValue {
            expression: format!("edge index scan range bound: {err}"),
        }),
    }
}

/// Candidate postings for a fused `STARTS WITH` bound, mirroring the vertex text-prefix
/// contract with the edge range conventions: one encoded TEXT interval over `[low, high)`,
/// zero candidates for a Null pattern (STARTS WITH NULL is Unknown), and the filtered
/// canonical-store superset (exactness enforced by the plan's residual filter) when the
/// resolved pattern is not TEXT.
fn execute_edge_text_prefix_candidates(
    index: Option<&dyn PropertyIndexLookup>,
    property_id: gleaph_graph_kernel::entry::PropertyId,
    pattern: &ScanValue,
    parameters: &BTreeMap<String, Value>,
) -> Result<Vec<edge_lookup::LocalEdgePosting>, PlanQueryError> {
    let pattern_value = super::index::resolve_scan_bound_value(pattern, parameters)?;
    match gleaph_gql::value_index_key::text_prefix_range_bounds(&pattern_value) {
        Ok((low, high)) => {
            for bound in [&low, &high] {
                if bound.len() > MAX_INDEX_VALUE_KEY_BYTES {
                    return Err(PlanQueryError::InvalidExpressionValue {
                        expression: "index range bound exceeds maximum encoded size".to_owned(),
                    });
                }
            }
            pollster::block_on(edge_lookup::lookup_edge_range_local(
                index,
                property_id,
                &low,
                &high,
                None,
            ))
        }
        // A Null pattern can never satisfy STARTS WITH under three-valued logic.
        Err(ValueIndexKeyError::UnsupportedValue) if pattern_value == Value::Null => Ok(Vec::new()),
        // A non-TEXT resolved pattern cannot form a TEXT prefix interval: do not push
        // down; the plan's residual filter enforces the predicate over the superset.
        Err(ValueIndexKeyError::UnsupportedRangeDomain) => Ok(
            edge_lookup::lookup_edge_range_fallback_local(property_id, None),
        ),
        Err(err) => Err(PlanQueryError::InvalidExpressionValue {
            expression: format!("edge index scan prefix bound: {err}"),
        }),
    }
}

/// How one `EdgeBindEndpoints` writes its three bindings: the edge and the two endpoint names, the direction it walks, and the
/// projections it applies.
///
/// `edge`, `near` and `far` are three `&Str` in a row, and two of them name endpoints - so a call site could swap near and far and only
/// the binding layout would change.
pub(crate) struct EdgeBindEndpoints<'a> {
    pub(crate) edge: &'a Str,
    pub(crate) near: &'a Str,
    pub(crate) far: &'a Str,
    pub(crate) direction: EdgeDirection,
    pub(crate) label: Option<&'a str>,
    pub(crate) near_property_projection: Option<&'a [Str]>,
    pub(crate) far_property_projection: Option<&'a [Str]>,
    pub(crate) hop_aux_binding: Option<&'a Str>,
}

pub(crate) fn execute_edge_bind_endpoints(
    store: &GraphStore,
    execution: &GqlExecutionContext,
    rows: Vec<PlanRow>,
    bind: EdgeBindEndpoints<'_>,
) -> Result<Vec<PlanRow>, PlanQueryError> {
    let EdgeBindEndpoints {
        edge,
        near,
        far,
        direction,
        label,
        near_property_projection,
        far_property_projection,
        hop_aux_binding,
    } = bind;
    let label_id = match label {
        Some(name) => execution
            .resolved_edge_label_id(name)
            .map(Some)
            .ok_or_else(|| PlanQueryError::MissingResolvedLabel {
                namespace: "edge",
                name: name.to_owned(),
            })?,
        None => None,
    };

    let mut out = Vec::new();
    for row in rows {
        let Some(PlanBinding::Edge(edge_binding)) = row.get(edge.as_ref()) else {
            return Err(PlanQueryError::MissingBinding {
                variable: edge.to_string(),
            });
        };
        if !edge_binding_matches_label(edge_binding, label_id)? {
            continue;
        }
        let handle = edge_binding.handle;
        let Some(edge_record) = store.find_outgoing_edge_record(handle)? else {
            continue;
        };
        let Some((near_dst, far_dst)) =
            expand_endpoints_for_direction(handle, &edge_record, direction)?
        else {
            continue;
        };
        if !row.admits_vertex(far.as_ref(), far_dst) {
            continue;
        }
        let near_binding =
            expand_dst_binding(store, execution, near_dst, near_property_projection)?;
        let far_binding = expand_dst_binding(store, execution, far_dst, far_property_projection)?;
        let mut updates = vec![
            (near.as_ref(), Bound::vertex(near_dst, near_binding)),
            (far.as_ref(), Bound::vertex(far_dst, far_binding)),
        ];
        if let Some(hop_key) = hop_aux_binding {
            updates.push((
                hop_key.as_ref(),
                PlanBinding::Value(hop_aux_scalar(edge_binding)).into(),
            ));
        }
        out.extend(row.bind(updates));
    }
    Ok(out)
}
