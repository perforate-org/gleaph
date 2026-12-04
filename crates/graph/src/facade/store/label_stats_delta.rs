//! Label stats delta log and graph mutation journal (ADR 0015).

use super::GraphStore;
use crate::facade::stable::label_stats_delta::GraphMutationJournalEntry;
use crate::facade::stable::{
    GRAPH_MUTATION_JOURNAL, GRAPH_RETIRED_WATERMARK, LABEL_STATS_DELTA_LOG, LABEL_STATS_DELTA_SEQ,
};
use gleaph_graph_kernel::federation::LocalVertexId;
use gleaph_graph_kernel::plan_exec::{
    GraphBulkMutationProgress, GraphMutationJournalEntryWire, GraphMutationRequestIdentityV1,
    GraphMutationRetirementV1, GraphOrderedEdgeBatchReceiptV1, GraphOrderedEdgeBatchResult,
    GraphOrderedEdgeBatchResultV1, GraphOrderedMixedBatchReceiptV1, GraphOrderedMixedBatchResult,
    GraphOrderedMixedBatchResultV1, GraphOrderedVertexBatchReceiptV1,
    GraphOrderedVertexBatchResult, GraphOrderedVertexBatchResultV1, LabelStatsDelta,
    LabelStatsDeltaEventWire, MutationId, MutationJournalState, OrderedMixedMutationRetirementAck,
    OrderedMixedMutationRetirementAckV1, OrderedMutationRetirementAck,
    OrderedMutationRetirementAckV1, OrderedVertexMutationRetirementAck,
    OrderedVertexMutationRetirementAckV1, ScalarMutationRetirementAck,
    ScalarMutationRetirementAckV1, ShardEventSeq,
};

#[cfg(feature = "canbench")]
use canbench_rs::bench_scope as canbench_scope;

/// The journal entry a completed mutation claims, before its shape is decided.
///
/// Five values - an id, a row count, two sequence bounds and the hot forward vertices - travel as one claim through five journal writers,
/// and both sequence bounds are the same `Option<ShardEventSeq>` type, so a call site could swap them.
pub(crate) struct JournalDelta {
    pub(crate) mutation_id: MutationId,
    pub(crate) row_count: u64,
    pub(crate) emitted_delta_first_seq: Option<ShardEventSeq>,
    pub(crate) emitted_delta_last_seq: Option<ShardEventSeq>,
    pub(crate) hot_forward_vertices: Vec<LocalVertexId>,
}

/// How long one `PlanExecution` attempt may stay suspended before its continuation is refused.
/// A bound on a single attempt only: the journal's lifetime is the Router's retired watermark,
/// not time.
const PLAN_ATTEMPT_SUSPENSION_LIMIT_NS: u64 = 9 * 24 * 60 * 60 * 1_000_000_000;

/// Entries below the retired watermark removed per completed-journal write: the write path
/// keeps eviction in pace with the journal's growth.
const MUTATION_JOURNAL_GC_BUDGET: usize = 2;

/// Journal length below which the completed-write step does not sweep.
const MUTATION_JOURNAL_GC_MIN_LEN: u64 = 16;

/// Entries below the retired watermark removed per watermark advance (each Router retirement
/// carries one), so shards that only see ordered traffic are swept too.
const WATERMARK_GC_BUDGET: usize = 32;

fn ic_time_ns() -> u64 {
    #[cfg(target_family = "wasm")]
    {
        ic_cdk::api::time()
    }
    #[cfg(not(target_family = "wasm"))]
    {
        0
    }
}

impl GraphStore {
    pub(crate) fn mutation_journal_entry(
        &self,
        mutation_id: MutationId,
    ) -> Option<GraphMutationJournalEntry> {
        GRAPH_MUTATION_JOURNAL.with_borrow(|m| m.get(mutation_id))
    }

    /// The Router's retired watermark: every mutation id below it is settled for good.
    pub(crate) fn retired_watermark(&self) -> MutationId {
        MutationId::new(GRAPH_RETIRED_WATERMARK.with_borrow(|cell| *cell.get()))
    }

    /// Raises the retired watermark to `watermark` (never lowers it) and removes a bounded
    /// number of the journal entries it settles.
    pub(crate) fn advance_retired_watermark(&self, watermark: MutationId) {
        let current = self.retired_watermark();
        if watermark > current {
            GRAPH_RETIRED_WATERMARK.with_borrow_mut(|cell| cell.set(watermark.raw()));
        }
        let watermark = self.retired_watermark();
        GRAPH_MUTATION_JOURNAL.with_borrow_mut(|m| m.evict_below(watermark, WATERMARK_GC_BUDGET));
    }

    /// Journal-first lookup for a request whose identity is already decoded and bounded.
    ///
    /// `None` is the only result that permits a caller to continue into mutable planning and
    /// catalog validation. An existing entry must carry the exact same request-kind identity;
    /// otherwise the caller must fail before any canonical write. A mutation below the retired
    /// watermark fails whatever the journal holds: the Router settled it for good, so a request
    /// for it is a late duplicate whose evidence may already be gone.
    pub(crate) fn mutation_journal_entry_for_replay(
        &self,
        mutation_id: MutationId,
        expected_identity: &GraphMutationRequestIdentityV1,
    ) -> Result<Option<GraphMutationJournalEntry>, &'static str> {
        if mutation_id < self.retired_watermark() {
            return Err("mutation is below the Router's retired watermark");
        }
        let Some(entry) = self.mutation_journal_entry(mutation_id) else {
            return Ok(None);
        };
        if entry.request_identity() != expected_identity {
            return Err("mutation journal identity conflicts with replay request");
        }
        // A retired **scalar** entry cannot be replayed: retiring it is the Router's declaration that it will not retry the
        // mutation, so a replay request for it is a caller bug - the Router only retires a record whose outcome it
        // captured - and it fails closed instead of serving an outcome the family has closed. The ordered families keep
        // their own answer for this state (`…ReplayResult::MutationRetired`), so the refusal is scoped by identity.
        if expected_identity == &GraphMutationRequestIdentityV1::PlanExecution
            && matches!(
                entry.retirement(),
                GraphMutationRetirementV1::Retired { .. }
            )
        {
            return Err("mutation journal entry is retired and cannot be replayed");
        }
        // Re-validate the durable state at the owner boundary before exposing it to a replay
        // caller. This also rejects an ordered entry that was somehow persisted incompletely.
        entry.wire().validate()?;
        Ok(Some(entry))
    }

    /// Fence an already-admitted `PlanExecution` future at actual poll re-entry.
    ///
    /// The caller performs its initial journal-first replay check in the first poll. Every
    /// subsequent poll validates the state observed when this future last suspended. Its
    /// own synchronous progress is allowed; another invocation's terminal publication wins
    /// without polling the old continuation. `None` supplies the enclosing transport batch's
    /// time fence, including operations that have not started yet.
    ///
    /// This neither rolls back earlier message segments nor permanently fences a mutation ID.
    pub(crate) async fn guard_plan_continuation<F: Future>(
        &self,
        mutation_id: Option<MutationId>,
        execution: F,
    ) -> Result<std::ops::ControlFlow<GraphMutationJournalEntry, F::Output>, &'static str> {
        self.guard_plan_continuation_with_clock(mutation_id, execution, ic_time_ns)
            .await
    }

    async fn guard_plan_continuation_with_clock<F: Future>(
        &self,
        mutation_id: Option<MutationId>,
        execution: F,
        now: impl Fn() -> u64,
    ) -> Result<std::ops::ControlFlow<GraphMutationJournalEntry, F::Output>, &'static str> {
        use std::{future::poll_fn, ops::ControlFlow, pin::pin, task::Poll};
        let started_at_ns = now();
        let mut execution = pin!(execution);
        // Outer None means the initial poll; Some(None) means it suspended without a journal.
        let mut observed = None;
        let journal = || {
            mutation_id.map_or(Ok(None), |id| {
                self.mutation_journal_entry_for_replay(
                    id,
                    &GraphMutationRequestIdentityV1::PlanExecution,
                )
            })
        };
        poll_fn(|cx| {
            if now()
                .checked_sub(started_at_ns)
                .is_none_or(|elapsed| elapsed > PLAN_ATTEMPT_SUSPENSION_LIMIT_NS)
            {
                return Poll::Ready(Err("plan execution attempt expired while suspended"));
            }
            if let Some(previous) = &observed {
                let current = journal()?;
                if &current != previous {
                    return Poll::Ready(match current {
                        Some(entry) if entry.is_completed() => Ok(ControlFlow::Break(entry)),
                        _ => Err("plan execution journal changed while suspended"),
                    });
                }
            }
            match execution.as_mut().poll(cx) {
                Poll::Ready(result) => Poll::Ready(Ok(ControlFlow::Continue(result))),
                Poll::Pending => {
                    // The future may have written in this segment. An impossible family change
                    // is a post-effect invariant failure, not a recoverable partial-write Err.
                    observed = Some(journal().expect("PlanExecution changed its journal family"));
                    Poll::Pending
                }
            }
        })
        .await
    }

    fn ordered_receipt(
        entry: &GraphMutationJournalEntry,
    ) -> Result<GraphOrderedEdgeBatchReceiptV1, &'static str> {
        let receipt = GraphOrderedEdgeBatchReceiptV1 {
            logical_edge_count: entry.row_count(),
            emitted_delta_first_seq: entry.emitted_delta_first_seq(),
            emitted_delta_last_seq: entry.emitted_delta_last_seq(),
            hot_forward_vertices: entry.hot_forward_vertices().clone().into(),
        };
        receipt.validate()?;
        Ok(receipt)
    }

    pub(crate) fn ordered_edge_batch_replay_result(
        &self,
        mutation_id: MutationId,
        expected_identity: &GraphMutationRequestIdentityV1,
    ) -> Result<Option<GraphOrderedEdgeBatchResult>, &'static str> {
        let Some(entry) = self.mutation_journal_entry_for_replay(mutation_id, expected_identity)?
        else {
            return Ok(None);
        };
        let GraphMutationRequestIdentityV1::OrderedEdgeBatch {
            graph_request_fingerprint,
            ..
        } = expected_identity
        else {
            return Err("ordered replay requires OrderedEdgeBatch identity");
        };
        Ok(Some(Self::project_ordered_edge_replay(
            &entry,
            mutation_id,
            graph_request_fingerprint,
        )?))
    }

    /// Resumable ordered-edge replay (ADR 0060): addressed by `mutation_id` and the stable request
    /// fingerprint. The committed prefix length in the stored identity is a result of execution,
    /// not an input, so it is deliberately excluded from the comparison; the Router pins one child
    /// mutation per committed chunk and its durable receipt pins the exact request.
    pub(crate) fn ordered_edge_batch_resumable_replay_result(
        &self,
        mutation_id: MutationId,
        fingerprint: [u8; 32],
    ) -> Result<Option<GraphOrderedEdgeBatchResult>, &'static str> {
        let Some(entry) = self.mutation_journal_entry(mutation_id) else {
            return Ok(None);
        };
        match entry.request_identity() {
            GraphMutationRequestIdentityV1::OrderedEdgeBatch {
                graph_request_fingerprint,
                ..
            } if *graph_request_fingerprint == fingerprint => {}
            _ => return Err("mutation journal identity conflicts with resumable edge replay"),
        }
        entry.wire().validate()?;
        Ok(Some(Self::project_ordered_edge_replay(
            &entry,
            mutation_id,
            &fingerprint,
        )?))
    }

    fn project_ordered_edge_replay(
        entry: &GraphMutationJournalEntry,
        mutation_id: MutationId,
        fingerprint: &[u8; 32],
    ) -> Result<GraphOrderedEdgeBatchResult, &'static str> {
        let result = match entry.retirement() {
            GraphMutationRetirementV1::Active => {
                GraphOrderedEdgeBatchResultV1::Completed(Self::ordered_receipt(entry)?)
            }
            GraphMutationRetirementV1::Retired { .. } => {
                GraphOrderedEdgeBatchResultV1::MutationRetired {
                    mutation_id,
                    graph_request_fingerprint: *fingerprint,
                }
            }
            GraphMutationRetirementV1::NotApplicable => {
                return Err("ordered replay entry has no retirement state");
            }
        };
        let result = GraphOrderedEdgeBatchResult::V1(result);
        result.validate()?;
        Ok(result)
    }

    fn ordered_vertex_receipt(
        entry: &GraphMutationJournalEntry,
    ) -> Result<GraphOrderedVertexBatchReceiptV1, &'static str> {
        let receipt = GraphOrderedVertexBatchReceiptV1 {
            logical_vertex_count: entry.row_count(),
            emitted_delta_first_seq: entry.emitted_delta_first_seq(),
            emitted_delta_last_seq: entry.emitted_delta_last_seq(),
            hot_forward_vertices: entry.hot_forward_vertices().clone().into(),
            allocated_vertex_ids: entry
                .allocated_vertex_ids()
                .ok_or("ordered vertex journal entry missing allocated vertex ids")?
                .to_vec()
                .into(),
        };
        receipt.validate()?;
        Ok(receipt)
    }

    pub(crate) fn ordered_vertex_batch_replay_result(
        &self,
        mutation_id: MutationId,
        expected_identity: &GraphMutationRequestIdentityV1,
    ) -> Result<Option<GraphOrderedVertexBatchResult>, &'static str> {
        let Some(entry) = self.mutation_journal_entry_for_replay(mutation_id, expected_identity)?
        else {
            return Ok(None);
        };
        let GraphMutationRequestIdentityV1::OrderedVertexBatch {
            graph_request_fingerprint,
            ..
        } = expected_identity
        else {
            return Err("ordered vertex replay requires OrderedVertexBatch identity");
        };
        Ok(Some(Self::project_ordered_vertex_replay(
            &entry,
            mutation_id,
            graph_request_fingerprint,
        )?))
    }

    /// Resumable ordered-vertex replay (ADR 0060): addressed by `mutation_id` and the stable request
    /// fingerprint; see [`Self::ordered_edge_batch_resumable_replay_result`] for the rationale.
    pub(crate) fn ordered_vertex_batch_resumable_replay_result(
        &self,
        mutation_id: MutationId,
        fingerprint: [u8; 32],
    ) -> Result<Option<GraphOrderedVertexBatchResult>, &'static str> {
        let Some(entry) = self.mutation_journal_entry(mutation_id) else {
            return Ok(None);
        };
        match entry.request_identity() {
            GraphMutationRequestIdentityV1::OrderedVertexBatch {
                graph_request_fingerprint,
                ..
            } if *graph_request_fingerprint == fingerprint => {}
            _ => return Err("mutation journal identity conflicts with resumable vertex replay"),
        }
        entry.wire().validate()?;
        Ok(Some(Self::project_ordered_vertex_replay(
            &entry,
            mutation_id,
            &fingerprint,
        )?))
    }

    fn project_ordered_vertex_replay(
        entry: &GraphMutationJournalEntry,
        mutation_id: MutationId,
        fingerprint: &[u8; 32],
    ) -> Result<GraphOrderedVertexBatchResult, &'static str> {
        let result = match entry.retirement() {
            GraphMutationRetirementV1::Active => {
                GraphOrderedVertexBatchResultV1::Completed(Self::ordered_vertex_receipt(entry)?)
            }
            GraphMutationRetirementV1::Retired { .. } => {
                GraphOrderedVertexBatchResultV1::MutationRetired {
                    mutation_id,
                    graph_request_fingerprint: *fingerprint,
                }
            }
            GraphMutationRetirementV1::NotApplicable => {
                return Err("ordered vertex replay entry has no retirement state");
            }
        };
        let result = GraphOrderedVertexBatchResult::V1(result);
        result.validate()?;
        Ok(result)
    }

    pub(crate) fn ordered_mixed_batch_replay_result(
        &self,
        mutation_id: MutationId,
        expected_identity: &GraphMutationRequestIdentityV1,
    ) -> Result<Option<GraphOrderedMixedBatchResult>, &'static str> {
        let Some(entry) = self.mutation_journal_entry_for_replay(mutation_id, expected_identity)?
        else {
            return Ok(None);
        };
        let GraphMutationRequestIdentityV1::OrderedMixedBatch {
            graph_request_fingerprint,
            logical_operation_count,
            logical_vertex_count,
            logical_edge_count,
            ..
        } = expected_identity
        else {
            return Err("mixed replay requires OrderedMixedBatch identity");
        };
        let result = match entry.retirement() {
            GraphMutationRetirementV1::Active => {
                let receipt = GraphOrderedMixedBatchReceiptV1 {
                    logical_operation_count: u64::from(*logical_operation_count),
                    logical_vertex_count: u64::from(*logical_vertex_count),
                    logical_edge_count: u64::from(*logical_edge_count),
                    emitted_delta_first_seq: entry.emitted_delta_first_seq(),
                    emitted_delta_last_seq: entry.emitted_delta_last_seq(),
                    hot_forward_vertices: entry.hot_forward_vertices().clone().into(),
                    allocated_vertex_ids: entry
                        .allocated_vertex_ids()
                        .ok_or("ordered mixed journal entry missing allocated vertex ids")?
                        .to_vec()
                        .into(),
                };
                receipt.validate()?;
                GraphOrderedMixedBatchResultV1::Completed(receipt)
            }
            GraphMutationRetirementV1::Retired { .. } => {
                GraphOrderedMixedBatchResultV1::MutationRetired {
                    mutation_id,
                    graph_request_fingerprint: *graph_request_fingerprint,
                }
            }
            GraphMutationRetirementV1::NotApplicable => {
                return Err("ordered mixed replay entry has no retirement state");
            }
        };
        let result = GraphOrderedMixedBatchResult::V1(result);
        result.validate()?;
        Ok(Some(result))
    }

    pub(crate) fn commit_record_completed_ordered_mixed_batch_journal(
        &self,
        delta: JournalDelta,
        request_identity: GraphMutationRequestIdentityV1,
        allocated_vertex_ids: Vec<LocalVertexId>,
    ) {
        let JournalDelta {
            mutation_id,
            row_count,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices,
        } = delta;
        let GraphMutationRequestIdentityV1::OrderedMixedBatch {
            logical_operation_count,
            logical_vertex_count,
            logical_edge_count,
            ..
        } = &request_identity
        else {
            panic!("mixed journal requires OrderedMixedBatch identity");
        };
        let receipt = GraphOrderedMixedBatchReceiptV1 {
            logical_operation_count: u64::from(*logical_operation_count),
            logical_vertex_count: u64::from(*logical_vertex_count),
            logical_edge_count: u64::from(*logical_edge_count),
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices: hot_forward_vertices.clone().into(),
            allocated_vertex_ids: allocated_vertex_ids.clone().into(),
        };
        receipt
            .validate()
            .expect("invalid ordered mixed journal receipt");
        assert_eq!(row_count, receipt.logical_operation_count);
        let mut entry = GraphMutationJournalEntry::completed(
            mutation_id,
            row_count,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices,
            ic_time_ns(),
        );
        entry.set_request_identity(request_identity);
        entry.set_allocated_vertex_ids(Some(allocated_vertex_ids));
        entry.set_retirement(GraphMutationRetirementV1::Active);
        entry
            .wire()
            .validate()
            .expect("invalid ordered mixed journal entry");
        GRAPH_MUTATION_JOURNAL.with_borrow_mut(|m| m.insert(entry));
    }

    pub(crate) fn commit_record_completed_ordered_vertex_batch_journal_at(
        &self,
        now_ns: u64,
        delta: JournalDelta,
        request_identity: GraphMutationRequestIdentityV1,
        allocated_vertex_ids: Vec<LocalVertexId>,
    ) {
        let JournalDelta {
            mutation_id,
            row_count,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices,
        } = delta;
        let receipt = GraphOrderedVertexBatchReceiptV1 {
            logical_vertex_count: row_count,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices: hot_forward_vertices.clone().into(),
            allocated_vertex_ids: allocated_vertex_ids.clone().into(),
        };
        receipt
            .validate()
            .expect("invalid ordered vertex journal receipt");
        let mut entry = GraphMutationJournalEntry::completed(
            mutation_id,
            row_count,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices,
            now_ns,
        );
        entry.set_request_identity(request_identity);
        entry.set_allocated_vertex_ids(Some(allocated_vertex_ids));
        entry.set_retirement(GraphMutationRetirementV1::Active);
        entry
            .wire()
            .validate()
            .expect("invalid ordered vertex journal entry");
        GRAPH_MUTATION_JOURNAL.with_borrow_mut(|m| m.insert(entry));
    }

    pub(crate) fn commit_record_completed_ordered_vertex_batch_journal(
        &self,
        delta: JournalDelta,
        request_identity: GraphMutationRequestIdentityV1,
        allocated_vertex_ids: Vec<LocalVertexId>,
    ) {
        let JournalDelta {
            mutation_id,
            row_count,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices,
        } = delta;
        self.commit_record_completed_ordered_vertex_batch_journal_at(
            ic_time_ns(),
            JournalDelta {
                mutation_id,
                row_count,
                emitted_delta_first_seq,
                emitted_delta_last_seq,
                hot_forward_vertices,
            },
            request_identity,
            allocated_vertex_ids,
        );
    }

    /// Journal record of `mutation_id` in wire form, or `None` when this shard has none (never
    /// applied, or already pruned).
    #[must_use]
    pub fn get_mutation_journal_entry(
        &self,
        mutation_id: MutationId,
    ) -> Option<GraphMutationJournalEntryWire> {
        self.mutation_journal_entry(mutation_id)
            .map(|entry| entry.wire())
    }

    pub(crate) fn commit_record_incomplete_mutation_journal(
        &self,
        mutation_id: MutationId,
        emitted_delta_first_seq: Option<ShardEventSeq>,
        emitted_delta_last_seq: Option<ShardEventSeq>,
    ) {
        self.commit_record_incomplete_mutation_journal_at(
            ic_time_ns(),
            mutation_id,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
        );
    }

    pub(crate) fn commit_record_incomplete_mutation_journal_at(
        &self,
        now_ns: u64,
        mutation_id: MutationId,
        emitted_delta_first_seq: Option<ShardEventSeq>,
        emitted_delta_last_seq: Option<ShardEventSeq>,
    ) {
        GRAPH_MUTATION_JOURNAL.with_borrow_mut(|m| {
            m.insert(GraphMutationJournalEntry::incomplete(
                mutation_id,
                emitted_delta_first_seq,
                emitted_delta_last_seq,
                now_ns,
            ));
        });
    }

    pub(crate) fn commit_record_completed_mutation_journal(&self, delta: JournalDelta) {
        self.commit_record_completed_mutation_journal_at(ic_time_ns(), delta);
    }

    pub(crate) fn commit_record_completed_mutation_journal_at(
        &self,
        now_ns: u64,
        delta: JournalDelta,
    ) {
        let JournalDelta {
            mutation_id,
            row_count,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices,
        } = delta;
        #[cfg(feature = "canbench")]
        let _scope_entry = canbench_scope("journal_entry_build");
        let entry = GraphMutationJournalEntry::completed(
            mutation_id,
            row_count,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices,
            now_ns,
        );
        #[cfg(feature = "canbench")]
        drop(_scope_entry);
        #[cfg(feature = "canbench")]
        let _scope_insert = canbench_scope("journal_map_insert");
        GRAPH_MUTATION_JOURNAL.with_borrow_mut(|m| {
            m.insert(entry);
        });
        #[cfg(feature = "canbench")]
        drop(_scope_insert);
        // The completed-journal write is the per-mutation growth source, so each one removes
        // a bounded number of the entries the retired watermark settled.
        #[cfg(feature = "canbench")]
        let _scope_gc = canbench_scope("journal_gc_sweep");
        self.gc_mutation_journal();
        #[cfg(feature = "canbench")]
        drop(_scope_gc);
    }

    /// Atomically record the completed identity and receipt fields for an ordered edge batch.
    /// Ordered batches never use the `PlanExecution` continuation state.
    pub(crate) fn commit_record_completed_ordered_edge_batch_journal_at(
        &self,
        now_ns: u64,
        delta: JournalDelta,
        request_identity: GraphMutationRequestIdentityV1,
    ) {
        let JournalDelta {
            mutation_id,
            row_count,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices,
        } = delta;
        let receipt = GraphOrderedEdgeBatchReceiptV1 {
            logical_edge_count: row_count,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices: hot_forward_vertices.clone().into(),
        };
        receipt.validate().expect("invalid ordered journal receipt");
        let mut entry = GraphMutationJournalEntry::completed(
            mutation_id,
            row_count,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices,
            now_ns,
        );
        entry.set_request_identity(request_identity);
        entry.set_retirement(GraphMutationRetirementV1::Active);
        entry
            .wire()
            .validate()
            .expect("invalid ordered journal entry");
        GRAPH_MUTATION_JOURNAL.with_borrow_mut(|m| {
            m.insert(entry);
        });
    }

    pub(crate) fn commit_record_completed_ordered_edge_batch_journal(
        &self,
        mutation_id: MutationId,
        request_identity: GraphMutationRequestIdentityV1,
        row_count: u64,
        emitted_delta_first_seq: Option<ShardEventSeq>,
        emitted_delta_last_seq: Option<ShardEventSeq>,
        hot_forward_vertices: Vec<LocalVertexId>,
    ) {
        self.commit_record_completed_ordered_edge_batch_journal_at(
            ic_time_ns(),
            JournalDelta {
                mutation_id,
                row_count,
                emitted_delta_first_seq,
                emitted_delta_last_seq,
                hot_forward_vertices,
            },
            request_identity,
        );
    }

    /// Retires one scalar mutation's journal evidence: the last step that lets retention reclaim it.
    ///
    /// **The caller states the receipt it captured**, and the transition refuses unless the journaled entry agrees with it
    /// exactly. That is what makes retirement a claim about *this* outcome rather than about whatever entry happens to
    /// carry the id: a stale retirement (a retried attempt whose capture differs) fails instead of removing evidence for a
    /// different result. Retiring is idempotent - a second call with the same receipt answers the same ack - because the
    /// Router re-drives it until it succeeds.
    pub(crate) fn retire_scalar_mutation_at(
        &self,
        now_ns: u64,
        mutation_id: MutationId,
        row_count: u64,
    ) -> Result<Option<ScalarMutationRetirementAck>, &'static str> {
        GRAPH_MUTATION_JOURNAL.with_borrow_mut(|journal| {
            let Some(mut entry) = journal.get(mutation_id) else {
                return Ok(None);
            };
            if entry.request_identity() != &GraphMutationRequestIdentityV1::PlanExecution {
                return Err("scalar retirement requires a plan-execution journal entry");
            }
            if !entry.is_completed() {
                return Err("scalar retirement requires a completed journal entry");
            }
            if entry.row_count() != row_count {
                return Err("scalar retirement receipt conflicts with the journal entry");
            }
            match entry.retirement() {
                GraphMutationRetirementV1::Active => {
                    entry.set_retirement(GraphMutationRetirementV1::Retired { at_ns: now_ns });
                    journal.insert(entry);
                }
                // Idempotent: the Router may re-drive this after a lost reply.
                GraphMutationRetirementV1::Retired { .. } => {}
                GraphMutationRetirementV1::NotApplicable => {
                    return Err("scalar journal entry has no retirement state");
                }
            }
            let ack = ScalarMutationRetirementAck::V1(ScalarMutationRetirementAckV1 {
                mutation_id,
                row_count,
            });
            ack.validate()?;
            Ok(Some(ack))
        })
    }

    pub(crate) fn retire_scalar_mutation(
        &self,
        mutation_id: MutationId,
        row_count: u64,
    ) -> Result<Option<ScalarMutationRetirementAck>, &'static str> {
        self.retire_scalar_mutation_at(ic_time_ns(), mutation_id, row_count)
    }

    pub(crate) fn retire_ordered_mutation_at(
        &self,
        now_ns: u64,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
    ) -> Result<Option<OrderedMutationRetirementAck>, &'static str> {
        GRAPH_MUTATION_JOURNAL.with_borrow_mut(|journal| {
            let Some(mut entry) = journal.get(mutation_id) else {
                return Ok(None);
            };
            let GraphMutationRequestIdentityV1::OrderedEdgeBatch {
                graph_request_fingerprint: stored_fingerprint,
                ..
            } = entry.request_identity()
            else {
                return Err("retirement requires an ordered journal entry");
            };
            if *stored_fingerprint != graph_request_fingerprint {
                return Err("retirement fingerprint conflicts with journal identity");
            }
            let receipt = Self::ordered_receipt(&entry)?;
            match entry.retirement() {
                GraphMutationRetirementV1::Active => {
                    entry.set_retirement(GraphMutationRetirementV1::Retired { at_ns: now_ns });
                    journal.insert(entry);
                }
                GraphMutationRetirementV1::Retired { .. } => {}
                GraphMutationRetirementV1::NotApplicable => {
                    return Err("ordered journal entry has no retirement state");
                }
            }
            let ack = OrderedMutationRetirementAck::V1(OrderedMutationRetirementAckV1 {
                mutation_id,
                graph_request_fingerprint,
                receipt,
            });
            ack.validate()?;
            Ok(Some(ack))
        })
    }

    pub(crate) fn retire_ordered_mutation(
        &self,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
    ) -> Result<Option<OrderedMutationRetirementAck>, &'static str> {
        self.retire_ordered_mutation_at(ic_time_ns(), mutation_id, graph_request_fingerprint)
    }

    pub(crate) fn retire_ordered_mixed_mutation_at(
        &self,
        now_ns: u64,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
    ) -> Result<Option<OrderedMixedMutationRetirementAck>, &'static str> {
        GRAPH_MUTATION_JOURNAL.with_borrow_mut(|journal| {
            let Some(mut entry) = journal.get(mutation_id) else {
                return Ok(None);
            };
            let GraphMutationRequestIdentityV1::OrderedMixedBatch {
                graph_request_fingerprint: stored_fingerprint,
                logical_operation_count,
                logical_vertex_count,
                logical_edge_count,
                ..
            } = entry.request_identity()
            else {
                return Err("retirement requires an ordered mixed journal entry");
            };
            if *stored_fingerprint != graph_request_fingerprint {
                return Err("retirement fingerprint conflicts with journal identity");
            }
            let receipt = GraphOrderedMixedBatchReceiptV1 {
                logical_operation_count: u64::from(*logical_operation_count),
                logical_vertex_count: u64::from(*logical_vertex_count),
                logical_edge_count: u64::from(*logical_edge_count),
                emitted_delta_first_seq: entry.emitted_delta_first_seq(),
                emitted_delta_last_seq: entry.emitted_delta_last_seq(),
                hot_forward_vertices: entry.hot_forward_vertices().clone().into(),
                allocated_vertex_ids: entry
                    .allocated_vertex_ids()
                    .ok_or("ordered mixed journal entry missing allocated vertex ids")?
                    .to_vec()
                    .into(),
            };
            receipt.validate()?;
            match entry.retirement() {
                GraphMutationRetirementV1::Active => {
                    entry.set_retirement(GraphMutationRetirementV1::Retired { at_ns: now_ns });
                    journal.insert(entry);
                }
                GraphMutationRetirementV1::Retired { .. } => {}
                GraphMutationRetirementV1::NotApplicable => {
                    return Err("ordered mixed journal entry has no retirement state");
                }
            }
            let ack = OrderedMixedMutationRetirementAck::V1(OrderedMixedMutationRetirementAckV1 {
                mutation_id,
                graph_request_fingerprint,
                receipt,
            });
            ack.validate()?;
            Ok(Some(ack))
        })
    }

    pub(crate) fn retire_ordered_mixed_mutation(
        &self,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
    ) -> Result<Option<OrderedMixedMutationRetirementAck>, &'static str> {
        self.retire_ordered_mixed_mutation_at(ic_time_ns(), mutation_id, graph_request_fingerprint)
    }

    pub(crate) fn retire_ordered_vertex_mutation_at(
        &self,
        now_ns: u64,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
    ) -> Result<Option<OrderedVertexMutationRetirementAck>, &'static str> {
        GRAPH_MUTATION_JOURNAL.with_borrow_mut(|journal| {
            let Some(mut entry) = journal.get(mutation_id) else {
                return Ok(None);
            };
            let GraphMutationRequestIdentityV1::OrderedVertexBatch {
                graph_request_fingerprint: stored_fingerprint,
                ..
            } = entry.request_identity()
            else {
                return Err("vertex retirement requires an ordered vertex journal entry");
            };
            if *stored_fingerprint != graph_request_fingerprint {
                return Err("vertex retirement fingerprint conflicts with journal identity");
            }
            let receipt = Self::ordered_vertex_receipt(&entry)?;
            match entry.retirement() {
                GraphMutationRetirementV1::Active => {
                    entry.set_retirement(GraphMutationRetirementV1::Retired { at_ns: now_ns });
                    journal.insert(entry);
                }
                GraphMutationRetirementV1::Retired { .. } => {}
                GraphMutationRetirementV1::NotApplicable => {
                    return Err("ordered vertex journal entry has no retirement state");
                }
            }
            let ack =
                OrderedVertexMutationRetirementAck::V1(OrderedVertexMutationRetirementAckV1 {
                    mutation_id,
                    graph_request_fingerprint,
                    receipt,
                });
            ack.validate()?;
            Ok(Some(ack))
        })
    }

    pub(crate) fn retire_ordered_vertex_mutation(
        &self,
        mutation_id: MutationId,
        graph_request_fingerprint: [u8; 32],
    ) -> Result<Option<OrderedVertexMutationRetirementAck>, &'static str> {
        self.retire_ordered_vertex_mutation_at(ic_time_ns(), mutation_id, graph_request_fingerprint)
    }

    /// Record an internal plan-batch journal entry with an operation cursor and progress metadata.
    /// `next_index` is the first unexecuted operation; `completed_count` is the number of
    /// operations whose canonical write has already committed.
    pub(crate) fn commit_record_bulk_mutation_journal(
        &self,
        delta: JournalDelta,
        operation_count: u32,
        completed_count: u32,
        operation_row_counts: Vec<u64>,
        next_index: Option<u32>,
    ) {
        let JournalDelta {
            mutation_id,
            row_count,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices,
        } = delta;
        let now_ns = ic_time_ns();
        let mut entry = GraphMutationJournalEntry::completed(
            mutation_id,
            row_count,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices,
            now_ns,
        );
        entry.set_next_index(next_index);
        entry.set_bulk_progress(Some(GraphBulkMutationProgress::new(
            operation_count,
            completed_count,
            operation_row_counts,
        )));
        // If the bulk group is not fully done, downgrade the state to Incomplete so retries resume.
        if next_index.is_some() || completed_count != operation_count {
            entry.set_state(MutationJournalState::Incomplete);
        }
        GRAPH_MUTATION_JOURNAL.with_borrow_mut(|m| {
            m.insert(entry);
        });
    }

    /// Removes a bounded number of the journal entries below the retired watermark. Skipped while
    /// no watermark has arrived or the journal is short: a range cursor's setup is the step's
    /// main cost, and retirements sweep with their own budget anyway.
    pub(crate) fn gc_mutation_journal(&self) {
        let watermark = self.retired_watermark();
        if watermark == MutationId::ZERO {
            return;
        }
        GRAPH_MUTATION_JOURNAL.with_borrow_mut(|m| {
            if m.len() >= MUTATION_JOURNAL_GC_MIN_LEN {
                m.evict_below(watermark, MUTATION_JOURNAL_GC_BUDGET);
            }
        });
    }

    /// Count of entries in the graph mutation journal (PocketIC E2E only).
    #[cfg(feature = "pocket-ic-e2e")]
    pub(crate) fn e2e_mutation_journal_len(&self) -> u64 {
        GRAPH_MUTATION_JOURNAL
            .with_borrow(super::super::stable::label_stats_delta::GraphMutationJournal::len)
    }

    /// Removes every journal entry below the retired watermark and returns the remaining entry
    /// count (PocketIC E2E only): the budgeted production steps run to exhaustion, so a test can
    /// observe the settled state deterministically.
    #[cfg(feature = "pocket-ic-e2e")]
    pub(crate) fn e2e_evict_mutation_journal(&self) -> u64 {
        let watermark = self.retired_watermark();
        GRAPH_MUTATION_JOURNAL.with_borrow_mut(|m| {
            while m.evict_below(watermark, WATERMARK_GC_BUDGET) > 0 {}
            m.len()
        })
    }

    pub(crate) fn commit_append_label_stats_delta(
        &self,
        mutation_id: MutationId,
        label_stats_delta: LabelStatsDelta,
    ) -> Result<LabelStatsDeltaEventWire, String> {
        #[cfg(feature = "canbench")]
        let _scope_seq = canbench_scope("label_stats_delta_seq_alloc");
        let shard_event_seq = LABEL_STATS_DELTA_SEQ.with_borrow_mut(|seq| {
            let current = *seq.get();
            let next = current
                .checked_add(1)
                .ok_or_else(|| "label stats delta sequence exhausted".to_string())?;
            if next == 0 {
                return Err("label stats delta sequence exhausted".to_string());
            }
            seq.set(next);
            Ok::<ShardEventSeq, String>(next.into())
        })?;
        #[cfg(feature = "canbench")]
        drop(_scope_seq);
        #[cfg(feature = "canbench")]
        let _scope_event = canbench_scope("label_stats_delta_event_build");
        let event = LabelStatsDeltaEventWire {
            mutation_id,
            shard_event_seq,
            label_stats_delta,
        };
        #[cfg(feature = "canbench")]
        drop(_scope_event);
        #[cfg(feature = "canbench")]
        let _scope_log = canbench_scope("label_stats_delta_log_insert");
        LABEL_STATS_DELTA_LOG.with_borrow_mut(|log| {
            log.insert(event.clone());
        });
        #[cfg(feature = "canbench")]
        drop(_scope_log);
        Ok(event)
    }

    /// Drop every pending label-stats delta event with a sequence number up to and including
    /// `through_seq`, once the router has consumed them.
    pub fn ack_label_stats_deltas_through(&self, through_seq: ShardEventSeq) {
        LABEL_STATS_DELTA_LOG.with_borrow_mut(|log| {
            log.remove_through(through_seq);
        });
    }

    /// Pending label-stats delta events from `from_seq` (inclusive) in sequence order, at most
    /// `limit` of them.
    #[must_use]
    pub fn pending_label_stats_deltas(
        &self,
        from_seq: ShardEventSeq,
        limit: u32,
    ) -> Vec<LabelStatsDeltaEventWire> {
        LABEL_STATS_DELTA_LOG.with_borrow(|log| log.list_from(from_seq, limit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gleaph_graph_kernel::entry::VertexLabelId;

    #[test]
    fn persists_lists_and_acks_label_stats_deltas() {
        let store = GraphStore::new();
        let event = store
            .commit_append_label_stats_delta(
                7.into(),
                LabelStatsDelta {
                    vertex: vec![(VertexLabelId::from_raw(3), 2)],
                    edge: vec![],
                },
            )
            .expect("persist delta");

        assert_eq!(event.mutation_id, 7);
        assert!(event.shard_event_seq > 0);
        assert_eq!(
            store.pending_label_stats_deltas(event.shard_event_seq, 10),
            vec![event.clone()]
        );

        store.ack_label_stats_deltas_through(event.shard_event_seq);
        assert!(
            !store
                .pending_label_stats_deltas(event.shard_event_seq, 10)
                .iter()
                .any(|pending| pending.shard_event_seq == event.shard_event_seq)
        );
    }

    #[test]
    fn ack_label_stats_deltas_through_removes_prefix() {
        let store = GraphStore::new();
        let first = store
            .commit_append_label_stats_delta(
                1.into(),
                LabelStatsDelta {
                    vertex: vec![(VertexLabelId::from_raw(1), 1)],
                    edge: vec![],
                },
            )
            .expect("first delta");
        let second = store
            .commit_append_label_stats_delta(
                1.into(),
                LabelStatsDelta {
                    vertex: vec![(VertexLabelId::from_raw(1), 1)],
                    edge: vec![],
                },
            )
            .expect("second delta");

        store.ack_label_stats_deltas_through(first.shard_event_seq);
        assert_eq!(
            store.pending_label_stats_deltas(0.into(), 10),
            vec![second.clone()]
        );
    }

    async fn pause_once() {
        let mut first = true;
        std::future::poll_fn(move |cx| {
            if std::mem::take(&mut first) {
                cx.waker().wake_by_ref();
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(())
            }
        })
        .await;
    }

    #[test]
    fn plan_continuation_replays_positive_and_zero_before_resuming() {
        use ic_stable_structures::Storable;
        use std::{
            cell::Cell,
            future::Future,
            ops::ControlFlow,
            pin::pin,
            task::{Context, Poll, Waker},
        };
        let store = GraphStore::new();
        for count in [0, 1] {
            let id = MutationId::new(91_000 + count);
            let writes = Cell::new(0);
            let mut future = pin!(store.guard_plan_continuation_with_clock(
                Some(id),
                async {
                    pause_once().await;
                    writes.set(writes.get() + 1);
                },
                || 10
            ));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(future.as_mut().poll(&mut cx).is_pending());
            store.commit_record_completed_mutation_journal_at(
                11,
                JournalDelta {
                    mutation_id: id,
                    row_count: count,
                    emitted_delta_first_seq: Some(7.into()),
                    emitted_delta_last_seq: Some(8.into()),
                    hot_forward_vertices: vec![3.into(), 9.into()],
                },
            );
            let saved = store.mutation_journal_entry(id).unwrap();
            let bytes = saved.to_bytes().into_owned();
            assert_eq!(
                future.as_mut().poll(&mut cx),
                Poll::Ready(Ok(ControlFlow::Break(saved)))
            );
            assert_eq!(
                writes.get(),
                0,
                "terminal outcome must win before the inner future is polled"
            );
            assert_eq!(
                store
                    .mutation_journal_entry(id)
                    .unwrap()
                    .to_bytes()
                    .as_ref(),
                bytes
            );
        }
    }

    #[test]
    fn plan_continuation_fences_expired_attempt_after_real_gc() {
        use std::{
            cell::Cell,
            future::Future,
            pin::pin,
            task::{Context, Poll, Waker},
        };
        let store = GraphStore::new();
        // None models a transport batch: its later operations must not start fresh clocks
        // after an earlier operation's call has suspended the enclosing request.
        for (mutation_id, journaled) in [(Some(91_100.into()), 91_100u64), (None, 91_101)] {
            let now = Cell::new(10);
            let writes = Cell::new(0);
            let mut future = pin!(store.guard_plan_continuation_with_clock(
                mutation_id,
                async {
                    pause_once().await;
                    writes.set(writes.get() + 1);
                },
                || now.get()
            ));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(future.as_mut().poll(&mut cx).is_pending());
            store.commit_record_completed_mutation_journal_at(
                20,
                JournalDelta {
                    mutation_id: journaled.into(),
                    row_count: 1,
                    emitted_delta_first_seq: None,
                    emitted_delta_last_seq: None,
                    hot_forward_vertices: vec![],
                },
            );
            // The Router's watermark passes the mutation, and the real eviction erases its evidence. The fence under
            // test does not depend on how the evidence disappeared.
            store.advance_retired_watermark(MutationId::new(journaled + 1));
            assert!(
                store.mutation_journal_entry(journaled.into()).is_none(),
                "the watermark advance must erase the settled control/outcome"
            );
            now.set(20 + PLAN_ATTEMPT_SUSPENSION_LIMIT_NS + 1);
            assert_eq!(
                future.as_mut().poll(&mut cx),
                Poll::Ready(Err("plan execution attempt expired while suspended"))
            );
            assert_eq!(
                writes.get(),
                0,
                "absence after GC must not revive an old continuation"
            );
        }
    }

    #[test]
    fn plan_continuation_time_boundary_and_own_progress() {
        use std::{
            cell::Cell,
            future::Future,
            ops::ControlFlow,
            pin::pin,
            task::{Context, Poll, Waker},
        };
        let store = GraphStore::new();
        for (start, resume, allowed) in [
            (10, 10 + PLAN_ATTEMPT_SUSPENSION_LIMIT_NS, true),
            (10, 11 + PLAN_ATTEMPT_SUSPENSION_LIMIT_NS, false),
            (10, 9, false),
            (u64::MAX - 3, u64::MAX, true),
        ] {
            let now = Cell::new(start);
            let writes = Cell::new(0);
            let mut future = pin!(store.guard_plan_continuation_with_clock(
                None,
                async {
                    pause_once().await;
                    writes.set(writes.get() + 1);
                    23
                },
                || now.get()
            ));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(future.as_mut().poll(&mut cx).is_pending());
            now.set(resume);
            let expected = if allowed {
                Ok(ControlFlow::Continue(23))
            } else {
                Err("plan execution attempt expired while suspended")
            };
            assert_eq!(future.as_mut().poll(&mut cx), Poll::Ready(expected));
            assert_eq!(writes.get(), u32::from(allowed));
        }

        let mut future = pin!(store.guard_plan_continuation_with_clock(
            Some(91_200.into()),
            async {
                store.commit_record_incomplete_mutation_journal_at(
                    1,
                    91_200.into(),
                    Some(1.into()),
                    Some(1.into()),
                );
                pause_once().await;
                store.commit_record_incomplete_mutation_journal_at(
                    2,
                    91_200.into(),
                    Some(1.into()),
                    Some(2.into()),
                );
                pause_once().await;
                store.commit_record_completed_mutation_journal_at(
                    3,
                    JournalDelta {
                        mutation_id: 91_200.into(),
                        row_count: 2,
                        emitted_delta_first_seq: Some(1.into()),
                        emitted_delta_last_seq: Some(2.into()),
                        hot_forward_vertices: vec![],
                    },
                );
                pause_once().await; // e.g. the batch's post-journal outbox drain
                2
            },
            || 10
        ));
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..3 {
            assert!(future.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(
            future.as_mut().poll(&mut cx),
            Poll::Ready(Ok(ControlFlow::Continue(2)))
        );
        assert_eq!(
            store
                .mutation_journal_entry(91_200.into())
                .unwrap()
                .recorded_at_ns(),
            Some(3)
        );
    }

    #[test]
    fn plan_continuation_rejects_changed_incomplete_and_wrong_family() {
        use std::{
            cell::Cell,
            future::Future,
            pin::pin,
            task::{Context, Poll, Waker},
        };
        let store = GraphStore::new();
        for ordered in [false, true] {
            let id = MutationId::new(91_300 + u64::from(ordered));
            let writes = Cell::new(0);
            let mut future = pin!(store.guard_plan_continuation_with_clock(
                Some(id),
                async {
                    pause_once().await;
                    writes.set(writes.get() + 1);
                },
                || 10
            ));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(future.as_mut().poll(&mut cx).is_pending());
            let error = if ordered {
                store.commit_record_completed_ordered_edge_batch_journal_at(
                    11,
                    JournalDelta {
                        mutation_id: id,
                        row_count: 1,
                        emitted_delta_first_seq: None,
                        emitted_delta_last_seq: None,
                        hot_forward_vertices: vec![],
                    },
                    GraphMutationRequestIdentityV1::OrderedEdgeBatch {
                        canonical_encoding_version: 1,
                        graph_request_fingerprint: [8; 32],
                        logical_item_count: 1,
                    },
                );
                "mutation journal identity conflicts with replay request"
            } else {
                store.commit_record_incomplete_mutation_journal_at(11, id, None, None);
                "plan execution journal changed while suspended"
            };
            let saved = store.mutation_journal_entry(id);
            assert_eq!(future.as_mut().poll(&mut cx), Poll::Ready(Err(error)));
            assert_eq!(writes.get(), 0);
            assert_eq!(store.mutation_journal_entry(id), saved);
        }
    }

    /// The completed-journal write path funds a bounded eviction of the entries the watermark already settled.
    #[test]
    fn completed_write_path_evicts_entries_below_the_watermark() {
        let store = GraphStore::new();
        let record = |id: u64| {
            store.commit_record_completed_mutation_journal_at(
                0,
                JournalDelta {
                    mutation_id: id.into(),
                    row_count: 3,
                    emitted_delta_first_seq: None,
                    emitted_delta_last_seq: None,
                    hot_forward_vertices: Vec::new(),
                },
            );
        };
        // The write path sweeps only once the journal reaches its minimum length.
        for id in 1..=MUTATION_JOURNAL_GC_MIN_LEN {
            record(id);
        }
        assert_eq!(
            store
                .mutation_journal_entry(1.into())
                .expect("entry recorded")
                .recorded_at_ns(),
            Some(0)
        );
        // Raise the stored watermark without the advance's own eviction, so only the write path can remove entries.
        GRAPH_RETIRED_WATERMARK.with_borrow_mut(|cell| cell.set(3));
        record(MUTATION_JOURNAL_GC_MIN_LEN + 1);
        assert!(store.mutation_journal_entry(1.into()).is_none());
        assert!(store.mutation_journal_entry(2.into()).is_none());
        assert!(
            store.mutation_journal_entry(3.into()).is_some(),
            "the watermark itself is not settled"
        );
        assert!(
            store
                .mutation_journal_entry((MUTATION_JOURNAL_GC_MIN_LEN + 1).into())
                .is_some()
        );
    }

    /// The watermark only rises: a stale (lower) one from a delayed retirement must not reopen settled ids.
    #[test]
    fn retired_watermark_is_monotonic() {
        let store = GraphStore::new();
        assert_eq!(store.retired_watermark(), MutationId::new(0));
        store.advance_retired_watermark(10.into());
        assert_eq!(store.retired_watermark(), MutationId::new(10));
        store.advance_retired_watermark(4.into());
        assert_eq!(store.retired_watermark(), MutationId::new(10));
        store.advance_retired_watermark(10.into());
        assert_eq!(store.retired_watermark(), MutationId::new(10));
        store.advance_retired_watermark(11.into());
        assert_eq!(store.retired_watermark(), MutationId::new(11));
    }

    /// An advance evicts the entries below the new watermark (any retirement state) and leaves the rest.
    #[test]
    fn advancing_the_watermark_evicts_entries_below_it() {
        let store = GraphStore::new();
        for id in 1..=4u64 {
            store.commit_record_completed_mutation_journal_at(
                0,
                JournalDelta {
                    mutation_id: id.into(),
                    row_count: 1,
                    emitted_delta_first_seq: None,
                    emitted_delta_last_seq: None,
                    hot_forward_vertices: Vec::new(),
                },
            );
        }
        store
            .retire_scalar_mutation_at(5, 2.into(), 1)
            .expect("retire")
            .expect("ack");
        store.advance_retired_watermark(3.into());
        assert!(
            store.mutation_journal_entry(1.into()).is_none(),
            "active below"
        );
        assert!(
            store.mutation_journal_entry(2.into()).is_none(),
            "retired below"
        );
        assert!(store.mutation_journal_entry(3.into()).is_some());
        assert!(store.mutation_journal_entry(4.into()).is_some());
        // A lower watermark is a no-op for the cell but still harmless for eviction.
        store.advance_retired_watermark(1.into());
        assert_eq!(store.retired_watermark(), MutationId::new(3));
        assert!(store.mutation_journal_entry(3.into()).is_some());
    }

    /// A request for a mutation below the watermark is a late duplicate: it fails whether or not the journal still holds
    /// the entry, so absence below the watermark can never be read as "fresh, execute it".
    #[test]
    fn replay_below_the_watermark_is_refused() {
        let store = GraphStore::new();
        let identity = GraphMutationRequestIdentityV1::PlanExecution;
        store.commit_record_completed_mutation_journal_at(
            0,
            JournalDelta {
                mutation_id: 7.into(),
                row_count: 1,
                emitted_delta_first_seq: None,
                emitted_delta_last_seq: None,
                hot_forward_vertices: Vec::new(),
            },
        );
        // Raise the cell without evicting, so the entry is still there below the watermark.
        GRAPH_RETIRED_WATERMARK.with_borrow_mut(|cell| cell.set(8));
        assert!(store.mutation_journal_entry(7.into()).is_some());
        let refused = Err("mutation is below the Router's retired watermark");
        assert_eq!(
            store.mutation_journal_entry_for_replay(7.into(), &identity),
            refused
        );
        assert_eq!(
            store.mutation_journal_entry_for_replay(3.into(), &identity),
            refused,
            "absent below the watermark is refused, not fresh"
        );
        assert_eq!(
            store.mutation_journal_entry_for_replay(8.into(), &identity),
            Ok(None),
            "the watermark itself is still open"
        );
    }

    #[test]
    fn mutation_journal_roundtrips_seq_range() {
        let store = GraphStore::new();
        let event = store
            .commit_append_label_stats_delta(
                11.into(),
                LabelStatsDelta {
                    vertex: vec![(VertexLabelId::from_raw(4), 1)],
                    edge: vec![],
                },
            )
            .expect("persist delta");
        store.commit_record_completed_mutation_journal(JournalDelta {
            mutation_id: 11.into(),
            row_count: 5,
            emitted_delta_first_seq: Some(event.shard_event_seq),
            emitted_delta_last_seq: Some(event.shard_event_seq),
            hot_forward_vertices: vec![7.into(), 42.into()],
        });

        let journal = store
            .mutation_journal_entry(11.into())
            .expect("journal entry");
        assert!(journal.is_completed());
        assert_eq!(journal.row_count(), 5);
        assert_eq!(
            journal.emitted_delta_first_seq(),
            Some(event.shard_event_seq)
        );
        assert_eq!(
            journal.emitted_delta_last_seq(),
            Some(event.shard_event_seq)
        );
        assert_eq!(journal.hot_forward_vertices().clone(), vec![7, 42]);

        let wire = store
            .get_mutation_journal_entry(11.into())
            .expect("journal wire");
        assert_eq!(wire.emitted_delta_first_seq(), Some(event.shard_event_seq));
        assert_eq!(wire.emitted_delta_last_seq(), Some(event.shard_event_seq));
        assert_eq!(wire.hot_forward_vertices().to_vec(), vec![7, 42]);
    }

    /// A scalar entry outlives the age-only sweep, so re-dispatch still finds its dedup evidence.
    ///
    /// A scalar entry is `Active` until its owner retires it, and nothing but the Router's watermark removes it: while
    /// the watermark has not passed it, the evidence answers a replay however much time goes by.
    #[test]
    fn an_active_scalar_entry_survives_until_the_watermark_passes_it() {
        let store = GraphStore::new();
        let identity = GraphMutationRequestIdentityV1::PlanExecution;
        let mutation_id = MutationId::new(4_242);
        store.commit_record_completed_mutation_journal_at(
            10,
            JournalDelta {
                mutation_id,
                row_count: 2,
                emitted_delta_first_seq: Some(1.into()),
                emitted_delta_last_seq: Some(1.into()),
                hot_forward_vertices: Vec::new(),
            },
        );
        assert_eq!(
            store
                .mutation_journal_entry(mutation_id)
                .expect("journaled")
                .retirement(),
            &GraphMutationRetirementV1::Active,
            "a scalar entry starts active: the evidence is retained until the owner retires it"
        );

        store.advance_retired_watermark(mutation_id);
        let replayed = store
            .mutation_journal_entry_for_replay(mutation_id, &identity)
            .expect("identity matches")
            .expect("the evidence survives a watermark that has not passed it");
        assert_eq!(replayed.row_count(), 2, "replay answers the recorded count");

        store.advance_retired_watermark(MutationId::new(4_243));
        assert!(store.mutation_journal_entry(mutation_id).is_none());
        assert_eq!(
            store.mutation_journal_entry_for_replay(mutation_id, &identity),
            Err("mutation is below the Router's retired watermark")
        );
    }

    /// Retirement is an exact claim about one captured outcome, and it is idempotent.
    ///
    /// The Router re-drives a retirement until it sees the acknowledgement, so the second call must answer the same ack;
    /// and a retirement whose receipt disagrees with the journaled entry must fail, because accepting it would start
    /// retention on evidence for a **different** result.
    #[test]
    fn scalar_retirement_requires_the_captured_receipt_and_is_idempotent() {
        let store = GraphStore::new();
        let mutation_id = MutationId::new(5_001);
        store.commit_record_completed_mutation_journal_at(
            10,
            JournalDelta {
                mutation_id,
                row_count: 3,
                emitted_delta_first_seq: Some(7.into()),
                emitted_delta_last_seq: Some(9.into()),
                hot_forward_vertices: Vec::new(),
            },
        );
        store.commit_record_completed_mutation_journal_at(
            10,
            JournalDelta {
                mutation_id: 5_002.into(),
                row_count: 3,
                emitted_delta_first_seq: Some(7.into()),
                emitted_delta_last_seq: Some(9.into()),
                hot_forward_vertices: Vec::new(),
            },
        );

        // A receipt that disagrees with the entry retires nothing.
        assert_eq!(
            store.retire_scalar_mutation_at(20, mutation_id, 4),
            Err("scalar retirement receipt conflicts with the journal entry")
        );
        assert_eq!(
            store.retire_scalar_mutation_at(20, mutation_id, 0),
            Err("scalar retirement receipt conflicts with the journal entry")
        );
        assert_eq!(
            store
                .mutation_journal_entry(mutation_id)
                .expect("entry")
                .retirement(),
            &GraphMutationRetirementV1::Active,
            "a refused retirement leaves the entry active"
        );

        let ack = store
            .retire_scalar_mutation_at(20, mutation_id, 3)
            .expect("exact receipt retires")
            .expect("acknowledged");
        let repeated = store
            .retire_scalar_mutation_at(30, mutation_id, 3)
            .expect("repeat retirement")
            .expect("repeat ack");
        assert_eq!(
            ack, repeated,
            "retirement is idempotent for the Router's re-drive"
        );
        assert_eq!(
            store
                .mutation_journal_entry(mutation_id)
                .expect("entry")
                .retirement(),
            &GraphMutationRetirementV1::Retired { at_ns: 20 },
            "the first retirement's timestamp is the one that starts retention"
        );

        // A retired scalar entry is not replayable: retirement is the Router's declaration that it will not retry.
        assert_eq!(
            store.mutation_journal_entry_for_replay(
                mutation_id,
                &GraphMutationRequestIdentityV1::PlanExecution
            ),
            Err("mutation journal entry is retired and cannot be replayed")
        );
        // Its sibling with the same receipt is untouched - retirement names one mutation, not a receipt.
        assert_eq!(
            store
                .mutation_journal_entry(5_002.into())
                .expect("sibling")
                .retirement(),
            &GraphMutationRetirementV1::Active
        );
    }

    /// A retirement for an id the journal never held answers `None`, and an unknown id is not an error.
    #[test]
    fn scalar_retirement_of_an_unknown_mutation_answers_none() {
        let store = GraphStore::new();
        assert!(
            store
                .retire_scalar_mutation_at(20, 9_999.into(), 0)
                .expect("no entry is not a failure")
                .is_none()
        );
    }

    /// A retired entry is not erased by its own retirement: it goes once the Router's watermark passes it, i.e. once
    /// every lower mutation has settled too.
    #[test]
    fn a_retired_scalar_entry_goes_once_the_watermark_passes_it() {
        let store = GraphStore::new();
        let mutation_id = MutationId::new(4_243);
        store.commit_record_completed_mutation_journal_at(
            10,
            JournalDelta {
                mutation_id,
                row_count: 2,
                emitted_delta_first_seq: Some(1.into()),
                emitted_delta_last_seq: Some(1.into()),
                hot_forward_vertices: Vec::new(),
            },
        );
        store
            .retire_scalar_mutation_at(50, mutation_id, 2)
            .expect("retire")
            .expect("ack");
        // A lower mutation is still unsettled, so the watermark stays at or below it.
        store.advance_retired_watermark(MutationId::new(4_000));
        assert!(
            store.mutation_journal_entry(mutation_id).is_some(),
            "retirement alone does not remove the entry"
        );
        store.advance_retired_watermark(MutationId::new(4_244));
        assert!(
            store.mutation_journal_entry(mutation_id).is_none(),
            "a retired entry goes once the watermark passes it"
        );
    }

    #[test]
    fn ordered_journal_replay_requires_exact_identity_before_writes() {
        let store = GraphStore::new();
        let identity = GraphMutationRequestIdentityV1::OrderedEdgeBatch {
            canonical_encoding_version: 1,
            graph_request_fingerprint: [8; 32],
            logical_item_count: 2,
        };
        store.commit_record_completed_ordered_edge_batch_journal_at(
            12,
            JournalDelta {
                mutation_id: 12_000.into(),
                row_count: 2,
                emitted_delta_first_seq: Some(4.into()),
                emitted_delta_last_seq: Some(5.into()),
                hot_forward_vertices: vec![3.into(), 9.into()],
            },
            identity.clone(),
        );

        let replay = store
            .mutation_journal_entry_for_replay(12_000.into(), &identity)
            .expect("matching identity should be accepted")
            .expect("journal entry should exist");
        assert_eq!(replay.row_count(), 2);
        assert_eq!(replay.retirement(), &GraphMutationRetirementV1::Active);

        let conflicting = GraphMutationRequestIdentityV1::OrderedEdgeBatch {
            canonical_encoding_version: 1,
            graph_request_fingerprint: [9; 32],
            logical_item_count: 2,
        };
        assert_eq!(
            store.mutation_journal_entry_for_replay(12_000.into(), &conflicting),
            Err("mutation journal identity conflicts with replay request")
        );
        assert!(store.mutation_journal_entry(12_000.into()).is_some());
    }

    #[test]
    fn ordered_journal_replay_allows_absence_for_fresh_execution() {
        let store = GraphStore::new();
        let identity = GraphMutationRequestIdentityV1::OrderedEdgeBatch {
            canonical_encoding_version: 1,
            graph_request_fingerprint: [10; 32],
            logical_item_count: 1,
        };
        assert_eq!(
            store.mutation_journal_entry_for_replay(12_001.into(), &identity),
            Ok(None)
        );
    }

    #[test]
    fn ordered_replay_projects_receipt_and_retirement_is_idempotent() {
        let store = GraphStore::new();
        let identity = GraphMutationRequestIdentityV1::OrderedEdgeBatch {
            canonical_encoding_version: 1,
            graph_request_fingerprint: [11; 32],
            logical_item_count: 2,
        };
        store.commit_record_completed_ordered_edge_batch_journal_at(
            12,
            JournalDelta {
                mutation_id: 12_002.into(),
                row_count: 2,
                emitted_delta_first_seq: Some(6.into()),
                emitted_delta_last_seq: Some(7.into()),
                hot_forward_vertices: vec![4.into(), 8.into()],
            },
            identity.clone(),
        );

        let active = store
            .ordered_edge_batch_replay_result(12_002.into(), &identity)
            .expect("active replay lookup")
            .expect("active journal entry");
        assert!(matches!(
            active,
            GraphOrderedEdgeBatchResult::V1(GraphOrderedEdgeBatchResultV1::Completed(_))
        ));

        let ack = store
            .retire_ordered_mutation_at(20, 12_002.into(), [11; 32])
            .expect("retire ordered mutation")
            .expect("retirement ack");
        let repeated = store
            .retire_ordered_mutation_at(21, 12_002.into(), [11; 32])
            .expect("repeat retirement")
            .expect("repeat ack");
        assert_eq!(ack, repeated);

        let retired = store
            .ordered_edge_batch_replay_result(12_002.into(), &identity)
            .expect("retired replay lookup")
            .expect("retired journal entry");
        match retired {
            GraphOrderedEdgeBatchResult::V1(GraphOrderedEdgeBatchResultV1::MutationRetired {
                mutation_id,
                graph_request_fingerprint,
            }) => {
                assert_eq!(mutation_id, 12_002);
                assert_eq!(graph_request_fingerprint, [11; 32]);
            }
            other @ GraphOrderedEdgeBatchResult::V1(_) => {
                panic!("unexpected retired replay result: {other:?}")
            }
        }
        assert_eq!(
            store.retire_ordered_mutation_at(22, 12_002.into(), [12; 32]),
            Err("retirement fingerprint conflicts with journal identity")
        );
        assert!(store.mutation_journal_entry(12_002.into()).is_some());
    }
}
