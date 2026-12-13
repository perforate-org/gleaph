//! Following reads whose walk crossed to other shards (ADR 0162).
//!
//! A Graph shard returns, beside its own rows, the rows whose walk reached a vertex of another
//! shard. The Router sends each batch to the shard it names with the same plan, which runs the
//! rest of it there, and merges what comes back as it merges any shard's reply. A shard resumes
//! each row past the point it stopped at - a later op, or the same variable-length expand with a
//! longer path that repeats no vertex (ADR 0163) - so the least point a round's rows stand at
//! rises every round, and the rounds end with the plan and the graph.

use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::plan_exec::{ExecutePlanArgs, ExecutePlanResult, GqlExecutionMode};
use gleaph_graph_kernel::walk_wire::{
    WalkExitV1, WalkResumeV1, decode_walk_exits, encode_walk_rows,
};

use super::{FederatedMergeMode, ShardDispatch, merge_execute_plan_result};
use crate::facade::store::RouterStore;
use crate::graph_client::execute_plan_on_graph;
use crate::state::RouterError;

/// The walk exits a shard's reply carries, taken out of it.
///
/// # Errors
///
/// Returns [`RouterError::InvalidArgument`] when the exits do not decode.
pub fn take_walk_exits(result: &mut ExecutePlanResult) -> Result<Vec<WalkExitV1>, RouterError> {
    result
        .walk_exits_blob
        .take()
        .map_or(Ok(Vec::new()), |blob| {
            decode_walk_exits(&blob).map_err(RouterError::InvalidArgument)
        })
}

/// What a plan run across shards needs to follow its exits.
pub struct WalkFollow<'a, F> {
    pub store: &'a RouterStore,
    pub graph_id: GraphId,
    /// The arguments of one call of the plan to a shard.
    pub build_args: &'a F,
    pub merge_mode: &'a FederatedMergeMode,
    pub mode: GqlExecutionMode,
}

/// How far down the plan a batch of rows stands: the op it resumes at, whether it resumes
/// before that op or within it, and the shortest path it carries.
fn progress(exit: &WalkExitV1) -> (u32, u8, usize) {
    let (op, within) = match exit.rows.resume {
        WalkResumeV1::Before(op) => (op, 0),
        WalkResumeV1::FinishingHop(op) | WalkResumeV1::Extending(op) => (op, 1),
    };
    let path = exit
        .rows
        .rows
        .iter()
        .filter_map(|row| row.trail.as_ref().map(|trail| trail.vertices.len()))
        .min()
        .unwrap_or(0);
    (op, within, path)
}

/// Run the rest of the plan for every exit, and for the exits those runs return, merging each
/// reply into `merged`.
///
/// # Errors
///
/// Returns [`RouterError::ShardNotRegistered`] for an exit to an unknown shard,
/// [`RouterError::InvalidArgument`] for a failed shard call or a reply that does not decode, and
/// [`RouterError::Conflict`] for a round whose rows stand no further down the plan than the last
/// round's.
pub async fn follow_walk_exits<F>(
    follow: WalkFollow<'_, F>,
    mut exits: Vec<WalkExitV1>,
    merged: &mut ExecutePlanResult,
) -> Result<(), RouterError>
where
    F: Fn(&ShardDispatch) -> ExecutePlanArgs,
{
    let mut floor = None;
    while !exits.is_empty() {
        let lowest = exits.iter().map(progress).min();
        if floor.is_some() && lowest <= floor {
            return Err(RouterError::Conflict(
                "a walk across shards made no progress down its plan".into(),
            ));
        }
        floor = lowest;
        let mut calls = Vec::with_capacity(exits.len());
        for exit in exits.drain(..) {
            let shard = follow.store.resolve_shard(follow.graph_id, exit.shard_id)?;
            let mut args = (follow.build_args)(&ShardDispatch {
                shard_id: exit.shard_id,
                graph_canister: shard.graph_canister,
                seed_bindings_blob: None,
                resolved_search_blob: None,
            });
            args.walk_resume_blob =
                Some(encode_walk_rows(&exit.rows).map_err(RouterError::InvalidArgument)?);
            calls.push(execute_plan_on_graph(shard.graph_canister, args));
        }
        for reply in futures::future::join_all(calls).await {
            let mut result = reply.map_err(RouterError::InvalidArgument)?;
            exits.extend(take_walk_exits(&mut result)?);
            merge_execute_plan_result(
                merged,
                result,
                follow.merge_mode.clone(),
                follow.mode.reply_execution(),
            )?;
        }
    }
    Ok(())
}
