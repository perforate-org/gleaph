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

use crate::facade::stable::PER_VERTEX_EDGE_POSTINGS;
use crate::facade::stable::edge_properties::PropertyEdge;
use crate::facade::stable::per_vertex_edges::{PerVertexEdgeKey, PostedEdge, PostedValue};
use crate::facade::topology::change::EdgeSlotMove;
use crate::index::edge_pending;
use gleaph_graph_kernel::entry::VertexId;
use gleaph_graph_kernel::index::PhysicalIndexId;
use leaph_gql_planner::plan::KeyOrder;
use std::ops::ControlFlow;

use super::GraphStore;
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

    /// Visits `owner`'s edges in the per-vertex index `physical_index_id`, by value in `order`,
    /// until `visit` breaks.
    pub(crate) fn visit_per_vertex_edges(
        physical_index_id: PhysicalIndexId,
        owner: VertexId,
        order: KeyOrder,
        mut visit: impl FnMut(PostedEdge) -> ControlFlow<()>,
    ) {
        PER_VERTEX_EDGE_POSTINGS.with_borrow(|postings| {
            for edge in postings.owner_edges(physical_index_id, u32::from(owner), order) {
                if visit(edge).is_break() {
                    return;
                }
            }
        });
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
        let mut out = Vec::new();
        GraphStore::visit_per_vertex_edges(index(), owner, order, |edge| {
            out.push(edge);
            ControlFlow::Continue(())
        });
        out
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
}
