//! Per-vertex edge postings (ADR 0173): each owner's outgoing edges of a label, ordered by an
//! edge property, kept on the shard beside the edges.
//!
//! A posting lists under `(physical index, owner, value)` and its member is `target << 32 |
//! rank`, so the chunked [`PostingLists`] front-codes a run of one owner's postings. An edge
//! without the property is posted with [`PostedValue::Null`], which orders above every value, so
//! `ORDER BY r.p DESC` (NULLs first) and `ASC` (NULLs last) both read one owner's range in its
//! own order.
//!
//! Struct-`Ord`-governed LE key: the encoded bytes are not the ordering source;
//! [`ListKey::cmp_encoded`] reads the fields in place in the derived `Ord`'s order.

use gleaph_graph_kernel::bytes::{bytes_cmp, bytes_eq};
use gleaph_graph_kernel::index::PhysicalIndexId;
use gleaph_posting_lists::{ListKey, OrderedKeySet, PostingLists};
use ic_stable_structures::storable::Bound as StorableBound;
use ic_stable_structures::{BTreeMap as StableBTreeMap, Memory, Storable};
use leaph_gql_planner::plan::KeyOrder;
use std::borrow::Cow;
use std::cmp::Ordering;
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
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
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

/// Bytes before the value: the physical index id (8), the owner (4), the value length (4).
const HEAD: usize = 16;
/// The value length that marks [`PostedValue::Null`]; no value is this long.
const NULL_LEN: u32 = u32::MAX;
/// Bytes of the member after the value: the target and the rank.
const MEMBER: usize = 8;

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

/// The encoded value: `None` for `NULL`, else its bytes.
#[inline]
fn encoded_value(bytes: &[u8]) -> Option<&[u8]> {
    let len = le_u32(bytes, 12);
    (len != NULL_LEN).then(|| &bytes[HEAD..HEAD + len as usize])
}

/// Where the value ends in an encoded key.
#[inline]
fn value_end(bytes: &[u8]) -> usize {
    HEAD + encoded_value(bytes).map_or(0, <[u8]>::len)
}

impl ListKey for PerVertexEdgeKey {
    type Member = u64;

    fn encode(&self) -> Vec<u8> {
        let value: &[u8] = match &self.value {
            PostedValue::Value(bytes) => bytes,
            PostedValue::Null => &[],
        };
        let len = match &self.value {
            PostedValue::Value(bytes) => {
                u32::try_from(bytes.len()).expect("index value key fits u32")
            }
            PostedValue::Null => NULL_LEN,
        };
        let mut out = Vec::with_capacity(HEAD + value.len() + MEMBER);
        out.extend_from_slice(&self.physical_index_id.raw().to_le_bytes());
        out.extend_from_slice(&self.owner.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(value);
        out.extend_from_slice(&self.target.to_le_bytes());
        out.extend_from_slice(&self.rank.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < HEAD + MEMBER {
            return None;
        }
        let end = HEAD
            .checked_add(match le_u32(bytes, 12) {
                NULL_LEN => 0,
                len => usize::try_from(len).ok()?,
            })
            .filter(|end| end.checked_add(MEMBER) == Some(bytes.len()))?;
        Some(Self::decode_owned(bytes[..end + MEMBER].to_vec()))
    }

    fn member(&self) -> u64 {
        (u64::from(self.target) << 32) | u64::from(self.rank)
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::as_conversions,
        reason = "the member packs two u32 halves"
    )]
    fn set_member(&mut self, member: u64) {
        self.target = (member >> 32) as u32;
        self.rank = member as u32;
    }

    fn same_list(&self, other: &Self) -> bool {
        self.physical_index_id == other.physical_index_id
            && self.owner == other.owner
            && match (&self.value, &other.value) {
                (PostedValue::Value(a), PostedValue::Value(b)) => bytes_eq(a, b),
                (PostedValue::Null, PostedValue::Null) => true,
                (PostedValue::Value(_), PostedValue::Null)
                | (PostedValue::Null, PostedValue::Value(_)) => false,
            }
    }

    #[inline]
    fn tail_len(bytes: &[u8]) -> usize {
        value_end(bytes) + MEMBER
    }

    #[inline]
    fn cmp_encoded(a: &[u8], b: &[u8]) -> Ordering {
        le_u64(a, 0)
            .cmp(&le_u64(b, 0))
            .then_with(|| le_u32(a, 8).cmp(&le_u32(b, 8)))
            .then_with(|| match (encoded_value(a), encoded_value(b)) {
                (Some(a), Some(b)) => bytes_cmp(a, b),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            })
            .then_with(|| {
                let (a_at, b_at) = (value_end(a), value_end(b));
                le_u32(a, a_at)
                    .cmp(&le_u32(b, b_at))
                    .then_with(|| le_u32(a, a_at + 4).cmp(&le_u32(b, b_at + 4)))
            })
    }

    #[inline]
    fn list_len(key: &[u8]) -> usize {
        key.len() - MEMBER
    }

    #[inline]
    fn member_encoded(key: &[u8]) -> u64 {
        let at = key.len() - MEMBER;
        (u64::from(le_u32(key, at)) << 32) | u64::from(le_u32(key, at + 4))
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::as_conversions,
        reason = "the member packs two u32 halves"
    )]
    fn set_member_encoded(key: &mut [u8], member: u64) {
        let at = key.len() - MEMBER;
        key[at..at + 4].copy_from_slice(&((member >> 32) as u32).to_le_bytes());
        key[at + 4..].copy_from_slice(&(member as u32).to_le_bytes());
    }

    fn decode_owned(mut bytes: Vec<u8>) -> Self {
        let end = value_end(&bytes);
        let physical_index_id =
            PhysicalIndexId::new(le_u64(&bytes, 0)).expect("per-vertex posting: physical index id");
        let owner = le_u32(&bytes, 8);
        let target = le_u32(&bytes, end);
        let rank = le_u32(&bytes, end + 4);
        let value = if le_u32(&bytes, 12) == NULL_LEN {
            PostedValue::Null
        } else {
            bytes.truncate(end);
            bytes.drain(..HEAD);
            PostedValue::Value(bytes)
        };
        Self {
            physical_index_id,
            owner,
            value,
            target,
            rank,
        }
    }
}

/// The first key `owner` can have in index `physical_index_id`.
fn lowest_of(physical_index_id: PhysicalIndexId, owner: u32) -> PerVertexEdgeKey {
    PerVertexEdgeKey {
        physical_index_id,
        owner,
        value: PostedValue::Value(Vec::new()),
        target: 0,
        rank: 0,
    }
}

/// The last key `owner` can have in index `physical_index_id`.
fn highest_of(physical_index_id: PhysicalIndexId, owner: u32) -> PerVertexEdgeKey {
    PerVertexEdgeKey {
        physical_index_id,
        owner,
        value: PostedValue::Null,
        target: u32::MAX,
        rank: u32::MAX,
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

/// The per-vertex edge postings of every per-vertex edge index on this shard.
pub(crate) struct PerVertexEdgePostings<M: Memory> {
    lists: PostingLists<PerVertexEdgeKey, M>,
}

impl<M: Memory> PerVertexEdgePostings<M> {
    pub(crate) fn init(memory: M) -> Self {
        Self {
            lists: PostingLists::init(memory),
        }
    }

    /// Posts `key`; `false` when it was posted already.
    pub(crate) fn insert(&mut self, key: PerVertexEdgeKey) -> bool {
        self.lists.insert(key)
    }

    /// Takes `key` away; `false` when it was not posted.
    pub(crate) fn remove(&mut self, key: &PerVertexEdgeKey) -> bool {
        self.lists.remove(key)
    }

    /// Moves `key` to `rank`, when it is posted.
    pub(crate) fn rerank(&mut self, key: &PerVertexEdgeKey, rank: u32) {
        if self.lists.remove(key) {
            self.lists.insert(PerVertexEdgeKey {
                rank,
                ..key.clone()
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
        let lowest = Bound::Included(lowest_of(physical_index_id, owner));
        let highest = Bound::Included(highest_of(physical_index_id, owner));
        let resume = after.map(|edge| {
            Bound::Excluded(PerVertexEdgeKey {
                physical_index_id,
                owner,
                value: edge.value.clone(),
                target: edge.target,
                rank: edge.rank,
            })
        });
        let posted = |key: PerVertexEdgeKey| PostedEdge {
            value: key.value,
            target: key.target,
            rank: key.rank,
        };
        match order {
            KeyOrder::Ascending => Box::new(
                self.lists
                    .range((resume.unwrap_or(lowest), highest))
                    .map(posted),
            ),
            KeyOrder::Descending => Box::new(
                self.lists
                    .range_back((lowest, resume.unwrap_or(highest)))
                    .map(posted),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ic_stable_structures::DefaultMemoryImpl;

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

    const VALUES: [&[u8]; 4] = [b"", b"a", b"ab", b"b"];

    /// Keys over few indexes, owners and values, so lists share prefixes and collide often.
    #[expect(clippy::as_conversions, reason = "small test draws")]
    fn arbitrary(next: &mut dyn FnMut() -> u64) -> PerVertexEdgeKey {
        let value = (next() % 5 != 0).then(|| VALUES[(next() % 4) as usize]);
        key(
            1 + next() % 2,
            (next() % 3) as u32,
            value,
            (next() % 40) as u32,
            (next() % 3) as u32,
        )
    }

    impl Storable for PerVertexEdgeKey {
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
        gleaph_posting_lists::testing::lists_answer_like_a_set(arbitrary, |key| key.rank == 1);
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
