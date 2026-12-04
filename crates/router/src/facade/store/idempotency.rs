//! Mutation idempotency and client mutation journal.

use super::super::stable::label_stats::{
    ClientMutationKey, MutationReservationIndexEntry, RouterMutationPayloadV1,
    RouterMutationRecord, RouterMutationRequestIdentityV1, RouterMutationShardV1,
};
use super::super::stable::{
    ROUTER_MUTATION_BY_CLIENT_KEY, ROUTER_MUTATION_COUNTER, ROUTER_MUTATION_RESERVATION_INDEX,
};
use super::sessions::mutation_record_released;
use super::{ClientMutationReservation, ROUTING_LEASE_TTL_NS, RouterStore, ic_time_ns};
use crate::facade::auth;
use crate::state::RouterError;
use crate::types::{AdminSweepMutationKeysStepResult, ShardId};
use candid::Principal;
use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::plan_exec::{MutationId, ResolvedLabelTable, ResolvedPropertyTable};
use gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES;
use ic_stable_structures::Storable;
use std::cell::RefCell;
use std::ops::Bound;

thread_local! {
    /// Ephemeral round-robin cursor for amortized GC (ADR 0025). It is
    /// heap-only on purpose: resetting to the start on upgrade just restarts the lap,
    /// and the journal itself (the source of truth) is fully stable.
    static MUTATION_GC_CURSOR: RefCell<Option<ClientMutationKey>> = const { RefCell::new(None) };
}

/// Entries examined per amortized GC step on the mutation-reservation path. Each new
/// reservation evicts up to this many expired records, so eviction keeps pace with the
/// only source of growth (new client keys) and the journal converges to its TTL window.
const MUTATION_GC_BUDGET: u32 = 2;

/// Non-persisted requests to the scalar progress owner. Stored fields remain unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScalarShardProgress {
    CanonicalCompleted(u64),
    ProjectionAdvanced,
}

/// Fresh permission at an actual plan-send boundary, not a reusable grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScalarDispatchGate {
    Dispatch,
    Reconcile,
    Completed(u64),
}

struct OrderedBatchTransitionErrors {
    mutation_id_mismatch: &'static str,
    request_fingerprint_mismatch: &'static str,
    inactive_routing_reservation: &'static str,
    already_completed: &'static str,
    non_pristine_scalar_reservation: &'static str,
    oversized_record: &'static str,
}

struct OrderedBatchTransition {
    request_identity: RouterMutationRequestIdentityV1,
    resolved_labels: ResolvedLabelTable,
    resolved_properties: ResolvedPropertyTable,
    payload: RouterMutationPayloadV1,
    errors: OrderedBatchTransitionErrors,
}

/// The only durable writes an ordered-retirement callback may make.
///
/// `Persist` advances the exact replay target to `RetirementPending`; `Completed` replaces that
/// target only after the Graph retirement acknowledgement has been checked; `IdempotentNoop`
/// leaves either an exact pending or an exact compacted-terminal replay untouched.
enum OrderedBatchRetirementUpdate {
    Persist,
    Completed { row_count: u64 },
    IdempotentNoop,
}

/// The only durable writes an ordered batch progress callback may make.
///
/// `Persist` records the requested progress transition; `IdempotentNoop` leaves an exact replay
/// untouched.
enum OrderedBatchProgressUpdate {
    Persist,
    IdempotentNoop,
}

/// Read-only guards shared by ordered projection-advance callbacks.
struct OrderedProjectionAdvanceGate {
    target_graph_request_fingerprint: [u8; 32],
    target_shard_id: ShardId,
    watermark_shard_id: ShardId,
}

impl OrderedProjectionAdvanceGate {
    fn require(
        self,
        graph_request_fingerprint: [u8; 32],
        fingerprint_mismatch: &'static str,
        shard_mismatch: &'static str,
    ) -> Result<(), RouterError> {
        if self.target_graph_request_fingerprint != graph_request_fingerprint {
            return Err(RouterError::Conflict(fingerprint_mismatch.into()));
        }
        if self.watermark_shard_id != self.target_shard_id {
            return Err(RouterError::Conflict(shard_mismatch.into()));
        }
        Ok(())
    }
}

/// Normalized read-only view of the family-specific target fields that gate an ordered retirement
/// completion. The payload-family match and its diagnostic remain at the caller, while this type
/// owns the common fingerprint, exact-receipt, and projection-watermark checks.
struct OrderedRetirementCompletionState<'a, Receipt> {
    graph_request_fingerprint: [u8; 32],
    retirement_pending_receipt: Option<&'a Receipt>,
    projection_watermark: Option<&'a gleaph_graph_kernel::plan_exec::MutationTokenShard>,
}

impl<Receipt: PartialEq> OrderedRetirementCompletionState<'_, Receipt> {
    fn require_exact(
        &self,
        graph_request_fingerprint: [u8; 32],
        receipt: &Receipt,
        fingerprint_mismatch: &'static str,
        retirement_pending_required: &'static str,
        projection_watermark_required: &'static str,
    ) -> Result<gleaph_graph_kernel::plan_exec::MutationTokenShard, RouterError> {
        if self.graph_request_fingerprint != graph_request_fingerprint {
            return Err(RouterError::Conflict(fingerprint_mismatch.into()));
        }
        if self.retirement_pending_receipt != Some(receipt) {
            return Err(RouterError::Conflict(retirement_pending_required.into()));
        }
        self.projection_watermark
            .cloned()
            .ok_or_else(|| RouterError::Conflict(projection_watermark_required.into()))
    }
}

fn require_ordered_retirement_target(
    target_graph_request_fingerprint: [u8; 32],
    projection_watermark: Option<&gleaph_graph_kernel::plan_exec::MutationTokenShard>,
    graph_request_fingerprint: [u8; 32],
    fingerprint_mismatch: &'static str,
    projection_watermark_required: &'static str,
) -> Result<(), RouterError> {
    if target_graph_request_fingerprint != graph_request_fingerprint {
        return Err(RouterError::Conflict(fingerprint_mismatch.into()));
    }
    if projection_watermark.is_none() {
        return Err(RouterError::Conflict(projection_watermark_required.into()));
    }
    Ok(())
}

fn exact_completed_ordered_retirement_replay<Receipt: PartialEq>(
    existing_graph_request_fingerprint: &[u8; 32],
    existing_receipt: &Receipt,
    graph_request_fingerprint: [u8; 32],
    receipt: &Receipt,
    fingerprint_mismatch: &'static str,
    ordered_replay_payload_required: &'static str,
) -> Result<OrderedBatchRetirementUpdate, RouterError> {
    if existing_graph_request_fingerprint != &graph_request_fingerprint {
        return Err(RouterError::Conflict(fingerprint_mismatch.into()));
    }
    if existing_receipt == receipt {
        return Ok(OrderedBatchRetirementUpdate::IdempotentNoop);
    }
    Err(RouterError::Conflict(
        ordered_replay_payload_required.into(),
    ))
}

#[cfg(test)]
pub(crate) fn reset_mutation_gc_cursor_for_test() {
    MUTATION_GC_CURSOR.with_borrow_mut(|cursor| *cursor = None);
}

/// Non-terminal reservation count for `mutation_id` from the reverse index (ADR 0030).
/// The row exists iff the count is non-zero, so a missing row reads as `0`.
fn reservation_slot_count_raw(mutation_id: MutationId) -> u32 {
    ROUTER_MUTATION_RESERVATION_INDEX
        .with_borrow(|idx| idx.get(&mutation_id).map_or(0, |entry| entry.nonterminal))
}

/// `true` while `mutation_id` still owns at least one non-terminal reservation — its record must
/// not be GC'd, since the reclaim reconciler needs it to make a terminal-failure decision.
fn reservation_slot_pinned_raw(mutation_id: MutationId) -> bool {
    reservation_slot_count_raw(mutation_id) > 0
}

/// `true` while `(graph_id, mutation_id)` still owns at least one pending unique-effect discovery
/// row — its record must not be GC'd, since Driver 2 reads this record's terminal completion state
/// before it removes the row (ADR 0030). A `Release`/orphan mutation has no reservation, so
/// this is its only GC pin.
fn pending_effect_pinned_raw(graph_id: GraphId, mutation_id: MutationId) -> bool {
    crate::facade::stable::unique_effect_pending::pending_effect_pinned(graph_id, mutation_id)
}

/// A pending update chunk still needs every row outcome, including completed zero-effect rows.
/// The persisted request identity is the link; no key parsing or scan over unrelated jobs.
fn bulk_load_update_replay_required(identity: &RouterMutationRequestIdentityV1) -> bool {
    identity.bulk_load_chunk().is_some_and(|key| {
        RouterStore::new()
            .bulk_load_chunk_receipt(key.job_mutation_id, key.chunk_index)
            .is_some_and(|child| {
                child.updated_row_count.is_some() && !child.progress.is_completed()
            })
    })
}

/// Scan up to `budget` records starting strictly after `start_after`, removing the terminal
/// ones their session released (acknowledged, or the session gone or past its lease) that no
/// obligation pins. Returns `(scanned, removed, last_examined_key)`. Non-terminal records are
/// never evicted.
fn evict_expired_client_mutation_keys(
    start_after: Option<&ClientMutationKey>,
    budget: usize,
    now: u64,
) -> (u32, u32, Option<ClientMutationKey>, Vec<ClientMutationKey>) {
    let mut scanned: u32 = 0;
    let mut last_key: Option<ClientMutationKey> = None;
    let mut expired_bulk_loads = Vec::new();
    // Each evictable candidate is captured with its `mutation_id` so the apply removes the reverse
    // index row in lockstep with the record (ADR 0030): one read-only preflight, then a
    // failure-free apply, never a partial removal.
    let mut expired: Vec<(ClientMutationKey, MutationId)> = Vec::new();
    let mut abandoned: Vec<(ClientMutationKey, RouterMutationRecord)> = Vec::new();
    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|m| {
        let lower = match start_after {
            Some(key) => Bound::Excluded(*key),
            None => Bound::Unbounded,
        };
        for entry in m.range((lower, Bound::Unbounded)).take(budget) {
            let key = *entry.key();
            let record = entry.value();
            scanned += 1;
            // ADR 0029: only *terminal* sagas are TTL-evictable. A non-terminal
            // saga (CanonicalPending / CanonicalCommitted / ProjectionPending / Routing) is
            // retained as a recovery target so the recovery driver can still converge it;
            // evicting it would silently strand unfinished cross-canister work.
            //
            // ADR 0030: even a *terminal* record stays pinned while it still owns a
            // non-terminal reservation — the reclaim reconciler resolves a reservation's claim to
            // this record to decide a terminal failure, so evicting it would strand that claim.
            // It also stays pinned while any pending unique-effect discovery row remains, since
            // Driver 2 reads this record's completion state before removing the row (the only pin a
            // Release/orphan mutation has, as it owns no reservation).
            let released = mutation_record_released(&key, now);
            let expired_terminal = record.is_terminal() && released;
            // A request its session released before it reached any Graph can no longer be
            // retried, and its id would hold back the retired watermark for good: it ends as
            // abandoned (no canonical write happened, so the terminal failure is exact), and a
            // later lap evicts it.
            if !record.is_terminal()
                && released
                && never_dispatched(&record, now)
                && !reservation_slot_pinned_raw(record.as_v1().mutation_id)
                && !pending_effect_pinned_raw(key.graph_id, record.as_v1().mutation_id)
            {
                let mut ended = record;
                ended.as_v1_mut().terminal_failure =
                    Some("abandoned before dispatch: its mutation session ended".into());
                ended.as_v1_mut().routing_in_progress = false;
                ended.mark_terminal_at_ns(now);
                abandoned.push((key, ended));
                last_key = Some(key);
                continue;
            }
            // A scalar record still owes the Graph a retirement (ADR 0137): its journal evidence is `Active`
            // and unreclaimable, so evicting the record first would leave nobody able to retire it. Same shape as the
            // reservation/effect pins below - an outstanding obligation outlives the retention window.
            if expired_terminal && record.scalar_retirement_pending() {
                last_key = Some(key);
                continue;
            }
            if expired_terminal
                && matches!(
                    record.payload(),
                    RouterMutationPayloadV1::BulkLoadCoordinator(_)
                )
            {
                // Bulk parents own a durable receipt range and must be cleaned by the dedicated
                // bounded GC step.  Do not remove the client binding here: the GC step advances
                // the durable receipt cursor and removes the parent only after the child range is
                // empty.
                expired_bulk_loads.push(key);
            } else if expired_terminal
                && !bulk_load_update_replay_required(&record.as_v1().request_identity)
                && !reservation_slot_pinned_raw(record.as_v1().mutation_id)
                && !pending_effect_pinned_raw(key.graph_id, record.as_v1().mutation_id)
            {
                expired.push((key, record.as_v1().mutation_id));
            }
            last_key = Some(key);
        }
    });
    if !abandoned.is_empty() {
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| {
            for (key, record) in abandoned {
                m.insert(key, record);
            }
        });
    }
    let removed = expired.len() as u32;
    if removed > 0 {
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| {
            for (key, _) in &expired {
                m.remove(key);
            }
        });
        // Defensive: the reverse row is already absent for an unpinned mutation (it is removed when
        // the last non-terminal reservation leaves), but remove it here too so record and reverse
        // row can never diverge.
        ROUTER_MUTATION_RESERVATION_INDEX.with_borrow_mut(|idx| {
            for (_, mutation_id) in &expired {
                idx.remove(mutation_id);
            }
        });
    }
    (scanned, removed, last_key, expired_bulk_loads)
}

/// Whether `record` never reached a Graph and no live routing owner may still send it: a scalar
/// record without a dispatch envelope or outcome, or an ordered batch still routing, whose
/// routing lease (if any) has lapsed.
fn never_dispatched(record: &RouterMutationRecord, now: u64) -> bool {
    let routing_owner_live = record.as_v1().routing_in_progress
        && record
            .as_v1()
            .routing_lease_ns
            .is_none_or(|started| now.saturating_sub(started) <= ROUTING_LEASE_TTL_NS);
    if routing_owner_live {
        return false;
    }
    match record.payload() {
        RouterMutationPayloadV1::Scalar { shards, retirement } => {
            shards.is_empty()
                && retirement.is_none()
                && record.as_v1().completed_row_count.is_none()
                && record.as_v1().request_identity.bulk_load_chunk().is_none()
        }
        RouterMutationPayloadV1::OrderedEdgeBatchRouting
        | RouterMutationPayloadV1::OrderedVertexBatchRouting
        | RouterMutationPayloadV1::OrderedMixedBatchRouting => true,
        _ => false,
    }
}

/// Drop the heavy fields of a fully completed + projected record. The resolved
/// label/property tables and the shard fan-out are never read again once replay
/// short-circuits on `completed_row_count` (ADR 0025); `mutation_id`,
/// `created_at_ns`, `terminal_at_ns`, request identity (including its bulk chunk owner), and
/// `completed_row_count` remain for idempotent replay and retention decisions.
pub(crate) fn compact_completed_record(record: &mut RouterMutationRecord) {
    use crate::facade::stable::label_stats::RouterMutationPayloadV1;
    record.as_v1_mut().resolved_labels = None;
    record.as_v1_mut().resolved_properties = None;
    // ADR 0025: scalar terminal representation stays `Scalar { shards: [] }`.
    // The retirement obligation was captured into `Scalar::retirement` before this call, so
    // dropping the dispatch envelope here cannot also drop what the record still owes.
    match record.payload().clone() {
        RouterMutationPayloadV1::BulkLoadCoordinator(_) => {}
        RouterMutationPayloadV1::Scalar { .. } => {
            record.payload_mut().scalar_clear_shards();
        }
        RouterMutationPayloadV1::OrderedEdgeBatchRouting
        | RouterMutationPayloadV1::OrderedEdgeBatch(_)
        | RouterMutationPayloadV1::OrderedVertexBatchRouting
        | RouterMutationPayloadV1::OrderedVertexBatch(_)
        | RouterMutationPayloadV1::OrderedMixedBatchRouting
        | RouterMutationPayloadV1::OrderedMixedBatch(_)
        | RouterMutationPayloadV1::CompletedOrderedEdgeBatch { .. }
        | RouterMutationPayloadV1::CompletedOrderedVertexBatch { .. }
        | RouterMutationPayloadV1::CompletedOrderedMixedBatch { .. } => {}
    }
    record.mark_terminal_at_ns(ic_time_ns());
}

impl RouterStore {
    /// Allocates the next mutation id from the durable counter; ids start at 1 and are never
    /// reused.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::IdExhausted`] when the mutation counter would overflow.
    pub fn allocate_mutation_id(&self) -> Result<MutationId, RouterError> {
        ROUTER_MUTATION_COUNTER.with_borrow_mut(|counter| {
            let next = counter
                .get()
                .checked_add(1)
                .ok_or_else(|| RouterError::IdExhausted("mutation_id".into()))?;
            if next == 0 {
                return Err(RouterError::IdExhausted("mutation_id".into()));
            }
            counter.set(next);
            Ok(MutationId::new(next))
        })
    }

    /// Reserves the scalar GQL/prepared mutation of `key`, fingerprinted by `request_fingerprint`:
    /// a new record with a fresh mutation id, or a replay of the record already there.
    /// `routing_owner` in the result says whether this caller must route the mutation.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::Conflict`] when `key` already names a different request, when its
    /// mutation terminally failed (carrying the stored error), or when another caller holds a live
    /// routing lease on it, and [`RouterError::IdExhausted`] when no mutation id is left.
    pub fn reserve_mutation_id_for_client_key(
        &self,
        key: ClientMutationKey,
        request_fingerprint: [u8; 32],
    ) -> Result<ClientMutationReservation, RouterError> {
        self.reserve_mutation_id_for_client_key_at(key, request_fingerprint, ic_time_ns())
    }

    pub(crate) fn reserve_mutation_id_for_client_key_at(
        &self,
        key: ClientMutationKey,
        request_fingerprint: [u8; 32],
        now: u64,
    ) -> Result<ClientMutationReservation, RouterError> {
        self.reserve_plan_mutation_at(
            key,
            RouterMutationRequestIdentityV1::PlanExecution {
                request_fingerprint,
                bulk_load_chunk: None,
            },
            now,
        )
    }

    pub(crate) fn reserve_bulk_load_update_row(
        &self,
        key: ClientMutationKey,
        request_fingerprint: [u8; 32],
        chunk: crate::facade::stable::bulk_load::BulkLoadChunkReceiptKey,
    ) -> Result<ClientMutationReservation, RouterError> {
        self.reserve_plan_mutation_at(
            key,
            RouterMutationRequestIdentityV1::PlanExecution {
                request_fingerprint,
                bulk_load_chunk: Some(chunk),
            },
            ic_time_ns(),
        )
    }

    /// Reserves the mutation of `key`, a key [`RouterStore::admit_mutation_request`] admitted
    /// (or a bulk-load row under one): a new record, or a replay of the one there.
    pub(super) fn reserve_plan_mutation_at(
        &self,
        key: ClientMutationKey,
        identity: RouterMutationRequestIdentityV1,
        now: u64,
    ) -> Result<ClientMutationReservation, RouterError> {
        if !matches!(
            identity,
            RouterMutationRequestIdentityV1::PlanExecution { .. }
        ) {
            return Err(RouterError::InvalidArgument(
                "scalar reservation requires plan execution identity".into(),
            ));
        }
        if let Some(mut record) = ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|m| m.get(&key)) {
            if record.as_v1().request_identity.request_fingerprint()
                != identity.request_fingerprint()
                || record.as_v1().request_identity.bulk_load_chunk() != identity.bulk_load_chunk()
            {
                return Err(RouterError::Conflict(
                    "mutation request was already used for a different request".into(),
                ));
            }
            // ADR 0030: a terminally-failed mutation is irreversible — never re-dispatch it
            // under this key. The reclaim reconciler relies on this: once it cancels a reservation
            // on terminal-failure grounds, no later canonical write for this mutation can arrive, so
            // the same key must keep returning the stored terminal error (a new key starts fresh).
            if let Some(error) = &record.as_v1().terminal_failure {
                return Err(RouterError::Conflict(error.clone()));
            }
            // Ordered replay payloads own their durable Graph target rather than the scalar shard
            // list. They must never enter the pristine scalar-reservation branch below, even when
            // the request is retried after the ordinary client-key TTL.
            if matches!(
                record.payload(),
                RouterMutationPayloadV1::OrderedEdgeBatch(_)
                    | RouterMutationPayloadV1::OrderedVertexBatch(_)
                    | RouterMutationPayloadV1::OrderedMixedBatch(_)
                    | RouterMutationPayloadV1::CompletedOrderedEdgeBatch { .. }
                    | RouterMutationPayloadV1::CompletedOrderedVertexBatch { .. }
                    | RouterMutationPayloadV1::CompletedOrderedMixedBatch { .. }
            ) {
                return Ok(ClientMutationReservation {
                    mutation_id: record.as_v1().mutation_id,
                    routing_owner: false,
                });
            }
            if record.as_v1().routing_in_progress {
                // ADR 0029: honor an unexpired routing lease, but let a retry reclaim one whose
                // owner crashed before persisting the dispatch envelope.
                // Reclaiming is safe — `routing_in_progress == true` implies no envelope and
                // thus no canonical write has happened yet.
                let lease_live = record
                    .as_v1()
                    .routing_lease_ns
                    .is_some_and(|started| now.saturating_sub(started) <= ROUTING_LEASE_TTL_NS);
                if lease_live {
                    return Err(RouterError::Conflict(
                        "mutation request is already in progress; retry later".into(),
                    ));
                }
                record.as_v1_mut().routing_lease_ns = Some(now);
                let mutation_id = record.as_v1().mutation_id;
                ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| {
                    m.insert(key, record);
                });
                return Ok(ClientMutationReservation {
                    mutation_id,
                    routing_owner: true,
                });
            }
            if record.shards().unwrap_or_default().is_empty()
                && record.as_v1().completed_row_count.is_none()
            {
                record.as_v1_mut().routing_in_progress = true;
                record.as_v1_mut().routing_lease_ns = Some(now);
                let mutation_id = record.as_v1().mutation_id;
                ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| {
                    m.insert(key, record);
                });
                return Ok(ClientMutationReservation {
                    mutation_id,
                    routing_owner: true,
                });
            }
            return Ok(ClientMutationReservation {
                mutation_id: record.as_v1().mutation_id,
                routing_owner: false,
            });
        }
        if identity.bulk_load_chunk().is_some() && !bulk_load_update_replay_required(&identity) {
            return Err(RouterError::Conflict(
                "bulk-load update row requires a pending chunk".into(),
            ));
        }
        let mutation_id = self.allocate_mutation_id()?;
        let mut record = RouterMutationRecord::new(mutation_id, now, [0; 32]);
        record.as_v1_mut().request_identity = identity;
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| m.insert(key, record));
        // Amortized GC (ADR 0025): every new reservation evicts a bounded
        // slice of expired records, so the journal stays bounded automatically without a
        // timer or a separate time-ordered index.
        self.gc_expired_client_mutation_keys(now);
        Ok(ClientMutationReservation {
            mutation_id,
            routing_owner: true,
        })
    }

    /// Amortized, automatic eviction of expired records. Advances a heap round-robin
    /// cursor over the journal keyspace, examining [`MUTATION_GC_BUDGET`] records per
    /// call and wrapping at the end. Driven by [`reserve_mutation_id_for_client_key_at`]
    /// (the sole growth source), so the journal converges to its TTL working set.
    pub(crate) fn gc_expired_client_mutation_keys(&self, now: u64) -> bool {
        let start = MUTATION_GC_CURSOR.with_borrow(|cursor| *cursor);
        let (scanned, _removed, last_key, expired_bulk_loads) =
            evict_expired_client_mutation_keys(start.as_ref(), MUTATION_GC_BUDGET as usize, now);
        let bulk_gc_pending = self.drive_expired_bulk_load_gc(&expired_bulk_loads, now);
        self.gc_expired_mutation_sessions(now);
        // A bulk parent with receipts remaining must be revisited on the next write.  Resetting
        // the ordinary journal cursor prevents a short final page from skipping that parent until
        // a later round-robin lap.
        let next = if bulk_gc_pending || scanned < MUTATION_GC_BUDGET {
            None
        } else {
            last_key
        };
        MUTATION_GC_CURSOR.with_borrow_mut(|cursor| *cursor = next);
        bulk_gc_pending
    }

    /// Drive one bounded receipt-GC step for each expired bulk parent found in the current journal
    /// slice.  A child that is still pending keeps the parent for a later recovery lap; malformed
    /// durable bulk state remains a corruption trap rather than being silently evicted.
    fn drive_expired_bulk_load_gc(&self, keys: &[ClientMutationKey], now: u64) -> bool {
        let mut pending = false;
        for key in keys {
            match self.bulk_load_receipt_gc_step(*key, now) {
                Ok(step) => pending |= !step.done,
                Err(RouterError::Busy { .. }) => pending = true,
                Err(error) => panic!("bulk-load receipt GC failed: {error}"),
            }
        }
        pending
    }

    /// Remove released client-mutation records in a bounded, paginated pass. The journal
    /// (`ROUTER_MUTATION_BY_CLIENT_KEY`) is keyed by `(session, seq, row, graph)`, so eviction
    /// scans a budgeted slice of the keyspace per call; the operator drives it to completion by
    /// feeding `next_cursor` back as `start_after`.
    ///
    /// Only terminal records whose session acknowledged them or ended are removed, and none an
    /// obligation pins; anything a client may still retry stays for idempotent replay.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::NotAuthorized`] when `caller` lacks `MANAGE_FEDERATION`, and
    /// [`RouterError::InvalidArgument`] when `max_scan` is 0.
    pub fn admin_sweep_expired_client_mutation_keys(
        &self,
        caller: Principal,
        start_after: Option<ClientMutationKey>,
        max_scan: u32,
    ) -> Result<AdminSweepMutationKeysStepResult, RouterError> {
        self.admin_sweep_expired_client_mutation_keys_at(
            caller,
            start_after,
            max_scan,
            ic_time_ns(),
        )
    }

    pub(crate) fn admin_sweep_expired_client_mutation_keys_at(
        &self,
        caller: Principal,
        start_after: Option<ClientMutationKey>,
        max_scan: u32,
        now: u64,
    ) -> Result<AdminSweepMutationKeysStepResult, RouterError> {
        auth::require_cap(&caller, gleaph_auth::AdminCaps::MANAGE_FEDERATION)?;
        if max_scan == 0 {
            return Err(RouterError::InvalidArgument(
                "max_scan must be greater than zero".into(),
            ));
        }

        let (scanned, removed, last_key, expired_bulk_loads) =
            evict_expired_client_mutation_keys(start_after.as_ref(), max_scan as usize, now);
        let _bulk_gc_pending = self.drive_expired_bulk_load_gc(&expired_bulk_loads, now);

        // Fewer entries scanned than the budget means the range was exhausted.
        let done = scanned < max_scan;
        Ok(AdminSweepMutationKeysStepResult {
            scanned,
            removed,
            next_cursor: if done { None } else { last_key },
            done,
        })
    }

    /// The retired watermark: the lowest mutation id the Router may still dispatch to a Graph
    /// or retire there (its lowest unsettled mutation), or the next id the counter issues when
    /// none is unsettled. Every lower id is settled for good; retirements carry this so Graphs
    /// drop their journal entries below it.
    pub fn retired_watermark(&self) -> MutationId {
        ROUTER_MUTATION_BY_CLIENT_KEY
            .with_borrow(super::super::stable::mutation_journal::MutationJournal::lowest_unsettled)
            .unwrap_or_else(|| {
                MutationId::new(
                    ROUTER_MUTATION_COUNTER
                        .with_borrow(|counter| *counter.get())
                        .saturating_add(1),
                )
            })
    }

    /// The mutation record stored under `key`, or `None` when there is none (never reserved or
    /// already evicted).
    #[must_use]
    pub fn router_mutation_record(&self, key: &ClientMutationKey) -> Option<RouterMutationRecord> {
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|m| m.get(key))
    }

    /// Whether the record under `key` is the **same mutation** as `mutation_id` **and** has reached a
    /// terminal lifecycle phase (completed or terminally failed) — i.e. that exact mutation's effect
    /// generation has finished, so Driver 2 (ADR 0030) may safely drain its pending effects.
    /// `None` when the record is gone (the GC pin should prevent this while a pending-effect row
    /// remains) **or** when `record.as_v1().mutation_id != mutation_id` (a same-client-key retry recycled the
    /// record onto a *different* mutation, so this record cannot prove the pending mutation terminal);
    /// both are hold signals, never a drain.
    #[cfg_attr(
        not(target_family = "wasm"),
        allow(
            dead_code,
            reason = "driven by the wasm recovery timer (Driver 2); resolvers are unit-tested"
        )
    )]
    pub(crate) fn mutation_terminal_for(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
    ) -> Option<bool> {
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|m| {
            m.get(key)
                .filter(|record| record.as_v1().mutation_id == mutation_id)
                .map(|record| record.is_terminal())
        })
    }

    /// Record a recovery diagnostic on a mutation, surfaced by `mutation_status` (ADR 0029).
    /// No-op if the record is gone or already terminal.
    ///
    /// # Errors
    ///
    /// Currently never returns `Err`.
    pub fn record_router_mutation_last_error(
        &self,
        key: &ClientMutationKey,
        error: String,
    ) -> Result<(), RouterError> {
        let error = crate::facade::stable::label_stats::bound_mutation_recovery_diagnostic(error);
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| {
            if let Some(mut record) = m.get(key)
                && !record.is_terminal()
            {
                record.as_v1_mut().last_error = Some(error);
                m.insert(*key, record);
            }
            Ok(())
        })
    }

    /// Establish irreversible terminal-failure as Cancel grounds for the reclaim reconciler (ADR
    /// 0030), no `await`. Returns `true` iff — after this call — mutation `mutation_id` under
    /// `key` is terminally failed, so the caller may cancel its reservation **and** decrement the
    /// non-terminal count in this same message. The record-side gate (the proof's all-`proof_scope`-
    /// absent half is the caller's):
    /// - `mutation_id` must match the record (guards a recycled/reused client key);
    /// - already `terminal_failure` ⇒ `true` (idempotent — a *sibling* reservation of the same
    ///   already-failed mutation is still cancelable, and the predicate below would reject it);
    /// - otherwise eligible only if [`RouterMutationRecord::is_uncommitted_dispatch`]: a durable
    ///   dispatch envelope exists but no shard's canonical write committed and routing is released.
    ///
    /// The predicate re-check is the recovery race guard: between the proof's absence read and this
    /// commit, a same-key retry may have re-routed the mutation (`Routing`) or a canonical write may
    /// have completed on a shard. Either makes it ineligible, the flip is refused (`false`), and the
    /// caller must `hold` rather than cancel.
    pub(crate) fn terminally_fail_uncommitted_dispatch(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        error: String,
    ) -> bool {
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| {
            let Some(mut record) = m.get(key) else {
                return false;
            };
            if record.as_v1().mutation_id != mutation_id {
                return false;
            }
            if record.as_v1().terminal_failure.is_some() {
                return true;
            }
            if !record.is_uncommitted_dispatch() {
                return false;
            }
            let error =
                crate::facade::stable::label_stats::bound_mutation_recovery_diagnostic(error);
            record.as_v1_mut().terminal_failure = Some(error);
            record.mark_terminal_at_ns(ic_time_ns());
            m.insert(*key, record);
            true
        })
    }

    /// Read-only overflow preflight for the non-terminal reservation count of `mutation_id` (ADR
    /// 0030). `fresh_upper` is the *maximum* number of reservations a Try could freshly
    /// insert (its claim count); the actual fresh count is `<= fresh_upper`. Returns `Err` if even
    /// that upper bound would overflow `u32`, so the count is rejected **before** any reservation is
    /// written. Once this passes, [`apply_reservation_slots`](Self::apply_reservation_slots) with the
    /// real fresh count is infallible. Mutates nothing.
    pub(crate) fn preflight_reservation_slots(
        &self,
        mutation_id: MutationId,
        fresh_upper: u32,
    ) -> Result<(), RouterError> {
        reservation_slot_count_raw(mutation_id)
            .checked_add(fresh_upper)
            .ok_or_else(|| {
                RouterError::Internal(format!(
                    "non-terminal reservation count overflow for mutation {mutation_id}"
                ))
            })
            .map(|_| ())
    }

    /// Apply of a Try's fresh reservations to the reverse index (ADR 0030): bump
    /// `mutation_id`'s non-terminal count by `fresh`, creating the row (pinned to `key`) on the
    /// first reservation. Must run in the same no-`await` message as the reservation insert and only
    /// after [`preflight_reservation_slots`](Self::preflight_reservation_slots) has cleared overflow.
    /// A `fresh` of zero (a pure idempotent replay) is a no-op, so replays never create a row.
    ///
    /// This is a GC-pin safety mechanism, so it is **fail-closed**: rather than masking a corrupt
    /// count, it traps (rolling back the whole message) if an existing row is owned by a different
    /// client key — `mutation_id` maps to exactly one [`ClientMutationKey`] — or if the bump
    /// overflows despite the preflight (which would mean the preflight was bypassed). On the IC a
    /// trap is the only rollback, so an inconsistency must trap here, not be silently absorbed.
    pub(crate) fn apply_reservation_slots(
        &self,
        mutation_id: MutationId,
        key: &ClientMutationKey,
        fresh: u32,
    ) {
        if fresh == 0 {
            return;
        }
        ROUTER_MUTATION_RESERVATION_INDEX.with_borrow_mut(|idx| {
            let nonterminal = match idx.get(&mutation_id) {
                Some(existing) => {
                    assert!(
                        &existing.client_key == key,
                        "reverse index row for mutation {mutation_id} is owned by a different \
                         client key; a mutation_id must map to exactly one ClientMutationKey \
                         (ADR 0030)"
                    );
                    existing.nonterminal.checked_add(fresh).unwrap_or_else(|| {
                        panic!(
                            "non-terminal reservation count for mutation {mutation_id} overflowed \
                             on apply despite the overflow preflight (ADR 0030)"
                        )
                    })
                }
                None => fresh,
            };
            idx.insert(
                mutation_id,
                MutationReservationIndexEntry {
                    client_key: *key,
                    nonterminal,
                },
            );
        });
    }

    /// Release of one non-terminal reservation slot for `mutation_id` (ADR 0030): decrement
    /// the count on a `FreshlyCommitted` Confirm or a reclaim Cancel, removing the row when it
    /// reaches zero (which un-pins the owning record for TTL GC).
    ///
    /// This is a GC-pin safety mechanism, so it is **fail-closed**: every release must correspond to
    /// a reservation counted at Try, so a missing row (or a stored count already at zero, which the
    /// row invariant forbids) is an under-count that would let a pinned record be GC'd while a
    /// non-terminal sibling reservation still depends on it. Rather than mask it with a no-op, this
    /// traps, rolling back the Confirm/Cancel that issued the bad release in the same message.
    pub(crate) fn release_reservation_slot(&self, mutation_id: MutationId) {
        ROUTER_MUTATION_RESERVATION_INDEX.with_borrow_mut(|idx| {
            let mut entry = idx.get(&mutation_id).unwrap_or_else(|| {
                panic!(
                    "reservation slot release for mutation {mutation_id} with no reverse index row: \
                     a Confirm/Cancel decremented a reservation that was never counted at Try \
                     (ADR 0030)"
                )
            });
            entry.nonterminal = entry.nonterminal.checked_sub(1).unwrap_or_else(|| {
                panic!(
                    "reservation slot release for mutation {mutation_id} at zero count: the reverse \
                     index row must not exist with a zero count (ADR 0030)"
                )
            });
            if entry.nonterminal == 0 {
                idx.remove(&mutation_id);
            } else {
                idx.insert(mutation_id, entry);
            }
        });
    }

    /// Resolve a reservation's claim (`mutation_id`) to the owning record's [`ClientMutationKey`] via
    /// the reverse index (ADR 0030). The reclaim reconciler uses this to find the record for
    /// a terminal-failure decision; a missing row means no non-terminal reservation remains, so the
    /// reconciler must `hold` rather than guess.
    pub(crate) fn reservation_index_client_key(
        &self,
        mutation_id: MutationId,
    ) -> Option<ClientMutationKey> {
        ROUTER_MUTATION_RESERVATION_INDEX
            .with_borrow(|idx| idx.get(&mutation_id).map(|entry| entry.client_key))
    }

    /// Bounded scan for sagas the recovery driver can converge: non-terminal records that
    /// have a persisted dispatch envelope and are not currently held by an active routing
    /// lease (ADR 0029). Returns `(recoverable_keys, last_examined, scanned)`; the
    /// caller advances a round-robin cursor with `last_examined`.
    #[must_use]
    pub fn scan_recoverable_mutations(
        &self,
        start_after: Option<&ClientMutationKey>,
        budget: usize,
    ) -> (Vec<ClientMutationKey>, Option<ClientMutationKey>, u32) {
        let mut scanned: u32 = 0;
        let mut last_key: Option<ClientMutationKey> = None;
        let mut recoverable: Vec<ClientMutationKey> = Vec::new();
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|m| {
            let lower = match start_after {
                Some(key) => Bound::Excluded(*key),
                None => Bound::Unbounded,
            };
            for entry in m.range((lower, Bound::Unbounded)).take(budget) {
                let key = *entry.key();
                let record = entry.value();
                scanned += 1;
                let has_dispatch_envelope = !record.shards().unwrap_or_default().is_empty()
                    || matches!(
                        record.payload(),
                        RouterMutationPayloadV1::OrderedEdgeBatch(_)
                            | RouterMutationPayloadV1::OrderedVertexBatch(_)
                            | RouterMutationPayloadV1::OrderedMixedBatch(_)
                    );
                if !record.as_v1().routing_in_progress
                    && !record.is_terminal()
                    && has_dispatch_envelope
                {
                    recoverable.push(key);
                }
                last_key = Some(key);
            }
        });
        (recoverable, last_key, scanned)
    }

    fn transition_scalar_reservation_to_ordered_payload(
        key: &ClientMutationKey,
        mutation_id: MutationId,
        transition: OrderedBatchTransition,
    ) -> Result<(), RouterError> {
        let OrderedBatchTransition {
            request_identity,
            resolved_labels,
            resolved_properties,
            payload,
            errors,
        } = transition;
        let key = *key;
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| {
            let mut record = m
                .get(&key)
                .ok_or_else(|| RouterError::Internal("client mutation record missing".into()))?;
            let v1 = record.as_v1_mut();
            if v1.mutation_id != mutation_id {
                return Err(RouterError::Conflict(errors.mutation_id_mismatch.into()));
            }
            if v1.request_identity.request_fingerprint() != request_identity.request_fingerprint() {
                return Err(RouterError::Conflict(
                    errors.request_fingerprint_mismatch.into(),
                ));
            }
            if !v1.routing_in_progress {
                return Err(RouterError::Conflict(
                    errors.inactive_routing_reservation.into(),
                ));
            }
            if v1.completed_row_count.is_some() {
                return Err(RouterError::Conflict(errors.already_completed.into()));
            }
            if !matches!(
                v1.payload,
                RouterMutationPayloadV1::Scalar { ref shards, .. } if shards.is_empty()
            ) {
                return Err(RouterError::Conflict(
                    errors.non_pristine_scalar_reservation.into(),
                ));
            }
            v1.request_identity = request_identity;
            v1.resolved_labels = Some(resolved_labels);
            v1.resolved_properties = Some(resolved_properties);
            v1.payload = payload;
            v1.routing_in_progress = false;
            v1.routing_lease_ns = None;
            if record.to_bytes().len() > MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES {
                return Err(RouterError::InvalidArgument(errors.oversized_record.into()));
            }
            m.insert(key, record);
            Ok(())
        })
    }

    fn apply_ordered_batch_retirement<F>(
        key: &ClientMutationKey,
        mutation_id: MutationId,
        mutation_id_mismatch: &'static str,
        update_payload: F,
    ) -> Result<(), RouterError>
    where
        F: FnOnce(
            &mut RouterMutationPayloadV1,
        ) -> Result<OrderedBatchRetirementUpdate, RouterError>,
    {
        let key = *key;
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| {
            let mut record = m
                .get(&key)
                .ok_or_else(|| RouterError::Internal("client mutation record missing".into()))?;
            let update = {
                let v1 = record.as_v1_mut();
                if v1.mutation_id != mutation_id {
                    return Err(RouterError::Conflict(mutation_id_mismatch.into()));
                }
                update_payload(&mut v1.payload)?
            };
            match update {
                OrderedBatchRetirementUpdate::Persist => {
                    m.insert(key, record);
                }
                OrderedBatchRetirementUpdate::Completed { row_count } => {
                    let v1 = record.as_v1_mut();
                    v1.completed_row_count = Some(row_count);
                    v1.resolved_labels = None;
                    v1.resolved_properties = None;
                    v1.routing_in_progress = false;
                    v1.routing_lease_ns = None;
                    record.mark_terminal_at_ns(ic_time_ns());
                    m.insert(key, record);
                }
                OrderedBatchRetirementUpdate::IdempotentNoop => {}
            }
            Ok(())
        })
    }

    fn apply_ordered_batch_progress_update<F>(
        key: &ClientMutationKey,
        mutation_id: MutationId,
        mutation_id_mismatch: &'static str,
        update_payload: F,
    ) -> Result<(), RouterError>
    where
        F: FnOnce(&mut RouterMutationPayloadV1) -> Result<OrderedBatchProgressUpdate, RouterError>,
    {
        let key = *key;
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| {
            let mut record = m
                .get(&key)
                .ok_or_else(|| RouterError::Internal("client mutation record missing".into()))?;
            let update = {
                let v1 = record.as_v1_mut();
                if v1.mutation_id != mutation_id {
                    return Err(RouterError::Conflict(mutation_id_mismatch.into()));
                }
                update_payload(&mut v1.payload)?
            };
            match update {
                OrderedBatchProgressUpdate::Persist => {
                    m.insert(key, record);
                }
                OrderedBatchProgressUpdate::IdempotentNoop => {}
            }
            Ok(())
        })
    }

    /// Atomically transition a pristine scalar reservation to an ordered Graph replay payload.
    ///
    /// The public fingerprint and item count remain Router-owned identity; the target validates
    /// the independently encoded Graph request fingerprint before the routing lease is released.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::InvalidArgument`] when `request_identity` is not `OrderedEdgeBatch`,
    /// when `target` is invalid, not `CanonicalPending`, or its item count does not match the
    /// identity, or
    /// when the new record exceeds the safe inter-canister payload bound;
    /// [`RouterError::Internal`] when no record exists under `key`; and [`RouterError::Conflict`]
    /// when `mutation_id` or the public fingerprint does not match, or the record is not an active,
    /// pristine scalar routing reservation.
    pub fn transition_to_ordered_edge_batch(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        request_identity: RouterMutationRequestIdentityV1,
        resolved_labels: ResolvedLabelTable,
        resolved_properties: ResolvedPropertyTable,
        target: crate::facade::stable::label_stats::RouterOrderedEdgeBatchTargetV1,
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::{
            OrderedEdgeBatchTargetProgressV1, RouterMutationRequestIdentityV1,
            RouterOrderedEdgeBatchReplayV1,
        };
        let public_item_count = match &request_identity {
            RouterMutationRequestIdentityV1::OrderedEdgeBatch {
                public_item_count, ..
            } => *public_item_count,
            _ => {
                return Err(RouterError::InvalidArgument(
                    "ordered edge batch transition requires an OrderedEdgeBatch request identity"
                        .into(),
                ));
            }
        };
        target.validate()?;
        if target.request.items.len() != public_item_count as usize {
            return Err(RouterError::InvalidArgument(
                "ordered public item count does not match Graph request".into(),
            ));
        }
        if !matches!(
            target.progress,
            OrderedEdgeBatchTargetProgressV1::CanonicalPending
        ) {
            return Err(RouterError::InvalidArgument(
                "ordered Graph target must be pristine at admission".into(),
            ));
        }
        Self::transition_scalar_reservation_to_ordered_payload(
            key,
            mutation_id,
            OrderedBatchTransition {
                request_identity,
                resolved_labels,
                resolved_properties,
                payload: RouterMutationPayloadV1::OrderedEdgeBatch(Box::new(
                    RouterOrderedEdgeBatchReplayV1 { target },
                )),
                errors: OrderedBatchTransitionErrors {
                    mutation_id_mismatch: "mutation_id mismatch at ordered batch transition",
                    request_fingerprint_mismatch: "public request fingerprint mismatch at ordered batch transition",
                    inactive_routing_reservation: "ordered batch transition requires an active routing reservation",
                    already_completed: "ordered batch transition refused: record already completed",
                    non_pristine_scalar_reservation: "ordered batch transition requires a pristine scalar reservation",
                    oversized_record: "ordered edge batch record exceeds safe inter-canister payload bound",
                },
            },
        )
    }

    /// Atomically transition a pristine scalar reservation to an ordered Graph vertex replay
    /// payload. The vertex variant is deliberately separate from the edge variant so a client key
    /// cannot replay a request through the wrong Graph endpoint or receipt type.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::InvalidArgument`] when `request_identity` is not
    /// `OrderedVertexBatch`, when `target` is invalid, not `CanonicalPending`, or its item count
    /// does not match the identity, or when the new record exceeds the safe inter-canister payload
    /// bound; [`RouterError::Internal`] when no record exists under `key`; and
    /// [`RouterError::Conflict`] when `mutation_id` or the public fingerprint does not match, or
    /// the record is not an active, pristine scalar routing reservation.
    pub fn transition_to_ordered_vertex_batch(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        request_identity: RouterMutationRequestIdentityV1,
        resolved_labels: ResolvedLabelTable,
        resolved_properties: ResolvedPropertyTable,
        target: crate::facade::stable::label_stats::RouterOrderedVertexBatchTargetV1,
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::{
            OrderedVertexBatchTargetProgressV1, RouterMutationRequestIdentityV1,
            RouterOrderedVertexBatchReplayV1,
        };
        let public_item_count = match &request_identity {
            RouterMutationRequestIdentityV1::OrderedVertexBatch {
                public_item_count, ..
            } => *public_item_count,
            _ => {
                return Err(RouterError::InvalidArgument(
                    "ordered vertex batch transition requires an OrderedVertexBatch request identity"
                        .into(),
                ));
            }
        };
        target.validate()?;
        if target.request.items.len() != public_item_count as usize {
            return Err(RouterError::InvalidArgument(
                "ordered public vertex item count does not match Graph request".into(),
            ));
        }
        if !matches!(
            target.progress,
            OrderedVertexBatchTargetProgressV1::CanonicalPending
        ) {
            return Err(RouterError::InvalidArgument(
                "ordered vertex Graph target must be pristine at admission".into(),
            ));
        }
        Self::transition_scalar_reservation_to_ordered_payload(
            key,
            mutation_id,
            OrderedBatchTransition {
                request_identity,
                resolved_labels,
                resolved_properties,
                payload: RouterMutationPayloadV1::OrderedVertexBatch(Box::new(
                    RouterOrderedVertexBatchReplayV1 { target },
                )),
                errors: OrderedBatchTransitionErrors {
                    mutation_id_mismatch: "mutation_id mismatch at ordered vertex batch transition",
                    request_fingerprint_mismatch: "public request fingerprint mismatch at ordered vertex batch transition",
                    inactive_routing_reservation: "ordered vertex batch transition requires an active routing reservation",
                    already_completed: "ordered vertex batch transition refused: record already completed",
                    non_pristine_scalar_reservation: "ordered vertex batch transition requires a pristine scalar reservation",
                    oversized_record: "ordered vertex batch record exceeds safe inter-canister payload bound",
                },
            },
        )
    }

    /// Atomically transition a pristine scalar reservation to an ordered Graph mixed replay
    /// payload. The phase counts remain Router-owned request identity and are checked against the
    /// immutable Graph operation table before the routing lease is released.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::InvalidArgument`] when `request_identity` is not `OrderedMixedBatch`,
    /// when `target` is invalid, not `CanonicalPending`, or its operation or per-phase vertex/edge
    /// count does not match the identity, or
    /// when the new record exceeds the safe inter-canister payload bound;
    /// [`RouterError::Internal`] when no record exists under `key`; and [`RouterError::Conflict`]
    /// when `mutation_id` or the public fingerprint does not match, or the record is not an active,
    /// pristine scalar routing reservation.
    pub fn transition_to_ordered_mixed_batch(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        request_identity: RouterMutationRequestIdentityV1,
        resolved_labels: ResolvedLabelTable,
        resolved_properties: ResolvedPropertyTable,
        target: crate::facade::stable::label_stats::RouterOrderedMixedBatchTargetV1,
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::{
            OrderedMixedBatchTargetProgressV1, RouterMutationRequestIdentityV1,
            RouterOrderedMixedBatchReplayV1,
        };
        let (public_operation_count, public_vertex_count, public_edge_count) =
            match &request_identity {
                RouterMutationRequestIdentityV1::OrderedMixedBatch {
                    public_operation_count,
                    public_vertex_count,
                    public_edge_count,
                    ..
                } => (
                    *public_operation_count,
                    *public_vertex_count,
                    *public_edge_count,
                ),
                _ => {
                    return Err(RouterError::InvalidArgument(
                    "ordered mixed batch transition requires an OrderedMixedBatch request identity"
                        .into(),
                ));
                }
            };
        target.validate()?;
        if target.request.operations.len() != public_operation_count as usize {
            return Err(RouterError::InvalidArgument(
                "ordered mixed public operation count does not match Graph request".into(),
            ));
        }
        let actual_vertex_count = target
            .request
            .operations
            .iter()
            .filter(|operation| {
                matches!(
                    operation,
                    gleaph_graph_kernel::plan_exec::OrderedMixedGraphOperationV1::Vertex(_)
                )
            })
            .count() as u32;
        let actual_edge_count = public_operation_count
            .checked_sub(actual_vertex_count)
            .ok_or_else(|| {
                RouterError::InvalidArgument("mixed operation count underflow".into())
            })?;
        if actual_vertex_count != public_vertex_count || actual_edge_count != public_edge_count {
            return Err(RouterError::InvalidArgument(
                "ordered mixed phase counts do not match Graph request".into(),
            ));
        }
        if !matches!(
            target.progress,
            OrderedMixedBatchTargetProgressV1::CanonicalPending
        ) {
            return Err(RouterError::InvalidArgument(
                "ordered mixed Graph target must be pristine at admission".into(),
            ));
        }
        Self::transition_scalar_reservation_to_ordered_payload(
            key,
            mutation_id,
            OrderedBatchTransition {
                request_identity,
                resolved_labels,
                resolved_properties,
                payload: RouterMutationPayloadV1::OrderedMixedBatch(Box::new(
                    RouterOrderedMixedBatchReplayV1 { target },
                )),
                errors: OrderedBatchTransitionErrors {
                    mutation_id_mismatch: "mutation_id mismatch at ordered mixed batch transition",
                    request_fingerprint_mismatch: "public request fingerprint mismatch at ordered mixed batch transition",
                    inactive_routing_reservation: "ordered mixed batch transition requires an active routing reservation",
                    already_completed: "ordered mixed batch transition refused: record already completed",
                    non_pristine_scalar_reservation: "ordered mixed batch transition requires a pristine scalar reservation",
                    oversized_record: "ordered mixed batch record exceeds safe inter-canister payload bound",
                },
            },
        )
    }

    /// Persist the Graph-owned canonical receipt for an ordered vertex batch.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::InvalidArgument`] when `receipt` fails validation,
    /// [`RouterError::Internal`] when no record exists under `key`, and [`RouterError::Conflict`]
    /// when `mutation_id`, the payload family or `graph_request_fingerprint` does not match, or
    /// when progress is past `CanonicalPending` with a different receipt.
    pub fn record_ordered_vertex_batch_canonical_committed(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
        receipt: gleaph_graph_kernel::plan_exec::GraphOrderedVertexBatchReceiptV1,
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::{
            OrderedVertexBatchTargetProgressV1, RouterMutationPayloadV1,
        };
        receipt
            .validate()
            .map_err(|error| RouterError::InvalidArgument(error.into()))?;
        let key = *key;
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| {
            let mut record = m
                .get(&key)
                .ok_or_else(|| RouterError::Internal("client mutation record missing".into()))?;
            let v1 = record.as_v1_mut();
            if v1.mutation_id != mutation_id {
                return Err(RouterError::Conflict(
                    "mutation_id mismatch at ordered vertex canonical completion".into(),
                ));
            }
            let replay = match &mut v1.payload {
                RouterMutationPayloadV1::OrderedVertexBatch(replay) => replay,
                _ => {
                    return Err(RouterError::Conflict(
                        "ordered vertex canonical completion requires an OrderedVertexBatch payload".into(),
                    ));
                }
            };
            if replay.target.graph_request_fingerprint != graph_request_fingerprint {
                return Err(RouterError::Conflict(
                    "Graph request fingerprint mismatch at ordered vertex canonical completion".into(),
                ));
            }
            match &replay.target.progress {
                OrderedVertexBatchTargetProgressV1::CanonicalPending => {
                    replay.target.progress =
                        OrderedVertexBatchTargetProgressV1::CanonicalCommitted(receipt);
                    m.insert(key, record);
                    Ok(())
                }
                OrderedVertexBatchTargetProgressV1::CanonicalCommitted(existing)
                    if existing == &receipt => Ok(()),
                _ => Err(RouterError::Conflict(
                    "ordered vertex canonical completion received after progress advanced".into(),
                )),
            }
        })
    }

    /// Persist the Graph-owned canonical receipt for an ordered mixed batch.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::InvalidArgument`] when `receipt` fails validation,
    /// [`RouterError::Internal`] when no record exists under `key`, and [`RouterError::Conflict`]
    /// when `mutation_id`, the payload family or `graph_request_fingerprint` does not match, or
    /// when progress is past `CanonicalPending` with a different receipt.
    pub fn record_ordered_mixed_batch_canonical_committed(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
        receipt: gleaph_graph_kernel::plan_exec::GraphOrderedMixedBatchReceiptV1,
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::{
            OrderedMixedBatchTargetProgressV1, RouterMutationPayloadV1,
        };
        receipt
            .validate()
            .map_err(|error| RouterError::InvalidArgument(error.into()))?;
        Self::apply_ordered_batch_progress_update(
            key,
            mutation_id,
            "mutation_id mismatch at ordered mixed canonical completion",
            |payload| {
                let replay = match payload {
                    RouterMutationPayloadV1::OrderedMixedBatch(replay) => replay,
                    _ => {
                        return Err(RouterError::Conflict(
                            "ordered mixed canonical completion requires an OrderedMixedBatch payload"
                                .into(),
                        ));
                    }
                };
                if replay.target.graph_request_fingerprint != graph_request_fingerprint {
                    return Err(RouterError::Conflict(
                        "Graph request fingerprint mismatch at ordered mixed canonical completion"
                            .into(),
                    ));
                }
                match &replay.target.progress {
                    OrderedMixedBatchTargetProgressV1::CanonicalPending => {
                        replay.target.progress =
                            OrderedMixedBatchTargetProgressV1::CanonicalCommitted(receipt);
                        Ok(OrderedBatchProgressUpdate::Persist)
                    }
                    OrderedMixedBatchTargetProgressV1::CanonicalCommitted(existing)
                        if existing == &receipt =>
                    {
                        Ok(OrderedBatchProgressUpdate::IdempotentNoop)
                    }
                    _ => Err(RouterError::Conflict(
                        "ordered mixed canonical completion conflicts with persisted progress"
                            .into(),
                    )),
                }
            },
        )
    }

    /// Mark an ordered mixed batch as waiting for Router-owned projection convergence:
    /// `CanonicalCommitted` becomes `ProjectionPending`; a repeat is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::Internal`] when no record exists under `key`, and
    /// [`RouterError::Conflict`] when `mutation_id`, the payload family or
    /// `graph_request_fingerprint` does not match the record, or when the target's progress is
    /// neither `CanonicalCommitted` nor already `ProjectionPending`.
    pub fn record_ordered_mixed_batch_projection_pending(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::{
            OrderedMixedBatchTargetProgressV1, RouterMutationPayloadV1,
        };
        Self::apply_ordered_batch_progress_update(
            key,
            mutation_id,
            "mutation_id mismatch at ordered mixed projection pending",
            |payload| {
                let replay = match payload {
                    RouterMutationPayloadV1::OrderedMixedBatch(replay) => replay,
                    _ => {
                        return Err(RouterError::Conflict(
                            "ordered mixed projection pending requires an OrderedMixedBatch payload"
                                .into(),
                        ));
                    }
                };
                if replay.target.graph_request_fingerprint != graph_request_fingerprint {
                    return Err(RouterError::Conflict(
                        "Graph request fingerprint mismatch at ordered mixed projection pending"
                            .into(),
                    ));
                }
                match &replay.target.progress {
                    OrderedMixedBatchTargetProgressV1::CanonicalCommitted(receipt) => {
                        replay.target.progress =
                            OrderedMixedBatchTargetProgressV1::ProjectionPending(receipt.clone());
                        Ok(OrderedBatchProgressUpdate::Persist)
                    }
                    OrderedMixedBatchTargetProgressV1::ProjectionPending(_) => {
                        Ok(OrderedBatchProgressUpdate::IdempotentNoop)
                    }
                    _ => Err(RouterError::Conflict(
                        "ordered mixed projection pending conflicts with persisted progress".into(),
                    )),
                }
            },
        )
    }

    /// Persist the projection watermark of an ordered mixed batch once its projections caught up:
    /// `ProjectionPending` becomes `ProjectionAdvanced`; a repeat with the same watermark is a
    /// no-op.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::Internal`] when no record exists under `key`, and
    /// [`RouterError::Conflict`] when `mutation_id`, the payload family or
    /// `graph_request_fingerprint` does not match, when `watermark` names another shard than the
    /// target, or when progress is neither `ProjectionPending` nor `ProjectionAdvanced` with this
    /// same watermark.
    pub fn record_ordered_mixed_batch_projection_advanced(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
        watermark: gleaph_graph_kernel::plan_exec::MutationTokenShard,
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::{
            OrderedMixedBatchTargetProgressV1, RouterMutationPayloadV1,
        };
        Self::apply_ordered_batch_progress_update(
            key,
            mutation_id,
            "mutation_id mismatch at ordered mixed projection advancement",
            |payload| {
                let replay = match payload {
                    RouterMutationPayloadV1::OrderedMixedBatch(replay) => replay,
                    _ => {
                        return Err(RouterError::Conflict(
                            "ordered mixed projection advancement requires an OrderedMixedBatch payload"
                                .into(),
                        ));
                    }
                };
                OrderedProjectionAdvanceGate {
                    target_graph_request_fingerprint: replay.target.graph_request_fingerprint,
                    target_shard_id: replay.target.request.target_shard_id,
                    watermark_shard_id: watermark.shard_id,
                }
                .require(
                    graph_request_fingerprint,
                    "Graph request fingerprint mismatch at ordered mixed projection advancement",
                    "ordered mixed projection watermark targets a different shard",
                )?;
                match &replay.target.progress {
                    OrderedMixedBatchTargetProgressV1::ProjectionPending(receipt) => {
                        replay.target.progress =
                            OrderedMixedBatchTargetProgressV1::ProjectionAdvanced(receipt.clone());
                        replay.target.projection_watermark = Some(watermark);
                        Ok(OrderedBatchProgressUpdate::Persist)
                    }
                    OrderedMixedBatchTargetProgressV1::ProjectionAdvanced(_)
                        if replay.target.projection_watermark.as_ref() == Some(&watermark) =>
                    {
                        Ok(OrderedBatchProgressUpdate::IdempotentNoop)
                    }
                    _ => Err(RouterError::Conflict(
                        "ordered mixed projection advancement conflicts with persisted progress"
                            .into(),
                    )),
                }
            },
        )
    }

    /// Persist that the Router has begun the fingerprint-bound Graph retirement call of an ordered
    /// mixed batch: `ProjectionAdvanced` becomes `RetirementPending`; a repeat is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::Internal`] when no record exists under `key`, and
    /// [`RouterError::Conflict`] when `mutation_id`, the payload family or
    /// `graph_request_fingerprint` does not match, when no projection watermark is persisted, or
    /// when progress is neither `ProjectionAdvanced` nor already `RetirementPending`.
    pub fn record_ordered_mixed_batch_retirement_pending(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::OrderedMixedBatchTargetProgressV1;
        Self::apply_ordered_batch_retirement(
            key,
            mutation_id,
            "mutation_id mismatch at ordered mixed retirement pending",
            |payload| {
                let replay = match payload {
                    RouterMutationPayloadV1::OrderedMixedBatch(replay) => replay,
                    _ => {
                        return Err(RouterError::Conflict(
                            "ordered mixed retirement pending requires an OrderedMixedBatch payload"
                                .into(),
                        ));
                    }
                };
                require_ordered_retirement_target(
                    replay.target.graph_request_fingerprint,
                    replay.target.projection_watermark.as_ref(),
                    graph_request_fingerprint,
                    "Graph request fingerprint mismatch at ordered mixed retirement pending",
                    "ordered mixed retirement requires a persisted projection watermark",
                )?;
                match &replay.target.progress {
                    OrderedMixedBatchTargetProgressV1::ProjectionAdvanced(receipt) => {
                        replay.target.progress =
                            OrderedMixedBatchTargetProgressV1::RetirementPending(receipt.clone());
                        Ok(OrderedBatchRetirementUpdate::Persist)
                    }
                    OrderedMixedBatchTargetProgressV1::RetirementPending(_) => {
                        Ok(OrderedBatchRetirementUpdate::IdempotentNoop)
                    }
                    _ => Err(RouterError::Conflict(
                        "ordered mixed retirement pending conflicts with persisted progress".into(),
                    )),
                }
            },
        )
    }

    /// Finalize an ordered mixed batch once the Graph retirement acknowledgement is durable: the
    /// record becomes terminal with the receipt's logical count as its row count. Replaying the
    /// same receipt on a completed record is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::InvalidArgument`] when `receipt` fails validation,
    /// [`RouterError::Internal`] when no record exists under `key`, and [`RouterError::Conflict`]
    /// when `mutation_id`, the payload family or `graph_request_fingerprint` does not match, when
    /// the target is not `RetirementPending` with this exact receipt and a projection watermark, or
    /// when the record already completed with a different receipt.
    pub fn record_ordered_mixed_batch_retired(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
        receipt: gleaph_graph_kernel::plan_exec::GraphOrderedMixedBatchReceiptV1,
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::OrderedMixedBatchTargetProgressV1;
        receipt
            .validate()
            .map_err(|error| RouterError::InvalidArgument(error.into()))?;
        Self::apply_ordered_batch_retirement(
            key,
            mutation_id,
            "mutation_id mismatch at ordered mixed retirement completion",
            |payload| {
                let watermark = match payload {
                    RouterMutationPayloadV1::OrderedMixedBatch(replay) => {
                        OrderedRetirementCompletionState {
                            graph_request_fingerprint: replay.target.graph_request_fingerprint,
                            retirement_pending_receipt: match &replay.target.progress {
                                OrderedMixedBatchTargetProgressV1::RetirementPending(receipt) => {
                                    Some(receipt)
                                }
                                _ => None,
                            },
                            projection_watermark: replay.target.projection_watermark.as_ref(),
                        }
                        .require_exact(
                            graph_request_fingerprint,
                            &receipt,
                            "Graph request fingerprint mismatch at ordered mixed retirement completion",
                            "ordered mixed retirement completion requires RetirementPending progress",
                            "ordered mixed retirement completion requires a projection watermark",
                        )?
                    }
                    RouterMutationPayloadV1::CompletedOrderedMixedBatch {
                        graph_request_fingerprint: existing_graph_request_fingerprint,
                        receipt: existing_receipt,
                        ..
                    } => {
                        return exact_completed_ordered_retirement_replay(
                            existing_graph_request_fingerprint,
                            existing_receipt,
                            graph_request_fingerprint,
                            &receipt,
                            "Graph request fingerprint mismatch at ordered mixed retirement completion",
                            "ordered mixed retirement completion requires an ordered replay payload",
                        );
                    }
                    _ => {
                        return Err(RouterError::Conflict(
                            "ordered mixed retirement completion requires an ordered replay payload"
                                .into(),
                        ));
                    }
                };
                let row_count = receipt.logical_operation_count;
                *payload = RouterMutationPayloadV1::CompletedOrderedMixedBatch {
                    graph_request_fingerprint,
                    receipt,
                    projection_watermark: watermark,
                };
                Ok(OrderedBatchRetirementUpdate::Completed { row_count })
            },
        )
    }

    /// Mark an ordered vertex batch as waiting for Router-owned projection convergence:
    /// `CanonicalCommitted` becomes `ProjectionPending`; a repeat is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::Internal`] when no record exists under `key`, and
    /// [`RouterError::Conflict`] when `mutation_id`, the payload family or
    /// `graph_request_fingerprint` does not match the record, or when the target's progress is
    /// neither `CanonicalCommitted` nor already `ProjectionPending`.
    pub fn record_ordered_vertex_batch_projection_pending(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::{
            OrderedVertexBatchTargetProgressV1, RouterMutationPayloadV1,
        };
        Self::apply_ordered_batch_progress_update(
            key,
            mutation_id,
            "mutation_id mismatch at ordered vertex projection pending",
            |payload| {
                let replay = match payload {
                    RouterMutationPayloadV1::OrderedVertexBatch(replay) => replay,
                    _ => {
                        return Err(RouterError::Conflict(
                            "ordered vertex projection pending requires an OrderedVertexBatch payload"
                                .into(),
                        ));
                    }
                };
                if replay.target.graph_request_fingerprint != graph_request_fingerprint {
                    return Err(RouterError::Conflict(
                        "Graph request fingerprint mismatch at ordered vertex projection pending"
                            .into(),
                    ));
                }
                match &replay.target.progress {
                    OrderedVertexBatchTargetProgressV1::CanonicalCommitted(receipt) => {
                        replay.target.progress =
                            OrderedVertexBatchTargetProgressV1::ProjectionPending(receipt.clone());
                        Ok(OrderedBatchProgressUpdate::Persist)
                    }
                    OrderedVertexBatchTargetProgressV1::ProjectionPending(_) => {
                        Ok(OrderedBatchProgressUpdate::IdempotentNoop)
                    }
                    _ => Err(RouterError::Conflict(
                        "ordered vertex projection pending conflicts with persisted progress"
                            .into(),
                    )),
                }
            },
        )
    }

    /// Persist the projection watermark of an ordered vertex batch once its projections caught up:
    /// `ProjectionPending` becomes `ProjectionAdvanced`; a repeat with the same watermark is a
    /// no-op.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::Internal`] when no record exists under `key`, and
    /// [`RouterError::Conflict`] when `mutation_id`, the payload family or
    /// `graph_request_fingerprint` does not match, when `watermark` names another shard than the
    /// target, or when progress is neither `ProjectionPending` nor `ProjectionAdvanced` with this
    /// same watermark.
    pub fn record_ordered_vertex_batch_projection_advanced(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
        watermark: gleaph_graph_kernel::plan_exec::MutationTokenShard,
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::{
            OrderedVertexBatchTargetProgressV1, RouterMutationPayloadV1,
        };
        Self::apply_ordered_batch_progress_update(
            key,
            mutation_id,
            "mutation_id mismatch at ordered vertex projection advancement",
            |payload| {
                let replay = match payload {
                    RouterMutationPayloadV1::OrderedVertexBatch(replay) => replay,
                    _ => {
                        return Err(RouterError::Conflict(
                            "ordered vertex projection advancement requires an OrderedVertexBatch payload"
                                .into(),
                        ));
                    }
                };
                OrderedProjectionAdvanceGate {
                    target_graph_request_fingerprint: replay.target.graph_request_fingerprint,
                    target_shard_id: replay.target.request.target_shard_id,
                    watermark_shard_id: watermark.shard_id,
                }
                .require(
                    graph_request_fingerprint,
                    "Graph request fingerprint mismatch at ordered vertex projection advancement",
                    "ordered vertex projection watermark targets a different shard",
                )?;
                match &replay.target.progress {
                    OrderedVertexBatchTargetProgressV1::ProjectionPending(receipt) => {
                        replay.target.progress =
                            OrderedVertexBatchTargetProgressV1::ProjectionAdvanced(receipt.clone());
                        replay.target.projection_watermark = Some(watermark);
                        Ok(OrderedBatchProgressUpdate::Persist)
                    }
                    OrderedVertexBatchTargetProgressV1::ProjectionAdvanced(_)
                        if replay.target.projection_watermark.as_ref() == Some(&watermark) =>
                    {
                        Ok(OrderedBatchProgressUpdate::IdempotentNoop)
                    }
                    _ => Err(RouterError::Conflict(
                        "ordered vertex projection advancement conflicts with persisted progress"
                            .into(),
                    )),
                }
            },
        )
    }

    /// Persist that the Router has begun the fingerprint-bound Graph retirement call of an ordered
    /// vertex batch: `ProjectionAdvanced` becomes `RetirementPending`; a repeat is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::Internal`] when no record exists under `key`, and
    /// [`RouterError::Conflict`] when `mutation_id`, the payload family or
    /// `graph_request_fingerprint` does not match, when no projection watermark is persisted, or
    /// when progress is neither `ProjectionAdvanced` nor already `RetirementPending`.
    pub fn record_ordered_vertex_batch_retirement_pending(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::OrderedVertexBatchTargetProgressV1;
        Self::apply_ordered_batch_retirement(
            key,
            mutation_id,
            "mutation_id mismatch at ordered vertex retirement pending",
            |payload| {
                let replay = match payload {
                    RouterMutationPayloadV1::OrderedVertexBatch(replay) => replay,
                    _ => {
                        return Err(RouterError::Conflict(
                            "ordered vertex retirement pending requires an OrderedVertexBatch payload"
                                .into(),
                        ));
                    }
                };
                require_ordered_retirement_target(
                    replay.target.graph_request_fingerprint,
                    replay.target.projection_watermark.as_ref(),
                    graph_request_fingerprint,
                    "Graph request fingerprint mismatch at ordered vertex retirement pending",
                    "ordered vertex retirement requires a persisted projection watermark",
                )?;
                match &replay.target.progress {
                    OrderedVertexBatchTargetProgressV1::ProjectionAdvanced(receipt) => {
                        replay.target.progress =
                            OrderedVertexBatchTargetProgressV1::RetirementPending(receipt.clone());
                        Ok(OrderedBatchRetirementUpdate::Persist)
                    }
                    OrderedVertexBatchTargetProgressV1::RetirementPending(_) => {
                        Ok(OrderedBatchRetirementUpdate::IdempotentNoop)
                    }
                    _ => Err(RouterError::Conflict(
                        "ordered vertex retirement pending conflicts with persisted progress"
                            .into(),
                    )),
                }
            },
        )
    }

    /// Finalize an ordered vertex batch once the Graph retirement acknowledgement is durable: the
    /// record becomes terminal with the receipt's logical count as its row count. Replaying the
    /// same receipt on a completed record is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::InvalidArgument`] when `receipt` fails validation,
    /// [`RouterError::Internal`] when no record exists under `key`, and [`RouterError::Conflict`]
    /// when `mutation_id`, the payload family or `graph_request_fingerprint` does not match, when
    /// the target is not `RetirementPending` with this exact receipt and a projection watermark, or
    /// when the record already completed with a different receipt.
    pub fn record_ordered_vertex_batch_retired(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
        receipt: gleaph_graph_kernel::plan_exec::GraphOrderedVertexBatchReceiptV1,
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::OrderedVertexBatchTargetProgressV1;
        receipt
            .validate()
            .map_err(|error| RouterError::InvalidArgument(error.into()))?;
        Self::apply_ordered_batch_retirement(
            key,
            mutation_id,
            "mutation_id mismatch at ordered vertex retirement completion",
            |payload| {
                let watermark = match payload {
                    RouterMutationPayloadV1::OrderedVertexBatch(replay) => {
                        OrderedRetirementCompletionState {
                            graph_request_fingerprint: replay.target.graph_request_fingerprint,
                            retirement_pending_receipt: match &replay.target.progress {
                                OrderedVertexBatchTargetProgressV1::RetirementPending(receipt) => {
                                    Some(receipt)
                                }
                                _ => None,
                            },
                            projection_watermark: replay.target.projection_watermark.as_ref(),
                        }
                        .require_exact(
                            graph_request_fingerprint,
                            &receipt,
                            "Graph request fingerprint mismatch at ordered vertex retirement completion",
                            "ordered vertex retirement completion requires RetirementPending progress",
                            "ordered vertex retirement completion requires a projection watermark",
                        )?
                    }
                    RouterMutationPayloadV1::CompletedOrderedVertexBatch {
                        graph_request_fingerprint: existing_graph_request_fingerprint,
                        receipt: existing_receipt,
                        ..
                    } => {
                        return exact_completed_ordered_retirement_replay(
                            existing_graph_request_fingerprint,
                            existing_receipt,
                            graph_request_fingerprint,
                            &receipt,
                            "Graph request fingerprint mismatch at ordered vertex retirement completion",
                            "ordered vertex retirement completion requires an ordered replay payload",
                        );
                    }
                    _ => {
                        return Err(RouterError::Conflict(
                            "ordered vertex retirement completion requires an ordered replay payload"
                                .into(),
                        ));
                    }
                };
                let row_count = receipt.logical_vertex_count;
                *payload = RouterMutationPayloadV1::CompletedOrderedVertexBatch {
                    graph_request_fingerprint,
                    receipt,
                    projection_watermark: watermark,
                };
                Ok(OrderedBatchRetirementUpdate::Completed { row_count })
            },
        )
    }

    /// Persist the Graph-owned canonical receipt for an ordered edge batch.
    ///
    /// The transition is idempotent for the exact same receipt and rejects every other progress
    /// state, so a lost Router callback cannot overwrite a later projection or retirement state.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::InvalidArgument`] when `receipt` fails validation,
    /// [`RouterError::Internal`] when no record exists under `key`, and [`RouterError::Conflict`]
    /// when `mutation_id`, the payload family or `graph_request_fingerprint` does not match, or
    /// when progress is past `CanonicalPending` with a different receipt.
    pub fn record_ordered_edge_batch_canonical_committed(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
        receipt: gleaph_graph_kernel::plan_exec::GraphOrderedEdgeBatchReceiptV1,
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::{
            OrderedEdgeBatchTargetProgressV1, RouterMutationPayloadV1,
        };
        receipt
            .validate()
            .map_err(|error| RouterError::InvalidArgument(error.into()))?;
        Self::apply_ordered_batch_progress_update(
            key,
            mutation_id,
            "mutation_id mismatch at ordered canonical completion",
            |payload| {
                let replay = match payload {
                    RouterMutationPayloadV1::OrderedEdgeBatch(replay) => replay,
                    _ => {
                        return Err(RouterError::Conflict(
                            "ordered canonical completion requires an OrderedEdgeBatch payload"
                                .into(),
                        ));
                    }
                };
                if replay.target.graph_request_fingerprint != graph_request_fingerprint {
                    return Err(RouterError::Conflict(
                        "Graph request fingerprint mismatch at ordered canonical completion".into(),
                    ));
                }
                match &replay.target.progress {
                    OrderedEdgeBatchTargetProgressV1::CanonicalPending => {
                        replay.target.progress =
                            OrderedEdgeBatchTargetProgressV1::CanonicalCommitted(receipt);
                        Ok(OrderedBatchProgressUpdate::Persist)
                    }
                    OrderedEdgeBatchTargetProgressV1::CanonicalCommitted(existing)
                        if existing == &receipt =>
                    {
                        Ok(OrderedBatchProgressUpdate::IdempotentNoop)
                    }
                    _ => Err(RouterError::Conflict(
                        "ordered canonical completion conflicts with persisted progress".into(),
                    )),
                }
            },
        )
    }

    /// Mark an ordered batch as waiting for Router-owned projection convergence.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::Internal`] when no record exists under `key`, and
    /// [`RouterError::Conflict`] when `mutation_id`, the payload family or
    /// `graph_request_fingerprint` does not match the record, or when the target's progress is
    /// neither `CanonicalCommitted` nor already `ProjectionPending`.
    pub fn record_ordered_edge_batch_projection_pending(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::{
            OrderedEdgeBatchTargetProgressV1, RouterMutationPayloadV1,
        };
        Self::apply_ordered_batch_progress_update(
            key,
            mutation_id,
            "mutation_id mismatch at ordered projection pending",
            |payload| {
                let replay = match payload {
                    RouterMutationPayloadV1::OrderedEdgeBatch(replay) => replay,
                    _ => {
                        return Err(RouterError::Conflict(
                            "ordered projection pending requires an OrderedEdgeBatch payload"
                                .into(),
                        ));
                    }
                };
                if replay.target.graph_request_fingerprint != graph_request_fingerprint {
                    return Err(RouterError::Conflict(
                        "Graph request fingerprint mismatch at ordered projection pending".into(),
                    ));
                }
                match &replay.target.progress {
                    OrderedEdgeBatchTargetProgressV1::CanonicalCommitted(receipt) => {
                        replay.target.progress =
                            OrderedEdgeBatchTargetProgressV1::ProjectionPending(receipt.clone());
                        Ok(OrderedBatchProgressUpdate::Persist)
                    }
                    OrderedEdgeBatchTargetProgressV1::ProjectionPending(_) => {
                        Ok(OrderedBatchProgressUpdate::IdempotentNoop)
                    }
                    _ => Err(RouterError::Conflict(
                        "ordered projection pending conflicts with persisted progress".into(),
                    )),
                }
            },
        )
    }

    /// Persist the projection watermark after an ordered batch reaches all required projections.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::Internal`] when no record exists under `key`, and
    /// [`RouterError::Conflict`] when `mutation_id`, the payload family or
    /// `graph_request_fingerprint` does not match, when `watermark` names another shard than the
    /// target, or when progress is neither `ProjectionPending` nor `ProjectionAdvanced` with this
    /// same watermark.
    pub fn record_ordered_edge_batch_projection_advanced(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
        watermark: gleaph_graph_kernel::plan_exec::MutationTokenShard,
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::{
            OrderedEdgeBatchTargetProgressV1, RouterMutationPayloadV1,
        };
        Self::apply_ordered_batch_progress_update(
            key,
            mutation_id,
            "mutation_id mismatch at ordered projection advancement",
            |payload| {
                let replay = match payload {
                    RouterMutationPayloadV1::OrderedEdgeBatch(replay) => replay,
                    _ => {
                        return Err(RouterError::Conflict(
                            "ordered projection advancement requires an OrderedEdgeBatch payload"
                                .into(),
                        ));
                    }
                };
                OrderedProjectionAdvanceGate {
                    target_graph_request_fingerprint: replay.target.graph_request_fingerprint,
                    target_shard_id: replay.target.request.target_shard_id,
                    watermark_shard_id: watermark.shard_id,
                }
                .require(
                    graph_request_fingerprint,
                    "Graph request fingerprint mismatch at ordered projection advancement",
                    "ordered projection watermark targets a different shard",
                )?;
                match &replay.target.progress {
                    OrderedEdgeBatchTargetProgressV1::ProjectionPending(receipt) => {
                        replay.target.progress =
                            OrderedEdgeBatchTargetProgressV1::ProjectionAdvanced(receipt.clone());
                        replay.target.projection_watermark = Some(watermark);
                        Ok(OrderedBatchProgressUpdate::Persist)
                    }
                    OrderedEdgeBatchTargetProgressV1::ProjectionAdvanced(_)
                        if replay.target.projection_watermark.as_ref() == Some(&watermark) =>
                    {
                        Ok(OrderedBatchProgressUpdate::IdempotentNoop)
                    }
                    _ => Err(RouterError::Conflict(
                        "ordered projection advancement conflicts with persisted progress".into(),
                    )),
                }
            },
        )
    }

    /// Persist that Router has begun the fingerprint-bound Graph retirement call.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::Internal`] when no record exists under `key`, and
    /// [`RouterError::Conflict`] when `mutation_id`, the payload family or
    /// `graph_request_fingerprint` does not match, when no projection watermark is persisted, or
    /// when progress is neither `ProjectionAdvanced` nor already `RetirementPending`.
    pub fn record_ordered_edge_batch_retirement_pending(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::OrderedEdgeBatchTargetProgressV1;
        Self::apply_ordered_batch_retirement(
            key,
            mutation_id,
            "mutation_id mismatch at ordered retirement pending",
            |payload| {
                let replay = match payload {
                    RouterMutationPayloadV1::OrderedEdgeBatch(replay) => replay,
                    _ => {
                        return Err(RouterError::Conflict(
                            "ordered retirement pending requires an OrderedEdgeBatch payload"
                                .into(),
                        ));
                    }
                };
                require_ordered_retirement_target(
                    replay.target.graph_request_fingerprint,
                    replay.target.projection_watermark.as_ref(),
                    graph_request_fingerprint,
                    "Graph request fingerprint mismatch at ordered retirement pending",
                    "ordered retirement requires a persisted projection watermark",
                )?;
                match &replay.target.progress {
                    OrderedEdgeBatchTargetProgressV1::ProjectionAdvanced(receipt) => {
                        replay.target.progress =
                            OrderedEdgeBatchTargetProgressV1::RetirementPending(receipt.clone());
                        Ok(OrderedBatchRetirementUpdate::Persist)
                    }
                    OrderedEdgeBatchTargetProgressV1::RetirementPending(_) => {
                        Ok(OrderedBatchRetirementUpdate::IdempotentNoop)
                    }
                    _ => Err(RouterError::Conflict(
                        "ordered retirement pending conflicts with persisted progress".into(),
                    )),
                }
            },
        )
    }

    /// Finalize an ordered mutation after the Graph retirement acknowledgement is durable.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::InvalidArgument`] when `receipt` fails validation,
    /// [`RouterError::Internal`] when no record exists under `key`, and [`RouterError::Conflict`]
    /// when `mutation_id`, the payload family or `graph_request_fingerprint` does not match, when
    /// the target is not `RetirementPending` with this exact receipt and a projection watermark, or
    /// when the record already completed with a different receipt.
    pub fn record_ordered_edge_batch_retired(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
        receipt: gleaph_graph_kernel::plan_exec::GraphOrderedEdgeBatchReceiptV1,
    ) -> Result<(), RouterError> {
        use crate::facade::stable::label_stats::OrderedEdgeBatchTargetProgressV1;
        receipt
            .validate()
            .map_err(|error| RouterError::InvalidArgument(error.into()))?;
        Self::apply_ordered_batch_retirement(
            key,
            mutation_id,
            "mutation_id mismatch at ordered retirement completion",
            |payload| {
                let watermark = match payload {
                    RouterMutationPayloadV1::OrderedEdgeBatch(replay) => {
                        OrderedRetirementCompletionState {
                            graph_request_fingerprint: replay.target.graph_request_fingerprint,
                            retirement_pending_receipt: match &replay.target.progress {
                                OrderedEdgeBatchTargetProgressV1::RetirementPending(receipt) => {
                                    Some(receipt)
                                }
                                _ => None,
                            },
                            projection_watermark: replay.target.projection_watermark.as_ref(),
                        }
                        .require_exact(
                            graph_request_fingerprint,
                            &receipt,
                            "Graph request fingerprint mismatch at ordered retirement completion",
                            "ordered retirement completion requires RetirementPending progress",
                            "ordered retirement completion requires a projection watermark",
                        )?
                    }
                    RouterMutationPayloadV1::CompletedOrderedEdgeBatch {
                        graph_request_fingerprint: existing_graph_request_fingerprint,
                        receipt: existing_receipt,
                        ..
                    } => {
                        return exact_completed_ordered_retirement_replay(
                            existing_graph_request_fingerprint,
                            existing_receipt,
                            graph_request_fingerprint,
                            &receipt,
                            "Graph request fingerprint mismatch at ordered retirement completion",
                            "ordered retirement completion requires an ordered replay payload",
                        );
                    }
                    _ => {
                        return Err(RouterError::Conflict(
                            "ordered retirement completion requires an ordered replay payload"
                                .into(),
                        ));
                    }
                };
                let row_count = receipt.logical_edge_count;
                *payload = RouterMutationPayloadV1::CompletedOrderedEdgeBatch {
                    graph_request_fingerprint,
                    receipt,
                    projection_watermark: watermark,
                };
                Ok(OrderedBatchRetirementUpdate::Completed { row_count })
            },
        )
    }
    /// Persist the scalar dispatch envelope of a routed mutation: the target shards and the
    /// resolved label and property tables. This releases the routing reservation; no shard DML may
    /// start before it is durable.
    ///
    /// # Errors
    ///
    /// [`RouterError::Conflict`] when the record is missing, not a GQL/prepared mutation, carries a
    /// different `mutation_id`, or has terminally failed, or when the payload is not a pristine
    /// scalar one (a repeat with the identical envelope is a no-op).
    pub fn record_router_mutation_shards(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        resolved_labels: ResolvedLabelTable,
        resolved_properties: ResolvedPropertyTable,
        shards: Vec<RouterMutationShardV1>,
    ) -> Result<(), RouterError> {
        let mut record = self.scalar_mutation_record(key, mutation_id)?;
        // Only a pristine Scalar reservation may be replaced by the scalar shard envelope.
        let existing = match &record.as_v1().payload {
            RouterMutationPayloadV1::Scalar { shards, .. }
                if record.as_v1().completed_row_count.is_none() =>
            {
                shards
            }
            _ => {
                return Err(RouterError::Conflict(
                    "scalar shard writer requires a pristine Scalar payload".into(),
                ));
            }
        };
        if existing.is_empty() {
            // First persistence of the dispatch envelope.
        } else if existing.len() == shards.len()
            && existing.iter().zip(&shards).all(|(e, s)| {
                e.shard_id == s.shard_id
                    && e.graph_canister == s.graph_canister
                    && e.seed_bindings_blob == s.seed_bindings_blob
            })
            && record.as_v1().resolved_labels.as_ref() == Some(&resolved_labels)
            && record.as_v1().resolved_properties.as_ref() == Some(&resolved_properties)
        {
            // The durable envelope is already recorded. Leave the existing progress flags
            // (completed / projection_advanced / row_count) untouched so a retry does not
            // conflict with a partially-converged saga.
            return Ok(());
        } else {
            return Err(RouterError::Conflict(
                "scalar shard writer requires a pristine Scalar payload".into(),
            ));
        }
        record.as_v1_mut().resolved_labels = Some(resolved_labels);
        record.as_v1_mut().resolved_properties = Some(resolved_properties);
        record.as_v1_mut().routing_in_progress = false;
        record.as_v1_mut().payload = RouterMutationPayloadV1::Scalar {
            shards,
            retirement: None,
        };
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| m.insert(*key, record));
        Ok(())
    }

    /// Complete a scalar mutation that needed no shard dispatch, recording `row_count` and the
    /// resolved tables and marking the record terminal.
    ///
    /// # Errors
    ///
    /// [`RouterError::Conflict`] when the record is missing, not a GQL/prepared mutation, carries a
    /// different `mutation_id`, or has terminally failed, or when the payload is not a pristine
    /// scalar one with no shards (a repeat with identical values is a no-op).
    pub fn record_router_mutation_completed_without_shards(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        resolved_labels: ResolvedLabelTable,
        resolved_properties: ResolvedPropertyTable,
        row_count: u64,
    ) -> Result<(), RouterError> {
        let mut record = self.scalar_mutation_record(key, mutation_id)?;
        match &record.as_v1().payload {
            RouterMutationPayloadV1::Scalar { shards, .. }
                if shards.is_empty() && record.as_v1().completed_row_count.is_none() => {}
            RouterMutationPayloadV1::Scalar { shards, .. }
                if shards.is_empty()
                    && record.as_v1().completed_row_count == Some(row_count)
                    && record.as_v1().resolved_labels.as_ref() == Some(&resolved_labels)
                    && record.as_v1().resolved_properties.as_ref()
                        == Some(&resolved_properties) =>
            {
                return Ok(());
            }
            _ => {
                return Err(RouterError::Conflict(
                    "scalar completion writer requires a pristine Scalar payload".into(),
                ));
            }
        }
        record.as_v1_mut().resolved_labels = Some(resolved_labels);
        record.as_v1_mut().resolved_properties = Some(resolved_properties);
        record.as_v1_mut().completed_row_count = Some(row_count);
        record.mark_terminal_at_ns(ic_time_ns());
        record.as_v1_mut().routing_in_progress = false;
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| m.insert(*key, record));
        Ok(())
    }

    /// Release only this scalar reservation, including a failed pre-transition ordered insert.
    ///
    /// # Errors
    ///
    /// [`RouterError::Conflict`] when the record is missing, not a GQL/prepared mutation, carries a
    /// different `mutation_id`, or has terminally failed.
    pub fn abandon_router_mutation_routing_reservation(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
    ) -> Result<(), RouterError> {
        let mut record = self.scalar_mutation_record(key, mutation_id)?;
        if !record.as_v1().routing_in_progress {
            return Ok(());
        }
        record.as_v1_mut().routing_in_progress = false;
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| m.insert(*key, record));
        Ok(())
    }

    /// Records an operator's in-doubt resolution: the mutation is durably failed with `reason`.
    ///
    /// The decision is written before any retirement attempt, so a failure to release the evidence afterwards cannot lose
    /// the fact that a human resolved this mutation. Marking it terminally failed is what releases the client key: the
    /// same-key retry returns the recorded verdict instead of dispatching again.
    pub(crate) fn record_in_doubt_abort(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        reason: &str,
    ) -> Result<(), RouterError> {
        let mut record = self.scalar_mutation_record(key, mutation_id)?;
        record.as_v1_mut().terminal_failure = Some(reason.to_owned());
        record.mark_terminal_at_ns(ic_time_ns());
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|records| {
            records.insert(*key, record);
        });
        Ok(())
    }

    /// Pages the mutation records whose in-doubt classification the caller accepts.
    ///
    /// Same bounded, cursor-shaped scan as the retention sweep beside it: the classifier stays in the view that owns the
    /// rule, and this only walks the keyspace.
    pub(crate) fn scan_in_doubt_mutations(
        &self,
        start_after: Option<&ClientMutationKey>,
        budget: usize,
        classify: impl Fn(&RouterMutationRecord) -> Option<u64>,
    ) -> (
        Vec<(ClientMutationKey, u64)>,
        Option<ClientMutationKey>,
        u32,
    ) {
        let mut scanned = 0u32;
        let mut last_key = None;
        let mut found = Vec::new();
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|records| {
            let lower = match start_after {
                Some(key) => Bound::Excluded(*key),
                None => Bound::Unbounded,
            };
            for entry in records.range((lower, Bound::Unbounded)).take(budget) {
                let key = *entry.key();
                scanned += 1;
                let record = entry.value();
                if let Some(idle) = classify(&record) {
                    found.push((key, idle));
                }
                last_key = Some(key);
            }
        });
        (found, last_key, scanned)
    }

    /// Records that the Graph retired this scalar mutation's journal evidence.
    ///
    /// Idempotent and cheap: the retirement driver re-reads the acknowledgement until it is written, so a lost write only
    /// means another round. Rejecting a wrong id keeps a stale driver from discharging another mutation's obligation.
    #[cfg(any(target_family = "wasm", test))]
    pub(crate) fn mark_scalar_retirement_acked(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
    ) -> Result<(), RouterError> {
        let mut record = self.scalar_mutation_record(key, mutation_id)?;
        if matches!(
            record.payload(),
            RouterMutationPayloadV1::Scalar {
                retirement: None,
                ..
            }
        ) {
            return Ok(());
        }
        record.mark_scalar_retirement_acked();
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|records| {
            records.insert(*key, record);
        });
        Ok(())
    }

    /// The scalar retirement receipt this record captured, if its outcome is complete.
    ///
    /// Only a record whose canonical outcome was captured can be retired: the receipt is what the Graph compares against its
    /// journal entry, so an empty capture must never be turned into a retirement claim.
    #[cfg(target_family = "wasm")]
    pub(crate) fn scalar_retirement_receipt(
        &self,
        record: &RouterMutationRecord,
    ) -> Option<(MutationId, Principal, u64)> {
        let mutation_id = record.as_v1().mutation_id;
        let owed = record.scalar_retirement()?;
        Some((mutation_id, owed.graph_canister, owed.row_count))
    }

    fn scalar_mutation_record(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
    ) -> Result<RouterMutationRecord, RouterError> {
        let record = self
            .router_mutation_record(key)
            .ok_or_else(|| RouterError::Conflict("scalar mutation record is unavailable".into()))?;
        record.ensure_gql_mutation_family()?;
        if record.as_v1().mutation_id != mutation_id {
            return Err(RouterError::Conflict(
                "scalar mutation identity changed".into(),
            ));
        }
        if let Some(error) = &record.as_v1().terminal_failure {
            return Err(RouterError::Conflict(error.clone()));
        }
        Ok(record)
    }

    /// Read immediately before the actual call, without an intervening suspension.
    pub(crate) fn scalar_dispatch_gate(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        shard_id: ShardId,
        graph_canister: Principal,
    ) -> Result<ScalarDispatchGate, RouterError> {
        let record = self.scalar_mutation_record(key, mutation_id)?;
        if let Some(count) = record.as_v1().completed_row_count {
            return Ok(ScalarDispatchGate::Completed(count));
        }
        if record.as_v1().routing_in_progress {
            return Err(RouterError::Conflict(
                "scalar dispatch requires a durable shard envelope".into(),
            ));
        }
        let shard = record
            .shards()
            .unwrap_or_default()
            .iter()
            .find(|shard| shard.shard_id() == shard_id)
            .ok_or(RouterError::ShardNotRegistered)?;
        if shard.graph_canister() != graph_canister {
            return Err(RouterError::Conflict(
                "scalar dispatch target differs from the durable envelope".into(),
            ));
        }
        if shard.completed() {
            return Ok(ScalarDispatchGate::Reconcile);
        }
        // The bulk loop owns Open/SettleOnly admission. At this later send boundary the
        // existing typed child link must still require replay. Completing a child closes
        // this permission; AbortPending alone does not cancel admitted unresolved work.
        if record.as_v1().request_identity.bulk_load_chunk().is_some()
            && !bulk_load_update_replay_required(&record.as_v1().request_identity)
        {
            return Err(RouterError::Conflict(
                "bulk-load update row no longer permits dispatch".into(),
            ));
        }
        Ok(ScalarDispatchGate::Dispatch)
    }

    /// Single owner for count capture and projection progress. All checks precede the stable write.
    pub(crate) fn record_scalar_shard_progress(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        shard_id: ShardId,
        progress: ScalarShardProgress,
    ) -> Result<(), RouterError> {
        let mut record = self.scalar_mutation_record(key, mutation_id)?;
        if record.shards().unwrap_or_default().is_empty()
            && record.as_v1().completed_row_count.is_some()
        {
            // Compaction discarded per-shard receipts. A same-ID late callback may not rewrite
            // the aggregate; this no-op does not authenticate a discarded per-shard count.
            return Ok(());
        }
        let shard = record
            .shards_mut()
            .ok_or_else(|| {
                RouterError::Conflict("scalar progress requires a shard envelope".into())
            })?
            .iter_mut()
            .find(|shard| shard.shard_id() == shard_id)
            .ok_or(RouterError::ShardNotRegistered)?;
        match progress {
            ScalarShardProgress::CanonicalCompleted(count) => {
                if shard.completed() {
                    return if shard.row_count() == count {
                        Ok(())
                    } else {
                        Err(RouterError::Conflict(
                            "scalar canonical count conflicts with captured outcome".into(),
                        ))
                    };
                }
                shard.set_completed(true);
                shard.set_row_count(count);
            }
            ScalarShardProgress::ProjectionAdvanced => {
                if !shard.completed() {
                    return Err(RouterError::Conflict(
                        "scalar projection requires canonical completion".into(),
                    ));
                }
                if shard.projection_advanced() {
                    return Ok(());
                }
                shard.set_projection_advanced(true);
            }
        }
        if record
            .shards()
            .unwrap_or_default()
            .iter()
            .all(|shard| shard.completed() && shard.projection_advanced())
        {
            let total = record
                .shards()
                .unwrap_or_default()
                .iter()
                .try_fold(0u64, |total, shard| total.checked_add(shard.row_count()))
                .ok_or_else(|| {
                    RouterError::Conflict("scalar mutation row count overflow".into())
                })?;
            // Capture the retirement obligation *before* `compact_completed_record` drops the
            // dispatch envelope: the single shard's canister and the captured receipt are the
            // only inputs the Graph retirement call needs, and `shards` is gone afterwards.
            let retirement = record
                .shards()
                .unwrap_or_default()
                .first()
                .filter(|_| record.shards().unwrap_or_default().len() == 1)
                .map(
                    |shard| crate::facade::stable::label_stats::ScalarRetirementOwed {
                        graph_canister: shard.graph_canister(),
                        shard_id: shard.shard_id(),
                        row_count: total,
                    },
                );
            record.as_v1_mut().completed_row_count = Some(total);
            if let Some(retirement) = retirement {
                record.capture_scalar_retirement(retirement);
            }
            record.mark_terminal_at_ns(ic_time_ns());
            compact_completed_record(&mut record);
        }
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|map| map.insert(*key, record));
        Ok(())
    }

    /// Test-only (`pocket-ic-e2e`): insert a non-terminal federated mutation record that the
    /// autonomous recovery driver can converge without a client in the loop. Every shard is marked
    /// canonical-complete; every shard except the highest `shard_id` is marked projection-advanced,
    /// leaving the record `ProjectionPending` on a multi-shard graph (or `CanonicalCommitted` on a
    /// single shard) — both projection-only recoverable states. `mutation_id` must name a mutation
    /// already committed on those shards so the driver finds a graph journal entry to project
    /// through. This builds the one persisted saga state that is unreachable through the black-box
    /// DML path (canonical durable, projection lagging), so the timer's autonomous convergence can
    /// be exercised end-to-end.
    ///
    /// # Errors
    ///
    /// Currently never returns `Err`.
    #[cfg(feature = "pocket-ic-e2e")]
    pub fn test_insert_projection_pending_record(
        &self,
        key: &ClientMutationKey,
        mutation_id: MutationId,
        row_count: u64,
        shards: &[gleaph_graph_kernel::federation::ShardRegistryEntry],
    ) -> Result<(), RouterError> {
        let key = *key;
        let highest = shards.iter().map(|shard| shard.shard_id).max();
        let mut record = RouterMutationRecord::new(mutation_id, ic_time_ns(), [0; 32]);
        record.as_v1_mut().routing_in_progress = false;
        record.as_v1_mut().payload = RouterMutationPayloadV1::Scalar {
            // This fixture inserts a saga whose outcome is captured, so its retirement is outstanding: the
            // production driver is what discharges it, and leaving the flag false models exactly that.
            retirement: None,
            shards: shards
                .iter()
                .map(|shard| {
                    let mut entry =
                        RouterMutationShardV1::new(shard.shard_id, shard.graph_canister, None);
                    entry.set_completed(true);
                    entry.set_row_count(row_count);
                    entry.set_projection_advanced(Some(shard.shard_id) != highest);
                    entry
                })
                .collect(),
        };
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| m.insert(key, record));
        Ok(())
    }

    /// Rows affected by the mutation under `key` once it completed: the recorded count, or the sum
    /// over its shards when every shard is complete and projection-advanced. `None` while it is
    /// still in flight, when the record is missing, or on overflow.
    #[must_use]
    pub fn router_mutation_completed_row_count(&self, key: &ClientMutationKey) -> Option<u64> {
        let record = self.router_mutation_record(key)?;
        if let Some(row_count) = record.as_v1().completed_row_count {
            return Some(row_count);
        }
        if record.shards().unwrap_or_default().is_empty()
            || record
                .shards()
                .unwrap_or_default()
                .iter()
                .any(|shard| !shard.completed() || !shard.projection_advanced())
        {
            return None;
        }
        record
            .shards()
            .unwrap_or_default()
            .iter()
            .try_fold(0u64, |total, shard| total.checked_add(shard.row_count()))
    }
}
