//! How the index canister's posting keys split into a list and a member, for
//! [`PostingLists`](gleaph_posting_lists::PostingLists).
//!
//! A vertex posting lists under `(physical index, property, value)` and an edge posting under the
//! same with its label too; a label posting lists under its label. The member is what follows the
//! list in the key: a vertex or label posting's `shard << 32 | vertex`, an edge posting's
//! `shard << 64 | owner << 32 | slot`.

use crate::edge_key::EdgePostingKey;
use crate::key::PostingKey;
use crate::label_key::LabelPostingKey;
use gleaph_graph_kernel::bytes::{bytes_cmp, bytes_eq};
use gleaph_graph_kernel::federation::ShardId;
use gleaph_graph_kernel::index::PhysicalIndexId;
use gleaph_posting_lists::ListKey;
use std::cmp::Ordering;

#[inline(always)]
fn le(bytes: &[u8]) -> u64 {
    let mut word = [0; 8];
    word[..bytes.len()].copy_from_slice(bytes);
    u64::from_le_bytes(word)
}

/// The byte layout both value-bearing keys share: a magic byte, the physical index id (`u64`), the
/// property id and the value length (`u32`), the value, then fixed little-endian fields.
mod valued {
    use super::le;
    use std::cmp::Ordering;

    pub(super) const HEAD: usize = 17;

    #[inline(always)]
    pub(super) fn value_end(bytes: &[u8]) -> usize {
        HEAD + u32::from_le_bytes(bytes[13..17].try_into().expect("posting key: value length"))
            as usize
    }

    /// `fields` are the widths of the fixed fields after the value, in key order.
    #[inline(always)]
    pub(super) fn cmp(a: &[u8], b: &[u8], fields: &[usize]) -> Ordering {
        let (a_end, b_end) = (value_end(a), value_end(b));
        le(&a[1..9])
            .cmp(&le(&b[1..9]))
            .then_with(|| le(&a[9..13]).cmp(&le(&b[9..13])))
            .then_with(|| super::bytes_cmp(&a[HEAD..a_end], &b[HEAD..b_end]))
            .then_with(|| {
                let (mut a_at, mut b_at) = (a_end, b_end);
                for &width in fields {
                    let order = le(&a[a_at..a_at + width]).cmp(&le(&b[b_at..b_at + width]));
                    if order.is_ne() {
                        return order;
                    }
                    a_at += width;
                    b_at += width;
                }
                Ordering::Equal
            })
    }

    /// The head and the fields after the value, copied out, and the value in `bytes`' buffer.
    pub(super) fn take_value<const FIELDS: usize>(
        mut bytes: Vec<u8>,
    ) -> ([u8; HEAD], Vec<u8>, [u8; FIELDS]) {
        let end = value_end(&bytes);
        let mut head = [0; HEAD];
        head.copy_from_slice(&bytes[..HEAD]);
        let mut fields = [0; FIELDS];
        fields.copy_from_slice(&bytes[end..end + FIELDS]);
        bytes.truncate(end);
        bytes.drain(..HEAD);
        (head, bytes, fields)
    }
}

impl ListKey for PostingKey {
    type Member = u64;

    fn encode(&self) -> Vec<u8> {
        PostingKey::encode(self)
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        PostingKey::decode(bytes)
    }

    fn member(&self) -> u64 {
        (u64::from(self.shard_id.raw()) << 32) | u64::from(self.vertex_id)
    }

    fn set_member(&mut self, member: u64) {
        self.shard_id = ShardId::new((member >> 32) as u32);
        self.vertex_id = member as u32;
    }

    fn same_list(&self, other: &Self) -> bool {
        self.physical_index_id == other.physical_index_id
            && self.property_id == other.property_id
            && bytes_eq(&self.value, &other.value)
    }

    #[inline(always)]
    fn tail_len(bytes: &[u8]) -> usize {
        valued::value_end(bytes) + 8
    }

    #[inline(always)]
    fn cmp_encoded(a: &[u8], b: &[u8]) -> Ordering {
        valued::cmp(a, b, &[4, 4])
    }

    #[inline(always)]
    fn list_len(key: &[u8]) -> usize {
        key.len() - 8
    }

    #[inline(always)]
    fn member_encoded(key: &[u8]) -> u64 {
        let fields = &key[key.len() - 8..];
        (le(&fields[..4]) << 32) | le(&fields[4..8])
    }

    fn set_member_encoded(key: &mut [u8], member: u64) {
        let at = key.len() - 8;
        key[at..at + 4].copy_from_slice(&((member >> 32) as u32).to_le_bytes());
        key[at + 4..].copy_from_slice(&(member as u32).to_le_bytes());
    }

    fn decode_owned(bytes: Vec<u8>) -> Self {
        let (head, value, fields) = valued::take_value::<8>(bytes);
        Self {
            physical_index_id: PhysicalIndexId::new(le(&head[1..9]))
                .expect("posting key: physical index id"),
            property_id: le(&head[9..13]) as u32,
            value,
            shard_id: ShardId::new(le(&fields[..4]) as u32),
            vertex_id: le(&fields[4..8]) as u32,
        }
    }
}

impl ListKey for EdgePostingKey {
    type Member = u128;

    fn encode(&self) -> Vec<u8> {
        EdgePostingKey::encode(self)
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        EdgePostingKey::decode(bytes)
    }

    fn member(&self) -> u128 {
        (u128::from(self.shard_id.raw()) << 96)
            | (u128::from(self.owner_vertex_id) << 64)
            | (u128::from(self.target) << 32)
            | u128::from(self.slot_index)
    }

    fn set_member(&mut self, member: u128) {
        self.shard_id = ShardId::new((member >> 96) as u32);
        self.owner_vertex_id = (member >> 64) as u32;
        self.target = (member >> 32) as u32;
        self.slot_index = member as u32;
    }

    fn same_list(&self, other: &Self) -> bool {
        self.physical_index_id == other.physical_index_id
            && self.property_id == other.property_id
            && bytes_eq(&self.value, &other.value)
            && self.label_id == other.label_id
    }

    #[inline(always)]
    fn tail_len(bytes: &[u8]) -> usize {
        valued::value_end(bytes) + 18
    }

    #[inline(always)]
    fn cmp_encoded(a: &[u8], b: &[u8]) -> Ordering {
        valued::cmp(a, b, &[2, 4, 4, 4, 4])
    }

    /// Through the label, which names the list as the value does.
    #[inline(always)]
    fn list_len(key: &[u8]) -> usize {
        key.len() - 16
    }

    #[inline(always)]
    fn member_encoded(key: &[u8]) -> u128 {
        let fields = &key[key.len() - 16..];
        (u128::from(le(&fields[..4])) << 96)
            | (u128::from(le(&fields[4..8])) << 64)
            | (u128::from(le(&fields[8..12])) << 32)
            | u128::from(le(&fields[12..16]))
    }

    fn set_member_encoded(key: &mut [u8], member: u128) {
        let at = key.len() - 16;
        key[at..at + 4].copy_from_slice(&((member >> 96) as u32).to_le_bytes());
        key[at + 4..at + 8].copy_from_slice(&((member >> 64) as u32).to_le_bytes());
        key[at + 8..at + 12].copy_from_slice(&((member >> 32) as u32).to_le_bytes());
        key[at + 12..].copy_from_slice(&(member as u32).to_le_bytes());
    }

    fn decode_owned(bytes: Vec<u8>) -> Self {
        let (head, value, fields) = valued::take_value::<18>(bytes);
        Self {
            physical_index_id: PhysicalIndexId::new(le(&head[1..9]))
                .expect("edge posting key: physical index id"),
            property_id: le(&head[9..13]) as u32,
            value,
            label_id: le(&fields[..2]) as u16,
            shard_id: ShardId::new(le(&fields[2..6]) as u32),
            owner_vertex_id: le(&fields[6..10]) as u32,
            target: le(&fields[10..14]) as u32,
            slot_index: le(&fields[14..18]) as u32,
        }
    }
}

/// A label posting lists under its label: a magic byte, then the label, shard and vertex ids
/// (`u32` each).
impl ListKey for LabelPostingKey {
    type Member = u64;

    fn encode(&self) -> Vec<u8> {
        LabelPostingKey::encode(self)
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        LabelPostingKey::decode(bytes)
    }

    fn member(&self) -> u64 {
        (u64::from(self.shard_id.raw()) << 32) | u64::from(self.vertex_id)
    }

    fn set_member(&mut self, member: u64) {
        self.shard_id = ShardId::new((member >> 32) as u32);
        self.vertex_id = member as u32;
    }

    fn same_list(&self, other: &Self) -> bool {
        self.vertex_label_id == other.vertex_label_id
    }

    #[inline(always)]
    fn tail_len(_bytes: &[u8]) -> usize {
        13
    }

    #[inline(always)]
    fn cmp_encoded(a: &[u8], b: &[u8]) -> Ordering {
        le(&a[1..5])
            .cmp(&le(&b[1..5]))
            .then_with(|| le(&a[5..9]).cmp(&le(&b[5..9])))
            .then_with(|| le(&a[9..13]).cmp(&le(&b[9..13])))
    }

    #[inline(always)]
    fn list_len(_key: &[u8]) -> usize {
        5
    }

    #[inline(always)]
    fn member_encoded(key: &[u8]) -> u64 {
        (le(&key[5..9]) << 32) | le(&key[9..13])
    }

    fn set_member_encoded(key: &mut [u8], member: u64) {
        key[5..9].copy_from_slice(&((member >> 32) as u32).to_le_bytes());
        key[9..13].copy_from_slice(&(member as u32).to_le_bytes());
    }

    fn decode_owned(bytes: Vec<u8>) -> Self {
        LabelPostingKey::decode(&bytes).expect("label posting key decode")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gleaph_posting_lists::testing::{encoded_order_matches, lists_answer_like_a_set};

    const VALUES: [&[u8]; 4] = [b"", b"a", b"ab", b"b"];

    fn vertex_key(next: &mut dyn FnMut() -> u64) -> PostingKey {
        PostingKey {
            physical_index_id: PhysicalIndexId::new(1 + next() % 2).unwrap(),
            property_id: 7,
            value: VALUES[(next() % 4) as usize].to_vec(),
            shard_id: ShardId::new((next() % 3) as u32),
            vertex_id: (next() % 600) as u32,
        }
    }

    fn edge_key(next: &mut dyn FnMut() -> u64) -> EdgePostingKey {
        EdgePostingKey {
            physical_index_id: PhysicalIndexId::new(1 + next() % 2).unwrap(),
            property_id: 7,
            value: VALUES[(next() % 4) as usize].to_vec(),
            label_id: (next() % 3) as u16,
            shard_id: ShardId::new((next() % 3) as u32),
            owner_vertex_id: (next() % 200) as u32,
            // Mostly slot 0, with the occasional far slot so gaps span every member field.
            target: 0,
            slot_index: if next() % 8 == 0 {
                u32::MAX - (next() % 3) as u32
            } else {
                (next() % 3) as u32
            },
        }
    }

    fn label_key(next: &mut dyn FnMut() -> u64) -> LabelPostingKey {
        LabelPostingKey {
            // Labels either side of a byte boundary, so a little-endian byte order would show.
            vertex_label_id: [1, 2, 255, 256, 257][(next() % 5) as usize],
            shard_id: ShardId::new((next() % 3) as u32),
            vertex_id: (next() % 600) as u32,
        }
    }

    /// Values mostly held once, some long enough that a chunk fills its bytes before its
    /// postings.
    fn unique_value_key(next: &mut dyn FnMut() -> u64) -> PostingKey {
        let n = next() % 3000;
        PostingKey {
            physical_index_id: PhysicalIndexId::new(1).unwrap(),
            property_id: 7,
            value: if n % 50 == 0 {
                format!("{n:0>300}").into_bytes()
            } else {
                format!("name-{n}").into_bytes()
            },
            shard_id: ShardId::new((next() % 2) as u32),
            vertex_id: (next() % 4) as u32,
        }
    }

    #[test]
    fn encoded_order_matches_key_order() {
        encoded_order_matches(vertex_key);
        encoded_order_matches(unique_value_key);
        encoded_order_matches(edge_key);
        encoded_order_matches(label_key);
    }

    #[test]
    fn vertex_lists_answer_like_a_set_of_posting_keys() {
        lists_answer_like_a_set(vertex_key, |key| key.vertex_id % 2 == 1);
    }

    #[test]
    fn label_lists_answer_like_a_set_of_posting_keys() {
        lists_answer_like_a_set(label_key, |key| key.vertex_id % 2 == 1);
    }

    #[test]
    fn unique_value_lists_answer_like_a_set_of_posting_keys() {
        lists_answer_like_a_set(unique_value_key, |key| key.vertex_id % 2 == 1);
    }

    #[test]
    fn edge_lists_answer_like_a_set_of_posting_keys() {
        lists_answer_like_a_set(edge_key, |key| key.owner_vertex_id % 2 == 1);
    }
}
