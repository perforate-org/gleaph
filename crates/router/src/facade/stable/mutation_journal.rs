//! The client mutation journal (`MemoryId` 7) and its index of unsettled mutations (`MemoryId` 60).
//!
//! A mutation is *unsettled* while the Router may still dispatch it to a Graph or owe the Graph
//! its retirement: its record is not terminal, or it is terminal but still owes a scalar
//! retirement (an ordered batch stays non-terminal until retired). A bulk-load parent never
//! reaches a Graph under its own id; what is unsettled under it is its one in-flight child, if
//! any, and every later child takes a fresh, higher id. The lowest
//! unsettled mutation id is the Router's *retired watermark*: every lower id is settled for
//! good, so the Router will never send a Graph anything about it again. Retirements carry the
//! watermark, and Graphs drop their journal entries below it and refuse requests for them,
//! which bounds their journals by the work in flight instead of a retention window.
//!
//! The journal keeps the index in step with every record write, so no caller can forget it.

use super::label_stats::{ClientMutationKey, RouterMutationPayloadV1, RouterMutationRecord};
use gleaph_graph_kernel::plan_exec::MutationId;
use ic_stable_structures::{BTreeMap, Memory};
use std::ops::RangeBounds;

pub(crate) struct MutationJournal<M: Memory> {
    records: BTreeMap<ClientMutationKey, RouterMutationRecord, M>,
    unsettled: BTreeMap<MutationId, (), M>,
}

/// The mutation id under `record` the Router may still dispatch to a Graph or owe a Graph a
/// retirement for, if any.
fn unsettled_id(record: &RouterMutationRecord) -> Option<MutationId> {
    if let RouterMutationPayloadV1::BulkLoadCoordinator(coordinator) = record.payload() {
        return coordinator.lifecycle.active_child().map(|(_, child)| child);
    }
    (!record.is_terminal() || record.scalar_retirement_pending())
        .then_some(record.as_v1().mutation_id)
}

impl<M: Memory> MutationJournal<M> {
    pub(crate) fn init(records: M, unsettled: M) -> Self {
        Self {
            records: BTreeMap::init(records),
            unsettled: BTreeMap::init(unsettled),
        }
    }

    pub(crate) fn get(&self, key: &ClientMutationKey) -> Option<RouterMutationRecord> {
        self.records.get(key)
    }

    #[cfg(test)]
    pub(crate) fn contains_key(&self, key: &ClientMutationKey) -> bool {
        self.records.contains_key(key)
    }

    #[cfg(any(test, feature = "canbench"))]
    pub(crate) fn len(&self) -> u64 {
        self.records.len()
    }

    pub(crate) fn range(
        &self,
        range: impl RangeBounds<ClientMutationKey>,
    ) -> ic_stable_structures::btreemap::Iter<'_, ClientMutationKey, RouterMutationRecord, M> {
        self.records.range(range)
    }

    /// Writes `record` under `key` and files its mutation as settled or not.
    pub(crate) fn insert(
        &mut self,
        key: ClientMutationKey,
        record: RouterMutationRecord,
    ) -> Option<RouterMutationRecord> {
        let pending = unsettled_id(&record);
        let previous = self.records.insert(key, record);
        let was = previous.as_ref().and_then(unsettled_id);
        // Most writes advance a record without changing what it holds unsettled: no index write.
        if was != pending {
            if let Some(was) = was {
                self.unsettled.remove(&was);
            }
            if let Some(id) = pending {
                self.unsettled.insert(id, ());
            }
        }
        previous
    }

    pub(crate) fn remove(&mut self, key: &ClientMutationKey) -> Option<RouterMutationRecord> {
        let removed = self.records.remove(key);
        if let Some(id) = removed.as_ref().and_then(unsettled_id) {
            self.unsettled.remove(&id);
        }
        removed
    }

    pub(crate) fn clear_new(&mut self) {
        self.records.clear_new();
        self.unsettled.clear_new();
    }

    /// The lowest unsettled mutation id, if any.
    pub(crate) fn lowest_unsettled(&self) -> Option<MutationId> {
        self.unsettled.first_key_value().map(|(id, ())| id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::stable::label_stats::{
        BulkLoadCoordinatorV1, BulkLoadLifecycleV1, BulkLoadTargetV1, ScalarRetirementOwed,
    };
    use candid::Principal;
    use gleaph_graph_kernel::entry::GraphId;
    use gleaph_graph_kernel::federation::ShardId;
    use ic_stable_structures::VectorMemory;

    fn journal() -> MutationJournal<VectorMemory> {
        MutationJournal::init(VectorMemory::default(), VectorMemory::default())
    }

    fn key(seq: u64) -> ClientMutationKey {
        ClientMutationKey::request(GraphId::from_raw(1), 1, seq)
    }

    fn unsettled(journal: &MutationJournal<VectorMemory>) -> Vec<u64> {
        journal
            .unsettled
            .iter()
            .map(|entry| entry.key().raw())
            .collect()
    }

    fn pending(mutation_id: u64) -> RouterMutationRecord {
        let mut record = RouterMutationRecord::new(mutation_id.into(), 0, [1; 32]);
        record.as_v1_mut().routing_in_progress = false;
        record
    }

    fn finished(mutation_id: u64, retirement_owed: bool) -> RouterMutationRecord {
        let mut record = pending(mutation_id);
        record.as_v1_mut().completed_row_count = Some(0);
        if retirement_owed {
            record.capture_scalar_retirement(ScalarRetirementOwed {
                graph_canister: Principal::anonymous(),
                shard_id: ShardId::new(0),
                row_count: 0,
            });
        }
        record.mark_terminal_at_ns(0);
        assert!(record.is_terminal());
        record
    }

    fn bulk_parent(mutation_id: u64, lifecycle: BulkLoadLifecycleV1) -> RouterMutationRecord {
        let mut coordinator = BulkLoadCoordinatorV1::new(BulkLoadTargetV1 {
            shard_id: ShardId::new(0),
            graph_canister: Principal::anonymous(),
        });
        coordinator.lifecycle = lifecycle;
        let mut record = pending(mutation_id);
        record.as_v1_mut().payload =
            RouterMutationPayloadV1::BulkLoadCoordinator(Box::new(coordinator));
        record
    }

    #[test]
    fn the_index_follows_scalar_record_writes() {
        let mut j = journal();
        j.insert(key(0), pending(5));
        assert_eq!(unsettled(&j), [5], "a non-terminal record is unsettled");
        assert_eq!(j.lowest_unsettled(), Some(5.into()));

        j.insert(key(0), finished(5, true));
        assert_eq!(
            unsettled(&j),
            [5],
            "a terminal record owing a retirement stays unsettled"
        );

        j.insert(key(0), finished(5, false));
        assert!(
            unsettled(&j).is_empty(),
            "a discharged terminal record is settled"
        );
        assert_eq!(j.lowest_unsettled(), None);

        j.insert(key(1), pending(7));
        j.insert(key(2), pending(6));
        assert_eq!(unsettled(&j), [6, 7]);
        assert_eq!(j.lowest_unsettled(), Some(6.into()));

        // Re-keying a slot to a record under a different mutation id drops the old id.
        j.insert(key(1), pending(9));
        assert_eq!(unsettled(&j), [6, 9]);

        j.remove(&key(2));
        assert_eq!(unsettled(&j), [9], "removing a record drops its id");
        j.remove(&key(0));
        assert_eq!(
            unsettled(&j),
            [9],
            "removing a settled record changes nothing"
        );
        j.remove(&key(1));
        assert!(unsettled(&j).is_empty());
    }

    /// A bulk-load parent never reaches a Graph under its own id: only its one in-flight child is unsettled under it.
    #[test]
    fn a_bulk_parent_indexes_its_in_flight_child_not_itself() {
        let mut j = journal();
        j.insert(key(0), bulk_parent(10, BulkLoadLifecycleV1::Open));
        assert!(
            unsettled(&j).is_empty(),
            "an open parent with no child in flight"
        );

        j.insert(
            key(0),
            bulk_parent(
                10,
                BulkLoadLifecycleV1::AppendPending {
                    chunk_index: 0,
                    fingerprint: [2; 32],
                    child_mutation_id: 11.into(),
                },
            ),
        );
        assert_eq!(unsettled(&j), [11]);

        // The next chunk takes a fresh, higher id; the settled one leaves the index.
        j.insert(
            key(0),
            bulk_parent(
                10,
                BulkLoadLifecycleV1::AppendPending {
                    chunk_index: 1,
                    fingerprint: [3; 32],
                    child_mutation_id: 12.into(),
                },
            ),
        );
        assert_eq!(unsettled(&j), [12]);

        j.insert(
            key(0),
            bulk_parent(
                10,
                BulkLoadLifecycleV1::AbortPending {
                    active_chunk: 1,
                    child_mutation_id: 12.into(),
                },
            ),
        );
        assert_eq!(unsettled(&j), [12], "an abort keeps its child unsettled");

        j.insert(key(0), bulk_parent(10, BulkLoadLifecycleV1::Aborted));
        assert!(unsettled(&j).is_empty());
    }
}
