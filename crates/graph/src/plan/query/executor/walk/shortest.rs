//! Shortest paths whose search crosses shards (ADR 0164).
//!
//! A shard cannot tell alone which path is shortest when paths may run through other shards. So
//! inside a walk every path a search finds becomes a candidate: the shard hands it to the Router
//! with the row the search began from, the destination and its cost. A path that reaches a
//! vertex of another shard goes there with what it walked, and the search goes on from that
//! vertex. When no search is left, the Router keeps, for each origin row and destination, the
//! shortest candidates and sends them on to run the rest of the plan.
//!
//! Each shard searches cheapest first and lets a vertex in only at the least cost it reaches it
//! (for `ALL SHORTEST`, at that cost by every path), so no shortest path is lost and none is
//! walked twice; the Router does the same across shards. `SHORTEST k` and a lower bound above one
//! hop instead keep every path to a vertex that not enough others can stand in for (ADR 0165).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::sync::Arc;

use gleaph_graph_kernel::entry::{EdgeLabelId, VertexId};
use gleaph_graph_kernel::federation::{GlobalVertexId, ShardId};
use gleaph_graph_kernel::walk_wire::{
    CarriedVariableV1, WalkCandidateV1, WalkResumeV1, encode_walk_origin,
};
use leaph_gql::Value;
use leaph_gql::types::LabelExpr;
use leaph_gql_planner::plan::{PlanOp, ShortestMode, ShortestPathCost, VarLenSpec};

use super::super::super::error::PlanQueryError;
use super::super::super::row::PlanRow;
use super::super::bindings::EdgeBinding;
use super::super::context::ExecuteCtx;
use super::super::eval::ElementNames;
use super::super::expand::{
    CandidateFilters, CandidateScan, ElementValues, ExpandDst, Trail, TrailKeys, TrailPart,
    edge_binding_matches_label_expr, expand_candidates_into, extend_trail,
};
use super::super::path::{HopCost, PathBinding, PathSearchNode, WeightedCost};
use super::super::{PlanBinding, execute_ops_from};
use super::{WalkExit, binding_to_wire, carry_out, foreign_vertex, is_scan};
use crate::federation::resolve_traversal_expand_local_csr;
use crate::plan::seed_anchor::seeded_anchor_variable;

/// Where a crossing search finds its destinations on a shard.
pub(super) enum Targets {
    /// The plan binds the destination by a scan among the ops the walk has yet to run: run
    /// `before` for the rows, and the destination's ops for each origin row on each shard the
    /// search reaches.
    Scan {
        before: Vec<PlanOp>,
        destination: Destination,
    },
    /// Each row already binds the destination.
    Bound,
}

/// The ops that find a crossing search's destinations on a shard: the plan's scan of the
/// destination and the conditions after it that read the destination.
#[derive(Clone, Debug)]
pub(crate) struct Destination {
    ops: Vec<PlanOp>,
}

/// How the part of a plan before a shortest path binds its destination.
pub(crate) enum DestinationScan {
    /// By a scan: the ops to run before the search, and the destination's ops.
    Found(Vec<PlanOp>, Destination),
    /// Not in this part of the plan.
    Absent,
    /// By ops the destination's shard cannot rerun for a search that arrives there.
    Unsupported,
}

/// Split `ops`, the part of a plan before a shortest path to `dst`, at the scan that binds the
/// destination: the ops after it that do not read the destination run before the search, the
/// ones that do (and the parts of a filter that do) find the destinations.
pub(crate) fn destination_scan(ops: &[PlanOp], dst: &str) -> DestinationScan {
    let Some(scan) = ops
        .iter()
        .rposition(|op| is_scan(op) && seeded_anchor_variable(op) == Some(dst))
    else {
        return if ops
            .iter()
            .any(|op| is_scan(op) && seeded_anchor_variable(op).is_none())
        {
            DestinationScan::Unsupported
        } else {
            DestinationScan::Absent
        };
    };
    let reads_dst = |expr: &leaph_gql::ast::Expr| {
        leaph_gql_planner::collect_expr_variables(expr)
            .iter()
            .any(|variable| variable == dst)
    };
    let mut before = ops[..scan].to_vec();
    let mut destination = vec![ops[scan].clone()];
    for op in &ops[scan + 1..] {
        match op {
            PlanOp::PropertyFilter { predicates, stage } => {
                let (on_dst, rest): (Vec<_>, Vec<_>) = predicates
                    .iter()
                    .cloned()
                    .partition(|predicate| reads_dst(predicate));
                for (predicates, side) in [(rest, &mut before), (on_dst, &mut destination)] {
                    if !predicates.is_empty() {
                        side.push(PlanOp::PropertyFilter {
                            predicates,
                            stage: *stage,
                        });
                    }
                }
            }
            PlanOp::Filter { condition } if reads_dst(condition) => destination.push(op.clone()),
            PlanOp::Filter { .. } => before.push(op.clone()),
            _ if is_scan(op) && seeded_anchor_variable(op).is_some() => before.push(op.clone()),
            _ => return DestinationScan::Unsupported,
        }
    }
    DestinationScan::Found(before, Destination { ops: destination })
}

/// The shortest-path op's fields a crossing search reads.
struct Search<'a> {
    src: &'a str,
    dst: &'a str,
    edge: &'a str,
    path: Option<&'a str>,
    mode: ShortestMode,
    direction: leaph_gql::types::EdgeDirection,
    label_id: Option<EdgeLabelId>,
    label_expr: Option<&'a LabelExpr>,
    min: u64,
    max: u64,
    cost: &'a ShortestPathCost,
    pruning: Pruning,
}

/// Which paths to a vertex a crossing search lets go on.
#[derive(Clone, Copy)]
enum Pruning {
    /// Only the cheapest (every one as cheap for `ALL SHORTEST`): a shortest path with no lower
    /// bound never needs a costlier way to a vertex it passes.
    Settled,
    /// Every path but one that `need` paths already let in make needless: each is no costlier,
    /// meets the hop bounds wherever the path could go on, and has no vertex the path lacks, so it
    /// can go on every way the path can (`k` shortest, or a lower bound above one hop).
    Dominated { need: usize },
}

impl<'a> Search<'a> {
    /// The search `op` runs when its paths may cross shards; `None` for an op that is no
    /// shortest path.
    fn of(op: &'a PlanOp, ctx: &ExecuteCtx<'_>) -> Result<Option<Self>, PlanQueryError> {
        let PlanOp::ShortestPath {
            src,
            dst,
            edge,
            path_var,
            mode,
            direction,
            label,
            label_expr,
            var_len,
            cost,
            ..
        } = op
        else {
            return Ok(None);
        };
        let bounds = var_len.unwrap_or(VarLenSpec {
            min: 1,
            max: Some(1),
        });
        let pruning = match mode {
            ShortestMode::AnyShortest | ShortestMode::AllShortest if bounds.min <= 1 => {
                Pruning::Settled
            }
            ShortestMode::AnyShortest | ShortestMode::AllShortest => Pruning::Dominated { need: 1 },
            ShortestMode::ShortestK(k) | ShortestMode::ShortestKGroup(k) => Pruning::Dominated {
                need: usize::try_from(*k).unwrap_or(usize::MAX),
            },
        };
        let label_id = match (label_expr, label) {
            (None, Some(label)) => {
                Some(ctx.execution.resolved_edge_label_id(label).ok_or_else(|| {
                    PlanQueryError::MissingResolvedLabel {
                        namespace: "edge",
                        name: label.to_string(),
                    }
                })?)
            }
            _ => None,
        };
        Ok(Some(Self {
            src,
            dst,
            edge,
            path: path_var.as_deref(),
            mode: *mode,
            direction: *direction,
            label_id,
            label_expr: label_expr.as_ref(),
            min: bounds.min,
            max: bounds.max.unwrap_or(u64::MAX),
            cost,
            pruning,
        }))
    }

    fn all(&self) -> bool {
        matches!(self.mode, ShortestMode::AllShortest)
    }

    /// Whether a path of `cover`'s cost and hops can stand in for one of `path`'s, its vertices
    /// aside: no costlier (cheaper for `ALL SHORTEST`, which keeps ties), and within the hop
    /// bounds wherever `path` could end.
    fn covers(&self, cover: (&WeightedCost, u64), path: (&WeightedCost, u64)) -> bool {
        let cost = cover.0.cmp(path.0);
        let cheap = if self.all() {
            cost == Ordering::Less
        } else {
            cost != Ordering::Greater
        };
        cheap && (cover.1 == path.1 || (self.min <= cover.1 && cover.1 <= path.1))
    }

    /// Whether the paths already let in (`(cost, state)`, each `extra` hops past its state)
    /// make the path to `states[idx]` at `cost` plus `extra` hops needless.
    fn dominated<'c>(
        &self,
        states: &[PathSearchNode],
        kept: impl Iterator<Item = (&'c WeightedCost, usize)>,
        extra: u64,
        (cost, idx): (&WeightedCost, usize),
    ) -> bool {
        let Pruning::Dominated { need } = self.pruning else {
            return false;
        };
        let depth = states[idx].depth.saturating_add(extra);
        let mut vertices = None;
        kept.filter(|&(kept_cost, kept_idx)| {
            self.covers(
                (kept_cost, states[kept_idx].depth.saturating_add(extra)),
                (cost, depth),
            ) && {
                let vertices = vertices.get_or_insert_with(|| path_vertices(states, idx));
                path_within(states, kept_idx, vertices)
            }
        })
        .take(need)
        .count()
            >= need
    }
}

/// Whether the walk can run the shortest path at `ops[at]` across shards, and where it finds the
/// destinations among the ops it has yet to run (`ops[done..at]`).
pub(super) fn targets(
    ctx: &ExecuteCtx<'_>,
    ops: &[PlanOp],
    done: usize,
    at: usize,
) -> Result<Option<Targets>, PlanQueryError> {
    let Some(op) = ops.get(at) else {
        return Ok(None);
    };
    let Some(search) = Search::of(op, ctx)? else {
        return Ok(None);
    };
    Ok(
        match destination_scan(ops.get(done..at).unwrap_or_default(), search.dst) {
            DestinationScan::Found(before, destination) => Some(Targets::Scan {
                before,
                destination,
            }),
            DestinationScan::Absent => Some(Targets::Bound),
            DestinationScan::Unsupported => None,
        },
    )
}

/// What the walk makes of the rows that reach a crossing shortest path at `ops[at]`.
pub(super) async fn begin(
    ctx: &ExecuteCtx<'_>,
    ops: &[PlanOp],
    (done, at, op_index): (usize, usize, u32),
    targets: Targets,
    rows: Vec<PlanRow>,
) -> Result<Vec<WalkExit>, PlanQueryError> {
    let op = &ops[at];
    let search = Search::of(op, ctx)?.ok_or(PlanQueryError::UnsupportedOp(
        "walk began a crossing search at an op that has none",
    ))?;
    let own = own_shard(ctx)?;
    let (rows, destination) = match targets {
        Targets::Scan {
            before,
            destination,
        } => (
            execute_ops_from(ctx, &before, rows).await?,
            Some(destination),
        ),
        Targets::Bound => (execute_ops_from(ctx, &ops[done..at], rows).await?, None),
    };
    let mut exits = Vec::new();
    for row in rows {
        if let Some(vertex) = foreign_vertex(row.get(search.src), own) {
            exits.push(carry_out(
                ctx,
                vertex.shard_id,
                WalkResumeV1::Before(op_index),
                &row,
                None,
            )?);
            continue;
        }
        let Some(src) =
            resolve_traversal_expand_local_csr(ctx.store, row.get(search.src), search.direction)
                .await?
        else {
            continue;
        };
        let origin = origin_key(ctx, &row)?;
        let dsts = destinations(ctx, destination.as_ref(), &search, &row).await?;
        exits.extend(search_from(
            ctx,
            &search,
            op_index,
            Leg {
                row: &row,
                root: src,
                trail: None,
                origin: &origin,
            },
            &dsts,
        )?);
    }
    Ok(exits)
}

/// Search on from where each row's trail arrived: rows another shard's search handed here.
pub(super) async fn resume(
    ctx: &ExecuteCtx<'_>,
    ops: &[PlanOp],
    op_index: u32,
    rows: Vec<PlanRow>,
    trails: Vec<Trail>,
    destination: Option<&Destination>,
) -> Result<Vec<WalkExit>, PlanQueryError> {
    let op = ops
        .first()
        .ok_or(PlanQueryError::UnsupportedOp("walk resumes past the plan"))?;
    let search = Search::of(op, ctx)?.ok_or(PlanQueryError::UnsupportedOp(
        "walk searches on at an op that is no crossing shortest path",
    ))?;
    if trails.len() != rows.len() {
        return Err(PlanQueryError::UnsupportedOp(
            "walk searches on rows without their trails",
        ));
    }
    let mut exits = Vec::new();
    for (row, trail) in rows.into_iter().zip(trails) {
        let Some(root) = ctx.store.resolve_local_vertex(trail.arrival) else {
            continue;
        };
        let origin = trail.origin.clone().ok_or(PlanQueryError::UnsupportedOp(
            "walk searches on without the search's origin",
        ))?;
        let dsts = destinations(ctx, destination, &search, &row).await?;
        exits.extend(search_from(
            ctx,
            &search,
            op_index,
            Leg {
                row: &row,
                root,
                trail: Some(&trail),
                origin: &origin,
            },
            &dsts,
        )?);
    }
    Ok(exits)
}

/// This shard's destinations for the search of `row`: each local vertex with the row that binds
/// it as the destination.
async fn destinations(
    ctx: &ExecuteCtx<'_>,
    destination: Option<&Destination>,
    search: &Search<'_>,
    row: &PlanRow,
) -> Result<HashMap<VertexId, PlanRow>, PlanQueryError> {
    let rows = match (destination, row.get(search.dst)) {
        (_, Some(_)) => vec![row.clone()],
        (Some(destination), None) => {
            execute_ops_from(ctx, &destination.ops, vec![row.clone()]).await?
        }
        (None, None) => return Ok(HashMap::new()),
    };
    let mut dsts = HashMap::new();
    for row in rows {
        if let Some(ExpandDst::Local(vertex)) =
            row.get(search.dst).and_then(PlanBinding::vertex_ref)
        {
            dsts.entry(vertex).or_insert(row);
        }
    }
    Ok(dsts)
}

/// One search's start on this shard.
struct Leg<'a> {
    row: &'a PlanRow,
    root: VertexId,
    trail: Option<&'a Trail>,
    origin: &'a [u8],
}

/// Cheapest first from `leg.root` (breadth first for a hop count): every destination reached
/// becomes a candidate, every vertex of another shard reached a crossing.
fn search_from(
    ctx: &ExecuteCtx<'_>,
    search: &Search<'_>,
    op_index: u32,
    leg: Leg<'_>,
    dsts: &HashMap<VertexId, PlanRow>,
) -> Result<Vec<WalkExit>, PlanQueryError> {
    let store = ctx.store;
    let own = own_shard(ctx)?;
    let hop_cost = HopCost::new(search.cost, &ctx.execution, search.label_id, ctx.parameters)?;
    let start = match leg.trail.and_then(|trail| trail.cost.clone()) {
        Some(cost) => WeightedCost::from_value(cost)?,
        None => WeightedCost::zero(),
    };
    let trail_here: Vec<VertexId> = leg.trail.map_or_else(Vec::new, |trail| {
        trail
            .vertices
            .iter()
            .filter_map(|vertex| store.resolve_local_vertex(*vertex))
            .collect()
    });
    let mut states = vec![PathSearchNode {
        current: leg.root,
        previous: None,
        edge: None,
        depth: leg.trail.map_or(0, Trail::depth),
    }];
    let mut costs = vec![start.clone()];
    let mut best: HashMap<VertexId, WeightedCost> = HashMap::from([(leg.root, start)]);
    let mut settled: HashMap<VertexId, WeightedCost> = HashMap::new();
    let mut kept: HashMap<VertexId, Vec<usize>> = HashMap::new();
    let mut crossed: HashMap<GlobalVertexId, Vec<(WeightedCost, usize, EdgeBinding)>> =
        HashMap::new();
    let mut hits = Vec::new();
    let mut queue = BinaryHeap::from([Queued(costs[0].clone(), 0)]);
    let mut candidates = Vec::new();
    while let Some(Queued(cost, idx)) = queue.pop() {
        let (current, depth) = (states[idx].current, states[idx].depth);
        // A vertex is final at the first cost it leaves the queue with; for `ALL SHORTEST`, every
        // path that leaves at that cost counts too.
        match search.pruning {
            Pruning::Settled => match settled.get(&current) {
                Some(least) if !(search.all() && least.cmp(&cost) == Ordering::Equal) => continue,
                Some(_) => {}
                None => {
                    settled.insert(current, cost.clone());
                }
            },
            Pruning::Dominated { .. } => {
                let here = kept.get(&current).map_or(&[][..], Vec::as_slice);
                if search.dominated(
                    &states,
                    here.iter().map(|&kept| (&costs[kept], kept)),
                    0,
                    (&cost, idx),
                ) {
                    continue;
                }
                kept.entry(current).or_default().push(idx);
            }
        }
        if depth >= search.min && dsts.contains_key(&current) {
            hits.push(idx);
        }
        if depth >= search.max {
            continue;
        }
        candidates.clear();
        expand_candidates_into(
            CandidateScan {
                store,
                execution: &ctx.execution,
                src_id: current,
                direction: search.direction,
                far_ends: crate::facade::topology::FarEnds::Any,
            },
            CandidateFilters {
                indexed_edge_equality: None,
                edge_inline_property_predicate: None,
                edge_inline_vector_predicate: None,
                parameters: &BTreeMap::new(),
            },
            search.label_id,
            &mut candidates,
        )?;
        for (dst, edge) in candidates.iter().cloned() {
            if let Some(expr) = search.label_expr
                && !edge_binding_matches_label_expr(&ctx.execution, expr, &edge)
            {
                continue;
            }
            let next_cost = cost.checked_add(&hop_cost.of(store, &ctx.execution, &edge)?)?;
            match dst {
                ExpandDst::Local(next) => {
                    if trail_here.contains(&next)
                        || path_holds(&states, idx, next)
                        || !admits(&mut best, next, &next_cost, search)
                    {
                        continue;
                    }
                    let next_idx = states.len();
                    states.push(PathSearchNode {
                        current: next,
                        previous: Some(idx),
                        edge: Some(edge),
                        depth: depth + 1,
                    });
                    costs.push(next_cost.clone());
                    queue.push(Queued(next_cost, next_idx));
                }
                ExpandDst::Remote(vertex) => {
                    if leg.trail.is_some_and(|trail| trail.visits(vertex)) {
                        continue;
                    }
                    crossed
                        .entry(vertex)
                        .or_default()
                        .push((next_cost, idx, edge));
                }
            }
        }
    }

    let element_id_key = crate::element_id_encoding::resolve_or_host_fixture(
        ctx.execution.element_id_encoding_key(),
    );
    let values = ElementValues {
        store,
        key: &element_id_key,
        names: ElementNames::new(
            ctx.execution.resolved_labels.as_ref(),
            ctx.execution.resolved_properties.as_ref(),
        ),
    };
    let states = Arc::new(states);
    let mut exits = Vec::with_capacity(hits.len() + crossed.len());
    for idx in hits {
        let state = &states[idx];
        let Some(row) = dsts.get(&state.current) else {
            continue;
        };
        let Some(row) = candidate_row(&values, search, (&states, idx), leg.trail, row, own)? else {
            continue;
        };
        let dst = store.global_vertex_id(state.current).ok_or_else(|| {
            PlanQueryError::MissingBinding {
                variable: format!("global vertex id for {:?}", state.current),
            }
        })?;
        let mut exit = carry_out(ctx, own, WalkResumeV1::Candidate(op_index), &row, None)?;
        exit.candidate = Some(WalkCandidateV1 {
            origin: leg.origin.to_vec(),
            dst,
            cost: super::value_bytes(&costs[idx].value)?,
        });
        exits.push(exit);
    }
    for (vertex, mut arrivals) in crossed {
        // The arrivals at each vertex of another shard go on as the search lets paths in here.
        arrivals.sort_by(|left, right| left.0.cmp(&right.0));
        let least = arrivals.first().map(|arrival| arrival.0.clone());
        let mut went: Vec<(WeightedCost, usize)> = Vec::new();
        for (cost, idx, edge) in arrivals {
            match search.pruning {
                Pruning::Settled => {
                    if least
                        .as_ref()
                        .is_some_and(|least| least.cmp(&cost) != Ordering::Equal)
                        || (!search.all() && !went.is_empty())
                    {
                        break;
                    }
                }
                Pruning::Dominated { .. } => {
                    if search.dominated(
                        &states,
                        went.iter().map(|(cost, idx)| (cost, *idx)),
                        1,
                        (&cost, idx),
                    ) {
                        continue;
                    }
                }
            }
            went.push((cost.clone(), idx));
            let mut trail = extend_trail(
                &values,
                TrailKeys {
                    vertices: false,
                    edges: true,
                    hop_aux: false,
                    path: search.path.is_some(),
                    edge_property_projection: None,
                    execution: &ctx.execution,
                    shard_id: own,
                    origin: Some(leg.origin),
                },
                leg.trail,
                (&states, idx),
                &edge,
                vertex,
            )?;
            trail.cost = Some(cost.value);
            exits.push(carry_out(
                ctx,
                vertex.shard_id,
                WalkResumeV1::Searching(op_index),
                leg.row,
                Some(trail),
            )?);
        }
    }
    Ok(exits)
}

/// A path state waiting in the search's queue, cheapest first.
struct Queued(WeightedCost, usize);

impl PartialEq for Queued {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Queued {}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Queued {
    fn cmp(&self, other: &Self) -> Ordering {
        // `BinaryHeap` pops the greatest: the cheapest, and of equal cost the earliest.
        other.0.cmp(&self.0).then_with(|| other.1.cmp(&self.1))
    }
}

/// The vertices of the path that ends at `states[idx]` on this shard.
fn path_vertices(states: &[PathSearchNode], idx: usize) -> HashSet<VertexId> {
    let mut vertices = HashSet::new();
    let mut at = Some(idx);
    while let Some(i) = at {
        vertices.insert(states[i].current);
        at = states[i].previous;
    }
    vertices
}

/// Whether every vertex of the path that ends at `states[idx]` on this shard is in `vertices`.
fn path_within(states: &[PathSearchNode], idx: usize, vertices: &HashSet<VertexId>) -> bool {
    let mut at = Some(idx);
    while let Some(i) = at {
        if !vertices.contains(&states[i].current) {
            return false;
        }
        at = states[i].previous;
    }
    true
}

/// Whether `vertex` is already on the path that ends at `states[idx]`.
fn path_holds(states: &[PathSearchNode], idx: usize, vertex: VertexId) -> bool {
    let mut at = Some(idx);
    while let Some(i) = at {
        if states[i].current == vertex {
            return true;
        }
        at = states[i].previous;
    }
    false
}

/// Let `vertex` in at `cost` when no path reached it cheaper (for `ALL SHORTEST`, also when
/// another reached it as cheaply).
fn admits(
    best: &mut HashMap<VertexId, WeightedCost>,
    vertex: VertexId,
    cost: &WeightedCost,
    search: &Search<'_>,
) -> bool {
    if matches!(search.pruning, Pruning::Dominated { .. }) {
        return true;
    }
    match best.get(&vertex).map(|least| cost.cmp(least)) {
        None | Some(Ordering::Less) => {
            best.insert(vertex, cost.clone());
            true
        }
        Some(Ordering::Equal) => search.all(),
        Some(Ordering::Greater) => false,
    }
}

/// The destination's row with the path's last edge and the path bound.
fn candidate_row(
    values: &ElementValues<'_>,
    search: &Search<'_>,
    (states, idx): (&Arc<Vec<PathSearchNode>>, usize),
    trail: Option<&Trail>,
    row: &PlanRow,
    shard_id: ShardId,
) -> Result<Option<PlanRow>, PlanQueryError> {
    let state = &states[idx];
    let edge = match (&state.edge, trail) {
        (Some(edge), _) => PlanBinding::Edge(edge.clone()),
        (None, Some(trail)) => PlanBinding::Value(
            trail
                .edges
                .as_ref()
                .and_then(|edges| edges.last().cloned())
                .unwrap_or(Value::Null),
        ),
        (None, None) => PlanBinding::Value(Value::Null),
    };
    let mut updates = vec![(search.edge, edge.into())];
    if let Some(path_key) = search.path {
        let path = PlanBinding::Path(PathBinding {
            shard_id,
            states: Arc::clone(states),
            leaf_state_idx: idx,
        });
        let path = match trail {
            Some(trail) => values.continued(
                trail,
                TrailPart::Path,
                &path,
                &PlanBinding::Vertex(states[0].current),
            )?,
            None => path,
        };
        updates.push((path_key, path.into()));
    }
    Ok(row.bind(updates))
}

/// Each run of `groups` rows, the paths the Router kept for one `SHORTEST k GROUP` search and
/// destination (ADR 0165), as one row: the edge and path variables bound to the lists of every
/// row's, as a search on one shard binds them.
pub(super) fn gather(
    ctx: &ExecuteCtx<'_>,
    op: &PlanOp,
    rows: Vec<PlanRow>,
    groups: &[usize],
) -> Result<Vec<PlanRow>, PlanQueryError> {
    let PlanOp::ShortestPath { edge, path_var, .. } = op else {
        return Err(PlanQueryError::UnsupportedOp(
            "walk gathers paths at an op that is no shortest path",
        ));
    };
    let element_id_key = crate::element_id_encoding::resolve_or_host_fixture(
        ctx.execution.element_id_encoding_key(),
    );
    let values = ElementValues {
        store: ctx.store,
        key: &element_id_key,
        names: ElementNames::new(
            ctx.execution.resolved_labels.as_ref(),
            ctx.execution.resolved_properties.as_ref(),
        ),
    };
    let list = |group: &[PlanRow], variable: &str| -> Result<Vec<Value>, PlanQueryError> {
        group
            .iter()
            .filter_map(|row| row.get(variable))
            .map(|binding| values.value(binding))
            .filter(|value| !matches!(value, Ok(Value::Null)))
            .collect()
    };
    let mut rest = rows.as_slice();
    let mut out = Vec::with_capacity(groups.len());
    for &size in groups {
        let (group, after) = rest
            .split_at_checked(size)
            .ok_or(PlanQueryError::UnsupportedOp(
                "walk gathers more paths than it was sent",
            ))?;
        rest = after;
        let Some(first) = group.first() else {
            continue;
        };
        let edges = list(group, edge)?;
        let mut row = first.regrouped(
            edge,
            PlanBinding::Value(if edges.is_empty() {
                Value::Null
            } else {
                Value::List(edges)
            }),
        );
        if let Some(path) = path_var.as_deref() {
            row = row.regrouped(path, PlanBinding::Value(Value::List(list(group, path)?)));
        }
        out.push(row);
    }
    Ok(out)
}

/// The bytes that name the row a search began from, for the Router to group its candidates by.
pub(super) fn origin_key(ctx: &ExecuteCtx<'_>, row: &PlanRow) -> Result<Vec<u8>, PlanQueryError> {
    let evaluator = ctx.expr_evaluator(None);
    let mut variables = Vec::new();
    for (variable, binding) in row.iter() {
        variables.push(CarriedVariableV1 {
            variable: variable.to_owned(),
            binding: binding_to_wire(&evaluator.carry(binding)?)?,
        });
    }
    encode_walk_origin(&variables)
        .map_err(|error| PlanQueryError::InvalidExpressionValue { expression: error })
}

fn own_shard(ctx: &ExecuteCtx<'_>) -> Result<ShardId, PlanQueryError> {
    ctx.store
        .federation_routing()
        .map(|routing| routing.shard_id)
        .ok_or(PlanQueryError::UnsupportedOp(
            "cross-shard walk requires federation routing",
        ))
}
