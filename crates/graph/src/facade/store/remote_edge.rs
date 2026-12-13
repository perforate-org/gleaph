//! Edges with one end on another shard (ADR 0161). Each such edge keeps both halves, each on the
//! shard of its own end: this shard holds the edge between its vertex and a proxy that stands
//! for the remote end, and the other shard holds the same edge between a proxy and its vertex.
//!
//! The two copies are the same edge in the store's terms: the same label, the same inline value,
//! and so the same rank among their parallel edges. Only one carries what is keyed by the edge
//! beyond its topology, its sidecar properties and its index postings: the home copy
//! ([`EdgeCopy`]). The Router writes both copies under one mutation (ADR 0029), so a copy is
//! written here alone and idempotence is the Router's.

use gleaph_graph_kernel::entry::{
    EdgeDirectedness, EdgeLabelId, EdgeOrientation, PropertyId, RemoteVertexId, VertexId,
};
use gleaph_graph_kernel::federation::{
    GlobalVertexId, RemoteCopy, RemoteCopyApplied, RemoteCopyEffect, RemoteCopyId, RemoteCopyOp,
    ShardId,
};
use gleaph_graph_kernel::plan_exec::MutationId;
use leaph_gql::Value;

use super::GraphStore;
use super::error::GraphStoreError;
use super::handle::EdgeHandle;
use super::helpers::{
    edge_storage_label, lara_label, validate_edge_inline_property_bytes_for_label,
};
use crate::facade::stable::REMOTE_COPIES;
use crate::facade::topology::insert::EdgeEnds;
use crate::facade::topology::{CanonicalEdgeOccurrence, change, proxy};

/// An edge with one end on this shard and the other on another, as this shard sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RemoteEdgeEnds {
    /// A directed edge from a vertex of this shard.
    Outgoing {
        source: VertexId,
        target: GlobalVertexId,
    },
    /// A directed edge into a vertex of this shard.
    Incoming {
        source: GlobalVertexId,
        target: VertexId,
    },
    /// An undirected edge.
    Undirected {
        local: VertexId,
        remote: GlobalVertexId,
    },
}

impl RemoteEdgeEnds {
    fn local(self) -> VertexId {
        match self {
            Self::Outgoing { source, .. } => source,
            Self::Incoming { target, .. } | Self::Undirected { local: target, .. } => target,
        }
    }

    fn remote(self) -> GlobalVertexId {
        match self {
            Self::Outgoing { target, .. } => target,
            Self::Incoming { source, .. } | Self::Undirected { remote: source, .. } => source,
        }
    }

    /// The edge's ends by global id, `local` being this shard's end: `(source, target)` of a
    /// directed edge, `(local, remote)` of an undirected one.
    fn global(self, local: GlobalVertexId) -> (GlobalVertexId, GlobalVertexId) {
        match self {
            Self::Outgoing { target, .. } => (local, target),
            Self::Incoming { source, .. } => (source, local),
            Self::Undirected { remote, .. } => (local, remote),
        }
    }

    /// The ends `copy` names as `shard` sees them; `None` unless exactly one end is on `shard`.
    fn of_copy(copy: &RemoteCopy, shard: ShardId) -> Option<Self> {
        let local = |end: GlobalVertexId| VertexId::from(end.local_vertex_id.raw());
        match (
            copy.directedness,
            copy.source.shard_id == shard,
            copy.target.shard_id == shard,
        ) {
            (_, true, true) | (_, false, false) => None,
            (EdgeDirectedness::Directed, true, false) => Some(Self::Outgoing {
                source: local(copy.source),
                target: copy.target,
            }),
            (EdgeDirectedness::Directed, false, true) => Some(Self::Incoming {
                source: copy.source,
                target: local(copy.target),
            }),
            (EdgeDirectedness::Undirected, true, false) => Some(Self::Undirected {
                local: local(copy.source),
                remote: copy.target,
            }),
            (EdgeDirectedness::Undirected, false, true) => Some(Self::Undirected {
                local: local(copy.target),
                remote: copy.source,
            }),
        }
    }

    const fn directedness(self) -> EdgeDirectedness {
        match self {
            Self::Outgoing { .. } | Self::Incoming { .. } => EdgeDirectedness::Directed,
            Self::Undirected { .. } => EdgeDirectedness::Undirected,
        }
    }

    /// The edge's ends in the store, the remote one being its proxy `proxy`.
    fn in_store(self, proxy: VertexId) -> EdgeEnds {
        match self {
            Self::Outgoing { source, .. } => EdgeEnds::Directed {
                source,
                target: proxy,
            },
            Self::Incoming { target, .. } => EdgeEnds::Directed {
                source: proxy,
                target,
            },
            Self::Undirected { local, .. } => EdgeEnds::Undirected { a: local, b: proxy },
        }
    }
}

/// Which of a remote edge's two copies a shard holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EdgeCopy {
    /// The copy that carries the edge's sidecar properties and index postings: the source's for
    /// a directed edge, the larger end's (by global id) for an undirected one. An edge between
    /// two vertices of one shard is its own home copy.
    Home,
    /// The copy that lets a walk leave from this shard's end: topology and inline value only.
    Mirror,
}

impl EdgeCopy {
    /// The copy the shard of `local` holds of an edge between `local` and `remote`.
    fn of(ends: RemoteEdgeEnds, local: GlobalVertexId) -> Self {
        let home = match ends {
            RemoteEdgeEnds::Outgoing { .. } => true,
            RemoteEdgeEnds::Incoming { .. } => false,
            RemoteEdgeEnds::Undirected { remote, .. } => local > remote,
        };
        if home { Self::Home } else { Self::Mirror }
    }
}

impl GraphStore {
    /// This shard's id: 0 on a standalone graph.
    fn own_shard(&self) -> ShardId {
        self.federation_routing()
            .map_or(ShardId::new(0), |routing| routing.shard_id)
    }

    /// The vertex of another shard that the remote handle `handle` names, when it names one.
    #[must_use]
    pub fn remote_vertex(&self, handle: RemoteVertexId) -> Option<GlobalVertexId> {
        proxy::remote_of(handle)
    }

    /// Which copy of its edge the canonical half `canonical` is.
    pub(crate) fn copy_at(&self, canonical: CanonicalEdgeOccurrence) -> EdgeCopy {
        let owner = canonical.owner_vertex_id;
        let target = canonical.target;
        let undirected = canonical.label_id.is_undirected();
        let ends = if target.is_remote() {
            self.remote_vertex(target.remote_vertex_id()).map(|remote| {
                if undirected {
                    RemoteEdgeEnds::Undirected {
                        local: owner,
                        remote,
                    }
                } else {
                    RemoteEdgeEnds::Outgoing {
                        source: owner,
                        target: remote,
                    }
                }
            })
        } else {
            proxy::remote_of_vertex(owner).map(|remote| {
                if undirected {
                    RemoteEdgeEnds::Undirected {
                        local: target.local_id(),
                        remote,
                    }
                } else {
                    RemoteEdgeEnds::Incoming {
                        source: remote,
                        target: target.local_id(),
                    }
                }
            })
        };
        ends.map_or(EdgeCopy::Home, |ends| self.copy_of(ends))
    }

    fn copy_of(&self, ends: RemoteEdgeEnds) -> EdgeCopy {
        let local = GlobalVertexId::from_posting_hit(self.own_shard(), u32::from(ends.local()));
        EdgeCopy::of(ends, local)
    }

    /// Fails unless `remote` is a vertex of another shard.
    fn ensure_remote(&self, remote: GlobalVertexId) -> Result<(), GraphStoreError> {
        if remote.shard_id == self.own_shard() {
            return Err(GraphStoreError::RemoteEndOnThisShard(remote));
        }
        Ok(())
    }

    /// Inserts this shard's copy of an edge between `ends`, carrying `inline_property_bytes`,
    /// with the proxy of its remote end, added if the shard holds none yet. The home copy takes
    /// `properties` and the edge's index postings; the mirror copy takes neither, so it refuses
    /// properties. Returns the copy's canonical half and which copy it is.
    ///
    /// # Errors
    ///
    /// [`GraphStoreError::RemoteEndOnThisShard`] when the remote end is a vertex of this shard,
    /// [`GraphStoreError::VertexTombstoned`] when the local end is not live,
    /// [`GraphStoreError::MirrorEdgeProperties`] when a mirror copy is given properties, and
    /// what inserting an edge between two local vertices fails with.
    pub(crate) fn insert_remote_edge(
        &self,
        ends: RemoteEdgeEnds,
        catalog_label: Option<EdgeLabelId>,
        inline_property_bytes: &[u8],
        properties: Vec<(PropertyId, Value)>,
        mutation_id: MutationId,
    ) -> Result<(EdgeHandle, EdgeCopy), GraphStoreError> {
        self.ensure_remote(ends.remote())?;
        self.assert_local_vertex_writable(ends.local())?;
        let copy = self.copy_of(ends);
        if copy == EdgeCopy::Mirror && !properties.is_empty() {
            return Err(GraphStoreError::MirrorEdgeProperties);
        }
        Self::validate_catalog_edge_label(catalog_label)?;
        validate_edge_inline_property_bytes_for_label(catalog_label, inline_property_bytes)?;
        let proxy = proxy::ensure(ends.remote())?;
        let inserted = match (copy, ends.in_store(proxy)) {
            (EdgeCopy::Home, EdgeEnds::Directed { source, target }) => self
                .insert_directed_edge_with_inline_property_bytes_and_properties(
                    source,
                    target,
                    catalog_label,
                    inline_property_bytes,
                    properties,
                    mutation_id,
                ),
            (EdgeCopy::Home, EdgeEnds::Undirected { a, b }) => self
                .insert_undirected_edge_with_inline_property_bytes_and_properties(
                    a,
                    b,
                    catalog_label,
                    inline_property_bytes,
                    properties,
                    mutation_id,
                ),
            (EdgeCopy::Mirror, store_ends) => {
                let label = lara_label(edge_storage_label(catalog_label, ends.directedness()));
                crate::facade::topology::insert::insert_edge(
                    store_ends,
                    label,
                    inline_property_bytes,
                )
                .map(|(canonical, moves)| {
                    // A mirror copy's parallel edges are mirror copies too (they join the same
                    // two ends), so nothing is keyed by their ranks.
                    drop(moves);
                    EdgeHandle::of_canonical(canonical)
                })
                .map_err(GraphStoreError::from)
            }
        };
        match inserted {
            Ok(handle) => {
                if copy == EdgeCopy::Home {
                    self.pin_mirror(
                        ends,
                        RemoteCopyOp::Insert,
                        catalog_label,
                        inline_property_bytes,
                        mutation_id,
                    );
                }
                Ok((handle, copy))
            }
            Err(error) => {
                proxy::release_if_bare(proxy)?;
                Err(error)
            }
        }
    }

    /// Pins, for the other shard of `ends`, the mirror copy of the home copy just written or
    /// removed here, in the same canonical segment.
    fn pin_mirror(
        &self,
        ends: RemoteEdgeEnds,
        op: RemoteCopyOp,
        label: Option<EdgeLabelId>,
        inline_property_bytes: &[u8],
        mutation_id: MutationId,
    ) {
        let local = GlobalVertexId::from_posting_hit(self.own_shard(), u32::from(ends.local()));
        let (source, target) = ends.global(local);
        let copy = RemoteCopy {
            op,
            source,
            target,
            directedness: ends.directedness(),
            label,
            inline_property_bytes: inline_property_bytes.to_vec(),
        };
        REMOTE_COPIES
            .with_borrow_mut(|copies| copies.pin(mutation_id, ends.remote().shard_id, copy));
    }

    /// Deletes this shard's copy of the edge between `ends` of `catalog_label` at `rank` among
    /// its parallel edges, with what the home copy carries, and the proxy of its remote end once
    /// it has no edges left. Returns whether the copy was there.
    ///
    /// # Errors
    ///
    /// [`GraphStoreError::RemoteEndOnThisShard`] when the remote end is a vertex of this shard,
    /// and what deleting an edge between two local vertices fails with.
    pub(crate) fn delete_remote_edge(
        &self,
        ends: RemoteEdgeEnds,
        catalog_label: Option<EdgeLabelId>,
        rank: u32,
        mutation_id: MutationId,
    ) -> Result<bool, GraphStoreError> {
        self.ensure_remote(ends.remote())?;
        let Some(proxy) = proxy::proxy_of(ends.remote()) else {
            return Ok(false);
        };
        let label = lara_label(edge_storage_label(catalog_label, ends.directedness()));
        let (owner, target) = match ends.in_store(proxy) {
            EdgeEnds::Directed { source, target } => (source, target),
            EdgeEnds::Undirected { a, b } => {
                let owner = super::helpers::canonical_undirected_owner(a, b);
                (owner, if owner == a { b } else { a })
            }
        };
        let canonical = CanonicalEdgeOccurrence {
            orientation: EdgeOrientation::Forward,
            owner_vertex_id: owner,
            label_id: label,
            target: proxy::reference_to(target),
            slot_index: rank.into(),
        };
        let removed = match self.copy_of(ends) {
            EdgeCopy::Home => match self
                .commit_delete_edge_by_handle(EdgeHandle::of_canonical(canonical), mutation_id)
            {
                Ok(()) => {
                    self.pin_mirror(
                        ends,
                        RemoteCopyOp::Delete { rank },
                        catalog_label,
                        &[],
                        mutation_id,
                    );
                    true
                }
                Err(GraphStoreError::EdgeNotFound { .. }) => false,
                Err(error) => return Err(error),
            },
            EdgeCopy::Mirror => change::remove_edge(canonical)?.is_some_and(|moves| {
                drop(moves);
                true
            }),
        };
        proxy::release_if_bare(proxy)?;
        Ok(removed)
    }
}

/// What a shard did with one copy another shard sent it.
#[derive(Debug)]
enum CopyOutcome {
    /// Written now.
    Applied,
    /// Written before: a redelivery.
    AlreadyApplied,
    /// Not written, for good: the copy names no vertex of this shard, its local end is gone, or
    /// it would be a home copy. It stays pinned on the sending shard.
    Refused(GraphStoreError),
}

impl CopyOutcome {
    /// Whether the sending shard may unpin the copy.
    #[cfg(test)]
    const fn is_written(&self) -> bool {
        matches!(self, Self::Applied | Self::AlreadyApplied)
    }

    fn wire(self) -> RemoteCopyApplied {
        match self {
            Self::Applied | Self::AlreadyApplied => RemoteCopyApplied::Written,
            Self::Refused(error) => RemoteCopyApplied::Refused {
                detail: error.to_string(),
            },
        }
    }
}

impl GraphStore {
    /// Up to `limit` of `mutation_id`'s pinned copies numbered past `after`. Only an empty page
    /// ends them.
    pub(crate) fn remote_copies_page(
        &self,
        mutation_id: MutationId,
        after: Option<u64>,
        limit: usize,
    ) -> Vec<RemoteCopyEffect> {
        REMOTE_COPIES.with_borrow(|copies| copies.page(mutation_id, after, limit))
    }

    /// Unpins the copies `ids`, which the Router has delivered.
    pub(crate) fn ack_remote_copies(&self, ids: impl IntoIterator<Item = RemoteCopyId>) {
        REMOTE_COPIES.with_borrow_mut(|copies| {
            for id in ids {
                copies.ack(id);
            }
        });
    }

    /// Forgets that the copies `ids` from `from` were written, once `from` has unpinned them.
    pub(crate) fn forget_remote_copies(
        &self,
        from: ShardId,
        ids: impl IntoIterator<Item = RemoteCopyId>,
    ) {
        REMOTE_COPIES.with_borrow_mut(|copies| {
            for id in ids {
                copies.forget_applied(from, id);
            }
        });
    }

    /// Writes the copies `effects` that shard `from` sent, each once, and answers for each.
    pub(crate) fn apply_remote_copies(
        &self,
        from: ShardId,
        effects: &[RemoteCopyEffect],
    ) -> Vec<RemoteCopyApplied> {
        effects
            .iter()
            .map(|effect| self.apply_remote_copy(from, effect).wire())
            .collect()
    }

    /// Writes the copy `effect` that shard `from` sent, once: a copy already written is not
    /// written again.
    fn apply_remote_copy(&self, from: ShardId, effect: &RemoteCopyEffect) -> CopyOutcome {
        let shard = self.own_shard();
        let Some(ends) = RemoteEdgeEnds::of_copy(&effect.copy, shard)
            .filter(|ends| effect.to_shard == shard && ends.remote().shard_id == from)
        else {
            return CopyOutcome::Refused(GraphStoreError::RemoteCopyMisaddressed);
        };
        if REMOTE_COPIES.with_borrow(|copies| copies.was_applied(from, effect.id)) {
            return CopyOutcome::AlreadyApplied;
        }
        if self.copy_of(ends) == EdgeCopy::Home {
            return CopyOutcome::Refused(GraphStoreError::RemoteCopyMisaddressed);
        }
        let copy = &effect.copy;
        let written = match copy.op {
            RemoteCopyOp::Insert => self
                .insert_remote_edge(
                    ends,
                    copy.label,
                    &copy.inline_property_bytes,
                    Vec::new(),
                    effect.id.mutation_id,
                )
                .map(|_| ()),
            RemoteCopyOp::Delete { rank } => self
                .delete_remote_edge(ends, copy.label, rank, effect.id.mutation_id)
                .map(|_| ()),
        };
        match written {
            Ok(()) => {
                REMOTE_COPIES.with_borrow_mut(|copies| copies.record_applied(from, effect.id));
                CopyOutcome::Applied
            }
            Err(error) => CopyOutcome::Refused(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use gleaph_graph_kernel::entry::{EdgeTarget, VertexId};
    use gleaph_graph_kernel::federation::{GlobalVertexId, LocalVertexId, ShardId};

    use super::{EdgeCopy, RemoteEdgeEnds};
    use crate::facade::store::{GraphStore, GraphStoreError};
    use crate::facade::topology::proxy;
    use crate::facade::topology::vertex::VertexState;

    /// A vertex of shard 1; the store under test is the standalone shard 0.
    fn remote(local: u32) -> GlobalVertexId {
        GlobalVertexId::new(ShardId::new(1), LocalVertexId::new(local))
    }

    fn outgoing(store: &GraphStore, source: VertexId, target: GlobalVertexId) -> EdgeCopy {
        store
            .insert_remote_edge(
                RemoteEdgeEnds::Outgoing { source, target },
                None,
                &[],
                Vec::new(),
                0.into(),
            )
            .expect("insert remote edge")
            .1
    }

    /// The remote vertex an edge read at a vertex of this shard points to.
    fn remote_target(store: &GraphStore, target: EdgeTarget) -> Option<GlobalVertexId> {
        match target {
            EdgeTarget::Remote(handle) => store.remote_vertex(handle),
            EdgeTarget::Local(_) => None,
        }
    }

    #[test]
    fn outgoing_edge_reads_as_remote_and_its_proxy_is_no_vertex() {
        let store = GraphStore::new();
        let source = store.insert_vertex().expect("source");
        assert_eq!(outgoing(&store, source, remote(7)), EdgeCopy::Home);

        let edges = store.directed_out_edges(source).expect("out edges");
        assert_eq!(edges.len(), 1);
        let target = edges[0].edge_target().expect("target");
        assert_eq!(remote_target(&store, target), Some(remote(7)));

        let proxy = proxy::proxy_of(remote(7)).expect("proxy");
        assert_eq!(store.vertex_state(proxy), Some(VertexState::Proxy));
        assert!(!store.is_vertex_live(proxy));
        assert!(
            store
                .assert_local_vertex_writable(proxy)
                .is_err_and(|error| matches!(error, GraphStoreError::VertexTombstoned)),
            "a request cannot use a proxy as a local vertex"
        );
    }

    #[test]
    fn one_proxy_stands_for_each_remote_vertex() {
        let store = GraphStore::new();
        let a = store.insert_vertex().expect("a");
        let b = store.insert_vertex().expect("b");
        outgoing(&store, a, remote(7));
        outgoing(&store, b, remote(7));
        outgoing(&store, a, remote(7));
        outgoing(&store, a, remote(8));
        assert_eq!(proxy::count(), 2);
        assert_eq!(store.directed_out_edges(a).expect("a").len(), 3);
    }

    #[test]
    fn incoming_edge_is_a_mirror_without_properties() {
        let store = GraphStore::new();
        let target = store.insert_vertex().expect("target");
        let ends = RemoteEdgeEnds::Incoming {
            source: remote(3),
            target,
        };
        let refused = store.insert_remote_edge(
            ends,
            None,
            &[],
            vec![(
                gleaph_graph_kernel::entry::PropertyId::from_raw(234),
                leaph_gql::Value::Int64(1),
            )],
            0.into(),
        );
        assert!(matches!(
            refused,
            Err(GraphStoreError::MirrorEdgeProperties)
        ));
        assert_eq!(proxy::count(), 0, "a refused insert adds no proxy");

        let (handle, copy) = store
            .insert_remote_edge(ends, None, &[], Vec::new(), 0.into())
            .expect("insert mirror");
        assert_eq!(copy, EdgeCopy::Mirror);
        assert_eq!(handle.target.local_id(), target);
        assert_eq!(
            store.copy_at(handle.occurrence(gleaph_graph_kernel::entry::EdgeOrientation::Forward,)),
            EdgeCopy::Mirror
        );

        let edges = store.directed_in_edges(target).expect("in edges");
        assert_eq!(edges.len(), 1);
        let source = edges[0].edge_target().expect("source");
        assert_eq!(remote_target(&store, source), Some(remote(3)));
    }

    #[test]
    fn undirected_home_is_the_larger_end() {
        let store = GraphStore::new();
        let local = store.insert_vertex().expect("local");
        let (handle, copy) = store
            .insert_remote_edge(
                RemoteEdgeEnds::Undirected {
                    local,
                    remote: remote(0),
                },
                None,
                &[],
                Vec::new(),
                0.into(),
            )
            .expect("insert undirected");
        // Shard 0's vertex is smaller than any of shard 1's.
        assert_eq!(copy, EdgeCopy::Mirror);
        assert_eq!(
            store.copy_at(handle.occurrence(gleaph_graph_kernel::entry::EdgeOrientation::Forward)),
            EdgeCopy::Mirror
        );
        assert_eq!(store.undirected_edges(local).expect("edges").len(), 1);
    }

    #[test]
    fn deleting_the_last_edge_releases_the_proxy() {
        let store = GraphStore::new();
        let source = store.insert_vertex().expect("source");
        outgoing(&store, source, remote(7));
        outgoing(&store, source, remote(7));
        let ends = RemoteEdgeEnds::Outgoing {
            source,
            target: remote(7),
        };
        assert!(
            store
                .delete_remote_edge(ends, None, 1, 0.into())
                .expect("delete")
        );
        assert_eq!(proxy::count(), 1);
        assert!(
            store
                .delete_remote_edge(ends, None, 0, 0.into())
                .expect("delete")
        );
        assert_eq!(proxy::count(), 0);
        assert!(proxy::proxy_of(remote(7)).is_none());
        assert!(store.directed_out_edges(source).expect("out").is_empty());
        assert!(
            !store
                .delete_remote_edge(ends, None, 0, 0.into())
                .expect("absent")
        );
    }

    #[test]
    fn deleting_a_mirror_releases_its_proxy() {
        let store = GraphStore::new();
        let target = store.insert_vertex().expect("target");
        let ends = RemoteEdgeEnds::Incoming {
            source: remote(3),
            target,
        };
        store
            .insert_remote_edge(ends, None, &[], Vec::new(), 0.into())
            .expect("insert mirror");
        assert!(
            store
                .delete_remote_edge(ends, None, 0, 0.into())
                .expect("delete")
        );
        assert_eq!(proxy::count(), 0);
        assert!(store.directed_in_edges(target).expect("in").is_empty());
    }

    #[test]
    fn remote_end_on_this_shard_is_refused() {
        let store = GraphStore::new();
        let source = store.insert_vertex().expect("source");
        let own = GlobalVertexId::new(ShardId::new(0), LocalVertexId::new(0));
        let refused = store.insert_remote_edge(
            RemoteEdgeEnds::Outgoing {
                source,
                target: own,
            },
            None,
            &[],
            Vec::new(),
            0.into(),
        );
        assert!(matches!(
            refused,
            Err(GraphStoreError::RemoteEndOnThisShard(end)) if end == own
        ));
    }

    #[test]
    fn walks_on_this_shard_pass_over_proxies() {
        let store = GraphStore::new();
        let a = store.insert_vertex().expect("a");
        let b = store.insert_vertex().expect("b");
        store.insert_directed_edge(a, b, None).expect("local edge");
        outgoing(&store, a, remote(7));
        let mut out = Vec::new();
        let read =
            crate::facade::topology::read::neighbors_capped(a, 10, &mut out).expect("neighbors");
        assert_eq!((read, out), (1, vec![b]));
    }

    #[test]
    fn a_home_copy_pins_the_mirror_the_other_shard_owes() {
        use gleaph_graph_kernel::entry::EdgeDirectedness;
        use gleaph_graph_kernel::federation::RemoteCopyOp;
        use gleaph_graph_kernel::plan_exec::MutationId;

        let store = GraphStore::new();
        let source = store.insert_vertex().expect("source");
        let ends = RemoteEdgeEnds::Outgoing {
            source,
            target: remote(7),
        };
        store
            .insert_remote_edge(ends, None, &[], Vec::new(), MutationId::new(9))
            .expect("insert");
        let pinned = store.remote_copies_page(MutationId::new(9), None, 8);
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned[0].to_shard, ShardId::new(1));
        assert_eq!(pinned[0].copy.op, RemoteCopyOp::Insert);
        assert_eq!(pinned[0].copy.directedness, EdgeDirectedness::Directed);
        assert_eq!(
            (pinned[0].copy.source, pinned[0].copy.target),
            (
                GlobalVertexId::new(ShardId::new(0), LocalVertexId::new(u32::from(source))),
                remote(7)
            )
        );

        assert!(
            store
                .delete_remote_edge(ends, None, 0, MutationId::new(10))
                .expect("delete")
        );
        let pinned = store.remote_copies_page(MutationId::new(10), None, 8);
        assert_eq!(pinned[0].copy.op, RemoteCopyOp::Delete { rank: 0 });

        store.ack_remote_copies(
            store
                .remote_copies_page(MutationId::new(9), None, 8)
                .into_iter()
                .map(|effect| effect.id),
        );
        assert!(
            store
                .remote_copies_page(MutationId::new(9), None, 8)
                .is_empty()
        );
    }

    /// A copy shard 1 sends this shard (0) of an edge from its vertex `source` to `target` here.
    fn sent(
        target: VertexId,
        op: gleaph_graph_kernel::federation::RemoteCopyOp,
        sequence: u64,
    ) -> gleaph_graph_kernel::federation::RemoteCopyEffect {
        use gleaph_graph_kernel::federation::{RemoteCopy, RemoteCopyEffect, RemoteCopyId};
        RemoteCopyEffect {
            id: RemoteCopyId {
                mutation_id: gleaph_graph_kernel::plan_exec::MutationId::new(4),
                sequence,
            },
            to_shard: ShardId::new(0),
            copy: RemoteCopy {
                op,
                source: remote(3),
                target: GlobalVertexId::new(ShardId::new(0), LocalVertexId::new(u32::from(target))),
                directedness: gleaph_graph_kernel::entry::EdgeDirectedness::Directed,
                label: None,
                inline_property_bytes: Vec::new(),
            },
        }
    }

    #[test]
    fn a_sent_copy_is_written_once() {
        use super::CopyOutcome;
        use gleaph_graph_kernel::federation::RemoteCopyOp;

        let store = GraphStore::new();
        let target = store.insert_vertex().expect("target");
        let insert = sent(target, RemoteCopyOp::Insert, 0);
        assert!(matches!(
            store.apply_remote_copy(ShardId::new(1), &insert),
            CopyOutcome::Applied
        ));
        assert!(matches!(
            store.apply_remote_copy(ShardId::new(1), &insert),
            CopyOutcome::AlreadyApplied
        ));
        assert_eq!(store.directed_in_edges(target).expect("in").len(), 1);
        assert!(
            store
                .remote_copies_page(insert.id.mutation_id, None, 8)
                .is_empty(),
            "a mirror pins nothing"
        );

        let delete = sent(target, RemoteCopyOp::Delete { rank: 0 }, 1);
        assert!(
            store
                .apply_remote_copy(ShardId::new(1), &delete)
                .is_written()
        );
        assert!(store.directed_in_edges(target).expect("in").is_empty());
        assert_eq!(proxy::count(), 0);
    }

    #[test]
    fn a_misaddressed_copy_is_refused() {
        use super::CopyOutcome;
        use gleaph_graph_kernel::federation::RemoteCopyOp;

        let store = GraphStore::new();
        let target = store.insert_vertex().expect("target");
        let insert = sent(target, RemoteCopyOp::Insert, 0);
        // Sent by a shard that is not the remote end's.
        assert!(matches!(
            store.apply_remote_copy(ShardId::new(2), &insert),
            CopyOutcome::Refused(GraphStoreError::RemoteCopyMisaddressed)
        ));
        // A home copy (the source is here) is never sent.
        let mut home = insert.clone();
        core::mem::swap(&mut home.copy.source, &mut home.copy.target);
        assert!(matches!(
            store.apply_remote_copy(ShardId::new(1), &home),
            CopyOutcome::Refused(GraphStoreError::RemoteCopyMisaddressed)
        ));
        assert!(store.directed_in_edges(target).expect("in").is_empty());
        assert!(store.directed_out_edges(target).expect("out").is_empty());
    }
}
