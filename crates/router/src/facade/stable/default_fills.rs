//! Durable default-fill jobs (ADR 0149).
//!
//! A property added with a `DEFAULT` to a node label that already has vertices owes those
//! vertices the default. The catalog change commits first; this collection then owns the
//! obligation until every graph shard that held the label's vertices at that moment reports the
//! fill finished (or, after the declaration was dropped again, aborted).
//!
//! - One record per [`DefaultFillId`]. Ids come from a never-reused counter, so a shard can tell
//!   a retried step of one fill from a later fill of the same property.
//! - The shards are frozen when the job is enqueued: a shard attached later holds only vertices
//!   created after the change, which got the default when they were written.
//! - A record is deleted exactly when its last pending shard reports `Finished` or `Aborted`.

use candid::{CandidType, Principal, decode_one, encode_one};
use ic_stable_structures::storable::{Bound, Storable};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

use gleaph_graph_kernel::entry::{GraphId, PropertyId, VertexLabelId};
use gleaph_graph_kernel::federation::DefaultFillId;

use super::{ROUTER_DEFAULT_FILLS, ROUTER_NEXT_DEFAULT_FILL_ID};

/// What the job asks of its shards.
#[derive(CandidType, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum DefaultFillStage {
    /// Give the default to the label's old vertices that have no value.
    Filling,
    /// The declaration left the graph type: stop, and write nothing more.
    Aborting,
}

/// One default fill and the shards that have not finished it.
#[derive(CandidType, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DefaultFillJob {
    pub graph_id: GraphId,
    pub label: VertexLabelId,
    pub property: PropertyId,
    /// The default, as `leaph_gql::Value` binary bytes.
    pub value: Vec<u8>,
    pub stage: DefaultFillStage,
    /// Graph shards that have not reported the fill finished or aborted.
    pub pending: Vec<Principal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DefaultFillKey(pub(crate) DefaultFillId);

const KEY_BYTES: usize = 8;

impl Storable for DefaultFillKey {
    const BOUND: Bound = Bound::Bounded {
        max_size: KEY_BYTES as u32,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.into_bytes())
    }

    fn into_bytes(self) -> Vec<u8> {
        self.0.raw().to_be_bytes().to_vec()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let raw: [u8; KEY_BYTES] = bytes
            .as_ref()
            .try_into()
            .unwrap_or_else(|_| panic!("default-fill key bytes must be {KEY_BYTES}"));
        Self(DefaultFillId::from_raw(u64::from_be_bytes(raw)))
    }
}

impl Storable for DefaultFillJob {
    // The value and the shard list are both small but neither has a fixed bound.
    const BOUND: Bound = Bound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(encode_one(self).expect("encode DefaultFillJob"))
    }

    fn into_bytes(self) -> Vec<u8> {
        encode_one(&self).expect("encode DefaultFillJob")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        decode_one(bytes.as_ref()).expect("decode DefaultFillJob")
    }
}

/// Records a new job under a fresh id and returns the id.
pub(crate) fn enqueue(job: DefaultFillJob) -> DefaultFillId {
    let raw = ROUTER_NEXT_DEFAULT_FILL_ID.with_borrow_mut(|cell| {
        let raw = *cell.get();
        cell.set(raw.saturating_add(1));
        raw
    });
    let id = DefaultFillId::from_raw(raw);
    ROUTER_DEFAULT_FILLS.with_borrow_mut(|jobs| {
        let previous = jobs.insert(DefaultFillKey(id), job);
        debug_assert!(previous.is_none(), "default-fill ids are never reused");
    });
    id
}

/// Turns every filling job of `property` on `label` in `graph_id` into an aborting one.
pub(crate) fn abort(graph_id: GraphId, label: VertexLabelId, property: PropertyId) {
    ROUTER_DEFAULT_FILLS.with_borrow_mut(|jobs| {
        let matching: Vec<(DefaultFillKey, DefaultFillJob)> = jobs
            .iter()
            .map(|entry| (*entry.key(), entry.value()))
            .filter(|(_, job)| {
                job.graph_id == graph_id
                    && job.label == label
                    && job.property == property
                    && job.stage == DefaultFillStage::Filling
            })
            .collect();
        for (key, job) in matching {
            jobs.insert(
                key,
                DefaultFillJob {
                    stage: DefaultFillStage::Aborting,
                    ..job
                },
            );
        }
    });
}

/// Returns the job `id`, or `None` once it is done (or was never enqueued).
#[cfg(test)]
pub(crate) fn lookup(id: DefaultFillId) -> Option<DefaultFillJob> {
    ROUTER_DEFAULT_FILLS.with_borrow(|jobs| jobs.get(&DefaultFillKey(id)))
}

/// Up to `budget` jobs with ids after `after`, ascending, and the last id returned.
pub(crate) fn scan_after(
    after: Option<u64>,
    budget: usize,
) -> (Vec<(DefaultFillId, DefaultFillJob)>, Option<u64>) {
    ROUTER_DEFAULT_FILLS.with_borrow(|jobs| {
        let start = after.map_or(std::ops::Bound::Unbounded, |raw| {
            std::ops::Bound::Excluded(DefaultFillKey(DefaultFillId::from_raw(raw)))
        });
        let rows: Vec<(DefaultFillId, DefaultFillJob)> = jobs
            .range((start, std::ops::Bound::Unbounded))
            .take(budget)
            .map(|entry| (entry.key().0, entry.value()))
            .collect();
        let last = rows.last().map(|(id, _)| id.raw());
        (rows, last)
    })
}

/// Replaces a job's pending shards; an empty list deletes the job.
pub(crate) fn persist_pending(id: DefaultFillId, pending: Vec<Principal>) {
    let key = DefaultFillKey(id);
    ROUTER_DEFAULT_FILLS.with_borrow_mut(|jobs| {
        if pending.is_empty() {
            jobs.remove(&key);
            return;
        }
        if let Some(job) = jobs.get(&key) {
            jobs.insert(key, DefaultFillJob { pending, ..job });
        }
    });
}

#[cfg(test)]
pub(crate) fn clear_for_test() {
    ROUTER_DEFAULT_FILLS.with_borrow_mut(ic_stable_structures::BTreeMap::clear_new);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(property: u32) -> DefaultFillJob {
        DefaultFillJob {
            graph_id: GraphId::from_raw(1),
            label: VertexLabelId::from_raw(3),
            property: PropertyId::from_raw(property),
            value: vec![1],
            stage: DefaultFillStage::Filling,
            pending: vec![Principal::from_slice(&[1; 29])],
        }
    }

    #[test]
    fn ids_are_fresh_and_abort_marks_only_matching_jobs() {
        clear_for_test();
        let first = enqueue(job(7));
        let second = enqueue(job(8));
        assert!(second > first, "ids grow");
        abort(
            GraphId::from_raw(1),
            VertexLabelId::from_raw(3),
            PropertyId::from_raw(7),
        );
        assert_eq!(
            lookup(first).map(|job| job.stage),
            Some(DefaultFillStage::Aborting)
        );
        assert_eq!(
            lookup(second).map(|job| job.stage),
            Some(DefaultFillStage::Filling)
        );
        persist_pending(first, Vec::new());
        assert!(lookup(first).is_none());
        let third = enqueue(job(7));
        assert!(third > second, "a finished job's id is not issued again");
        let (rows, last) = scan_after(Some(first.raw()), 8);
        assert_eq!(
            rows.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            vec![second, third]
        );
        assert_eq!(last, Some(third.raw()));
    }
}
