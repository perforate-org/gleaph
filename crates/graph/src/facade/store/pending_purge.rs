//! The read gate for detaching vertices: a vertex whose `DETACH DELETE` began and whose incident
//! edges deferred maintenance is still removing (ADR 0021).
//!
//! Until the detach drains, the vertex's surviving back-edges are still at its neighbours. The
//! read path hides them, preserving the ADR 0017 invariant in its refined form: a deleted vertex
//! has no *visible* incident edges. Which vertices are detaching is the topology's own state
//! (`VertexState::Detaching`, ADR 0136), so nothing else records it.

use gleaph_graph_kernel::entry::VertexId;

use super::GraphStore;
use crate::facade::topology::{vertex, work};

impl GraphStore {
    /// Whether any vertex is detaching. When `false`, the edge-read gate is inert and callers
    /// skip per-edge filtering entirely.
    pub(crate) fn has_pending_vertex_purges(&self) -> bool {
        work::any_detaching()
    }

    /// Whether `vertex_id` is detaching.
    pub(crate) fn vertex_is_pending_purge(&self, vertex_id: VertexId) -> bool {
        vertex::state(vertex_id) == Some(vertex::VertexState::Detaching)
    }
}

#[cfg(feature = "canbench")]
impl GraphStore {
    /// Puts `vertex_id` in the state a `DETACH DELETE` leaves it in before deferred maintenance
    /// runs: the read gate hides its edges while its detach is pending.
    pub(crate) fn begin_detach_for_bench(&self, vertex_id: VertexId) {
        crate::facade::topology::change::begin_vertex_delete(vertex_id).expect("begin delete");
    }
}

/// Read-gate predicate: whether an edge whose counterpart is `vertex_id` must be hidden because
/// that vertex is detaching (ADR 0021).
///
/// Short-circuits on a heap flag when no vertex is detaching, so steady state costs one branch.
/// Stateless entry point so the query executor's `ExpandDst::from_edge` chokepoint can gate
/// every edge-yield without threading a `GraphStore`.
pub(crate) fn vertex_hidden_by_pending_purge(vertex_id: VertexId) -> bool {
    work::any_detaching() && vertex::state(vertex_id) == Some(vertex::VertexState::Detaching)
}
