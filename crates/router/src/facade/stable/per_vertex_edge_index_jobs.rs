//! Durable per-vertex edge index jobs (ADR 0173).
//!
//! `CREATE INDEX … FOR (u)-[r:L]->() ON (u, r.p)` commits the catalog row first; from then on
//! every write keeps the index, and this collection owns posting the edges that existed before.
//! `DROP INDEX` removes the catalog row and turns the same job into taking the postings away.
//!
//! - One record per physical index id. Ids are never reused, so a record names exactly one index.
//! - The shards are frozen when the job is written. A shard attached later never ran the build and
//!   reports the index unbuilt, so reads there expand the edges instead.
//! - A record is deleted exactly when its last pending shard reports `Finished`.

use candid::{CandidType, Principal, decode_one, encode_one};
use ic_stable_structures::storable::{Bound, Storable};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

use gleaph_graph_kernel::entry::{EdgeLabelId, GraphId, PropertyId};
use gleaph_graph_kernel::index::PhysicalIndexId;

use super::ROUTER_PER_VERTEX_EDGE_INDEX_JOBS;

/// What the job asks of its shards.
#[derive(CandidType, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum PerVertexEdgeIndexStage {
    /// Post the edges each shard held before the index was created.
    Building,
    /// The index was dropped: remove its postings.
    Dropping,
}

/// One per-vertex edge index and the shards that have not finished its stage.
#[derive(CandidType, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PerVertexEdgeIndexJob {
    pub graph_id: GraphId,
    pub label: EdgeLabelId,
    pub property: PropertyId,
    pub stage: PerVertexEdgeIndexStage,
    pub pending: Vec<Principal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PerVertexEdgeIndexKey(PhysicalIndexId);

const KEY_BYTES: usize = 8;

impl Storable for PerVertexEdgeIndexKey {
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
            .unwrap_or_else(|_| panic!("per-vertex edge index job key bytes must be {KEY_BYTES}"));
        Self(
            PhysicalIndexId::new(u64::from_be_bytes(raw))
                .expect("a stored job key is a valid nonzero PhysicalIndexId"),
        )
    }
}

impl Storable for PerVertexEdgeIndexJob {
    // The shard list is small but has no fixed bound.
    const BOUND: Bound = Bound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(encode_one(self).expect("encode PerVertexEdgeIndexJob"))
    }

    fn into_bytes(self) -> Vec<u8> {
        encode_one(&self).expect("encode PerVertexEdgeIndexJob")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        decode_one(bytes.as_ref()).expect("decode PerVertexEdgeIndexJob")
    }
}

/// Writes the job of `index`, replacing a building job when the index is dropped.
pub(crate) fn put(index: PhysicalIndexId, job: PerVertexEdgeIndexJob) {
    ROUTER_PER_VERTEX_EDGE_INDEX_JOBS.with_borrow_mut(|jobs| {
        jobs.insert(PerVertexEdgeIndexKey(index), job);
    });
}

/// Returns the job of `index`, or `None` once it is done (or was never written).
#[cfg(test)]
pub(crate) fn lookup(index: PhysicalIndexId) -> Option<PerVertexEdgeIndexJob> {
    ROUTER_PER_VERTEX_EDGE_INDEX_JOBS.with_borrow(|jobs| jobs.get(&PerVertexEdgeIndexKey(index)))
}

/// Up to `budget` jobs with physical ids after `after`, ascending, and the last id returned.
pub(crate) fn scan_after(
    after: Option<u64>,
    budget: usize,
) -> (Vec<(PhysicalIndexId, PerVertexEdgeIndexJob)>, Option<u64>) {
    ROUTER_PER_VERTEX_EDGE_INDEX_JOBS.with_borrow(|jobs| {
        let start = after
            .and_then(PhysicalIndexId::new)
            .map_or(std::ops::Bound::Unbounded, |id| {
                std::ops::Bound::Excluded(PerVertexEdgeIndexKey(id))
            });
        let rows: Vec<(PhysicalIndexId, PerVertexEdgeIndexJob)> = jobs
            .range((start, std::ops::Bound::Unbounded))
            .take(budget)
            .map(|entry| (entry.key().0, entry.value()))
            .collect();
        let last = rows.last().map(|(id, _)| id.raw());
        (rows, last)
    })
}

/// Replaces the pending shards of `job` as it was read; an empty list deletes it. A job whose
/// stage changed meanwhile (the index was dropped while a step ran) is left alone, so the drop
/// keeps its own shard list.
pub(crate) fn persist_pending(
    index: PhysicalIndexId,
    stage: PerVertexEdgeIndexStage,
    pending: Vec<Principal>,
) {
    let key = PerVertexEdgeIndexKey(index);
    ROUTER_PER_VERTEX_EDGE_INDEX_JOBS.with_borrow_mut(|jobs| {
        let Some(job) = jobs.get(&key) else {
            return;
        };
        if job.stage != stage {
            return;
        }
        if pending.is_empty() {
            jobs.remove(&key);
        } else {
            jobs.insert(key, PerVertexEdgeIndexJob { pending, ..job });
        }
    });
}

#[cfg(test)]
pub(crate) fn clear_for_test() {
    ROUTER_PER_VERTEX_EDGE_INDEX_JOBS.with_borrow_mut(ic_stable_structures::BTreeMap::clear_new);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(raw: u64) -> PhysicalIndexId {
        PhysicalIndexId::new(raw).expect("nonzero")
    }

    fn job(stage: PerVertexEdgeIndexStage) -> PerVertexEdgeIndexJob {
        PerVertexEdgeIndexJob {
            graph_id: GraphId::from_raw(1),
            label: EdgeLabelId::from_raw(3),
            property: PropertyId::from_raw(4),
            stage,
            pending: vec![Principal::from_slice(&[1; 29])],
        }
    }

    #[test]
    fn a_drop_outlives_the_build_it_replaced() {
        clear_for_test();
        put(id(7), job(PerVertexEdgeIndexStage::Building));
        put(id(9), job(PerVertexEdgeIndexStage::Building));
        put(id(7), job(PerVertexEdgeIndexStage::Dropping));
        // A build step that finished after the drop does not end the drop.
        persist_pending(id(7), PerVertexEdgeIndexStage::Building, Vec::new());
        assert_eq!(
            lookup(id(7)).map(|job| job.stage),
            Some(PerVertexEdgeIndexStage::Dropping)
        );
        persist_pending(id(7), PerVertexEdgeIndexStage::Dropping, Vec::new());
        assert!(lookup(id(7)).is_none());
        let (rows, last) = scan_after(None, 8);
        assert_eq!(
            rows.iter().map(|(index, _)| *index).collect::<Vec<_>>(),
            vec![id(9)]
        );
        assert_eq!(last, Some(9));
    }
}
