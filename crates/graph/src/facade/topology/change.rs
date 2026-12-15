//! Changes to the store that the rest of the shard follows: removing an edge, rewriting its
//! value, deleting a vertex, and the rank shifts those make.
//!
//! An edge's rank is its place among its parallel edges by value ([`super::parallel`]), so adding,
//! removing or rewriting one edge shifts the ranks of the others to the same end. Each change
//! hands its shifts back as data ([`SlotMoves`]) for the caller to apply to the sidecars and
//! indexes (ADR 0160). A vertex delete starts here and finishes in the work list's detach steps.

use gleaph_graph_kernel::entry::{TaggedEdgeLabelId, VertexId, VertexRef};
use lara_graph::Direction;
use lara_graph::low_level::{LowLevelMut, Progress};

use super::parallel::Group;
use super::{
    CanonicalEdgeOccurrence, Half, Store, TopologyError, node, reference, vertex_of,
    with_graph_mut, work,
};

/// One canonical half's move among its parallel edges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EdgeSlotMove {
    /// The bucket's tagged label.
    pub label_id: TaggedEdgeLabelId,
    /// The edge's other end.
    pub target: VertexRef,
    /// The rank it left.
    pub old_slot_index: u32,
    /// The rank it took.
    pub new_slot_index: u32,
}

/// The rank an edge whose rank changes is parked at while the edges between its old and new rank
/// shift: no edge has it, since a group holds fewer edges.
pub(crate) const PARKED: u32 = u32::MAX;

/// The canonical halves one change moved, all of one vertex's bucket and one other end, in the
/// order to apply them: each move's new rank is free when it is applied.
#[must_use = "slot moves must be applied to the sidecars and indexes"]
#[derive(Debug)]
pub(crate) struct SlotMoves {
    vertex_id: VertexId,
    moves: Vec<EdgeSlotMove>,
}

impl SlotMoves {
    /// No moves.
    pub(crate) fn none(vertex_id: VertexId) -> Self {
        Self {
            vertex_id,
            moves: Vec::new(),
        }
    }

    /// The moves of `half`'s group whose ranks shift by one: those in `ranks`, toward `down`.
    fn shift(half: Half, ranks: impl Iterator<Item = u32>, step: Shift) -> Self {
        let (label_id, _) = half.bucket.tagged();
        let target = reference(half.other);
        let moves = ranks
            .map(|rank| EdgeSlotMove {
                label_id,
                target,
                old_slot_index: rank,
                new_slot_index: match step {
                    Shift::Down => rank - 1,
                    Shift::Up => rank + 1,
                },
            })
            .collect();
        Self {
            vertex_id: vertex_of(half.owner),
            moves,
        }
    }

    /// The moves when an edge leaves rank `from` of `half`'s group of `len` edges: the later ones
    /// shift down, from the lowest.
    fn removed(half: Half, from: u32, len: u32) -> Self {
        Self::shift(half, from + 1..len, Shift::Down)
    }

    /// The moves when an edge takes rank `at` of `half`'s group of `len` edges: the ones from
    /// `at` shift up, from the highest.
    fn added(half: Half, at: u32, len: u32) -> Self {
        Self::shift(half, (at..len).rev(), Shift::Up)
    }

    /// The moves when the edge at rank `from` of `half`'s group goes to rank `to`: it is parked,
    /// the edges between shift toward `from`, and it takes `to`.
    fn rewritten(half: Half, from: u32, to: u32) -> Self {
        if from == to {
            return Self::none(vertex_of(half.owner));
        }
        let mut moves = if from < to {
            Self::shift(half, from + 1..=to, Shift::Down)
        } else {
            Self::shift(half, (to..from).rev(), Shift::Up)
        };
        let (label_id, _) = half.bucket.tagged();
        let target = reference(half.other);
        let park = |old, new| EdgeSlotMove {
            label_id,
            target,
            old_slot_index: old,
            new_slot_index: new,
        };
        moves.moves.insert(0, park(from, PARKED));
        moves.moves.push(park(PARKED, to));
        moves
    }

    /// The vertex whose bucket moved, and the moves in the order to apply them.
    pub(crate) fn into_parts(self) -> (VertexId, Vec<EdgeSlotMove>) {
        (self.vertex_id, self.moves)
    }
}

#[derive(Clone, Copy)]
enum Shift {
    Down,
    Up,
}

/// An edge a vertex delete removed, both halves: its canonical half and the value it carried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemovedEdge {
    pub canonical: CanonicalEdgeOccurrence,
    pub value: Vec<u8>,
}

/// Removes the edge one carrying `value` from `half`'s owner to its other end names, both halves.
fn remove_carrying(graph: &mut Store, half: Half, value: &[u8]) -> Result<bool, TopologyError> {
    let label = half.bucket.label;
    let mut store = LowLevelMut::new(graph);
    match half.bucket.direction {
        Direction::Outgoing => store.remove_edge_carrying(half.owner, half.other, label, value),
        Direction::Incoming => store.remove_edge_carrying(half.other, half.owner, label, value),
        Direction::Undirected => {
            store.remove_undirected_edge_carrying(half.owner, half.other, label, value)
        }
    }
    .map_err(|error| TopologyError::from_store(graph, error, vertex_of(half.owner)))
}

/// Removes the edge whose canonical half is `canonical`, both halves, and returns the rank shifts
/// of its parallel edges; `None` when no edge is there.
pub(crate) fn remove_edge(
    canonical: CanonicalEdgeOccurrence,
) -> Result<Option<SlotMoves>, TopologyError> {
    let half = Half::of(canonical).canonical();
    with_graph_mut(|graph| {
        let group = Group::read(graph, half.owner, half.bucket, half.other);
        let Some(value) = group.value(half.rank) else {
            return Ok(None);
        };
        let value = value.to_vec();
        if !remove_carrying(graph, half, &value)? {
            return Ok(None);
        }
        Ok(Some(SlotMoves::removed(half, half.rank, group.len())))
    })
}

/// Replaces the inline value of the edge `half` belongs to, in both halves, and returns the rank
/// shifts the new value makes among its parallel edges; `None` when no edge is there.
pub(crate) fn write_value(
    half: CanonicalEdgeOccurrence,
    value: &[u8],
) -> Result<Option<SlotMoves>, TopologyError> {
    let half = Half::of(half).canonical();
    with_graph_mut(|graph| {
        let group = Group::read(graph, half.owner, half.bucket, half.other);
        let Some(old) = group.value(half.rank) else {
            return Ok(None);
        };
        let old = old.to_vec();
        super::insert::check_width(graph, half.bucket, value)?;
        let label = half.bucket.label;
        let values = (old.as_slice(), value);
        let mut store = LowLevelMut::new(graph);
        let replaced = match half.bucket.direction {
            Direction::Outgoing => store.replace_edge_value(half.owner, half.other, label, values),
            Direction::Incoming => store.replace_edge_value(half.other, half.owner, label, values),
            Direction::Undirected => {
                store.replace_undirected_edge_value(half.owner, half.other, label, values)
            }
        }
        .map_err(|error| TopologyError::from_store(graph, error, vertex_of(half.owner)))?;
        if !replaced {
            return Ok(None);
        }
        // The new rank among the other edges: after those not greater than the new value.
        let to = group.rank_for(value) - u32::from(old.as_slice() <= value);
        Ok(Some(SlotMoves::rewritten(half, half.rank, to)))
    })
}

/// Adds the rank shifts of `half`'s group when an edge takes `rank` among its `len` edges.
pub(super) fn added(half: Half, rank: u32, len: u32) -> SlotMoves {
    SlotMoves::added(half, rank, len)
}

/// Starts deleting `vertex_id` (DETACH DELETE): it takes no new edges, and the work list removes
/// its edges, reporting each ([`super::work::WorkStep::Detached`]), then deletes it.
pub(crate) fn begin_vertex_delete(vertex_id: VertexId) -> Result<(), TopologyError> {
    with_graph_mut(|graph| {
        LowLevelMut::new(graph)
            .begin_delete(node(vertex_id))
            .map_err(|error| TopologyError::from_store(graph, error, vertex_id))
    })?;
    work::list_detach(vertex_id);
    Ok(())
}

/// Deletes `vertex_id` now if it has no edges; `false` when it still has some.
pub(crate) fn delete_detached_vertex(vertex_id: VertexId) -> Result<bool, TopologyError> {
    if super::read::has_incident_edges(vertex_id)? {
        return Ok(false);
    }
    let vertex = node(vertex_id);
    with_graph_mut(|graph| {
        let map = |graph: &Store, error| TopologyError::from_store(graph, error, vertex_id);
        LowLevelMut::new(graph)
            .begin_delete(vertex)
            .map_err(|error| map(graph, error))?;
        let progress = LowLevelMut::new(graph)
            .delete_step(vertex, 0)
            .map_err(|error| map(graph, error))?;
        debug_assert_eq!(
            progress,
            Progress::Done,
            "a vertex without edges is deleted at once"
        );
        Ok(true)
    })
}

/// How many entries the maintenance work list holds.
pub(crate) fn maintenance_queue_len() -> u64 {
    work::len()
}

/// Removes every edge between `half`'s owner and other end in its bucket, both halves of each,
/// and returns them: their canonical halves, with no rank shift left, since none remains.
pub(super) fn remove_group(
    graph: &mut Store,
    half: Half,
) -> Result<Vec<RemovedEdge>, TopologyError> {
    let group = Group::read(graph, half.owner, half.bucket, half.other);
    let label = half.bucket.label;
    match half.bucket.direction {
        Direction::Outgoing => graph.remove_edges_between(half.owner, half.other, label),
        Direction::Incoming => graph.remove_edges_between(half.other, half.owner, label),
        Direction::Undirected => {
            graph.remove_undirected_edges_between(half.owner, half.other, label)
        }
    };
    Ok(group
        .ranks()
        .map(|(rank, value)| RemovedEdge {
            canonical: Half { rank, ..half }.canonical().occurrence(),
            value: value.to_vec(),
        })
        .collect())
}
