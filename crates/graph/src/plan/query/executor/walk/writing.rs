//! A write whose read prefix walks across shards (ADR 0168).
//!
//! Nothing is written while the prefix walks. Each row that finishes the prefix leaves for the
//! shard that holds every element its write changes, and the Router sends each shard its rows
//! once every walk of the prefix has ended.

use std::collections::BTreeMap;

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
/// leaving for the shard that holds the elements it writes.
///
/// # Errors
///
/// Returns [`PlanQueryError::UnsupportedOp`] for a row that writes elements of more than one
/// shard, or an edge another shard carried here.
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
    rows.into_iter()
        .map(|row| {
            let shard = writer(store, &row, tail, own)?;
            carry_out(&ctx, shard, WalkResumeV1::Writing(at), &row, None)
        })
        .collect()
}

/// The shard that holds every element `row`'s write changes: this one when it changes none of
/// another's. An inserted edge counts as its home copy's shard, which pins the mirror for the
/// other (ADR 0161).
fn writer(
    store: &GraphStore,
    row: &PlanRow,
    tail: &[PlanOp],
    own: ShardId,
) -> Result<ShardId, PlanQueryError> {
    let mut writer = None;
    let mut writes = |shard: ShardId| match writer {
        Some(earlier) if earlier != shard => Err(PlanQueryError::UnsupportedOp(
            "a row of a write across shards writes elements of more than one shard",
        )),
        _ => {
            writer = Some(shard);
            Ok(())
        }
    };
    for op in tail {
        match op {
            PlanOp::InsertEdge {
                src,
                dst,
                direction,
                ..
            } => {
                let (Some(src), Some(dst)) = (
                    vertex_of(store, row.get(src.as_ref()), own),
                    vertex_of(store, row.get(dst.as_ref()), own),
                ) else {
                    continue;
                };
                let home = match direction {
                    EdgeDirection::PointingLeft => dst,
                    EdgeDirection::Undirected => src.max(dst),
                    _ => src,
                };
                writes(home.shard_id)?;
            }
            PlanOp::SetProperties { items } => {
                for item in items {
                    let (SetPlanItem::Property { variable, .. }
                    | SetPlanItem::AllProperties { variable, .. }
                    | SetPlanItem::Label { variable, .. }) = item;
                    if let Some(shard) = shard_of(row.get(variable.as_ref()), own)? {
                        writes(shard)?;
                    }
                }
            }
            PlanOp::RemoveProperties { items } => {
                for item in items {
                    let (RemovePlanItem::Property { variable, .. }
                    | RemovePlanItem::Label { variable, .. }) = item;
                    if let Some(shard) = shard_of(row.get(variable.as_ref()), own)? {
                        writes(shard)?;
                    }
                }
            }
            PlanOp::DeleteVertex { variable }
            | PlanOp::DetachDeleteVertex { variable }
            | PlanOp::DeleteEdge { variable } => {
                if let Some(shard) = shard_of(row.get(variable.as_ref()), own)? {
                    writes(shard)?;
                }
            }
            _ => {}
        }
    }
    Ok(writer.unwrap_or(own))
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
