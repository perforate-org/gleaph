use super::property_buckets::{BUCKET_BITS, BucketedKey, PropertyBuckets, Visit};
use gleaph_gql_ic::IcExtensionBinaryDecode;
use gleaph_graph_kernel::entry::PropertyId;
use gleaph_graph_kernel::entry::VertexId;
use ic_stable_structures::{Memory, Storable, storable::Bound};
use leaph_gql::{Value, ValueBinaryError};
use std::{borrow::Cow, fmt, ops::Bound as RangeBound};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VertexPropertyKey {
    vertex_id: u32,
    property_id: PropertyId,
}

impl VertexPropertyKey {
    pub fn new(vertex_id: VertexId, property_id: PropertyId) -> Self {
        Self {
            vertex_id: u32::from_le_bytes(vertex_id.to_le_bytes()),
            property_id,
        }
    }

    pub fn vertex_id(self) -> VertexId {
        VertexId::from(self.vertex_id)
    }

    pub fn property_id(self) -> PropertyId {
        self.property_id
    }
}

impl Storable for VertexPropertyKey {
    const BOUND: Bound = Bound::Bounded {
        max_size: 8,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.into_bytes())
    }

    fn into_bytes(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8);
        out.extend_from_slice(&self.vertex_id.to_be_bytes());
        out.extend_from_slice(&self.property_id.raw().to_be_bytes());
        out
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let bytes = bytes.as_ref();
        assert_eq!(bytes.len(), 8, "VertexPropertyKey expects exactly 8 bytes");
        let mut vertex = [0; 4];
        let mut property = [0; 4];
        vertex.copy_from_slice(&bytes[0..4]);
        property.copy_from_slice(&bytes[4..8]);
        Self {
            vertex_id: u32::from_be_bytes(vertex),
            property_id: PropertyId::from_raw(u32::from_be_bytes(property)),
        }
    }
}

impl BucketedKey for VertexPropertyKey {
    fn bucket(self, out: &mut [u8]) -> usize {
        out[..4].copy_from_slice(&(self.vertex_id >> BUCKET_BITS).to_be_bytes());
        4
    }

    const BUCKET_LEN: usize = 4;

    /// The vertex's offset in its bucket: the low [`BUCKET_BITS`] of its id.
    fn scope(self) -> u64 {
        u64::from(self.vertex_id & ((1 << BUCKET_BITS) - 1))
    }

    fn property_id(self) -> PropertyId {
        self.property_id
    }

    fn from_bucket(bucket: &[u8], scope: u64, property_id: PropertyId) -> Self {
        let bucket = u32::from_be_bytes(bucket.try_into().expect("vertex property bucket id"));
        Self {
            vertex_id: (bucket << BUCKET_BITS) | scope as u32,
            property_id,
        }
    }

    /// One byte: the offset.
    fn write_scope(_previous: u64, scope: u64, out: &mut Vec<u8>) {
        out.push(scope as u8);
    }

    fn read_scope(_previous: u64, bytes: &[u8], at: &mut usize) -> u64 {
        let scope = bytes[*at];
        *at += 1;
        u64::from(scope)
    }

    fn encode(self, out: &mut [u8]) -> usize {
        out[..4].copy_from_slice(&self.vertex_id.to_be_bytes());
        out[4..8].copy_from_slice(&self.property_id.raw().to_be_bytes());
        8
    }
}

/// How many vertex ids' span a sweep of [`VertexPropertyStore::sweep_properties_of`] may cover
/// per vertex asked for; sparser ids are read vertex by vertex.
const SWEEP_SPAN_PER_VERTEX: u64 = 4;

/// Tree entries below which the store is too shallow for a sweep to beat a lookup a vertex: two
/// levels of a B-tree of eleven entries a node, each entry a bucket of sixteen vertices.
const SWEEP_MIN_ENTRIES: u64 = 64;

/// Wire-layout version of the [`StoredPropertyValue`] envelope (regions 33/34).
/// Writers prepend this byte; readers reject every other first byte so future
/// schema revisions stay additive instead of silently misparsing.
const LAYOUT_VERSION_V1: u8 = 1;

/// Versioned stable value for vertex/edge property stores.
#[derive(Clone, Debug, PartialEq)]
pub enum StoredPropertyValue {
    V1(Value),
}

impl StoredPropertyValue {
    pub fn into_value(self) -> Value {
        match self {
            StoredPropertyValue::V1(value) => value,
        }
    }
}

impl Storable for StoredPropertyValue {
    const BOUND: Bound = Bound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.clone().into_bytes())
    }

    fn into_bytes(self) -> Vec<u8> {
        let StoredPropertyValue::V1(value) = self;
        let mut encoded = value
            .to_binary_bytes()
            .expect("Value must encode to binary bytes");
        let mut out = Vec::with_capacity(encoded.len() + 1);
        out.push(LAYOUT_VERSION_V1);
        out.append(&mut encoded);
        out
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let bytes = bytes.as_ref();
        assert!(
            !bytes.is_empty(),
            "stored property value truncated: missing layout version byte"
        );
        let (version, payload) = bytes.split_first().expect("non-empty checked above");
        assert_eq!(
            *version, LAYOUT_VERSION_V1,
            "unknown stored property value layout version {version}"
        );
        Self::V1(
            Value::from_binary_bytes_with_extensions(payload, &IcExtensionBinaryDecode::INSTANCE)
                .expect("Value bytes must decode"),
        )
    }
}

/// Pure assignment admission, also usable before opening a lazily initialized store.
pub(crate) fn validate_property_assignment(
    property_id: PropertyId,
    value: &Value,
) -> Result<(), VertexPropertyStoreError> {
    crate::property::ensure_property_id(property_id)
        .map_err(VertexPropertyStoreError::ReservedPropertyId)?;
    crate::property::ensure_persistable(value).map_err(VertexPropertyStoreError::InvalidValue)
}

/// Exclusive single-property preparation for the existing B-tree stores.
///
/// Acquires the previous value and checks assignment validity without effects. The caller may
/// perform pure index planning, then publish its durable intent and consume `commit` synchronously.
/// Dropping this value cancels without writes. This is not a B-tree search cursor or resource bound:
/// insert/remove still perform their own search and decode their returned old value internally.
pub(crate) struct PreparedPropertyChange<'a, K: BucketedKey, M: Memory> {
    properties: &'a mut PropertyBuckets<K, M>,
    key: K,
    previous: Option<Value>,
    new: Option<&'a Value>,
}

impl<'a, K: BucketedKey, M: Memory> PreparedPropertyChange<'a, K, M> {
    pub(super) fn new(
        properties: &'a mut PropertyBuckets<K, M>,
        key: K,
        new: Option<&'a Value>,
    ) -> Result<Self, VertexPropertyStoreError> {
        if let Some(value) = new {
            validate_property_assignment(key.property_id(), value)?;
        }
        let previous = if crate::property::ensure_property_id(key.property_id()).is_ok() {
            properties.get(key)
        } else {
            None
        };
        Ok(Self {
            properties,
            key,
            previous,
            new,
        })
    }

    pub(crate) fn previous(&self) -> Option<&Value> {
        self.previous.as_ref()
    }

    /// No recoverable error is possible after the caller's durable intent fence. Unexpected
    /// allocation/codec/storage failures trap; native panic does not roll stable writes back.
    pub(crate) fn commit(self) -> Option<Value> {
        if let Some(value) = self.new {
            self.properties.insert(self.key, value.clone());
        } else if self.previous.is_some() {
            self.properties.remove(self.key);
        }
        self.previous
    }
}

pub struct VertexPropertyStore<M: Memory> {
    properties: PropertyBuckets<VertexPropertyKey, M>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
/// Why a vertex property write was refused.
pub enum VertexPropertyStoreError {
    /// The property id is the reserved id 0, which never names a property.
    ReservedPropertyId(PropertyId),
    /// The value has no stable binary encoding, so it cannot be persisted.
    InvalidValue(ValueBinaryError),
}

impl fmt::Display for VertexPropertyStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReservedPropertyId(id) => write!(f, "property id {} is reserved", id.raw()),
            Self::InvalidValue(err) => write!(f, "invalid property value: {err}"),
        }
    }
}

impl std::error::Error for VertexPropertyStoreError {}

impl From<ValueBinaryError> for VertexPropertyStoreError {
    fn from(value: ValueBinaryError) -> Self {
        Self::InvalidValue(value)
    }
}

impl<M: Memory> VertexPropertyStore<M> {
    /// Opens the store over its tree's memory and its bodies' arena memory.
    pub fn init(memory: M, bodies: M) -> Self {
        Self {
            properties: PropertyBuckets::init(memory, bodies),
        }
    }

    pub(crate) fn prepare_change<'a>(
        &'a mut self,
        key: VertexPropertyKey,
        new: Option<&'a Value>,
    ) -> Result<PreparedPropertyChange<'a, VertexPropertyKey, M>, VertexPropertyStoreError> {
        PreparedPropertyChange::new(&mut self.properties, key, new)
    }

    /// Writes one property whose id and value the caller has already validated, and returns
    /// the value it replaced.
    pub(crate) fn insert_validated(
        &mut self,
        key: VertexPropertyKey,
        value: Value,
    ) -> Option<Value> {
        self.properties.insert(key, value)
    }

    /// Removes one property by its exact key and returns the removed value.
    pub(crate) fn remove_key(&mut self, key: VertexPropertyKey) -> Option<Value> {
        if key.property_id.raw() == 0 {
            return None;
        }
        self.properties.remove(key)
    }

    pub fn get(&self, vertex_id: VertexId, property_id: PropertyId) -> Option<Value> {
        if property_id.raw() == 0 {
            return None;
        }
        self.properties
            .get(VertexPropertyKey::new(vertex_id, property_id))
    }

    pub fn set(
        &mut self,
        vertex_id: VertexId,
        property_id: PropertyId,
        value: Value,
    ) -> Result<Option<Value>, VertexPropertyStoreError> {
        crate::property::ensure_property_id(property_id)
            .map_err(VertexPropertyStoreError::ReservedPropertyId)?;
        crate::property::ensure_persistable(&value)
            .map_err(VertexPropertyStoreError::InvalidValue)?;
        Ok(self
            .properties
            .insert(VertexPropertyKey::new(vertex_id, property_id), value))
    }

    /// Writes `assignments`, one bucket rewrite for each run of them sharing a bucket, and
    /// returns the values they replaced, in order.
    pub fn set_all(
        &mut self,
        assignments: &[(VertexId, PropertyId, Value)],
    ) -> Result<Vec<Option<Value>>, VertexPropertyStoreError> {
        for (_, property_id, value) in assignments {
            crate::property::ensure_property_id(*property_id)
                .map_err(VertexPropertyStoreError::ReservedPropertyId)?;
            crate::property::ensure_persistable(value)
                .map_err(VertexPropertyStoreError::InvalidValue)?;
        }
        let keyed: Vec<(VertexPropertyKey, Value)> = assignments
            .iter()
            .map(|(vertex_id, property_id, value)| {
                (
                    VertexPropertyKey::new(*vertex_id, *property_id),
                    value.clone(),
                )
            })
            .collect();
        Ok(self.properties.insert_all(&keyed))
    }

    pub fn remove(&mut self, vertex_id: VertexId, property_id: PropertyId) -> Option<Value> {
        if property_id.raw() == 0 {
            return None;
        }
        self.properties
            .remove(VertexPropertyKey::new(vertex_id, property_id))
    }

    pub fn properties_for(&self, vertex_id: VertexId) -> Vec<(PropertyId, Value)> {
        let mut out = Vec::new();
        self.for_each_property_for(vertex_id, |pid, v| out.push((pid, v)));
        out
    }

    /// Visits `(property_id, value)` pairs for `vertex_id` in key order without building an
    /// intermediate [`Vec`].
    pub(crate) fn for_each_property_for<F>(&self, vertex_id: VertexId, f: F)
    where
        F: FnMut(PropertyId, Value),
    {
        self.properties.for_each_in_scope(
            VertexPropertyKey::new(vertex_id, PropertyId::from_raw(0)),
            f,
        );
    }

    /// Calls `f` with each property of each of `vertex_ids` (ascending and distinct), in key
    /// order, as [`Self::for_each_property_for`] would vertex by vertex, in one sweep of their
    /// span; `false`, having read nothing, when they are too sparse in it for a sweep to pay.
    /// Each lookup of its own descends the tree again.
    pub(crate) fn sweep_properties_of<F>(&self, vertex_ids: &[VertexId], mut f: F) -> bool
    where
        F: FnMut(VertexId, PropertyId, Value),
    {
        let (Some(&first), Some(&last)) = (vertex_ids.first(), vertex_ids.last()) else {
            return true;
        };
        if !self.sweep_pays(first, last, vertex_ids.len()) {
            return false;
        }
        let mut wanted = vertex_ids.iter().copied().peekable();
        self.properties.walk(
            RangeBound::Included(VertexPropertyKey::new(first, PropertyId::from_raw(0))),
            |key| {
                let vertex_id = key.vertex_id();
                if vertex_id > last {
                    return Visit::Stop;
                }
                while wanted.next_if(|&id| id < vertex_id).is_some() {}
                if wanted.peek() == Some(&vertex_id) {
                    Visit::Take
                } else {
                    Visit::Skip
                }
            },
            |key, value| f(key.vertex_id(), key.property_id, value),
        );
        true
    }

    /// Whether one sweep from `first` to `last` reads `count` vertices' properties for less than
    /// a lookup each would: the store is deep enough for a lookup to cost, and the vertices are
    /// dense enough in the span. In a store of a few hundred entries a lookup descends a level or
    /// two, and reading ahead cost more than it saved (`expand_hub_return_dst_1k_only`).
    pub(crate) fn sweep_pays(&self, first: VertexId, last: VertexId, count: usize) -> bool {
        let span = u64::from(u32::from(last).saturating_sub(u32::from(first))) + 1;
        self.deep_enough_to_sweep() && span <= SWEEP_SPAN_PER_VERTEX.saturating_mul(count as u64)
    }

    /// Whether the store is deep enough for a sweep to beat a lookup a vertex at all.
    pub(crate) fn deep_enough_to_sweep(&self) -> bool {
        self.properties.entry_count() >= SWEEP_MIN_ENTRIES
    }

    /// Returns up to `max_entries` properties after `after` in stable key order.
    pub(crate) fn scan_properties_batch(
        &self,
        after: Option<VertexPropertyKey>,
        max_entries: u32,
    ) -> Vec<(VertexPropertyKey, Value)> {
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

    /// The tree's memory and the bodies' arena memory.
    pub fn into_memories(self) -> (M, M) {
        self.properties.into_memories()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gleaph_gql_ic::{Principal, PrincipalValue};
    use ic_stable_structures::VectorMemory;
    use leaph_gql::value::types::Decimal;

    fn store() -> VertexPropertyStore<VectorMemory> {
        VertexPropertyStore::init(VectorMemory::default(), VectorMemory::default())
    }

    fn roundtrip_stored_value(value: Value) {
        let stored = StoredPropertyValue::V1(value);
        let bytes = stored.clone().into_bytes();
        assert_eq!(
            bytes.first(),
            Some(&LAYOUT_VERSION_V1),
            "stored property values must carry the v1 layout-version prefix"
        );
        assert_eq!(
            StoredPropertyValue::from_bytes(Cow::Owned(bytes)),
            stored,
            "v1 wire bytes must round-trip"
        );
    }

    #[test]
    fn roundtrips_representative_values_with_version_prefix() {
        let ic_extension: Value =
            PrincipalValue(Principal::from_text("aaaaa-aa").expect("management id")).into();
        let values = vec![
            Value::Null,
            Value::Int64(-42),
            Value::Int128(i128::MIN),
            Value::Float64(2.5),
            Value::Text("Alice".into()),
            Value::Bytes(vec![0x00, 0xFF]),
            Value::List(vec![Value::Null, Value::Int64(7)]),
            Value::Record(vec![("age".to_string(), Value::Int64(42))]),
            Value::Decimal(Decimal::from_i64(1234)),
            ic_extension,
        ];
        for value in values {
            roundtrip_stored_value(value);
        }
    }

    #[test]
    #[should_panic(expected = "missing layout version byte")]
    fn empty_stored_value_payload_is_rejected() {
        StoredPropertyValue::from_bytes(Cow::Borrowed(&[]));
    }

    #[test]
    #[should_panic(expected = "unknown stored property value layout version")]
    fn stored_value_rejects_unknown_layout_version_2() {
        let mut bytes = StoredPropertyValue::V1(Value::Null).into_bytes();
        bytes[0] = 0x02;
        StoredPropertyValue::from_bytes(Cow::Owned(bytes));
    }

    #[test]
    #[should_panic(expected = "unknown stored property value layout version")]
    fn stored_value_rejects_unknown_layout_version_255() {
        let mut bytes = StoredPropertyValue::V1(Value::Null).into_bytes();
        bytes[0] = 0xFF;
        StoredPropertyValue::from_bytes(Cow::Owned(bytes));
    }

    #[test]
    #[should_panic(expected = "Value bytes must decode")]
    fn truncated_stored_value_v1_payload_is_rejected() {
        let bytes = StoredPropertyValue::V1(Value::Text("Alice".into())).into_bytes();
        StoredPropertyValue::from_bytes(Cow::Owned(bytes[..1].to_vec()));
    }

    #[test]
    fn set_get_and_replace_vertex_property() {
        let mut store = store();
        let vid = VertexId::from(7);
        let name = PropertyId::from_raw(1);

        assert_eq!(store.get(vid, name), None);
        assert_eq!(
            store.set(vid, name, Value::Text("Alice".into())).unwrap(),
            None
        );
        assert_eq!(store.get(vid, name), Some(Value::Text("Alice".into())));
        assert_eq!(
            store.set(vid, name, Value::Text("Bob".into())).unwrap(),
            Some(Value::Text("Alice".into()))
        );
        assert_eq!(store.get(vid, name), Some(Value::Text("Bob".into())));
    }

    #[test]
    fn remove_vertex_property() {
        let mut store = store();
        let vid = VertexId::from(7);
        let name = PropertyId::from_raw(1);

        store.set(vid, name, Value::Text("Alice".into())).unwrap();

        assert_eq!(store.remove(vid, name), Some(Value::Text("Alice".into())));
        assert_eq!(store.remove(vid, name), None);
        assert_eq!(store.get(vid, name), None);
    }

    #[test]
    fn properties_for_returns_only_one_vertex() {
        let mut store = store();
        let alice = VertexId::from(7);
        let bob = VertexId::from(8);
        let name = PropertyId::from_raw(1);
        let age = PropertyId::from_raw(2);

        store
            .set(alice, age, Value::Int64(42))
            .expect("set alice age");
        store
            .set(alice, name, Value::Text("Alice".into()))
            .expect("set alice name");
        store
            .set(bob, name, Value::Text("Bob".into()))
            .expect("set bob name");

        assert_eq!(
            store.properties_for(alice),
            vec![(name, Value::Text("Alice".into())), (age, Value::Int64(42)),]
        );
    }

    #[test]
    fn properties_for_handles_max_vertex_id() {
        let mut store = store();
        let max = VertexId::from(u32::MAX);
        let name = PropertyId::from_raw(1);

        store
            .set(max, name, Value::Text("Last".into()))
            .expect("set max vertex property");

        assert_eq!(
            store.properties_for(max),
            vec![(name, Value::Text("Last".into()))]
        );
    }

    #[test]
    fn persists_across_reopen() {
        let mut store = store();
        let vid = VertexId::from(7);
        let name = PropertyId::from_raw(1);

        store.set(vid, name, Value::Text("Alice".into())).unwrap();
        let (memory, bodies) = store.into_memories();

        let reopened = VertexPropertyStore::init(memory, bodies);

        assert_eq!(reopened.get(vid, name), Some(Value::Text("Alice".into())));
    }

    #[test]
    fn persists_principal_value_across_reopen() {
        let mut store = store();
        let vid = VertexId::from(7);
        let prop = PropertyId::from_raw(1);
        let p = Principal::from_text("aaaaa-aa").expect("management id");
        let value: Value = PrincipalValue(p).into();

        store.set(vid, prop, value.clone()).unwrap();
        let (memory, bodies) = store.into_memories();
        let reopened = VertexPropertyStore::init(memory, bodies);

        assert_eq!(reopened.get(vid, prop), Some(value));
    }

    #[test]
    fn prepared_property_vertex_change_cancels_and_uses_latest_previous() {
        let memory = VectorMemory::default();
        let bodies = VectorMemory::default();
        let mut store = VertexPropertyStore::init(memory.clone(), bodies.clone());
        let snapshot = || (memory.borrow().clone(), bodies.borrow().clone());
        let vertex = VertexId::from(7);
        let property = PropertyId::from_raw(1);
        let key = VertexPropertyKey::new(vertex, property);
        let guard = VertexId::from(8);
        store.set(guard, property, Value::Int64(99)).unwrap();
        let mut previous = None;
        for next in [
            Some(Value::Null),
            Some(Value::Text("old body".repeat(1024))),
            Some(Value::Int64(55)),
            None,
            None,
        ] {
            let before = snapshot();
            let prepared = store.prepare_change(key, next.as_ref()).unwrap();
            assert_eq!(prepared.previous(), previous.as_ref());
            assert_eq!(snapshot(), before, "preparation must not write or grow");
            drop(prepared);
            assert_eq!(snapshot(), before, "cancellation is not rollback");
            assert_eq!(store.get(vertex, property), previous);
            let prepared = store.prepare_change(key, next.as_ref()).unwrap();
            assert_eq!(prepared.commit(), previous);
            if previous.is_none() && next.is_none() {
                assert_eq!(snapshot(), before, "absent REMOVE is write-free");
            }
            assert_eq!(store.get(vertex, property), next);
            assert_eq!(store.get(guard, property), Some(Value::Int64(99)));
            previous = next;
        }
        let before = snapshot();
        let reserved = VertexPropertyKey::new(vertex, PropertyId::default());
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
            store.set(VertexId::from(7), PropertyId::default(), Value::Null),
            Err(VertexPropertyStoreError::ReservedPropertyId(id)) if id.raw() == 0
        ));
        assert_eq!(store.get(VertexId::from(7), PropertyId::default()), None);
    }
}
