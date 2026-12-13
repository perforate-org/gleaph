//! Proxies (ADR 0161): nodes of the store that stand for vertices on other shards, so a remote
//! edge keeps both of its halves, each on its own shard, and the store's rule that every edge
//! has two halves holds inside every shard.
//!
//! A proxy is an ordinary lara-graph node. It carries no labels and no columns, and no edge joins
//! two proxies. Two maps say what it stands for: `PROXY_NODES` from the remote vertex to its
//! proxy, so a shard holds at most one proxy for each remote vertex, and `PROXY_TARGETS` back
//! from the proxy to the remote vertex. A node with no entry in `PROXY_TARGETS` is a local
//! vertex. The maps change only inside a canonical write segment, together with the edges.
//!
//! Readers ask [`is_proxy`] of every edge's other end. A shard that has never held a proxy
//! answers from a heap count, without reading stable memory.

use core::cell::RefCell;
use core::ops::ControlFlow;
use std::collections::BTreeSet;

use gleaph_graph_kernel::entry::{RemoteVertexId, VertexId, VertexRef};
use gleaph_graph_kernel::federation::{GlobalVertexId, ShardId};
use ic_stable_structures::StableBTreeMap;
use lara_graph::{Direction, NodeId};

use super::{Bucket, TopologyError, node, parallel, vertex, vertex_of, with_graph};
use crate::facade::stable::memory::{self, Memory};

thread_local! {
    /// Remote vertex to the proxy that stands for it here.
    static PROXY_NODES: RefCell<StableBTreeMap<GlobalVertexId, u32, Memory>> =
        RefCell::new(StableBTreeMap::init(memory::proxy_nodes_memory()));
    /// Proxy to the remote vertex it stands for.
    static PROXY_TARGETS: RefCell<StableBTreeMap<u32, GlobalVertexId, Memory>> =
        RefCell::new(StableBTreeMap::init(memory::proxy_targets_memory()));
    /// The proxies, ascending: the keys of `PROXY_TARGETS` on the heap, read once after an
    /// upgrade, so that asking whether an edge's other end is a proxy reads no stable memory.
    /// A proxy is the newest node when it is added, so it is pushed at the end.
    static PROXIES: RefCell<Vec<u32>> =
        RefCell::new(PROXY_TARGETS.with_borrow(|targets| targets.keys().collect()));
    /// The remote vertices whose `DETACH DELETE` reached this shard. Their ids are never given
    /// again, so the set only grows.
    static GONE: RefCell<StableBTreeMap<GlobalVertexId, (), Memory>> =
        RefCell::new(StableBTreeMap::init(memory::gone_remote_vertices_memory()));
}

/// Whether `node` is a proxy.
#[inline]
pub(super) fn is_proxy(node: NodeId) -> bool {
    PROXIES
        .with_borrow(|proxies| !proxies.is_empty() && proxies.binary_search(&node.index()).is_ok())
}

/// What an edge holds of its other end `node`: the remote vertex a proxy stands for, named by
/// the proxy as its handle, or else the local vertex.
#[inline]
pub(super) fn reference(node: NodeId) -> VertexRef {
    if is_proxy(node) {
        VertexRef::remote_vertex(RemoteVertexId::from_raw(node.index()))
    } else {
        VertexRef::local(vertex_of(node))
    }
}

/// What an edge holds of its other end `vertex_id`, a local vertex or a proxy.
pub(crate) fn reference_to(vertex_id: VertexId) -> VertexRef {
    reference(NodeId::new(u32::from(vertex_id)))
}

/// The proxy a remote handle names, when it names one.
#[inline]
pub(super) fn node_of(handle: RemoteVertexId) -> Option<NodeId> {
    let node = NodeId::new(handle.raw());
    is_proxy(node).then_some(node)
}

/// Whether `vertex_id` is a proxy rather than a vertex of this shard.
pub(crate) fn is_proxy_vertex(vertex_id: VertexId) -> bool {
    is_proxy(NodeId::new(u32::from(vertex_id)))
}

/// The remote vertex the proxy `handle` names stands for.
pub(crate) fn remote_of(handle: RemoteVertexId) -> Option<GlobalVertexId> {
    remote_of_vertex(VertexId::from(handle.raw()))
}

/// The remote vertex `vertex_id` stands for, when it is a proxy.
pub(crate) fn remote_of_vertex(vertex_id: VertexId) -> Option<GlobalVertexId> {
    let raw = u32::from(vertex_id);
    if !is_proxy(NodeId::new(raw)) {
        return None;
    }
    PROXY_TARGETS.with_borrow(|targets| targets.get(&raw))
}

/// The proxy that stands for `remote` here, if the shard holds one.
pub(crate) fn proxy_of(remote: GlobalVertexId) -> Option<VertexId> {
    if PROXIES.with_borrow(Vec::is_empty) {
        return None;
    }
    PROXY_NODES.with_borrow(|nodes| nodes.get(&remote).map(VertexId::from))
}

/// The proxy that stands for `remote` here, added when the shard holds none yet. Call it inside
/// the canonical write that adds the proxy's first edge.
///
/// # Errors
///
/// What adding a node fails with.
pub(crate) fn ensure(remote: GlobalVertexId) -> Result<VertexId, TopologyError> {
    if let Some(found) = proxy_of(remote) {
        return Ok(found);
    }
    let proxy = vertex::add()?;
    let raw = u32::from(proxy);
    PROXY_NODES.with_borrow_mut(|nodes| nodes.insert(remote, raw));
    PROXY_TARGETS.with_borrow_mut(|targets| targets.insert(raw, remote));
    PROXIES.with_borrow_mut(|proxies| proxies.push(raw));
    Ok(proxy)
}

/// Forgets `proxy` once it has no edges left, deleting its node; does nothing for a proxy that
/// still has edges or for a local vertex. Call it inside the canonical write that removed the
/// proxy's last edge. Returns whether the proxy went.
///
/// # Errors
///
/// What reading or deleting the node fails with.
pub(crate) fn release_if_bare(proxy: VertexId) -> Result<bool, TopologyError> {
    let raw = u32::from(proxy);
    let Some(remote) = remote_of_vertex(proxy) else {
        return Ok(false);
    };
    // A proxy that is detaching (its vertex is gone) leaves through its own work list entry.
    if vertex::state(proxy) != Some(vertex::VertexState::Proxy) {
        return Ok(false);
    }
    if !super::change::delete_detached_vertex(proxy)? {
        return Ok(false);
    }
    forget(raw, remote);
    Ok(true)
}

/// Drops the proxy `raw` for `remote` from the maps, its node being deleted.
fn forget(raw: u32, remote: GlobalVertexId) {
    PROXY_NODES.with_borrow_mut(|nodes| nodes.remove(&remote));
    PROXY_TARGETS.with_borrow_mut(|targets| targets.remove(&raw));
    PROXIES.with_borrow_mut(|proxies| {
        if let Ok(at) = proxies.binary_search(&raw) {
            proxies.remove(at);
        }
    });
}

/// Drops `vertex_id` from the maps once a detach has deleted its node; does nothing for a local
/// vertex.
pub(crate) fn forget_deleted(vertex_id: VertexId) {
    if let Some(remote) = remote_of_vertex(vertex_id) {
        forget(u32::from(vertex_id), remote);
    }
}

/// The shards whose vertices `vertex_id` has an edge to, through their proxies here.
pub(crate) fn remote_shards_of(vertex_id: VertexId) -> BTreeSet<ShardId> {
    let mut shards = BTreeSet::new();
    if PROXIES.with_borrow(Vec::is_empty) {
        return shards;
    }
    let vertex = node(vertex_id);
    with_graph(|graph| {
        for direction in [Direction::Out, Direction::In, Direction::Undirected] {
            for label in graph.edge_labels(vertex, direction) {
                let bucket = Bucket { label, direction };
                let _ =
                    parallel::visit_groups(graph, vertex, bucket, NodeId::new(0), |other, _| {
                        if let Some(remote) = remote_of_vertex(vertex_of(other)) {
                            shards.insert(remote.shard_id);
                        }
                        ControlFlow::<()>::Continue(())
                    });
            }
        }
    });
    shards
}

/// Records that `remote` is gone, so no copy delivered later writes an edge to it.
pub(crate) fn mark_gone(remote: GlobalVertexId) {
    GONE.with_borrow_mut(|gone| gone.insert(remote, ()));
}

/// Whether `remote`'s `DETACH DELETE` has reached this shard.
pub(crate) fn is_gone(remote: GlobalVertexId) -> bool {
    GONE.with_borrow(|gone| gone.contains_key(&remote))
}

/// How many proxies the shard holds.
pub(crate) fn count() -> usize {
    PROXIES.with_borrow(Vec::len)
}
