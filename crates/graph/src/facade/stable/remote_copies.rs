//! The copies of remote edges this shard owes others and has received (ADR 0161).
//!
//! - **Pinned**: each mirror copy this shard's home copies leave for another shard, under its
//!   [`RemoteCopyId`], until the Router acks it, having delivered it.
//! - **Next**: the next copy number. It only grows, so an acked copy's id is never given again.
//! - **Applied**: each copy another shard sent that this shard wrote, by sending shard and id, so
//!   a redelivered copy is written once. An entry goes once its mutation is below the Router's
//!   retired watermark: the Router retires a mutation only after delivering all its copies.

use std::borrow::Cow;
use std::ops::Bound as RangeBound;

use candid::{Decode, Encode};
use gleaph_graph_kernel::federation::{RemoteCopy, RemoteCopyEffect, RemoteCopyId, ShardId};
use gleaph_graph_kernel::plan_exec::MutationId;
use ic_stable_structures::storable::Bound;
use ic_stable_structures::{Memory, StableBTreeMap, StableCell, Storable};

/// A pinned copy's key: its mutation, then its number, both big-endian so the map orders by
/// mutation first and a mutation's copies are one range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PinnedKey(RemoteCopyId);

impl Storable for PinnedKey {
    const BOUND: Bound = Bound::Bounded {
        max_size: 16,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        let mut out = [0u8; 16];
        out[..8].copy_from_slice(&self.0.mutation_id.raw().to_be_bytes());
        out[8..].copy_from_slice(&self.0.sequence.to_be_bytes());
        Cow::Owned(out.to_vec())
    }

    fn into_bytes(self) -> Vec<u8> {
        self.to_bytes().into_owned()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let (mutation, sequence) = split_u64s(&bytes);
        Self(RemoteCopyId {
            mutation_id: MutationId::new(mutation),
            sequence,
        })
    }
}

/// An applied copy's key: its mutation, the shard that sent it, its number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct AppliedKey {
    mutation: u64,
    from: u32,
    sequence: u64,
}

impl AppliedKey {
    const fn of(from: ShardId, id: RemoteCopyId) -> Self {
        Self {
            mutation: id.mutation_id.raw(),
            from: from.raw(),
            sequence: id.sequence,
        }
    }
}

impl Storable for AppliedKey {
    const BOUND: Bound = Bound::Bounded {
        max_size: 20,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        let mut out = [0u8; 20];
        out[..8].copy_from_slice(&self.mutation.to_be_bytes());
        out[8..12].copy_from_slice(&self.from.to_be_bytes());
        out[12..].copy_from_slice(&self.sequence.to_be_bytes());
        Cow::Owned(out.to_vec())
    }

    fn into_bytes(self) -> Vec<u8> {
        self.to_bytes().into_owned()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let mut mutation = [0u8; 8];
        let mut from = [0u8; 4];
        let mut sequence = [0u8; 8];
        mutation.copy_from_slice(&bytes[..8]);
        from.copy_from_slice(&bytes[8..12]);
        sequence.copy_from_slice(&bytes[12..20]);
        Self {
            mutation: u64::from_be_bytes(mutation),
            from: u32::from_be_bytes(from),
            sequence: u64::from_be_bytes(sequence),
        }
    }
}

fn split_u64s(bytes: &[u8]) -> (u64, u64) {
    let mut first = [0u8; 8];
    let mut second = [0u8; 8];
    first.copy_from_slice(&bytes[..8]);
    second.copy_from_slice(&bytes[8..16]);
    (u64::from_be_bytes(first), u64::from_be_bytes(second))
}

/// A pinned copy as stored: the shard that owes it and the copy.
#[derive(Clone, Debug, PartialEq, Eq, candid::CandidType, serde::Deserialize)]
struct Pinned {
    to_shard: ShardId,
    copy: RemoteCopy,
}

impl Storable for Pinned {
    const BOUND: Bound = Bound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("a pinned remote copy encodes"))
    }

    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("a pinned remote copy encodes")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(bytes.as_ref(), Self).expect("a pinned remote copy decodes")
    }
}

/// The copies this shard owes and has received.
pub struct RemoteCopies<M: Memory> {
    pinned: StableBTreeMap<PinnedKey, Pinned, M>,
    next: StableCell<u64, M>,
    applied: StableBTreeMap<AppliedKey, (), M>,
}

impl<M: Memory> RemoteCopies<M> {
    pub fn init(pinned: M, next: M, applied: M) -> Self {
        Self {
            pinned: StableBTreeMap::init(pinned),
            next: StableCell::init(next, 0),
            applied: StableBTreeMap::init(applied),
        }
    }

    /// Pins `copy`, owed by `to_shard`, under a new id of `mutation_id`, and returns the id.
    pub fn pin(
        &mut self,
        mutation_id: MutationId,
        to_shard: ShardId,
        copy: RemoteCopy,
    ) -> RemoteCopyId {
        let sequence = *self.next.get();
        self.next.set(sequence.saturating_add(1));
        let id = RemoteCopyId {
            mutation_id,
            sequence,
        };
        self.pinned.insert(PinnedKey(id), Pinned { to_shard, copy });
        id
    }

    /// Up to `limit` of `mutation_id`'s pinned copies numbered past `after`, in number order.
    /// Only an empty page ends the mutation's copies.
    pub fn page(
        &self,
        mutation_id: MutationId,
        after: Option<u64>,
        limit: usize,
    ) -> Vec<RemoteCopyEffect> {
        let start = match after {
            Some(sequence) => RangeBound::Excluded(PinnedKey(RemoteCopyId {
                mutation_id,
                sequence,
            })),
            None => RangeBound::Included(PinnedKey(RemoteCopyId {
                mutation_id,
                sequence: 0,
            })),
        };
        let end = RangeBound::Included(PinnedKey(RemoteCopyId {
            mutation_id,
            sequence: u64::MAX,
        }));
        self.pinned
            .range((start, end))
            .take(limit)
            .map(|entry| {
                let (PinnedKey(id), pinned) = entry.into_pair();
                RemoteCopyEffect {
                    id,
                    to_shard: pinned.to_shard,
                    copy: pinned.copy,
                }
            })
            .collect()
    }

    /// Unpins `id`; an id not pinned is ignored.
    pub fn ack(&mut self, id: RemoteCopyId) {
        self.pinned.remove(&PinnedKey(id));
    }

    /// How many copies are pinned.
    pub fn pinned_len(&self) -> u64 {
        self.pinned.len()
    }

    /// Whether the copy `id` from `from` is written.
    pub fn was_applied(&self, from: ShardId, id: RemoteCopyId) -> bool {
        self.applied.contains_key(&AppliedKey::of(from, id))
    }

    /// Records that the copy `id` from `from` is written.
    pub fn record_applied(&mut self, from: ShardId, id: RemoteCopyId) {
        self.applied.insert(AppliedKey::of(from, id), ());
    }

    /// Removes up to `budget` applied entries of mutations below `watermark`, returning how many.
    pub fn evict_applied_below(&mut self, watermark: MutationId, budget: usize) -> u32 {
        let end = AppliedKey {
            mutation: watermark.raw(),
            from: 0,
            sequence: 0,
        };
        let settled: Vec<AppliedKey> = self
            .applied
            .range(..end)
            .take(budget)
            .map(|entry| entry.into_pair().0)
            .collect();
        for key in &settled {
            self.applied.remove(key);
        }
        u32::try_from(settled.len()).unwrap_or(u32::MAX)
    }
}

#[cfg(test)]
mod tests {
    use gleaph_graph_kernel::entry::EdgeDirectedness;
    use gleaph_graph_kernel::federation::{
        GlobalVertexId, LocalVertexId, RemoteCopy, RemoteCopyOp, ShardId,
    };
    use gleaph_graph_kernel::plan_exec::MutationId;
    use ic_stable_structures::DefaultMemoryImpl;
    use ic_stable_structures::memory_manager::{MemoryId, MemoryManager};

    use super::RemoteCopies;

    fn copies()
    -> RemoteCopies<ic_stable_structures::memory_manager::VirtualMemory<DefaultMemoryImpl>> {
        let manager = MemoryManager::init(DefaultMemoryImpl::default());
        RemoteCopies::init(
            manager.get(MemoryId::new(0)),
            manager.get(MemoryId::new(1)),
            manager.get(MemoryId::new(2)),
        )
    }

    fn copy(target: u32) -> RemoteCopy {
        RemoteCopy {
            op: RemoteCopyOp::Insert,
            source: GlobalVertexId::new(ShardId::new(0), LocalVertexId::new(1)),
            target: GlobalVertexId::new(ShardId::new(1), LocalVertexId::new(target)),
            directedness: EdgeDirectedness::Directed,
            label: None,
            inline_property_bytes: vec![7],
        }
    }

    #[test]
    fn pinned_copies_page_by_mutation_and_never_reuse_ids() {
        let mut copies = copies();
        let m = MutationId::new(5);
        let first = copies.pin(m, ShardId::new(1), copy(1));
        copies.pin(MutationId::new(4), ShardId::new(1), copy(9));
        let second = copies.pin(m, ShardId::new(1), copy(2));
        let page = copies.page(m, None, 8);
        assert_eq!(
            page.iter().map(|effect| effect.id).collect::<Vec<_>>(),
            [first, second]
        );
        assert_eq!(page[1].copy, copy(2));
        assert_eq!(copies.page(m, Some(first.sequence), 8).len(), 1);
        assert!(copies.page(m, Some(second.sequence), 8).is_empty());

        copies.ack(first);
        copies.ack(second);
        assert!(copies.page(m, None, 8).is_empty());
        let third = copies.pin(m, ShardId::new(1), copy(3));
        assert!(
            third.sequence > second.sequence,
            "an acked id is not given again"
        );
    }

    #[test]
    fn a_copy_is_applied_once_until_its_mutation_retires() {
        let mut copies = copies();
        let id = gleaph_graph_kernel::federation::RemoteCopyId {
            mutation_id: MutationId::new(5),
            sequence: 0,
        };
        assert!(!copies.was_applied(ShardId::new(1), id));
        copies.record_applied(ShardId::new(1), id);
        assert!(copies.was_applied(ShardId::new(1), id));
        assert!(
            !copies.was_applied(ShardId::new(2), id),
            "another sender's copy"
        );
        copies.record_applied(ShardId::new(2), id);
        assert_eq!(copies.evict_applied_below(MutationId::new(5), 8), 0);
        assert_eq!(copies.evict_applied_below(MutationId::new(6), 8), 2);
        assert!(!copies.was_applied(ShardId::new(1), id));
    }
}
