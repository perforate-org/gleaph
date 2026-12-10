//! Reads of the store: a vertex's edges on one side, under one label or all of them, with or
//! without their inline values, from the start, past an offset or from an edge.
//!
//! A bucket reads in the order of its edges' other ends and, among the edges to one end, of their
//! ranks; descending is that order reversed.

use core::ops::{ControlFlow, Range};

use gleaph_graph_kernel::entry::{
    Edge, EdgeDirectedness, EdgeOrder, EdgeOrientation, TaggedEdgeLabelId, VertexId,
};
use lara_next::{Direction, NodeId};

use super::parallel::{self, Group};
use super::{
    Bucket, CanonicalEdgeOccurrence, Half, Store, TopologyError, edge_of, node, vertex_of,
    with_graph,
};

/// How many edges one batch of [`visit_edge_value_batches`] holds at most, so that a hub's
/// bucket is not copied whole before the caller sees any of it.
const BATCH_EDGES: usize = 256;

/// The direction of `side`'s directed buckets.
const fn directed(side: EdgeOrientation) -> Direction {
    match side {
        EdgeOrientation::Forward => Direction::Out,
        EdgeOrientation::Reverse => Direction::In,
    }
}

/// Calls `f` with the other end, rank and value of each edge of `owner`'s `bucket`, in `order`,
/// until it breaks; returns the break value. The one walk every bucket read takes.
fn each_edge<B>(
    graph: &Store,
    owner: NodeId,
    bucket: Bucket,
    order: EdgeOrder,
    mut f: impl FnMut(NodeId, u32, &[u8]) -> ControlFlow<B>,
) -> Option<B> {
    match order {
        EdgeOrder::Ascending => {
            parallel::visit_groups(graph, owner, bucket, NodeId::new(0), |other, group| {
                group
                    .ranks()
                    .try_for_each(|(rank, value)| f(other, rank, value))
            })
        }
        EdgeOrder::Descending => {
            let mut groups: Vec<(NodeId, Group)> = Vec::new();
            parallel::visit_groups::<()>(graph, owner, bucket, NodeId::new(0), |other, group| {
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

/// Calls `visit` with each edge of `vertex_id`'s `label` bucket on `side`.
pub(crate) fn visit_bucket(
    vertex_id: VertexId,
    side: EdgeOrientation,
    label: TaggedEdgeLabelId,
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
            graph,
            node(vertex_id),
            bucket,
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
/// `side`, in `order`, reusing `scratch`. A label without inline values gives no batch.
pub(crate) fn visit_edge_value_batches<Visit>(
    vertex_id: VertexId,
    side: EdgeOrientation,
    label: TaggedEdgeLabelId,
    edge_order: EdgeOrder,
    scratch: &mut EdgeInlinePropertyBatchScratch,
    mut visit: Visit,
) -> Result<(), TopologyError>
where
    Visit: for<'b> FnMut(EdgeInlinePropertyBatch<'b>),
{
    let bucket = Bucket::of(side, label);
    with_graph(|graph| {
        let byte_width = u16::from(graph.width(bucket.label).bytes());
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
        each_edge::<()>(
            graph,
            node(vertex_id),
            bucket,
            edge_order,
            |other, rank, value| {
                scratch.edges.push(edge_of(label, other, rank, &[]));
                scratch.inline_property_bytes.extend_from_slice(value);
                if scratch.edges.len() == BATCH_EDGES {
                    emit(scratch);
                }
                ControlFlow::Continue(())
            },
        );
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

/// Which buckets [`skip_then_visit`] walks: one label's, or every label's of one directedness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SkipScope {
    Label(TaggedEdgeLabelId),
    Directedness(EdgeDirectedness),
}

/// Skips `offset_remaining` edges of `vertex_id` on `side` within `scope`, walking labels and
/// edges descending, then calls `visit` with each later one, with its inline values, until it
/// returns `Ok(true)` (stop) or an error. `offset_remaining` counts down across calls, so one
/// OFFSET spans several vertices; a whole bucket is skipped by its degree, without reading its
/// edges. Returns `Ok(true)` when `visit` stopped the walk and `Ok(false)` when the edges ran out.
pub(crate) fn skip_then_visit<Visit, Err>(
    vertex_id: VertexId,
    side: EdgeOrientation,
    scope: SkipScope,
    offset_remaining: &mut usize,
    mut visit: Visit,
) -> Result<Result<bool, Err>, TopologyError>
where
    Visit: FnMut(Edge) -> Result<bool, Err>,
{
    let vertex = node(vertex_id);
    Ok(with_graph(|graph| {
        let mut walk = match scope {
            SkipScope::Label(label) => vec![Bucket::of(side, label)],
            SkipScope::Directedness(directedness) => {
                let direction = match directedness {
                    EdgeDirectedness::Undirected => Direction::Undirected,
                    EdgeDirectedness::Directed => directed(side),
                };
                buckets(graph, vertex, direction)
            }
        };
        walk.reverse();
        for bucket in walk {
            let degree = graph.degree(vertex, bucket.label, bucket.direction) as usize;
            if *offset_remaining >= degree {
                *offset_remaining -= degree;
                continue;
            }
            let (label, _) = bucket.tagged();
            let stopped = each_edge(
                graph,
                vertex,
                bucket,
                EdgeOrder::Descending,
                |other, rank, value| {
                    if *offset_remaining > 0 {
                        *offset_remaining -= 1;
                        return ControlFlow::Continue(());
                    }
                    match visit(edge_of(label, other, rank, value)) {
                        Ok(false) => ControlFlow::Continue(()),
                        Ok(true) => ControlFlow::Break(Ok(true)),
                        Err(error) => ControlFlow::Break(Err(error)),
                    }
                },
            );
            if let Some(outcome) = stopped {
                return outcome;
            }
        }
        Ok(false)
    }))
}

/// Which of a vertex's edges [`visit_all`] walks, under every label.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AllEdges {
    /// Its directed edges on one side.
    Directed(EdgeOrientation),
    /// Its undirected edges.
    Undirected,
}

/// Calls `visit` with each of `vertex_id`'s `edges`, with their inline values, labels and
/// edges in `order`.
pub(crate) fn visit_all(
    vertex_id: VertexId,
    edges: AllEdges,
    edge_order: EdgeOrder,
    mut visit: impl FnMut(Edge),
) -> Result<(), TopologyError> {
    let direction = match edges {
        AllEdges::Directed(side) => directed(side),
        AllEdges::Undirected => Direction::Undirected,
    };
    let vertex = node(vertex_id);
    with_graph(|graph| {
        let mut walk = buckets(graph, vertex, direction);
        if edge_order == EdgeOrder::Descending {
            walk.reverse();
        }
        for bucket in walk {
            let (label, _) = bucket.tagged();
            each_edge::<()>(graph, vertex, bucket, edge_order, |other, rank, value| {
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
        let stopped =
            parallel::visit_groups(graph, node(vertex_id), bucket, from, |other, group| {
                let first = if other == from { start.rank } else { 0 };
                for rank in first..group.len() {
                    if read == limit {
                        return ControlFlow::Break(EdgeCursor {
                            target: other.index(),
                            rank,
                        });
                    }
                    visit(edge_of(
                        label,
                        other,
                        rank,
                        group.value(rank).unwrap_or_default(),
                    ));
                    read += 1;
                }
                ControlFlow::Continue(())
            });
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
    let target = node(edge.neighbor_vid());
    let rank = edge.edge_slot_index.raw();
    Ok(with_graph(|graph| {
        let holds = |bucket: Bucket| Group::read(graph, vertex, bucket, target).len() > rank;
        let own = TaggedEdgeLabelId::from_raw(edge.label_id);
        if holds(Bucket::of(EdgeOrientation::Forward, own)) {
            return Some(own);
        }
        [Direction::Out, Direction::Undirected]
            .into_iter()
            .flat_map(|direction| buckets(graph, vertex, direction))
            .find(|&bucket| holds(bucket))
            .map(|bucket| bucket.tagged().0)
    }))
}

/// The three sides a vertex's edges sit on, every label: what an undirected walk reads.
const ALL_SIDES: [Direction; 3] = [Direction::Out, Direction::In, Direction::Undirected];

/// Whether `vertex_id` has any edge, on either side.
pub(crate) fn has_incident_edges(vertex_id: VertexId) -> Result<bool, TopologyError> {
    let vertex = node(vertex_id);
    Ok(with_graph(|graph| {
        ALL_SIDES
            .into_iter()
            .any(|direction| !graph.edge_labels(vertex, direction).is_empty())
    }))
}

/// Appends the vertex at the far end of `vertex_id`'s edges, on every side and label, to `out`,
/// stopping once `cap` are there, and returns how many it appended. A hub's edges past the cap
/// are not read.
pub(crate) fn neighbors_capped(
    vertex_id: VertexId,
    cap: u32,
    out: &mut Vec<VertexId>,
) -> Result<u32, TopologyError> {
    let vertex = node(vertex_id);
    Ok(with_graph(|graph| {
        let mut read = 0u32;
        for direction in ALL_SIDES {
            for bucket in buckets(graph, vertex, direction) {
                if read >= cap {
                    return read;
                }
                graph.visit_ascending(
                    vertex,
                    bucket.label,
                    bucket.direction,
                    NodeId::new(0),
                    |other, _| {
                        out.push(vertex_of(other));
                        read += 1;
                        if read >= cap {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        }
                    },
                );
            }
        }
        read
    }))
}

/// The number of `vertex_id`'s edges on every side and label, read from bucket sizes without
/// reading the edges.
pub(crate) fn total_degree(vertex_id: VertexId) -> Result<u32, TopologyError> {
    let vertex = node(vertex_id);
    Ok(with_graph(|graph| {
        ALL_SIDES
            .into_iter()
            .flat_map(|direction| buckets(graph, vertex, direction))
            .fold(0u32, |degree, bucket| {
                degree.saturating_add(graph.degree(vertex, bucket.label, bucket.direction))
            })
    }))
}
