//! The Graph shard's topology: its vertices, edges, their labels and inline values, held by one
//! lara-graph store. This module is the one owner of that store's state and the only code that
//! names it (ADR 0160): the rest of the crate speaks Gleaph's vocabulary
//! (`VertexId`, `TaggedEdgeLabelId`, `EdgeSlotIndex`, `EdgeOrientation`) and this module
//! translates.
//!
//! - A vertex is a node, one to one (Decision 2).
//! - A tagged label is a bucket: `0x8000 | l` on the forward side is `l` outgoing, on the reverse
//!   side `l` incoming; an undirected `l` is `l` undirected on either side (Decision 3).
//! - An edge is named by its owner, its bucket, its other end and its rank: its place among the
//!   bucket's edges to that other end, ordered by value (lara-graph keeps no positions). Both
//!   halves of an edge have the same rank. Adding, removing or rewriting one edge shifts the
//!   ranks of its parallel edges alone, and the change that does so reports every shift
//!   ([`change::SlotMoves`]).

pub(crate) mod change;
pub(crate) mod columns;
pub(crate) mod counterpart;
mod error;
pub(crate) mod insert;
pub(crate) mod labels;
mod parallel;
pub(crate) mod proxy;
pub(crate) mod read;
pub(crate) mod vertex;
pub(crate) mod work;

use core::cell::RefCell;

use gleaph_graph_kernel::entry::vertex_ref::MAX_PAYLOAD_VERTEX_ID;
use gleaph_graph_kernel::entry::{
    Edge, EdgeInlinePropertyBytes, EdgeOrientation, EdgeSlotIndex, TaggedEdgeLabelId, VertexId,
    VertexRef,
};
use lara_graph::low_level::LowLevelMut;
use lara_graph::{Direction, EdgeLabel, Graph, NodeId};

use super::stable::memory::{self, Memory};

pub(crate) use error::{CounterpartLookupError, TopologyError};
pub(crate) use read::{EdgeInlinePropertyBatch, EdgeInlinePropertyBatchScratch, FarEnds};

/// One half of an edge: the side and bucket it is in, its other end and its rank there. The
/// canonical half is the edge's handle (Decision 4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CanonicalEdgeOccurrence {
    /// The forward side for a directed edge's source half and for either half of an undirected
    /// edge; the reverse side for a directed edge's target half.
    pub orientation: EdgeOrientation,
    /// The vertex whose bucket holds the half.
    pub owner_vertex_id: VertexId,
    /// The bucket's tagged label.
    pub label_id: TaggedEdgeLabelId,
    /// The half's other end, as the owner's bucket holds it.
    pub target: VertexRef,
    /// The half's rank among the bucket's edges to `target`.
    pub slot_index: EdgeSlotIndex,
}

type Store = Graph<Memory>;

thread_local! {
    static GRAPH: RefCell<Store> = RefCell::new(open());
}

/// Opens the store in its memory, or formats it on a fresh install.
fn open() -> Store {
    let graph = Graph::init(memory::topology_memory()).unwrap_or_else(|error| {
        // A store of another layout on an upgrade: Gleaph keeps no migration before launch
        // (ADR 0135), so the canister needs a fresh install.
        panic!("graph topology store cannot be opened ({error:?}); a fresh install is required")
    });
    crate::facade::init_ic_gql_extensions();
    graph
}

/// Opens the store now, so that a layout mismatch traps where this is called (an upgrade) rather
/// than at the first read.
pub(crate) fn initialize() {
    with_graph(|_| {});
}

/// Writes what the store keeps on the heap (its edge count) back to its memory, so that the
/// store opened after an upgrade need not count its edges again.
pub(crate) fn flush() {
    with_graph_mut(|graph| LowLevelMut::new(graph).sync());
}

/// Opens the store again on its persisted memory, as an upgrade does (`bench::stable_layout`).
#[cfg(feature = "canbench")]
pub(crate) fn reopen_for_bench() {
    core::hint::black_box(open());
    work::reopen_for_bench();
}

fn with_graph<R>(f: impl FnOnce(&Store) -> R) -> R {
    GRAPH.with_borrow(f)
}

fn with_graph_mut<R>(f: impl FnOnce(&mut Store) -> R) -> R {
    GRAPH.with_borrow_mut(f)
}

/// One past the last vertex id the shard mints: local ids stay within the 30-bit payload of
/// `VertexRef` and the vector page store (ADR 0160).
const VERTEX_LIMIT: u32 = MAX_PAYLOAD_VERTEX_ID + 1;

/// The node a vertex is. An id past [`VERTEX_LIMIT`] (an unchecked id from a request) names
/// the first id no vertex can have, so the store answers it as an unknown node.
fn node(vertex_id: VertexId) -> NodeId {
    NodeId::new(u32::from(vertex_id).min(VERTEX_LIMIT))
}

/// The local vertex a node is.
fn vertex_of(node: NodeId) -> VertexId {
    VertexId::from(number(node))
}

/// A node's number: the store hands it out as an index, which is no wider on the canister.
fn number(node: NodeId) -> u32 {
    u32::try_from(node.index()).unwrap_or(u32::MAX)
}

/// The node an edge's other end is: a local vertex, or the proxy a remote handle names. An end
/// that names neither names no node.
fn end(target: VertexRef) -> NodeId {
    if target.is_tombstone() {
        NodeId::new(VERTEX_LIMIT)
    } else if target.is_remote() {
        proxy::node_of(target.remote_vertex_id()).unwrap_or(NodeId::new(VERTEX_LIMIT))
    } else {
        node(target.local_id())
    }
}

/// What an edge holds of its other end `node`: a local vertex, or the remote vertex a proxy
/// stands for.
fn reference(node: NodeId) -> VertexRef {
    proxy::reference(node)
}

/// A bucket: a store label in one direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bucket {
    label: EdgeLabel,
    direction: Direction,
}

impl Bucket {
    /// The bucket a tagged label names on `side`.
    fn of(side: EdgeOrientation, label: TaggedEdgeLabelId) -> Self {
        let direction = if label.is_undirected() {
            Direction::Undirected
        } else {
            match side {
                EdgeOrientation::Forward => Direction::Outgoing,
                EdgeOrientation::Reverse => Direction::Incoming,
            }
        };
        Self {
            label: EdgeLabel::new(label.label_index()),
            direction,
        }
    }

    /// The tagged label and side of the bucket.
    fn tagged(self) -> (TaggedEdgeLabelId, EdgeOrientation) {
        let index = self.label.id();
        match self.direction {
            Direction::Outgoing => (
                TaggedEdgeLabelId::directed_from_index(index),
                EdgeOrientation::Forward,
            ),
            Direction::Incoming => (
                TaggedEdgeLabelId::directed_from_index(index),
                EdgeOrientation::Reverse,
            ),
            Direction::Undirected => (
                TaggedEdgeLabelId::undirected_from_index(index),
                EdgeOrientation::Forward,
            ),
        }
    }

    /// The bucket at the other end that holds the other half of this bucket's edges.
    const fn opposite(self) -> Self {
        Self {
            label: self.label,
            direction: match self.direction {
                Direction::Outgoing => Direction::Incoming,
                Direction::Incoming => Direction::Outgoing,
                Direction::Undirected => Direction::Undirected,
            },
        }
    }
}

/// An edge half in store terms: the owner, its bucket, the other end and the rank.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Half {
    owner: NodeId,
    bucket: Bucket,
    other: NodeId,
    rank: u32,
}

impl Half {
    fn of(occurrence: CanonicalEdgeOccurrence) -> Self {
        Self {
            owner: node(occurrence.owner_vertex_id),
            bucket: Bucket::of(occurrence.orientation, occurrence.label_id),
            other: end(occurrence.target),
            rank: occurrence.slot_index.raw(),
        }
    }

    /// The other half of the same edge: at the other end, in the opposite bucket, with the same
    /// rank (the parallel edges and their values are the same at both ends).
    const fn counterpart(self) -> Self {
        Self {
            owner: self.other,
            bucket: self.bucket.opposite(),
            other: self.owner,
            rank: self.rank,
        }
    }

    /// Whether this is the edge's canonical half: a directed edge's outgoing one, an undirected
    /// edge's at the larger end.
    fn is_canonical(self) -> bool {
        match self.bucket.direction {
            Direction::Outgoing => true,
            Direction::Incoming => false,
            Direction::Undirected => self.owner.index() >= self.other.index(),
        }
    }

    /// The canonical half of this half's edge.
    fn canonical(self) -> Self {
        if self.is_canonical() {
            self
        } else {
            self.counterpart()
        }
    }

    fn occurrence(self) -> CanonicalEdgeOccurrence {
        let (label_id, orientation) = self.bucket.tagged();
        CanonicalEdgeOccurrence {
            orientation,
            owner_vertex_id: vertex_of(self.owner),
            label_id,
            target: reference(self.other),
            slot_index: EdgeSlotIndex::from_raw(self.rank),
        }
    }
}

/// The edge a reader receives of a `label` bucket, to `target` at `rank`, carrying `value`.
fn edge_of(label: TaggedEdgeLabelId, target: NodeId, rank: u32, value: &[u8]) -> Edge {
    Edge {
        target: reference(target),
        edge_slot_index: EdgeSlotIndex::from_raw(rank),
        label_id: label.raw(),
        inline_property: if value.is_empty() {
            EdgeInlinePropertyBytes::EMPTY
        } else {
            EdgeInlinePropertyBytes::from_slice(value)
        },
    }
}

/// Appends `value` to `bytes`. A copy of a length known only at run time is a bulk copy, which
/// the IC charges at least 100 instructions for; a short value is cheaper pushed byte by byte.
#[inline]
fn append(bytes: &mut Vec<u8>, value: &[u8]) {
    /// The longest value pushed byte by byte: past it, a byte's push costs more than its share
    /// of the bulk copy.
    const BY_BYTE: usize = 8;
    if value.len() <= BY_BYTE {
        for &byte in value {
            bytes.push(byte);
        }
    } else {
        bytes.extend_from_slice(value);
    }
}
