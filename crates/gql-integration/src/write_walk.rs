//! Which writes walk their read prefix across shards before writing (ADR 0168).
//!
//! The Router and the Graph decide this from the plan alone, so both read it here: the Router to
//! walk the prefix before it dispatches the write, the Graph to refuse a walk it cannot finish.

use leaph_gql_planner::plan::PlanOp;

/// Whether `op` changes the graph: the ops a write's tail starts with.
#[must_use]
pub fn is_mutation_op(op: &PlanOp) -> bool {
    matches!(
        op,
        PlanOp::InsertVertex { .. }
            | PlanOp::InsertEdge { .. }
            | PlanOp::SetProperties { .. }
            | PlanOp::RemoveProperties { .. }
            | PlanOp::DeleteVertex { .. }
            | PlanOp::DetachDeleteVertex { .. }
            | PlanOp::DeleteEdge { .. }
            | PlanOp::Merge { .. }
    )
}

/// The number of leading ops that only read: the write's tail starts at the first op the mutation
/// executor owns (a mutation op, a Gleaph-finalize `CALL`, or a `USE GRAPH` sub-plan).
#[must_use]
pub fn read_prefix_len(ops: &[PlanOp]) -> usize {
    ops.iter()
        .position(|op| {
            is_mutation_op(op)
                || matches!(
                    op,
                    PlanOp::CallProcedure { .. }
                        | PlanOp::UseGraph {
                            sub_plan: Some(_),
                            ..
                        }
                )
        })
        .unwrap_or(ops.len())
}

/// Whether a write's tail can take rows its read prefix walked across shards: it only writes the
/// elements a row binds and shapes its rows, with no pattern of its own to match.
#[must_use]
pub fn writes_after_walk(tail: &[PlanOp]) -> bool {
    tail.iter().all(|op| {
        matches!(
            op,
            PlanOp::InsertVertex { .. }
                | PlanOp::InsertEdge { .. }
                | PlanOp::SetProperties { .. }
                | PlanOp::RemoveProperties { .. }
                | PlanOp::DeleteVertex { .. }
                | PlanOp::DetachDeleteVertex { .. }
                | PlanOp::DeleteEdge { .. }
                | PlanOp::Project { .. }
                | PlanOp::KeepBindings { .. }
        )
    })
}

/// Where the read prefix of a write over a graph of several shards ends, when the write walks it
/// across shards before writing: the prefix may reach other shards' vertices (an expand, a
/// shortest path, a join or an optional match) and the tail can take what it walked.
#[must_use]
pub fn walks_before_write(ops: &[PlanOp]) -> Option<usize> {
    let prefix = read_prefix_len(ops);
    let (read, tail) = ops.split_at_checked(prefix)?;
    let crosses = read.iter().any(|op| {
        matches!(
            op,
            PlanOp::Expand { .. }
                | PlanOp::ExpandFilter { .. }
                | PlanOp::ShortestPath { .. }
                | PlanOp::OptionalMatch { .. }
                | PlanOp::CartesianProduct { .. }
                | PlanOp::HashJoin { .. }
        )
    });
    (prefix > 0 && !tail.is_empty() && crosses && writes_after_walk(tail)).then_some(prefix)
}
