use super::property_buckets::{
    BUCKET_BITS, BucketedKey, PropertyBuckets, Visit, read_varint, write_varint,
};
use super::vertex_properties::{PreparedPropertyChange, VertexPropertyStoreError};
use gleaph_gql::Value;
use gleaph_graph_kernel::entry::PropertyId;
use gleaph_graph_kernel::entry::VertexId;
use ic_stable_structures::{Memory, Storable, storable::Bound};
use std::{borrow::Cow, ops::Bound as RangeBound};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EdgePropertyKey {
    owner_vertex_id: u32,
    label_id: u16,
    slot_index: u32,
    property_id: PropertyId,
}

impl EdgePropertyKey {
    pub fn new(
        owner_vertex_id: VertexId,
        label_id: u16,
        slot_index: u32,
        property_id: PropertyId,
    ) -> Self {
        Self {
            owner_vertex_id: u32::from_le_bytes(owner_vertex_id.to_le_bytes()),
            label_id,
            slot_index,
            property_id,
        }
    }

    pub fn owner_vertex_id(self) -> VertexId {
        VertexId::from(self.owner_vertex_id)
    }

    pub fn label_id(self) -> u16 {
        self.label_id
    }

    pub fn slot_index(self) -> u32 {
        self.slot_index
    }

    pub fn property_id(self) -> PropertyId {
        self.property_id
    }
}

impl Storable for EdgePropertyKey {
    const BOUND: Bound = Bound::Bounded {
        max_size: 14,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.into_bytes())
    }

    fn into_bytes(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(14);
        out.extend_from_slice(&self.owner_vertex_id.to_be_bytes());
        out.extend_from_slice(&self.label_id.to_be_bytes());
        out.extend_from_slice(&self.slot_index.to_be_bytes());
        out.extend_from_slice(&self.property_id.raw().to_be_bytes());
        out
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let bytes = bytes.as_ref();
        assert_eq!(bytes.len(), 14, "EdgePropertyKey expects exactly 14 bytes");

        let mut owner = [0; 4];
        let mut label = [0; 2];
        let mut slot = [0; 4];
        let mut property = [0; 4];
        owner.copy_from_slice(&bytes[0..4]);
        label.copy_from_slice(&bytes[4..6]);
        slot.copy_from_slice(&bytes[6..10]);
        property.copy_from_slice(&bytes[10..14]);

        Self {
            owner_vertex_id: u32::from_be_bytes(owner),
            label_id: u16::from_be_bytes(label),
            slot_index: u32::from_be_bytes(slot),
            property_id: PropertyId::from_raw(u32::from_be_bytes(property)),
        }
    }
}

impl BucketedKey for EdgePropertyKey {
    /// The owner, the label and the slot's high bits.
    fn bucket(self, out: &mut [u8]) -> usize {
        out[..4].copy_from_slice(&self.owner_vertex_id.to_be_bytes());
        out[4..6].copy_from_slice(&self.label_id.to_be_bytes());
        out[6..10].copy_from_slice(&(self.slot_index >> BUCKET_BITS).to_be_bytes());
        10
    }

    const BUCKET_LEN: usize = 10;

    fn offset(self) -> u8 {
        (self.slot_index & ((1 << BUCKET_BITS) - 1)) as u8
    }

    fn property_id(self) -> PropertyId {
        self.property_id
    }

    fn from_bucket(bucket: &[u8], offset: u8, property_id: PropertyId) -> Self {
        let field = |range: std::ops::Range<usize>| -> [u8; 4] {
            bucket[range].try_into().expect("edge property bucket id")
        };
        Self {
            owner_vertex_id: u32::from_be_bytes(field(0..4)),
            label_id: u16::from_be_bytes(bucket[4..6].try_into().expect("edge property bucket id")),
            slot_index: (u32::from_be_bytes(field(6..10)) << BUCKET_BITS) | u32::from(offset),
            property_id,
        }
    }

    const OWNED: bool = true;

    /// The label plus one, so its first byte is never zero, and the slot's high bits, as varints.
    fn pack_rest(rest: &[u8], out: &mut Vec<u8>) {
        let label = u16::from_be_bytes(rest[..2].try_into().expect("edge bucket label"));
        let slots = u32::from_be_bytes(rest[2..6].try_into().expect("edge bucket slots"));
        write_varint(out, u64::from(label) + 1);
        write_varint(out, slots.into());
    }

    fn unpack_rest(bytes: &[u8], out: &mut [u8]) -> usize {
        let mut at = 0;
        let label = (read_varint(bytes, &mut at) - 1) as u16;
        let slots = read_varint(bytes, &mut at) as u32;
        out[..2].copy_from_slice(&label.to_be_bytes());
        out[2..6].copy_from_slice(&slots.to_be_bytes());
        at
    }

    fn encode(self, out: &mut [u8]) -> usize {
        out[..4].copy_from_slice(&self.owner_vertex_id.to_be_bytes());
        out[4..6].copy_from_slice(&self.label_id.to_be_bytes());
        out[6..10].copy_from_slice(&self.slot_index.to_be_bytes());
        out[10..14].copy_from_slice(&self.property_id.raw().to_be_bytes());
        14
    }
}

pub struct EdgePropertyStore<M: Memory> {
    properties: PropertyBuckets<EdgePropertyKey, M>,
}

impl<M: Memory> EdgePropertyStore<M> {
    /// Opens the store over its tree's memory and its bodies' arena memory.
    pub fn init(memory: M, bodies: M) -> Self {
        Self {
            properties: PropertyBuckets::init(memory, bodies),
        }
    }

    pub(crate) fn prepare_change<'a>(
        &'a mut self,
        key: EdgePropertyKey,
        new: Option<&'a Value>,
    ) -> Result<PreparedPropertyChange<'a, EdgePropertyKey, M>, VertexPropertyStoreError> {
        PreparedPropertyChange::new(&mut self.properties, key, new)
    }

    /// Writes one property whose id and value the caller has already validated, and returns
    /// the value it replaced.
    pub(crate) fn insert_validated(&mut self, key: EdgePropertyKey, value: Value) -> Option<Value> {
        self.properties.insert(key, value)
    }

    /// Writes one edge's properties in one rewrite of its bucket, and returns the values they
    /// replaced, in order.
    pub fn set_all(
        &mut self,
        owner_vertex_id: VertexId,
        label_id: u16,
        slot_index: u32,
        values: &[(PropertyId, Value)],
    ) -> Result<Vec<Option<Value>>, VertexPropertyStoreError> {
        for (property_id, value) in values {
            crate::property::ensure_property_id(*property_id)
                .map_err(VertexPropertyStoreError::ReservedPropertyId)?;
            crate::property::ensure_persistable(value)
                .map_err(VertexPropertyStoreError::InvalidValue)?;
        }
        let keyed: Vec<(EdgePropertyKey, Value)> = values
            .iter()
            .map(|(property_id, value)| {
                (
                    EdgePropertyKey::new(owner_vertex_id, label_id, slot_index, *property_id),
                    value.clone(),
                )
            })
            .collect();
        Ok(self.properties.insert_all(&keyed))
    }

    /// Removes one property by its exact key and returns the removed value.
    pub(crate) fn remove_key(&mut self, key: EdgePropertyKey) -> Option<Value> {
        if key.property_id.raw() == 0 {
            return None;
        }
        self.properties.remove(key)
    }

    pub fn get(
        &self,
        owner_vertex_id: VertexId,
        label_id: u16,
        slot_index: u32,
        property_id: PropertyId,
    ) -> Option<Value> {
        if property_id.raw() == 0 {
            return None;
        }
        self.properties.get(EdgePropertyKey::new(
            owner_vertex_id,
            label_id,
            slot_index,
            property_id,
        ))
    }

    pub fn set(
        &mut self,
        owner_vertex_id: VertexId,
        label_id: u16,
        slot_index: u32,
        property_id: PropertyId,
        value: Value,
    ) -> Result<Option<Value>, VertexPropertyStoreError> {
        crate::property::ensure_property_id(property_id)
            .map_err(VertexPropertyStoreError::ReservedPropertyId)?;
        crate::property::ensure_persistable(&value)
            .map_err(VertexPropertyStoreError::InvalidValue)?;
        Ok(self.properties.insert(
            EdgePropertyKey::new(owner_vertex_id, label_id, slot_index, property_id),
            value,
        ))
    }

    pub fn remove(
        &mut self,
        owner_vertex_id: VertexId,
        label_id: u16,
        slot_index: u32,
        property_id: PropertyId,
    ) -> Option<Value> {
        if property_id.raw() == 0 {
            return None;
        }
        self.properties.remove(EdgePropertyKey::new(
            owner_vertex_id,
            label_id,
            slot_index,
            property_id,
        ))
    }

    pub fn properties_for_edge(
        &self,
        owner_vertex_id: VertexId,
        label_id: u16,
        slot_index: u32,
    ) -> Vec<(PropertyId, Value)> {
        let mut out = Vec::new();
        self.for_each_property_for_edge(owner_vertex_id, label_id, slot_index, |pid, v| {
            out.push((pid, v));
        });
        out
    }

    /// Visits every stored edge property in stable key order.
    pub(crate) fn for_each_property<F>(&self, mut f: F)
    where
        F: FnMut(EdgePropertyKey, &Value),
    {
        self.properties.walk(
            RangeBound::Unbounded,
            |_| Visit::Take,
            |key, value| f(key, &value),
        );
    }

    /// Returns up to `max_entries` edge properties after `after` in stable key order.
    pub(crate) fn scan_properties_batch(
        &self,
        after: Option<EdgePropertyKey>,
        max_entries: u32,
    ) -> Vec<(EdgePropertyKey, Value)> {
        let max = usize::try_from(max_entries).unwrap_or(usize::MAX);
        let mut out = Vec::new();
        let mut taken = 0usize;
        self.properties.walk(
            after.map_or(RangeBound::Unbounded, RangeBound::Excluded),
            |_| {
                if taken == max {
                    return Visit::Stop;
                }
                taken += 1;
                Visit::Take
            },
            |key, value| out.push((key, value)),
        );
        out
    }

    pub(crate) fn for_each_property_for_edge<F>(
        &self,
        owner_vertex_id: VertexId,
        label_id: u16,
        slot_index: u32,
        f: F,
    ) where
        F: FnMut(PropertyId, Value),
    {
        self.properties.for_each_in_scope(
            EdgePropertyKey::new(
                owner_vertex_id,
                label_id,
                slot_index,
                PropertyId::from_raw(0),
            ),
            f,
        );
    }

    /// Removes every property entry for one logical edge and returns the removed count.
    pub fn remove_all_for_edge(
        &mut self,
        owner_vertex_id: VertexId,
        label_id: u16,
        slot_index: u32,
    ) -> u32 {
        self.properties.remove_scope(EdgePropertyKey::new(
            owner_vertex_id,
            label_id,
            slot_index,
            PropertyId::from_raw(0),
        ))
    }

    pub fn move_all_for_edge(
        &mut self,
        owner_vertex_id: VertexId,
        label_id: u16,
        old_slot_index: u32,
        new_slot_index: u32,
    ) -> Result<Vec<(PropertyId, Value)>, VertexPropertyStoreError> {
        if old_slot_index == new_slot_index {
            return Ok(Vec::new());
        }
        let properties = self.properties_for_edge(owner_vertex_id, label_id, old_slot_index);
        if properties.is_empty() {
            return Ok(Vec::new());
        }
        self.remove_all_for_edge(owner_vertex_id, label_id, old_slot_index);
        for (property_id, value) in &properties {
            self.set(
                owner_vertex_id,
                label_id,
                new_slot_index,
                *property_id,
                value.clone(),
            )?;
        }
        Ok(properties)
    }

    /// The tree's memory and the bodies' arena memory.
    pub fn into_memories(self) -> (M, M) {
        self.properties.into_memories()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ic_stable_structures::VectorMemory;

    fn store() -> EdgePropertyStore<VectorMemory> {
        EdgePropertyStore::init(VectorMemory::default(), VectorMemory::default())
    }

    #[test]
    fn set_get_and_replace_edge_property() {
        let mut store = store();
        let owner = VertexId::from(7);
        let edge = 3;
        let weight = PropertyId::from_raw(1);

        assert_eq!(store.get(owner, 0, edge, weight), None);
        assert_eq!(
            store.set(owner, 0, edge, weight, Value::Int64(10)).unwrap(),
            None
        );
        assert_eq!(store.get(owner, 0, edge, weight), Some(Value::Int64(10)));
        assert_eq!(
            store.set(owner, 0, edge, weight, Value::Int64(20)).unwrap(),
            Some(Value::Int64(10))
        );
        assert_eq!(store.get(owner, 0, edge, weight), Some(Value::Int64(20)));
    }

    #[test]
    fn remove_edge_property() {
        let mut store = store();
        let owner = VertexId::from(7);
        let edge = 3;
        let weight = PropertyId::from_raw(1);

        store.set(owner, 0, edge, weight, Value::Int64(10)).unwrap();

        assert_eq!(store.remove(owner, 0, edge, weight), Some(Value::Int64(10)));
        assert_eq!(store.remove(owner, 0, edge, weight), None);
        assert_eq!(store.get(owner, 0, edge, weight), None);
    }

    #[test]
    fn properties_for_edge_returns_only_one_owner_edge_pair() {
        let mut store = store();
        let alice = VertexId::from(7);
        let bob = VertexId::from(8);
        let first = 3;
        let second = 4;
        let weight = PropertyId::from_raw(1);
        let since = PropertyId::from_raw(2);

        store
            .set(alice, 0, first, since, Value::Int64(2026))
            .expect("set first since");
        store
            .set(alice, 0, first, weight, Value::Int64(10))
            .expect("set first weight");
        store
            .set(alice, 0, second, weight, Value::Int64(20))
            .expect("set second weight");
        store
            .set(bob, 0, first, weight, Value::Int64(30))
            .expect("set bob first weight");

        assert_eq!(
            store.properties_for_edge(alice, 0, first),
            vec![(weight, Value::Int64(10)), (since, Value::Int64(2026)),]
        );
    }

    #[test]
    fn properties_for_edge_handles_max_edge_slot_index() {
        let mut store = store();
        let owner = VertexId::from(u32::MAX);
        let edge = u32::MAX;
        let weight = PropertyId::from_raw(1);

        store
            .set(owner, 0, edge, weight, Value::Int64(10))
            .expect("set max edge property");

        assert_eq!(
            store.properties_for_edge(owner, 0, edge),
            vec![(weight, Value::Int64(10))]
        );
    }

    #[test]
    fn remove_all_for_edge_removes_only_one_owner_edge_pair() {
        let mut store = store();
        let alice = VertexId::from(7);
        let bob = VertexId::from(8);
        let first = 3;
        let second = 4;
        let weight = PropertyId::from_raw(1);
        let since = PropertyId::from_raw(2);

        store
            .set(alice, 0, first, weight, Value::Int64(10))
            .unwrap();
        store
            .set(alice, 0, first, since, Value::Int64(2026))
            .unwrap();
        store
            .set(alice, 0, second, weight, Value::Int64(11))
            .unwrap();
        store.set(bob, 0, first, weight, Value::Int64(12)).unwrap();

        assert_eq!(store.remove_all_for_edge(alice, 0, first), 2);
        assert!(store.properties_for_edge(alice, 0, first).is_empty());
        assert_eq!(
            store.properties_for_edge(alice, 0, second),
            vec![(weight, Value::Int64(11))]
        );
        assert_eq!(
            store.properties_for_edge(bob, 0, first),
            vec![(weight, Value::Int64(12))]
        );
    }

    #[test]
    fn persists_across_reopen() {
        let mut store = store();
        let owner = VertexId::from(7);
        let edge = 3;
        let weight = PropertyId::from_raw(1);

        store.set(owner, 0, edge, weight, Value::Int64(10)).unwrap();
        let (memory, bodies) = store.into_memories();

        let reopened = EdgePropertyStore::init(memory, bodies);

        assert_eq!(reopened.get(owner, 0, edge, weight), Some(Value::Int64(10)));
    }

    #[test]
    fn prepared_property_edge_change_preserves_parallel_slot_on_cancel_and_remove() {
        let memory = VectorMemory::default();
        let bodies = VectorMemory::default();
        let mut store = EdgePropertyStore::init(memory.clone(), bodies.clone());
        let snapshot = || (memory.borrow().clone(), bodies.borrow().clone());
        let owner = VertexId::from(7);
        let property = PropertyId::from_raw(1);
        let key = EdgePropertyKey::new(owner, 3, 0, property);
        let old = Value::Text("edge body".repeat(1024));
        store.set(owner, 3, 0, property, old.clone()).unwrap();
        store.set(owner, 3, 1, property, Value::Int64(99)).unwrap();
        let before = snapshot();
        let prepared = store.prepare_change(key, Some(&Value::Null)).unwrap();
        assert_eq!(prepared.previous(), Some(&old));
        assert_eq!(snapshot(), before);
        drop(prepared);
        assert_eq!(snapshot(), before);
        assert_eq!(store.get(owner, 3, 0, property), Some(old.clone()));
        assert_eq!(
            store
                .prepare_change(key, Some(&Value::Null))
                .unwrap()
                .commit(),
            Some(old)
        );
        assert_eq!(store.get(owner, 3, 0, property), Some(Value::Null));
        assert_eq!(
            store.prepare_change(key, None).unwrap().commit(),
            Some(Value::Null)
        );
        let before = snapshot();
        assert_eq!(store.prepare_change(key, None).unwrap().commit(), None);
        assert_eq!(snapshot(), before);
        assert_eq!(store.get(owner, 3, 1, property), Some(Value::Int64(99)));
        let reserved = EdgePropertyKey::new(owner, 3, 0, PropertyId::default());
        assert!(matches!(
            store.prepare_change(reserved, Some(&Value::Null)),
            Err(VertexPropertyStoreError::ReservedPropertyId(id)) if id.raw() == 0
        ));
        assert_eq!(store.prepare_change(reserved, None).unwrap().commit(), None);
        assert_eq!(snapshot(), before);
    }

    #[test]
    fn rejects_reserved_property_id() {
        let mut store = store();

        assert!(matches!(
            store.set(
                VertexId::from(7),
                0,
                3,
                PropertyId::default(),
                Value::Null
            ),
            Err(VertexPropertyStoreError::ReservedPropertyId(id)) if id.raw() == 0
        ));
        assert_eq!(
            store.get(VertexId::from(7), 0, 3, PropertyId::default()),
            None
        );
    }
}
