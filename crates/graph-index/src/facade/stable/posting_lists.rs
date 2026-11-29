//! Vertex postings stored as per-value lists of `(shard, vertex)` members.
//!
//! A [`PostingKey`] per posting in a stable B-tree costs a node slot each: about 200 bytes of
//! stable memory for a 30-byte key, since nodes are fixed 1 KiB pages left about half full. Here
//! the postings of one `(physical index, property, value)` are chunks of up to [`CHUNK_MEMBERS`]
//! members, each chunk one key of a stable B-tree: its last posting's [`PostingKey`] bytes
//! followed by the members before it, a member being `shard << 32 | vertex`, packed as varint
//! gaps walking back from the last.
//!
//! The chunk lives in the key, not in a value, so the tree reads no value per entry and a value
//! held by one vertex costs what its plain [`PostingKey`] did. A chunk orders and compares by its
//! last posting alone: the chunk that holds a posting is the first one ending at or after it, one
//! forward step like the plain set's, and chunks of one value are disjoint and ordered, so walking
//! them and their members yields every posting in [`PostingKey`] order. The set offers the
//! `BTreeSet<PostingKey>` operations its callers use with the same results.

use super::Sweep;
use crate::key::PostingKey;
use gleaph_graph_kernel::federation::ShardId;
use ic_stable_structures::storable::Bound as StorableBound;
use ic_stable_structures::{BTreeMap, Memory, Storable};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::ops::{Bound, RangeBounds};

/// Members a chunk holds before it splits in two.
const CHUNK_MEMBERS: usize = 128;

/// Chunk changes a sweep holds before applying them and reopening its scan; small under test so
/// the model test reopens often.
const SWEEP_BATCH: usize = if cfg!(test) { 4 } else { 256 };

/// One chunk: its last posting and the members before it, kept as their encoded gaps walking back
/// from the last. A B-tree search decodes every key it compares, and comparing needs only the
/// last posting, so the members decode only when a chunk's contents are read.
#[derive(Clone, Debug)]
pub(crate) struct Chunk {
    tail: PostingKey,
    gaps: Vec<u8>,
}

impl PartialEq for Chunk {
    fn eq(&self, other: &Self) -> bool {
        self.tail == other.tail
    }
}

impl Eq for Chunk {}

impl PartialOrd for Chunk {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// By the last posting alone: a chunk is found by it, whatever members precede it.
impl Ord for Chunk {
    fn cmp(&self, other: &Self) -> Ordering {
        self.tail.cmp(&other.tail)
    }
}

impl Storable for Chunk {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.encode())
    }

    fn into_bytes(self) -> Vec<u8> {
        self.encode()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let bytes = bytes.as_ref();
        let tail = PostingKey::decode(bytes).expect("posting chunk: tail decode");
        let gaps = bytes[tail.encoded_len()..].to_vec();
        Self { tail, gaps }
    }
}

impl Chunk {
    /// The chunk a lookup for `key` compares against.
    fn probe(key: PostingKey) -> Self {
        Self {
            tail: key,
            gaps: Vec::new(),
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = self.tail.encode();
        out.extend_from_slice(&self.gaps);
        out
    }

    /// Members before the last: one per varint, each ending in a byte below `0x80`.
    fn before_count(&self) -> usize {
        self.gaps.iter().filter(|&&byte| byte < 0x80).count()
    }

    /// The members walking back from the last, last first.
    fn walk_back(&self) -> impl Iterator<Item = u64> + '_ {
        let mut gaps = &self.gaps[..];
        let mut at = member(&self.tail);
        std::iter::once(at).chain(std::iter::from_fn(move || {
            if gaps.is_empty() {
                return None;
            }
            let (gap, used) = read_varint(gaps);
            gaps = &gaps[used..];
            at -= gap;
            Some(at)
        }))
    }

    /// Every member, ascending.
    fn members(&self) -> Vec<u64> {
        let mut members: Vec<u64> = self.walk_back().collect();
        members.reverse();
        members
    }

    fn holds(&self, wanted: u64) -> bool {
        self.walk_back()
            .take_while(|&at| at >= wanted)
            .any(|at| at == wanted)
    }

    /// The chunk of `members` (ascending, non-empty) under `like`'s value.
    fn of(like: &PostingKey, members: &[u64]) -> Self {
        let (&last, before) = members.split_last().expect("a chunk holds a member");
        let mut gaps = Vec::with_capacity(before.len() * 2);
        let mut at = last;
        for &earlier in before.iter().rev() {
            write_varint(&mut gaps, at - earlier);
            at = earlier;
        }
        Self {
            tail: posting(like, last),
            gaps,
        }
    }
}

fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn read_varint(bytes: &[u8]) -> (u64, usize) {
    let mut value = 0u64;
    for (index, &byte) in bytes.iter().enumerate().take(10) {
        value |= u64::from(byte & 0x7F) << (7 * index);
        if byte & 0x80 == 0 {
            return (value, index + 1);
        }
    }
    panic!("posting chunk: corrupt varint");
}

fn member(key: &PostingKey) -> u64 {
    (u64::from(key.shard_id.raw()) << 32) | u64::from(key.vertex_id)
}

/// The posting of `member` under `like`'s value.
fn posting(like: &PostingKey, member: u64) -> PostingKey {
    PostingKey {
        physical_index_id: like.physical_index_id,
        property_id: like.property_id,
        value: like.value.clone(),
        shard_id: ShardId::new((member >> 32) as u32),
        vertex_id: member as u32,
    }
}

fn same_value(a: &PostingKey, b: &PostingKey) -> bool {
    a.physical_index_id == b.physical_index_id
        && a.property_id == b.property_id
        && a.value == b.value
}

/// The chunk bound a scan from `lower` starts at: the first posting at or after a bound lives in
/// the first chunk ending there or later.
fn chunk_lower(lower: &Bound<PostingKey>) -> Bound<Chunk> {
    match lower {
        Bound::Unbounded => Bound::Unbounded,
        Bound::Included(key) | Bound::Excluded(key) => Bound::Included(Chunk::probe(key.clone())),
    }
}

/// The span `[start, end)` of `members` (ascending, ending in `tail`) within the bounds, and
/// whether the chunk reaches past `upper`, so no later chunk is within. `lower` cuts only into a
/// chunk of its own value, the only one that can hold members below it being the scan's first.
fn cut(
    members: &[u64],
    tail: &PostingKey,
    lower: &Bound<PostingKey>,
    upper: &Bound<PostingKey>,
) -> (usize, usize, bool) {
    let start = match lower {
        Bound::Included(bound) if same_value(tail, bound) => {
            members.partition_point(|&m| m < member(bound))
        }
        Bound::Excluded(bound) if same_value(tail, bound) => {
            members.partition_point(|&m| m <= member(bound))
        }
        _ => 0,
    };
    let (end, past_upper) = match upper {
        Bound::Included(bound) if tail > bound => (
            if same_value(tail, bound) {
                members.partition_point(|&m| m <= member(bound))
            } else {
                0
            },
            true,
        ),
        Bound::Excluded(bound) if tail >= bound => (
            if same_value(tail, bound) {
                members.partition_point(|&m| m < member(bound))
            } else {
                0
            },
            true,
        ),
        _ => (members.len(), false),
    };
    (start, end.max(start), past_upper)
}

/// The vertex posting set over chunked per-value lists.
pub(crate) struct PostingLists<M: Memory> {
    chunks: BTreeMap<Chunk, (), M>,
}

impl<M: Memory> PostingLists<M> {
    pub(crate) fn init(memory: M) -> Self {
        Self {
            chunks: BTreeMap::init(memory),
        }
    }

    /// The first chunk ending at or after `key`, when it lists `key`'s value: the chunk `key`
    /// belongs in, if any of its value does.
    fn chunk_of(&self, key: &PostingKey) -> Option<Chunk> {
        let chunk = self
            .chunks
            .range((Bound::Included(Chunk::probe(key.clone())), Bound::Unbounded))
            .next()?
            .into_pair()
            .0;
        same_value(&chunk.tail, key).then_some(chunk)
    }

    /// Replaces `old` with the chunk of `members`: none when empty, two halves past the limit.
    fn rewrite(&mut self, old: &Chunk, members: &[u64]) {
        self.chunks.remove(old);
        if members.is_empty() {
            return;
        }
        if members.len() <= CHUNK_MEMBERS {
            self.chunks.insert(Chunk::of(&old.tail, members), ());
        } else {
            let (low, high) = members.split_at(members.len() / 2);
            self.chunks.insert(Chunk::of(&old.tail, low), ());
            self.chunks.insert(Chunk::of(&old.tail, high), ());
        }
    }

    /// Adds `key`; `false` when it was already present.
    pub(crate) fn insert(&mut self, key: PostingKey) -> bool {
        let added = member(&key);
        if let Some(chunk) = self.chunk_of(&key) {
            let mut members = chunk.members();
            let Err(at) = members.binary_search(&added) else {
                return false;
            };
            members.insert(at, added);
            self.rewrite(&chunk, &members);
            return true;
        }
        // `key` follows every posting of its value: append to the value's last chunk while it
        // has room, so a list built in ascending order packs.
        let last = self
            .chunks
            .range(..Chunk::probe(key.clone()))
            .next_back()
            .map(|entry| entry.into_pair().0)
            .filter(|last| same_value(&last.tail, &key) && last.before_count() + 1 < CHUNK_MEMBERS);
        match last {
            Some(last) => {
                let mut members = last.members();
                members.push(added);
                self.rewrite(&last, &members);
            }
            None => {
                self.chunks.insert(Chunk::probe(key), ());
            }
        }
        true
    }

    /// Removes `key`; `false` when it was absent.
    pub(crate) fn remove(&mut self, key: &PostingKey) -> bool {
        let Some(chunk) = self.chunk_of(key) else {
            return false;
        };
        let mut members = chunk.members();
        let Ok(at) = members.binary_search(&member(key)) else {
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
        (lower, upper): (Bound<PostingKey>, Bound<PostingKey>),
        budget: u32,
        matches: impl Fn(&PostingKey) -> bool,
    ) -> Sweep<PostingKey> {
        let mut sweep = Sweep {
            examined: 0,
            removed: 0,
            last: None,
            exhausted: true,
        };
        let mut lower = lower;
        let mut changed: Vec<(Chunk, Vec<u64>)> = Vec::new();
        loop {
            // The tree cannot change under its iterator: the changes of up to `SWEEP_BATCH`
            // chunks are held, applied, and the scan reopened after the last posting examined.
            let mut reopen = false;
            for entry in self.chunks.range((chunk_lower(&lower), Bound::Unbounded)) {
                let chunk = entry.into_pair().0;
                let members = chunk.members();
                let (start, end, past_upper) = cut(
                    &members,
                    &chunk.tail,
                    &std::mem::replace(&mut lower, Bound::Unbounded),
                    &upper,
                );
                let left = (budget - sweep.examined) as usize;
                if start < end && left == 0 {
                    sweep.exhausted = false;
                    break;
                }
                let stop = start + (end - start).min(left);
                let mut probe = chunk.tail.clone();
                let mut kept = Vec::with_capacity(members.len());
                kept.extend_from_slice(&members[..start]);
                for &at in &members[start..stop] {
                    probe.shard_id = ShardId::new((at >> 32) as u32);
                    probe.vertex_id = at as u32;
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
                    changed.push((Chunk::probe(chunk.tail), kept));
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

    pub(crate) fn contains(&self, key: &PostingKey) -> bool {
        self.chunk_of(key)
            .is_some_and(|chunk| chunk.holds(member(key)))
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
        self.chunks.clear_new();
    }

    /// Every posting within `range`, in [`PostingKey`] order.
    pub(crate) fn range<R: RangeBounds<PostingKey>>(&self, range: R) -> ListRange<'_, M> {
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
pub(crate) struct ListRange<'a, M: Memory> {
    chunks: ic_stable_structures::btreemap::Iter<'a, Chunk, (), M>,
    lower: Bound<PostingKey>,
    upper: Bound<PostingKey>,
    current: Option<(PostingKey, Vec<u64>, usize, usize)>,
    done: bool,
}

impl<M: Memory> Iterator for ListRange<'_, M> {
    type Item = PostingKey;

    fn next(&mut self) -> Option<PostingKey> {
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
            if chunk.gaps.is_empty() {
                // One posting: the chunk's own key, yielded as it is.
                let posting = chunk.tail;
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
            let (start, end, past_upper) = cut(
                &members,
                &chunk.tail,
                &std::mem::replace(&mut self.lower, Bound::Unbounded),
                &self.upper,
            );
            self.done = past_upper;
            self.current = Some((chunk.tail, members, start, end));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gleaph_graph_kernel::index::PhysicalIndexId;
    use crate::facade::stable::OrderedKeySet;
    use ic_stable_structures::{BTreeSet, VectorMemory};

    fn key(index: u64, value: &[u8], shard: u32, vertex: u32) -> PostingKey {
        PostingKey {
            physical_index_id: PhysicalIndexId::new(index).unwrap(),
            property_id: 7,
            value: value.to_vec(),
            shard_id: ShardId::new(shard),
            vertex_id: vertex,
        }
    }

    /// Drives the lists and a reference `BTreeSet` through the same operations.
    #[test]
    fn lists_answer_like_a_set_of_posting_keys() {
        let mut lists = PostingLists::init(VectorMemory::default());
        let mut model = BTreeSet::init(VectorMemory::default());
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let values: [&[u8]; 4] = [b"", b"a", b"ab", b"b"];
        let random_key = |next: &mut dyn FnMut() -> u64| {
            key(
                1 + next() % 2,
                values[(next() % 4) as usize],
                (next() % 3) as u32,
                (next() % 600) as u32,
            )
        };
        for step in 0..20_000 {
            let k = random_key(&mut next);
            match next() % 10 {
                0..=5 => assert_eq!(lists.insert(k.clone()), model.insert(k), "insert at {step}"),
                6..=8 => assert_eq!(lists.remove(&k), model.remove(&k), "remove at {step}"),
                _ => assert_eq!(lists.contains(&k), model.contains(&k), "contains at {step}"),
            }
            if step % 2_000 == 1_999 {
                let a = random_key(&mut next);
                let b = random_key(&mut next);
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                // A bounded sweep removing every odd vertex in a random span.
                let budget = (next() % 400) as u32;
                let range = (Bound::Excluded(lo), Bound::Included(hi));
                let odd = |key: &PostingKey| key.vertex_id % 2 == 1;
                let want = model.sweep(range.clone(), budget, odd);
                let got = lists.sweep(range, budget, odd);
                assert_eq!(
                    (got.examined, got.removed, got.last, got.exhausted),
                    (want.examined, want.removed, want.last, want.exhausted),
                    "sweep at {step}"
                );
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
        }
        assert_eq!(lists.len(), model.len());
        // Chunks stay within the limit and disjoint, each ordered after the last.
        let mut previous: Option<PostingKey> = None;
        for chunk in lists.chunks.iter().map(|entry| entry.into_pair().0) {
            assert!(chunk.before_count() < CHUNK_MEMBERS);
            let members = chunk.members();
            assert!(members.windows(2).all(|pair| pair[0] < pair[1]));
            let first = posting(&chunk.tail, members[0]);
            if let Some(previous) = previous {
                assert!(previous < first);
            }
            previous = Some(chunk.tail);
        }
        lists.clear();
        assert_eq!(lists.range(..).count(), 0);
    }

    #[test]
    fn chunks_round_trip_and_a_single_posting_keeps_its_key_bytes() {
        let tail = key(1, b"value", 7, 0xFFFF_FFFF);
        let single = Chunk::probe(tail.clone());
        assert_eq!(
            single.encode(),
            tail.encode(),
            "a one-member chunk is the plain key"
        );
        let members = [
            0,
            (2 << 32) | 10,
            (2 << 32) | 200,
            (7 << 32) | 3,
            member(&tail),
        ];
        let chunk = Chunk::of(&tail, &members);
        let decoded = Chunk::from_bytes(chunk.to_bytes());
        assert_eq!(decoded.tail, tail);
        assert_eq!(decoded.members(), members);
        assert!(members.iter().all(|&m| decoded.holds(m)));
        assert!(!decoded.holds(1) && !decoded.holds((2 << 32) | 11));
    }
}
