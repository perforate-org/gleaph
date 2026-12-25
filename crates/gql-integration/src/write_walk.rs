//! Which writes walk their read prefix across shards before writing (ADR 0168).
//!
//! The Router and the Graph decide this from the plan alone, so both read it here: the Router to
//! walk the prefix before it dispatches the write, the Graph to refuse a walk it cannot finish.

use leaph_gql::types::EdgeDirection;
use leaph_gql_planner::plan::{MergeBy, PlanOp};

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
/// elements a row binds and shapes its rows. The one pattern it may match is a `MERGE` of an edge
/// between two vertices the row binds (ADR 0171), which the edge's home shard reads and writes.
#[must_use]
pub fn writes_after_walk(tail: &[PlanOp]) -> bool {
    tail.iter().enumerate().all(|(at, op)| match op {
        PlanOp::Merge {
            by: MergeBy::Pattern,
            matcher,
            on_match,
            on_create,
        } => {
            let bound_ends = merged_edge(matcher).is_some()
                && !on_create
                    .iter()
                    .any(|op| matches!(op, PlanOp::InsertVertex { .. }));
            // ADR 0172: a MERGE that creates its far end is read by the walk itself, so it
            // must start the tail.
            let new_end = at == 0 && merged_new_end(op).is_some();
            (bound_ends || new_end) && writes_after_walk(on_match) && writes_after_walk(on_create)
        }
        _ => matches!(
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
        ),
    })
}

/// The edge a `MERGE` pattern `matcher` names between its two ends, when the pattern is one
/// edge of one hop and one direction (right, left or undirected) that binds nothing but the edge
/// and its ends, and filters neither end: the
/// shape the edge's home shard can read from whichever end it holds (ADR 0171). The ends must be
/// bound before the `MERGE` for it to cross shards; `writes_after_walk` checks that `ON CREATE`
/// inserts no vertex.
#[must_use]
pub fn merged_edge(matcher: &[PlanOp]) -> Option<&PlanOp> {
    let [op] = matcher else { return None };
    let plain_hop = |var_len: &Option<_>, direction: &EdgeDirection, extras: [&Option<_>; 4]| {
        var_len.is_none()
            && matches!(
                direction,
                EdgeDirection::PointingRight
                    | EdgeDirection::PointingLeft
                    | EdgeDirection::Undirected
            )
            && extras.iter().all(|extra| extra.is_none())
    };
    let one_edge = match op {
        PlanOp::Expand {
            var_len,
            direction,
            hop_aux_binding,
            near_group_var,
            far_group_var,
            path_var,
            ..
        } => plain_hop(
            var_len,
            direction,
            [hop_aux_binding, near_group_var, far_group_var, path_var],
        ),
        PlanOp::ExpandFilter {
            var_len,
            direction,
            hop_aux_binding,
            near_group_var,
            far_group_var,
            path_var,
            dst_filter,
            ..
        } => {
            dst_filter.is_empty()
                && plain_hop(
                    var_len,
                    direction,
                    [hop_aux_binding, near_group_var, far_group_var, path_var],
                )
        }
        _ => false,
    };
    one_edge.then_some(op)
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
    let crosses = crosses || walked_read_tail(tail).is_some();
    (prefix > 0 && !tail.is_empty() && crosses && writes_after_walk(tail)).then_some(prefix)
}

/// Whether `ops` read no graph (`FOR`, `LET`, `FILTER`): every shard yields the same rows from
/// them, in the same order.
#[must_use]
pub fn reads_no_graph(ops: &[PlanOp]) -> bool {
    ops.iter().all(|op| {
        matches!(
            op,
            PlanOp::For { .. } | PlanOp::Let { .. } | PlanOp::Filter { .. }
        )
    })
}

/// Whether a vertex `MERGE` over a graph of several shards can run across them (ADR 0170): one
/// plan whose read prefix reads no graph (`FOR`, `LET`, `FILTER`), so every shard yields the same
/// rows in the same order, then a single `MERGE` whose pattern is one vertex scan with filters on
/// it. The Router asks every shard which rows match before it writes, and only the latest shard
/// creates the rows no shard matched.
#[must_use]
pub fn merges_across(ops: &[PlanOp]) -> bool {
    let (prefix, tail) = ops.split_at(read_prefix_len(ops));
    let reads_no_graph = reads_no_graph(prefix);
    let Some((
        PlanOp::Merge {
            by: MergeBy::Pattern,
            matcher,
            on_match,
            on_create,
        },
        rest,
    )) = tail.split_first()
    else {
        return false;
    };
    let one_vertex = matches!(matcher.split_first(), Some((PlanOp::NodeScan { .. }, filters))
        if filters.iter().all(|op| matches!(op, PlanOp::PropertyFilter { .. } | PlanOp::Filter { .. })));
    let merges_once = on_match
        .iter()
        .chain(on_create)
        .chain(rest)
        .all(|op| !matches!(op, PlanOp::Merge { .. }));
    reads_no_graph && one_vertex && merges_once
}

/// The pattern of a `MERGE` of one edge from a vertex the row binds to a vertex it creates when
/// nothing matches (ADR 0172): one hop in one direction, which may filter its far end, whose
/// `ON CREATE` inserts that far end. The walk reads such a pattern across shards as an optional
/// match before anything is written ([`walked_read_tail`]).
#[must_use]
pub fn merged_new_end(merge: &PlanOp) -> Option<&[PlanOp]> {
    let PlanOp::Merge {
        by: MergeBy::Pattern,
        matcher,
        on_create,
        ..
    } = merge
    else {
        return None;
    };
    let [op] = matcher.as_slice() else {
        return None;
    };
    let plain = match op {
        PlanOp::Expand {
            var_len,
            direction,
            hop_aux_binding,
            near_group_var,
            far_group_var,
            path_var,
            ..
        }
        | PlanOp::ExpandFilter {
            var_len,
            direction,
            hop_aux_binding,
            near_group_var,
            far_group_var,
            path_var,
            ..
        } => {
            var_len.is_none()
                && matches!(
                    direction,
                    EdgeDirection::PointingRight
                        | EdgeDirection::PointingLeft
                        | EdgeDirection::Undirected
                )
                && [hop_aux_binding, near_group_var, far_group_var, path_var]
                    .iter()
                    .all(|extra| extra.is_none())
        }
        _ => false,
    };
    let (_, _, dst, _) = hop(op)?;
    let creates_far_end = on_create.iter().any(|op| {
        matches!(op, PlanOp::InsertVertex { variable: Some(variable), .. } if variable.as_ref() == dst)
    });
    (plain && creates_far_end).then_some(matcher.as_slice())
}

/// The ops a write's walk reads after its read prefix: an optional match of the pattern of a
/// `MERGE` that creates its far end and starts the tail (ADR 0172), or none.
#[must_use]
pub fn walked_read_tail(tail: &[PlanOp]) -> Option<PlanOp> {
    let matcher = merged_new_end(tail.first()?)?;
    Some(PlanOp::OptionalMatch {
        sub_plan: matcher.to_vec(),
    })
}

/// The ends, edge and direction of a one-hop expand: `(src, edge, dst, direction)`.
#[must_use]
pub fn hop(op: &PlanOp) -> Option<(&str, &str, &str, EdgeDirection)> {
    match op {
        PlanOp::Expand {
            src,
            edge,
            dst,
            direction,
            ..
        }
        | PlanOp::ExpandFilter {
            src,
            edge,
            dst,
            direction,
            ..
        } => Some((src, edge, dst, *direction)),
        _ => None,
    }
}
