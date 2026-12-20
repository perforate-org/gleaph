//! Local index domain: graph-wide edge property postings live on graph-index (ADR 0009); the
//! per-vertex edge postings (ADR 0173) live here, beside the edges, and are written with them.
//!
//! A per-vertex index holds every edge of its label once: under its value when the edge has
//! the property, under `NULL` otherwise. Every write keeps that one rule:
//! - a new edge is posted as `NULL` ([`GraphStore::post_new_edge_per_vertex`]);
//! - a value set replaces the `NULL` posting, a value removed leaves one
//!   ([`GraphStore::apply_per_vertex_posting`]);
//! - an edge going away takes its `NULL` posting with it, after its values were removed
//!   ([`GraphStore::commit_clear_edge_local_indexes_at_canonical`]);
//! - an edge moving to another rank carries its posting along, valued or not.

use crate::facade::stable::edge_properties::PropertyEdge;
use crate::facade::stable::per_vertex_edges::{
    PerVertexBuild, PerVertexEdgeKey, PostedEdge, PostedValue,
};
use crate::facade::stable::{PER_VERTEX_EDGE_BUILDS, PER_VERTEX_EDGE_POSTINGS};
use crate::facade::topology::change::EdgeSlotMove;
use crate::index::edge_pending;
use gleaph_graph_kernel::entry::{EdgeDirectedness, EdgeOrder, EdgeOrientation, VertexId};
use gleaph_graph_kernel::federation::{
    PerVertexEdgeIndexAction, PerVertexEdgeIndexProgress, PerVertexEdgeIndexStep,
};
use gleaph_graph_kernel::index::{EdgeIndexPlacement, PhysicalIndexId};
use leaph_gql_planner::plan::KeyOrder;

use super::GraphStore;
use super::error::GraphStoreError;
use super::handle::EdgeHandle;

/// One change to an edge's posting in one per-vertex edge index.
pub(crate) enum PerVertexPosting {
    /// The edge took `value` (its `NULL` posting, if any, goes).
    Post(Vec<u8>),
    /// The edge lost `value` (it is posted as `NULL` instead).
    Unpost(Vec<u8>),
    /// The edge, posted under `value`, moved to rank `to`.
    Rerank { value: Vec<u8>, to: u32 },
}

fn key(
    physical_index_id: PhysicalIndexId,
    edge: PropertyEdge,
    value: PostedValue,
) -> PerVertexEdgeKey {
    PerVertexEdgeKey {
        physical_index_id,
        owner: u32::from(edge.owner_vertex_id()),
        value,
        target: edge.target().raw(),
        rank: edge.slot_index(),
    }
}

impl GraphStore {
    pub(super) fn commit_remove_all_edge_equality_postings(
        &self,
        _owner_vertex_id: VertexId,
        _label_id: u16,
        _slot_index: u32,
    ) {
        // Edge equality postings live on graph-index (ADR 0009); removals enqueue via edge_pending.
    }

    /// Removes an edge's index postings, at its canonical half, before the edge itself goes.
    pub(super) fn commit_clear_edge_local_indexes_at_canonical(&self, handle: EdgeHandle) {
        let edge = handle.property_edge();
        edge_pending::enqueue_removals_for_edge(edge);
        // Its values were removed above (and its INLINE values before), each leaving `NULL`.
        PER_VERTEX_EDGE_POSTINGS.with_borrow_mut(|postings| {
            for (membership, _) in
                crate::index::catalog_context::per_vertex_edge_memberships(edge.label_id())
            {
                postings.remove(&key(membership.physical_index_id, edge, PostedValue::Null));
            }
        });
    }

    /// Posts a new edge as `NULL` in every per-vertex index of its label; setting a property
    /// then replaces that posting.
    pub(super) fn post_new_edge_per_vertex(edge: PropertyEdge) {
        let memberships =
            crate::index::catalog_context::per_vertex_edge_memberships(edge.label_id());
        if memberships.is_empty() {
            return;
        }
        PER_VERTEX_EDGE_POSTINGS.with_borrow_mut(|postings| {
            for (membership, _) in memberships {
                postings.insert(key(membership.physical_index_id, edge, PostedValue::Null));
            }
        });
    }

    /// Applies one change to `edge`'s posting in the per-vertex index `physical_index_id`.
    pub(crate) fn apply_per_vertex_posting(
        physical_index_id: PhysicalIndexId,
        edge: PropertyEdge,
        change: PerVertexPosting,
    ) {
        PER_VERTEX_EDGE_POSTINGS.with_borrow_mut(|postings| match change {
            PerVertexPosting::Post(value) => {
                postings.remove(&key(physical_index_id, edge, PostedValue::Null));
                postings.insert(key(physical_index_id, edge, PostedValue::Value(value)));
            }
            PerVertexPosting::Unpost(value) => {
                postings.remove(&key(physical_index_id, edge, PostedValue::Value(value)));
                postings.insert(key(physical_index_id, edge, PostedValue::Null));
            }
            PerVertexPosting::Rerank { value, to } => {
                postings.rerank(&key(physical_index_id, edge, PostedValue::Value(value)), to);
            }
        });
    }

    /// Carries the `NULL` postings of one bucket's moved edges to their new ranks, in the
    /// moves' order; their valued postings move with their properties.
    pub(super) fn rerank_unvalued_per_vertex(owner_vertex_id: VertexId, moves: &[EdgeSlotMove]) {
        let Some(label) = moves.first().map(|moved| moved.label_id.raw()) else {
            return;
        };
        let memberships = crate::index::catalog_context::per_vertex_edge_memberships(label);
        if memberships.is_empty() {
            return;
        }
        PER_VERTEX_EDGE_POSTINGS.with_borrow_mut(|postings| {
            for moved in moves {
                let edge =
                    PropertyEdge::new(owner_vertex_id, label, moved.target, moved.old_slot_index);
                for (membership, _) in &memberships {
                    postings.rerank(
                        &key(membership.physical_index_id, edge, PostedValue::Null),
                        moved.new_slot_index,
                    );
                }
            }
        });
    }

    /// Up to `limit` of `owner`'s edges in the per-vertex index `physical_index_id`, by value in
    /// `order`, past `after` when it resumes an earlier page.
    pub(crate) fn per_vertex_edge_page(
        physical_index_id: PhysicalIndexId,
        owner: VertexId,
        order: KeyOrder,
        after: Option<&PostedEdge>,
        limit: usize,
    ) -> Vec<PostedEdge> {
        PER_VERTEX_EDGE_POSTINGS.with_borrow(|postings| {
            postings
                .owner_edges(physical_index_id, u32::from(owner), order, after)
                .take(limit)
                .collect()
        })
    }
}

impl GraphStore {
    /// Runs one step of building or dropping a per-vertex edge index on this shard.
    ///
    /// A build posts every edge of the label, whole owners at a time from where the last step
    /// stopped, as it is now; writes meanwhile keep the edges they touch posted, so posting an
    /// edge again only confirms it. Once every owner is done the index is built and reads may
    /// rely on it. A build step for an index the catalog no longer names does nothing. A drop
    /// removes the index's postings and then its build record.
    ///
    /// # Errors
    ///
    /// Returns an error when the edges of an owner cannot be read or an INLINE value does not
    /// decode; the owners posted before stay posted and the next step starts at the failing one.
    pub(crate) fn per_vertex_edge_index_step(
        &self,
        step: &PerVertexEdgeIndexStep,
    ) -> Result<PerVertexEdgeIndexProgress, GraphStoreError> {
        let id = step.physical_index_id;
        match step.action {
            PerVertexEdgeIndexAction::Drop { max_postings } => {
                let gone = PER_VERTEX_EDGE_POSTINGS
                    .with_borrow_mut(|postings| postings.purge(id, max_postings));
                if !gone {
                    return Ok(PerVertexEdgeIndexProgress::Continuing);
                }
                PER_VERTEX_EDGE_BUILDS.with_borrow_mut(|builds| builds.forget(id));
                Ok(PerVertexEdgeIndexProgress::Finished)
            }
            PerVertexEdgeIndexAction::Build { max_edges } => {
                let named = crate::index::catalog_context::edge_index_placement(id)
                    == Some(EdgeIndexPlacement::PerVertex);
                let next_owner = match PER_VERTEX_EDGE_BUILDS.with_borrow(|builds| builds.get(id)) {
                    _ if !named => return Ok(PerVertexEdgeIndexProgress::Finished),
                    Some(PerVertexBuild::Built) => return Ok(PerVertexEdgeIndexProgress::Finished),
                    Some(PerVertexBuild::Building { next_owner }) => next_owner,
                    None => 0,
                };
                let build = self.post_owners(step, next_owner, max_edges)?;
                PER_VERTEX_EDGE_BUILDS.with_borrow_mut(|builds| builds.set(id, build));
                Ok(match build {
                    PerVertexBuild::Built => PerVertexEdgeIndexProgress::Finished,
                    PerVertexBuild::Building { .. } => PerVertexEdgeIndexProgress::Continuing,
                })
            }
        }
    }

    /// Posts the edges of whole owners from `next_owner` until at least `max_edges` are posted,
    /// and returns how far the build got.
    fn post_owners(
        &self,
        step: &PerVertexEdgeIndexStep,
        mut next_owner: u32,
        max_edges: u32,
    ) -> Result<PerVertexBuild, GraphStoreError> {
        let wire = super::helpers::wire_catalog_label(Some(step.label), EdgeDirectedness::Directed);
        let end = self.vertex_count();
        let mut posted = 0u32;
        while posted < max_edges {
            let Some(owner) =
                self.first_out_edge_owner(next_owner..end, step.label, EdgeDirectedness::Directed)?
            else {
                return Ok(PerVertexBuild::Built);
            };
            let owner_id = VertexId::from(owner);
            let mut edges = Vec::new();
            self.for_each_directed_out_edges_for_label_with_inline_property_bytes(
                owner_id,
                step.label,
                EdgeOrder::Ascending,
                |edge| edges.push(edge),
            )?;
            for edge in edges {
                let handle = EdgeHandle::of_row(owner_id, wire, &edge);
                // A mirror copy of a remote edge carries no properties or postings (ADR 0161).
                if self.copy_at(handle.occurrence(EdgeOrientation::Forward))
                    == super::remote_edge::EdgeCopy::Mirror
                {
                    continue;
                }
                let value = self.posted_value(step, handle, edge.edge_inline_property_bytes())?;
                PER_VERTEX_EDGE_POSTINGS.with_borrow_mut(|postings| {
                    let edge = handle.property_edge();
                    if value != PostedValue::Null {
                        postings.remove(&key(step.physical_index_id, edge, PostedValue::Null));
                    }
                    postings.insert(key(step.physical_index_id, edge, value));
                });
                posted = posted.saturating_add(1);
            }
            next_owner = owner.saturating_add(1);
        }
        Ok(PerVertexBuild::Building { next_owner })
    }

    /// The value `handle`'s edge is posted under: its INLINE or sidecar value's index key, or
    /// `NULL` when it has none (or one no index can order), as maintenance posts it.
    fn posted_value(
        &self,
        step: &PerVertexEdgeIndexStep,
        handle: EdgeHandle,
        inline_property_bytes: &[u8],
    ) -> Result<PostedValue, GraphStoreError> {
        let inline =
            crate::property::inline_index_values(handle.label_id.raw(), inline_property_bytes)
                .map_err(|detail| GraphStoreError::FederatedExpandPayload { detail })?
                .into_iter()
                .find(|(membership, _, _)| membership.physical_index_id == step.physical_index_id)
                .map(|(_, _, value)| value);
        let value =
            inline.or_else(|| self.edge_property_at_canonical_handle(handle, step.property));
        Ok(value
            .as_ref()
            .and_then(crate::property::sortable_index_key)
            .map_or(PostedValue::Null, PostedValue::Value))
    }

    /// Whether every edge this shard held when the per-vertex index `physical_index_id` was
    /// created is posted, so a read can rely on it.
    pub(crate) fn per_vertex_index_built(physical_index_id: PhysicalIndexId) -> bool {
        PER_VERTEX_EDGE_BUILDS.with_borrow(|builds| builds.get(physical_index_id))
            == Some(PerVertexBuild::Built)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::stable::per_vertex_edges::PostedValue;
    use gleaph_graph_kernel::entry::{
        EdgeDirectedness, EdgeLabelId, EdgeOrientation, PropertyId, TaggedEdgeLabelId,
    };
    use gleaph_graph_kernel::index::{
        EdgeIndexDirection, EdgeIndexPlacement, IndexMaintenancePhase, IndexedEdgeMembership,
        IndexedPropertyCatalog,
    };
    use leaph_gql::Value;

    const INDEX: u64 = 301;

    fn index() -> PhysicalIndexId {
        PhysicalIndexId::new(INDEX).expect("index id")
    }

    fn per_vertex_catalog(
        label: EdgeLabelId,
        property: PropertyId,
    ) -> crate::index::catalog_context::CatalogGuard {
        crate::index::catalog_context::enter(IndexedPropertyCatalog {
            edge_indexes: vec![IndexedEdgeMembership {
                physical_index_id: index(),
                catalog_epoch: 1,
                phase: IndexMaintenancePhase::Active,
                label_id: label.raw(),
                property_id: property.raw(),
                direction: EdgeIndexDirection::Outgoing,
                field_path: String::new(),
                placement: EdgeIndexPlacement::PerVertex,
            }],
            ..Default::default()
        })
    }

    /// `owner`'s edges of `wire` as the index must hold them: each under its value's key or
    /// `NULL`, in key order.
    fn expected(
        store: &GraphStore,
        owner: VertexId,
        wire: TaggedEdgeLabelId,
        property: PropertyId,
    ) -> Vec<PostedEdge> {
        let mut edges: Vec<PostedEdge> = store
            .directed_out_edges(owner)
            .expect("out edges")
            .into_iter()
            .filter(|edge| edge.label_id == wire.raw())
            .map(|edge| {
                let handle = EdgeHandle::of_row(owner, wire, &edge);
                let value = store
                    .edge_property_at_canonical_handle(handle, property)
                    .map_or(PostedValue::Null, |value| {
                        PostedValue::Value(
                            crate::property::sortable_index_key(&value).expect("index key"),
                        )
                    });
                PostedEdge {
                    value,
                    target: edge.target.raw(),
                    rank: edge.edge_slot_index.raw(),
                }
            })
            .collect();
        edges.sort_by(|a, b| (&a.value, a.target, a.rank).cmp(&(&b.value, b.target, b.rank)));
        edges
    }

    fn posted(owner: VertexId, order: KeyOrder) -> Vec<PostedEdge> {
        // Two-edge pages, so every read also resumes.
        let mut out: Vec<PostedEdge> = Vec::new();
        loop {
            let page = GraphStore::per_vertex_edge_page(index(), owner, order, out.last(), 2);
            if page.is_empty() {
                return out;
            }
            out.extend(page);
        }
    }

    /// Random inserts (parallel edges included), property sets and removals, and deletes, each
    /// followed by a check that every owner's postings are exactly its edges of the label.
    #[test]
    fn per_vertex_postings_follow_every_edge_write() {
        let store = GraphStore::new();
        let label = EdgeLabelId::from_raw(41);
        let other = EdgeLabelId::from_raw(42);
        let property = PropertyId::from_raw(77);
        let wire =
            super::super::helpers::wire_catalog_label(Some(label), EdgeDirectedness::Directed);
        let _catalog = per_vertex_catalog(label, property);
        let vertices: Vec<VertexId> = (0..4)
            .map(|_| store.insert_vertex().expect("vertex"))
            .collect();
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let pick = |next: &mut dyn FnMut() -> u64, n: usize| {
            usize::try_from(next() % u64::try_from(n).expect("small")).expect("small")
        };
        for step in 0..600 {
            let owner = vertices[pick(&mut next, 3)];
            let edges: Vec<EdgeHandle> = store
                .directed_out_edges(owner)
                .expect("out edges")
                .iter()
                .filter(|edge| edge.label_id == wire.raw())
                .map(|edge| EdgeHandle::of_row(owner, wire, edge))
                .collect();
            let value = Value::Int64(i64::try_from(next() % 5).expect("small") - 2);
            match next() % 8 {
                0..=2 => {
                    let target = vertices[pick(&mut next, 4)];
                    let handle = store
                        .insert_directed_edge(owner, target, Some(label))
                        .expect("insert");
                    if next() % 2 == 0 {
                        store
                            .set_edge_property(
                                handle.occurrence(EdgeOrientation::Forward),
                                property,
                                value,
                            )
                            .expect("set");
                    }
                }
                3 => {
                    // Another label and an undirected edge of the label stay out of the index.
                    let target = vertices[pick(&mut next, 4)];
                    let handle = store
                        .insert_directed_edge(owner, target, Some(other))
                        .expect("insert other label");
                    store
                        .set_edge_property(
                            handle.occurrence(EdgeOrientation::Forward),
                            property,
                            value,
                        )
                        .expect("set other label");
                }
                4 | 5 if !edges.is_empty() => {
                    let handle = edges[pick(&mut next, edges.len())];
                    store
                        .set_edge_property(
                            handle.occurrence(EdgeOrientation::Forward),
                            property,
                            value,
                        )
                        .expect("set");
                }
                6 if !edges.is_empty() => {
                    let handle = edges[pick(&mut next, edges.len())];
                    store
                        .remove_edge_property(handle.occurrence(EdgeOrientation::Forward), property)
                        .expect("remove");
                }
                7 if !edges.is_empty() => {
                    let handle = edges[pick(&mut next, edges.len())];
                    store.delete_edge_by_handle(handle).expect("delete");
                }
                _ => {}
            }
            for &owner in &vertices {
                let want = expected(&store, owner, wire, property);
                assert_eq!(
                    posted(owner, KeyOrder::Ascending),
                    want,
                    "ascending at {step}"
                );
                let mut down = want;
                down.reverse();
                assert_eq!(
                    posted(owner, KeyOrder::Descending),
                    down,
                    "descending at {step}"
                );
            }
        }
        // The walk left both kinds of posting and parallel edges behind, so it reached the
        // cases above rather than an empty index.
        let all: Vec<PostedEdge> = vertices
            .iter()
            .flat_map(|&owner| posted(owner, KeyOrder::Ascending))
            .collect();
        assert!(all.iter().any(|edge| edge.value == PostedValue::Null));
        assert!(all.iter().any(|edge| edge.value != PostedValue::Null));
        assert!(all.iter().any(|edge| edge.rank > 0), "parallel edges");
    }

    /// An INLINE property posts from the edge's own bytes: on insert, on update, through a
    /// parallel edge's move, and away on delete.
    #[test]
    fn per_vertex_postings_follow_inline_values() {
        use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
        let store = GraphStore::new();
        let label = EdgeLabelId::from_raw(43);
        let property = PropertyId::from_raw(78);
        crate::test_labels::install_test_edge_inline_property_profile(
            label,
            EdgeInlinePropertyProfile {
                byte_width: 4,
                encoding: EdgeInlinePropertyEncoding::F32,
            },
        );
        crate::test_labels::install_test_edge_inline_property(label, property);
        let wire =
            super::super::helpers::wire_catalog_label(Some(label), EdgeDirectedness::Directed);
        let _catalog = per_vertex_catalog(label, property);
        let owner = store.insert_vertex().expect("owner");
        let target = store.insert_vertex().expect("target");
        let insert = |value: f32| {
            store
                .insert_directed_edge_with_inline_property_bytes(
                    owner,
                    target,
                    Some(label),
                    &value.to_le_bytes(),
                )
                .expect("edge")
        };
        let check = |step: &str| {
            assert_eq!(
                posted(owner, KeyOrder::Ascending),
                expected_inline(&store, owner, wire),
                "{step}"
            );
        };
        let first = insert(3.0);
        insert(1.0);
        insert(2.0);
        check("inserted");
        store
            .update_edge_inline_property_at_handle(first, &0.5f32.to_le_bytes())
            .expect("update");
        check("updated");
        let lowest = store
            .directed_out_edges(owner)
            .expect("out edges")
            .iter()
            .filter(|edge| edge.label_id == wire.raw())
            .map(|edge| EdgeHandle::of_row(owner, wire, edge))
            .min_by_key(|handle| handle.slot_index.raw())
            .expect("an edge");
        store.delete_edge_by_handle(lowest).expect("delete");
        check("deleted, parallel edges moved");
        assert_eq!(posted(owner, KeyOrder::Ascending).len(), 2);
    }

    fn expected_inline(
        store: &GraphStore,
        owner: VertexId,
        wire: TaggedEdgeLabelId,
    ) -> Vec<PostedEdge> {
        let mut edges: Vec<PostedEdge> = store
            .directed_out_edges(owner)
            .expect("out edges")
            .into_iter()
            .filter(|edge| edge.label_id == wire.raw())
            .map(|edge| {
                let bytes: [u8; 4] = edge.inline_property.as_slice().try_into().expect("f32");
                PostedEdge {
                    value: PostedValue::Value(
                        crate::property::sortable_index_key(&Value::Float32(f32::from_le_bytes(
                            bytes,
                        )))
                        .expect("index key"),
                    ),
                    target: edge.target.raw(),
                    rank: edge.edge_slot_index.raw(),
                }
            })
            .collect();
        edges.sort_by(|a, b| (&a.value, a.target, a.rank).cmp(&(&b.value, b.target, b.rank)));
        edges
    }

    /// A build posts the edges that existed before the index, in bounded steps, with writes
    /// between the steps; it is built only at the end. A drop takes every posting away.
    #[test]
    fn build_posts_existing_edges_and_drop_removes_them() {
        use gleaph_graph_kernel::federation::PerVertexEdgeIndexAction;
        let store = GraphStore::new();
        let label = EdgeLabelId::from_raw(44);
        let property = PropertyId::from_raw(79);
        let wire =
            super::super::helpers::wire_catalog_label(Some(label), EdgeDirectedness::Directed);
        let vertices: Vec<VertexId> = (0..5)
            .map(|_| store.insert_vertex().expect("vertex"))
            .collect();
        // Edges written before the index exists: no postings.
        let mut handles = Vec::new();
        for (at, &owner) in vertices.iter().enumerate() {
            for (offset, &target) in vertices.iter().enumerate().take(3) {
                let handle = store
                    .insert_directed_edge(owner, target, Some(label))
                    .expect("edge");
                if (at + offset) % 2 == 0 {
                    store
                        .set_edge_property(
                            handle.occurrence(EdgeOrientation::Forward),
                            property,
                            Value::Int64(i64::try_from(at * 3 + offset).expect("small")),
                        )
                        .expect("set");
                }
                handles.push(handle);
            }
        }
        let _catalog = per_vertex_catalog(label, property);
        let step = |action| PerVertexEdgeIndexStep {
            physical_index_id: index(),
            label,
            property,
            action,
        };
        let build = step(PerVertexEdgeIndexAction::Build { max_edges: 4 });
        assert_eq!(
            store
                .per_vertex_edge_index_step(&build)
                .expect("first step"),
            PerVertexEdgeIndexProgress::Continuing
        );
        assert!(!GraphStore::per_vertex_index_built(index()));
        // A write between steps, on an owner the build has not reached.
        let last = *handles.last().expect("edges");
        store
            .set_edge_property(
                last.occurrence(EdgeOrientation::Forward),
                property,
                Value::Int64(-1),
            )
            .expect("set between steps");
        let mut steps = 1;
        while store.per_vertex_edge_index_step(&build).expect("step")
            == PerVertexEdgeIndexProgress::Continuing
        {
            steps += 1;
            assert!(steps < 20, "the build ends");
        }
        assert!(steps >= 2, "bounded steps");
        assert!(GraphStore::per_vertex_index_built(index()));
        for &owner in &vertices {
            assert_eq!(
                posted(owner, KeyOrder::Ascending),
                expected(&store, owner, wire, property)
            );
        }
        // A built index answers a further build step at once.
        assert_eq!(
            store.per_vertex_edge_index_step(&build).expect("built"),
            PerVertexEdgeIndexProgress::Finished
        );

        let drop = step(PerVertexEdgeIndexAction::Drop { max_postings: 4 });
        while store.per_vertex_edge_index_step(&drop).expect("drop step")
            == PerVertexEdgeIndexProgress::Continuing
        {}
        assert!(!GraphStore::per_vertex_index_built(index()));
        for &owner in &vertices {
            assert!(posted(owner, KeyOrder::Ascending).is_empty());
        }
    }
}
