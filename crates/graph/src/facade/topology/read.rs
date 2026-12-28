//! Reads of the store: a vertex's edges on one side, under one label or all of them, with or
//! without their inline values, from the start, past an offset or from an edge.
//!
//! A bucket reads in the order of its edges' other ends and, among the edges to one end, of their
//! ranks; descending is that order reversed.

use core::ops::{ControlFlow, Range};

use gleaph_graph_kernel::entry::{Edge, EdgeOrder, EdgeOrientation, TaggedEdgeLabelId, VertexId};
use lara_graph::low_level::LowLevel;
use lara_graph::{Direction, NodeId};

use super::parallel::{self, Ends, Group, Source};
use super::{
    Bucket, CanonicalEdgeOccurrence, Half, Store, TopologyError, edge_of, end, node, proxy,
    vertex_of, with_graph,
};

/// How many edges one batch of [`visit_edge_value_batches`] holds at most, so that a hub's
/// bucket is not copied whole before the caller sees any of it.
const BATCH_EDGES: usize = 256;

/// The direction of `side`'s directed buckets.
const fn directed(side: EdgeOrientation) -> Direction {
    match side {
        EdgeOrientation::Forward => Direction::Outgoing,
        EdgeOrientation::Reverse => Direction::Incoming,
    }
}

/// Which of a vertex's edges a read visits, by the vertex at their other end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FarEnds {
    /// Every edge, whatever its other end.
    Any,
    /// The edges to this vertex alone, found by a search rather than a walk of the vertex's
    /// edges.
    Only(VertexId),
}

impl FarEnds {
    fn ends(self) -> Ends {
        match self {
            Self::Any => Ends::From(NodeId::new(0)),
            Self::Only(other) => Ends::Only(node(other)),
        }
    }
}

/// Calls `f` with the other end, rank and value of each edge of `source`'s bucket to `far_ends`,
/// in `order`, until it breaks; returns the break value. The one walk every bucket read takes.
fn each_edge<B>(
    source: Source<'_, '_>,
    far_ends: FarEnds,
    order: EdgeOrder,
    mut f: impl FnMut(NodeId, u32, &[u8]) -> ControlFlow<B>,
) -> Option<B> {
    match order {
        EdgeOrder::Ascending => parallel::visit_ranked(source, far_ends.ends(), f),
        EdgeOrder::Descending => {
            let mut groups: Vec<(NodeId, Group)> = Vec::new();
            parallel::visit_groups::<()>(source, far_ends.ends(), |other, group| {
                groups.push((other, group.clone()));
                ControlFlow::Continue(())
            });
            groups.iter().rev().find_map(|(other, group)| {
                (0..group.len())
                    .rev()
                    .try_for_each(|rank| f(*other, rank, group.value(rank).unwrap_or_default()))
                    .break_value()
            })
        }
    }
}

/// How [`visit_bucket`] reads one label's bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BucketRead {
    /// Every edge with its inline values, in the order.
    WithValues(EdgeOrder),
    /// Every edge without its inline values, in the order.
    Topology(EdgeOrder),
}

/// Calls `visit` with each edge of `vertex_id`'s `label` bucket on `side` to `far_ends`.
pub(crate) fn visit_bucket(
    vertex_id: VertexId,
    side: EdgeOrientation,
    label: TaggedEdgeLabelId,
    far_ends: FarEnds,
    read: BucketRead,
    mut visit: impl FnMut(Edge),
) -> Result<(), TopologyError> {
    let bucket = Bucket::of(side, label);
    let (order, values) = match read {
        BucketRead::WithValues(order) => (order, true),
        BucketRead::Topology(order) => (order, false),
    };
    with_graph(|graph| {
        each_edge::<()>(
            Source::Lookup {
                graph,
                owner: node(vertex_id),
                bucket,
            },
            far_ends,
            order,
            |other, rank, value| {
                visit(edge_of(
                    label,
                    other,
                    rank,
                    if values { value } else { &[] },
                ));
                ControlFlow::Continue(())
            },
        );
    });
    Ok(())
}

/// The edge at `occurrence`, with its inline values; `None` when no edge is there.
pub(crate) fn edge_at(occurrence: CanonicalEdgeOccurrence) -> Result<Option<Edge>, TopologyError> {
    let half = Half::of(occurrence);
    Ok(with_graph(|graph| {
        Group::read(graph, half.owner, half.bucket, half.other)
            .value(half.rank)
            .map(|value| edge_of(occurrence.label_id, half.other, half.rank, value))
    }))
}

/// Reusable buffers for [`visit_edge_value_batches`].
#[derive(Clone, Debug, Default)]
pub(crate) struct EdgeInlinePropertyBatchScratch {
    /// The edges, without their values.
    pub edges: Vec<Edge>,
    /// Their values, `edges.len() * byte_width` bytes.
    pub inline_property_bytes: Vec<u8>,
}

impl EdgeInlinePropertyBatchScratch {
    /// Empties both buffers, keeping their capacity.
    pub(crate) fn clear(&mut self) {
        self.edges.clear();
        self.inline_property_bytes.clear();
    }

    /// Adds `group`'s edges to `other`, ascending by rank, with their values a run at a time,
    /// calling `emit` each time the batch fills.
    fn push_group(
        &mut self,
        label: TaggedEdgeLabelId,
        other: NodeId,
        group: &Group,
        emit: &mut impl FnMut(&mut Self),
    ) {
        let mut rank = 0;
        while rank < group.len() {
            let room = u32::try_from(BATCH_EDGES - self.edges.len()).unwrap_or(u32::MAX);
            let end = group.len().min(rank.saturating_add(room));
            self.edges
                .extend((rank..end).map(|rank| edge_of(label, other, rank, &[])));
            self.inline_property_bytes
                .extend_from_slice(group.values_of(rank..end));
            if self.edges.len() == BATCH_EDGES {
                emit(self);
            }
            rank = end;
        }
    }
}

/// One batch of edges and their inline values in one bucket.
pub(crate) struct EdgeInlinePropertyBatch<'a> {
    /// The width of each edge's value.
    pub byte_width: u16,
    /// The edges, without their values.
    pub edges: &'a [Edge],
    /// Their values, in the same order.
    pub inline_property_bytes: &'a [u8],
}

/// Calls `visit` with batches of the edges and inline values of `vertex_id`'s `label` bucket on
/// `side` to `far_ends`, in `edge_order`, reusing `scratch`. A label without inline values gives no batch.
pub(crate) fn visit_edge_value_batches<Visit>(
    vertex_id: VertexId,
    side: EdgeOrientation,
    label: TaggedEdgeLabelId,
    far_ends: FarEnds,
    edge_order: EdgeOrder,
    scratch: &mut EdgeInlinePropertyBatchScratch,
    mut visit: Visit,
) -> Result<(), TopologyError>
where
    Visit: for<'b> FnMut(EdgeInlinePropertyBatch<'b>),
{
    let bucket = Bucket::of(side, label);
    with_graph(|graph| {
        let byte_width = u16::from(LowLevel::new(graph).width(bucket.label).bytes());
        if byte_width == 0 {
            return;
        }
        scratch.clear();
        let mut emit = |scratch: &mut EdgeInlinePropertyBatchScratch| {
            if !scratch.edges.is_empty() {
                visit(EdgeInlinePropertyBatch {
                    byte_width,
                    edges: &scratch.edges,
                    inline_property_bytes: &scratch.inline_property_bytes,
                });
                scratch.clear();
            }
        };
        if edge_order == EdgeOrder::Descending {
            each_edge::<()>(
                Source::Lookup {
                    graph,
                    owner: node(vertex_id),
                    bucket,
                },
                far_ends,
                edge_order,
                |other, rank, value| {
                    scratch.edges.push(edge_of(label, other, rank, &[]));
                    super::append(&mut scratch.inline_property_bytes, value);
                    if scratch.edges.len() == BATCH_EDGES {
                        emit(scratch);
                    }
                    ControlFlow::Continue(())
                },
            );
        } else {
            parallel::visit_groups::<()>(
                Source::Lookup {
                    graph,
                    owner: node(vertex_id),
                    bucket,
                },
                far_ends.ends(),
                |other, group| {
                    scratch.push_group(label, other, group, &mut emit);
                    ControlFlow::Continue(())
                },
            );
        }
        emit(scratch);
    });
    Ok(())
}

/// The buckets of `vertex` in `direction`, by label ascending.
fn buckets(graph: &Store, vertex: NodeId, direction: Direction) -> Vec<Bucket> {
    let mut labels = graph.edge_labels(vertex, direction);
    labels.sort_unstable();
    labels
        .into_iter()
        .map(|label| Bucket { label, direction })
        .collect()
}

/// Which of a vertex's edges [`visit_all`] walks, under every label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AllEdges {
    /// Its directed edges on one side.
    Directed(EdgeOrientation),
    /// Its undirected edges.
    Undirected,
}

/// Calls `visit` with each of `vertex_id`'s `edges` to `far_ends`, with their inline values, labels and
/// edges in `order`.
pub(crate) fn visit_all(
    vertex_id: VertexId,
    edges: AllEdges,
    far_ends: FarEnds,
    edge_order: EdgeOrder,
    mut visit: impl FnMut(Edge),
) -> Result<(), TopologyError> {
    let direction = match edges {
        AllEdges::Directed(side) => directed(side),
        AllEdges::Undirected => Direction::Undirected,
    };
    let vertex = node(vertex_id);
    with_graph(|graph| {
        // One walk of the vertex's heads finds every label's bucket, by label ascending.
        let mut found = Vec::new();
        LowLevel::new(graph).label_edges(vertex, direction, &mut found);
        if edge_order == EdgeOrder::Descending {
            found.reverse();
        }
        for edges in &found {
            let source = Source::Found {
                graph,
                owner: vertex,
                edges,
                direction,
            };
            let (label, _) = source.bucket().tagged();
            each_edge::<()>(source, far_ends, edge_order, |other, rank, value| {
                visit(edge_of(label, other, rank, value));
                ControlFlow::Continue(())
            });
        }
    });
    Ok(())
}

/// The first of `owners` whose forward `label` bucket holds an edge; `None` when none of them
/// does.
pub(crate) fn first_with_forward_edges(
    owners: Range<u32>,
    label: TaggedEdgeLabelId,
) -> Result<Option<u32>, TopologyError> {
    let bucket = Bucket::of(EdgeOrientation::Forward, label);
    Ok(with_graph(|graph| {
        owners.into_iter().find(|&owner| {
            graph.has_edges(node(VertexId::from(owner)), bucket.label, bucket.direction)
        })
    }))
}

/// Where [`visit_forward_window`] starts in a bucket: the first edge at or after `rank` among
/// those to `target`, then every edge to a later end.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct EdgeCursor {
    pub target: u32,
    pub rank: u32,
}

/// Visits at most `limit` edges of `vertex_id`'s forward `label` bucket from `start`, with their
/// inline values, and returns where the next window starts and whether the bucket is exhausted:
/// a cursor an export can persist.
pub(crate) fn visit_forward_window(
    vertex_id: VertexId,
    label: TaggedEdgeLabelId,
    start: EdgeCursor,
    limit: u32,
    mut visit: impl FnMut(Edge),
) -> Result<(EdgeCursor, bool), TopologyError> {
    if limit == 0 {
        return Ok((start, false));
    }
    let bucket = Bucket::of(EdgeOrientation::Forward, label);
    let from = NodeId::new(start.target);
    Ok(with_graph(|graph| {
        let mut read = 0;
        let stopped = parallel::visit_ranked(
            Source::Lookup {
                graph,
                owner: node(vertex_id),
                bucket,
            },
            Ends::From(from),
            |other, rank, value| {
                if other == from && rank < start.rank {
                    return ControlFlow::Continue(());
                }
                if read == limit {
                    return ControlFlow::Break(EdgeCursor {
                        target: super::number(other),
                        rank,
                    });
                }
                visit(edge_of(label, other, rank, value));
                read += 1;
                ControlFlow::Continue(())
            },
        );
        match stopped {
            Some(next) => (next, false),
            None => (start, true),
        }
    }))
}

/// The label of the bucket of `vertex_id` on the forward side (directed out-edges and undirected
/// edges) that holds an edge to `edge`'s neighbor at the rank `edge.edge_slot_index`, if one does:
/// the edge's own label when its bucket holds it (an edge a read returned), else the first label
/// whose bucket does (an edge built by a caller, with no label).
pub(crate) fn find_forward_label(
    vertex_id: VertexId,
    edge: &Edge,
) -> Result<Option<TaggedEdgeLabelId>, TopologyError> {
    let vertex = node(vertex_id);
    let target = end(edge.target);
    let rank = edge.edge_slot_index.raw();
    Ok(with_graph(|graph| {
        let holds = |bucket: Bucket| parallel::holds(graph, vertex, bucket, target, rank);
        let own = TaggedEdgeLabelId::from_raw(edge.label_id);
        if holds(Bucket::of(EdgeOrientation::Forward, own)) {
            return Some(own);
        }
        [Direction::Outgoing, Direction::Undirected]
            .into_iter()
            .flat_map(|direction| buckets(graph, vertex, direction))
            .find(|&bucket| holds(bucket))
            .map(|bucket| bucket.tagged().0)
    }))
}

/// The three sides a vertex's edges sit on, every label: what an undirected walk reads.
const ALL_SIDES: [Direction; 3] = [
    Direction::Outgoing,
    Direction::Incoming,
    Direction::Undirected,
];

/// Whether `vertex_id` has any edge, on either side.
pub(crate) fn has_incident_edges(vertex_id: VertexId) -> Result<bool, TopologyError> {
    let vertex = node(vertex_id);
    Ok(with_graph(|graph| {
        !LowLevel::new(graph).edge_degrees(vertex).is_empty()
    }))
}

/// Appends the vertex at the far end of `vertex_id`'s edges, on every side and label, to `out`,
/// stopping once `cap` are there, and returns how many it appended. A hub's edges past the cap
/// are not read. An edge to a vertex of another shard (a proxy, ADR 0161) is passed over: the
/// walk stays on this shard.
///
/// Each bucket is read in storage order as its runs are read, with nothing gathered first: which
/// of a hub's neighbours fall under the cap is not promised, so the order-keeping walk, which
/// merges each leaf's recent edges, is not paid for.
pub(crate) fn neighbors_capped(
    vertex_id: VertexId,
    cap: u32,
    out: &mut Vec<VertexId>,
) -> Result<u32, TopologyError> {
    let vertex = node(vertex_id);
    let room = usize::try_from(cap).unwrap_or(usize::MAX);
    let start = out.len();
    with_graph(|graph| {
        for direction in ALL_SIDES {
            for label in graph.edge_labels(vertex, direction) {
                let left = room.saturating_sub(out.len().saturating_sub(start));
                if left == 0 {
                    return;
                }
                out.extend(
                    graph
                        .iter_neighbors(vertex, label, direction)
                        .filter(|&other| !proxy::is_proxy(other))
                        .map(vertex_of)
                        .take(left),
                );
            }
        }
    });
    Ok(u32::try_from(out.len().saturating_sub(start)).unwrap_or(u32::MAX))
}

/// The number of `vertex_id`'s edges on every side and label, read from bucket sizes in one
/// read of the vertex's record, without reading the edges.
pub(crate) fn total_degree(vertex_id: VertexId) -> Result<u32, TopologyError> {
    let vertex = node(vertex_id);
    Ok(with_graph(|graph| {
        LowLevel::new(graph)
            .edge_degrees(vertex)
            .into_iter()
            .fold(0u32, |degree, (_, _, count)| degree.saturating_add(count))
    }))
}
