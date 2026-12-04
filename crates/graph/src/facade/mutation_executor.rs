use super::store::{EdgeHandle, GraphStore, GraphStoreError};
use super::{VertexLabelStoreError, VertexPropertyStoreError};
use gleaph_gql::Value;
use gleaph_graph_kernel::entry::VertexId;
use gleaph_graph_kernel::entry::{EdgeLabelId, PropertyId, VertexLabelId};
use gleaph_graph_kernel::plan_exec::MutationId;
use std::collections::BTreeSet;

#[cfg(test)]
use std::cell::{Cell, RefCell};

#[cfg(test)]
thread_local! {
    static TEST_BULK_VERTEX_ALLOCATION_ORDER: RefCell<Option<Vec<usize>>> = const { RefCell::new(None) };
    static TEST_FAIL_BULK_VERTEX_AFTER_ROW_WRITE: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
pub(crate) struct TestBulkVertexAllocationOrderGuard;

#[cfg(test)]
impl Drop for TestBulkVertexAllocationOrderGuard {
    fn drop(&mut self) {
        TEST_BULK_VERTEX_ALLOCATION_ORDER.with_borrow_mut(|order| {
            assert!(
                order.take().is_some(),
                "test bulk vertex allocation order was already cleared"
            );
        });
    }
}

/// Install a one-test allocation-order permutation at the bulk allocator boundary.
///
/// Production allocation remains append-ordered. The test-only seam maps each input ordinal to a
/// physical allocation slot before canonical labels and properties are written, then returns the
/// IDs in input-ordinal order. This lets handler tests exercise a deliberately non-sorted allocator
/// result without divorcing returned IDs from their stored vertex contents.
#[cfg(test)]
pub(crate) fn test_bulk_vertex_allocation_order(
    order: Vec<usize>,
) -> TestBulkVertexAllocationOrderGuard {
    TEST_BULK_VERTEX_ALLOCATION_ORDER.with_borrow_mut(|current| {
        assert!(current.replace(order).is_none());
    });
    TestBulkVertexAllocationOrderGuard
}

#[cfg(test)]
pub(crate) struct TestFailBulkVertexAfterRowWriteGuard;

#[cfg(test)]
impl Drop for TestFailBulkVertexAfterRowWriteGuard {
    fn drop(&mut self) {
        TEST_FAIL_BULK_VERTEX_AFTER_ROW_WRITE.with(|enabled| {
            assert!(
                enabled.replace(false),
                "test bulk vertex post-row-write failure was already cleared"
            );
        });
    }
}

/// Inject an unexpected error immediately after canonical vertex rows were written.
#[cfg(test)]
pub(crate) fn test_fail_bulk_vertex_after_row_write() -> TestFailBulkVertexAfterRowWriteGuard {
    TEST_FAIL_BULK_VERTEX_AFTER_ROW_WRITE.with(|enabled| {
        assert!(!enabled.replace(true));
    });
    TestFailBulkVertexAfterRowWriteGuard
}

fn trap_after_bulk_vertex_write_began<T, E: std::fmt::Display>(
    result: Result<T, E>,
    phase: &str,
) -> T {
    result.unwrap_or_else(|error| {
        panic!("bulk vertex canonical write failed during {phase}: {error}")
    })
}

/// Inserts vertices and edges together with their labels and properties in one call.
///
/// Every method tags the label-statistics journal with `mutation_id`.
pub trait GraphMutationExecutor {
    /// Insert a new vertex, then assign `labels` and set each of `properties` on it.
    ///
    /// # Errors
    ///
    /// Returns a [`GraphStoreError`] when the vertex cannot be allocated, a label is reserved,
    /// or a property id is reserved or its value cannot be persisted.
    fn insert_vertex_with(
        &self,
        labels: impl IntoIterator<Item = VertexLabelId>,
        properties: impl IntoIterator<Item = (PropertyId, Value)>,
        mutation_id: MutationId,
    ) -> Result<VertexId, GraphStoreError>;

    /// Insert a directed edge from `source_vertex_id` to `target_vertex_id` (no inline property
    /// bytes) and set `properties` on it, returning the handle of the new edge.
    ///
    /// # Errors
    ///
    /// Returns [`GraphStoreError::VertexTombstoned`] when either endpoint is not live, and any
    /// other [`GraphStoreError`] from the edge insert or a property write.
    fn insert_directed_edge_with(
        &self,
        source_vertex_id: VertexId,
        target_vertex_id: VertexId,
        label: Option<EdgeLabelId>,
        properties: impl IntoIterator<Item = (PropertyId, Value)>,
        mutation_id: MutationId,
    ) -> Result<EdgeHandle, GraphStoreError>;

    /// Insert a directed edge with validated inline property bytes plus optional sidecar properties.
    ///
    /// Used by ordinary DML for an `InlineScalar` edge label: the `inline_property_bytes` is the canonical value
    /// for the inline property, and `properties` carries only non-inline sidecar assignments.
    ///
    /// # Errors
    ///
    /// Returns a [`GraphStoreError`] when an endpoint is not live, the label is invalid, the
    /// inline bytes do not match the label's configured width, or a property write fails.
    fn insert_directed_edge_with_inline_property_bytes(
        &self,
        source_vertex_id: VertexId,
        target_vertex_id: VertexId,
        label: Option<EdgeLabelId>,
        inline_property_bytes: &[u8],
        properties: impl IntoIterator<Item = (PropertyId, Value)>,
        mutation_id: MutationId,
    ) -> Result<EdgeHandle, GraphStoreError>;

    /// Insert an undirected edge between `endpoint_a` and `endpoint_b` (no inline property
    /// bytes) and set `properties` on it, returning the handle of the new edge.
    ///
    /// # Errors
    ///
    /// Returns [`GraphStoreError::VertexTombstoned`] when either endpoint is not live, and any
    /// other [`GraphStoreError`] from the edge insert or a property write.
    fn insert_undirected_edge_with(
        &self,
        endpoint_a: VertexId,
        endpoint_b: VertexId,
        label: Option<EdgeLabelId>,
        properties: impl IntoIterator<Item = (PropertyId, Value)>,
        mutation_id: MutationId,
    ) -> Result<EdgeHandle, GraphStoreError>;

    /// Insert an undirected edge with validated inline property bytes plus optional sidecar properties.
    ///
    /// # Errors
    ///
    /// Returns a [`GraphStoreError`] when an endpoint is not live, the label is invalid, the
    /// inline bytes do not match the label's configured width, or a property write fails.
    fn insert_undirected_edge_with_inline_property_bytes(
        &self,
        endpoint_a: VertexId,
        endpoint_b: VertexId,
        label: Option<EdgeLabelId>,
        inline_property_bytes: &[u8],
        properties: impl IntoIterator<Item = (PropertyId, Value)>,
        mutation_id: MutationId,
    ) -> Result<EdgeHandle, GraphStoreError>;
}

/// Insert a new vertex into `store`, assign `labels`, then set each of `properties` in order.
///
/// Writes are not rolled back on failure: an error after the vertex is allocated leaves the
/// earlier writes in place, so callers rely on the IC message rollback.
///
/// # Errors
///
/// Returns a [`GraphStoreError`] when the vertex cannot be allocated, a label is reserved, the
/// vertex is no longer live, or a property id is reserved or its value cannot be persisted.
pub async fn insert_vertex_with_async(
    store: &GraphStore,
    labels: impl IntoIterator<Item = VertexLabelId>,
    properties: impl IntoIterator<Item = (PropertyId, Value)>,
    mutation_id: MutationId,
) -> Result<VertexId, GraphStoreError> {
    let vertex_id = store.insert_vertex()?;
    store.set_vertex_labels_with_mutation_id(vertex_id, labels, mutation_id)?;

    for (property_id, value) in properties {
        store.assert_local_vertex_writable(vertex_id)?;
        store.set_vertex_property_with_mutation_id(vertex_id, property_id, value, mutation_id)?;
    }

    Ok(vertex_id)
}

/// Validate a request-ordered vertex batch before any canonical write. Used by the bulk path and
/// by resumable execution so a validation failure never exposes a partially written prefix.
///
/// # Errors
///
/// Returns [`GraphStoreError::VertexLabel`] for a reserved label id,
/// [`GraphStoreError::DuplicateBulkVertexProperty`] when one item repeats a property id, and
/// [`GraphStoreError::PropertyValue`] for a reserved property id or a value that cannot be persisted.
pub fn validate_vertex_insert_items(
    vertices: &[(Vec<VertexLabelId>, Vec<(PropertyId, Value)>)],
) -> Result<(), GraphStoreError> {
    for (vertex_ordinal, (labels, properties)) in vertices.iter().enumerate() {
        if let Some(label_id) = labels
            .iter()
            .copied()
            .find(|label_id| label_id.is_reserved())
        {
            return Err(GraphStoreError::VertexLabel(
                VertexLabelStoreError::ReservedLabelId(label_id),
            ));
        }
        let mut property_ids = BTreeSet::new();
        for (property_id, value) in properties {
            if !property_ids.insert(*property_id) {
                return Err(GraphStoreError::DuplicateBulkVertexProperty {
                    vertex_ordinal,
                    property_id: *property_id,
                });
            }
            crate::property::ensure_property_id(*property_id).map_err(|id| {
                GraphStoreError::PropertyValue(VertexPropertyStoreError::ReservedPropertyId(id))
            })?;
            crate::property::ensure_persistable(value).map_err(|error| {
                GraphStoreError::PropertyValue(VertexPropertyStoreError::InvalidValue(error))
            })?;
        }
    }
    Ok(())
}

/// Insert request-ordered vertices using one bulk row-allocation phase followed by the existing
/// canonical label/property setters. This is the Graph-side substrate for future vertex bulk
/// placement; it does not expose physical allocation locations.
///
/// # Errors
///
/// Returns the [`validate_vertex_insert_items`] errors before any write. Failures after the
/// canonical write phase begins trap instead of returning `Err`.
pub fn insert_vertices_with(
    store: &GraphStore,
    vertices: Vec<(Vec<VertexLabelId>, Vec<(PropertyId, Value)>)>,
    mutation_id: MutationId,
) -> Result<Vec<VertexId>, GraphStoreError> {
    validate_vertex_insert_items(&vertices)?;

    #[cfg(test)]
    let (vertices, test_allocation_order) = {
        let order = TEST_BULK_VERTEX_ALLOCATION_ORDER.with_borrow(Clone::clone);
        if let Some(order) = order {
            assert_eq!(
                order.len(),
                vertices.len(),
                "test allocation order length mismatch"
            );
            let mut seen = BTreeSet::new();
            for &index in &order {
                assert!(
                    index < vertices.len(),
                    "test allocation order index out of range"
                );
                assert!(seen.insert(index), "test allocation order repeats an index");
            }
            assert_eq!(
                seen.len(),
                vertices.len(),
                "test allocation order is not a permutation"
            );

            let mut physical_vertices: Vec<Option<_>> = (0..vertices.len()).map(|_| None).collect();
            for (vertex_ordinal, vertex) in vertices.into_iter().enumerate() {
                physical_vertices[order[vertex_ordinal]] = Some(vertex);
            }
            let vertices = physical_vertices
                .into_iter()
                .map(|vertex| vertex.expect("test allocation slot must be populated"))
                .collect();
            (vertices, Some(order))
        } else {
            (vertices, None)
        }
    };

    // This call begins the canonical write phase. The allocator may have written a prefix before
    // reporting an unexpected failure, so this and every later failure must trap and let the IC
    // roll back the message rather than expose recoverable partial state.
    let ids = trap_after_bulk_vertex_write_began(
        u32::try_from(vertices.len())
            .map_err(|_| {
                GraphStoreError::Graph(
                    crate::facade::topology::TopologyError::AddressSpaceExhausted,
                )
            })
            .and_then(|count| store.insert_vertices(count)),
        "row allocation",
    );
    #[cfg(test)]
    TEST_FAIL_BULK_VERTEX_AFTER_ROW_WRITE.with(|enabled| {
        if enabled.get() {
            trap_after_bulk_vertex_write_began::<(), GraphStoreError>(
                Err(GraphStoreError::VertexTombstoned),
                "test failpoint after row allocation",
            );
        }
    });
    for (vertex_id, (labels, _)) in ids.iter().copied().zip(vertices.iter()) {
        trap_after_bulk_vertex_write_began(
            store.set_vertex_labels_with_mutation_id(
                vertex_id,
                labels.iter().copied(),
                mutation_id,
            ),
            "label assignment",
        );
    }
    let properties: Vec<_> = ids
        .iter()
        .copied()
        .zip(vertices)
        .flat_map(|(vertex_id, (_, properties))| {
            properties
                .into_iter()
                .map(move |(property_id, value)| (vertex_id, property_id, value))
        })
        .collect();
    trap_after_bulk_vertex_write_began(
        store.commit_vertex_property_writes_bulk(&properties, mutation_id),
        "property persistence",
    );
    #[cfg(test)]
    let ids = if let Some(order) = test_allocation_order {
        order.into_iter().map(|index| ids[index]).collect()
    } else {
        ids
    };
    Ok(ids)
}

impl GraphMutationExecutor for GraphStore {
    fn insert_vertex_with(
        &self,
        labels: impl IntoIterator<Item = VertexLabelId>,
        properties: impl IntoIterator<Item = (PropertyId, Value)>,
        mutation_id: MutationId,
    ) -> Result<VertexId, GraphStoreError> {
        pollster::block_on(insert_vertex_with_async(
            self,
            labels,
            properties,
            mutation_id,
        ))
    }

    fn insert_directed_edge_with(
        &self,
        source_vertex_id: VertexId,
        target_vertex_id: VertexId,
        label: Option<EdgeLabelId>,
        properties: impl IntoIterator<Item = (PropertyId, Value)>,
        mutation_id: MutationId,
    ) -> Result<EdgeHandle, GraphStoreError> {
        self.assert_local_vertex_writable(source_vertex_id)?;
        self.assert_local_vertex_writable(target_vertex_id)?;
        GraphMutationExecutor::insert_directed_edge_with_inline_property_bytes(
            self,
            source_vertex_id,
            target_vertex_id,
            label,
            &[],
            properties,
            mutation_id,
        )
    }

    fn insert_directed_edge_with_inline_property_bytes(
        &self,
        source_vertex_id: VertexId,
        target_vertex_id: VertexId,
        label: Option<EdgeLabelId>,
        inline_property_bytes: &[u8],
        properties: impl IntoIterator<Item = (PropertyId, Value)>,
        mutation_id: MutationId,
    ) -> Result<EdgeHandle, GraphStoreError> {
        self.assert_local_vertex_writable(source_vertex_id)?;
        self.assert_local_vertex_writable(target_vertex_id)?;
        GraphStore::insert_directed_edge_with_inline_property_bytes_and_properties(
            self,
            source_vertex_id,
            target_vertex_id,
            label,
            inline_property_bytes,
            properties,
            mutation_id,
        )
    }

    fn insert_undirected_edge_with(
        &self,
        endpoint_a: VertexId,
        endpoint_b: VertexId,
        label: Option<EdgeLabelId>,
        properties: impl IntoIterator<Item = (PropertyId, Value)>,
        mutation_id: MutationId,
    ) -> Result<EdgeHandle, GraphStoreError> {
        self.assert_local_vertex_writable(endpoint_a)?;
        self.assert_local_vertex_writable(endpoint_b)?;
        GraphMutationExecutor::insert_undirected_edge_with_inline_property_bytes(
            self,
            endpoint_a,
            endpoint_b,
            label,
            &[],
            properties,
            mutation_id,
        )
    }

    fn insert_undirected_edge_with_inline_property_bytes(
        &self,
        endpoint_a: VertexId,
        endpoint_b: VertexId,
        label: Option<EdgeLabelId>,
        inline_property_bytes: &[u8],
        properties: impl IntoIterator<Item = (PropertyId, Value)>,
        mutation_id: MutationId,
    ) -> Result<EdgeHandle, GraphStoreError> {
        self.assert_local_vertex_writable(endpoint_a)?;
        self.assert_local_vertex_writable(endpoint_b)?;
        GraphStore::insert_undirected_edge_with_inline_property_bytes_and_properties(
            self,
            endpoint_a,
            endpoint_b,
            label,
            inline_property_bytes,
            properties,
            mutation_id,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gleaph_graph_kernel::entry::EdgeOrientation;
    use gleaph_graph_kernel::entry::{EdgeDirectedness, EdgeLabelId, TaggedEdgeLabelId};

    #[test]
    fn inserts_edges_with_labels_and_properties() {
        let store = GraphStore::new();
        let source = store.insert_vertex().expect("insert source");
        let target = store.insert_vertex().expect("insert target");
        let directed_label = EdgeLabelId::from_raw(123);
        let undirected_label = EdgeLabelId::from_raw(124);
        let property = PropertyId::from_raw(234);
        let second_property = PropertyId::from_raw(235);

        let directed = store
            .insert_directed_edge_with(
                source,
                target,
                Some(directed_label),
                [
                    (property, Value::Text("knows".into())),
                    (second_property, Value::Int64(1)),
                ],
                0.into(),
            )
            .expect("insert directed edge");

        assert_eq!(directed.owner_vertex_id, source);
        assert_eq!(
            store
                .edge_property(directed.occurrence(EdgeOrientation::Forward), property)
                .unwrap(),
            Some(Value::Text("knows".into()))
        );
        assert_eq!(
            store
                .edge_property(
                    directed.occurrence(EdgeOrientation::Forward),
                    second_property
                )
                .unwrap(),
            Some(Value::Int64(1))
        );
        assert!(
            store
                .directed_out_edges(source)
                .unwrap()
                .iter()
                .any(|edge| {
                    edge.neighbor_vid() == target
                        && edge.edge_slot_index.raw() == directed.slot_index.raw()
                        && store.find_forward_edge_bucket_label(source, edge).unwrap()
                            == Some(TaggedEdgeLabelId::from_raw(
                                directed_label.pack(EdgeDirectedness::Directed).raw(),
                            ))
                })
        );

        let undirected = store
            .insert_undirected_edge_with(
                target,
                source,
                Some(undirected_label),
                [
                    (property, Value::Text("related".into())),
                    (second_property, Value::Int64(2)),
                ],
                0.into(),
            )
            .expect("insert undirected edge");

        assert_eq!(undirected.owner_vertex_id, target);
        assert_eq!(
            store
                .edge_property(
                    undirected.occurrence(EdgeOrientation::Forward),
                    second_property
                )
                .unwrap(),
            Some(Value::Int64(2))
        );
        assert!(store.undirected_edges(target).unwrap().iter().any(|edge| {
            edge.neighbor_vid() == source
                && edge.edge_slot_index.raw() == undirected.slot_index.raw()
                && store
                    .find_forward_edge_bucket_label(target, edge)
                    .map(|l| l.map(|id| TaggedEdgeLabelId::from_raw(id.raw())))
                    .ok()
                    .flatten()
                    .is_some_and(TaggedEdgeLabelId::is_undirected)
        }));
    }

    #[test]
    fn named_vertex_mutation_resolves_catalog_entries() {
        let store = GraphStore::new();

        let vertex_id = store
            .insert_vertex_named(["Person"], [("name", Value::Text("Alice".into()))])
            .expect("insert named vertex");
        let label = crate::test_labels::vertex_label_id_for_name("Person");
        let property = crate::test_labels::property_id_for_name("name");

        assert_eq!(store.vertex_labels(vertex_id), vec![label]);
        assert_eq!(
            store.vertex_property(vertex_id, property),
            Some(Value::Text("Alice".into()))
        );
    }
}
