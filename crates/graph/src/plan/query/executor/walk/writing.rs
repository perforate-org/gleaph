//! A write whose read prefix walks across shards (ADR 0168).
//!
//! Nothing is written while the prefix walks. Each row that finishes the prefix leaves for every
//! shard that holds an element its write changes, and the Router sends each shard its rows once
//! every walk of the prefix has ended. Each shard writes its own elements of a row.

use std::collections::{BTreeMap, BTreeSet};

use gleaph_graph_kernel::federation::{GlobalVertexId, ShardId};
use gleaph_graph_kernel::walk_wire::WalkResumeV1;
use leaph_gql::Value;
use leaph_gql::types::EdgeDirection;
use leaph_gql_planner::plan::{PlanOp, RemovePlanItem, SetPlanItem};

use super::super::super::error::PlanQueryError;
use super::super::super::row::PlanRow;
use super::super::PlanBinding;
use super::super::context::ExecuteCtx;
use super::{WalkExit, carry_out};
use crate::facade::GraphStore;
use crate::gql_execution_context::GqlExecutionContext;

/// The rows that finished the read prefix of a write whose tail (from op `at`) is `tail`, each
/// leaving for every shard that holds an element it writes.
///
/// # Errors
///
/// Returns [`PlanQueryError::UnsupportedOp`] for a row that writes an edge another shard carried
/// here, or that writes several shards and inserts a vertex or writes an element it inserted.
pub(crate) fn writing_exits(
    store: &GraphStore,
    parameters: &BTreeMap<String, Value>,
    execution: GqlExecutionContext,
    (at, tail): (u32, &[PlanOp]),
    rows: Vec<PlanRow>,
) -> Result<Vec<WalkExit>, PlanQueryError> {
    let own = store
        .federation_routing()
        .map(|routing| routing.shard_id)
        .ok_or(PlanQueryError::UnsupportedOp(
            "a write walks across shards only on a shard with federation routing",
        ))?;
    let ctx = ExecuteCtx::new(store, parameters, None, execution);
    let mut exits = Vec::with_capacity(rows.len());
    for row in rows {
        for shard in writers(store, &row, tail, own)? {
            exits.push(carry_out(
                &ctx,
                shard,
                WalkResumeV1::Writing(at),
                &row,
                None,
            )?);
        }
    }
    Ok(exits)
}

/// The shards that hold the elements `row`'s write changes: this one when it changes none of
/// another's. An inserted edge counts as its home copy's shard, which pins the mirror for the
/// other (ADR 0161). Each of them takes the whole row and writes its own elements of it.
///
/// A row that writes several shards cannot insert a vertex, which every one of them would
/// insert, nor write an element it inserted, which only one of them binds, nor merge an edge,
/// whose match only the edge's home shard reads (ADR 0171).
fn writers(
    store: &GraphStore,
    row: &PlanRow,
    tail: &[PlanOp],
    own: ShardId,
) -> Result<BTreeSet<ShardId>, PlanQueryError> {
    let mut writers = BTreeSet::new();
    let mut inserted = BTreeSet::new();
    let mut writes_inserted = false;
    let mut inserts_vertex = false;
    let mut merges_edge = false;
    let mut target =
        |variable: &str, inserted: &BTreeSet<&str>, writers: &mut BTreeSet<ShardId>| {
            if inserted.contains(variable) {
                writes_inserted = true;
            } else if let Some(shard) = shard_of(row.get(variable), own)? {
                writers.insert(shard);
            }
            Ok::<(), PlanQueryError>(())
        };
    // ADR 0172: a vertex a MERGE creates as its far end goes with the near end, so the edge
    // between them is written on one shard.
    let (ops, near_end) = written_ops(tail, row);
    let new_vertex_shard = match near_end {
        Some(near) => shard_of(row.get(near), own)?.unwrap_or(own),
        None => own,
    };
    for op in ops {
        match op {
            PlanOp::InsertVertex { variable, .. } => {
                inserts_vertex = true;
                writers.insert(new_vertex_shard);
                if let Some(variable) = variable {
                    inserted.insert(variable.as_ref());
                }
            }
            // ADR 0171: an edge MERGE reads and writes the edge on its home shard, and the edge
            // it binds is one only that shard holds, as if inserted.
            PlanOp::InsertEdge {
                variable,
                src,
                dst,
                direction,
                ..
            } => {
                if let Some(variable) = variable {
                    inserted.insert(variable.as_ref());
                }
                if let Some(home) = home_shard(store, row, (src, dst, *direction), own) {
                    writers.insert(home);
                }
            }
            PlanOp::Expand { .. } | PlanOp::ExpandFilter { .. } => {
                merges_edge = true;
                if let Some((src, edge, dst, direction)) =
                    gleaph_gql_integration::write_walk::hop(op)
                {
                    inserted.insert(edge);
                    if let Some(home) = home_shard(store, row, (src, dst, direction), own) {
                        writers.insert(home);
                    }
                }
            }
            PlanOp::SetProperties { items } => {
                for item in items {
                    let (SetPlanItem::Property { variable, .. }
                    | SetPlanItem::AllProperties { variable, .. }
                    | SetPlanItem::Label { variable, .. }) = item;
                    target(variable.as_ref(), &inserted, &mut writers)?;
                }
            }
            PlanOp::RemoveProperties { items } => {
                for item in items {
                    let (RemovePlanItem::Property { variable, .. }
                    | RemovePlanItem::Label { variable, .. }) = item;
                    target(variable.as_ref(), &inserted, &mut writers)?;
                }
            }
            PlanOp::DeleteVertex { variable }
            | PlanOp::DetachDeleteVertex { variable }
            | PlanOp::DeleteEdge { variable } => {
                target(variable.as_ref(), &inserted, &mut writers)?;
            }
            _ => {}
        }
    }
    if writers.len() > 1 && inserts_vertex {
        return Err(PlanQueryError::UnsupportedOp(
            "a row of a write across shards that writes several shards cannot insert a vertex",
        ));
    }
    if writers.len() > 1 && merges_edge {
        return Err(PlanQueryError::UnsupportedOp(
            "a row of an edge MERGE across shards writes only the edge's home shard",
        ));
    }
    if writers.len() > 1 && writes_inserted {
        return Err(PlanQueryError::UnsupportedOp(
            "a row of a write across shards that writes several shards cannot write an element it inserted",
        ));
    }
    if writers.is_empty() {
        writers.insert(own);
    }
    Ok(writers)
}

/// The ops of `tail` that write `row`, in order: an edge `MERGE` between bound ends stands as the
/// edge its pattern names, then its `ON CREATE` and `ON MATCH` items (ADR 0171). A `MERGE` that
/// creates its far end (ADR 0172) stands as `ON MATCH` when the walk matched its pattern, else as
/// `ON CREATE`, beside the near end new vertices go with.
fn written_ops<'p>(tail: &'p [PlanOp], row: &PlanRow) -> (Vec<&'p PlanOp>, Option<&'p str>) {
    let mut ops = Vec::with_capacity(tail.len());
    let mut near_end = None;
    for op in tail {
        match op {
            PlanOp::Merge {
                matcher,
                on_match,
                on_create,
                ..
            } => {
                let new_end = gleaph_gql_integration::write_walk::merged_new_end(op)
                    .and_then(|matcher| matcher.first())
                    .and_then(gleaph_gql_integration::write_walk::hop);
                let actions = match new_end {
                    Some((_, edge, _, _)) if walk_matched(row, edge) => on_match,
                    Some((src, _, _, _)) => {
                        near_end = Some(src);
                        on_create
                    }
                    None => {
                        ops.extend(gleaph_gql_integration::write_walk::merged_edge(matcher));
                        ops.extend(written_ops(on_create, row).0);
                        on_match
                    }
                };
                ops.extend(written_ops(actions, row).0);
            }
            _ => ops.push(op),
        }
    }
    (ops, near_end)
}

/// Whether the walk matched the pattern that binds `edge` on `row`: an unmatched optional pattern
/// leaves it null.
fn walk_matched(row: &PlanRow, edge: &str) -> bool {
    !matches!(row.get(edge), None | Some(PlanBinding::Value(Value::Null)))
}

/// The shard that holds the home copy of the edge between the vertices `row` binds to `src` and
/// `dst`, as a pattern writes it `direction`: its source's, or the greater end's of an undirected
/// edge (ADR 0161). `None` when an end is not a vertex.
fn home_shard(
    store: &GraphStore,
    row: &PlanRow,
    (src, dst, direction): (&str, &str, EdgeDirection),
    own: ShardId,
) -> Option<ShardId> {
    let src = vertex_of(store, row.get(src), own)?;
    let dst = vertex_of(store, row.get(dst), own)?;
    let home = match direction {
        EdgeDirection::PointingLeft => dst,
        EdgeDirection::Undirected => src.max(dst),
        _ => src,
    };
    Some(home.shard_id)
}

/// The shard of the element `binding` names: `None` when it names none.
fn shard_of(
    binding: Option<&PlanBinding>,
    own: ShardId,
) -> Result<Option<ShardId>, PlanQueryError> {
    Ok(match binding {
        Some(PlanBinding::RemoteVertex(vertex)) => Some(vertex.shard_id),
        Some(PlanBinding::Carried(element)) => Some(
            element
                .vertex()
                .ok_or(PlanQueryError::UnsupportedOp(
                    "a write across shards cannot write an edge another shard carried",
                ))?
                .shard_id,
        ),
        Some(_) => Some(own),
        None => None,
    })
}

/// The vertex `binding` names, by its id across shards.
fn vertex_of(
    store: &GraphStore,
    binding: Option<&PlanBinding>,
    own: ShardId,
) -> Option<GlobalVertexId> {
    match binding? {
        PlanBinding::Vertex(vertex) => store
            .global_vertex_id(*vertex)
            .filter(|global| global.shard_id == own),
        PlanBinding::RemoteVertex(vertex) => Some(*vertex),
        PlanBinding::Carried(element) => element.vertex(),
        _ => None,
    }
}
