//! Inserting an edge: both halves, at the source and target of a directed edge or at both ends of
//! an undirected one, with the inline value its label's width takes.
//!
//! The label's width is declared the first time a value of it is stored (Decision 7).

use gleaph_graph_kernel::entry::{MAX_EDGE_INLINE_PROPERTY_BYTES, TaggedEdgeLabelId, VertexId};
use lara_graph::low_level::{Edge, LowLevel, LowLevelMut, Width};
use lara_graph::{Direction, EdgeLabel, MAX_WIDTH};

use super::change::{self, SlotMoves};
use super::counterpart::CanonicalHalf;
use super::parallel::{self, Group};
use super::{Bucket, Half, Store, TopologyError, node, vertex_of, with_graph, with_graph_mut};

/// The two ends of a new edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EdgeEnds {
    Directed { source: VertexId, target: VertexId },
    Undirected { a: VertexId, b: VertexId },
}

const _: () = assert!(
    MAX_EDGE_INLINE_PROPERTY_BYTES <= MAX_WIDTH as usize,
    "the schema refuses the inline values the store cannot hold"
);

/// Gives `label` inline values of `width` bytes, if it has none yet; a different width already
/// declared fails with [`TopologyError::WidthConflict`]. Directed and undirected edges of a
/// catalog label share its width.
pub(crate) fn ensure_value_width(
    label: TaggedEdgeLabelId,
    width: u16,
) -> Result<(), TopologyError> {
    with_graph_mut(|graph| declare(graph, EdgeLabel::new(label.label_index()), width))
}

fn declare(graph: &mut Store, label: EdgeLabel, width: u16) -> Result<(), TopologyError> {
    if width == 0 {
        return Ok(());
    }
    let declared = u16::from(LowLevel::new(graph).width(label).bytes());
    if declared == width {
        return Ok(());
    }
    let conflict = TopologyError::WidthConflict {
        label: label.id(),
        declared,
    };
    let width = u8::try_from(width)
        .ok()
        .filter(|&width| usize::from(width) <= MAX_EDGE_INLINE_PROPERTY_BYTES)
        .and_then(Width::new)
        .ok_or(TopologyError::WrongValueLength {
            label: label.id(),
            expected: MAX_EDGE_INLINE_PROPERTY_BYTES as u16,
            actual: usize::from(width),
        })?;
    if declared != 0 {
        return Err(conflict);
    }
    LowLevelMut::new(graph)
        .declare_width(label, width)
        .map_err(|_| conflict)
}

/// Fails unless `value` is as wide as `bucket`'s label declares.
pub(super) fn check_width(
    graph: &Store,
    bucket: Bucket,
    value: &[u8],
) -> Result<(), TopologyError> {
    let expected = parallel::width(graph, bucket);
    if value.len() == expected {
        return Ok(());
    }
    Err(TopologyError::WrongValueLength {
        label: bucket.label.id(),
        expected: u16::try_from(expected).unwrap_or(u16::MAX),
        actual: value.len(),
    })
}

/// The canonical half of the first edge of `label` between `ends`.
fn first_half(ends: EdgeEnds, label: EdgeLabel) -> Half {
    let (owner, direction, other) = match ends {
        EdgeEnds::Directed { source, target } => (source, Direction::Outgoing, target),
        EdgeEnds::Undirected { a, b } => (a, Direction::Undirected, b),
    };
    Half {
        owner: node(owner),
        bucket: Bucket { label, direction },
        other: node(other),
        rank: 0,
    }
    .canonical()
}

/// Whether there is an edge of `label` between `ends`.
pub(crate) fn joined(ends: EdgeEnds, label: TaggedEdgeLabelId) -> bool {
    let half = first_half(ends, EdgeLabel::new(label.label_index()));
    with_graph(|graph| parallel::holds(graph, half.owner, half.bucket, half.other, 0))
}

/// An edge to insert with others.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NewEdge<'a> {
    pub ends: EdgeEnds,
    pub label: TaggedEdgeLabelId,
    pub value: &'a [u8],
}

/// Inserts `edges` in order, each as [`insert_edge`] does, in one call of the store, which costs
/// less than one for each. It tells neither their ranks nor the shifts they made, so it is for
/// edges whose groups nothing outside the store names by rank.
///
/// On an error the edges before the one that failed stay inserted.
pub(crate) fn insert_unranked(edges: &[NewEdge<'_>]) -> Result<(), TopologyError> {
    with_graph_mut(|graph| {
        let mut checked = None;
        let mut added = Vec::with_capacity(edges.len());
        for &NewEdge { ends, label, value } in edges {
            let Half {
                owner,
                bucket,
                other,
                ..
            } = first_half(ends, EdgeLabel::new(label.label_index()));
            if checked != Some((bucket.label, value.len())) {
                declare(graph, bucket.label, wide(bucket.label, value)?)?;
                check_width(graph, bucket, value)?;
                checked = Some((bucket.label, value.len()));
            }
            added.push(match ends {
                EdgeEnds::Directed { .. } => Edge::with(owner, other, bucket.label, value),
                EdgeEnds::Undirected { .. } => {
                    Edge::undirected_with(owner, other, bucket.label, value)
                }
            });
        }
        LowLevelMut::new(graph).add_edges(&added).map_err(|failed| {
            let ends = edges[failed.index()].ends;
            let (EdgeEnds::Directed { source: owner, .. } | EdgeEnds::Undirected { a: owner, .. }) =
                ends;
            TopologyError::from_store(graph, failed.error(), owner)
        })
    })
}

/// The width of `value`, one of `label`.
fn wide(label: EdgeLabel, value: &[u8]) -> Result<u16, TopologyError> {
    u16::try_from(value.len()).map_err(|_| TopologyError::WrongValueLength {
        label: label.id(),
        expected: 0,
        actual: value.len(),
    })
}

/// Inserts an edge of `label` between `ends` carrying `value` in both halves, and returns its
/// canonical half and the rank shifts it made among its parallel edges. A nonempty `value` first
/// gives the label its width, if it has none.
pub(crate) fn insert_edge(
    ends: EdgeEnds,
    label: TaggedEdgeLabelId,
    value: &[u8],
) -> Result<(CanonicalHalf, SlotMoves), TopologyError> {
    let store_label = EdgeLabel::new(label.label_index());
    let width = wide(store_label, value)?;
    let half = first_half(ends, store_label);
    with_graph_mut(|graph| {
        declare(graph, store_label, width)?;
        check_width(graph, half.bucket, value)?;
        let group = Group::add(graph, half.owner, half.bucket, half.other, value)
            .map_err(|error| TopologyError::from_store(graph, error, vertex_of(half.owner)))?;
        let rank = group.rank_for(value);
        let half = Half { rank, ..half };
        Ok((
            half.occurrence().into(),
            change::added(half, rank, group.len()),
        ))
    })
}
