//! Which edges of a batch have a rank that something keeps.
//!
//! Outside the topology store an edge is named by its rank among its parallel edges: its
//! properties and its postings are keyed by it. An edge with neither, that also moves no such
//! edge to another rank, can be inserted without learning its rank.

use gleaph_graph_kernel::entry::{EdgeDirectedness, TaggedEdgeLabelId};
use rapidhash::RapidHashMap;

use super::helpers::{edge_storage_label, lara_label};
use crate::facade::batch_placement::{BatchEdgeInput, BatchEdgeTarget};
use crate::facade::stable::EDGE_PROPERTIES;
use crate::facade::stable::edge_properties::EdgePropertyStore;
use crate::facade::topology::insert::{EdgeEnds, NewEdge, joined};
use crate::index::catalog_context::per_vertex_edge_memberships;
use crate::property::InlineIndexing;

/// Whether an index posts every new edge of a label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Posting {
    EachEdge,
    None,
}

/// What keeps ranks, as one message's index catalog has it.
#[derive(Default)]
pub(crate) struct RankKeepers {
    postings: RapidHashMap<TaggedEdgeLabelId, Posting>,
}

impl RankKeepers {
    /// `edge` as the topology store takes it, if nothing keeps its rank or one it moves.
    ///
    /// The answer holds when the edges before it in the batch that are unranked too are not
    /// inserted yet: they have no properties a move would take along.
    pub(crate) fn unranked<'a>(&mut self, edge: &'a BatchEdgeInput) -> Option<NewEdge<'a>> {
        let BatchEdgeTarget::Local(target) = edge.target else {
            return None;
        };
        if !edge.initial_edge_properties.is_empty() {
            return None;
        }
        let source = edge.source_vertex_id;
        let (ends, directedness) = if edge.directed {
            (
                EdgeEnds::Directed { source, target },
                EdgeDirectedness::Directed,
            )
        } else {
            (
                EdgeEnds::Undirected {
                    a: source,
                    b: target,
                },
                EdgeDirectedness::Undirected,
            )
        };
        let label = lara_label(edge_storage_label(edge.catalog_label, directedness));
        let value = edge.inline_property_bytes.as_slice();
        let kept = self.posting(label) == Posting::EachEdge || moves_properties(ends, label, value);
        (!kept).then_some(NewEdge { ends, label, value })
    }

    fn posting(&mut self, label: TaggedEdgeLabelId) -> Posting {
        *self.postings.entry(label).or_insert_with(|| {
            if per_vertex_edge_memberships(label.raw()).is_empty()
                && InlineIndexing::of(label.raw()).is_none()
            {
                Posting::None
            } else {
                Posting::EachEdge
            }
        })
    }
}

/// Whether an edge carrying `value` may move a parallel edge that has properties. Parallel edges
/// are ranked by value and equal ones by age, so one without a value goes last and moves none.
fn moves_properties(ends: EdgeEnds, label: TaggedEdgeLabelId, value: &[u8]) -> bool {
    !value.is_empty()
        && !EDGE_PROPERTIES.with_borrow(EdgePropertyStore::is_empty)
        && joined(ends, label)
}
