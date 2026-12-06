//! `GraphStore` `vertex_properties` implementation.

use super::super::stable::VERTEX_PROPERTIES;
use super::super::stable::vertex_properties::VertexPropertyKey;
use super::error::GraphStoreError;
use gleaph_graph_kernel::entry::PropertyId;
use gleaph_graph_kernel::entry::VertexId;
use gleaph_graph_kernel::plan_exec::ResolvedPropertyTable;
use ic_stable_structures::Storable;
use leaph_gql::Value;

use super::GraphStore;

/// How a shard names the properties of a record it hands over: it keeps only ids, so it names
/// them from the Router's table for the plan, else by number.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PropertyNames<'a> {
    resolved: Option<&'a ResolvedPropertyTable>,
}

impl<'a> PropertyNames<'a> {
    /// Names from the Router's `resolved` table, when it sent one.
    pub(crate) fn new(resolved: Option<&'a ResolvedPropertyTable>) -> Self {
        Self { resolved }
    }

    /// The record field name of `property_id`: its name in the Router's table, else the
    /// store's own name for it, else its number.
    pub(crate) fn field_name(self, store: &GraphStore, property_id: PropertyId) -> String {
        self.resolved
            .and_then(|table| {
                table
                    .properties
                    .iter()
                    .find(|property| property.id == property_id)
                    .map(|property| property.name.clone())
            })
            .or_else(|| store.property_name(property_id))
            .unwrap_or_else(|| property_id.raw().to_string())
    }
}

impl GraphStore {
    /// The vertex's value for `property_id`, or `None` when it has none.
    #[must_use]
    pub fn vertex_property(&self, vertex_id: VertexId, property_id: PropertyId) -> Option<Value> {
        super::vertex_values::get(vertex_id, property_id)
    }

    /// Write one vertex property and queue its index update, returning the previous value.
    ///
    /// # Errors
    ///
    /// Returns [`GraphStoreError::VertexTombstoned`] when the vertex is not live (unknown,
    /// deleted or being deleted), [`GraphStoreError::PropertyValue`] for a reserved property id or
    /// an unpersistable value, and an index-admission error when an in-flight index build rejects
    /// the change. Nothing is written on error.
    pub fn set_vertex_property(
        &self,
        vertex_id: VertexId,
        property_id: PropertyId,
        value: Value,
    ) -> Result<Option<Value>, GraphStoreError> {
        self.assert_local_vertex_writable(vertex_id)?;
        self.commit_vertex_property_write(vertex_id, property_id, value, true, 0.into())
    }

    pub(crate) fn set_vertex_property_without_index_pending(
        &self,
        vertex_id: VertexId,
        property_id: PropertyId,
        value: Value,
    ) -> Result<Option<Value>, GraphStoreError> {
        self.commit_vertex_property_write(vertex_id, property_id, value, false, 0.into())
    }

    /// Write a vertex property under an explicit canonical mutation identity for the fence.
    pub(crate) fn set_vertex_property_with_mutation_id(
        &self,
        vertex_id: VertexId,
        property_id: PropertyId,
        value: Value,
        mutation_id: gleaph_graph_kernel::plan_exec::MutationId,
    ) -> Result<Option<Value>, GraphStoreError> {
        self.assert_local_vertex_writable(vertex_id)?;
        self.commit_vertex_property_write(vertex_id, property_id, value, true, mutation_id)
    }

    /// Remove one vertex property and queue its index update, returning the removed value.
    ///
    /// # Errors
    ///
    /// Returns [`GraphStoreError::VertexTombstoned`] when the vertex is not live (unknown,
    /// deleted or being deleted), and an index-admission error when an in-flight index build
    /// rejects the change; nothing is removed then. A reserved property id is `Ok(None)`.
    pub fn remove_vertex_property(
        &self,
        vertex_id: VertexId,
        property_id: PropertyId,
    ) -> Result<Option<Value>, GraphStoreError> {
        self.assert_local_vertex_writable(vertex_id)?;
        self.commit_vertex_property_remove(vertex_id, property_id, 0.into())
    }

    /// Remove a vertex property under an explicit canonical mutation identity for the fence.
    pub(crate) fn remove_vertex_property_with_mutation_id(
        &self,
        vertex_id: VertexId,
        property_id: PropertyId,
        mutation_id: gleaph_graph_kernel::plan_exec::MutationId,
    ) -> Result<Option<Value>, GraphStoreError> {
        self.assert_local_vertex_writable(vertex_id)?;
        self.commit_vertex_property_remove(vertex_id, property_id, mutation_id)
    }

    /// All properties of the vertex, in property-id order; empty for an unknown vertex.
    #[must_use]
    pub fn vertex_properties(&self, vertex_id: VertexId) -> Vec<(PropertyId, Value)> {
        super::vertex_values::properties_for(vertex_id)
    }

    pub(crate) fn vertex_property_cursor(key: VertexPropertyKey) -> Vec<u8> {
        Storable::into_bytes(key)
    }

    pub(crate) fn scan_vertex_properties_batch(
        &self,
        after_key: Option<Vec<u8>>,
        max_entries: u32,
    ) -> Result<Vec<(VertexPropertyKey, Value)>, String> {
        let after = match after_key {
            None => None,
            Some(bytes) => {
                if bytes.len() != 8 {
                    return Err("invalid vertex property cursor key length".into());
                }
                Some(VertexPropertyKey::from_bytes(std::borrow::Cow::Borrowed(
                    &bytes,
                )))
            }
        };
        let rows = VERTEX_PROPERTIES
            .with_borrow(|properties| properties.scan_properties_batch(after, max_entries));
        Ok(super::vertex_values::merge_scan(after, max_entries, rows))
    }

    /// Whether the vertex property store is deep enough for reading ahead to pay at all.
    pub(crate) fn vertex_properties_deep_enough_to_sweep(&self) -> bool {
        VERTEX_PROPERTIES.with_borrow(
            super::super::stable::vertex_properties::VertexPropertyStore::deep_enough_to_sweep,
        )
    }

    /// Whether reading `count` vertices from `first` to `last` ahead in one sweep pays.
    pub(crate) fn vertex_properties_sweep_pays(
        &self,
        first: VertexId,
        last: VertexId,
        count: usize,
    ) -> bool {
        VERTEX_PROPERTIES.with_borrow(|properties| properties.sweep_pays(first, last, count))
    }

    /// [`Self::vertex_property_fields`] of each of `vertex_ids` (ascending and distinct), in
    /// their order, read in one sweep; `None` when they are too sparse for a sweep to pay.
    pub(crate) fn vertex_property_fields_swept(
        &self,
        vertex_ids: &[VertexId],
    ) -> Option<Vec<Vec<(PropertyId, Value)>>> {
        let mut records: Vec<Vec<(PropertyId, Value)>> = vec![Vec::new(); vertex_ids.len()];
        let mut at = 0;
        let swept = VERTEX_PROPERTIES.with_borrow(|properties| {
            properties.sweep_properties_of(vertex_ids, |vertex_id, property_id, value| {
                while vertex_ids.get(at).is_some_and(|&id| id < vertex_id) {
                    at += 1;
                }
                if let Some(fields) = records.get_mut(at) {
                    fields.push((property_id, value));
                }
            })
        });
        if !swept {
            return None;
        }
        super::vertex_values::add_columns_of(vertex_ids, &mut records);
        Some(records)
    }

    /// A record of `fields` named by `names`.
    pub(crate) fn gql_record(
        &self,
        fields: Vec<(PropertyId, Value)>,
        names: PropertyNames<'_>,
    ) -> Value {
        Value::Record(
            fields
                .into_iter()
                .map(|(property_id, value)| (names.field_name(self, property_id), value))
                .collect(),
        )
    }

    /// The properties of `vertex_id` by id, in stored order.
    pub(crate) fn vertex_property_fields(&self, vertex_id: VertexId) -> Vec<(PropertyId, Value)> {
        let mut fields = Vec::new();
        super::vertex_values::for_each(vertex_id, |property_id, value| {
            fields.push((property_id, value));
        });
        fields
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read ahead in one sweep, each vertex's record is the one it reads alone, vertices without
    /// properties included; ids too sparse for a sweep are left to single reads.
    #[test]
    fn records_read_ahead_match_each_vertex_read_alone() {
        let store = GraphStore::new();
        let name = store.get_or_insert_property_id("name").expect("property");
        let age = store.get_or_insert_property_id("age").expect("property");
        let small: Vec<VertexId> = (0..8)
            .map(|_| store.insert_vertex().expect("vertex"))
            .collect();
        for &vertex in &small {
            store
                .set_vertex_property(vertex, name, Value::Text("small".into()))
                .expect("name");
        }
        assert!(
            store.vertex_property_fields_swept(&small).is_none(),
            "a shallow store is left to single reads"
        );
        // Enough entries for a lookup to descend three levels: a sweep pays.
        let vertices: Vec<VertexId> = (0..1100)
            .map(|_| store.insert_vertex().expect("vertex"))
            .collect();
        for (index, &vertex) in vertices.iter().enumerate() {
            if index % 3 != 0 {
                store
                    .set_vertex_property(vertex, name, Value::Text(format!("v{index}")))
                    .expect("name");
            }
            if index % 2 == 0 {
                store
                    .set_vertex_property(vertex, age, Value::Int64(index as i64))
                    .expect("age");
            }
        }
        let dense: Vec<VertexId> = vertices[5..30].to_vec();
        let sparse: Vec<VertexId> = vec![vertices[0], vertices[1099]];
        for ids in [dense, sparse] {
            let alone: Vec<Vec<(PropertyId, Value)>> = ids
                .iter()
                .map(|&vertex| store.vertex_property_fields(vertex))
                .collect();
            if let Some(swept) = store.vertex_property_fields_swept(&ids) {
                assert_eq!(swept, alone);
            }
        }
        assert!(
            store
                .vertex_property_fields_swept(&vertices[5..30])
                .is_some(),
            "dense ids are swept"
        );
        assert!(
            store
                .vertex_property_fields_swept(&[vertices[0], vertices[1099]])
                .is_none(),
            "sparse ids are left to single reads"
        );
    }

    /// A deleted vertex, or one whose edges are still being removed, takes no property or label
    /// writes: lara-graph keeps a deleting node's labels writable, so the store checks liveness.
    #[test]
    fn writes_to_a_dead_vertex_are_rejected() {
        use crate::facade::topology::vertex::VertexState;
        use gleaph_graph_kernel::entry::VertexLabelId;

        let store = GraphStore::new();
        let name = store.get_or_insert_property_id("name").expect("property");
        let label = VertexLabelId::from_raw(7);

        let deleted = store.insert_vertex().expect("vertex");
        store.delete_vertex(deleted).expect("delete");
        assert_eq!(store.vertex_state(deleted), Some(VertexState::Deleted));

        let hub = store.insert_vertex().expect("vertex");
        let other = store.insert_vertex().expect("vertex");
        store.insert_directed_edge(hub, other, None).expect("edge");
        // Begin the resumable delete without running the steps that remove its edges.
        crate::facade::topology::change::begin_vertex_delete(hub).expect("begin delete");
        assert_eq!(store.vertex_state(hub), Some(VertexState::Detaching));

        for vertex in [deleted, hub] {
            assert!(matches!(
                store.set_vertex_property(vertex, name, Value::Int64(1)),
                Err(GraphStoreError::VertexTombstoned)
            ));
            assert!(matches!(
                store.remove_vertex_property(vertex, name),
                Err(GraphStoreError::VertexTombstoned)
            ));
            assert!(matches!(
                store.add_vertex_label(vertex, label),
                Err(GraphStoreError::VertexTombstoned)
            ));
            assert_eq!(store.vertex_property(vertex, name), None);
        }

        // A live vertex still takes both.
        store
            .set_vertex_property(other, name, Value::Int64(2))
            .expect("live property");
        store.add_vertex_label(other, label).expect("live label");
    }
}
