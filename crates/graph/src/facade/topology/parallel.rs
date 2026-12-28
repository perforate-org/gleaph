//! A bucket's parallel edges to one other end, ranked: the one place that says what an edge's
//! rank is. The store keeps a node's edges to one end in no particular order and cannot tell two
//! of them with the same value apart, so an edge's rank is its place among those edges ordered by
//! value, equal values in any order (they are the same edge to every reader).

use core::ops::ControlFlow;

use lara_graph::low_level::{LabelEdges, LowLevel, LowLevelMut, Order};
use lara_graph::{Direction, NodeId};

use super::{Bucket, Memory, Store};

/// Where a ranked read finds a bucket's edges.
#[derive(Clone, Copy)]
pub(super) enum Source<'a, 'g> {
    /// The owner's bucket, looked up in the store.
    Lookup {
        graph: &'a Store,
        owner: NodeId,
        bucket: Bucket,
    },
    /// A bucket a walk of its owner's labels already found in `graph`, in `direction`.
    Found {
        graph: &'a Store,
        owner: NodeId,
        edges: &'a LabelEdges<'g, Memory>,
        direction: Direction,
    },
}

impl Source<'_, '_> {
    /// The bucket read.
    pub(super) fn bucket(self) -> Bucket {
        match self {
            Self::Lookup { bucket, .. } => bucket,
            Self::Found {
                edges, direction, ..
            } => Bucket {
                label: edges.label(),
                direction,
            },
        }
    }

    /// The width of the bucket's values, in bytes.
    fn width(self) -> usize {
        let graph = match self {
            Self::Lookup { graph, .. } | Self::Found { graph, .. } => graph,
        };
        width(graph, self.bucket())
    }

    /// The bucket's edges to `other` alone.
    fn group(self, other: NodeId) -> Group {
        let (Self::Lookup { graph, owner, .. } | Self::Found { graph, owner, .. }) = self;
        Group::read(graph, owner, self.bucket(), other)
    }

    /// Calls `f` with each other end from `from` on, ascending, and each edge's value, until it
    /// breaks; returns the break value.
    fn ascend<B>(self, from: NodeId, f: impl FnMut(NodeId, &[u8]) -> ControlFlow<B>) -> Option<B> {
        match self {
            Self::Lookup {
                graph,
                owner,
                bucket,
            } => LowLevel::new(graph).visit_range(
                owner,
                bucket.label,
                bucket.direction,
                from..,
                Order::Ascending,
                f,
            ),
            Self::Found { edges, .. } => edges.visit_ascending(from, f),
        }
    }
}

/// Which of a bucket's groups a ranked read visits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Ends {
    /// The groups of every other end from this one on, in a walk of the bucket.
    From(NodeId),
    /// The group of this other end alone, found by a search of the bucket.
    Only(NodeId),
}

/// The parallel edges of one bucket to one other end, ascending by value.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Group {
    width: usize,
    count: u32,
    values: Vec<u8>,
}

impl Group {
    /// Ranks `count` edges whose values of `width` bytes are `values`, in any order.
    fn ranked(width: usize, count: u32, values: Vec<u8>) -> Self {
        let mut group = Self {
            width,
            count,
            values,
        };
        group.rank();
        group
    }

    /// Sorts the values ascending. A group of one edge, or of edges without values, is already
    /// in order, and so are values already ascending (parallel edges of one value), so only
    /// parallel edges carrying values out of order pay for the sort.
    #[inline]
    fn rank(&mut self) {
        if self.width == 0 || self.count < 2 {
            return;
        }
        if self.ascending() {
            return;
        }
        let mut chunks: Vec<&[u8]> = self.values.chunks_exact(self.width).collect();
        chunks.sort_unstable();
        self.values = chunks.concat();
    }

    /// Whether the values ascend: at once when every value is the first one's (each value is
    /// then the one before it), else pair by pair, byte by byte, with no call per pair.
    fn ascending(&self) -> bool {
        let shifted = self.values.get(self.width..).unwrap_or_default();
        let leading = self.values.get(..shifted.len()).unwrap_or_default();
        if same_bytes(shifted, leading) {
            return true;
        }
        self.values
            .chunks_exact(self.width)
            .zip(self.values.chunks_exact(self.width).skip(1))
            .all(|(a, b)| not_above(a, b))
    }

    /// Adds an edge carrying `value`.
    #[inline]
    fn push(&mut self, value: &[u8]) {
        self.count += 1;
        super::append(&mut self.values, value);
    }

    /// Calls `f` with `other`, then each edge's rank and value, ascending: a group of one edge
    /// straight from its value, without ranking or slicing.
    #[inline]
    fn emit<B>(
        &mut self,
        other: NodeId,
        f: &mut impl FnMut(NodeId, u32, &[u8]) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        if self.count == 1 {
            return f(other, 0, &self.values);
        }
        self.rank();
        let mut rest = self.values.as_slice();
        for rank in 0..self.count {
            let (value, later) = rest.split_at_checked(self.width).unwrap_or((rest, &[]));
            rest = later;
            f(other, rank, value)?;
        }
        ControlFlow::Continue(())
    }

    /// The values, `width` bytes each, of the edges ranked `ranks`, ascending; none past the
    /// group.
    #[inline]
    pub(super) fn values_of(&self, ranks: core::ops::Range<u32>) -> &[u8] {
        let at = |rank: u32| {
            usize::try_from(rank)
                .unwrap_or(usize::MAX)
                .saturating_mul(self.width)
        };
        self.values
            .get(at(ranks.start)..at(ranks.end))
            .unwrap_or_default()
    }

    /// Empties the group for the next other end, keeping its buffer.
    #[inline]
    fn clear(&mut self) {
        self.count = 0;
        self.values.clear();
    }

    /// The edges of `owner`'s `bucket` to `other`.
    pub(super) fn read(graph: &Store, owner: NodeId, bucket: Bucket, other: NodeId) -> Self {
        let mut values = Vec::new();
        let count = LowLevel::new(graph).edges_between(
            owner,
            other,
            bucket.label,
            bucket.direction,
            &mut values,
        );
        let count = u32::try_from(count).unwrap_or(u32::MAX);
        Self::ranked(width(graph, bucket), count, values)
    }

    /// Adds an edge of `bucket` from `owner` to `other` carrying `value`, and returns the group
    /// of parallel edges there was before it, read as the edge is added.
    pub(super) fn add(
        graph: &mut Store,
        owner: NodeId,
        bucket: Bucket,
        other: NodeId,
        value: &[u8],
    ) -> Result<Self, lara_graph::Error> {
        let width = width(graph, bucket);
        let mut values = Vec::new();
        let mut store = LowLevelMut::new(graph);
        let count = match bucket.direction {
            Direction::Undirected => {
                store.add_undirected_edge_among(owner, other, bucket.label, value, &mut values)
            }
            Direction::Outgoing | Direction::Incoming => {
                store.add_edge_among(owner, other, bucket.label, value, &mut values)
            }
        }?;
        let count = u32::try_from(count).unwrap_or(u32::MAX);
        Ok(Self::ranked(width, count, values))
    }

    /// How many edges the group holds.
    pub(super) const fn len(&self) -> u32 {
        self.count
    }

    /// The value of the edge at `rank`; `None` past the group.
    #[inline]
    pub(super) fn value(&self, rank: u32) -> Option<&[u8]> {
        if rank >= self.count {
            return None;
        }
        let start = usize::try_from(rank).ok()?.checked_mul(self.width)?;
        self.values.get(start..start + self.width)
    }

    /// Each edge's rank and value, ascending.
    #[inline]
    pub(super) fn ranks(&self) -> impl Iterator<Item = (u32, &[u8])> {
        (0..self.count).map(|rank| (rank, self.value(rank).unwrap_or_default()))
    }

    /// The rank an edge carrying `value` takes once added: after every edge whose value is not
    /// greater, so that no edge of an equal value moves.
    pub(super) fn rank_for(&self, value: &[u8]) -> u32 {
        if self.width == 0 {
            return self.count;
        }
        let below = self
            .values
            .chunks_exact(self.width)
            .take_while(|chunk| *chunk <= value)
            .count();
        u32::try_from(below).unwrap_or(u32::MAX)
    }
}

/// Whether `a` and `b` hold the same bytes, eight at a time: `==` on byte slices calls
/// `memcmp`, which the Internet Computer runs a byte at a time.
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let ((words_a, rest_a), (words_b, rest_b)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
    words_a
        .iter()
        .zip(words_b)
        .all(|(x, y)| u64::from_ne_bytes(*x) == u64::from_ne_bytes(*y))
        && rest_a.iter().zip(rest_b).all(|(x, y)| x == y)
}

/// Whether `a` is not above `b`, compared as [`<[u8]>::le`] does for slices of one length, a
/// byte at a time.
fn not_above(a: &[u8], b: &[u8]) -> bool {
    for (x, y) in a.iter().zip(b) {
        if x != y {
            return x < y;
        }
    }
    true
}

/// Whether `owner`'s `bucket` holds an edge to `other` at `rank`: whether it holds more than
/// `rank` edges to `other`, which for the first rank is whether it holds one at all.
pub(super) fn holds(
    graph: &Store,
    owner: NodeId,
    bucket: Bucket,
    other: NodeId,
    rank: u32,
) -> bool {
    if rank == 0 {
        return match bucket.direction {
            Direction::Outgoing => graph.contains_edge(owner, other, bucket.label),
            Direction::Incoming => graph.contains_edge(other, owner, bucket.label),
            Direction::Undirected => graph.contains_undirected_edge(owner, other, bucket.label),
        };
    }
    let mut values = Vec::new();
    let count = LowLevel::new(graph).edges_between(
        owner,
        other,
        bucket.label,
        bucket.direction,
        &mut values,
    );
    u32::try_from(count).unwrap_or(u32::MAX) > rank
}

/// The width of `bucket`'s values, in bytes.
pub(super) fn width(graph: &Store, bucket: Bucket) -> usize {
    usize::from(LowLevel::new(graph).width(bucket.label).bytes())
}

/// Calls `f` with each other end of `source`'s bucket among `ends`, ascending, and its group,
/// until it breaks; returns the break value.
pub(super) fn visit_groups<B>(
    source: Source<'_, '_>,
    ends: Ends,
    mut f: impl FnMut(NodeId, &Group) -> ControlFlow<B>,
) -> Option<B> {
    let from = match ends {
        Ends::From(from) => from,
        Ends::Only(other) => {
            let group = source.group(other);
            return (group.len() > 0)
                .then(|| f(other, &group).break_value())
                .flatten();
        }
    };
    let mut group = Group {
        width: source.width(),
        ..Group::default()
    };
    let mut current: Option<NodeId> = None;
    let stopped = source.ascend(from, |other, value| {
        if let Some(at) = current
            && at != other
        {
            if group.count > 1 {
                group.rank();
            }
            f(at, &group)?;
            group.clear();
        }
        current = Some(other);
        group.push(value);
        ControlFlow::Continue(())
    });
    if stopped.is_some() {
        return stopped;
    }
    let at = current?;
    group.rank();
    f(at, &group).break_value()
}

/// Calls `f` with each other end of `source`'s bucket among `ends`, ascending, and each of its
/// edges' rank and value, ascending, until it breaks; returns the break value. The per-edge
/// form of [`visit_groups`], with no call per group.
pub(super) fn visit_ranked<B>(
    source: Source<'_, '_>,
    ends: Ends,
    mut f: impl FnMut(NodeId, u32, &[u8]) -> ControlFlow<B>,
) -> Option<B> {
    let from = match ends {
        Ends::From(from) => from,
        Ends::Only(other) => return source.group(other).emit(other, &mut f).break_value(),
    };
    let mut group = Group {
        width: source.width(),
        ..Group::default()
    };
    let mut current: Option<NodeId> = None;
    let stopped = source.ascend(from, |other, value| {
        if let Some(at) = current
            && at != other
        {
            group.emit(at, &mut f)?;
            group.clear();
        }
        current = Some(other);
        group.push(value);
        ControlFlow::Continue(())
    });
    if stopped.is_some() {
        return stopped;
    }
    let at = current?;
    group.emit(at, &mut f).break_value()
}
