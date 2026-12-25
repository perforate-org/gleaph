//! A read whose pattern walk crosses to other shards (ADR 0162).
//!
//! The walk runs the plan's leading row-at-a-time ops here. A row stops when it needs a vertex of
//! another shard: an expand that reached one hands the row over at once (its destination's filter
//! and everything after run where the vertex lives), and an expand from a vertex another shard
//! carried here sends the row back to that vertex's shard. Each stopped row leaves with its local
//! elements read into [`super::CarriedElement`]s. The first op that needs every row at once
//! (aggregate, sort, join, ...) ends the walk: rows reach it only on the shard they ended up on,
//! and the Router merges what each shard makes of its rows as it merges any fan-out.

use std::collections::BTreeMap;
use std::sync::Arc;

use gleaph_gql_ic::IcExtensionBinaryDecode;
use gleaph_graph_kernel::federation::{GlobalVertexId, ShardId};
use gleaph_graph_kernel::walk_wire::{
    CarriedBindingV1, CarriedElementV1, CarriedPropertyV1, CarriedVariableV1, WalkCandidateV1,
    WalkExitV1, WalkJoinV1, WalkResumeV1, WalkRowV1, WalkRowsV1, WalkTrailV1,
};
use leaph_gql::Value;
use leaph_gql_planner::PhysicalPlan;
use leaph_gql_planner::plan::PlanOp;

use super::super::error::PlanQueryError;
use super::super::row::PlanRow;
use super::context::ExecuteCtx;
use super::expand::{
    ForeignDsts, Trail, VarLenCrossings, continue_var_len_expand, execute_expand,
    execute_var_len_expand, expand_common,
};
use super::{CarriedElement, PlanBinding, execute_ops_from, row_matches_all};
use crate::facade::GraphStore;
use crate::plan::seed_anchor::{WalkEntry, WalkFrom, seeded_anchor_variable};

/// A row that leaves this shard, and where it resumes there.
#[derive(Debug)]
pub(crate) struct WalkExit {
    pub(crate) shard: ShardId,
    pub(crate) resume: WalkResumeV1,
    pub(crate) row: PlanRow,
    /// The path so far, for [`WalkResumeV1::Extending`] and [`WalkResumeV1::Searching`].
    pub(crate) trail: Option<Trail>,
    /// What the Router chooses the row by, for [`WalkResumeV1::Candidate`].
    pub(crate) candidate: Option<WalkCandidateV1>,
    /// Where the row stands towards an `OPTIONAL MATCH` across shards (ADR 0167).
    pub(crate) optional: Optional,
}

/// Where a row stands towards an `OPTIONAL MATCH` across shards (ADR 0167).
#[derive(Debug, Default)]
pub(crate) enum Optional {
    /// Outside any optional match's pattern.
    #[default]
    Outside,
    /// Inside the pattern of the optional match at this op, begun from the row these bytes name.
    Within(u32, Vec<u8>),
    /// A padding or matched signal for the optional match begun from the row these bytes name.
    Origin(Vec<u8>),
}

/// What a walk left on this shard and what it handed on.
pub(crate) struct Walked {
    pub(crate) rows: Vec<PlanRow>,
    pub(crate) exits: Vec<WalkExit>,
}

/// Run `ops` (the plan from `from.base` on) over `rows`, handing rows to other shards as their
/// walk reaches them.
pub(crate) async fn execute_walk(
    ctx: &ExecuteCtx<'_>,
    ops: &[PlanOp],
    from: WalkFrom,
    rows: Vec<PlanRow>,
) -> Result<Walked, PlanQueryError> {
    walk_in(ctx, ops, from, rows, Scope::Plan).await
}

/// What a walk runs: the plan's own ops, or an `OPTIONAL MATCH` pattern's, where only expands
/// cross shards (ADR 0167).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Plan,
    Optional,
}

async fn walk_in(
    ctx: &ExecuteCtx<'_>,
    ops: &[PlanOp],
    from: WalkFrom,
    rows: Vec<PlanRow>,
    scope: Scope,
) -> Result<Walked, PlanQueryError> {
    let Some(own) = ctx
        .store
        .federation_routing()
        .map(|routing| routing.shard_id)
    else {
        return Err(PlanQueryError::UnsupportedOp(
            "cross-shard walk requires federation routing",
        ));
    };
    let mut rows = rows;
    let mut exits = Vec::new();
    let mut done = 0;
    let first = || {
        ops.first()
            .ok_or(PlanQueryError::UnsupportedOp("walk resumes past the plan"))
    };
    // ADR 0172: rows every shard yields alike meet each shard's own vertices there, so a join
    // of them hands none on.
    let alike = matches!(from.entry, WalkEntry::StartAlike);
    match from.entry {
        WalkEntry::Start | WalkEntry::StartAlike => {}
        WalkEntry::Within {
            resume,
            origins,
            trails,
        } => {
            let op = first()?;
            let at = op_index(from.base)?;
            rows = optional::resume(
                ctx,
                (own, at),
                op,
                (resume, origins, trails),
                rows,
                &mut exits,
            )
            .await?;
            done = 1;
        }
        WalkEntry::FinishingHop => {
            rows = finish_hop(ctx, first()?, rows)?;
            done = 1;
        }
        WalkEntry::Extending(trails) => {
            let op = first()?;
            if !extends(op) || trails.len() != rows.len() {
                return Err(PlanQueryError::UnsupportedOp(
                    "walk extends paths at an op that is no variable-length expand",
                ));
            }
            let mut crossings = Vec::new();
            rows = continue_var_len_expand(
                op,
                ctx,
                rows.into_iter().zip(trails).collect(),
                dst_filter(op),
                VarLenCrossings::HandOff(&mut crossings),
            )?;
            exits.extend(crossed(ctx, op_index(from.base)?, crossings)?);
            done = 1;
        }
        WalkEntry::Joining { depth } => {
            let joins = Joins::of(first()?);
            let depth = usize::try_from(depth).unwrap_or(usize::MAX);
            let Some((_, right)) = joins.levels.get(depth).copied() else {
                return Err(PlanQueryError::UnsupportedOp(
                    "walk joins rows at an op that holds no such join",
                ));
            };
            rows = execute_ops_from(ctx, right, rows).await?;
            rows = joins
                .finish(ctx, (own, op_index(from.base)?), depth, rows, &mut exits)
                .await?;
            done = 1;
        }
        WalkEntry::Gathering(groups) => {
            rows = shortest::gather(ctx, first()?, rows, &groups)?;
            done = 1;
        }
        WalkEntry::Searching {
            trails,
            destination,
        } => {
            let op = op_index(from.base)?;
            exits.extend(shortest::resume(ctx, ops, op, rows, trails, destination.as_ref()).await?);
            // Every path the search found is a candidate the Router chooses among.
            rows = Vec::new();
            done = 1;
        }
    }
    let mut at = done;
    // A scan pairs rows with this shard's vertices, so it runs only before the walk can stop a row.
    let mut scans = Scans::Lead;
    while let Some(op) = ops.get(at) {
        if let (Scope::Plan, PlanOp::OptionalMatch { sub_plan }) = (scope, op) {
            scans = Scans::Behind;
            rows = execute_ops_from(ctx, &ops[done..at], rows).await?;
            let resume_at = op_index(from.base + at)?;
            rows = optional::begin(ctx, (own, resume_at), sub_plan, rows, &mut exits).await?;
            done = at + 1;
            at += 1;
            continue;
        }
        if scope == Scope::Plan && join_arms(op).is_some() {
            // The left arm's rows meet this shard's vertices here and every other shard's there.
            scans = Scans::Behind;
            rows = execute_ops_from(ctx, &ops[done..at], rows).await?;
            let joins = Joins::of(op);
            let deepest = joins.levels.len().saturating_sub(1);
            let mut spread = Spread::ToOthers;
            if let Some((left, _)) = joins.levels.last().copied() {
                if alike
                    && gleaph_gql_integration::write_walk::reads_no_graph(&ops[..at])
                    && gleaph_gql_integration::write_walk::reads_no_graph(left)
                {
                    spread = Spread::Never;
                }
                rows = execute_ops_from(ctx, left, rows).await?;
            }
            let resume_at = op_index(from.base + at)?;
            rows = joins
                .meet(ctx, (own, resume_at), (deepest, spread), rows, &mut exits)
                .await?;
            rows = joins
                .finish(ctx, (own, resume_at), deepest, rows, &mut exits)
                .await?;
            done = at + 1;
            at += 1;
            continue;
        }
        if scope == Scope::Plan
            && let Some(targets) = shortest::targets(ctx, ops, done, at)?
        {
            let resume_at = op_index(from.base + at)?;
            exits.extend(shortest::begin(ctx, ops, (done, at, resume_at), targets, rows).await?);
            rows = Vec::new();
            done = at + 1;
            at += 1;
            scans = Scans::Behind;
            continue;
        }
        if walks_from_source(op) || extends(op) {
            scans = Scans::Behind;
            rows = execute_ops_from(ctx, &ops[done..at], rows).await?;
            let resume_at = op_index(from.base + at)?;
            let src = expand_common(op).src;
            let mut here = Vec::with_capacity(rows.len());
            for row in rows {
                match foreign_vertex(row.get(src.as_ref()), own) {
                    Some(vertex) => exits.push(carry_out(
                        ctx,
                        vertex.shard_id,
                        WalkResumeV1::Before(resume_at),
                        &row,
                        None,
                    )?),
                    None => here.push(row),
                }
            }
            if extends(op) {
                let mut crossings = Vec::new();
                rows = execute_var_len_expand(
                    op,
                    ctx,
                    here,
                    dst_filter(op),
                    VarLenCrossings::HandOff(&mut crossings),
                )
                .await?;
                exits.extend(crossed(ctx, resume_at, crossings)?);
                done = at + 1;
                at += 1;
                continue;
            }
            let mut arrived = Vec::new();
            rows = execute_expand(
                op,
                ctx,
                here,
                dst_filter(op),
                ForeignDsts::HandOff(&mut arrived),
            )
            .await?;
            let dst = expand_common(op).dst;
            for row in arrived {
                let vertex = foreign_vertex(row.get(dst.as_ref()), own).ok_or(
                    PlanQueryError::UnsupportedOp("walk handed off a row that stays here"),
                )?;
                exits.push(carry_out(
                    ctx,
                    vertex.shard_id,
                    WalkResumeV1::FinishingHop(resume_at),
                    &row,
                    None,
                )?);
            }
            done = at + 1;
        } else if !(row_at_a_time(op) || (scans == Scans::Lead && is_scan(op))) {
            break;
        }
        at += 1;
    }
    let rows = execute_ops_from(ctx, ops.get(done..).unwrap_or_default(), rows).await?;
    Ok(Walked { rows, exits })
}

/// The arms of a join whose right arm starts by scanning a variable: its rows meet every shard's
/// vertices (ADR 0166).
fn join_arms(op: &PlanOp) -> Option<(&[PlanOp], &[PlanOp])> {
    let (PlanOp::CartesianProduct { left, right } | PlanOp::HashJoin { left, right, .. }) = op
    else {
        return None;
    };
    right
        .first()
        .and_then(seeded_anchor_variable)
        .map(|_| (left.as_slice(), right.as_slice()))
}

/// A join and the joins down the first ops of its left arms (left-deep joins of three or more
/// patterns), outermost first: each level's left and right arm.
struct Joins<'a> {
    levels: Vec<(&'a [PlanOp], &'a [PlanOp])>,
}

impl<'a> Joins<'a> {
    fn of(op: &'a PlanOp) -> Self {
        let mut levels = Vec::new();
        let mut at = join_arms(op);
        while let Some((left, right)) = at {
            levels.push((left, right));
            at = left.first().and_then(join_arms);
        }
        Self { levels }
    }

    /// Run the right arm of the join at `depth` over its left arm's rows: here for the rows this
    /// shard's vertices meet, handing on the rows other shards' vertices meet.
    async fn meet(
        &self,
        ctx: &ExecuteCtx<'_>,
        (own, op): (ShardId, u32),
        (depth, spread): (usize, Spread),
        rows: Vec<PlanRow>,
        exits: &mut Vec<WalkExit>,
    ) -> Result<Vec<PlanRow>, PlanQueryError> {
        let Some((_, right)) = self.levels.get(depth).copied() else {
            return Ok(rows);
        };
        let join = WalkJoinV1 {
            op,
            depth: u32::try_from(depth)
                .map_err(|_| PlanQueryError::UnsupportedOp("joins nested too deep to walk"))?,
        };
        let mut here = Vec::with_capacity(rows.len());
        for row in rows {
            match meeting(ctx, own, join, right, &row)? {
                Meeting::Here => here.push(row),
                Meeting::There(exit) => exits.push(exit),
                Meeting::Everywhere(exit) => {
                    if spread == Spread::ToOthers {
                        exits.push(exit);
                    }
                    here.push(row);
                }
            }
        }
        execute_ops_from(ctx, right, here).await
    }

    /// From the rows of the join at `depth`, the rows of the outermost: each enclosing level runs
    /// the rest of its left arm, then meets its right arm.
    async fn finish(
        &self,
        ctx: &ExecuteCtx<'_>,
        at: (ShardId, u32),
        depth: usize,
        mut rows: Vec<PlanRow>,
        exits: &mut Vec<WalkExit>,
    ) -> Result<Vec<PlanRow>, PlanQueryError> {
        for level in (0..depth).rev() {
            if let Some((left, _)) = self.levels.get(level).copied() {
                rows = execute_ops_from(ctx, left.get(1..).unwrap_or_default(), rows).await?;
            }
            rows = self
                .meet(ctx, at, (level, Spread::ToOthers), rows, exits)
                .await?;
        }
        Ok(rows)
    }
}

/// Whether the walk may hand a read's rows to other shards for its joins to meet them.
pub(crate) fn meets_other_shards(ops: &[PlanOp]) -> bool {
    ops.iter().any(|op| join_arms(op).is_some())
}

/// Whether rows that bind no scanned variable go to the other shards too.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Spread {
    /// Each shard yields its own rows: the others meet them there.
    ToOthers,
    /// Every shard yields the same rows: each meets them here only.
    Never,
}

/// Where a row of a join's left arm meets the vertices its right arm scans.
enum Meeting {
    /// The scanned variable is this shard's vertex, or no vertex.
    Here,
    /// The scanned variable is another shard's vertex: only there.
    There(WalkExit),
    /// The row binds no scanned variable: on every shard.
    Everywhere(WalkExit),
}

fn meeting(
    ctx: &ExecuteCtx<'_>,
    own: ShardId,
    join: WalkJoinV1,
    right: &[PlanOp],
    row: &PlanRow,
) -> Result<Meeting, PlanQueryError> {
    let binding = right
        .first()
        .and_then(seeded_anchor_variable)
        .and_then(|variable| row.get(variable));
    Ok(match binding {
        None => Meeting::Everywhere(carry_out(ctx, own, WalkResumeV1::Spread(join), row, None)?),
        Some(binding) => match foreign_vertex(Some(binding), own) {
            Some(vertex) => Meeting::There(carry_out(
                ctx,
                vertex.shard_id,
                WalkResumeV1::Joining(join),
                row,
                None,
            )?),
            None => Meeting::Here,
        },
    })
}

/// Finish the hop another shard ran into this shard's vertices: the destination's filter.
fn finish_hop(
    ctx: &ExecuteCtx<'_>,
    op: &PlanOp,
    rows: Vec<PlanRow>,
) -> Result<Vec<PlanRow>, PlanQueryError> {
    if !walks_from_source(op) {
        return Err(PlanQueryError::UnsupportedOp(
            "walk finishes a hop at an op that is no expand",
        ));
    }
    let filter = dst_filter(op);
    if filter.is_empty() {
        return Ok(rows);
    }
    let evaluator = ctx.expr_evaluator(None);
    let mut kept = Vec::with_capacity(rows.len());
    for row in rows {
        if row_matches_all(&evaluator, &row, filter)? {
            kept.push(row);
        }
    }
    Ok(kept)
}

/// The row as it leaves for `shard`: every element of this shard read into what it carries.
fn carry_out(
    ctx: &ExecuteCtx<'_>,
    shard: ShardId,
    resume: WalkResumeV1,
    row: &PlanRow,
    trail: Option<Trail>,
) -> Result<WalkExit, PlanQueryError> {
    let evaluator = ctx.expr_evaluator(None);
    let mut carried = PlanRow::new();
    for (name, binding) in row.iter() {
        carried.introduce(name.to_owned(), evaluator.carry(binding)?)?;
    }
    Ok(WalkExit {
        shard,
        resume,
        row: carried,
        trail,
        candidate: None,
        optional: Optional::Outside,
    })
}

/// The exits of paths a variable-length expand at `op` walked to other shards' vertices.
fn crossed(
    ctx: &ExecuteCtx<'_>,
    op: u32,
    crossings: Vec<super::expand::Crossing>,
) -> Result<Vec<WalkExit>, PlanQueryError> {
    crossings
        .into_iter()
        .map(|crossing| {
            carry_out(
                ctx,
                crossing.trail.arrival.shard_id,
                WalkResumeV1::Extending(op),
                &crossing.row,
                Some(crossing.trail),
            )
        })
        .collect()
}

/// The vertex `binding` names when it lives on a shard other than `own`.
fn foreign_vertex(binding: Option<&PlanBinding>, own: ShardId) -> Option<GlobalVertexId> {
    let vertex = match binding? {
        PlanBinding::RemoteVertex(vertex) => *vertex,
        PlanBinding::Carried(element) => element.vertex()?,
        _ => return None,
    };
    (vertex.shard_id != own).then_some(vertex)
}

/// A single-hop expand: the ops a walk can stop a row at.
fn walks_from_source(op: &PlanOp) -> bool {
    match op {
        PlanOp::Expand {
            var_len, path_var, ..
        }
        | PlanOp::ExpandFilter {
            var_len, path_var, ..
        } => var_len.is_none() && path_var.is_none(),
        _ => false,
    }
}

/// A variable-length expand: its paths go on where they reach another shard (ADR 0163).
fn extends(op: &PlanOp) -> bool {
    matches!(
        op,
        PlanOp::Expand {
            var_len: Some(_),
            ..
        } | PlanOp::ExpandFilter {
            var_len: Some(_),
            ..
        }
    )
}

/// Whether the walk has stopped a row yet: until then its scans are the plan's leading ones.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scans {
    Lead,
    Behind,
}

/// Ops that take each row on its own, so a row may run them on any shard.
fn row_at_a_time(op: &PlanOp) -> bool {
    matches!(
        op,
        PlanOp::PropertyFilter { .. }
            | PlanOp::Filter { .. }
            | PlanOp::Let { .. }
            | PlanOp::SemiApply { .. }
    )
}

/// Ops that bind a variable to this shard's vertices or edges.
fn is_scan(op: &PlanOp) -> bool {
    matches!(
        op,
        PlanOp::NodeScan { .. }
            | PlanOp::IndexScan { .. }
            | PlanOp::EdgeIndexScan { .. }
            | PlanOp::IndexIntersection { .. }
            | PlanOp::IndexUnion { .. }
            | PlanOp::ConditionalIndexScan { .. }
            | PlanOp::EdgeBindEndpoints { .. }
    )
}

fn dst_filter(op: &PlanOp) -> &[leaph_gql::ast::Expr] {
    match op {
        PlanOp::ExpandFilter { dst_filter, .. } => dst_filter,
        _ => &[],
    }
}

fn op_index(index: usize) -> Result<u32, PlanQueryError> {
    u32::try_from(index).map_err(|_| PlanQueryError::UnsupportedOp("plan too long to walk"))
}

/// The exits of one run as the Router receives them: one entry per shard and resume point.
///
/// # Errors
///
/// Returns [`PlanQueryError::InvalidExpressionValue`] for a value that has no binary encoding,
/// and [`PlanQueryError::UnsupportedOp`] for a binding [`super::QueryExprEvaluator::carry`]
/// would have read.
pub(crate) fn exits_to_wire(exits: Vec<WalkExit>) -> Result<Vec<WalkExitV1>, PlanQueryError> {
    let mut grouped: BTreeMap<(ShardId, WalkResumeV1, Option<u32>), Vec<WalkRowV1>> =
        BTreeMap::new();
    for exit in exits {
        let mut variables = Vec::new();
        for (variable, binding) in exit.row.iter() {
            variables.push(CarriedVariableV1 {
                variable: variable.to_owned(),
                binding: binding_to_wire(binding)?,
            });
        }
        let (within, optional_origin) = match exit.optional {
            Optional::Outside => (None, None),
            Optional::Within(at, origin) => (Some(at), Some(origin)),
            Optional::Origin(origin) => (None, Some(origin)),
        };
        grouped
            .entry((exit.shard, exit.resume, within))
            .or_default()
            .push(WalkRowV1 {
                variables,
                trail: exit.trail.map(trail_to_wire).transpose()?,
                candidate: exit.candidate,
                optional_origin,
            });
    }
    Ok(grouped
        .into_iter()
        .map(|((shard_id, resume, within), rows)| WalkExitV1 {
            shard_id,
            rows: WalkRowsV1 {
                resume,
                rows,
                within,
            },
        })
        .collect())
}

fn trail_to_wire(trail: Trail) -> Result<WalkTrailV1, PlanQueryError> {
    let list = |values: Option<Vec<Value>>| {
        values
            .map(|values| value_bytes(&Value::List(values)))
            .transpose()
    };
    Ok(WalkTrailV1 {
        arrival: trail.arrival,
        vertices: trail.vertices,
        vertex_values: list(trail.vertex_values)?,
        edges: list(trail.edges)?,
        hop_aux: list(trail.hop_aux)?,
        path: trail
            .path
            .map(|path| value_bytes(&Value::Path(path)))
            .transpose()?,
        origin: trail.origin,
        cost: trail.cost.as_ref().map(value_bytes).transpose()?,
    })
}

fn trail_from_wire(trail: WalkTrailV1) -> Result<Trail, PlanQueryError> {
    let list = |bytes: Option<Vec<u8>>| -> Result<Option<Vec<Value>>, PlanQueryError> {
        bytes
            .map(|bytes| match value_from_bytes(&bytes)? {
                Value::List(values) => Ok(values),
                _ => Err(not_a_trail()),
            })
            .transpose()
    };
    Ok(Trail {
        arrival: trail.arrival,
        vertices: trail.vertices,
        vertex_values: list(trail.vertex_values)?,
        edges: list(trail.edges)?,
        hop_aux: list(trail.hop_aux)?,
        path: trail
            .path
            .map(|bytes| match value_from_bytes(&bytes)? {
                Value::Path(path) => Ok(path),
                _ => Err(not_a_trail()),
            })
            .transpose()?,
        origin: trail.origin,
        cost: trail
            .cost
            .map(|bytes| value_from_bytes(&bytes))
            .transpose()?,
    })
}

fn not_a_trail() -> PlanQueryError {
    PlanQueryError::InvalidExpressionValue {
        expression: "walk carries a trail part of the wrong shape".into(),
    }
}

fn binding_to_wire(binding: &PlanBinding) -> Result<CarriedBindingV1, PlanQueryError> {
    Ok(match binding {
        PlanBinding::RemoteVertex(vertex) => CarriedBindingV1::Vertex(*vertex),
        PlanBinding::Value(value) => CarriedBindingV1::Value(value_bytes(value)?),
        PlanBinding::Carried(element) => CarriedBindingV1::Element(CarriedElementV1 {
            vertex: element.vertex(),
            element_id: value_bytes(element.element_id())?,
            labels: element.labels().to_vec(),
            properties: element
                .properties()
                .iter()
                .map(|(property, value)| {
                    Ok(CarriedPropertyV1 {
                        property: *property,
                        value: value_bytes(value)?,
                    })
                })
                .collect::<Result<_, PlanQueryError>>()?,
            value: value_bytes(element.value())?,
        }),
        PlanBinding::Vertex(_)
        | PlanBinding::Edge(_)
        | PlanBinding::EdgeGroup(_)
        | PlanBinding::VertexGroup(_)
        | PlanBinding::Path(_)
        | PlanBinding::PathGroup(_) => {
            return Err(PlanQueryError::UnsupportedOp(
                "walk exit holds an element it did not carry",
            ));
        }
    })
}

/// Rows another shard handed to this one, as rows of `plan`, with where they resume and what
/// they carry besides ([`WalkCarry`]).
///
/// A vertex of this shard becomes a vertex binding again; a row whose vertex is gone here is
/// dropped, as a walk drops a row whose vertex it cannot read. When the rows finish a hop, its
/// destination takes the shape the expand gives a destination it reaches here.
///
/// # Errors
///
/// Returns [`PlanQueryError::InvalidExpressionValue`] for a value that does not decode or a
/// resume point past the plan.
pub(crate) fn rows_from_wire(
    store: &GraphStore,
    execution: &crate::gql_execution_context::GqlExecutionContext,
    plan: &PhysicalPlan,
    walk: WalkRowsV1,
) -> Result<(WalkResumeV1, Vec<PlanRow>, WalkCarry), PlanQueryError> {
    let own = store.federation_routing().map(|routing| routing.shard_id);
    // The ops the resume point counts in: the plan's, or an optional match's pattern (ADR 0167).
    let scope = match walk.within {
        None => plan.ops(),
        Some(at) => match usize::try_from(at).ok().and_then(|at| plan.ops().get(at)) {
            Some(PlanOp::OptionalMatch { sub_plan }) => sub_plan.as_slice(),
            _ => {
                return Err(PlanQueryError::InvalidExpressionValue {
                    expression: format!("walk resumes inside op {at}, which is no optional match"),
                });
            }
        },
    };
    let hop = match walk.resume {
        WalkResumeV1::FinishingHop(op) => {
            let op = usize::try_from(op)
                .ok()
                .and_then(|op| scope.get(op))
                .filter(|op| walks_from_source(op))
                .ok_or_else(|| PlanQueryError::InvalidExpressionValue {
                    expression: format!("walk finishes a hop at op {op}, which is no expand"),
                })?;
            let common = expand_common(op);
            Some((common.dst, common.dst_property_projection))
        }
        WalkResumeV1::Before(_)
        | WalkResumeV1::Extending(_)
        | WalkResumeV1::Searching(_)
        | WalkResumeV1::Grouping(_)
        | WalkResumeV1::Joining(_) => None,
        WalkResumeV1::Spread(_) => {
            return Err(PlanQueryError::InvalidExpressionValue {
                expression: "rows spread to every shard reach a shard only as joining rows".into(),
            });
        }
        WalkResumeV1::Candidate(_) => {
            return Err(PlanQueryError::InvalidExpressionValue {
                expression: "a shortest-path candidate runs on only once the Router chose it"
                    .into(),
            });
        }
        WalkResumeV1::Padding(_) | WalkResumeV1::Matched(_) => {
            return Err(PlanQueryError::InvalidExpressionValue {
                expression: "an optional match's paddings and matches are the Router's to settle"
                    .into(),
            });
        }
        // Rows to write: the write's read prefix ended before this op (ADR 0168).
        WalkResumeV1::Writing(_) => None,
    };
    let extending = matches!(
        walk.resume,
        WalkResumeV1::Extending(_) | WalkResumeV1::Searching(_)
    );
    let searching = matches!(walk.resume, WalkResumeV1::Searching(_));
    let grouping = matches!(walk.resume, WalkResumeV1::Grouping(_));
    let mut rows = Vec::with_capacity(walk.rows.len());
    let mut trails = Vec::new();
    let mut groups: Vec<(WalkCandidateV1, usize)> = Vec::new();
    let mut origins = Vec::new();
    'rows: for WalkRowV1 {
        variables,
        trail,
        candidate,
        optional_origin,
    } in walk.rows
    {
        let origin = match (walk.within, optional_origin) {
            (Some(_), Some(origin)) => Some(origin),
            (None, None) => None,
            _ => {
                return Err(PlanQueryError::InvalidExpressionValue {
                    expression: "walk rows name their optional match's origin only inside it"
                        .into(),
                });
            }
        };
        let candidate = match (grouping, candidate) {
            (true, Some(candidate)) => Some(candidate),
            (false, _) => None,
            (true, None) => {
                return Err(PlanQueryError::InvalidExpressionValue {
                    expression: "walk gathers paths without their group".into(),
                });
            }
        };
        let trail = match (extending, trail) {
            (true, Some(trail)) if trail.origin.is_some() == searching => {
                Some(trail_from_wire(trail)?)
            }
            (false, None) => None,
            _ => {
                return Err(PlanQueryError::InvalidExpressionValue {
                    expression: "walk rows carry trails only when they extend paths".into(),
                });
            }
        };
        let mut row = super::super::row::empty_row_for_plan(plan);
        for CarriedVariableV1 { variable, binding } in variables {
            let here = |vertex: GlobalVertexId| {
                (Some(vertex.shard_id) == own).then(|| store.resolve_local_vertex(vertex))
            };
            let binding = match binding {
                CarriedBindingV1::Vertex(vertex) => match here(vertex) {
                    Some(Some(local)) => PlanBinding::Vertex(local),
                    Some(None) => continue 'rows,
                    None => PlanBinding::RemoteVertex(vertex),
                },
                CarriedBindingV1::Element(element) => match element.vertex.and_then(here) {
                    Some(Some(local)) => PlanBinding::Vertex(local),
                    Some(None) => continue 'rows,
                    None => PlanBinding::Carried(Arc::new(element_from_wire(element)?)),
                },
                CarriedBindingV1::Value(bytes) => PlanBinding::Value(value_from_bytes(&bytes)?),
            };
            let binding = match (&hop, &binding) {
                (Some((dst, projection)), PlanBinding::Vertex(local))
                    if dst.as_ref() == variable.as_str() =>
                {
                    super::vertex_binding_for_projection(store, execution, *local, *projection)?
                }
                _ => binding,
            };
            row.introduce(variable, binding)?;
        }
        rows.push(row);
        trails.extend(trail);
        origins.extend(origin);
        if let Some(candidate) = candidate {
            match groups.last_mut() {
                Some((last, size))
                    if last.origin == candidate.origin && last.dst == candidate.dst =>
                {
                    *size += 1;
                }
                _ => groups.push((candidate, 1)),
            }
        }
    }
    let carry = match walk.within {
        Some(at) => WalkCarry::Within {
            at,
            origins,
            trails,
        },
        None if grouping => WalkCarry::Groups(groups.into_iter().map(|(_, size)| size).collect()),
        None => WalkCarry::Trails(trails),
    };
    Ok((walk.resume, rows, carry))
}

/// What rows another shard handed over bring besides their variables.
#[derive(Clone, Debug)]
pub(crate) enum WalkCarry {
    /// For [`WalkResumeV1::Extending`] and [`WalkResumeV1::Searching`], each row's trail; none
    /// otherwise.
    Trails(Vec<Trail>),
    /// For [`WalkResumeV1::Grouping`], how many rows in a row make each group.
    Groups(Vec<usize>),
    /// For rows inside the pattern of the optional match at op `at` (ADR 0167): each row's
    /// origin, and its trail when it extends a path.
    Within {
        at: u32,
        origins: Vec<Vec<u8>>,
        trails: Vec<Trail>,
    },
}

fn element_from_wire(element: CarriedElementV1) -> Result<CarriedElement, PlanQueryError> {
    Ok(CarriedElement::new(
        element.vertex,
        value_from_bytes(&element.element_id)?,
        element.labels,
        element
            .properties
            .into_iter()
            .map(|property| Ok((property.property, value_from_bytes(&property.value)?)))
            .collect::<Result<_, PlanQueryError>>()?,
        value_from_bytes(&element.value)?,
    ))
}

fn value_bytes(value: &Value) -> Result<Vec<u8>, PlanQueryError> {
    value
        .to_binary_bytes()
        .map_err(|error| PlanQueryError::InvalidExpressionValue {
            expression: format!("walk carries a value with no binary form: {error}"),
        })
}

fn value_from_bytes(bytes: &[u8]) -> Result<Value, PlanQueryError> {
    Value::from_binary_bytes_with_extensions(bytes, &IcExtensionBinaryDecode::INSTANCE).map_err(
        |error| PlanQueryError::InvalidExpressionValue {
            expression: format!("walk carries a value that does not decode: {error}"),
        },
    )
}

mod optional;
mod shortest;
mod writing;

pub(crate) use shortest::{Destination, DestinationScan, destination_scan};
pub(crate) use writing::writing_exits;
#[cfg(test)]
mod tests;
