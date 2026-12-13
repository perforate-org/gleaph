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
    WalkCandidateV1, WalkExitV1, WalkJoinV1, WalkResumeV1, WalkRowV1, WalkRowsV1, WalkTrailV1,
    decode_walk_exits, encode_walk_rows,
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

/// Rows that finished a write's read prefix (ADR 0168), by the shard that writes them, with the
/// op the prefix ends before.
#[derive(Debug, Default)]
pub struct Writes(BTreeMap<ShardId, (u32, Vec<WalkRowV1>)>);

impl Writes {
    /// Whether no row is left to write.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// One dispatch per shard that writes rows, seeded with them.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::ShardNotRegistered`] for an unknown shard and
    /// [`RouterError::InvalidArgument`] when the rows do not encode.
    pub fn into_dispatches(
        self,
        store: &RouterStore,
        graph_id: GraphId,
    ) -> Result<Vec<ShardDispatch>, RouterError> {
        self.0
            .into_iter()
            .map(|(shard_id, (at, rows))| {
                let shard = store.resolve_shard(graph_id, shard_id)?;
                let rows = encode_walk_rows(&WalkRowsV1 {
                    resume: WalkResumeV1::Writing(at),
                    rows,
                    within: None,
                })
                .map_err(RouterError::InvalidArgument)?;
                Ok(ShardDispatch {
                    shard_id,
                    graph_canister: shard.graph_canister,
                    seed_bindings_blob: Some(gleaph_graph_kernel::seed_wire::encode_seed_bindings(
                        &gleaph_graph_kernel::plan_exec::SeedBindingsWire::Walked(rows),
                    )),
                    resolved_search_blob: None,
                })
            })
            .collect()
    }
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

/// How a shortest-path search across shards chooses among the paths to a vertex or destination
/// (ADR 0164): the same choice each shard makes on its own.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Rule {
    /// Paths a destination keeps: one for `ANY SHORTEST`, `k` for `SHORTEST k`, and for
    /// `ALL SHORTEST` one plus every path as cheap.
    need: usize,
    ties: Ties,
    rows: Rows,
    /// Whether a path stands in for another by cost alone, or also needs the hop bounds and no
    /// vertex the other lacks (`k` shortest, or a lower bound above one hop).
    reach: Reach,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ties {
    One,
    All,
}

/// What the kept paths of one search and destination become.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Rows {
    /// A row each.
    Each,
    /// One row together (`SHORTEST k GROUP`).
    Gathered,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reach {
    Cost,
    Dominance { min: u64 },
}

impl Rule {
    fn of(ops: &[PlanOp], op: u32) -> Self {
        let least = Self {
            need: 1,
            ties: Ties::One,
            rows: Rows::Each,
            reach: Reach::Cost,
        };
        let Some(PlanOp::ShortestPath { mode, var_len, .. }) =
            usize::try_from(op).ok().and_then(|op| ops.get(op))
        else {
            return least;
        };
        let min = var_len.map_or(1, |bounds| bounds.min);
        let reach = if min <= 1 && mode.shortest_k_limit().is_none() {
            Reach::Cost
        } else {
            Reach::Dominance { min }
        };
        let (need, ties) = match mode {
            ShortestMode::AllShortest => (1, Ties::All),
            ShortestMode::ShortestK(k) | ShortestMode::ShortestKGroup(k) => {
                (usize::try_from(*k).unwrap_or(usize::MAX), Ties::One)
            }
            ShortestMode::AnyShortest => (1, Ties::One),
        };
        let rows = if matches!(mode, ShortestMode::ShortestKGroup(_)) {
            Rows::Gathered
        } else {
            Rows::Each
        };
        Self {
            need,
            ties,
            rows,
            reach,
        }
    }

    /// Whether `cover` can stand in for `path` on every way `path` could go on.
    fn covers(self, cover: &Arrival, path: &Arrival) -> bool {
        let cheap = match self.ties {
            Ties::One => cover.cost <= path.cost,
            Ties::All => cover.cost < path.cost,
        };
        cheap
            && match self.reach {
                Reach::Cost => true,
                Reach::Dominance { min } => {
                    (cover.hops == path.hops || (min <= cover.hops && cover.hops <= path.hops))
                        && cover.vertices.is_subset(&path.vertices)
                }
            }
    }

    /// Whether the paths already gone on make `path` needless.
    fn dominated(self, kept: &[Arrival], path: &Arrival) -> bool {
        kept.iter()
            .filter(|cover| self.covers(cover, path))
            .take(self.need)
            .count()
            >= self.need
    }
}

/// A path that went on from a vertex, as the Router compares it.
#[derive(Debug)]
struct Arrival {
    cost: Cost,
    hops: u64,
    vertices: HashSet<GlobalVertexId>,
}

impl Arrival {
    fn of(trail: &WalkTrailV1, rule: Rule) -> Result<Self, RouterError> {
        Ok(Self {
            cost: Cost::of_trail(trail)?,
            hops: u64::try_from(trail.vertices.len()).unwrap_or(u64::MAX),
            vertices: match rule.reach {
                Reach::Cost => HashSet::new(),
                Reach::Dominance { .. } => trail.vertices.iter().copied().collect(),
            },
        })
    }
}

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

/// Shortest-path candidates held until every search has ended, and the paths each search
/// already sent on from each vertex.
#[derive(Default)]
struct Candidates {
    held: Vec<(ShardId, u32, WalkRowV1)>,
    reached: HashMap<(u32, Vec<u8>, GlobalVertexId), Vec<Arrival>>,
    /// Null-padded rows of `OPTIONAL MATCH` whose patterns went on to other shards (ADR 0167).
    pads: Vec<(ShardId, u32, WalkRowV1)>,
    /// The `(op, origin)` of every optional match some shard matched.
    matched: HashSet<(u32, Vec<u8>)>,
    /// Rows that finished a write's read prefix, by the shard that writes them (ADR 0168).
    writes: Writes,
}

impl Candidates {
    /// Holds candidates, drops searching rows the paths already sent on make needless, and returns
    /// what runs next.
    fn sort(
        &mut self,
        ops: &[PlanOp],
        exits: Vec<WalkExitV1>,
    ) -> Result<Vec<WalkExitV1>, RouterError> {
        let mut run = Vec::with_capacity(exits.len());
        for mut exit in exits {
            match exit.rows.resume {
                WalkResumeV1::Writing(op) => {
                    let (at, rows) = self
                        .writes
                        .0
                        .entry(exit.shard_id)
                        .or_insert_with(|| (op, Vec::new()));
                    if *at != op {
                        return Err(RouterError::Conflict(
                            "a write's read prefix ends at one op on every shard".into(),
                        ));
                    }
                    rows.extend(exit.rows.rows);
                }
                WalkResumeV1::Padding(op) => {
                    let shard = exit.shard_id;
                    self.pads
                        .extend(exit.rows.rows.into_iter().map(|row| (shard, op, row)));
                }
                WalkResumeV1::Matched(op) => {
                    self.matched.extend(
                        exit.rows
                            .rows
                            .into_iter()
                            .filter_map(|row| row.optional_origin.map(|origin| (op, origin))),
                    );
                }
                WalkResumeV1::Candidate(op) => {
                    let shard = exit.shard_id;
                    self.held
                        .extend(exit.rows.rows.into_iter().map(|row| (shard, op, row)));
                }
                WalkResumeV1::Searching(op) => {
                    let rule = Rule::of(ops, op);
                    let mut rows = Vec::with_capacity(exit.rows.rows.len());
                    for row in exit.rows.rows {
                        let arrival = row
                            .trail
                            .as_ref()
                            .map(|trail| Arrival::of(trail, rule))
                            .transpose()?;
                        rows.push((arrival, row));
                    }
                    // Cheapest first, so a path is weighed against every cheaper one.
                    rows.sort_by(|left, right| match (&left.0, &right.0) {
                        (Some(left), Some(right)) => left.cost.cmp(&right.cost),
                        _ => Ordering::Equal,
                    });
                    let mut kept = Vec::with_capacity(rows.len());
                    for (arrival, row) in rows {
                        if let (Some(arrival), Some(trail)) = (arrival, row.trail.as_ref())
                            && let Some(origin) = trail.origin.clone()
                        {
                            let gone = self.reached.entry((op, origin, trail.arrival)).or_default();
                            if rule.dominated(gone, &arrival) {
                                continue;
                            }
                            gone.push(arrival);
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
                | WalkResumeV1::Extending(_)
                | WalkResumeV1::Grouping(_)
                | WalkResumeV1::Joining(_)
                | WalkResumeV1::Spread(_) => run.push(exit),
            }
        }
        Ok(run)
    }

    /// Once nothing else runs: for each search and destination, the cheapest candidates its rule
    /// keeps, sent on from the op after the search to the shard that found each; for
    /// `SHORTEST k GROUP`, all of them together to the shard that found the cheapest, to gather
    /// into one row.
    fn settle(&mut self, ops: &[PlanOp]) -> Result<Vec<WalkExitV1>, RouterError> {
        let mut held = Vec::with_capacity(self.held.len());
        for (shard, op, mut row) in self.held.drain(..) {
            let Some(candidate) = row.candidate.take() else {
                continue;
            };
            let cost = Cost::decode(&candidate.cost)?;
            held.push((cost, (op, candidate.origin, candidate.dst), shard, row));
        }
        held.sort_by(|left, right| left.0.cmp(&right.0));
        let mut taken: HashMap<(u32, Vec<u8>, GlobalVertexId), (usize, Cost, ShardId)> =
            HashMap::new();
        let mut kept: BTreeMap<(ShardId, WalkResumeV1), Vec<WalkRowV1>> = BTreeMap::new();
        // A padded row goes on only when no shard matched its optional match.
        for (shard, op, mut row) in self.pads.drain(..) {
            let Some(origin) = row.optional_origin.take() else {
                continue;
            };
            if !self.matched.contains(&(op, origin)) {
                kept.entry((shard, WalkResumeV1::Before(op.saturating_add(1))))
                    .or_default()
                    .push(row);
            }
        }
        self.matched.clear();
        let mut groups: BTreeMap<(ShardId, u32), Vec<Vec<WalkRowV1>>> = BTreeMap::new();
        let mut group_of: HashMap<(u32, Vec<u8>, GlobalVertexId), (ShardId, usize)> =
            HashMap::new();
        for (cost, key, shard, mut row) in held {
            let op = key.0;
            let rule = Rule::of(ops, op);
            let (count, least, first) = taken
                .entry(key.clone())
                .or_insert_with(|| (0, cost.clone(), shard));
            let keeps = match rule.ties {
                Ties::One => *count < rule.need,
                Ties::All => *least == cost,
            };
            if !keeps {
                continue;
            }
            *count += 1;
            if rule.rows == Rows::Gathered {
                let (_, origin, dst) = key.clone();
                row.candidate = Some(WalkCandidateV1 {
                    origin,
                    dst,
                    cost: Vec::new(),
                });
                let first = *first;
                let (shard, at) = *group_of.entry(key).or_insert_with(|| {
                    let list = groups.entry((first, op)).or_default();
                    list.push(Vec::new());
                    (first, list.len() - 1)
                });
                if let Some(group) = groups
                    .get_mut(&(shard, op))
                    .and_then(|list| list.get_mut(at))
                {
                    group.push(row);
                }
                continue;
            }
            kept.entry((shard, WalkResumeV1::Before(op.saturating_add(1))))
                .or_default()
                .push(row);
        }
        for ((shard, op), list) in groups {
            kept.entry((shard, WalkResumeV1::Grouping(op)))
                .or_default()
                .extend(list.into_iter().flatten());
        }
        Ok(kept
            .into_iter()
            .map(|((shard_id, resume), rows)| WalkExitV1 {
                shard_id,
                rows: WalkRowsV1 {
                    resume,
                    rows,
                    within: None,
                },
            })
            .collect())
    }
}

/// How far down the plan a batch of rows stands: the op it resumes at, whether it resumes
/// before that op or within it, and the shortest path it carries.
/// Rows a shard spread for every other live shard of the graph to meet (ADR 0166), one exit for
/// each of those shards.
fn spread(
    store: &RouterStore,
    graph_id: GraphId,
    exits: Vec<WalkExitV1>,
) -> Result<Vec<WalkExitV1>, RouterError> {
    if !exits
        .iter()
        .any(|exit| matches!(exit.rows.resume, WalkResumeV1::Spread(_)))
    {
        return Ok(exits);
    }
    let shards: Vec<ShardId> = store
        .list_live_shards_for_graph_id(graph_id)?
        .into_iter()
        .map(|shard| shard.shard_id)
        .collect();
    Ok(spread_to(&shards, exits))
}

fn spread_to(shards: &[ShardId], exits: Vec<WalkExitV1>) -> Vec<WalkExitV1> {
    let mut out = Vec::with_capacity(exits.len());
    for exit in exits {
        let WalkResumeV1::Spread(join) = exit.rows.resume else {
            out.push(exit);
            continue;
        };
        for &shard_id in shards.iter().filter(|&&shard| shard != exit.shard_id) {
            out.push(WalkExitV1 {
                shard_id,
                rows: WalkRowsV1 {
                    resume: WalkResumeV1::Joining(join),
                    rows: exit.rows.rows.clone(),
                    within: None,
                },
            });
        }
    }
    out
}

fn progress(exit: &WalkExitV1) -> (u32, u8, u32, u8, usize) {
    let (op, within) = match exit.rows.resume {
        WalkResumeV1::Before(op) => (op, 0),
        // Gathering finishes the search's op, after every path it held.
        WalkResumeV1::Grouping(op) => (op, 2),
        WalkResumeV1::FinishingHop(op)
        | WalkResumeV1::Joining(WalkJoinV1 { op, .. })
        | WalkResumeV1::Spread(WalkJoinV1 { op, .. })
        | WalkResumeV1::Extending(op)
        | WalkResumeV1::Searching(op)
        | WalkResumeV1::Candidate(op)
        | WalkResumeV1::Padding(op)
        | WalkResumeV1::Matched(op)
        | WalkResumeV1::Writing(op) => (op, 1),
    };
    let path = exit
        .rows
        .rows
        .iter()
        .filter_map(|row| row.trail.as_ref().map(|trail| trail.vertices.len()))
        .min()
        .unwrap_or(0);
    // Inside an optional match's pattern the rows are within that op, at an op of its sub-plan.
    match exit.rows.within {
        Some(optional) => (optional, 1, op, within, path),
        None => (op, within, 0, 0, path),
    }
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
) -> Result<Writes, RouterError>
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
            // Settled rows go on from where they were held, which rows that ran on meanwhile may
            // have passed: the held op only ever lies further down the plan than the last settle.
            floor = None;
        }
        exits = spread(follow.store, follow.graph_id, exits)?;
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
    Ok(candidates.writes)
}

/// Walk a write's read prefix from `dispatches` with nothing written (ADR 0168), following every
/// exit: the rows each shard writes. `follow.build_args` asks each shard for
/// [`gleaph_graph_kernel::walk_wire::WalkPurposeV1::ReadBeforeWrite`].
///
/// # Errors
///
/// As [`follow_walk_exits`].
pub async fn walk_before_write<F>(
    follow: WalkFollow<'_, F>,
    dispatches: &[ShardDispatch],
) -> Result<Writes, RouterError>
where
    F: Fn(&ShardDispatch) -> ExecutePlanArgs,
{
    let calls = dispatches.iter().map(|dispatch| {
        execute_plan_on_graph(dispatch.graph_canister, (follow.build_args)(dispatch))
    });
    let mut exits = Vec::new();
    // A write's read prefix returns no rows of its own: only where its rows go.
    let mut read = ExecutePlanResult {
        row_count: 0,
        rows_blob: None,
        hot_forward_vertices: Default::default(),
        search_chain_receipt: None,
        next_page: None,
        walk_exits_blob: None,
    };
    for reply in futures::future::join_all(calls).await {
        let mut result = reply.map_err(RouterError::InvalidArgument)?;
        exits.extend(take_walk_exits(&mut result)?);
        merge_execute_plan_result(
            &mut read,
            result,
            follow.merge_mode.clone(),
            follow.mode.reply_execution(),
        )?;
    }
    follow_walk_exits(follow, exits, &mut read).await
}

#[cfg(test)]
mod tests {
    use gleaph_graph_kernel::federation::LocalVertexId;
    use gleaph_graph_kernel::walk_wire::WalkTrailV1;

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
            optional_origin: None,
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
            optional_origin: None,
        }
    }

    fn exit(shard: u32, resume: WalkResumeV1, rows: Vec<WalkRowV1>) -> WalkExitV1 {
        WalkExitV1 {
            shard_id: ShardId::new(shard),
            rows: WalkRowsV1 {
                resume,
                rows,
                within: None,
            },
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
        let arrival = |cost: Cost| Arrival {
            cost,
            hops: 2,
            vertices: HashSet::new(),
        };
        let two = arrival(cost(bytes(2)));
        let two_point_zero = arrival(cost(
            leaph_gql::Value::Float64(2.0)
                .to_binary_bytes()
                .expect("f64"),
        ));
        let all = Rule::of(&[shortest(ShortestMode::AllShortest, 1)], 0);
        let any = Rule::of(&[shortest(ShortestMode::AnyShortest, 1)], 0);
        assert!(
            !all.dominated(std::slice::from_ref(&two), &two_point_zero),
            "costs compare by value across types"
        );
        assert!(any.dominated(std::slice::from_ref(&two), &two_point_zero));
        assert!(all.dominated(&[two], &arrival(cost(bytes(3)))));
        assert!(
            Cost::decode(
                &leaph_gql::Value::Text("x".into())
                    .to_binary_bytes()
                    .expect("text")
            )
            .is_err()
        );
    }

    fn shortest(mode: ShortestMode, min: u64) -> PlanOp {
        PlanOp::ShortestPath {
            src: "a".into(),
            dst: "c".into(),
            edge: "e".into(),
            path_var: None,
            emit_edge_binding: false,
            emit_path_binding: false,
            mode,
            direction: leaph_gql::types::EdgeDirection::PointingRight,
            label: None,
            label_expr: None,
            var_len: Some(leaph_gql_planner::plan::VarLenSpec { min, max: Some(5) }),
            cost: leaph_gql_planner::plan::ShortestPathCost::HopCount,
        }
    }

    fn through(origin: u8, arrival: GlobalVertexId, vertices: &[u32]) -> WalkRowV1 {
        let mut row = searching(origin, arrival, 0);
        if let Some(trail) = row.trail.as_mut() {
            trail.vertices = vertices.iter().map(|local| vertex(9, *local)).collect();
        }
        row
    }

    fn hops(exits: &[WalkExitV1]) -> Vec<Vec<GlobalVertexId>> {
        exits
            .iter()
            .flat_map(|exit| &exit.rows.rows)
            .filter_map(|row| row.trail.as_ref().map(|trail| trail.vertices.clone()))
            .collect()
    }

    #[test]
    fn k_shortest_sends_on_a_path_unless_k_paths_can_stand_in_for_it() {
        let ops = [shortest(ShortestMode::ShortestK(2), 1)];
        let at = vertex(1, 2);
        let mut candidates = Candidates::default();
        let run = candidates
            .sort(
                &ops,
                vec![exit(
                    0,
                    WalkResumeV1::Searching(0),
                    vec![
                        through(7, at, &[1]),
                        through(7, at, &[1, 3]),
                        through(7, at, &[1, 3, 4]),
                        through(7, at, &[5, 6, 4]),
                    ],
                )],
            )
            .expect("sort");
        assert_eq!(
            hops(&run),
            vec![
                vec![vertex(9, 1)],
                vec![vertex(9, 1), vertex(9, 3)],
                vec![vertex(9, 5), vertex(9, 6), vertex(9, 4)],
            ],
            "two paths within 1, 3, 4 stand in for it; none within 5, 6, 4"
        );
    }

    #[test]
    fn a_lower_bound_keeps_a_longer_path_a_shorter_one_cannot_stand_in_for() {
        let ops = [shortest(ShortestMode::AnyShortest, 3)];
        let at = vertex(1, 2);
        let mut candidates = Candidates::default();
        let run = candidates
            .sort(
                &ops,
                vec![exit(
                    0,
                    WalkResumeV1::Searching(0),
                    vec![through(7, at, &[1]), through(7, at, &[1, 3])],
                )],
            )
            .expect("sort");
        assert_eq!(
            hops(&run).len(),
            2,
            "one hop fewer than the bound may end too early"
        );
    }

    #[test]
    fn k_shortest_settles_the_k_cheapest_per_destination() {
        let ops = [shortest(ShortestMode::ShortestK(2), 1)];
        let dst = vertex(1, 4);
        let mut candidates = Candidates::default();
        candidates
            .sort(
                &ops,
                vec![
                    exit(0, WalkResumeV1::Candidate(0), vec![candidate(7, dst, 3)]),
                    exit(
                        1,
                        WalkResumeV1::Candidate(0),
                        vec![candidate(7, dst, 1), candidate(7, dst, 2)],
                    ),
                ],
            )
            .expect("sort");
        let settled = candidates.settle(&ops).expect("settle");
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].shard_id, ShardId::new(1));
        assert_eq!(settled[0].rows.rows.len(), 2);
    }

    #[test]
    fn k_shortest_group_sends_the_kept_paths_together_to_gather() {
        let ops = [shortest(ShortestMode::ShortestKGroup(2), 1)];
        let dst = vertex(1, 4);
        let mut candidates = Candidates::default();
        candidates
            .sort(
                &ops,
                vec![
                    exit(0, WalkResumeV1::Candidate(0), vec![candidate(7, dst, 1)]),
                    exit(
                        1,
                        WalkResumeV1::Candidate(0),
                        vec![candidate(7, dst, 2), candidate(7, dst, 3)],
                    ),
                ],
            )
            .expect("sort");
        let settled = candidates.settle(&ops).expect("settle");
        assert_eq!(settled.len(), 1, "{settled:?}");
        assert_eq!(
            settled[0].shard_id,
            ShardId::new(0),
            "where the cheapest is"
        );
        assert_eq!(settled[0].rows.resume, WalkResumeV1::Grouping(0));
        assert_eq!(settled[0].rows.rows.len(), 2);
        assert!(
            settled[0]
                .rows
                .rows
                .iter()
                .all(|row| row.candidate.as_ref().is_some_and(|key| key.dst == dst)),
            "each row names its group"
        );
    }

    #[test]
    fn a_padded_row_goes_on_only_when_no_shard_matched_its_optional_match() {
        let row = |origin: u8| WalkRowV1 {
            variables: Vec::new(),
            trail: None,
            candidate: None,
            optional_origin: Some(vec![origin]),
        };
        let mut candidates = Candidates::default();
        let run = candidates
            .sort(
                &[],
                vec![
                    exit(0, WalkResumeV1::Padding(2), vec![row(1), row(2)]),
                    exit(1, WalkResumeV1::Matched(2), vec![row(1)]),
                ],
            )
            .expect("sort");
        assert!(
            run.is_empty(),
            "paddings and matches are the Router's to settle"
        );
        let settled = candidates.settle(&[]).expect("settle");
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].shard_id, ShardId::new(0));
        assert_eq!(settled[0].rows.resume, WalkResumeV1::Before(3));
        assert_eq!(settled[0].rows.rows.len(), 1, "origin 1 matched on shard 1");
        assert!(settled[0].rows.rows[0].optional_origin.is_none());
        assert!(candidates.settle(&[]).expect("settle").is_empty());
    }

    #[test]
    fn rows_to_write_wait_for_the_write_by_the_shard_that_writes_them() {
        let row = || WalkRowV1 {
            variables: Vec::new(),
            trail: None,
            candidate: None,
            optional_origin: None,
        };
        let mut candidates = Candidates::default();
        let run = candidates
            .sort(
                &[],
                vec![
                    exit(1, WalkResumeV1::Writing(3), vec![row(), row()]),
                    exit(0, WalkResumeV1::Writing(3), vec![row()]),
                    exit(1, WalkResumeV1::Writing(3), vec![row()]),
                ],
            )
            .expect("sort");
        assert!(run.is_empty(), "nothing is written while the prefix walks");
        assert!(candidates.settle(&[]).expect("settle").is_empty());
        let writes: Vec<(u32, u32, usize)> = candidates
            .writes
            .0
            .iter()
            .map(|(shard, (at, rows))| (shard.raw(), *at, rows.len()))
            .collect();
        assert_eq!(writes, vec![(0, 3, 1), (1, 3, 3)]);
        assert!(
            candidates
                .sort(&[], vec![exit(0, WalkResumeV1::Writing(4), vec![row()])])
                .is_err(),
            "the prefix ends at one op"
        );
    }

    #[test]
    fn spread_rows_go_to_every_other_shard_to_join() {
        let shards = [ShardId::new(0), ShardId::new(1), ShardId::new(2)];
        let join = WalkJoinV1 { op: 4, depth: 1 };
        let out = spread_to(
            &shards,
            vec![
                exit(
                    1,
                    WalkResumeV1::Spread(join),
                    vec![searching(7, vertex(1, 1), 0)],
                ),
                exit(2, WalkResumeV1::Before(5), Vec::new()),
            ],
        );
        let targets: Vec<(ShardId, WalkResumeV1)> = out
            .iter()
            .map(|exit| (exit.shard_id, exit.rows.resume))
            .collect();
        assert_eq!(
            targets,
            vec![
                (ShardId::new(0), WalkResumeV1::Joining(join)),
                (ShardId::new(2), WalkResumeV1::Joining(join)),
                (ShardId::new(2), WalkResumeV1::Before(5)),
            ]
        );
    }
}
