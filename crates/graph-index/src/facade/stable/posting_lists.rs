//! Postings stored as runs of consecutive postings, packed by list.
//!
//! A posting key per posting in a stable B-tree costs a node slot each: about 200 bytes of stable
//! memory for a 30-byte key, since nodes are fixed 1 KiB pages left about half full. Here up to
//! [`CHUNK_POSTINGS`] consecutive postings share one key of a stable B-tree, a *chunk*: its last
//! posting's key bytes followed by the postings before it walking back. A posting of the same
//! list (a vertex posting's `(physical index, property, value)`, an edge posting's with its label
//! too, a label posting's label) as the one after it is its member's gap, a member being what
//! follows the list in the key: a vertex or label posting's `shard << 32 | vertex`, an edge
//! posting's `shard << 64 | owner << 32 | slot`. One of another list is its key, front-coded
//! against the key after it. So a dense list costs a byte or two a posting, and a value held once,
//! as an index on a unique property holds every value, costs its key's differing tail rather than
//! a B-tree entry.
//!
//! The chunk lives in the key, not in a value, so the tree reads no value per entry and a lone
//! posting costs what its plain key did. A chunk orders and compares by its last posting alone: the
//! chunk that holds a posting is the first one ending at or after it, one forward step like the
//! plain set's, and chunks are disjoint and ordered, so walking them yields every posting in key
//! order. The set offers the `BTreeSet` operations its callers use with the same results.
//!
//! Only lone postings, a list's only posting, share a chunk with other lists: a list of two or
//! more keeps chunks of its own, so reading or growing it never walks or rewrites another list's
//! postings. A chunk of lone postings stays within `MIXED_BYTES`, since finding one walks it.

use super::Sweep;
use crate::edge_key::EdgePostingKey;
use crate::key::PostingKey;
use crate::label_key::LabelPostingKey;
use gleaph_graph_kernel::bytes::{bytes_cmp, bytes_eq, shared_prefix};
use gleaph_graph_kernel::federation::ShardId;
use gleaph_graph_kernel::index::PhysicalIndexId;
use ic_stable_structures::storable::Bound as StorableBound;
use ic_stable_structures::{BTreeMap, Memory, Storable};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt::Debug;
use std::marker::PhantomData;
use std::ops::{Bound, RangeBounds, Sub, SubAssign};

/// Postings a chunk holds at most.
const CHUNK_POSTINGS: usize = 128;

/// Bytes of a chunk's entries, after its last posting's key, that a chunk of more than one posting
/// stays within: a run of unique values' keys, front-coded against each other, stays a few
/// hundred bytes, and a B-tree node saves every key it holds.
const CHUNK_BYTES: usize = 768;

/// Bytes of entries a chunk of lone postings stays within: reading one of them walks the chunk
/// back to it, so these chunks stay shorter.
const MIXED_BYTES: usize = 192;

/// Chunk changes a sweep holds before applying them and reopening its scan; small under test so
/// the model test reopens often.
const SWEEP_BATCH: usize = if cfg!(test) { 4 } else { 256 };

/// A posting key that splits into the list it belongs to and its member within that list, the
/// member ordering as the key does within the list.
pub(crate) trait ListKey: Clone + Ord + Debug {
    type Member: Member;

    fn encode(&self) -> Vec<u8>;
    fn decode(bytes: &[u8]) -> Option<Self>;
    fn member(&self) -> Self::Member;
    /// Makes this the key of `member` in its list.
    fn set_member(&mut self, member: Self::Member);
    fn same_list(&self, other: &Self) -> bool;

    /// Bytes of the encoded key at the front of `bytes`.
    fn tail_len(bytes: &[u8]) -> usize;
    /// Orders two encoded keys as `Ord` orders the keys, reading their fields in place.
    fn cmp_encoded(a: &[u8], b: &[u8]) -> Ordering;
    /// Bytes at the front of an encoded key that name its list.
    fn list_len(key: &[u8]) -> usize;
    /// The member an encoded key names.
    fn member_encoded(key: &[u8]) -> Self::Member;
    /// Makes an encoded key name `member` instead.
    fn set_member_encoded(key: &mut [u8], member: Self::Member);
    /// The key at the front of `bytes`, reusing their buffer where it can.
    fn decode_owned(bytes: Vec<u8>) -> Self;
}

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

/// A list member: an unsigned integer whose gaps pack as varints. A chunk entry's first varint
/// carries a tag in its low bit, `0` for a gap in the same list, so a gap's first varint is
/// shifted left one bit; [`read_tag`] reads that varint and the tag.
pub(crate) trait Member: Copy + Ord + Debug + Sub<Output = Self> + SubAssign {
    /// Reads an entry: `Ok` with a gap and the bytes it took, or `Err` with the shared prefix
    /// length of a new list's key and the bytes its tag took.
    #[inline(always)]
    fn read_entry(bytes: &[u8]) -> Result<(Self, usize), (usize, usize)> {
        let (first, new_list, used) = read_tag(bytes);
        if new_list {
            return Err((first as usize, used));
        }
        let (gap, rest) = Self::read_gap(first, &bytes[used..]);
        Ok((gap, used + rest))
    }

    fn write_gap(self, out: &mut Vec<u8>);
    /// The gap whose first varint, untagged, is `first`, its other varints in `rest`; and the
    /// bytes of `rest` it took.
    fn read_gap(first: u128, rest: &[u8]) -> (Self, usize);
}

macro_rules! varint {
    ($write:ident, $read:ident, $ty:ty) => {
        fn $write(out: &mut Vec<u8>, mut value: $ty) {
            while value >= 0x80 {
                out.push((value as u8) | 0x80);
                value >>= 7;
            }
            out.push(value as u8);
        }

        fn $read(bytes: &[u8]) -> ($ty, usize) {
            let mut value: $ty = 0;
            for (index, &byte) in bytes
                .iter()
                .enumerate()
                .take(<$ty>::BITS.div_ceil(7) as usize)
            {
                value |= <$ty>::from(byte & 0x7F) << (7 * index);
                if byte & 0x80 == 0 {
                    return (value, index + 1);
                }
            }
            panic!("posting chunk: corrupt varint");
        }
    };
}

varint!(write_u64, read_u64, u64);
varint!(write_u128, read_u128, u128);

/// An entry's first varint: its value without the tag, whether the tag marks a new list, and its
/// length.
fn read_tag(bytes: &[u8]) -> (u128, bool, usize) {
    // Nearly every tag fits one byte; wasm32 makes `u128` arithmetic dear.
    if let Some(&byte) = bytes.first()
        && byte < 0x80
    {
        return (u128::from(byte >> 1), byte & 1 == 1, 1);
    }
    let (value, used) = read_u128(bytes);
    (value >> 1, value & 1 == 1, used)
}

impl Member for u64 {
    #[inline(always)]
    fn read_entry(bytes: &[u8]) -> Result<(Self, usize), (usize, usize)> {
        // A gap below 64 is one byte: the common step in a dense list.
        let byte = bytes[0];
        if byte < 0x80 {
            return if byte & 1 == 0 {
                Ok((u64::from(byte >> 1), 1))
            } else {
                Err((usize::from(byte >> 1), 1))
            };
        }
        if bytes.len() >= 9 && bytes[..9].iter().any(|&b| b < 0x80) {
            let (value, used) = read_u64(bytes);
            return if value & 1 == 0 {
                Ok((value >> 1, used))
            } else {
                Err(((value >> 1) as usize, used))
            };
        }
        let (first, new_list, used) = read_tag(bytes);
        if new_list {
            Err((first as usize, used))
        } else {
            Ok((first as u64, used))
        }
    }

    fn write_gap(self, out: &mut Vec<u8>) {
        write_u128(out, u128::from(self) << 1);
    }

    fn read_gap(first: u128, _rest: &[u8]) -> (Self, usize) {
        (first as u64, 0)
    }
}

/// An edge member's low 32 bits are its slot, which restarts as the target above it steps: the
/// gap to the next owner's slot 0 is `2^32 - slot`, five varint bytes. So a gap packs as its part
/// above the low 32 bits, rounded to nearest, and the signed rest, zigzagged: two bytes for the
/// usual step to the next owner or slot.
impl Member for u128 {
    fn write_gap(self, out: &mut Vec<u8>) {
        let high = (self + (1 << 31)) >> 32;
        let low = (self as i128 - (high << 32) as i128) as i64;
        write_u128(out, high << 1);
        write_u64(out, ((low << 1) ^ (low >> 63)) as u64);
    }

    fn read_gap(first: u128, rest: &[u8]) -> (Self, usize) {
        let (zigzag, used) = read_u64(rest);
        let low = ((zigzag >> 1) as i64) ^ -((zigzag & 1) as i64);
        (((first << 32) as i128 + i128::from(low)) as u128, used)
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

/// One chunk, as the bytes it is stored as: its last posting's encoded key, the count of postings
/// before it (a varint), then those postings walking back from the last. A B-tree search decodes
/// every key it compares and saves every key of a node it changes, so a chunk is kept as those
/// bytes: loading it is one copy, saving it none, and comparing reads the last posting's fields
/// where they lie.
///
/// Walking back, a posting of the same list as the one after it is its member's gap (tag `0`); one
/// of an earlier list is its key against the key after it, front-coded (tag `1`): the shared prefix
/// length in the tag varint, then the rest's length and bytes. So a chunk holds a run of
/// consecutive postings whatever their lists: a dense list's members at a byte or two each, and
/// lists of one posting, such as a unique value's, side by side rather than a B-tree entry each.
#[derive(Clone, Debug)]
pub(crate) struct Chunk<K> {
    bytes: Vec<u8>,
    /// Bytes of the last posting's key.
    tail_len: usize,
    list: PhantomData<K>,
}

impl<K: ListKey> PartialEq for Chunk<K> {
    fn eq(&self, other: &Self) -> bool {
        bytes_eq(self.tail_bytes(), other.tail_bytes())
    }
}

impl<K: ListKey> Eq for Chunk<K> {}

impl<K: ListKey> PartialOrd for Chunk<K> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// By the last posting alone: a chunk is found by it, whatever postings precede it.
impl<K: ListKey> Ord for Chunk<K> {
    #[inline(always)]
    fn cmp(&self, other: &Self) -> Ordering {
        K::cmp_encoded(&self.bytes, &other.bytes)
    }
}

impl<K: ListKey> Storable for Chunk<K> {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(&self.bytes)
    }

    fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Self::from_vec(bytes.into_owned())
    }
}

/// The postings of one list within a chunk: any of its keys, encoded too, and its members
/// ascending.
#[derive(Clone, Debug)]
struct Run<K: ListKey> {
    key: K,
    bytes: Vec<u8>,
    members: Vec<K::Member>,
}

impl<K: ListKey> Run<K> {
    fn of(key: K, members: Vec<K::Member>) -> Self {
        let bytes = key.encode();
        Self {
            key,
            bytes,
            members,
        }
    }

    /// The encoded key of the run's `at`th member.
    fn posting_bytes(&self, at: usize) -> Vec<u8> {
        let mut bytes = self.bytes.clone();
        K::set_member_encoded(&mut bytes, self.members[at]);
        bytes
    }
}

/// Whether two encoded keys are of one list.
fn same_list_encoded<K: ListKey>(a: &[u8], b: &[u8]) -> bool {
    bytes_eq(&a[..K::list_len(a)], &b[..K::list_len(b)])
}

fn postings_of<K: ListKey>(runs: &[Run<K>]) -> usize {
    runs.iter().map(|run| run.members.len()).sum()
}

/// `runs` split before their `at`th posting.
fn split_runs<K: ListKey>(mut runs: Vec<Run<K>>, mut at: usize) -> (Vec<Run<K>>, Vec<Run<K>>) {
    let mut index = 0;
    while at >= runs[index].members.len() {
        at -= runs[index].members.len();
        index += 1;
    }
    let mut high = runs.split_off(index);
    if at > 0 {
        let rest = high[0].members.split_off(at);
        let (key, bytes) = (high[0].key.clone(), high[0].bytes.clone());
        runs.push(high.remove(0));
        high.insert(
            0,
            Run {
                key,
                bytes,
                members: rest,
            },
        );
    }
    (runs, high)
}

impl<K: ListKey> Chunk<K> {
    fn from_vec(bytes: Vec<u8>) -> Self {
        let tail_len = K::tail_len(&bytes);
        assert!(tail_len <= bytes.len(), "posting chunk: truncated key");
        Self {
            bytes,
            tail_len,
            list: PhantomData,
        }
    }

    /// The chunk a lookup for `key` compares against.
    fn probe(key: &K) -> Self {
        Self::from_vec(key.encode())
    }

    fn tail_bytes(&self) -> &[u8] {
        &self.bytes[..self.tail_len]
    }

    /// This chunk's last posting alone: what removing the chunk finds it by.
    fn tail_only(mut self) -> Self {
        self.bytes.truncate(self.tail_len);
        self
    }

    #[cfg(test)]
    fn tail(&self) -> K {
        K::decode(self.tail_bytes()).expect("posting chunk: tail decode")
    }

    /// The last posting, decoded from this chunk's own buffer.
    fn into_tail(self) -> K {
        K::decode_owned(self.bytes)
    }

    /// Postings before the last, and where their entries start.
    fn count_and_entries(&self) -> (usize, usize) {
        if self.bytes.len() == self.tail_len {
            return (0, self.tail_len);
        }
        let (count, used) = read_u64(&self.bytes[self.tail_len..]);
        (count as usize, self.tail_len + used)
    }

    /// Bytes after the last posting's key: what [`CHUNK_BYTES`] bounds.
    fn entry_bytes(&self) -> usize {
        self.bytes.len() - self.tail_len
    }

    /// Postings before the last.
    fn before_count(&self) -> usize {
        self.count_and_entries().0
    }

    /// Whether the chunk holds lists of one posting side by side: its first entry is a key, not
    /// a gap. A chunk of one posting is neither this nor a list's.
    fn is_mixed(&self) -> bool {
        let (count, start) = self.count_and_entries();
        count > 0 && read_tag(&self.bytes[start..]).1
    }

    /// The bytes of entries the chunk stays within.
    fn byte_cap(&self) -> usize {
        if self.is_mixed() {
            MIXED_BYTES
        } else {
            CHUNK_BYTES
        }
    }

    /// Whether the chunk is `key`'s list's alone (`key` encoded).
    fn is_list_of(&self, key: &[u8]) -> bool {
        !self.is_mixed() && same_list_encoded::<K>(self.tail_bytes(), key)
    }

    /// Calls `f` with each posting walking back from the last, as the encoded key of its list,
    /// its member, and whether it starts a new list walking back (the last posting does), until
    /// `f` returns `false`. The key names the run's first member walked, not the posting's.
    fn walk_back(&self, mut f: impl FnMut(&[u8], K::Member, bool) -> bool) {
        let mut key = self.tail_bytes().to_vec();
        let mut member = K::member_encoded(&key);
        if !f(&key, member, true) {
            return;
        }
        let (_, start) = self.count_and_entries();
        let entries = &self.bytes[start..];
        let mut at = 0;
        while at < entries.len() {
            let entry = K::Member::read_entry(&entries[at..]);
            let new_list = entry.is_err();
            match entry {
                Ok((gap, used)) => {
                    at += used;
                    member -= gap;
                }
                Err((shared, used)) => {
                    at += used;
                    let (len, used) = read_u64(&entries[at..]);
                    at += used;
                    let len = len as usize;
                    K::set_member_encoded(&mut key, member);
                    key.truncate(shared);
                    key.extend_from_slice(&entries[at..at + len]);
                    at += len;
                    member = K::member_encoded(&key);
                }
            }
            if !f(&key, member, new_list) {
                return;
            }
        }
    }

    /// The chunk's postings as runs of their lists, ascending.
    fn runs(&self) -> Vec<Run<K>> {
        self.runs_within(&Bound::Unbounded, &Bound::Unbounded).0
    }

    /// The chunk's runs, ascending, leaving out those of lists wholly outside the bounds (encoded
    /// keys): their keys are compared encoded, not decoded. And whether a run past `upper` was
    /// left out, so no later chunk is within.
    fn runs_within(&self, lower: &Bound<Vec<u8>>, upper: &Bound<Vec<u8>>) -> (Vec<Run<K>>, bool) {
        let mut runs: Vec<Run<K>> = Vec::new();
        let mut taking = true;
        let mut past_upper = false;
        self.walk_back(|key, member, new_list| {
            if new_list {
                if let Bound::Included(bound) | Bound::Excluded(bound) = lower
                    && !same_list_encoded::<K>(key, bound)
                    && K::cmp_encoded(key, bound) == Ordering::Less
                {
                    // Walking back, every later run is below the bound too.
                    return false;
                }
                taking = !matches!(upper, Bound::Included(bound) | Bound::Excluded(bound)
                    if !same_list_encoded::<K>(key, bound)
                        && K::cmp_encoded(key, bound) == Ordering::Greater);
                past_upper |= !taking;
                if taking {
                    runs.push(Run {
                        key: K::decode(key).expect("posting chunk: run key"),
                        bytes: key.to_vec(),
                        members: vec![member],
                    });
                }
            } else if taking {
                runs.last_mut()
                    .expect("a run before its gaps")
                    .members
                    .push(member);
            }
            true
        });
        runs.reverse();
        for run in &mut runs {
            run.members.reverse();
        }
        (runs, past_upper)
    }

    /// The runs of [`Self::runs_within`] for reading, taking the chunk: a chunk of one list
    /// decodes its members alone and its last key from its own buffer, as a list's chunk always
    /// did, and the runs keep no key bytes.
    fn into_runs_within(
        self,
        lower: &Bound<Vec<u8>>,
        upper: &Bound<Vec<u8>>,
    ) -> (Vec<Run<K>>, bool) {
        if self.is_mixed() {
            let (mut runs, past_upper) = self.runs_within(lower, upper);
            for run in &mut runs {
                run.bytes = Vec::new();
            }
            return (runs, past_upper);
        }
        let tail = self.tail_bytes();
        if let Bound::Included(bound) | Bound::Excluded(bound) = lower
            && !same_list_encoded::<K>(tail, bound)
            && K::cmp_encoded(tail, bound) == Ordering::Less
        {
            return (Vec::new(), false);
        }
        if let Bound::Included(bound) | Bound::Excluded(bound) = upper
            && !same_list_encoded::<K>(tail, bound)
            && K::cmp_encoded(tail, bound) == Ordering::Greater
        {
            return (Vec::new(), true);
        }
        let (count, start) = self.count_and_entries();
        let mut members = Vec::with_capacity(count + 1);
        let mut member = K::member_encoded(tail);
        members.push(member);
        let mut at = start;
        while at < self.bytes.len() {
            let (gap, used) =
                K::Member::read_entry(&self.bytes[at..]).expect("a list's chunk holds gaps alone");
            at += used;
            member -= gap;
            members.push(member);
        }
        members.reverse();
        (
            vec![Run {
                key: self.into_tail(),
                bytes: Vec::new(),
                members,
            }],
            false,
        )
    }

    fn holds(&self, wanted: &[u8]) -> bool {
        let wanted_member = K::member_encoded(wanted);
        if !self.is_mixed() {
            // One list's chunk: its members alone, walking back from the last.
            if !same_list_encoded::<K>(self.tail_bytes(), wanted) {
                return false;
            }
            let mut member = K::member_encoded(self.tail_bytes());
            let (_, mut at) = self.count_and_entries();
            loop {
                if member <= wanted_member {
                    return member == wanted_member;
                }
                if at >= self.bytes.len() {
                    return false;
                }
                let (gap, used) = K::Member::read_entry(&self.bytes[at..])
                    .expect("a list's chunk holds gaps alone");
                at += used;
                member -= gap;
            }
        }
        let mut found = false;
        // Whether the run walked is `wanted`'s list: its members then compare alone.
        let mut in_list = false;
        self.walk_back(|key, member, new_list| {
            if new_list {
                in_list = same_list_encoded::<K>(key, wanted);
                // A run of a list before `wanted`'s ends the search.
                if !in_list && K::cmp_encoded(key, wanted) == Ordering::Less {
                    return false;
                }
            }
            if !in_list {
                return true;
            }
            if member == wanted_member {
                found = true;
            }
            member > wanted_member
        });
        found
    }

    /// The chunk of `runs` (ascending, each non-empty, at least one).
    fn of(runs: &[Run<K>]) -> Self {
        let last = runs.last().expect("a chunk holds a posting");
        let mut bytes = last.posting_bytes(last.members.len() - 1);
        let tail_len = bytes.len();
        write_u64(&mut bytes, (postings_of(runs) - 1) as u64);
        for (index, run) in runs.iter().enumerate().rev() {
            if index + 1 < runs.len() {
                // Walking back into this run from the next one's first posting.
                let after = runs[index + 1].posting_bytes(0);
                let before = run.posting_bytes(run.members.len() - 1);
                push_front_coded(&mut bytes, &after, &before);
            }
            for pair in run.members.windows(2).rev() {
                (pair[1] - pair[0]).write_gap(&mut bytes);
            }
        }
        Self {
            bytes,
            tail_len,
            list: PhantomData,
        }
    }

    /// This chunk with `key`, which follows its last posting, appended: the entry of the old last
    /// posting goes in front of the others, which stay as they are.
    fn appended(&self, key: &K) -> Self {
        let (count, start) = self.count_and_entries();
        let mut bytes = key.encode();
        let tail_len = bytes.len();
        bytes.reserve(self.bytes.len() - self.tail_len + 16);
        write_u64(&mut bytes, count as u64 + 1);
        if K::list_len(self.tail_bytes()) == K::list_len(&bytes[..tail_len])
            && bytes_eq(
                &self.bytes[..K::list_len(self.tail_bytes())],
                &bytes[..K::list_len(self.tail_bytes())],
            )
        {
            (key.member() - K::member_encoded(self.tail_bytes())).write_gap(&mut bytes);
        } else {
            let after = bytes[..tail_len].to_vec();
            push_front_coded(&mut bytes, &after, self.tail_bytes());
        }
        bytes.extend_from_slice(&self.bytes[start..]);
        Self {
            bytes,
            tail_len,
            list: PhantomData,
        }
    }
}

/// The entry of the posting `before`, walking back from the one `after` it of another list.
fn push_front_coded(out: &mut Vec<u8>, after: &[u8], before: &[u8]) {
    let shared = shared_prefix(after, before);
    write_u128(out, ((shared as u128) << 1) | 1);
    write_u64(out, (before.len() - shared) as u64);
    out.extend_from_slice(&before[shared..]);
}

/// The chunks of `runs`, split in halves until each is within [`CHUNK_POSTINGS`] postings and,
/// holding more than one, [`CHUNK_BYTES`] bytes of entries.
fn pieces<K: ListKey>(runs: Vec<Run<K>>, out: &mut Vec<Chunk<K>>) {
    // A list of more than one posting takes chunks of its own: its postings then pack as gaps
    // alone, and changing it rewrites no other list. Lists of one posting share chunks.
    let mut lone: Vec<Run<K>> = Vec::new();
    for run in runs {
        if run.members.len() == 1 {
            lone.push(run);
            continue;
        }
        if !lone.is_empty() {
            halves(std::mem::take(&mut lone), MIXED_BYTES, out);
        }
        halves(vec![run], CHUNK_BYTES, out);
    }
    if !lone.is_empty() {
        halves(lone, MIXED_BYTES, out);
    }
}

/// The chunks of `runs`, halved until each is within [`CHUNK_POSTINGS`] and, holding more than
/// one posting, `cap` bytes of entries.
fn halves<K: ListKey>(runs: Vec<Run<K>>, cap: usize, out: &mut Vec<Chunk<K>>) {
    let total = postings_of(&runs);
    if total > CHUNK_POSTINGS {
        let (low, high) = split_runs(runs, total / 2);
        halves(low, cap, out);
        halves(high, cap, out);
        return;
    }
    let chunk = Chunk::of(&runs);
    if total > 1 && chunk.entry_bytes() > cap {
        let (low, high) = split_runs(runs, total / 2);
        halves(low, cap, out);
        halves(high, cap, out);
    } else {
        out.push(chunk);
    }
}

/// The posting of `member` in `like`'s list.
fn posting<K: ListKey>(like: &K, member: K::Member) -> K {
    let mut key = like.clone();
    key.set_member(member);
    key
}

/// The chunk bound a scan from `lower` starts at: the first posting at or after a bound lives in
/// the first chunk ending there or later.
fn chunk_lower<K: ListKey>(lower: &Bound<K>) -> Bound<Chunk<K>> {
    match lower {
        Bound::Unbounded => Bound::Unbounded,
        Bound::Included(key) | Bound::Excluded(key) => Bound::Included(Chunk::probe(key)),
    }
}

/// The span `[start, end)` of `run`'s members within the bounds, and whether the run reaches past
/// `upper`, so no later posting is within. A bound of another list cuts a run whole: before it,
/// or not at all.
fn run_span<K: ListKey>(run: &Run<K>, lower: &Bound<K>, upper: &Bound<K>) -> (usize, usize, bool) {
    let members = &run.members;
    let start = match lower {
        Bound::Included(bound) | Bound::Excluded(bound) if run.key.same_list(bound) => {
            let inclusive = matches!(lower, Bound::Included(_));
            members.partition_point(|&m| {
                if inclusive {
                    m < bound.member()
                } else {
                    m <= bound.member()
                }
            })
        }
        Bound::Included(bound) | Bound::Excluded(bound) if run.key < *bound => members.len(),
        _ => 0,
    };
    let (end, past_upper) = match upper {
        Bound::Included(bound) | Bound::Excluded(bound) if run.key.same_list(bound) => {
            let inclusive = matches!(upper, Bound::Included(_));
            let end = members.partition_point(|&m| {
                if inclusive {
                    m <= bound.member()
                } else {
                    m < bound.member()
                }
            });
            (end, end < members.len())
        }
        Bound::Included(bound) | Bound::Excluded(bound) if run.key > *bound => (0, true),
        _ => (members.len(), false),
    };
    (start.min(end), end, past_upper)
}

/// A posting set over chunks of consecutive postings.
pub(crate) struct PostingLists<K: ListKey, M: Memory> {
    chunks: BTreeMap<Chunk<K>, (), M>,
    /// The last chunk, ending every posting, as the last insert left it while nothing else has
    /// changed the tree: a later posting appends to it with no search.
    open: Option<Chunk<K>>,
}

impl<K: ListKey, M: Memory> PostingLists<K, M> {
    pub(crate) fn init(memory: M) -> Self {
        Self {
            chunks: BTreeMap::init(memory),
            open: None,
        }
    }

    /// The first chunk ending at or after `probe`'s key: the chunk the key belongs in, if any.
    fn chunk_of(&self, probe: &Chunk<K>) -> Option<Chunk<K>> {
        Some(
            self.chunks
                .range((Bound::Included(probe.clone()), Bound::Unbounded))
                .next()?
                .into_pair()
                .0,
        )
    }

    /// Replaces `old` with the chunks of `runs`: none when empty, halves past the limits.
    fn rewrite(&mut self, old: &Chunk<K>, runs: Vec<Run<K>>) {
        self.open = None;
        self.chunks.remove(old);
        if runs.is_empty() {
            return;
        }
        let mut out = Vec::new();
        pieces(runs, &mut out);
        for chunk in out {
            self.chunks.insert(chunk, ());
        }
    }

    /// Adds `key`; `false` when it was already present.
    pub(crate) fn insert(&mut self, key: K) -> bool {
        let probe = Chunk::probe(&key);
        if let Some(open) = self.open.take()
            && probe > open
        {
            // `key` follows every posting, the last chunk being `open`.
            return self.insert_after(open, None, key, probe);
        }
        let next = self.chunk_of(&probe);
        if let Some(next) = &next {
            if next.is_list_of(&probe.bytes) {
                return self.insert_into(next.clone(), key);
            }
            // Present as a lone posting: no other chunk to look at.
            if next.holds(&probe.bytes) {
                return false;
            }
        }
        let previous = self
            .chunks
            .range(..probe.clone())
            .next_back()
            .map(|entry| entry.into_pair().0);
        match (previous, next) {
            (Some(previous), next)
                if same_list_encoded::<K>(previous.tail_bytes(), &probe.bytes) =>
            {
                self.insert_after(previous, next, key, probe)
            }
            // `key`'s list is absent or a lone posting in `next`.
            (_, Some(next)) if next.is_mixed() || next.before_count() == 0 => {
                self.insert_into(next, key)
            }
            (Some(previous), next) => self.insert_after(previous, next, key, probe),
            (None, _) => {
                self.chunks.insert(probe, ());
                true
            }
        }
    }

    /// Inserts `key` into `chunk` wherever it falls among its postings.
    fn insert_into(&mut self, chunk: Chunk<K>, key: K) -> bool {
        if chunk.holds(&key.encode()) {
            return false;
        }
        let mut runs = chunk.runs();
        if !insert_into_runs(&mut runs, key) {
            return false;
        }
        self.rewrite(&chunk, runs);
        true
    }

    /// Inserts `key`, which follows every posting of `previous` and precedes every one of `next`
    /// (absent: `key` follows every posting), by appending it to `previous` when that keeps lists
    /// of more than one posting apart and the limits hold, else as a chunk of its own.
    fn insert_after(
        &mut self,
        previous: Chunk<K>,
        next: Option<Chunk<K>>,
        key: K,
        probe: Chunk<K>,
    ) -> bool {
        let same = same_list_encoded::<K>(previous.tail_bytes(), &probe.bytes);
        let mixed = previous.is_mixed();
        if same && mixed {
            // A lone posting gains a second: its list moves to a chunk of its own.
            let last = next.is_none();
            let inserted = self.insert_into(previous, key);
            if last {
                self.open = None;
            }
            return inserted;
        }
        let fits = previous.before_count() == 0 || same != mixed;
        let appended = (fits && previous.before_count() + 1 < CHUNK_POSTINGS)
            .then(|| previous.appended(&key))
            .filter(|appended| appended.entry_bytes() <= appended.byte_cap());
        let ended = match appended {
            Some(appended) => {
                self.chunks.remove(&previous);
                appended
            }
            None => probe,
        };
        self.chunks.insert(ended.clone(), ());
        self.open = next.is_none().then_some(ended);
        true
    }

    /// Removes `key`; `false` when it was absent.
    pub(crate) fn remove(&mut self, key: &K) -> bool {
        let Some(chunk) = self.chunk_of(&Chunk::probe(key)) else {
            return false;
        };
        let mut runs = chunk.runs();
        let Some(index) = runs.iter().position(|run| run.key.same_list(key)) else {
            return false;
        };
        let Ok(at) = runs[index].members.binary_search(&key.member()) else {
            return false;
        };
        runs[index].members.remove(at);
        if runs[index].members.is_empty() {
            runs.remove(index);
        }
        self.rewrite(&chunk, runs);
        true
    }

    /// Examines up to `budget` postings of `range` in order and removes those `matches` accepts,
    /// a chunk at a time: a chunk whose postings all go is removed in one step, one losing some
    /// is rewritten once.
    pub(crate) fn sweep(
        &mut self,
        (lower, upper): (Bound<K>, Bound<K>),
        budget: u32,
        matches: impl Fn(&K) -> bool,
    ) -> Sweep<K> {
        self.open = None;
        let mut sweep = Sweep {
            examined: 0,
            removed: 0,
            last: None,
            exhausted: true,
        };
        let mut lower = lower;
        let mut changed: Vec<(Chunk<K>, Vec<Run<K>>)> = Vec::new();
        loop {
            // The tree cannot change under its iterator: the changes of up to `SWEEP_BATCH`
            // chunks are held, applied, and the scan reopened after the last posting examined.
            let mut reopen = false;
            'chunks: for entry in self.chunks.range((chunk_lower(&lower), Bound::Unbounded)) {
                let chunk = entry.into_pair().0;
                let runs = chunk.runs();
                let chunk_lower = std::mem::replace(&mut lower, Bound::Unbounded);
                let held = postings_of(&runs);
                let mut kept: Vec<Run<K>> = Vec::with_capacity(runs.len());
                let mut stop_after = false;
                let mut budget_hit = false;
                for run in runs {
                    if stop_after || budget_hit {
                        kept.push(run);
                        continue;
                    }
                    let (start, end, past_upper) = run_span(&run, &chunk_lower, &upper);
                    let left = (budget - sweep.examined) as usize;
                    if start < end && left == 0 {
                        budget_hit = true;
                        kept.push(run);
                        continue;
                    }
                    let stop = start + (end - start).min(left);
                    let mut probe = run.key.clone();
                    let mut members = Vec::with_capacity(run.members.len());
                    members.extend_from_slice(&run.members[..start]);
                    for &at in &run.members[start..stop] {
                        probe.set_member(at);
                        if !matches(&probe) {
                            members.push(at);
                        }
                    }
                    members.extend_from_slice(&run.members[stop..]);
                    if stop > start {
                        sweep.examined += (stop - start) as u32;
                        sweep.removed += (run.members.len() - members.len()) as u32;
                        sweep.last = Some(probe);
                    }
                    if stop < end {
                        budget_hit = true;
                    }
                    if past_upper {
                        stop_after = true;
                    }
                    if !members.is_empty() {
                        kept.push(Run {
                            key: run.key,
                            bytes: run.bytes,
                            members,
                        });
                    }
                }
                let left = postings_of(&kept);
                if left == 0 {
                    // Removed whole: found by its tail alone.
                    changed.push((chunk.tail_only(), kept));
                } else if left != held {
                    changed.push((chunk, kept));
                }
                if budget_hit {
                    sweep.exhausted = false;
                    break 'chunks;
                }
                if stop_after {
                    break 'chunks;
                }
                if changed.len() == SWEEP_BATCH {
                    if let Some(last) = &sweep.last {
                        lower = Bound::Excluded(last.clone());
                        reopen = true;
                    }
                    break 'chunks;
                }
            }
            for (chunk, kept) in changed.drain(..) {
                self.rewrite(&chunk, kept);
            }
            if !reopen {
                break;
            }
        }
        sweep
    }

    pub(crate) fn contains(&self, key: &K) -> bool {
        let probe = Chunk::probe(key);
        self.chunk_of(&probe)
            .is_some_and(|chunk| chunk.holds(&probe.bytes))
    }

    /// Postings held, counted over every chunk.
    #[cfg(test)]
    pub(crate) fn len(&self) -> u64 {
        self.chunks
            .iter()
            .map(|entry| 1 + entry.key().before_count() as u64)
            .sum()
    }

    pub(crate) fn clear(&mut self) {
        self.open = None;
        self.chunks.clear_new();
    }

    /// Every posting within `range`, in key order.
    pub(crate) fn range<R: RangeBounds<K>>(&self, range: R) -> ListRange<'_, K, M> {
        let lower = range.start_bound().cloned();
        let upper = range.end_bound().cloned();
        ListRange {
            chunks: self.chunks.range((chunk_lower(&lower), Bound::Unbounded)),
            lower,
            chunk_lower: Bound::Unbounded,
            upper_bytes: encoded_bound(&upper),
            chunk_lower_bytes: Bound::Unbounded,
            upper,
            runs: Vec::new(),
            run: 0,
            at: 0,
            span: None,
            done: false,
        }
    }

    /// Every posting within `range`, from the last down.
    pub(crate) fn range_back<R: RangeBounds<K>>(&self, range: R) -> ListRangeBack<'_, K, M> {
        let lower = range.start_bound().cloned();
        let upper = range.end_bound().cloned();
        // The chunk holding the upper bound ends the walk's first step; past every chunk, the
        // walk starts at the last one.
        let top = match &upper {
            Bound::Included(key) | Bound::Excluded(key) => self
                .chunk_of(&Chunk::probe(key))
                .map_or(Bound::Unbounded, Bound::Included),
            Bound::Unbounded => Bound::Unbounded,
        };
        let bottom = chunk_lower(&lower);
        // An upper bound below the lower one holds nothing; the tree is not asked for an inverted
        // range.
        let inverted =
            matches!((&bottom, &top), (Bound::Included(low), Bound::Included(high)) if low > high);
        ListRangeBack {
            chunks: if inverted {
                None
            } else {
                Some(self.chunks.range((bottom, top)))
            },
            lower_bytes: encoded_bound(&lower),
            upper_bytes: encoded_bound(&upper),
            lower,
            upper,
            held: Vec::new(),
        }
    }
}

fn encoded_bound<K: ListKey>(bound: &Bound<K>) -> Bound<Vec<u8>> {
    match bound {
        Bound::Included(key) => Bound::Included(key.encode()),
        Bound::Excluded(key) => Bound::Excluded(key.encode()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

/// Inserts `key` into `runs` (ascending); `false` when it is there already.
fn insert_into_runs<K: ListKey>(runs: &mut Vec<Run<K>>, key: K) -> bool {
    let member = key.member();
    for index in 0..runs.len() {
        if runs[index].key.same_list(&key) {
            let members = &mut runs[index].members;
            return match members.binary_search(&member) {
                Ok(_) => false,
                Err(at) => {
                    members.insert(at, member);
                    true
                }
            };
        }
        if key < posting(&runs[index].key, runs[index].members[0]) {
            runs.insert(index, Run::of(key, vec![member]));
            return true;
        }
    }
    runs.push(Run::of(key, vec![member]));
    true
}

/// The postings of [`PostingLists::range`]: each chunk decoded into its runs, each run cut once by
/// a search over its members, and a posting built only for a member it yields.
pub(crate) struct ListRange<'a, K: ListKey, M: Memory> {
    chunks: ic_stable_structures::btreemap::Iter<'a, Chunk<K>, (), M>,
    /// The lower bound, for the first chunk only.
    lower: Bound<K>,
    /// The bound the current chunk's runs are cut by.
    chunk_lower: Bound<K>,
    upper: Bound<K>,
    /// The bounds encoded, for leaving out runs undecoded.
    chunk_lower_bytes: Bound<Vec<u8>>,
    upper_bytes: Bound<Vec<u8>>,
    runs: Vec<Run<K>>,
    run: usize,
    at: usize,
    /// The current run's end within the bounds, and whether it reaches past the upper bound;
    /// `None` until the run is cut.
    span: Option<(usize, bool)>,
    done: bool,
}

impl<K: ListKey, M: Memory> Iterator for ListRange<'_, K, M> {
    type Item = K;

    fn next(&mut self) -> Option<K> {
        loop {
            while self.run < self.runs.len() {
                let run = &self.runs[self.run];
                let (end, past_upper) = *self.span.get_or_insert_with(|| {
                    let (start, end, past_upper) = run_span(run, &self.chunk_lower, &self.upper);
                    self.at = start;
                    (end, past_upper)
                });
                if self.at < end {
                    let member = run.members[self.at];
                    self.at += 1;
                    return Some(posting(&run.key, member));
                }
                if past_upper {
                    self.done = true;
                    self.runs.clear();
                    return None;
                }
                self.run += 1;
                self.span = None;
            }
            if self.done {
                return None;
            }
            let chunk = self.chunks.next()?.into_pair().0;
            self.chunk_lower = std::mem::replace(&mut self.lower, Bound::Unbounded);
            if chunk.before_count() == 0 {
                // One posting: the chunk's own key.
                let posting = chunk.into_tail();
                let past_lower = match &self.chunk_lower {
                    Bound::Included(bound) => posting >= *bound,
                    Bound::Excluded(bound) => posting > *bound,
                    Bound::Unbounded => true,
                };
                let within_upper = match &self.upper {
                    Bound::Included(bound) => posting <= *bound,
                    Bound::Excluded(bound) => posting < *bound,
                    Bound::Unbounded => true,
                };
                if !within_upper {
                    self.done = true;
                    return None;
                }
                if past_lower {
                    return Some(posting);
                }
                continue;
            }
            self.chunk_lower_bytes = encoded_bound(&self.chunk_lower);
            let (runs, past_upper) =
                chunk.into_runs_within(&self.chunk_lower_bytes, &self.upper_bytes);
            self.runs = runs;
            self.run = 0;
            self.span = None;
            // A run past the upper bound was left out: nothing after this chunk is within.
            self.done = past_upper;
        }
    }
}

/// The postings of [`PostingLists::range_back`]: each chunk, walking back, decoded into the
/// postings it holds within the bounds, which are handed out from the last.
pub(crate) struct ListRangeBack<'a, K: ListKey, M: Memory> {
    /// `None` when the bounds hold nothing.
    chunks: Option<ic_stable_structures::btreemap::Iter<'a, Chunk<K>, (), M>>,
    lower: Bound<K>,
    upper: Bound<K>,
    lower_bytes: Bound<Vec<u8>>,
    upper_bytes: Bound<Vec<u8>>,
    /// The current chunk's postings within the bounds, ascending.
    held: Vec<K>,
}

impl<K: ListKey, M: Memory> Iterator for ListRangeBack<'_, K, M> {
    type Item = K;

    fn next(&mut self) -> Option<K> {
        loop {
            if let Some(posting) = self.held.pop() {
                return Some(posting);
            }
            // Chunks end in key order and the walk began at the one holding the upper bound, so
            // the next one back ends lower; the first chunk ending below the lower bound was never
            // in the walk.
            let chunk = self.chunks.as_mut()?.next_back()?.into_pair().0;
            let (runs, _) = chunk.into_runs_within(&self.lower_bytes, &self.upper_bytes);
            for run in &runs {
                let (start, end, _) = run_span(run, &self.lower, &self.upper);
                self.held.extend(
                    run.members[start..end]
                        .iter()
                        .map(|&member| posting(&run.key, member)),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::facade::stable::OrderedKeySet;
    use gleaph_graph_kernel::index::PhysicalIndexId;
    use ic_stable_structures::{BTreeSet, VectorMemory};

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

    /// Drives the lists and a reference `BTreeSet` through the same operations.
    fn lists_answer_like_a_set<K: ListKey + Storable>(
        random_key: fn(&mut dyn FnMut() -> u64) -> K,
        doomed: fn(&K) -> bool,
    ) {
        let mut lists = PostingLists::<K, _>::init(VectorMemory::default());
        let mut model = BTreeSet::init(VectorMemory::default());
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for step in 0..20_000 {
            let k = random_key(&mut next);
            match next() % 10 {
                0..=5 => assert_eq!(lists.insert(k.clone()), model.insert(k), "insert at {step}"),
                6..=8 => assert_eq!(lists.remove(&k), model.remove(&k), "remove at {step}"),
                _ => assert_eq!(lists.contains(&k), model.contains(&k), "contains at {step}"),
            }
            if step % 700 == 0 {
                // An ascending run of one list, as a build or a growing list appends it.
                let first = random_key(&mut next);
                let mut run: Vec<K> = (0..400)
                    .map(|_| random_key(&mut next))
                    .filter(|other| other.same_list(&first))
                    .collect();
                run.sort();
                for k in run {
                    assert_eq!(lists.insert(k.clone()), model.insert(k), "run at {step}");
                }
            }
            if step % 500 == 0 {
                let a = random_key(&mut next);
                let b = random_key(&mut next);
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                let bounds = [
                    (Bound::Included(lo.clone()), Bound::Included(hi.clone())),
                    (Bound::Excluded(lo.clone()), Bound::Excluded(hi.clone())),
                    (Bound::Included(lo.clone()), Bound::Unbounded),
                    (Bound::Unbounded, Bound::Excluded(hi.clone())),
                    (Bound::Unbounded, Bound::Unbounded),
                ];
                for range in bounds {
                    let got: Vec<_> = lists.range(range.clone()).collect();
                    let mut back: Vec<_> = lists.range_back(range.clone()).collect();
                    back.reverse();
                    let want: Vec<_> = model.range(range).collect();
                    assert_eq!(got, want, "range at {step}");
                    assert_eq!(back, want, "range back at {step}");
                }
                if lo < hi {
                    assert_eq!(
                        lists
                            .range_back((Bound::Included(hi), Bound::Included(lo)))
                            .count(),
                        0,
                        "inverted range back at {step}"
                    );
                }
            }
            if step % 2_000 == 1_999 {
                // A bounded sweep over a random span.
                let a = random_key(&mut next);
                let b = random_key(&mut next);
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                let budget = (next() % 400) as u32;
                let range = (Bound::Excluded(lo), Bound::Included(hi));
                let want = model.sweep(range.clone(), budget, doomed);
                let got = lists.sweep(range, budget, doomed);
                assert_eq!(
                    (got.examined, got.removed, got.last, got.exhausted),
                    (want.examined, want.removed, want.last, want.exhausted),
                    "sweep at {step}"
                );
            }
        }
        assert_eq!(lists.len(), model.len());
        // Chunks stay within the limits and disjoint, each ordered after the last.
        let mut previous: Option<K> = None;
        for chunk in lists.chunks.iter().map(|entry| entry.into_pair().0) {
            let postings: Vec<K> = chunk
                .runs()
                .iter()
                .flat_map(|run| run.members.iter().map(|&m| posting(&run.key, m)))
                .collect();
            assert_eq!(postings.len(), chunk.before_count() + 1);
            assert!(postings.len() <= CHUNK_POSTINGS);
            assert!(postings.len() == 1 || chunk.entry_bytes() <= chunk.byte_cap());
            assert!(postings.windows(2).all(|pair| pair[0] < pair[1]));
            assert_eq!(postings.last(), Some(&chunk.tail()));
            if let Some(previous) = previous {
                assert!(previous < postings[0]);
            }
            previous = Some(chunk.tail());
        }
        lists.clear();
        assert_eq!(lists.range(..).count(), 0);
    }

    /// Chunks order by their encoded last postings as the keys themselves order.
    fn encoded_order_matches<K: ListKey>(random_key: fn(&mut dyn FnMut() -> u64) -> K) {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for _ in 0..20_000 {
            let (a, b) = (random_key(&mut next), random_key(&mut next));
            let (chunk_a, chunk_b) = (Chunk::probe(&a), Chunk::probe(&b));
            assert_eq!(chunk_a.cmp(&chunk_b), a.cmp(&b), "{a:?} vs {b:?}");
            let (bytes_a, bytes_b) = (a.encode(), b.encode());
            assert_eq!(
                bytes_a[..K::list_len(&bytes_a)] == bytes_b[..K::list_len(&bytes_b)],
                a.same_list(&b),
                "{a:?} vs {b:?}"
            );
            assert_eq!(K::member_encoded(&bytes_a), a.member());
            assert_eq!(chunk_a.into_tail(), a);
        }
    }

    #[test]
    fn encoded_order_matches_key_order() {
        encoded_order_matches(vertex_key);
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
    fn unique_value_lists_answer_like_a_set_of_posting_keys() {
        lists_answer_like_a_set(unique_value_key, |key| key.vertex_id % 2 == 1);
    }

    #[test]
    fn edge_lists_answer_like_a_set_of_posting_keys() {
        lists_answer_like_a_set(edge_key, |key| key.owner_vertex_id % 2 == 1);
    }

    #[test]
    fn chunks_round_trip_and_a_single_posting_keeps_its_key_bytes() {
        let tail = PostingKey {
            physical_index_id: PhysicalIndexId::new(1).unwrap(),
            property_id: 7,
            value: b"value".to_vec(),
            shard_id: ShardId::new(7),
            vertex_id: 0xFFFF_FFFF,
        };
        let single = Chunk::probe(&tail);
        assert_eq!(
            single.bytes,
            tail.encode(),
            "a one-member chunk is the plain key"
        );
        let members = [
            0,
            (2 << 32) | 10,
            (2 << 32) | 200,
            (7 << 32) | 3,
            tail.member(),
        ];
        // A list's chunk: its members as gaps alone.
        let chunk = Chunk::of(&[Run::of(tail.clone(), members.to_vec())]);
        let decoded = Chunk::<PostingKey>::from_bytes(chunk.to_bytes());
        assert!(!decoded.is_mixed());
        assert_eq!(decoded.tail(), tail);
        assert_eq!(decoded.runs()[0].members, members);
        assert!(
            members
                .iter()
                .all(|&m| decoded.holds(&posting(&tail, m).encode()))
        );
        assert!(!decoded.holds(&posting(&tail, 1).encode()));
        assert!(!decoded.holds(&posting(&tail, (2 << 32) | 11).encode()));
        // Lone postings side by side, front-coded.
        let lone: Vec<PostingKey> = ["another value", "value", "value-2", "zz"]
            .iter()
            .enumerate()
            .map(|(n, value)| PostingKey {
                value: value.as_bytes().to_vec(),
                vertex_id: n as u32,
                ..tail.clone()
            })
            .collect();
        let runs: Vec<Run<PostingKey>> = lone
            .iter()
            .map(|key| Run::of(key.clone(), vec![key.member()]))
            .collect();
        let mixed = Chunk::<PostingKey>::from_bytes(Chunk::of(&runs).to_bytes());
        assert!(mixed.is_mixed());
        assert_eq!(mixed.before_count(), lone.len() - 1);
        let round: Vec<PostingKey> = mixed
            .runs()
            .iter()
            .map(|run| posting(&run.key, run.members[0]))
            .collect();
        assert_eq!(round, lone);
        assert!(lone.iter().all(|key| mixed.holds(&key.encode())));
        let absent = PostingKey {
            vertex_id: 9,
            ..lone[1].clone()
        };
        assert!(!mixed.holds(&absent.encode()));
    }

    #[test]
    fn edge_gaps_round_trip_at_their_extremes() {
        let max =
            (u128::from(u32::MAX) << 64) | (u128::from(u32::MAX) << 32) | u128::from(u32::MAX);
        for gap in [
            1,
            (1 << 31) - 1,
            1 << 31,
            (1 << 32) - 5,
            1 << 32,
            (1 << 32) + 7,
            max - (1 << 30),
            max,
        ] {
            let mut out = Vec::new();
            gap.write_gap(&mut out);
            let (first, new_list, used) = read_tag(&out);
            assert!(!new_list);
            let (read, rest) = u128::read_gap(first, &out[used..]);
            assert_eq!((read, used + rest), (gap, out.len()), "gap {gap:#x}");
        }
        let mut out = Vec::new();
        ((1u128 << 32) - 5).write_gap(&mut out);
        assert_eq!(
            out.len(),
            2,
            "the step to the next owner's slot 0 takes two bytes"
        );
    }

    #[test]
    fn edge_chunks_round_trip_across_every_member_field() {
        let tail = EdgePostingKey {
            physical_index_id: PhysicalIndexId::new(3).unwrap(),
            property_id: 9,
            value: b"v".to_vec(),
            label_id: 4,
            shard_id: ShardId::new(u32::MAX),
            owner_vertex_id: u32::MAX,
            target: 0,
            slot_index: u32::MAX,
        };
        let members = [0, 1, 1 << 32, (5 << 64) | (9 << 32) | 2, tail.member()];
        let chunk = Chunk::of(&[Run::of(tail.clone(), members.to_vec())]);
        let decoded = Chunk::<EdgePostingKey>::from_bytes(chunk.to_bytes());
        assert_eq!(decoded.tail(), tail);
        assert_eq!(decoded.runs()[0].members, members);
        assert_eq!(Chunk::probe(&tail).bytes, tail.encode());
    }
}
