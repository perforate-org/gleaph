//! Gleaph's maintenance work list (ADR 0160): the vertices to detach, kept in their own memory
//! because lara-graph keeps no queue.
//!
//! A key is 8 bytes, `[kind][node u32][0 u16][0]` big-endian, so the map's order is the order work
//! is taken in. A key names its work, so listing the same work twice lists it once.
//!
//! [`step`] runs one bounded store call for the first entry and hands back what it changed, for
//! the caller to apply to the sidecars and indexes before anything reads them; the entry leaves
//! the list when its work is done. The caller decides how many steps fit its instruction budget.

use core::cell::{Cell, RefCell};
use core::ops::ControlFlow;
use std::borrow::Cow;

use gleaph_graph_kernel::entry::VertexId;
use ic_stable_structures::StableBTreeMap;
use ic_stable_structures::storable::{Bound, Storable};
use lara_graph::low_level::{LowLevel, LowLevelMut, Progress};
use lara_graph::{Direction, NodeId};

use super::change::{self, RemovedEdge};
use super::parallel::{self, Ends, Source};
use super::{Half, TopologyError, node, vertex_of, with_graph_mut};
use crate::facade::stable::memory::{self, Memory};

/// How many edges one detach step removes, at least: it removes every edge to one other end
/// together, so a step may remove more.
const DETACH_STEP_EDGES: u32 = 64;

const DETACH: u8 = 0;

/// One entry of the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct WorkKey([u8; 8]);

/// What an entry asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Work {
    Detach(NodeId),
}

impl WorkKey {
    fn of(work: Work) -> Self {
        let Work::Detach(node) = work;
        let mut bytes = [0; 8];
        bytes[0] = DETACH;
        bytes[1..5].copy_from_slice(&super::number(node).to_be_bytes());
        Self(bytes)
    }

    fn work(self) -> Work {
        let bytes = self.0;
        let node = NodeId::new(u32::from_be_bytes([bytes[1], bytes[2], bytes[3], bytes[4]]));
        match bytes[0] {
            DETACH => Work::Detach(node),
            other => unreachable!("work list key of kind {other}"),
        }
    }
}

impl Storable for WorkKey {
    const BOUND: Bound = Bound::Bounded {
        max_size: 8,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(&self.0)
    }

    fn into_bytes(self) -> Vec<u8> {
        self.0.to_vec()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let mut key = [0; 8];
        key.copy_from_slice(&bytes);
        Self(key)
    }
}

thread_local! {
    static WORK: RefCell<StableBTreeMap<WorkKey, (), Memory>> =
        RefCell::new(StableBTreeMap::init(memory::work_list_memory()));

    /// Whether the list holds a detach, cached on the heap because the read path asks for every
    /// edge it yields. `None` until asked: an upgrade starts it unknown, and finishing a detach
    /// makes it unknown again, so each answer costs at most one look at the list's first key.
    static DETACHING: Cell<Option<bool>> = const { Cell::new(None) };
}

/// Whether any vertex is detaching: its `DETACH DELETE` began and its edges are still being
/// removed. Detaches sort first, so the list's first key answers it.
pub(crate) fn any_detaching() -> bool {
    DETACHING.with(|cached| {
        cached.get().unwrap_or_else(|| {
            let detaching = WORK.with_borrow(|list| {
                list.first_key_value()
                    .is_some_and(|(key, ())| key.0[0] == DETACH)
            });
            cached.set(Some(detaching));
            detaching
        })
    })
}

/// Opens the work list again on its persisted memory, as an upgrade does.
#[cfg(feature = "canbench")]
pub(super) fn reopen_for_bench() {
    core::hint::black_box(StableBTreeMap::<WorkKey, (), Memory>::init(
        memory::work_list_memory(),
    ));
}

fn list(work: Work) {
    WORK.with_borrow_mut(|list| list.insert(WorkKey::of(work), ()));
}

/// How many entries the list holds.
pub(crate) fn len() -> u64 {
    WORK.with_borrow(StableBTreeMap::len)
}

/// Lists `vertex_id` for detaching.
pub(super) fn list_detach(vertex_id: VertexId) {
    list(Work::Detach(node(vertex_id)));
    DETACHING.with(|cached| cached.set(Some(true)));
}

/// What one step changed, for the caller to apply before anything reads the sidecars.
#[derive(Debug)]
#[must_use = "a work step's changes must be applied to the sidecars and indexes"]
pub(crate) enum WorkStep {
    /// A detach step of `vertex` removed these edges, both halves of each; `deleted` is the
    /// vertex once it has no edges left and is deleted.
    Detached {
        vertex: VertexId,
        removed: Vec<RemovedEdge>,
        deleted: Option<VertexId>,
    },
}

/// The groups of `vertex`'s edges one detach step removes: its first other ends, in every bucket,
/// until they hold [`DETACH_STEP_EDGES`] edges.
fn next_groups(graph: &super::Store, vertex: NodeId) -> Vec<Half> {
    let mut halves = Vec::new();
    let mut edges = 0u32;
    for direction in [
        Direction::Outgoing,
        Direction::Incoming,
        Direction::Undirected,
    ] {
        let mut found = Vec::new();
        LowLevel::new(graph).label_edges(vertex, direction, &mut found);
        for label_edges in &found {
            let source = Source::Found {
                graph,
                owner: vertex,
                edges: label_edges,
                direction,
            };
            let bucket = source.bucket();
            let full =
                parallel::visit_groups(source, Ends::From(NodeId::new(0)), |other, group| {
                    halves.push(Half {
                        owner: vertex,
                        bucket,
                        other,
                        rank: 0,
                    });
                    edges = edges.saturating_add(group.len());
                    if edges >= DETACH_STEP_EDGES {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                });
            if full.is_some() {
                return halves;
            }
        }
    }
    halves
}

/// Runs one bounded step of the first entry and returns what it changed; `None` when the list
/// is empty.
pub(crate) fn step() -> Result<Option<WorkStep>, TopologyError> {
    let Some(key) = WORK.with_borrow(|list| list.first_key_value().map(|(key, ())| key)) else {
        return Ok(None);
    };
    let Work::Detach(vertex) = key.work();
    let (step, progress) = with_graph_mut(|graph| {
        let mut removed = Vec::new();
        for half in next_groups(graph, vertex) {
            removed.extend(change::remove_group(graph, half)?);
        }
        let progress = if removed.is_empty() {
            LowLevelMut::new(graph)
                .delete_step(vertex, 0)
                .map_err(|error| TopologyError::from_store(graph, error, vertex_of(vertex)))?
        } else {
            Progress::Remaining
        };
        let deleted = (progress == Progress::Done).then(|| vertex_of(vertex));
        Ok::<_, TopologyError>((
            WorkStep::Detached {
                vertex: vertex_of(vertex),
                removed,
                deleted,
            },
            progress,
        ))
    })?;
    if progress == Progress::Done {
        WORK.with_borrow_mut(|list| list.remove(&key));
        DETACHING.with(|cached| cached.set(None));
    }
    Ok(Some(step))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip() {
        let detach = WorkKey::of(Work::Detach(NodeId::new(9)));
        assert_eq!(detach.work(), Work::Detach(NodeId::new(9)));
        assert_eq!(
            WorkKey::from_bytes(detach.to_bytes()),
            detach,
            "a key reads back as written"
        );
    }
}
