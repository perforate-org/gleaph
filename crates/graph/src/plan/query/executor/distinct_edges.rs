//! `DistinctEdges`: edge-disjointness for `DIFFERENT EDGES`, `TRAIL` and Cypher's relationship
//! uniqueness (ISO/IEC 39075:2024 4.11.9).

use leaph_gql_planner::plan::Str;

use crate::facade::{EdgeHandle, GraphStore};

use super::super::error::PlanQueryError;
use super::super::row::PlanRow;
use super::{EdgeBinding, PlanBinding};

/// Whether `row` binds every edge at most once across `edges`.
///
/// An edge variable contributes its edge; a group variable (variable-length) contributes every
/// edge of its walk. Unbound variables (an optional match that found nothing) contribute none.
/// Edges compare by their canonical handle, so a reverse or undirected traversal of an edge
/// counts as the same edge as its forward one.
pub(super) fn binds_distinct_edges(
    store: &GraphStore,
    row: &PlanRow,
    edges: &[Str],
) -> Result<bool, PlanQueryError> {
    let mut seen: Vec<EdgeHandle> = Vec::new();
    for name in edges {
        let bound: &[EdgeBinding] = match row.get(name.as_ref()) {
            Some(PlanBinding::Edge(edge)) => std::slice::from_ref(edge),
            Some(PlanBinding::EdgeGroup(group)) => group,
            _ => &[],
        };
        for edge in bound {
            let handle = edge.resolved_canonical_handle(store)?;
            if seen.contains(&handle) {
                return Ok(false);
            }
            seen.push(handle);
        }
    }
    Ok(true)
}
