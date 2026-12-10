//! Edge property equality posting key (ADR 0009).
//!
//! Lexicographic order: `(physical_index_id, property_id, value, label_id, shard_id,
//! owner_vertex_id, target, slot_index)`.

use gleaph_graph_kernel::federation::ShardId;
use gleaph_graph_kernel::index::{EdgePostingHit, PhysicalIndexId};
use ic_stable_structures::Storable;
use ic_stable_structures::storable::Bound;
use std::borrow::Cow;
use std::cmp::Ordering;

const EDGE_POSTING_KEY_MAGIC: u8 = 4;

/// Global edge equality posting key on graph-index.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EdgePostingKey {
    /// Physical index namespace the posting belongs to.
    pub physical_index_id: PhysicalIndexId,
    /// Indexed edge property.
    pub property_id: u32,
    /// Order-preserving encoded property value, at most `MAX_INDEX_VALUE_KEY_BYTES` long.
    pub value: Vec<u8>,
    /// Edge label in LARA wire form: the catalog id, with the MSB set for a directed edge.
    pub label_id: u16,
    /// Shard that owns the edge.
    pub shard_id: ShardId,
    /// Shard-local id of the vertex whose adjacency stores the edge.
    pub owner_vertex_id: u32,
    /// The edge's other end as a raw `VertexRef`.
    pub target: u32,
    /// Slot of the edge in its owner's adjacency; changes when compaction moves the edge.
    pub slot_index: u32,
}

impl PartialOrd for EdgePostingKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for EdgePostingKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.physical_index_id
            .cmp(&other.physical_index_id)
            .then_with(|| self.property_id.cmp(&other.property_id))
            .then_with(|| self.value.cmp(&other.value))
            .then_with(|| self.label_id.cmp(&other.label_id))
            .then_with(|| self.shard_id.cmp(&other.shard_id))
            .then_with(|| self.owner_vertex_id.cmp(&other.owner_vertex_id))
            .then_with(|| self.target.cmp(&other.target))
            .then_with(|| self.slot_index.cmp(&other.slot_index))
    }
}

impl Storable for EdgePostingKey {
    const BOUND: Bound = Bound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.encode())
    }

    fn into_bytes(self) -> Vec<u8> {
        self.encode()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Self::decode(bytes.as_ref()).expect("EdgePostingKey decode")
    }
}

impl EdgePostingKey {
    /// The posting of `edge` under `(physical_index_id, property_id, value)`.
    #[must_use]
    pub fn of_hit(
        physical_index_id: PhysicalIndexId,
        property_id: u32,
        value: Vec<u8>,
        edge: EdgePostingHit,
    ) -> Self {
        Self {
            physical_index_id,
            property_id,
            value,
            label_id: edge.label_id,
            shard_id: edge.shard_id,
            owner_vertex_id: edge.owner_vertex_id,
            target: edge.target,
            slot_index: edge.slot_index,
        }
    }

    /// Length of [`Self::encode`]'s output.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        1 + 8 + 4 + 4 + self.value.len() + 2 + 4 + 4 + 4 + 4
    }

    /// Encodes the key as its magic byte followed by the fields in order, little-endian, with the
    /// value length-prefixed. Panics if the value is longer than `u32::MAX` bytes.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.encoded_len());
        out.push(EDGE_POSTING_KEY_MAGIC);
        out.extend_from_slice(&self.physical_index_id.to_le_bytes());
        out.extend_from_slice(&self.property_id.to_le_bytes());
        let len_u32: u32 = self
            .value
            .len()
            .try_into()
            .expect("value length must fit u32");
        out.extend_from_slice(&len_u32.to_le_bytes());
        out.extend_from_slice(&self.value);
        out.extend_from_slice(&self.label_id.to_le_bytes());
        out.extend_from_slice(&self.shard_id.to_le_bytes());
        out.extend_from_slice(&self.owner_vertex_id.to_le_bytes());
        out.extend_from_slice(&self.target.to_le_bytes());
        out.extend_from_slice(&self.slot_index.to_le_bytes());
        out
    }

    /// Inverse of [`Self::encode`]; `None` when the magic byte is wrong, the input is truncated or
    /// a physical index id is zero. Trailing bytes are ignored.
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.first().copied()? != EDGE_POSTING_KEY_MAGIC {
            return None;
        }
        let physical_index_id = PhysicalIndexId::from_le_bytes(bytes.get(1..9)?.try_into().ok()?)?;
        let property_id = u32::from_le_bytes(bytes.get(9..13)?.try_into().ok()?);
        let vlen = u32::from_le_bytes(bytes.get(13..17)?.try_into().ok()?);
        let usize_len = usize::try_from(vlen).ok()?;
        let val_start = 17usize;
        let val_end = val_start.checked_add(usize_len)?;
        let value = bytes.get(val_start..val_end)?.to_vec();
        let label_off = val_end;
        let label_id = u16::from_le_bytes(bytes.get(label_off..label_off + 2)?.try_into().ok()?);
        let shard_off = label_off + 2;
        let shard_id =
            ShardId::from_le_bytes(bytes.get(shard_off..shard_off + 4)?.try_into().ok()?);
        let owner_off = shard_off + 4;
        let owner_vertex_id =
            u32::from_le_bytes(bytes.get(owner_off..owner_off + 4)?.try_into().ok()?);
        let target_off = owner_off + 4;
        let target = u32::from_le_bytes(bytes.get(target_off..target_off + 4)?.try_into().ok()?);
        let slot_off = target_off + 4;
        let slot_index = u32::from_le_bytes(bytes.get(slot_off..slot_off + 4)?.try_into().ok()?);
        Some(Self {
            physical_index_id,
            property_id,
            value,
            label_id,
            shard_id,
            owner_vertex_id,
            target,
            slot_index,
        })
    }

    /// Smallest key with prefix `(physical_index_id, property_id, value)`, over every label.
    #[must_use]
    pub fn prefix_lower(
        physical_index_id: PhysicalIndexId,
        property_id: u32,
        value: &[u8],
    ) -> Self {
        Self {
            physical_index_id,
            property_id,
            value: value.to_vec(),
            label_id: 0,
            shard_id: ShardId::new(0),
            owner_vertex_id: 0,
            target: 0,
            slot_index: 0,
        }
    }

    /// Largest key with prefix `(physical_index_id, property_id, value)`, over every label.
    #[must_use]
    pub fn prefix_upper(
        physical_index_id: PhysicalIndexId,
        property_id: u32,
        value: &[u8],
    ) -> Self {
        Self {
            physical_index_id,
            property_id,
            value: value.to_vec(),
            label_id: u16::MAX,
            shard_id: ShardId::new(u32::MAX),
            owner_vertex_id: u32::MAX,
            target: u32::MAX,
            slot_index: u32::MAX,
        }
    }

    /// Smallest key with prefix `(physical_index_id, property_id, value, label_id)`; `label_id` is
    /// the wire-form label.
    #[must_use]
    pub fn prefix_lower_labeled(
        physical_index_id: PhysicalIndexId,
        property_id: u32,
        value: &[u8],
        label_id: u16,
    ) -> Self {
        Self {
            physical_index_id,
            property_id,
            value: value.to_vec(),
            label_id,
            shard_id: ShardId::new(0),
            owner_vertex_id: 0,
            target: 0,
            slot_index: 0,
        }
    }

    /// Largest key with prefix `(physical_index_id, property_id, value, label_id)`; `label_id` is
    /// the wire-form label.
    #[must_use]
    pub fn prefix_upper_labeled(
        physical_index_id: PhysicalIndexId,
        property_id: u32,
        value: &[u8],
        label_id: u16,
    ) -> Self {
        Self {
            physical_index_id,
            property_id,
            value: value.to_vec(),
            label_id,
            shard_id: ShardId::new(u32::MAX),
            owner_vertex_id: u32::MAX,
            target: u32::MAX,
            slot_index: u32::MAX,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edge_posting_key_roundtrip() {
        let k = EdgePostingKey {
            physical_index_id: PhysicalIndexId::new(11).unwrap(),
            property_id: 9,
            value: vec![4, 5],
            label_id: 7,
            shard_id: ShardId::new(2),
            owner_vertex_id: 11,
            target: 12,
            slot_index: 3,
        };
        let bytes = k.encode();
        assert_eq!(EdgePostingKey::decode(&bytes).unwrap(), k);
    }

    #[test]
    fn edge_posting_key_orders_label_before_shard() {
        let a = EdgePostingKey {
            physical_index_id: PhysicalIndexId::new(1).unwrap(),
            property_id: 1,
            value: vec![1],
            label_id: 1,
            shard_id: ShardId::new(99),
            owner_vertex_id: 0,
            target: 0,
            slot_index: 0,
        };
        let b = EdgePostingKey {
            physical_index_id: PhysicalIndexId::new(1).unwrap(),
            property_id: 1,
            value: vec![1],
            label_id: 2,
            shard_id: ShardId::new(0),
            owner_vertex_id: 0,
            target: 0,
            slot_index: 0,
        };
        assert!(a < b);
    }

    #[test]
    fn edge_posting_key_orders_physical_namespace_first() {
        let lower =
            EdgePostingKey::prefix_lower(PhysicalIndexId::new(1).unwrap(), u32::MAX, &[255]);
        let higher = EdgePostingKey::prefix_lower(PhysicalIndexId::new(2).unwrap(), 0, &[]);
        assert!(lower < higher);
    }

    #[test]
    fn edge_posting_key_rejects_reserved_zero_namespace() {
        let key = EdgePostingKey::prefix_lower(PhysicalIndexId::new(1).unwrap(), 7, b"v");
        let mut bytes = key.encode();
        bytes[1..9].copy_from_slice(&0u64.to_le_bytes());
        assert_eq!(EdgePostingKey::decode(&bytes), None);
    }
}
