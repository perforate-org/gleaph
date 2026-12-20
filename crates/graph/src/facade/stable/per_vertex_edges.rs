//! Per-vertex edge postings (ADR 0173): each owner's outgoing edges of a label, ordered by an
//! edge property, kept on the shard beside the edges.
//!
//! A value's index key bytes split into a *shape* and a 64-bit word ([`Shape`]): an integer is
//! its own word, and any other key is its last eight bytes (fewer for a shorter key) after a
//! prefix the shape names. A posting lists under `(physical index, owner, shape)` and its member
//! is `(word, target, rank)`, so one owner's edges whose values share a shape, such as every
//! timestamp of this century, are one list: [`PostingLists`] packs each as the step of its word
//! and its target, a few bytes. An edge without the property is posted under [`Shape::Null`],
//! which orders above every value. A read merges the owner's lists by their values, so
//! `ORDER BY r.p DESC` (NULLs first) and `ASC` (NULLs last) both read one owner's postings in
//! their own order.
//!
//! Struct-`Ord`-governed LE key: the encoded bytes are not the ordering source;
//! [`ListKey::cmp_encoded`] reads the fields in place in the derived `Ord`'s order.

use gleaph_graph_kernel::bytes::{bytes_cmp, bytes_eq};
use gleaph_graph_kernel::index::PhysicalIndexId;
use gleaph_posting_lists::{ListKey, OrderedKeySet, PostingLists, Valued};
use ic_stable_structures::storable::Bound as StorableBound;
use ic_stable_structures::{BTreeMap as StableBTreeMap, Memory, Storable};
use leaph_gql::Value;
use leaph_gql_planner::plan::KeyOrder;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::iter::Peekable;
use std::ops::Bound;

/// The value an edge is posted under.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum PostedValue {
    /// The property's order-preserving index key bytes.
    Value(Vec<u8>),
    /// The edge has no value for the property; orders above every value.
    Null,
}

/// One edge in a per-vertex edge index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PerVertexEdgeKey {
    pub(crate) physical_index_id: PhysicalIndexId,
    /// Shard-local id of the edge's source, whose home copy holds the edge.
    pub(crate) owner: u32,
    pub(crate) value: PostedValue,
    /// The edge's other end as a raw `VertexRef`.
    pub(crate) target: u32,
    /// The edge's rank among its parallel edges; changes when the edge moves.
    pub(crate) rank: u32,
}

/// How a posted value splits into the list it posts under and a 64-bit word; joining the two
/// gives the value's bytes back exactly. Within one shape the word orders as the bytes do.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Shape {
    /// An integer's key: the word is the integer with its sign bit flipped.
    Integer,
    /// `prefix` then `width` bytes (eight, or the whole key when shorter), the word big-endian.
    Tail { width: u8, prefix: Vec<u8> },
    /// No value; the word is 0.
    Null,
}

/// The index key of the integer `word` names.
fn integer_key(word: u64) -> Vec<u8> {
    let integer = i64::from_ne_bytes((word ^ (1 << 63)).to_ne_bytes());
    crate::property::sortable_index_key(&Value::Int64(integer))
        .expect("an integer has an index key")
}

/// The integer whose index key `bytes` are, read from the key's decimal digits and confirmed by
/// encoding it again.
fn integer_of(bytes: &[u8]) -> Option<i64> {
    let digits = |bytes: &[u8]| -> Option<u64> {
        let (&end, digits) = bytes.get(4..)?.split_last()?;
        (end == 0 && !digits.is_empty() && digits.len() <= 19).then_some(())?;
        digits.iter().try_fold(0_u64, |sum, &digit| {
            digit
                .is_ascii_digit()
                .then(|| sum * 10 + u64::from(digit - b'0'))
        })
    };
    let integer = match bytes {
        [_, 0x02, rest @ ..] => i64::try_from(digits(rest)?).ok()?,
        [_, 0x00, rest @ ..] => {
            let flipped: Vec<u8> = rest.iter().map(|byte| !byte).collect();
            i64::try_from(digits(&flipped)?).ok()?.checked_neg()?
        }
        _ => 0,
    };
    let word = u64::from_ne_bytes(integer.to_ne_bytes()) ^ (1 << 63);
    bytes_eq(&integer_key(word), bytes).then_some(integer)
}

impl Shape {
    /// The shape and word `value` splits into.
    fn split(value: &PostedValue) -> (Self, u64) {
        let PostedValue::Value(bytes) = value else {
            return (Self::Null, 0);
        };
        if let Some(integer) = integer_of(bytes) {
            return (
                Self::Integer,
                u64::from_ne_bytes(integer.to_ne_bytes()) ^ (1 << 63),
            );
        }
        let width = bytes.len().min(8);
        let (prefix, tail) = bytes.split_at(bytes.len() - width);
        let mut word = [0; 8];
        word[8 - width..].copy_from_slice(tail);
        (
            Self::Tail {
                width: u8::try_from(width).expect("at most eight"),
                prefix: prefix.to_vec(),
            },
            u64::from_be_bytes(word),
        )
    }

    /// The value `word` names in this shape.
    fn join(&self, word: u64) -> PostedValue {
        match self {
            Self::Integer => PostedValue::Value(integer_key(word)),
            Self::Tail { width, prefix } => {
                let mut bytes = prefix.clone();
                bytes.extend_from_slice(&word.to_be_bytes()[8 - usize::from(*width)..]);
                PostedValue::Value(bytes)
            }
            Self::Null => PostedValue::Null,
        }
    }

    /// The highest word of this shape.
    fn top(&self) -> u64 {
        match self {
            Self::Integer => u64::MAX,
            Self::Tail { width, .. } => u64::MAX >> (64 - 8 * u32::from(*width)).min(63),
            Self::Null => 0,
        }
    }

    /// The lowest word whose value is at or above `value`, if any.
    fn ceiling(&self, value: &PostedValue) -> Option<u64> {
        if self.join(self.top()) < *value {
            return None;
        }
        let (mut low, mut high) = (0, self.top());
        while low < high {
            let middle = low + (high - low) / 2;
            if self.join(middle) < *value {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        Some(low)
    }
}

/// A posting as stored: its list, `(index, owner, shape)`, and its member.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Posting {
    physical_index_id: PhysicalIndexId,
    owner: u32,
    shape: Shape,
    member: Valued,
}

impl Posting {
    fn of(key: &PerVertexEdgeKey) -> Self {
        let (shape, word) = Shape::split(&key.value);
        Self {
            physical_index_id: key.physical_index_id,
            owner: key.owner,
            shape,
            member: Valued::new(word, key.target, key.rank),
        }
    }

    fn edge(self) -> PostedEdge {
        PostedEdge {
            value: self.shape.join(self.member.word()),
            target: self.member.target(),
            rank: self.member.rank(),
        }
    }
}

/// Shape tags, in `Shape`'s order.
const INTEGER: u8 = 0;
const TAIL: u8 = 1;
const NULL: u8 = 2;
/// Bytes before the shape: the physical index id (8) and the owner (4).
const HEAD: usize = 12;
/// Bytes of a tail shape before its prefix: the tag, the width and the prefix length (2).
const TAIL_HEAD: usize = 4;
/// Bytes of the member: the word (8), the target (4) and the rank (4).
const MEMBER: usize = 16;

#[inline]
fn le_u16(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

#[inline]
fn le_u32(bytes: &[u8], at: usize) -> u32 {
    let mut word = [0; 4];
    word.copy_from_slice(&bytes[at..at + 4]);
    u32::from_le_bytes(word)
}

#[inline]
fn le_u64(bytes: &[u8], at: usize) -> u64 {
    let mut word = [0; 8];
    word.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(word)
}

/// Where the shape ends and the member starts in an encoded key.
#[inline]
fn shape_end(bytes: &[u8]) -> usize {
    if bytes[HEAD] == TAIL {
        HEAD + TAIL_HEAD + usize::from(le_u16(bytes, HEAD + 2))
    } else {
        HEAD + 1
    }
}

#[inline]
fn member_at(bytes: &[u8], at: usize) -> Valued {
    Valued::new(
        le_u64(bytes, at),
        le_u32(bytes, at + 8),
        le_u32(bytes, at + 12),
    )
}

impl ListKey for Posting {
    type Member = Valued;

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEAD + TAIL_HEAD + MEMBER + 8);
        out.extend_from_slice(&self.physical_index_id.raw().to_le_bytes());
        out.extend_from_slice(&self.owner.to_le_bytes());
        match &self.shape {
            Shape::Integer => out.push(INTEGER),
            Shape::Tail { width, prefix } => {
                out.push(TAIL);
                out.push(*width);
                out.extend_from_slice(
                    &u16::try_from(prefix.len())
                        .expect("an index key fits u16")
                        .to_le_bytes(),
                );
                out.extend_from_slice(prefix);
            }
            Shape::Null => out.push(NULL),
        }
        out.extend_from_slice(&self.member.word().to_le_bytes());
        out.extend_from_slice(&self.member.target().to_le_bytes());
        out.extend_from_slice(&self.member.rank().to_le_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let end = match *bytes.get(HEAD)? {
            INTEGER | NULL => HEAD + 1,
            TAIL => {
                let width = *bytes.get(HEAD + 1)?;
                let len = u16::from_le_bytes([*bytes.get(HEAD + 2)?, *bytes.get(HEAD + 3)?]);
                (1..=8)
                    .contains(&width)
                    .then_some(HEAD + TAIL_HEAD + usize::from(len))?
            }
            _ => return None,
        };
        (end.checked_add(MEMBER) == Some(bytes.len())).then_some(())?;
        PhysicalIndexId::new(le_u64(bytes, 0))?;
        Some(Self::decode_owned(bytes.to_vec()))
    }

    fn member(&self) -> Valued {
        self.member
    }

    fn set_member(&mut self, member: Valued) {
        self.member = member;
    }

    fn same_list(&self, other: &Self) -> bool {
        self.physical_index_id == other.physical_index_id
            && self.owner == other.owner
            && self.shape == other.shape
    }

    #[inline]
    fn tail_len(bytes: &[u8]) -> usize {
        shape_end(bytes) + MEMBER
    }

    #[inline]
    fn cmp_encoded(a: &[u8], b: &[u8]) -> Ordering {
        le_u64(a, 0)
            .cmp(&le_u64(b, 0))
            .then_with(|| le_u32(a, 8).cmp(&le_u32(b, 8)))
            .then_with(|| a[HEAD].cmp(&b[HEAD]))
            .then_with(|| {
                if a[HEAD] == TAIL {
                    a[HEAD + 1].cmp(&b[HEAD + 1]).then_with(|| {
                        bytes_cmp(
                            &a[HEAD + TAIL_HEAD..shape_end(a)],
                            &b[HEAD + TAIL_HEAD..shape_end(b)],
                        )
                    })
                } else {
                    Ordering::Equal
                }
            })
            .then_with(|| member_at(a, shape_end(a)).cmp(&member_at(b, shape_end(b))))
    }

    #[inline]
    fn list_len(key: &[u8]) -> usize {
        key.len() - MEMBER
    }

    #[inline]
    fn member_encoded(key: &[u8]) -> Valued {
        member_at(key, key.len() - MEMBER)
    }

    fn set_member_encoded(key: &mut [u8], member: Valued) {
        let at = key.len() - MEMBER;
        key[at..at + 8].copy_from_slice(&member.word().to_le_bytes());
        key[at + 8..at + 12].copy_from_slice(&member.target().to_le_bytes());
        key[at + 12..].copy_from_slice(&member.rank().to_le_bytes());
    }

    fn decode_owned(mut bytes: Vec<u8>) -> Self {
        let end = shape_end(&bytes);
        let physical_index_id =
            PhysicalIndexId::new(le_u64(&bytes, 0)).expect("per-vertex posting: physical index id");
        let owner = le_u32(&bytes, 8);
        let member = member_at(&bytes, end);
        let shape = match bytes[HEAD] {
            INTEGER => Shape::Integer,
            TAIL => {
                let width = bytes[HEAD + 1];
                bytes.truncate(end);
                bytes.drain(..HEAD + TAIL_HEAD);
                Shape::Tail {
                    width,
                    prefix: bytes,
                }
            }
            _ => Shape::Null,
        };
        Self {
            physical_index_id,
            owner,
            shape,
            member,
        }
    }
}

/// The first posting `owner` can have in index `physical_index_id`.
fn lowest_of(physical_index_id: PhysicalIndexId, owner: u32) -> Posting {
    Posting {
        physical_index_id,
        owner,
        shape: Shape::Integer,
        member: Valued::new(0, 0, 0),
    }
}

/// The last posting `owner` can have in index `physical_index_id`.
fn highest_of(physical_index_id: PhysicalIndexId, owner: u32) -> Posting {
    Posting {
        physical_index_id,
        owner,
        shape: Shape::Null,
        member: Valued::new(u64::MAX, u32::MAX, u32::MAX),
    }
}

/// How far a per-vertex edge index has posted the edges its shard held when it was created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PerVertexBuild {
    /// Owners below `next_owner` are posted; writes keep every edge they touch posted.
    Building { next_owner: u32 },
    /// Every edge is posted, so a read can rely on the index.
    Built,
}

impl Storable for PerVertexBuild {
    const BOUND: StorableBound = StorableBound::Bounded {
        max_size: 5,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.into_bytes())
    }

    fn into_bytes(self) -> Vec<u8> {
        let (tag, next_owner) = match self {
            Self::Building { next_owner } => (0, next_owner),
            Self::Built => (1, 0),
        };
        let mut out = vec![tag];
        out.extend_from_slice(&next_owner.to_le_bytes());
        out
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        match bytes.first() {
            Some(0) => Self::Building {
                next_owner: le_u32(&bytes, 1),
            },
            Some(1) => Self::Built,
            _ => panic!("per-vertex build: unknown state"),
        }
    }
}

/// Each per-vertex edge index's build on this shard, by physical index id.
pub(crate) struct PerVertexBuilds<M: Memory> {
    builds: StableBTreeMap<u64, PerVertexBuild, M>,
}

impl<M: Memory> PerVertexBuilds<M> {
    pub(crate) fn init(memory: M) -> Self {
        Self {
            builds: StableBTreeMap::init(memory),
        }
    }

    pub(crate) fn get(&self, physical_index_id: PhysicalIndexId) -> Option<PerVertexBuild> {
        self.builds.get(&physical_index_id.raw())
    }

    pub(crate) fn set(&mut self, physical_index_id: PhysicalIndexId, build: PerVertexBuild) {
        self.builds.insert(physical_index_id.raw(), build);
    }

    pub(crate) fn forget(&mut self, physical_index_id: PhysicalIndexId) {
        self.builds.remove(&physical_index_id.raw());
    }
}

/// One edge a per-vertex range read yields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PostedEdge {
    pub(crate) value: PostedValue,
    pub(crate) target: u32,
    pub(crate) rank: u32,
}

impl PostedEdge {
    /// Orders as the index orders its postings: by value, then target, then rank.
    fn cmp_posted(&self, other: &Self) -> Ordering {
        self.value
            .cmp(&other.value)
            .then(self.target.cmp(&other.target))
            .then(self.rank.cmp(&other.rank))
    }
}

/// One owner's lists read in `order` as one stream, each list already in that order.
struct Merged<'a> {
    lists: Vec<Peekable<Box<dyn Iterator<Item = PostedEdge> + 'a>>>,
    order: KeyOrder,
}

impl Iterator for Merged<'_> {
    type Item = PostedEdge;

    fn next(&mut self) -> Option<PostedEdge> {
        let mut first: Option<(usize, &PostedEdge)> = None;
        for (at, list) in self.lists.iter_mut().enumerate() {
            let Some(edge) = list.peek() else { continue };
            let earlier = first.is_none_or(|(_, best)| {
                let ordering = edge.cmp_posted(best);
                match self.order {
                    KeyOrder::Ascending => ordering.is_lt(),
                    KeyOrder::Descending => ordering.is_gt(),
                }
            });
            if earlier {
                first = Some((at, edge));
            }
        }
        let (at, _) = first?;
        self.lists.get_mut(at)?.next()
    }
}

/// The per-vertex edge postings of every per-vertex edge index on this shard.
pub(crate) struct PerVertexEdgePostings<M: Memory> {
    lists: PostingLists<Posting, M>,
}

impl<M: Memory> PerVertexEdgePostings<M> {
    pub(crate) fn init(memory: M) -> Self {
        Self {
            lists: PostingLists::init(memory),
        }
    }

    /// Posts `key`; `false` when it was posted already.
    pub(crate) fn insert(&mut self, key: PerVertexEdgeKey) -> bool {
        self.lists.insert(Posting::of(&key))
    }

    /// Takes `key` away; `false` when it was not posted.
    pub(crate) fn remove(&mut self, key: &PerVertexEdgeKey) -> bool {
        self.lists.remove(&Posting::of(key))
    }

    /// Moves `key` to `rank`, when it is posted.
    pub(crate) fn rerank(&mut self, key: &PerVertexEdgeKey, rank: u32) {
        let posting = Posting::of(key);
        if self.lists.remove(&posting) {
            let member = posting.member;
            self.lists.insert(Posting {
                member: Valued::new(member.word(), member.target(), rank),
                ..posting
            });
        }
    }

    /// Removes up to `budget` postings of index `physical_index_id`, from its first; `true` once
    /// none is left.
    pub(crate) fn purge(&mut self, physical_index_id: PhysicalIndexId, budget: u32) -> bool {
        let sweep = self.lists.sweep(
            (
                Bound::Included(lowest_of(physical_index_id, 0)),
                Bound::Included(highest_of(physical_index_id, u32::MAX)),
            ),
            budget,
            |_| true,
        );
        sweep.resume_after().is_none()
    }

    /// The shapes `owner`'s postings in index `physical_index_id` list under, one B-tree step
    /// each.
    fn shapes(&self, physical_index_id: PhysicalIndexId, owner: u32) -> Vec<Shape> {
        let highest = Bound::Included(highest_of(physical_index_id, owner));
        let mut shapes: Vec<Shape> = Vec::new();
        let mut from = Bound::Included(lowest_of(physical_index_id, owner));
        while let Some(posting) = self.lists.range((from, highest.clone())).next() {
            from = Bound::Excluded(Posting {
                member: Valued::new(u64::MAX, u32::MAX, u32::MAX),
                ..posting.clone()
            });
            shapes.push(posting.shape);
        }
        shapes
    }

    /// `owner`'s edges in index `physical_index_id`, by value in `order` (`NULL` last when
    /// ascending, first when descending), then by target and rank the same way; past `after`
    /// when given, which resumes an earlier read.
    pub(crate) fn owner_edges(
        &self,
        physical_index_id: PhysicalIndexId,
        owner: u32,
        order: KeyOrder,
        after: Option<&PostedEdge>,
    ) -> Box<dyn Iterator<Item = PostedEdge> + '_> {
        let lists = self
            .shapes(physical_index_id, owner)
            .into_iter()
            .filter_map(|shape| {
                let at = |member| Posting {
                    physical_index_id,
                    owner,
                    shape: shape.clone(),
                    member,
                };
                let lowest = Bound::Included(at(Valued::new(0, 0, 0)));
                let highest = Bound::Included(at(Valued::new(shape.top(), u32::MAX, u32::MAX)));
                // Where `after` falls in this list: the first member past it either way.
                let past = after.map(|edge| match shape.ceiling(&edge.value) {
                    Some(word) if shape.join(word) == edge.value => Some(Bound::Excluded(at(
                        Valued::new(word, edge.target, edge.rank),
                    ))),
                    Some(word) => Some(match order {
                        KeyOrder::Ascending => Bound::Included(at(Valued::new(word, 0, 0))),
                        KeyOrder::Descending => Bound::Excluded(at(Valued::new(word, 0, 0))),
                    }),
                    None => None,
                });
                let list: Box<dyn Iterator<Item = PostedEdge> + '_> = match (order, past) {
                    (KeyOrder::Ascending, None) => {
                        Box::new(self.lists.range((lowest, highest)).map(Posting::edge))
                    }
                    (KeyOrder::Ascending, Some(None)) => return None,
                    (KeyOrder::Ascending, Some(Some(from))) => {
                        Box::new(self.lists.range((from, highest)).map(Posting::edge))
                    }
                    (KeyOrder::Descending, None | Some(None)) => {
                        Box::new(self.lists.range_back((lowest, highest)).map(Posting::edge))
                    }
                    (KeyOrder::Descending, Some(Some(to))) => {
                        Box::new(self.lists.range_back((lowest, to)).map(Posting::edge))
                    }
                };
                Some(list.peekable())
            })
            .collect();
        Box::new(Merged { lists, order })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ic_stable_structures::DefaultMemoryImpl;
    use leaph_gql::Value;

    fn key(
        index: u64,
        owner: u32,
        value: Option<&[u8]>,
        target: u32,
        rank: u32,
    ) -> PerVertexEdgeKey {
        PerVertexEdgeKey {
            physical_index_id: PhysicalIndexId::new(index).expect("index id"),
            owner,
            value: value.map_or(PostedValue::Null, |bytes| {
                PostedValue::Value(bytes.to_vec())
            }),
            target,
            rank,
        }
    }

    /// Index keys of every shape: integers, keys of eight bytes or more sharing a prefix, and
    /// short keys.
    fn values() -> Vec<Vec<u8>> {
        let mut values: Vec<Vec<u8>> = [-3_i64, 0, 7, 1_000, i64::MAX, i64::MIN]
            .into_iter()
            .map(|integer| {
                crate::property::sortable_index_key(&Value::Int64(integer)).expect("key")
            })
            .collect();
        for seconds in [0, 1, 300] {
            values.push(
                crate::property::sortable_index_key(&Value::ZonedDateTime(
                    1_766_000_000 + seconds,
                    0,
                    0,
                ))
                .expect("key"),
            );
        }
        values.extend([
            b"a".to_vec(),
            b"ab".to_vec(),
            b"abcdefghij".to_vec(),
            b"b".to_vec(),
        ]);
        values
    }

    /// Keys over few indexes, owners and values, so lists share prefixes and collide often.
    #[expect(clippy::as_conversions, reason = "small test draws")]
    fn arbitrary(next: &mut dyn FnMut() -> u64) -> Posting {
        let values = values();
        let value =
            (next() % 5 != 0).then(|| values[(next() % values.len() as u64) as usize].clone());
        Posting::of(&key(
            1 + next() % 2,
            (next() % 3) as u32,
            value.as_deref(),
            (next() % 40) as u32,
            (next() % 3) as u32,
        ))
    }

    #[test]
    fn shapes_give_their_values_back_and_order_as_the_bytes_do() {
        let mut values = values();
        values.push(crate::property::sortable_index_key(&Value::Float64(1.5)).expect("key"));
        values.push(crate::property::sortable_index_key(&Value::Text("abc".into())).expect("key"));
        for value in &values {
            let value = PostedValue::Value(value.clone());
            let (shape, word) = Shape::split(&value);
            assert_eq!(shape.join(word), value, "{shape:?}");
            assert!(word <= shape.top());
            assert_eq!(shape.ceiling(&value), Some(word));
        }
        let integer = |n| {
            Shape::split(&PostedValue::Value(
                crate::property::sortable_index_key(&Value::Int64(n)).expect("key"),
            ))
        };
        assert_eq!(integer(5).0, Shape::Integer);
        assert!(integer(-7).1 < integer(5).1);
        assert!(integer(i64::MIN).1 < integer(i64::MAX).1);
        // A value between two integers falls between their words.
        let half = PostedValue::Value(
            crate::property::sortable_index_key(&Value::Float64(1.5)).expect("key"),
        );
        assert_eq!(Shape::Integer.ceiling(&half), Some(integer(2).1));
        assert_eq!(Shape::Null.ceiling(&half), Some(0));
    }

    impl Storable for Posting {
        const BOUND: StorableBound = StorableBound::Unbounded;

        fn to_bytes(&self) -> Cow<'_, [u8]> {
            Cow::Owned(self.encode())
        }

        fn into_bytes(self) -> Vec<u8> {
            self.encode()
        }

        fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
            Self::decode(&bytes).expect("a key this test encoded")
        }
    }

    #[test]
    fn encoded_keys_order_and_round_trip_like_keys() {
        gleaph_posting_lists::testing::encoded_order_matches(arbitrary);
    }

    #[test]
    fn postings_answer_like_a_set() {
        gleaph_posting_lists::testing::lists_answer_like_a_set(arbitrary, |key| {
            key.member.rank() == 1
        });
    }

    #[test]
    fn null_orders_above_every_value_within_an_owner() {
        let mut postings = PerVertexEdgePostings::init(DefaultMemoryImpl::default());
        postings.insert(key(1, 7, None, 5, 0));
        postings.insert(key(1, 7, Some(&[9, 9]), 4, 0));
        postings.insert(key(1, 7, Some(&[1]), 3, 0));
        postings.insert(key(1, 7, Some(&[1]), 2, 1));
        // Other owners and indexes stay out of the range.
        postings.insert(key(1, 6, None, 1, 0));
        postings.insert(key(1, 8, Some(&[0]), 1, 0));
        postings.insert(key(2, 7, Some(&[0]), 1, 0));
        let index = PhysicalIndexId::new(1).expect("index id");
        let targets = |order| -> Vec<u32> {
            postings
                .owner_edges(index, 7, order, None)
                .map(|edge| edge.target)
                .collect()
        };
        assert_eq!(targets(KeyOrder::Ascending), [2, 3, 4, 5]);
        assert_eq!(targets(KeyOrder::Descending), [5, 4, 3, 2]);
        // A read resumes past the edge it stopped at, either way.
        let resumed = |order, after: PerVertexEdgeKey| -> Vec<u32> {
            let after = PostedEdge {
                value: after.value,
                target: after.target,
                rank: after.rank,
            };
            postings
                .owner_edges(index, 7, order, Some(&after))
                .map(|edge| edge.target)
                .collect()
        };
        assert_eq!(
            resumed(KeyOrder::Ascending, key(1, 7, Some(&[1]), 3, 0)),
            [4, 5]
        );
        assert_eq!(
            resumed(KeyOrder::Descending, key(1, 7, Some(&[9, 9]), 4, 0)),
            [3, 2]
        );
        assert_eq!(
            resumed(KeyOrder::Descending, key(1, 7, None, 5, 0)),
            [4, 3, 2]
        );

        postings.rerank(&key(1, 7, Some(&[1]), 2, 1), 0);
        assert_eq!(
            postings
                .owner_edges(index, 7, KeyOrder::Ascending, None)
                .next()
                .map(|edge| edge.rank),
            Some(0)
        );
    }
}
