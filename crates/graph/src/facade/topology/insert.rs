//! Inserting an edge: both halves, at the source and target of a directed edge or at both ends of
//! an undirected one, with the inline value its label's width takes.
//!
//! The label's width is declared the first time a value of it is stored (Decision 7).

use gleaph_graph_kernel::entry::{TaggedEdgeLabelId, VertexId};
use lara_next::{Direction, Label, MAX_WIDTH, Width};

use super::change::{self, SlotMoves};
use super::counterpart::CanonicalHalf;
use super::parallel::{self, Group};
use super::{Bucket, Half, Store, TopologyError, node, vertex_of, with_graph_mut};

/// Where a label's inserts go.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Placement {
    /// `ORDER BY INSERTION` labels, whose edges read in insertion order.
    Append,
    /// Labels whose order means nothing.
    #[default]
    ReuseHoles,
}

/// The two ends of a new edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EdgeEnds {
    Directed { source: VertexId, target: VertexId },
    Undirected { a: VertexId, b: VertexId },
}

/// Gives `label` inline values of `width` bytes, if it has none yet; a different width already
/// declared fails with [`TopologyError::WidthConflict`]. Directed and undirected edges of a
/// catalog label share its width.
const _: () = assert!(
    gleaph_graph_kernel::entry::MAX_EDGE_INLINE_PROPERTY_BYTES == MAX_WIDTH as usize,
    "the schema refuses the inline values the store cannot hold"
);

pub(crate) fn ensure_value_width(
    label: TaggedEdgeLabelId,
    width: u16,
) -> Result<(), TopologyError> {
    with_graph_mut(|graph| declare(graph, Label::new(label.label_index()), width))
}

fn declare(graph: &mut Store, label: Label, width: u16) -> Result<(), TopologyError> {
    if width == 0 {
        return Ok(());
    }
    let declared = u16::from(graph.width(label).bytes());
    if declared == width {
        return Ok(());
    }
    let conflict = TopologyError::WidthConflict {
        label: label.id(),
        declared,
    };
    let width =
        u8::try_from(width)
            .ok()
            .and_then(Width::new)
            .ok_or(TopologyError::WrongValueLength {
                label: label.id(),
                expected: u16::from(MAX_WIDTH),
                actual: usize::from(width),
            })?;
    if declared != 0 {
        return Err(conflict);
    }
    graph.declare_width(label, width).map_err(|_| conflict)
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

/// Inserts an edge of `label` between `ends` carrying `value` in both halves, and returns its
/// canonical half and the rank shifts it made among its parallel edges. A nonempty `value` first
/// gives the label its width, if it has none.
pub(crate) fn insert_edge(
    ends: EdgeEnds,
    label: TaggedEdgeLabelId,
    value: &[u8],
    _placement: Placement,
) -> Result<(CanonicalHalf, SlotMoves), TopologyError> {
    let store_label = Label::new(label.label_index());
    let width = u16::try_from(value.len()).map_err(|_| TopologyError::WrongValueLength {
        label: store_label.id(),
        expected: 0,
        actual: value.len(),
    })?;
    let half = match ends {
        EdgeEnds::Directed { source, target } => Half {
            owner: node(source),
            bucket: Bucket {
                label: store_label,
                direction: Direction::Out,
            },
            other: node(target),
            rank: 0,
        },
        EdgeEnds::Undirected { a, b } => Half {
            owner: node(a),
            bucket: Bucket {
                label: store_label,
                direction: Direction::Undirected,
            },
            other: node(b),
            rank: 0,
        },
    }
    .canonical();
    with_graph_mut(|graph| {
        declare(graph, store_label, width)?;
        check_width(graph, half.bucket, value)?;
        let group = Group::read(graph, half.owner, half.bucket, half.other);
        let rank = group.rank_for(value);
        match half.bucket.direction {
            Direction::Undirected => {
                graph.add_undirected_edge_with(half.owner, store_label, half.other, value)
            }
            Direction::Out | Direction::In => {
                graph.add_edge_with(half.owner, store_label, half.other, value)
            }
        }
        .map_err(|error| TopologyError::from_store(graph, error, vertex_of(half.owner)))?;
        let half = Half { rank, ..half };
        Ok((
            half.occurrence().into(),
            change::added(half, rank, group.len()),
        ))
    })
}
