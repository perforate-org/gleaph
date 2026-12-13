//! Following reads whose walk crossed to other shards (ADR 0162).
//!
//! A Graph shard returns, beside its own rows, the rows whose walk reached a vertex of another
//! shard. The Router sends each batch to the shard it names with the same plan, which runs the
//! rest of it there, and merges what comes back as it merges any shard's reply. A shard resumes
//! each row past the point it stopped at - a later op, or the same variable-length expand with a
//! longer path that repeats no vertex (ADR 0163) - so the least point a round's rows stand at
//! rises every round, and the rounds end with the plan and the graph.
//!
//! A shortest-path search that crosses shards (ADR 0164) returns every path it finds as a
//! candidate. The Router holds candidates until nothing else is left to run, then keeps, for each
//! search and destination, the shortest (all of them for `ALL SHORTEST`) and sends those on. It
//! also drops a search that reaches a vertex no sooner than another reached it.

use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::plan_exec::{ExecutePlanArgs, ExecutePlanResult, GqlExecutionMode};
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use gleaph_graph_kernel::federation::{GlobalVertexId, ShardId};
use gleaph_graph_kernel::walk_wire::{
    WalkExitV1, WalkResumeV1, WalkRowV1, WalkRowsV1, WalkTrailV1, decode_walk_exits,
    encode_walk_rows,
};
use leaph_gql_planner::plan::{PlanOp, ShortestMode};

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
    /// The plan every call runs, to read a shortest path's mode from.
    pub ops: &'a [PlanOp],
}

/// Whether a shortest-path search keeps every path as short as the shortest, or one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ties {
    One,
    All,
}

impl Ties {
    fn of(ops: &[PlanOp], op: u32) -> Self {
        match usize::try_from(op).ok().and_then(|op| ops.get(op)) {
            Some(PlanOp::ShortestPath {
                mode: ShortestMode::AllShortest,
                ..
            }) => Self::All,
            _ => Self::One,
        }
    }

    /// Whether a path of `cost` still counts beside the best so far.
    fn keeps(self, cost: &Cost, best: &Cost) -> bool {
        match self {
            Self::One => cost < best,
            Self::All => cost <= best,
        }
    }
}

/// A path's cost as the shard computed it: a GQL number, ordered by exact value.
#[derive(Clone, Debug)]
struct Cost(leaph_gql::Value);

impl Cost {
    fn decode(bytes: &[u8]) -> Result<Self, RouterError> {
        let value = leaph_gql::Value::from_binary_bytes(bytes)
            .map_err(|error| RouterError::InvalidArgument(format!("walk cost: {error}")))?;
        leaph_gql::numeric_order::compare_normalized_numeric(&value, &value)
            .map(|_| Self(value))
            .ok_or_else(|| RouterError::InvalidArgument("walk cost is not a number".into()))
    }

    /// What a search row has paid so far: its trail's cost, or its hops for a hop count.
    fn of_trail(trail: &WalkTrailV1) -> Result<Self, RouterError> {
        match trail.cost.as_deref() {
            Some(bytes) => Self::decode(bytes),
            None => Ok(Self(leaph_gql::Value::Uint64(
                u64::try_from(trail.vertices.len()).unwrap_or(u64::MAX),
            ))),
        }
    }
}

impl PartialEq for Cost {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Cost {}

impl PartialOrd for Cost {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Cost {
    fn cmp(&self, other: &Self) -> Ordering {
        // Both sides are numbers: `decode` admits nothing else.
        leaph_gql::numeric_order::compare_normalized_numeric(&self.0, &other.0)
            .unwrap_or(Ordering::Equal)
    }
}

/// The shortest-path candidates the Router holds until every search has ended.
#[derive(Default)]
struct Candidates {
    held: Vec<(ShardId, u32, WalkRowV1)>,
    /// The fewest hops a search reached each vertex in: `(op, origin, vertex)`.
    reached: HashMap<(u32, Vec<u8>, GlobalVertexId), Cost>,
}

impl Candidates {
    /// Hold the candidates among `exits`, drop the searches that reach a vertex too late, and
    /// return the rest to run.
    fn sort(
        &mut self,
        ops: &[PlanOp],
        exits: Vec<WalkExitV1>,
    ) -> Result<Vec<WalkExitV1>, RouterError> {
        let mut run = Vec::with_capacity(exits.len());
        for mut exit in exits {
            match exit.rows.resume {
                WalkResumeV1::Candidate(op) => {
                    let shard = exit.shard_id;
                    self.held
                        .extend(exit.rows.rows.into_iter().map(|row| (shard, op, row)));
                }
                WalkResumeV1::Searching(op) => {
                    let ties = Ties::of(ops, op);
                    let mut kept = Vec::with_capacity(exit.rows.rows.len());
                    for row in exit.rows.rows {
                        if let Some(trail) = row.trail.as_ref()
                            && let Some(origin) = trail.origin.clone()
                        {
                            let cost = Cost::of_trail(trail)?;
                            let key = (op, origin, trail.arrival);
                            if self
                                .reached
                                .get(&key)
                                .is_some_and(|best| !ties.keeps(&cost, best))
                            {
                                continue;
                            }
                            self.reached.insert(key, cost);
                        }
                        kept.push(row);
                    }
                    exit.rows.rows = kept;
                    if !exit.rows.rows.is_empty() {
                        run.push(exit);
                    }
                }
                WalkResumeV1::Before(_)
                | WalkResumeV1::FinishingHop(_)
                | WalkResumeV1::Extending(_) => run.push(exit),
            }
        }
        Ok(run)
    }

    /// The shortest candidates of each search and destination, to run from the op after the
    /// search on the shard that found them.
    fn settle(&mut self, ops: &[PlanOp]) -> Result<Vec<WalkExitV1>, RouterError> {
        let mut best: HashMap<(u32, Vec<u8>, GlobalVertexId), Cost> = HashMap::new();
        for (_, op, row) in &self.held {
            if let Some(candidate) = row.candidate.as_ref() {
                let key = (*op, candidate.origin.clone(), candidate.dst);
                let cost = Cost::decode(&candidate.cost)?;
                if best.get(&key).is_none_or(|least| cost < *least) {
                    best.insert(key, cost);
                }
            }
        }
        let mut taken: HashSet<(u32, Vec<u8>, GlobalVertexId)> = HashSet::new();
        let mut kept: BTreeMap<(ShardId, u32), Vec<WalkRowV1>> = BTreeMap::new();
        for (shard, op, mut row) in self.held.drain(..) {
            let Some(candidate) = row.candidate.take() else {
                continue;
            };
            let key = (op, candidate.origin, candidate.dst);
            let cost = Cost::decode(&candidate.cost)?;
            if best.get(&key) != Some(&cost) {
                continue;
            }
            if Ties::of(ops, op) == Ties::One && !taken.insert(key) {
                continue;
            }
            kept.entry((shard, op)).or_default().push(row);
        }
        Ok(kept
            .into_iter()
            .map(|((shard_id, op), rows)| WalkExitV1 {
                shard_id,
                rows: WalkRowsV1 {
                    resume: WalkResumeV1::Before(op.saturating_add(1)),
                    rows,
                },
            })
            .collect())
    }
}

/// How far down the plan a batch of rows stands: the op it resumes at, whether it resumes
/// before that op or within it, and the shortest path it carries.
fn progress(exit: &WalkExitV1) -> (u32, u8, usize) {
    let (op, within) = match exit.rows.resume {
        WalkResumeV1::Before(op) => (op, 0),
        WalkResumeV1::FinishingHop(op)
        | WalkResumeV1::Extending(op)
        | WalkResumeV1::Searching(op)
        | WalkResumeV1::Candidate(op) => (op, 1),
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
    let mut candidates = Candidates::default();
    loop {
        exits = candidates.sort(follow.ops, exits)?;
        if exits.is_empty() {
            exits = candidates.settle(follow.ops)?;
            if exits.is_empty() {
                break;
            }
        }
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

#[cfg(test)]
mod tests {
    use gleaph_graph_kernel::federation::LocalVertexId;
    use gleaph_graph_kernel::walk_wire::{WalkCandidateV1, WalkTrailV1};

    use super::*;

    fn vertex(shard: u32, local: u32) -> GlobalVertexId {
        GlobalVertexId::new(ShardId::new(shard), LocalVertexId::new(local))
    }

    fn bytes(cost: u64) -> Vec<u8> {
        leaph_gql::Value::Uint64(cost)
            .to_binary_bytes()
            .expect("cost bytes")
    }

    fn candidate(origin: u8, dst: GlobalVertexId, cost: u64) -> WalkRowV1 {
        WalkRowV1 {
            variables: Vec::new(),
            trail: None,
            candidate: Some(WalkCandidateV1 {
                origin: vec![origin],
                dst,
                cost: bytes(cost),
            }),
        }
    }

    fn searching(origin: u8, arrival: GlobalVertexId, hops: u32) -> WalkRowV1 {
        WalkRowV1 {
            variables: Vec::new(),
            trail: Some(WalkTrailV1 {
                arrival,
                vertices: (0..hops).map(|local| vertex(9, local)).collect(),
                vertex_values: None,
                edges: None,
                hop_aux: None,
                path: None,
                origin: Some(vec![origin]),
                cost: None,
            }),
            candidate: None,
        }
    }

    fn exit(shard: u32, resume: WalkResumeV1, rows: Vec<WalkRowV1>) -> WalkExitV1 {
        WalkExitV1 {
            shard_id: ShardId::new(shard),
            rows: WalkRowsV1 { resume, rows },
        }
    }

    #[test]
    fn candidates_wait_and_the_shortest_per_search_and_destination_go_on() {
        let mut candidates = Candidates::default();
        let dst = vertex(1, 4);
        let run = candidates
            .sort(
                &[],
                vec![
                    exit(0, WalkResumeV1::Candidate(3), vec![candidate(7, dst, 3)]),
                    exit(
                        1,
                        WalkResumeV1::Candidate(3),
                        vec![candidate(7, dst, 2), candidate(8, dst, 5)],
                    ),
                ],
            )
            .expect("sort");
        assert!(run.is_empty(), "candidates wait for every search to end");
        let settled = candidates.settle(&[]).expect("settle");
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].shard_id, ShardId::new(1));
        assert_eq!(settled[0].rows.resume, WalkResumeV1::Before(4));
        assert_eq!(
            settled[0].rows.rows.len(),
            2,
            "one per search: origins 7 and 8"
        );
        assert!(
            settled[0]
                .rows
                .rows
                .iter()
                .all(|row| row.candidate.is_none())
        );
        assert!(
            candidates.settle(&[]).expect("settle").is_empty(),
            "settled candidates are gone"
        );
    }

    #[test]
    fn a_search_that_reaches_a_vertex_no_sooner_is_dropped() {
        let mut candidates = Candidates::default();
        let at = vertex(1, 2);
        let first = candidates
            .sort(
                &[],
                vec![exit(
                    1,
                    WalkResumeV1::Searching(2),
                    vec![searching(7, at, 2)],
                )],
            )
            .expect("sort");
        assert_eq!(first.len(), 1);
        let later = candidates
            .sort(
                &[],
                vec![exit(
                    1,
                    WalkResumeV1::Searching(2),
                    vec![
                        searching(7, at, 2),
                        searching(7, at, 1),
                        searching(8, at, 4),
                    ],
                )],
            )
            .expect("sort");
        let kept: Vec<usize> = later[0]
            .rows
            .rows
            .iter()
            .map(|row| row.trail.as_ref().map_or(0, |trail| trail.vertices.len()))
            .collect();
        assert_eq!(
            kept,
            vec![1, 4],
            "as late as before is dropped for ANY SHORTEST"
        );
    }

    #[test]
    fn all_shortest_keeps_paths_as_short_as_the_best() {
        let cost = |bytes: Vec<u8>| Cost::decode(&bytes).expect("cost");
        let two = cost(bytes(2));
        let two_point_zero = cost(
            leaph_gql::Value::Float64(2.0)
                .to_binary_bytes()
                .expect("f64"),
        );
        assert!(
            Ties::All.keeps(&two_point_zero, &two),
            "costs compare by value across types"
        );
        assert!(!Ties::One.keeps(&two, &two));
        assert!(!Ties::All.keeps(&cost(bytes(3)), &two));
        assert!(
            Cost::decode(
                &leaph_gql::Value::Text("x".into())
                    .to_binary_bytes()
                    .expect("text")
            )
            .is_err()
        );
    }
}
