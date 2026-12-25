use super::property_buckets::{BucketedKey, PropertyBuckets, Visit, read_varint, write_varint};
use super::vertex_properties::{PreparedPropertyChange, VertexPropertyStoreError};
use gleaph_graph_kernel::entry::PropertyId;
use gleaph_graph_kernel::entry::{VertexId, VertexRef};
use ic_stable_structures::{Memory, Storable, storable::Bound};
use leaph_gql::Value;
use std::{borrow::Cow, ops::Bound as RangeBound};

/// One edge as the property store names it: its owner, its wire label, its other end and its
/// slot among the owner's edges to that end.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PropertyEdge {
    owner_vertex_id: u32,
    label_id: u16,
    target: u32,
    slot_index: u32,
}

impl PropertyEdge {
    pub fn new(
        owner_vertex_id: VertexId,
        label_id: u16,
        target: VertexRef,
        slot_index: u32,
    ) -> Self {
        Self {
            owner_vertex_id: u32::from(owner_vertex_id),
            label_id,
            target: target.raw(),
            slot_index,
        }
    }

    pub fn owner_vertex_id(self) -> VertexId {
        VertexId::from(self.owner_vertex_id)
    }

    pub fn label_id(self) -> u16 {
        self.label_id
    }

    pub fn target(self) -> VertexRef {
        VertexRef::from_raw(self.target)
    }

    pub fn slot_index(self) -> u32 {
        self.slot_index
    }

    /// The same edge at `slot_index`.
    #[must_use]
    pub fn at_slot(self, slot_index: u32) -> Self {
        Self { slot_index, ..self }
    }
}

/// One property of one edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EdgePropertyKey {
    edge: PropertyEdge,
    property_id: PropertyId,
}

impl EdgePropertyKey {
    /// Bytes of an encoded key.
    pub(crate) const BYTES: usize = KEY_BYTES;

    pub fn new(edge: PropertyEdge, property_id: PropertyId) -> Self {
        Self { edge, property_id }
    }

    pub fn edge(self) -> PropertyEdge {
        self.edge
    }

    pub fn property_id(self) -> PropertyId {
        self.property_id
    }
}

/// Bytes of an encoded [`EdgePropertyKey`]: owner, label, target, slot, property.
const KEY_BYTES: usize = 18;

impl Storable for EdgePropertyKey {
    const BOUND: Bound = Bound::Bounded {
        max_size: KEY_BYTES as u32,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.into_bytes())
    }

    fn into_bytes(self) -> Vec<u8> {
        let mut out = vec![0; KEY_BYTES];
        let used = BucketedKey::encode(self, &mut out);
        out.truncate(used);
        out
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let bytes = bytes.as_ref();
        assert_eq!(
            bytes.len(),
            KEY_BYTES,
            "EdgePropertyKey expects exactly 18 bytes"
        );
        let word = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().expect("key word"));
        Self {
            edge: PropertyEdge {
                owner_vertex_id: word(0),
                label_id: u16::from_be_bytes(bytes[4..6].try_into().expect("key label")),
                target: word(6),
                slot_index: word(10),
            },
            property_id: PropertyId::from_raw(word(14)),
        }
    }
}

impl BucketedKey for EdgePropertyKey {
    /// The owner, the label and the target: the bucket the edge's properties would start.
    fn bucket(self, out: &mut [u8]) -> usize {
        let edge = self.edge;
        out[..4].copy_from_slice(&edge.owner_vertex_id.to_be_bytes());
        out[4..6].copy_from_slice(&edge.label_id.to_be_bytes());
        out[6..10].copy_from_slice(&edge.target.to_be_bytes());
        10
    }

    const BUCKET_LEN: usize = 10;

    /// The target, then the rank.
    fn scope(self) -> u64 {
        (u64::from(self.edge.target) << 32) | u64::from(self.edge.slot_index)
    }

    fn property_id(self) -> PropertyId {
        self.property_id
    }

    fn from_bucket(bucket: &[u8], scope: u64, property_id: PropertyId) -> Self {
        Self {
            edge: PropertyEdge {
                owner_vertex_id: u32::from_be_bytes(
                    bucket[..4].try_into().expect("edge property bucket owner"),
                ),
                label_id: u16::from_be_bytes(
                    bucket[4..6].try_into().expect("edge property bucket label"),
                ),
                target: (scope >> 32) as u32,
                slot_index: scope as u32,
            },
            property_id,
        }
    }

    /// The target's distance from the previous entry's, then the rank, as varints: the edges of
    /// one owner and label to nearby targets take a byte or two each.
    fn write_scope(previous: u64, scope: u64, out: &mut Vec<u8>) {
        write_varint(out, (scope >> 32) - (previous >> 32));
        write_varint(out, scope & u64::from(u32::MAX));
    }

    fn read_scope(previous: u64, bytes: &[u8], at: &mut usize) -> u64 {
        let target = (previous >> 32) + read_varint(bytes, at);
        let rank = read_varint(bytes, at);
        (target << 32) | rank
    }

    /// The bucket's first target, rank zero.
    fn base(bucket: &[u8]) -> u64 {
        u64::from(u32::from_be_bytes(
            bucket[6..10]
                .try_into()
                .expect("edge property bucket target"),
        )) << 32
    }

    const OWNED: bool = true;
    const RUN_PREFIX: usize = 2;

    fn unit(scope: u64) -> u64 {
        scope >> 32
    }

    fn rest_at_unit(rest: &[u8], unit: u64, out: &mut [u8]) {
        out[..2].copy_from_slice(&rest[..2]);
        out[2..6].copy_from_slice(&(unit as u32).to_be_bytes());
    }

    /// The label plus one, so its first byte is never zero, then the first target, as varints.
    fn pack_rest(rest: &[u8], out: &mut Vec<u8>) {
        let label = u16::from_be_bytes(rest[..2].try_into().expect("edge bucket label"));
        let target = u32::from_be_bytes(rest[2..6].try_into().expect("edge bucket target"));
        write_varint(out, u64::from(label) + 1);
        write_varint(out, target.into());
    }

    fn unpack_rest(bytes: &[u8], out: &mut [u8]) -> usize {
        let mut at = 0;
        let label = (read_varint(bytes, &mut at) - 1) as u16;
        let target = read_varint(bytes, &mut at) as u32;
        out[..2].copy_from_slice(&label.to_be_bytes());
        out[2..6].copy_from_slice(&target.to_be_bytes());
        at
    }

    fn encode(self, out: &mut [u8]) -> usize {
        let edge = self.edge;
        out[..4].copy_from_slice(&edge.owner_vertex_id.to_be_bytes());
        out[4..6].copy_from_slice(&edge.label_id.to_be_bytes());
        out[6..10].copy_from_slice(&edge.target.to_be_bytes());
        out[10..14].copy_from_slice(&edge.slot_index.to_be_bytes());
        out[14..18].copy_from_slice(&self.property_id.raw().to_be_bytes());
        KEY_BYTES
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

    /// Whether no edge has a property.
    pub(crate) fn is_empty(&self) -> bool {
        self.properties.is_empty()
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
        edge: PropertyEdge,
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
            .map(|(property_id, value)| (EdgePropertyKey::new(edge, *property_id), value.clone()))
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

    pub fn get(&self, edge: PropertyEdge, property_id: PropertyId) -> Option<Value> {
        if property_id.raw() == 0 {
            return None;
        }
        self.properties.get(EdgePropertyKey::new(edge, property_id))
    }

    pub fn set(
        &mut self,
        edge: PropertyEdge,
        property_id: PropertyId,
        value: Value,
    ) -> Result<Option<Value>, VertexPropertyStoreError> {
        crate::property::ensure_property_id(property_id)
            .map_err(VertexPropertyStoreError::ReservedPropertyId)?;
        crate::property::ensure_persistable(&value)
            .map_err(VertexPropertyStoreError::InvalidValue)?;
        Ok(self
            .properties
            .insert(EdgePropertyKey::new(edge, property_id), value))
    }

    pub fn remove(&mut self, edge: PropertyEdge, property_id: PropertyId) -> Option<Value> {
        if property_id.raw() == 0 {
            return None;
        }
        self.properties
            .remove(EdgePropertyKey::new(edge, property_id))
    }

    pub fn properties_for_edge(&self, edge: PropertyEdge) -> Vec<(PropertyId, Value)> {
        let mut out = Vec::new();
        self.for_each_property_for_edge(edge, |pid, v| {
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

    pub(crate) fn for_each_property_for_edge<F>(&self, edge: PropertyEdge, f: F)
    where
        F: FnMut(PropertyId, Value),
    {
        self.properties
            .for_each_in_scope(EdgePropertyKey::new(edge, PropertyId::from_raw(0)), f);
    }

    /// Removes every property entry for one logical edge and returns the removed count.
    pub fn remove_all_for_edge(&mut self, edge: PropertyEdge) -> u32 {
        self.properties
            .remove_scope(EdgePropertyKey::new(edge, PropertyId::from_raw(0)))
    }

    pub fn move_all_for_edge(
        &mut self,
        edge: PropertyEdge,
        new_slot_index: u32,
    ) -> Result<Vec<(PropertyId, Value)>, VertexPropertyStoreError> {
        if edge.slot_index == new_slot_index {
            return Ok(Vec::new());
        }
        let properties = self.properties_for_edge(edge);
        if properties.is_empty() {
            return Ok(Vec::new());
        }
        self.remove_all_for_edge(edge);
        let moved = edge.at_slot(new_slot_index);
        for (property_id, value) in &properties {
            self.set(moved, *property_id, value.clone())?;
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

    fn e(owner: VertexId, label_id: u16, slot_index: u32) -> PropertyEdge {
        PropertyEdge::new(
            owner,
            label_id,
            VertexRef::local(VertexId::from(5)),
            slot_index,
        )
    }

    fn store() -> EdgePropertyStore<VectorMemory> {
        EdgePropertyStore::init(VectorMemory::default(), VectorMemory::default())
    }

    #[test]
    fn set_get_and_replace_edge_property() {
        let mut store = store();
        let owner = VertexId::from(7);
        let edge = 3;
        let weight = PropertyId::from_raw(1);

        assert_eq!(store.get(e(owner, 0, edge), weight), None);
        assert_eq!(
            store
                .set(e(owner, 0, edge), weight, Value::Int64(10))
                .unwrap(),
            None
        );
        assert_eq!(store.get(e(owner, 0, edge), weight), Some(Value::Int64(10)));
        assert_eq!(
            store
                .set(e(owner, 0, edge), weight, Value::Int64(20))
                .unwrap(),
            Some(Value::Int64(10))
        );
        assert_eq!(store.get(e(owner, 0, edge), weight), Some(Value::Int64(20)));
    }

    #[test]
    fn remove_edge_property() {
        let mut store = store();
        let owner = VertexId::from(7);
        let edge = 3;
        let weight = PropertyId::from_raw(1);

        store
            .set(e(owner, 0, edge), weight, Value::Int64(10))
            .unwrap();

        assert_eq!(
            store.remove(e(owner, 0, edge), weight),
            Some(Value::Int64(10))
        );
        assert_eq!(store.remove(e(owner, 0, edge), weight), None);
        assert_eq!(store.get(e(owner, 0, edge), weight), None);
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
            .set(e(alice, 0, first), since, Value::Int64(2026))
            .expect("set first since");
        store
            .set(e(alice, 0, first), weight, Value::Int64(10))
            .expect("set first weight");
        store
            .set(e(alice, 0, second), weight, Value::Int64(20))
            .expect("set second weight");
        store
            .set(e(bob, 0, first), weight, Value::Int64(30))
            .expect("set bob first weight");

        assert_eq!(
            store.properties_for_edge(e(alice, 0, first)),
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
            .set(e(owner, 0, edge), weight, Value::Int64(10))
            .expect("set max edge property");

        assert_eq!(
            store.properties_for_edge(e(owner, 0, edge)),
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
            .set(e(alice, 0, first), weight, Value::Int64(10))
            .unwrap();
        store
            .set(e(alice, 0, first), since, Value::Int64(2026))
            .unwrap();
        store
            .set(e(alice, 0, second), weight, Value::Int64(11))
            .unwrap();
        store
            .set(e(bob, 0, first), weight, Value::Int64(12))
            .unwrap();

        assert_eq!(store.remove_all_for_edge(e(alice, 0, first)), 2);
        assert!(store.properties_for_edge(e(alice, 0, first)).is_empty());
        assert_eq!(
            store.properties_for_edge(e(alice, 0, second)),
            vec![(weight, Value::Int64(11))]
        );
        assert_eq!(
            store.properties_for_edge(e(bob, 0, first)),
            vec![(weight, Value::Int64(12))]
        );
    }

    #[test]
    fn persists_across_reopen() {
        let mut store = store();
        let owner = VertexId::from(7);
        let edge = 3;
        let weight = PropertyId::from_raw(1);

        store
            .set(e(owner, 0, edge), weight, Value::Int64(10))
            .unwrap();
        let (memory, bodies) = store.into_memories();

        let reopened = EdgePropertyStore::init(memory, bodies);

        assert_eq!(
            reopened.get(e(owner, 0, edge), weight),
            Some(Value::Int64(10))
        );
    }

    #[test]
    fn prepared_property_edge_change_preserves_parallel_slot_on_cancel_and_remove() {
        let memory = VectorMemory::default();
        let bodies = VectorMemory::default();
        let mut store = EdgePropertyStore::init(memory.clone(), bodies.clone());
        let snapshot = || (memory.borrow().clone(), bodies.borrow().clone());
        let owner = VertexId::from(7);
        let property = PropertyId::from_raw(1);
        let key = EdgePropertyKey::new(e(owner, 3, 0), property);
        let old = Value::Text("edge body".repeat(1024));
        store.set(e(owner, 3, 0), property, old.clone()).unwrap();
        store
            .set(e(owner, 3, 1), property, Value::Int64(99))
            .unwrap();
        let before = snapshot();
        let prepared = store.prepare_change(key, Some(&Value::Null)).unwrap();
        assert_eq!(prepared.previous(), Some(&old));
        assert_eq!(snapshot(), before);
        drop(prepared);
        assert_eq!(snapshot(), before);
        assert_eq!(store.get(e(owner, 3, 0), property), Some(old.clone()));
        assert_eq!(
            store
                .prepare_change(key, Some(&Value::Null))
                .unwrap()
                .commit(),
            Some(old)
        );
        assert_eq!(store.get(e(owner, 3, 0), property), Some(Value::Null));
        assert_eq!(
            store.prepare_change(key, None).unwrap().commit(),
            Some(Value::Null)
        );
        let before = snapshot();
        assert_eq!(store.prepare_change(key, None).unwrap().commit(), None);
        assert_eq!(snapshot(), before);
        assert_eq!(store.get(e(owner, 3, 1), property), Some(Value::Int64(99)));
        let reserved = EdgePropertyKey::new(e(owner, 3, 0), PropertyId::default());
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
            store.set(e(VertexId::from(7), 0, 3),
                PropertyId::default(),
                Value::Null
            ),
            Err(VertexPropertyStoreError::ReservedPropertyId(id)) if id.raw() == 0
        ));
        assert_eq!(
            store.get(e(VertexId::from(7), 0, 3), PropertyId::default()),
            None
        );
    }

    /// Reads resume where the last one stopped in the same bucket: forward, backward, past a
    /// missing property, and after the bucket is rewritten, every read still finds its value.
    #[test]
    fn reads_in_any_order_find_their_values() {
        let mut store = store();
        let owner = VertexId::from(7);
        let weight = PropertyId::from_raw(1);
        let since = PropertyId::from_raw(2);
        for slot in 0..40 {
            store
                .set(e(owner, 0, slot), weight, Value::Int64(i64::from(slot)))
                .expect("set weight");
        }
        let read = |store: &EdgePropertyStore<VectorMemory>, slot: u32| {
            store.get(e(owner, 0, slot), weight)
        };
        for slot in (0..40).chain((0..40).rev()).chain([3, 3, 39, 0]) {
            assert_eq!(read(&store, slot), Some(Value::Int64(i64::from(slot))));
            assert_eq!(store.get(e(owner, 0, slot), since), None);
        }
        assert_eq!(read(&store, 40), None);
        assert_eq!(read(&store, 20), Some(Value::Int64(20)));
        store
            .set(e(owner, 0, 10), weight, Value::Int64(100))
            .expect("rewrite weight");
        assert_eq!(read(&store, 30), Some(Value::Int64(30)));
        assert_eq!(read(&store, 10), Some(Value::Int64(100)));
        assert_eq!(read(&store, 11), Some(Value::Int64(11)));
    }

    /// Edges to many targets split an owner into many buckets: reads find their bucket whether
    /// the last one found was this one, a neighbour, another label's run or a record since
    /// rewritten.
    #[test]
    fn reads_find_their_bucket_among_many() {
        let mut store = store();
        let owner = VertexId::from(7);
        let weight = PropertyId::from_raw(1);
        let to = |label: u16, target: u32| {
            PropertyEdge::new(owner, label, VertexRef::local(VertexId::from(target)), 0)
        };
        for target in 0..200 {
            store
                .set(to(0, target * 2), weight, Value::Int64(i64::from(target)))
                .expect("set weight");
        }
        for target in 0..10 {
            store
                .set(to(2, target), weight, Value::Int64(-i64::from(target)))
                .expect("set other label");
        }
        let read = |store: &EdgePropertyStore<VectorMemory>, label: u16, target: u32| {
            store.get(to(label, target), weight)
        };
        for target in (0..200).chain((0..200).rev()).chain([100, 100, 0, 199]) {
            assert_eq!(
                read(&store, 0, target * 2),
                Some(Value::Int64(i64::from(target)))
            );
            assert_eq!(read(&store, 0, target * 2 + 1), None);
            assert_eq!(read(&store, 1, target * 2), None);
        }
        assert_eq!(read(&store, 0, 50), Some(Value::Int64(25)));
        assert_eq!(read(&store, 2, 5), Some(Value::Int64(-5)));
        assert_eq!(read(&store, 0, 52), Some(Value::Int64(26)));
        for target in 200..260 {
            store
                .set(to(0, 101), weight, Value::Int64(i64::from(target)))
                .expect("set between");
            assert_eq!(read(&store, 0, 100), Some(Value::Int64(50)));
            assert_eq!(read(&store, 0, 101), Some(Value::Int64(i64::from(target))));
            assert_eq!(read(&store, 0, 102), Some(Value::Int64(51)));
        }
        for target in 0..200 {
            assert_eq!(
                read(&store, 0, target * 2),
                Some(Value::Int64(i64::from(target)))
            );
        }
    }
}
