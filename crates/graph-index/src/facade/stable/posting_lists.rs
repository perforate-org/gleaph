//! Postings stored as per-value lists of members.
//!
//! A posting key per posting in a stable B-tree costs a node slot each: about 200 bytes of stable
//! memory for a 30-byte key, since nodes are fixed 1 KiB pages left about half full. Here the
//! postings of one list (a vertex posting's `(physical index, property, value)`, an edge
//! posting's with its label too) are chunks of up to [`CHUNK_MEMBERS`] members, each chunk one
//! key of a stable B-tree: its last posting's key bytes followed by the members before it, packed
//! as varint gaps walking back from the last. A member is what follows the list in the key: a
//! vertex posting's `shard << 32 | vertex`, an edge posting's `shard << 64 | owner << 32 | slot`.
//!
//! The chunk lives in the key, not in a value, so the tree reads no value per entry and a list of
//! one posting costs what its plain key did. A chunk orders and compares by its last posting
//! alone: the chunk that holds a posting is the first one ending at or after it, one forward step
//! like the plain set's, and chunks of one list are disjoint and ordered, so walking them and
//! their members yields every posting in key order. The set offers the `BTreeSet` operations its
//! callers use with the same results.

use super::Sweep;
use crate::edge_key::EdgePostingKey;
use crate::key::PostingKey;
use crate::label_key::LabelPostingKey;
use gleaph_graph_kernel::federation::ShardId;
use gleaph_graph_kernel::index::PhysicalIndexId;
use ic_stable_structures::storable::Bound as StorableBound;
use ic_stable_structures::{BTreeMap, Memory, Storable};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt::Debug;
use std::marker::PhantomData;
use std::ops::{Bound, RangeBounds, Sub, SubAssign};

/// Members a chunk holds before it splits in two.
const CHUNK_MEMBERS: usize = 128;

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
            .then_with(|| a[HEAD..a_end].cmp(&b[HEAD..b_end]))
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

/// A list member: an unsigned integer whose gaps pack as varints.
pub(crate) trait Member: Copy + Ord + Debug + Sub<Output = Self> + SubAssign {
    /// Varints one gap takes: a chunk counts its members by its varint ends.
    const VARINTS_PER_GAP: usize;

    fn write_gap(self, out: &mut Vec<u8>);
    fn read_gap(bytes: &[u8]) -> (Self, usize);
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

impl Member for u64 {
    const VARINTS_PER_GAP: usize = 1;

    fn write_gap(self, out: &mut Vec<u8>) {
        write_u64(out, self);
    }

    fn read_gap(bytes: &[u8]) -> (Self, usize) {
        read_u64(bytes)
    }
}

/// An edge member's low 32 bits are its slot, which restarts as the owner above it steps: the
/// gap to the next owner's slot 0 is `2^32 - slot`, five varint bytes. So a gap packs as its part
/// above the low 32 bits, rounded to nearest, and the signed rest, zigzagged: two bytes for the
/// usual step to the next owner or slot.
impl Member for u128 {
    const VARINTS_PER_GAP: usize = 2;

    fn write_gap(self, out: &mut Vec<u8>) {
        let high = (self + (1 << 31)) >> 32;
        let low = (self as i128 - (high << 32) as i128) as i64;
        write_u128(out, high);
        write_u64(out, ((low << 1) ^ (low >> 63)) as u64);
    }

    fn read_gap(bytes: &[u8]) -> (Self, usize) {
        let (high, used) = read_u128(bytes);
        let (zigzag, low_used) = read_u64(&bytes[used..]);
        let low = ((zigzag >> 1) as i64) ^ -((zigzag & 1) as i64);
        (
            ((high << 32) as i128 + i128::from(low)) as u128,
            used + low_used,
        )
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
            && self.value == other.value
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
        (u128::from(self.shard_id.raw()) << 64)
            | (u128::from(self.owner_vertex_id) << 32)
            | u128::from(self.slot_index)
    }

    fn set_member(&mut self, member: u128) {
        self.shard_id = ShardId::new((member >> 64) as u32);
        self.owner_vertex_id = (member >> 32) as u32;
        self.slot_index = member as u32;
    }

    fn same_list(&self, other: &Self) -> bool {
        self.physical_index_id == other.physical_index_id
            && self.property_id == other.property_id
            && self.value == other.value
            && self.label_id == other.label_id
    }

    #[inline(always)]
    fn tail_len(bytes: &[u8]) -> usize {
        valued::value_end(bytes) + 14
    }

    #[inline(always)]
    fn cmp_encoded(a: &[u8], b: &[u8]) -> Ordering {
        valued::cmp(a, b, &[2, 4, 4, 4])
    }

    /// Through the label, which names the list as the value does.
    #[inline(always)]
    fn list_len(key: &[u8]) -> usize {
        key.len() - 12
    }

    #[inline(always)]
    fn member_encoded(key: &[u8]) -> u128 {
        let fields = &key[key.len() - 12..];
        (u128::from(le(&fields[..4])) << 64)
            | (u128::from(le(&fields[4..8])) << 32)
            | u128::from(le(&fields[8..12]))
    }

    fn decode_owned(bytes: Vec<u8>) -> Self {
        let (head, value, fields) = valued::take_value::<14>(bytes);
        Self {
            physical_index_id: PhysicalIndexId::new(le(&head[1..9]))
                .expect("edge posting key: physical index id"),
            property_id: le(&head[9..13]) as u32,
            value,
            label_id: le(&fields[..2]) as u16,
            shard_id: ShardId::new(le(&fields[2..6]) as u32),
            owner_vertex_id: le(&fields[6..10]) as u32,
            slot_index: le(&fields[10..14]) as u32,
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

    fn decode_owned(bytes: Vec<u8>) -> Self {
        LabelPostingKey::decode(&bytes).expect("label posting key decode")
    }
}

/// One chunk, as the bytes it is stored as: its last posting's encoded key, then the members
/// before it as their encoded gaps walking back from the last. A B-tree search decodes every key it
/// compares and saves every key of a node it changes, so a chunk is kept as those bytes: loading it
/// is one copy, saving it none, and comparing reads the last posting's fields where they lie.
#[derive(Clone, Debug)]
pub(crate) struct Chunk<K> {
    bytes: Vec<u8>,
    /// Bytes of the last posting's key.
    tail_len: usize,
    list: PhantomData<K>,
}

impl<K: ListKey> PartialEq for Chunk<K> {
    fn eq(&self, other: &Self) -> bool {
        self.tail_bytes() == other.tail_bytes()
    }
}

impl<K: ListKey> Eq for Chunk<K> {}

impl<K: ListKey> PartialOrd for Chunk<K> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// By the last posting alone: a chunk is found by it, whatever members precede it.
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

    fn tail(&self) -> K {
        K::decode(self.tail_bytes()).expect("posting chunk: tail decode")
    }

    /// The last posting, decoded from this chunk's own buffer.
    fn into_tail(self) -> K {
        K::decode_owned(self.bytes)
    }

    fn gaps(&self) -> &[u8] {
        &self.bytes[self.tail_len..]
    }

    fn tail_member(&self) -> K::Member {
        K::member_encoded(self.tail_bytes())
    }

    /// Whether `other` ends a chunk of this chunk's list: their keys agree up to the member.
    fn same_list(&self, other: &Self) -> bool {
        let end = K::list_len(self.tail_bytes());
        let other_end = K::list_len(other.tail_bytes());
        self.bytes[..end] == other.bytes[..other_end]
    }

    /// Members before the last: [`Member::VARINTS_PER_GAP`] varints each, every varint ending in a
    /// byte below `0x80`.
    fn before_count(&self) -> usize {
        self.gaps().iter().filter(|&&byte| byte < 0x80).count() / K::Member::VARINTS_PER_GAP
    }

    /// The members walking back from the last, last first.
    fn walk_back(&self) -> impl Iterator<Item = K::Member> + '_ {
        let mut gaps = self.gaps();
        let mut at = self.tail_member();
        std::iter::once(at).chain(std::iter::from_fn(move || {
            if gaps.is_empty() {
                return None;
            }
            let (gap, used) = K::Member::read_gap(gaps);
            gaps = &gaps[used..];
            at -= gap;
            Some(at)
        }))
    }

    /// Every member, ascending.
    fn members(&self) -> Vec<K::Member> {
        let mut members: Vec<K::Member> = self.walk_back().collect();
        members.reverse();
        members
    }

    fn holds(&self, wanted: K::Member) -> bool {
        self.walk_back()
            .take_while(|&at| at >= wanted)
            .any(|at| at == wanted)
    }

    /// The chunk of `members` (ascending, non-empty) in `like`'s list.
    fn of(like: &K, members: &[K::Member]) -> Self {
        let (&last, before) = members.split_last().expect("a chunk holds a member");
        let mut bytes = posting(like, last).encode();
        let tail_len = bytes.len();
        bytes.reserve(before.len() * 2);
        let mut at = last;
        for &earlier in before.iter().rev() {
            (at - earlier).write_gap(&mut bytes);
            at = earlier;
        }
        Self {
            bytes,
            tail_len,
            list: PhantomData,
        }
    }

    /// This chunk with `key`, which follows its last posting in its list, appended: the new last
    /// posting's gap goes in front of the others, which stay as they are.
    fn appended(&self, key: &K) -> Self {
        let mut bytes = key.encode();
        let tail_len = bytes.len();
        bytes.reserve(self.gaps().len() + 10);
        (key.member() - self.tail_member()).write_gap(&mut bytes);
        bytes.extend_from_slice(self.gaps());
        Self {
            bytes,
            tail_len,
            list: PhantomData,
        }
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

/// The span `[start, end)` of `members` (ascending, ending in `tail`) within the bounds, and
/// whether the chunk reaches past `upper`, so no later chunk is within. `lower` cuts only into a
/// chunk of its own list, the only one that can hold members below it being the scan's first.
fn cut<K: ListKey>(
    members: &[K::Member],
    tail: &K,
    lower: &Bound<K>,
    upper: &Bound<K>,
) -> (usize, usize, bool) {
    let start = match lower {
        Bound::Included(bound) if tail.same_list(bound) => {
            members.partition_point(|&m| m < bound.member())
        }
        Bound::Excluded(bound) if tail.same_list(bound) => {
            members.partition_point(|&m| m <= bound.member())
        }
        _ => 0,
    };
    let (end, past_upper) = match upper {
        Bound::Included(bound) if tail > bound => (
            if tail.same_list(bound) {
                members.partition_point(|&m| m <= bound.member())
            } else {
                0
            },
            true,
        ),
        Bound::Excluded(bound) if tail >= bound => (
            if tail.same_list(bound) {
                members.partition_point(|&m| m < bound.member())
            } else {
                0
            },
            true,
        ),
        _ => (members.len(), false),
    };
    (start, end.max(start), past_upper)
}

/// A posting set over chunked per-list members.
pub(crate) struct PostingLists<K: ListKey, M: Memory> {
    chunks: BTreeMap<Chunk<K>, (), M>,
    /// The chunk the last insert ended a list with, while nothing else has changed the tree: a
    /// later posting of that list appends to it with no search for it.
    open: Option<Chunk<K>>,
}

impl<K: ListKey, M: Memory> PostingLists<K, M> {
    pub(crate) fn init(memory: M) -> Self {
        Self {
            chunks: BTreeMap::init(memory),
            open: None,
        }
    }

    /// The first chunk ending at or after `key`, when it is of `key`'s list: the chunk `key`
    /// belongs in, if any of its list does.
    fn chunk_of(&self, probe: &Chunk<K>) -> Option<Chunk<K>> {
        let chunk = self
            .chunks
            .range((Bound::Included(probe.clone()), Bound::Unbounded))
            .next()?
            .into_pair()
            .0;
        chunk.same_list(probe).then_some(chunk)
    }

    /// Replaces `old` with the chunk of `members`: none when empty, two halves past the limit.
    fn rewrite(&mut self, old: &Chunk<K>, members: &[K::Member]) {
        self.open = None;
        self.chunks.remove(old);
        if members.is_empty() {
            return;
        }
        let like = old.tail();
        if members.len() <= CHUNK_MEMBERS {
            self.chunks.insert(Chunk::of(&like, members), ());
        } else {
            let (low, high) = members.split_at(members.len() / 2);
            self.chunks.insert(Chunk::of(&like, low), ());
            self.chunks.insert(Chunk::of(&like, high), ());
        }
    }

    /// Adds `key`; `false` when it was already present.
    pub(crate) fn insert(&mut self, key: K) -> bool {
        let added = key.member();
        let probe = Chunk::probe(&key);
        let last = match self.open.take() {
            // Still its list's last chunk: `key` follows every posting of the list.
            Some(open) if open.same_list(&probe) && probe > open => Some(open),
            _ => {
                if let Some(chunk) = self.chunk_of(&probe) {
                    let mut members = chunk.members();
                    let Err(at) = members.binary_search(&added) else {
                        return false;
                    };
                    members.insert(at, added);
                    self.rewrite(&chunk, &members);
                    return true;
                }
                // `key` follows every posting of its list.
                self.chunks
                    .range(..probe.clone())
                    .next_back()
                    .map(|entry| entry.into_pair().0)
                    .filter(|last| last.same_list(&probe))
            }
        };
        // Append to the list's last chunk while it has room, so a list built in ascending order
        // packs.
        let ended = match last.filter(|last| last.before_count() + 1 < CHUNK_MEMBERS) {
            Some(last) => {
                let ended = last.appended(&key);
                self.chunks.remove(&last);
                ended
            }
            None => probe,
        };
        self.chunks.insert(ended.clone(), ());
        self.open = Some(ended);
        true
    }

    /// Removes `key`; `false` when it was absent.
    pub(crate) fn remove(&mut self, key: &K) -> bool {
        let Some(chunk) = self.chunk_of(&Chunk::probe(key)) else {
            return false;
        };
        let mut members = chunk.members();
        let Ok(at) = members.binary_search(&key.member()) else {
            return false;
        };
        members.remove(at);
        self.rewrite(&chunk, &members);
        true
    }

    /// Examines up to `budget` postings of `range` in order and removes those `matches` accepts,
    /// a chunk at a time: a chunk whose members all go is removed in one step, one losing some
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
        let mut changed: Vec<(Chunk<K>, Vec<K::Member>)> = Vec::new();
        loop {
            // The tree cannot change under its iterator: the changes of up to `SWEEP_BATCH`
            // chunks are held, applied, and the scan reopened after the last posting examined.
            let mut reopen = false;
            for entry in self.chunks.range((chunk_lower(&lower), Bound::Unbounded)) {
                let chunk = entry.into_pair().0;
                let members = chunk.members();
                let tail = chunk.tail();
                let (start, end, past_upper) = cut(
                    &members,
                    &tail,
                    &std::mem::replace(&mut lower, Bound::Unbounded),
                    &upper,
                );
                let left = (budget - sweep.examined) as usize;
                if start < end && left == 0 {
                    sweep.exhausted = false;
                    break;
                }
                let stop = start + (end - start).min(left);
                let mut probe = tail;
                let mut kept = Vec::with_capacity(members.len());
                kept.extend_from_slice(&members[..start]);
                for &at in &members[start..stop] {
                    probe.set_member(at);
                    if !matches(&probe) {
                        kept.push(at);
                    }
                }
                kept.extend_from_slice(&members[stop..]);
                if stop > start {
                    sweep.examined += (stop - start) as u32;
                    sweep.removed += (members.len() - kept.len()) as u32;
                    sweep.last = Some(probe);
                }
                if kept.is_empty() {
                    // Removed whole: found by its tail alone.
                    changed.push((chunk.tail_only(), kept));
                } else if kept.len() != members.len() {
                    changed.push((chunk, kept));
                }
                if stop < end {
                    sweep.exhausted = false;
                    break;
                }
                if past_upper {
                    break;
                }
                if changed.len() == SWEEP_BATCH {
                    if let Some(last) = &sweep.last {
                        lower = Bound::Excluded(last.clone());
                        reopen = true;
                    }
                    break;
                }
            }
            for (chunk, kept) in changed.drain(..) {
                if kept.is_empty() {
                    self.chunks.remove(&chunk);
                } else {
                    self.rewrite(&chunk, &kept);
                }
            }
            if !reopen {
                break;
            }
        }
        sweep
    }

    pub(crate) fn contains(&self, key: &K) -> bool {
        self.chunk_of(&Chunk::probe(key))
            .is_some_and(|chunk| chunk.holds(key.member()))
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
            upper,
            current: None,
            done: false,
        }
    }
}

/// The postings of [`PostingLists::range`]. Only the first chunk can hold members below the lower
/// bound and only the chunk crossing the upper bound members above it; each is cut once by a
/// search over its members, and a posting is built only for a member it yields.
pub(crate) struct ListRange<'a, K: ListKey, M: Memory> {
    chunks: ic_stable_structures::btreemap::Iter<'a, Chunk<K>, (), M>,
    lower: Bound<K>,
    upper: Bound<K>,
    current: Option<(K, Vec<K::Member>, usize, usize)>,
    done: bool,
}

impl<K: ListKey, M: Memory> Iterator for ListRange<'_, K, M> {
    type Item = K;

    fn next(&mut self) -> Option<K> {
        loop {
            if let Some((tail, members, at, end)) = &mut self.current {
                if *at < *end {
                    let member = members[*at];
                    *at += 1;
                    return Some(posting(tail, member));
                }
                self.current = None;
            }
            if self.done {
                return None;
            }
            let chunk = self.chunks.next()?.into_pair().0;
            if chunk.gaps().is_empty() {
                // One posting: the chunk's own key.
                let posting = chunk.into_tail();
                let past_lower = match std::mem::replace(&mut self.lower, Bound::Unbounded) {
                    Bound::Included(bound) => posting >= bound,
                    Bound::Excluded(bound) => posting > bound,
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
            let members = chunk.members();
            let tail = chunk.into_tail();
            let (start, end, past_upper) = cut(
                &members,
                &tail,
                &std::mem::replace(&mut self.lower, Bound::Unbounded),
                &self.upper,
            );
            self.done = past_upper;
            self.current = Some((tail, members, start, end));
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
                    let want: Vec<_> = model.range(range).collect();
                    assert_eq!(got, want, "range at {step}");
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
        // Chunks stay within the limit and disjoint, each ordered after the last.
        let mut previous: Option<K> = None;
        for chunk in lists.chunks.iter().map(|entry| entry.into_pair().0) {
            assert!(chunk.before_count() < CHUNK_MEMBERS);
            let members = chunk.members();
            assert!(members.windows(2).all(|pair| pair[0] < pair[1]));
            let first = posting(&chunk.tail(), members[0]);
            if let Some(previous) = previous {
                assert!(previous < first);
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
            assert_eq!(
                chunk_a.same_list(&chunk_b),
                a.same_list(&b),
                "{a:?} vs {b:?}"
            );
            assert_eq!(chunk_a.tail_member(), a.member());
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
        let chunk = Chunk::of(&tail, &members);
        let decoded = Chunk::<PostingKey>::from_bytes(chunk.to_bytes());
        assert_eq!(decoded.tail(), tail);
        assert_eq!(decoded.members(), members);
        assert!(members.iter().all(|&m| decoded.holds(m)));
        assert!(!decoded.holds(1) && !decoded.holds((2 << 32) | 11));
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
            assert_eq!(u128::read_gap(&out), (gap, out.len()), "gap {gap:#x}");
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
            slot_index: u32::MAX,
        };
        let members = [0, 1, 1 << 32, (5 << 64) | (9 << 32) | 2, tail.member()];
        let chunk = Chunk::of(&tail, &members);
        let decoded = Chunk::<EdgePostingKey>::from_bytes(chunk.to_bytes());
        assert_eq!(decoded.tail(), tail);
        assert_eq!(decoded.members(), members);
        assert_eq!(Chunk::probe(&tail).bytes, tail.encode());
    }
}
