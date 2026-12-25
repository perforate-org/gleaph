//! Writing an ordered batch of edges, and the receipts and label deltas of ordered batches.
//!
//! An edge whose rank among its parallel edges nothing keeps goes to the topology store together
//! with those beside it in the batch; any other is written alone, as one edge is.

use gleaph_graph_kernel::entry::{EdgeLabelId, VertexLabelId};
use gleaph_graph_kernel::federation::{HOT_FORWARD_EDGE_INSERT_THRESHOLD, LocalVertexId};
use gleaph_graph_kernel::name_index::LabelIndex;
use gleaph_graph_kernel::plan_exec::{
    GraphMutationRequestIdentityV1, GraphOrderedEdgeBatchReceiptV1, GraphOrderedEdgeBatchResult,
    GraphOrderedEdgeBatchResultV1, GraphOrderedMixedBatchReceiptV1, GraphOrderedMixedBatchResult,
    GraphOrderedMixedBatchResultV1, LabelStatsDelta, MutationId,
};
use std::collections::BTreeMap;

use super::GraphStore;
use super::batch_placement::{BatchEdgeInput, BatchEdgeTarget, BatchPlacementError};
use super::mutation_executor::GraphMutationExecutor;
use super::store::rank_keepers::RankKeepers;
use super::store::remote_edge::RemoteEdgeEnds;
use super::topology::insert::insert_unranked;

impl GraphStore {
    /// Write a validated batch of edges in input order, and its receipt.
    pub(crate) fn execute_ordered_edge_batch(
        &self,
        mutation_id: MutationId,
        request_identity: GraphMutationRequestIdentityV1,
        edges: &[BatchEdgeInput],
    ) -> GraphOrderedEdgeBatchResult {
        self.execute_ordered_edges(edges, mutation_id);
        self.commit_ordered_edge_batch_receipt(mutation_id, request_identity, edges)
    }

    /// Write `edges` in input order.
    ///
    /// The caller must have validated the whole request before invoking this. Any unexpected
    /// write error traps, so that the canister message rolls back rather than exposing a
    /// partially written batch.
    pub(crate) fn execute_ordered_edges(&self, edges: &[BatchEdgeInput], mutation_id: MutationId) {
        let mut ranks = RankKeepers::default();
        let mut rest = edges;
        while !rest.is_empty() {
            let together: Vec<_> = rest.iter().map_while(|edge| ranks.unranked(edge)).collect();
            insert_unranked(&together).unwrap_or_else(|error| {
                panic!("ordered Graph edges failed together after preflight: {error}")
            });
            rest = &rest[together.len()..];
            if let Some((ranked, later)) = rest.split_first() {
                self.execute_ordered_edge(ranked, mutation_id);
                rest = later;
            }
        }
    }

    /// Write one edge of an ordered batch by itself.
    fn execute_ordered_edge(&self, edge: &BatchEdgeInput, mutation_id: MutationId) {
        let properties = edge.initial_edge_properties.iter().cloned();
        let written = match (edge.target, edge.directed) {
            (BatchEdgeTarget::Local(target), true) => {
                GraphMutationExecutor::insert_directed_edge_with_inline_property_bytes(
                    self,
                    edge.source_vertex_id,
                    target,
                    edge.catalog_label,
                    &edge.inline_property_bytes,
                    properties,
                    mutation_id,
                )
                .map(drop)
            }
            (BatchEdgeTarget::Local(target), false) => {
                GraphMutationExecutor::insert_undirected_edge_with_inline_property_bytes(
                    self,
                    edge.source_vertex_id,
                    target,
                    edge.catalog_label,
                    &edge.inline_property_bytes,
                    properties,
                    mutation_id,
                )
                .map(drop)
            }
            (BatchEdgeTarget::Remote(target), directed) => self
                .insert_remote_edge(
                    if directed {
                        RemoteEdgeEnds::Outgoing {
                            source: edge.source_vertex_id,
                            target,
                        }
                    } else {
                        RemoteEdgeEnds::Undirected {
                            local: edge.source_vertex_id,
                            remote: target,
                        }
                    },
                    edge.catalog_label,
                    &edge.inline_property_bytes,
                    properties.collect(),
                    mutation_id,
                )
                .map(drop),
        };
        written
            .unwrap_or_else(|error| panic!("ordered Graph edge failed after preflight: {error}"));
    }

    /// Execute the edge phase of a mixed batch and publish one mixed aggregate receipt.
    ///
    /// Vertex allocation and all endpoint resolution happen at the caller boundary. This
    /// method owns only the existing ordered edge placement, sidecars, label delta, and
    /// mixed journal completion after the edge phase has started.
    #[expect(
        clippy::too_many_arguments,
        reason = "the mixed batch's edge phase takes the caller's already-resolved request, plan and receipts as they are"
    )]
    pub(crate) fn execute_ordered_edge_phase_for_mixed(
        &self,
        mutation_id: MutationId,
        request_identity: GraphMutationRequestIdentityV1,
        edges: &[BatchEdgeInput],
        vertex_label_stats_delta: LabelStatsDelta,
        logical_vertex_count: u64,
        logical_operation_count: u64,
        allocated_vertex_ids: Vec<LocalVertexId>,
    ) -> Result<GraphOrderedMixedBatchResult, BatchPlacementError> {
        self.validate_batch_edges(edges)?;
        self.execute_ordered_edges(edges, mutation_id);

        let mut label_stats_delta = ordered_edge_label_stats_delta(edges);
        label_stats_delta.vertex = vertex_label_stats_delta.vertex;
        let (emitted_delta_first_seq, emitted_delta_last_seq) =
            self.commit_ordered_label_stats_delta(mutation_id, label_stats_delta);
        let receipt = GraphOrderedMixedBatchReceiptV1 {
            logical_operation_count,
            logical_vertex_count,
            logical_edge_count: edges.len() as u64,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices: ordered_hot_forward_vertices(edges).into(),
            allocated_vertex_ids: allocated_vertex_ids.clone().into(),
        };
        receipt
            .validate()
            .expect("mixed Graph receipt must satisfy its bounded contract");
        self.commit_record_completed_ordered_mixed_batch_journal(
            crate::facade::JournalDelta {
                mutation_id,
                row_count: logical_operation_count,
                emitted_delta_first_seq,
                emitted_delta_last_seq,
                hot_forward_vertices: receipt.hot_forward_vertices.to_vec(),
            },
            request_identity,
            allocated_vertex_ids,
        );
        Ok(GraphOrderedMixedBatchResult::V1(
            GraphOrderedMixedBatchResultV1::Completed(receipt),
        ))
    }

    pub(crate) fn commit_ordered_edge_batch_receipt(
        &self,
        mutation_id: MutationId,
        request_identity: GraphMutationRequestIdentityV1,
        edges: &[BatchEdgeInput],
    ) -> GraphOrderedEdgeBatchResult {
        let label_stats_delta = ordered_edge_label_stats_delta(edges);
        let (emitted_delta_first_seq, emitted_delta_last_seq) =
            self.commit_ordered_label_stats_delta(mutation_id, label_stats_delta);
        let hot_forward_vertices = ordered_hot_forward_vertices(edges);
        let row_count = u64::try_from(edges.len())
            .expect("ordered Graph item count was validated before batch execution");
        let receipt = GraphOrderedEdgeBatchReceiptV1 {
            logical_edge_count: row_count,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices: hot_forward_vertices.clone().into(),
        };
        receipt
            .validate()
            .expect("ordered Graph receipt must satisfy its bounded contract");
        self.commit_record_completed_ordered_edge_batch_journal(
            crate::facade::JournalDelta {
                mutation_id,
                row_count,
                emitted_delta_first_seq,
                emitted_delta_last_seq,
                hot_forward_vertices,
            },
            request_identity,
        );
        GraphOrderedEdgeBatchResult::V1(GraphOrderedEdgeBatchResultV1::Completed(receipt))
    }
}

impl GraphStore {
    /// The one place that appends an ordered family's label delta after its canonical write and
    /// returns the emitted event range used by the journal and receipt.
    pub(crate) fn commit_ordered_label_stats_delta(
        &self,
        mutation_id: MutationId,
        delta: LabelStatsDelta,
    ) -> (
        Option<gleaph_graph_kernel::plan_exec::ShardEventSeq>,
        Option<gleaph_graph_kernel::plan_exec::ShardEventSeq>,
    ) {
        if delta.vertex.is_empty() && delta.edge.is_empty() {
            return (None, None);
        }
        let event = self
            .commit_append_label_stats_delta(mutation_id, delta)
            .unwrap_or_else(|error| {
                panic!("ordered Graph label delta append after canonical write: {error}")
            });
        (Some(event.shard_event_seq), Some(event.shard_event_seq))
    }
}

pub(crate) fn vertex_label_stats_delta(
    labels_per_vertex: &[Vec<VertexLabelId>],
) -> LabelStatsDelta {
    let mut vertex = Vec::new();
    for label in labels_per_vertex.iter().flatten() {
        if let Some((_, count)) = vertex.iter_mut().find(|(existing, _)| existing == label) {
            *count += 1;
        } else {
            vertex.push((*label, 1));
        }
    }
    LabelStatsDelta {
        vertex,
        edge: Vec::new(),
    }
}

/// Refuses a batch with an edge its graph type does not let connect its ends (ADR 0147), before
/// any of the batch is written. `edges` gives each edge's label and its source and destination
/// in the edge's direction; `labels_of` reads an end's vertex labels, and is only called for an
/// edge whose label constrains its endpoints.
///
/// # Errors
///
/// Names the first edge label whose endpoints the batch would break.
pub(crate) fn refuse_unconnectable_edges<End>(
    table: &LabelIndex,
    edges: impl IntoIterator<Item = (Option<EdgeLabelId>, End, End)>,
    mut labels_of: impl FnMut(End) -> Vec<VertexLabelId>,
) -> Result<(), String> {
    for (label, source, destination) in edges {
        let Some(entry) = label.and_then(|id| table.edge(id)) else {
            continue;
        };
        if entry.endpoints.is_empty() {
            continue;
        }
        if !entry.admits(&labels_of(source), &labels_of(destination)) {
            return Err(format!(
                "edge label `{}` cannot connect these vertices: its graph type does not allow their labels",
                entry.name
            ));
        }
    }
    Ok(())
}

fn ordered_edge_label_stats_delta(edges: &[BatchEdgeInput]) -> LabelStatsDelta {
    let mut edge = Vec::new();
    for label in edges.iter().filter_map(|edge| edge.catalog_label) {
        if let Some((_, count)) = edge.iter_mut().find(|(existing, _)| *existing == label) {
            *count += 1;
        } else {
            edge.push((label, 1));
        }
    }
    LabelStatsDelta {
        vertex: Vec::new(),
        edge,
    }
}

fn ordered_hot_forward_vertices(edges: &[BatchEdgeInput]) -> Vec<LocalVertexId> {
    let mut counts = BTreeMap::<LocalVertexId, u32>::new();
    for edge in edges {
        let source = edge.source_vertex_id.into();
        *counts.entry(source).or_default() += 1;
    }
    counts
        .into_iter()
        .filter_map(|(vertex, count)| {
            (count >= HOT_FORWARD_EDGE_INSERT_THRESHOLD).then_some(vertex)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::edge_run::EdgeRun;
    use crate::facade::stable::EDGE_PROPERTIES;
    use crate::facade::stable::edge_properties::PropertyEdge;
    use crate::index::catalog_context::{CatalogGuard, enter, enter_edge_indexed_with_label};
    use crate::index::edge_pending::{PendingEdgePostingOp, take_pending};
    use crate::test_labels::{
        edge_label_id_for_name, install_test_edge_inline_property,
        install_test_edge_inline_property_profile,
    };
    use gleaph_graph_kernel::entry::{
        Edge, EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile, PropertyId, VertexId,
    };
    use gleaph_graph_kernel::index::{
        EdgeIndexDirection, EdgeIndexPlacement, IndexMaintenancePhase, IndexedEdgeMembership,
        IndexedPropertyCatalog, PhysicalIndexId,
    };
    use leaph_gql::Value;

    const VERTICES: u32 = 4;
    const NOTE: PropertyId = PropertyId::from_raw(41);
    const WEIGHT: PropertyId = PropertyId::from_raw(42);

    /// Labels without a value, with one, and with one an index posts.
    struct Labels {
        plain: EdgeLabelId,
        valued: EdgeLabelId,
        indexed: EdgeLabelId,
    }

    impl Labels {
        fn install() -> Self {
            let labels = Self {
                plain: edge_label_id_for_name("OrderedPlain"),
                valued: edge_label_id_for_name("OrderedValued"),
                indexed: edge_label_id_for_name("OrderedIndexed"),
            };
            for label in [labels.valued, labels.indexed] {
                install_test_edge_inline_property_profile(
                    label,
                    EdgeInlinePropertyProfile {
                        byte_width: 2,
                        encoding: EdgeInlinePropertyEncoding::RawU16,
                    },
                );
                install_test_edge_inline_property(label, WEIGHT);
            }
            labels
        }

        fn catalog(&self) -> CatalogGuard {
            enter_edge_indexed_with_label(&[WEIGHT], self.indexed)
        }
    }

    /// Numbers that look random and are the same on every run.
    struct Draws(u64);

    impl Draws {
        fn below(&mut self, bound: u64) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) % bound
        }
    }

    /// `count` edges among few vertices, so that most have parallel edges, with values that
    /// often rank below ones already there, and one in `propertied` with a property.
    fn drawn_edges(
        draws: &mut Draws,
        labels: &Labels,
        first: VertexId,
        count: usize,
        propertied: u64,
    ) -> Vec<BatchEdgeInput> {
        let first = u32::from(first);
        let vertex =
            |draws: &mut Draws| VertexId::from(first + draws.below(u64::from(VERTICES)) as u32);
        (0..count)
            .map(|ordinal| {
                let (label, width) = [
                    (None, 0),
                    (Some(labels.plain), 0),
                    (Some(labels.valued), 2),
                    (Some(labels.valued), 2),
                    (Some(labels.indexed), 2),
                ][draws.below(5) as usize];
                BatchEdgeInput {
                    source_vertex_id: vertex(draws),
                    target: BatchEdgeTarget::Local(vertex(draws)),
                    catalog_label: label,
                    directed: draws.below(3) != 0,
                    inline_property_bytes: vec![draws.below(3) as u8; width],
                    initial_edge_properties: (draws.below(propertied) == 0)
                        .then_some((NOTE, Value::Int64(ordinal as i64)))
                        .into_iter()
                        .collect(),
                }
            })
            .collect()
    }

    fn vertices(store: &GraphStore) -> VertexId {
        let first = store.insert_vertex().expect("vertex");
        for _ in 1..VERTICES {
            store.insert_vertex().expect("vertex");
        }
        first
    }

    /// One edge as a reader of its vertex sees it: the other end counted from the first vertex,
    /// its label, its rank, its value and its properties.
    type Seen = (u32, u16, u32, Vec<u8>, Vec<(PropertyId, Value)>);

    /// Every vertex's edges, by direction, in reading order.
    fn seen(store: &GraphStore, first: VertexId) -> Vec<Vec<Seen>> {
        let first = u32::from(first);
        (first..first + VERTICES)
            .map(VertexId::from)
            .flat_map(|vertex| {
                [
                    store.directed_out_edges(vertex).expect("out"),
                    store.directed_in_edges(vertex).expect("in"),
                    store.undirected_edges(vertex).expect("undirected"),
                ]
                .map(|edges| {
                    edges
                        .iter()
                        .map(|edge: &Edge| {
                            let slot = edge.edge_slot_index.raw();
                            let named = PropertyEdge::new(vertex, edge.label_id, edge.target, slot);
                            (
                                edge.target.raw() - first,
                                edge.label_id,
                                slot,
                                edge.edge_inline_property_bytes().to_vec(),
                                EDGE_PROPERTIES.with_borrow(|properties| {
                                    properties.properties_for_edge(named)
                                }),
                            )
                        })
                        .collect()
                })
            })
            .collect()
    }

    /// The postings queued since the last call, in order, with vertices counted from the first.
    fn posted(first: VertexId) -> Vec<(&'static str, u32, u16, u32, u32, Vec<u8>)> {
        let first = u32::from(first);
        take_pending()
            .into_iter()
            .map(|op| match op {
                PendingEdgePostingOp::Insert {
                    payload_bytes,
                    label_id,
                    owner_vertex_id,
                    target,
                    slot_index,
                    ..
                } => (
                    "insert",
                    owner_vertex_id - first,
                    label_id,
                    target - first,
                    slot_index,
                    payload_bytes,
                ),
                PendingEdgePostingOp::Remove {
                    payload_bytes,
                    label_id,
                    owner_vertex_id,
                    target,
                    slot_index,
                    ..
                } => (
                    "remove",
                    owner_vertex_id - first,
                    label_id,
                    target - first,
                    slot_index,
                    payload_bytes,
                ),
            })
            .collect()
    }

    #[test]
    fn a_batch_leaves_what_its_edges_written_one_at_a_time_do() {
        let labels = Labels::install();
        let _catalog = labels.catalog();
        let store = GraphStore::new();
        // The first rounds have no property anywhere, the next ones a few, the last ones many.
        for (round, propertied) in [u64::MAX, u64::MAX, 12, 12, 12, 2, 2]
            .into_iter()
            .enumerate()
        {
            let seed = round as u64 + 1;
            let (together, alone) = (vertices(&store), vertices(&store));
            let edges = |first| drawn_edges(&mut Draws(seed), &labels, first, 60, propertied);

            let batch = edges(together);
            store.validate_batch_edges(&batch).expect("valid batch");
            // Two calls: the second meets edges and properties the first left.
            let (earlier, later) = batch.split_at(25);
            store.execute_ordered_edges(earlier, 1.into());
            store.execute_ordered_edges(later, 1.into());
            let batch_posted = posted(together);

            for edge in &edges(alone) {
                store.execute_ordered_edge(edge, 1.into());
            }
            assert_eq!(batch_posted, posted(alone), "postings of round {round}");
            assert_eq!(
                seen(&store, together),
                seen(&store, alone),
                "edges of round {round}"
            );
        }
    }

    #[test]
    fn edges_held_back_end_as_edges_written_one_at_a_time() {
        let labels = Labels::install();
        let _catalog = labels.catalog();
        let store = GraphStore::new();
        for (round, propertied) in [u64::MAX, 40, 12, 2].into_iter().enumerate() {
            let seed = round as u64 + 1;
            let (together, alone) = (vertices(&store), vertices(&store));
            let edges = |first| drawn_edges(&mut Draws(seed), &labels, first, 200, propertied);

            let mut run = EdgeRun::default();
            for edge in edges(together) {
                if let Some(edge) = run.hold(edge).expect("hold") {
                    run.flush().expect("flush");
                    store.execute_ordered_edge(&edge, 1.into());
                }
            }
            run.flush().expect("flush");
            let run_posted = posted(together);

            for edge in &edges(alone) {
                store.execute_ordered_edge(edge, 1.into());
            }
            assert_eq!(run_posted, posted(alone), "postings of round {round}");
            assert_eq!(
                seen(&store, together),
                seen(&store, alone),
                "edges of round {round}"
            );
        }
    }

    #[test]
    fn an_edge_that_cannot_be_written_is_given_back() {
        let labels = Labels::install();
        let store = GraphStore::new();
        let first = vertices(&store);
        let gone = store.insert_vertex().expect("vertex");
        store.delete_vertex(gone).expect("delete");
        let edge = |target, label, width| BatchEdgeInput {
            source_vertex_id: first,
            target: BatchEdgeTarget::Local(target),
            catalog_label: Some(label),
            directed: true,
            inline_property_bytes: vec![1; width],
            initial_edge_properties: Vec::new(),
        };
        let mut run = EdgeRun::default();
        let mut held = |edge| run.hold(edge).expect("hold").is_none();
        assert!(held(edge(first, labels.valued, 2)));
        assert!(!held(edge(gone, labels.valued, 2)));
        assert!(!held(edge(first, labels.valued, 1)));
        run.flush().expect("flush");
        assert_eq!(seen(&store, first)[0].len(), 1);
    }

    #[test]
    fn a_new_edge_ranked_below_one_with_a_property_takes_the_property_along() {
        let labels = Labels::install();
        let store = GraphStore::new();
        let first = vertices(&store);
        let edge = |value: u8, note: Option<i64>| BatchEdgeInput {
            source_vertex_id: first,
            target: BatchEdgeTarget::Local(first),
            catalog_label: Some(labels.valued),
            directed: true,
            inline_property_bytes: vec![value; 2],
            initial_edge_properties: note
                .map(|note| (NOTE, Value::Int64(note)))
                .into_iter()
                .collect(),
        };
        store.execute_ordered_edges(&[edge(5, None), edge(9, Some(9)), edge(1, None)], 1.into());
        let out = &seen(&store, first)[0];
        let notes: Vec<_> = out
            .iter()
            .map(|(_, _, rank, value, notes)| (*rank, value[0], notes.clone()))
            .collect();
        assert_eq!(
            notes,
            vec![
                (0, 1, vec![]),
                (1, 5, vec![]),
                (2, 9, vec![(NOTE, Value::Int64(9))]),
            ]
        );
    }

    #[test]
    fn an_edge_a_per_vertex_index_posts_is_ranked() {
        let labels = Labels::install();
        let store = GraphStore::new();
        let first = vertices(&store);
        let _catalog = enter(IndexedPropertyCatalog {
            edge_indexes: vec![IndexedEdgeMembership {
                physical_index_id: PhysicalIndexId::new(77).expect("index id"),
                catalog_epoch: 1,
                phase: IndexMaintenancePhase::Active,
                label_id: labels.plain.raw(),
                property_id: NOTE.raw(),
                direction: EdgeIndexDirection::Any,
                field_path: String::new(),
                placement: EdgeIndexPlacement::PerVertex,
            }],
            ..Default::default()
        });
        let edge = |label| BatchEdgeInput {
            source_vertex_id: first,
            target: BatchEdgeTarget::Local(first),
            catalog_label: label,
            directed: true,
            inline_property_bytes: Vec::new(),
            initial_edge_properties: Vec::new(),
        };
        let mut ranks = RankKeepers::default();
        assert!(ranks.unranked(&edge(Some(labels.plain))).is_none());
        assert!(ranks.unranked(&edge(None)).is_some());
    }
}
