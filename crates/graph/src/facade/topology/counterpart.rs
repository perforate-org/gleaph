//! An edge's two halves: which is canonical, and where the other one is.
//!
//! A directed edge's canonical half is its forward (source) one; an undirected edge's is the one
//! at [`canonical_undirected_owner`], the larger vertex id. The other half is at the other end,
//! with the same rank. A rank past the edges to that end reads as no edge, so a stale handle fails
//! closed.

use gleaph_graph_kernel::entry::{
    EdgeOrientation, EdgeSlotIndex, TaggedEdgeLabelId, VertexId, VertexRef,
};

use super::parallel::Group;
use super::{CanonicalEdgeOccurrence, CounterpartLookupError, Half, with_graph};

/// The canonical half of an edge: its owner, label, other end and slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CanonicalHalf {
    pub owner_vertex_id: VertexId,
    pub label_id: TaggedEdgeLabelId,
    pub target: VertexRef,
    pub slot_index: EdgeSlotIndex,
}

impl From<CanonicalEdgeOccurrence> for CanonicalHalf {
    fn from(occurrence: CanonicalEdgeOccurrence) -> Self {
        Self {
            owner_vertex_id: occurrence.owner_vertex_id,
            label_id: occurrence.label_id,
            target: occurrence.target,
            slot_index: occurrence.slot_index,
        }
    }
}

/// The endpoint that holds an undirected edge's canonical half: the larger vertex id, as
/// lara-graph's rule has it for two local ends.
pub(crate) fn canonical_undirected_owner(a: VertexId, b: VertexId) -> VertexId {
    if u32::from(a) >= u32::from(b) { a } else { b }
}

/// The canonical half of a resolved pair, with no read: for a directed label the forward half,
/// for an undirected one the half at [`canonical_undirected_owner`].
pub(crate) fn canonical_from_counterpart(
    source: CanonicalEdgeOccurrence,
    counterpart: CanonicalEdgeOccurrence,
) -> CanonicalHalf {
    let canonical = if source.label_id.is_directed() {
        match source.orientation {
            EdgeOrientation::Forward => source,
            EdgeOrientation::Reverse => counterpart,
        }
    } else if canonical_undirected_owner(source.owner_vertex_id, counterpart.owner_vertex_id)
        == source.owner_vertex_id
    {
        source
    } else {
        counterpart
    };
    canonical.into()
}

/// Whether an edge is at `half`.
fn holds(half: Half) -> bool {
    with_graph(|graph| Group::read(graph, half.owner, half.bucket, half.other).len() > half.rank)
}

/// The canonical half of the edge `occurrence` names.
pub(crate) fn canonical_of(
    occurrence: CanonicalEdgeOccurrence,
) -> Result<CanonicalHalf, CounterpartLookupError> {
    let half = Half::of(occurrence);
    if !holds(half) {
        return Err(CounterpartLookupError::SourceNotFound(occurrence));
    }
    Ok(half.canonical().occurrence().into())
}

/// The other half of the edge `occurrence` names (itself for an undirected self-loop).
pub(crate) fn counterpart_of(
    occurrence: CanonicalEdgeOccurrence,
) -> Result<CanonicalEdgeOccurrence, CounterpartLookupError> {
    let half = Half::of(occurrence);
    if !holds(half) {
        return Err(CounterpartLookupError::SourceNotFound(occurrence));
    }
    Ok(half.counterpart().occurrence())
}
