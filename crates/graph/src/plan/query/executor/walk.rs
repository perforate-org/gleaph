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
    CarriedBindingV1, CarriedElementV1, CarriedPropertyV1, CarriedVariableV1, WalkExitV1,
    WalkResumeV1, WalkRowsV1,
};
use leaph_gql::Value;
use leaph_gql_planner::PhysicalPlan;
use leaph_gql_planner::plan::PlanOp;

use super::super::error::PlanQueryError;
use super::super::row::PlanRow;
use super::context::ExecuteCtx;
use super::expand::{ForeignDsts, execute_expand, expand_common};
use super::{CarriedElement, PlanBinding, execute_ops_from, row_matches_all};
use crate::facade::GraphStore;
use crate::plan::seed_anchor::{WalkEntry, WalkFrom};

/// A row that leaves this shard, and where it resumes there.
#[derive(Debug)]
pub(crate) struct WalkExit {
    pub(crate) shard: ShardId,
    pub(crate) resume: WalkResumeV1,
    pub(crate) row: PlanRow,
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
    if from.entry == WalkEntry::FinishingHop {
        let op = ops
            .first()
            .ok_or(PlanQueryError::UnsupportedOp("walk resumes past the plan"))?;
        rows = finish_hop(ctx, op, rows)?;
        done = 1;
    }
    let mut at = done;
    // A scan pairs rows with this shard's vertices, so it runs only before the walk can stop a row.
    let mut scans = Scans::Lead;
    while let Some(op) = ops.get(at) {
        if walks_from_source(op) {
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
                    )?),
                    None => here.push(row),
                }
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
    })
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
        PlanOp::PropertyFilter { .. } | PlanOp::Filter { .. } | PlanOp::Let { .. }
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
    let mut grouped: BTreeMap<(ShardId, WalkResumeV1), Vec<Vec<CarriedVariableV1>>> =
        BTreeMap::new();
    for exit in exits {
        let mut row = Vec::new();
        for (variable, binding) in exit.row.iter() {
            row.push(CarriedVariableV1 {
                variable: variable.to_owned(),
                binding: binding_to_wire(binding)?,
            });
        }
        grouped
            .entry((exit.shard, exit.resume))
            .or_default()
            .push(row);
    }
    Ok(grouped
        .into_iter()
        .map(|((shard_id, resume), rows)| WalkExitV1 {
            shard_id,
            rows: WalkRowsV1 { resume, rows },
        })
        .collect())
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

/// Rows another shard handed to this one, as rows of `plan`, with where they resume.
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
) -> Result<(WalkResumeV1, Vec<PlanRow>), PlanQueryError> {
    let own = store.federation_routing().map(|routing| routing.shard_id);
    let hop = match walk.resume {
        WalkResumeV1::FinishingHop(op) => {
            let op = usize::try_from(op)
                .ok()
                .and_then(|op| plan.ops().get(op))
                .filter(|op| walks_from_source(op))
                .ok_or_else(|| PlanQueryError::InvalidExpressionValue {
                    expression: format!("walk finishes a hop at op {op}, which is no expand"),
                })?;
            let common = expand_common(op);
            Some((common.dst, common.dst_property_projection))
        }
        WalkResumeV1::Before(_) => None,
    };
    let mut rows = Vec::with_capacity(walk.rows.len());
    'rows: for variables in walk.rows {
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
    }
    Ok((walk.resume, rows))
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

#[cfg(test)]
mod tests;
