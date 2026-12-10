//! Stable edge handle (owner vertex, wire label, slot index).

use crate::facade::stable::edge_properties::PropertyEdge;
use crate::facade::topology::CanonicalEdgeOccurrence;
use crate::facade::topology::counterpart::CanonicalHalf;
use gleaph_graph_kernel::entry::{
    Edge, EdgeOrientation, EdgeSlotIndex, TaggedEdgeLabelId, VertexId, VertexRef,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Names one edge by where its canonical (forward, owner-side) record lives.
///
/// The handle stays valid while the edge is live; it is the key of the edge's sidecar
/// properties.
pub struct EdgeHandle {
    /// Vertex whose forward row holds the record (the source, or the canonical owner of an
    /// undirected edge).
    pub owner_vertex_id: VertexId,
    /// Wire label bucket, which also encodes directedness.
    pub label_id: TaggedEdgeLabelId,
    /// The edge's other end, as the owner's forward row holds it.
    pub target: VertexRef,
    /// Logical slot of the record within the bucket.
    pub slot_index: EdgeSlotIndex,
}

impl EdgeHandle {
    pub(crate) fn at_slot(
        owner_vertex_id: VertexId,
        label_id: TaggedEdgeLabelId,
        target: VertexRef,
        slot_index: impl Into<EdgeSlotIndex>,
    ) -> Self {
        Self {
            owner_vertex_id,
            label_id,
            target,
            slot_index: slot_index.into(),
        }
    }

    /// The handle of the row `edge` that `owner_vertex_id`'s `label_id` bucket holds.
    pub(crate) fn of_row(
        owner_vertex_id: VertexId,
        label_id: TaggedEdgeLabelId,
        edge: &Edge,
    ) -> Self {
        Self {
            owner_vertex_id,
            label_id,
            target: edge.target,
            slot_index: edge.edge_slot_index,
        }
    }

    /// The handle, owned by `owner_vertex_id`, of the edge whose row `edge` was read at
    /// `row_vertex_id`: the row's own other end when the row is the owner's, else the row's
    /// vertex.
    pub(crate) fn seen_from(
        row_vertex_id: VertexId,
        owner_vertex_id: VertexId,
        edge: &Edge,
    ) -> Self {
        Self {
            owner_vertex_id,
            label_id: TaggedEdgeLabelId::from_raw(edge.label_id),
            target: if owner_vertex_id == row_vertex_id {
                edge.target
            } else {
                VertexRef::local(row_vertex_id)
            },
            slot_index: edge.edge_slot_index,
        }
    }

    /// The other end of this edge as the row at `row_vertex_id` holds it.
    pub(crate) fn row_target(self, row_vertex_id: VertexId) -> VertexRef {
        if self.owner_vertex_id == row_vertex_id {
            self.target
        } else {
            VertexRef::local(self.owner_vertex_id)
        }
    }

    /// The handle of the canonical half `canonical`.
    pub(crate) fn of_canonical(canonical: impl Into<CanonicalHalf>) -> Self {
        let canonical = canonical.into();
        Self {
            owner_vertex_id: canonical.owner_vertex_id,
            label_id: canonical.label_id,
            target: canonical.target,
            slot_index: canonical.slot_index,
        }
    }

    /// The edge as the property store names it.
    pub(crate) fn property_edge(self) -> PropertyEdge {
        PropertyEdge::new(
            self.owner_vertex_id,
            self.label_id.raw(),
            self.target,
            self.slot_index.raw(),
        )
    }

    /// Build a LARA [`CanonicalEdgeOccurrence`] from this handle and an orientation.
    pub(crate) fn occurrence(self, orientation: EdgeOrientation) -> CanonicalEdgeOccurrence {
        CanonicalEdgeOccurrence {
            orientation,
            owner_vertex_id: self.owner_vertex_id,
            label_id: self.label_id,
            target: self.target,
            slot_index: self.slot_index,
        }
    }
}
