//! A bucket's parallel edges to one other end, ranked: the one place that says what an edge's
//! rank is. The store keeps a node's edges to one end in no particular order and cannot tell two
//! of them with the same value apart, so an edge's rank is its place among those edges ordered by
//! value, equal values in any order (they are the same edge to every reader).

use core::ops::ControlFlow;

use lara_next::NodeId;

use super::{Bucket, Store};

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
        let values = if width == 0 {
            values
        } else {
            let mut chunks: Vec<&[u8]> = values.chunks_exact(width).collect();
            chunks.sort_unstable();
            chunks.concat()
        };
        Self {
            width,
            count,
            values,
        }
    }

    /// The edges of `owner`'s `bucket` to `other`.
    pub(super) fn read(graph: &Store, owner: NodeId, bucket: Bucket, other: NodeId) -> Self {
        let mut values = Vec::new();
        let count = graph.edges_between(owner, bucket.label, bucket.direction, other, &mut values);
        let count = u32::try_from(count).unwrap_or(u32::MAX);
        Self::ranked(width(graph, bucket), count, values)
    }

    /// How many edges the group holds.
    pub(super) const fn len(&self) -> u32 {
        self.count
    }

    /// The value of the edge at `rank`; `None` past the group.
    pub(super) fn value(&self, rank: u32) -> Option<&[u8]> {
        if rank >= self.count {
            return None;
        }
        let start = usize::try_from(rank).ok()?.checked_mul(self.width)?;
        self.values.get(start..start + self.width)
    }

    /// Each edge's rank and value, ascending.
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

/// The width of `bucket`'s values, in bytes.
pub(super) fn width(graph: &Store, bucket: Bucket) -> usize {
    usize::from(graph.width(bucket.label).bytes())
}

/// Calls `f` with each other end of `owner`'s `bucket` from `from` on, ascending, and its group,
/// until it breaks; returns the break value.
pub(super) fn visit_groups<B>(
    graph: &Store,
    owner: NodeId,
    bucket: Bucket,
    from: NodeId,
    mut f: impl FnMut(NodeId, &Group) -> ControlFlow<B>,
) -> Option<B> {
    let width = width(graph, bucket);
    let mut current: Option<(NodeId, u32, Vec<u8>)> = None;
    let flush = |run: (NodeId, u32, Vec<u8>),
                 f: &mut dyn FnMut(NodeId, &Group) -> ControlFlow<B>| {
        let (other, count, values) = run;
        f(other, &Group::ranked(width, count, values))
    };
    let stopped = graph.visit_ascending(
        owner,
        bucket.label,
        bucket.direction,
        from,
        |other, value| {
            let same = current.as_ref().is_some_and(|(at, _, _)| *at == other);
            if !same && let Some(run) = current.take() {
                flush(run, &mut f)?;
            }
            let (_, count, values) = current.get_or_insert_with(|| (other, 0, Vec::new()));
            *count += 1;
            values.extend_from_slice(value);
            ControlFlow::Continue(())
        },
    );
    if stopped.is_some() {
        return stopped;
    }
    match current.take() {
        Some(run) => flush(run, &mut f).break_value(),
        None => None,
    }
}
