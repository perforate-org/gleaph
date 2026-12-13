//! A write whose read prefix walks across shards (ADR 0168).
//!
//! Nothing is written while the prefix walks. Each row that finishes the prefix leaves for the
//! shard that holds every element its write changes, and the Router sends each shard its rows
//! once every walk of the prefix has ended.

use std::collections::BTreeMap;

use gleaph_graph_kernel::federation::ShardId;
use gleaph_graph_kernel::walk_wire::WalkResumeV1;
use leaph_gql::Value;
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
    let written = written_variables(tail);
    rows.into_iter()
        .map(|row| {
            let shard = writer(&row, &written, own)?;
            carry_out(&ctx, shard, WalkResumeV1::Writing(at), &row, None)
        })
        .collect()
}

/// The variables whose elements `tail` changes: those it sets, removes or deletes, and the
/// endpoints of the edges it inserts.
fn written_variables(tail: &[PlanOp]) -> Vec<&str> {
    let mut written = Vec::new();
    for op in tail {
        match op {
            PlanOp::InsertEdge { src, dst, .. } => {
                written.push(src.as_ref());
                written.push(dst.as_ref());
            }
            PlanOp::SetProperties { items } => {
                written.extend(items.iter().map(|item| match item {
                    SetPlanItem::Property { variable, .. }
                    | SetPlanItem::AllProperties { variable, .. }
                    | SetPlanItem::Label { variable, .. } => variable.as_ref(),
                }));
            }
            PlanOp::RemoveProperties { items } => {
                written.extend(items.iter().map(|item| match item {
                    RemovePlanItem::Property { variable, .. }
                    | RemovePlanItem::Label { variable, .. } => variable.as_ref(),
                }));
            }
            PlanOp::DeleteVertex { variable }
            | PlanOp::DetachDeleteVertex { variable }
            | PlanOp::DeleteEdge { variable } => written.push(variable.as_ref()),
            _ => {}
        }
    }
    written
}

/// The shard that holds every element `row` writes: this one when it writes none of another's.
fn writer(row: &PlanRow, written: &[&str], own: ShardId) -> Result<ShardId, PlanQueryError> {
    let mut writer = None;
    for variable in written {
        let shard = match row.get(variable) {
            Some(PlanBinding::RemoteVertex(vertex)) => vertex.shard_id,
            Some(PlanBinding::Carried(element)) => {
                element
                    .vertex()
                    .ok_or(PlanQueryError::UnsupportedOp(
                        "a write across shards cannot write an edge another shard carried",
                    ))?
                    .shard_id
            }
            Some(_) => own,
            None => continue,
        };
        match writer {
            Some(earlier) if earlier != shard => {
                return Err(PlanQueryError::UnsupportedOp(
                    "a row of a write across shards writes elements of more than one shard",
                ));
            }
            _ => writer = Some(shard),
        }
    }
    Ok(writer.unwrap_or(own))
}
