//! Inter-canister calls from router to graph shards.

use candid::Principal;
use gleaph_graph_kernel::federation::{
    BulkIngestFinalizeArgs, BulkIngestFinalizeResult, PostingBackfillArgs, PostingBackfillResult,
};
use gleaph_graph_kernel::plan_exec::{
    ExecutePlanArgs, ExecutePlanBatchArgs, ExecutePlanBatchResult, ExecutePlanResult,
    GetMutationJournalEntriesArgs, GetMutationJournalEntriesResult, GraphMutationJournalEntryWire,
    GraphOrderedEdgeBatchResult, GraphOrderedMixedBatchResult, GraphOrderedVertexBatchResult,
    LabelStatsDeltaEventWire, MutationId, OrderedEdgeBatchGraphArgs, OrderedMixedBatchGraphArgs,
    OrderedMixedMutationRetirementAck, OrderedMutationRetirementAck, OrderedMutationRetirementArgs,
    OrderedVertexBatchGraphArgs, OrderedVertexMutationRetirementAck,
    OrderedVertexMutationRetirementArgs, ShardEventSeq,
};

#[cfg(all(test, not(target_family = "wasm")))]
#[derive(Default)]
struct PlanCallProbe {
    calls: Vec<(Principal, Vec<gleaph_graph_kernel::federation::ShardId>)>,
    pause_next_response: bool,
}

#[cfg(all(test, not(target_family = "wasm")))]
thread_local! {
    static PLAN_CALL_PROBE: std::cell::RefCell<Option<PlanCallProbe>> = const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) fn start_plan_call_probe(pause_next_response: bool) {
    PLAN_CALL_PROBE.with_borrow_mut(|probe| {
        *probe = Some(PlanCallProbe {
            pause_next_response,
            ..Default::default()
        });
    });
}

#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) fn take_plan_calls() -> Vec<(Principal, Vec<gleaph_graph_kernel::federation::ShardId>)> {
    PLAN_CALL_PROBE.with_borrow_mut(|probe| probe.take().expect("plan call probe enabled").calls)
}

#[cfg(all(test, not(target_family = "wasm")))]
async fn observe_plan_call(
    graph: Principal,
    shards: Vec<gleaph_graph_kernel::federation::ShardId>,
) {
    let mut pause = PLAN_CALL_PROBE.with_borrow_mut(|probe| {
        let Some(probe) = probe else { return false };
        // Record the send first. Pending represents waiting for its response, not a pause
        // between the Router gate and send. No real IC transport is simulated here.
        probe.calls.push((graph, shards));
        std::mem::take(&mut probe.pause_next_response)
    });
    std::future::poll_fn(|cx| {
        if std::mem::take(&mut pause) {
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
}

#[cfg(target_family = "wasm")]
async fn call_graph<T: candid::CandidType, R: candid::CandidType + serde::de::DeserializeOwned>(
    graph: Principal,
    method: &str,
    args: T,
) -> Result<R, String> {
    use ic_cdk::call::Call;

    Call::bounded_wait(graph, method)
        .with_arg(&args)
        .await
        .map_err(|e| format!("graph {method} call failed: {e}"))?
        .candid()
        .map_err(|e| format!("graph {method} decode failed: {e}"))
}

/// Graph canister methods that return `Result<R, text>` on the wire (not a bare `R` tuple).
#[cfg(target_family = "wasm")]
async fn call_graph_result<
    T: candid::CandidType,
    R: candid::CandidType + serde::de::DeserializeOwned,
>(
    graph: Principal,
    method: &str,
    args: T,
) -> Result<R, String> {
    use ic_cdk::call::Call;

    let reply: Result<R, String> = Call::bounded_wait(graph, method)
        .with_arg(&args)
        .await
        .map_err(|e| format!("graph {method} call failed: {e}"))?
        .candid()
        .map_err(|e| format!("graph {method} decode failed: {e}"))?;
    reply
}

#[cfg(not(target_family = "wasm"))]
async fn call_graph_result<T: candid::CandidType, R: candid::CandidType>(
    _graph: Principal,
    method: &str,
    _args: T,
) -> Result<R, String> {
    Err(format!("graph {method} unavailable in native builds"))
}

#[cfg(target_family = "wasm")]
async fn call_graph_args<
    T: candid::utils::ArgumentEncoder,
    R: candid::CandidType + serde::de::DeserializeOwned,
>(
    graph: Principal,
    method: &str,
    args: &T,
) -> Result<R, String> {
    use ic_cdk::call::Call;

    Call::bounded_wait(graph, method)
        .with_args(args)
        .await
        .map_err(|e| format!("graph {method} call failed: {e}"))?
        .candid()
        .map_err(|e| format!("graph {method} decode failed: {e}"))
}

#[cfg(not(target_family = "wasm"))]
async fn call_graph<T: candid::CandidType, R: candid::CandidType>(
    _graph: Principal,
    method: &str,
    _args: T,
) -> Result<R, String> {
    Err(format!("graph {method} unavailable in native builds"))
}

#[cfg(not(target_family = "wasm"))]
async fn call_graph_args<T, R: candid::CandidType>(
    _graph: Principal,
    method: &str,
    _args: &T,
) -> Result<R, String> {
    Err(format!("graph {method} unavailable in native builds"))
}

pub async fn execute_plan_on_graph(
    graph: Principal,
    args: ExecutePlanArgs,
) -> Result<ExecutePlanResult, String> {
    #[cfg(all(test, not(target_family = "wasm")))]
    observe_plan_call(graph, vec![args.target_shard_id]).await;
    let method = match args.mode {
        gleaph_graph_kernel::plan_exec::GqlExecutionMode::Query => "execute_plan_query",
        gleaph_graph_kernel::plan_exec::GqlExecutionMode::Update => "execute_plan_update",
    };
    call_graph_result(graph, method, args).await
}

/// Router → Graph (ADR 0156): the `SEARCH … EXPAND TO` walk from one shard's hits.
pub async fn search_expand_on_graph(
    graph: Principal,
    args: gleaph_graph_kernel::search_expand::SearchExpandArgs,
) -> Result<gleaph_graph_kernel::search_expand::SearchExpandResult, String> {
    call_graph_result(graph, "search_expand_query", args).await
}

pub async fn execute_plan_batch_on_graph(
    graph: Principal,
    args: ExecutePlanBatchArgs,
) -> Result<ExecutePlanBatchResult, String> {
    if args.operations.is_empty() {
        return Err("graph batch requires at least one operation".to_string());
    }
    #[cfg(all(test, not(target_family = "wasm")))]
    observe_plan_call(
        graph,
        args.operations
            .iter()
            .map(|op| op.target_shard_id)
            .collect(),
    )
    .await;
    call_graph_result(graph, "execute_plan_update_batch", args).await
}

/// Router → Graph: journal-first ordered edge batch execution (ADR 0049).
// The public ingress/lifecycle caller is the next Router slice; keep this
// boundary available while that caller is still fail-closed.
pub async fn execute_ordered_edge_batch_on_graph(
    graph: Principal,
    args: OrderedEdgeBatchGraphArgs,
) -> Result<GraphOrderedEdgeBatchResult, String> {
    args.recompute_and_validate_fingerprint()
        .map_err(|e| format!("ordered edge batch validation: {e}"))?;
    let result: GraphOrderedEdgeBatchResult =
        call_graph_result(graph, "execute_ordered_edge_batch", args).await?;
    result
        .validate()
        .map_err(|e| format!("ordered edge batch result validation: {e}"))?;
    Ok(result)
}

/// Router → Graph: journal-first ordered vertex bulk placement (ADR 0049).
pub async fn execute_ordered_vertex_batch_on_graph(
    graph: Principal,
    args: OrderedVertexBatchGraphArgs,
) -> Result<GraphOrderedVertexBatchResult, String> {
    args.recompute_and_validate_fingerprint()
        .map_err(|e| format!("ordered vertex batch validation: {e}"))?;
    let result: GraphOrderedVertexBatchResult =
        call_graph_result(graph, "execute_ordered_vertex_batch", args).await?;
    result
        .validate()
        .map_err(|e| format!("ordered vertex batch result validation: {e}"))?;
    Ok(result)
}

/// Router → Graph: journal-first ordered mixed vertex/edge execution (ADR 0049).
pub async fn execute_ordered_mixed_batch_on_graph(
    graph: Principal,
    args: OrderedMixedBatchGraphArgs,
) -> Result<GraphOrderedMixedBatchResult, String> {
    args.recompute_and_validate_fingerprint()
        .map_err(|e| format!("ordered mixed batch validation: {e}"))?;
    let result: GraphOrderedMixedBatchResult =
        call_graph_result(graph, "execute_ordered_mixed_batch", args).await?;
    result
        .validate()
        .map_err(|e| format!("ordered mixed batch result validation: {e}"))?;
    Ok(result)
}

/// Router → Graph: fingerprint-bound ordered mutation retirement (ADR 0049).
pub async fn retire_ordered_mutation_on_graph(
    graph: Principal,
    args: OrderedMutationRetirementArgs,
) -> Result<OrderedMutationRetirementAck, String> {
    let ack: OrderedMutationRetirementAck =
        call_graph_result(graph, "retire_ordered_mutation", args).await?;
    ack.validate()
        .map_err(|e| format!("ordered mutation retirement acknowledgement validation: {e}"))?;
    Ok(ack)
}

/// Retires one scalar outcome's Graph journal evidence (ADR 0137).
///
/// Wasm-only: the only caller is the recovery driver, which runs on the canister.
///
/// The caller passes the receipt it captured; the Graph refuses unless the journaled entry agrees, so a stale retirement
/// can never reclaim evidence for a different result.
#[cfg(target_family = "wasm")]
pub async fn retire_scalar_mutation_on_graph(
    graph: Principal,
    args: gleaph_graph_kernel::plan_exec::ScalarMutationRetirementArgs,
) -> Result<gleaph_graph_kernel::plan_exec::ScalarMutationRetirementAck, String> {
    use gleaph_graph_kernel::plan_exec::ScalarMutationRetirementAck;
    let ack: ScalarMutationRetirementAck =
        call_graph_result(graph, "retire_scalar_mutation", args).await?;
    ack.validate()
        .map_err(|e| format!("scalar mutation retirement acknowledgement validation: {e}"))?;
    Ok(ack)
}

pub async fn retire_ordered_mixed_mutation_on_graph(
    graph: Principal,
    args: OrderedMutationRetirementArgs,
) -> Result<OrderedMixedMutationRetirementAck, String> {
    let ack: OrderedMixedMutationRetirementAck =
        call_graph_result(graph, "retire_ordered_mixed_mutation", args).await?;
    ack.validate()
        .map_err(|e| format!("ordered mixed retirement acknowledgement validation: {e}"))?;
    Ok(ack)
}

/// Router → Graph: fingerprint-bound ordered vertex mutation retirement (ADR 0049).
pub async fn retire_ordered_vertex_mutation_on_graph(
    graph: Principal,
    args: OrderedVertexMutationRetirementArgs,
) -> Result<OrderedVertexMutationRetirementAck, String> {
    let ack: OrderedVertexMutationRetirementAck =
        call_graph_result(graph, "retire_ordered_vertex_mutation", args).await?;
    ack.validate()
        .map_err(|e| format!("ordered vertex retirement acknowledgement validation: {e}"))?;
    Ok(ack)
}

pub async fn ack_label_stats_deltas_through(
    graph: Principal,
    through_seq: ShardEventSeq,
) -> Result<(), String> {
    call_graph(graph, "ack_label_stats_deltas_through", through_seq).await
}

/// Smallest tracked unapplied `mutation_id` whose ordinary graph-index postings remain in either
/// durable delivery owner (ADR 0029). Graph maintains this exact owner-local floor in
/// stable memory. A read for mutation `M` is index-satisfied on this shard iff this is `None` or
/// `M < value`.
#[cfg(target_family = "wasm")]
pub async fn index_pending_min_mutation_id(graph: Principal) -> Result<Option<MutationId>, String> {
    use ic_cdk::call::Call;

    Call::bounded_wait(graph, "index_pending_min_mutation_id")
        .await
        .map_err(|e| format!("graph index_pending_min_mutation_id call failed: {e}"))?
        .candid()
        .map_err(|e| format!("graph index_pending_min_mutation_id decode failed: {e}"))
}

#[cfg(not(target_family = "wasm"))]
pub async fn index_pending_min_mutation_id(
    _graph: Principal,
) -> Result<Option<MutationId>, String> {
    Err("graph index_pending_min_mutation_id unavailable in native builds".to_string())
}

/// Graph-side index convergence snapshot (durable first-delivery outbox + failed-flush
/// repair journal). Seeding orchestration polls `converged` before dispatching
/// index-dependent waves.
#[cfg(target_family = "wasm")]
pub async fn index_sync_status(
    graph: Principal,
) -> Result<gleaph_graph_kernel::federation::IndexSyncStatus, String> {
    use ic_cdk::call::Call;

    Call::bounded_wait(graph, "index_sync_status")
        .await
        .map_err(|e| format!("graph index_sync_status call failed: {e}"))?
        .candid()
        .map_err(|e| format!("graph index_sync_status decode failed: {e}"))
}

#[cfg(not(target_family = "wasm"))]
pub async fn index_sync_status(
    _graph: Principal,
) -> Result<gleaph_graph_kernel::federation::IndexSyncStatus, String> {
    Err("graph index_sync_status unavailable in native builds".to_string())
}

pub async fn list_pending_label_stats_deltas(
    graph: Principal,
    from_seq: ShardEventSeq,
    limit: u32,
) -> Result<Vec<LabelStatsDeltaEventWire>, String> {
    call_graph_args(graph, "list_pending_label_stats_deltas", &(from_seq, limit)).await
}

pub async fn get_mutation_journal_entry(
    graph: Principal,
    mutation_id: MutationId,
) -> Result<Option<GraphMutationJournalEntryWire>, String> {
    call_graph(graph, "get_mutation_journal_entry", mutation_id).await
}

pub async fn get_mutation_journal_entries(
    graph: Principal,
    args: GetMutationJournalEntriesArgs,
) -> Result<GetMutationJournalEntriesResult, String> {
    call_graph(graph, "get_mutation_journal_entries", args).await
}

/// Router → graph shard: one step of a default fill (ADR 0149).
pub async fn default_fill_step(
    graph: Principal,
    request: gleaph_graph_kernel::federation::DefaultFillRequest,
) -> Result<gleaph_graph_kernel::federation::DefaultFillProgress, String> {
    call_graph_result(graph, "default_fill_step", request).await
}

/// Router → graph shard: one step of building or dropping a per-vertex edge index (ADR 0173).
pub async fn per_vertex_edge_index_step(
    graph: Principal,
    request: gleaph_graph_kernel::federation::PerVertexEdgeIndexRequest,
) -> Result<gleaph_graph_kernel::federation::PerVertexEdgeIndexProgress, String> {
    call_graph_result(graph, "per_vertex_edge_index_step", request).await
}

pub async fn backfill_label_postings(
    graph: Principal,
    args: PostingBackfillArgs,
) -> Result<PostingBackfillResult, String> {
    call_graph_result(graph, "backfill_label_postings", args).await
}

pub async fn backfill_vertex_property_postings(
    graph: Principal,
    args: PostingBackfillArgs,
    catalog: gleaph_graph_kernel::index::IndexedPropertyCatalog,
) -> Result<PostingBackfillResult, String> {
    let req = gleaph_graph_kernel::federation::VertexPropertyBackfillRequest { args, catalog };
    call_graph_result(graph, "backfill_vertex_property_postings", req).await
}

pub async fn backfill_edge_property_postings(
    graph: Principal,
    args: gleaph_graph_kernel::federation::EdgePostingBackfillArgs,
    catalog: gleaph_graph_kernel::index::IndexedPropertyCatalog,
) -> Result<gleaph_graph_kernel::federation::EdgePostingBackfillResult, String> {
    let req = gleaph_graph_kernel::federation::EdgePropertyBackfillRequest { args, catalog };
    call_graph_result(graph, "backfill_edge_property_postings", req).await
}

/// Router → graph shard: set the shard's local property-index target (the graph leg of the
/// retrofit attach handshake, ADR 0054). An indexless-bootstrap graph is installed with the
/// anonymous index sentinel in its local `FederationRouting`, so the Router re-points it before the
/// shard's index flushes, the canonical-export default puller resolution, and the maintenance
/// timer can use it. Driven only by the non-e2e retrofit leg (the e2e harness manages shard
/// attachments itself and provisions graphs with the real index target at install time).
#[cfg(all(target_family = "wasm", not(feature = "pocket-ic-e2e")))]
pub async fn admin_set_index_canister(
    graph: Principal,
    index_canister: Principal,
) -> Result<(), String> {
    call_graph_result(graph, "admin_set_index_canister", index_canister).await
}

#[cfg(all(not(target_family = "wasm"), not(feature = "pocket-ic-e2e")))]
pub async fn admin_set_index_canister(
    _graph: Principal,
    _index_canister: Principal,
) -> Result<(), String> {
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(target_family = "wasm"),
    expect(dead_code, reason = "constructed by the Graph canister reply on wasm")
)]
pub enum GraphStampOutcome {
    Accepted(u64),
    Rejected(String),
}

#[cfg(target_family = "wasm")]
pub async fn stamp_embedding(
    graph: Principal,
    args: gleaph_graph_kernel::vector_index::VertexEmbeddingIngestionArgs,
) -> Result<GraphStampOutcome, String> {
    use ic_cdk::call::Call;

    let reply: Result<u64, String> = Call::bounded_wait(graph, "stamp_embedding")
        .with_arg(&args)
        .await
        .map_err(|error| format!("graph stamp_embedding call failed: {error}"))?
        .candid()
        .map_err(|error| format!("graph stamp_embedding decode failed: {error}"))?;
    Ok(match reply {
        Ok(mutation_id) => GraphStampOutcome::Accepted(mutation_id),
        Err(error) => GraphStampOutcome::Rejected(error),
    })
}

#[cfg(not(target_family = "wasm"))]
pub async fn stamp_embedding(
    _graph: Principal,
    _args: gleaph_graph_kernel::vector_index::VertexEmbeddingIngestionArgs,
) -> Result<GraphStampOutcome, String> {
    Err("graph stamp_embedding unavailable in native builds".to_string())
}

pub async fn finalize_bulk_ingest(
    graph: Principal,
    args: BulkIngestFinalizeArgs,
) -> Result<BulkIngestFinalizeResult, String> {
    call_graph_result(graph, "finalize_bulk_ingest", args).await
}

/// Router → graph: read-only operator memory inventory.
pub async fn admin_stable_memory_stats(
    graph: Principal,
) -> Result<gleaph_graph_kernel::stable_memory::StableMemoryStats, String> {
    call_graph_args(graph, "admin_stable_memory_stats", &()).await
}

/// Forward a batch-instrumentation log page from the Graph shard to the Router. Only reachable
/// when the Router's `batch-instr-log` feature gates `admin_graph_batch_instr_log`.
#[cfg_attr(
    not(feature = "batch-instr-log"),
    allow(dead_code, reason = "only the `batch-instr-log` build reaches it")
)]
pub async fn admin_take_batch_instr_log(
    graph: Principal,
    offset: u32,
    limit: u32,
) -> Result<Vec<String>, String> {
    call_graph_args(graph, "admin_take_batch_instr_log", &(offset, limit)).await
}

/// Replicated `Acquire` commit proof for each claim (ADR 0030). An `update` call so the
/// answer is replicated: a single-replica query is insufficient evidence to act on absence.
pub async fn read_unique_effect_proof(
    graph: Principal,
    claim_ids: Vec<gleaph_graph_kernel::federation::ClaimId>,
) -> Result<Vec<gleaph_graph_kernel::federation::UniqueAcquireProof>, String> {
    call_graph(graph, "read_unique_effect_proof", claim_ids).await
}

/// One page of a mutation's pinned `Release` effects with `effect_ordinal > after_ordinal`, capped
/// at `limit` (the shard clamps to its own hard maximum), reconciled by the Router per
/// `owner_element_id` (ADR 0030). An `update` call so the answer is replicated.
pub async fn read_unique_release_effects(
    graph: Principal,
    mutation_id: MutationId,
    after_ordinal: Option<u32>,
    limit: u32,
) -> Result<Vec<gleaph_graph_kernel::federation::UniqueEffectReceipt>, String> {
    call_graph_args(
        graph,
        "read_unique_release_effects",
        &(mutation_id, after_ordinal, limit),
    )
    .await
}

/// One page of **all** of a mutation's pinned effects (`Acquire` and `Release`) with
/// `effect_ordinal > after_ordinal`, capped at `limit` (the shard clamps to its own hard maximum).
/// Backs the unified slice-6 effect recovery (Driver 2), which discovers every un-acked effect —
/// including an orphan `Acquire`. An `update` call so the answer is replicated.
pub async fn read_unique_mutation_effects(
    graph: Principal,
    mutation_id: MutationId,
    after_ordinal: Option<u32>,
    limit: u32,
) -> Result<Vec<gleaph_graph_kernel::federation::UniqueEffectReceipt>, String> {
    call_graph_args(
        graph,
        "read_unique_mutation_effects",
        &(mutation_id, after_ordinal, limit),
    )
    .await
}

/// Unpins (acks) unique effects after the Router has durably applied each one (ADR 0030).
pub async fn ack_unique_effects(
    graph: Principal,
    effect_ids: Vec<gleaph_graph_kernel::federation::EffectId>,
) -> Result<(), String> {
    call_graph(graph, "ack_unique_effects", effect_ids).await
}

/// One page of a mutation's pinned remote-edge copies numbered past `after` (ADR 0161). An
/// `update` call so the answer is replicated.
pub async fn read_remote_copies(
    graph: Principal,
    mutation_id: MutationId,
    after: Option<u64>,
    limit: u32,
) -> Result<Vec<gleaph_graph_kernel::federation::RemoteCopyEffect>, String> {
    call_graph_args(graph, "read_remote_copies", &(mutation_id, after, limit)).await
}

/// Writes on `graph` the remote-edge copies shard `from` pinned for it, each once; one answer per
/// copy (ADR 0161).
pub async fn apply_remote_copies(
    graph: Principal,
    from: gleaph_graph_kernel::federation::ShardId,
    copies: Vec<gleaph_graph_kernel::federation::RemoteCopyEffect>,
) -> Result<Vec<gleaph_graph_kernel::federation::RemoteCopyApplied>, String> {
    call_graph_args(graph, "apply_remote_copies", &(from, copies)).await
}

/// Forgets on `graph` that copies `from` sent were written, once `from` has unpinned them (ADR
/// 0161).
pub async fn forget_remote_copies(
    graph: Principal,
    from: gleaph_graph_kernel::federation::ShardId,
    ids: Vec<gleaph_graph_kernel::federation::RemoteCopyId>,
) -> Result<(), String> {
    call_graph_args(graph, "forget_remote_copies", &(from, ids)).await
}

/// Unpins remote-edge copies the Router has delivered (ADR 0161).
pub async fn ack_remote_copies(
    graph: Principal,
    ids: Vec<gleaph_graph_kernel::federation::RemoteCopyId>,
) -> Result<(), String> {
    call_graph(graph, "ack_remote_copies", ids).await
}

/// DROP drain (ADR 0030): purge one bounded page of a `ShardLocalGlobal` constraint's local
/// unique entries on its **owning shard** and report whether that constraint's local table is now
/// empty. An `update` so the purge is replicated. The Router gates the terminal `Removed` on
/// `Ok(true)`; an unreachable owner (`Err`) keeps the constraint `Dropping`.
pub async fn purge_local_unique_constraint(
    graph: Principal,
    constraint_id: gleaph_graph_kernel::entry::ConstraintNameId,
    budget: u32,
) -> Result<bool, String> {
    call_graph_args(
        graph,
        "purge_local_unique_constraint",
        &(constraint_id, budget),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    use gleaph_graph_kernel::entry::GraphId;
    use gleaph_graph_kernel::federation::{ElementIdEncodingKey, ShardId};
    use gleaph_graph_kernel::plan_exec::{
        GqlExecutionMode, OrderedEdgeBatchGraphArgsV1, OrderedEdgeBatchGraphRequest,
        OrderedEdgeBatchGraphRequestV1, OrderedMutationRetirementArgsV1,
    };

    #[test]
    fn native_build_graph_client_returns_unavailable() {
        let fut = execute_plan_on_graph(
            Principal::anonymous(),
            ExecutePlanArgs {
                target_shard_id: ShardId::new(0),
                element_id_encoding_key: ElementIdEncodingKey::host_test_fixture().0,
                mutation_id: None,
                caller: Principal::anonymous(),
                plan_blob: vec![],
                params_blob: vec![],
                mode: GqlExecutionMode::Query,
                seed_bindings_blob: None,
                resolved_labels: None,
                resolved_properties: None,
                indexed_properties: None,
                unique_claims: None,
                constrained_properties: None,
                local_unique_claims: None,
                local_constrained_properties: None,
                indexed_embeddings: None,
                resolved_search_blob: None,
                vertex_columns_blob: None,
                page: None,
                walk_resume_blob: None,
                other_live_shards: None,
                walk_purpose: None,
            },
        );
        let err = futures::executor::block_on(fut).expect_err("native unavailable");
        assert!(err.contains("unavailable"));
    }

    #[test]
    fn graph_instr_log_proxy_native_unavailable() {
        let fut = admin_take_batch_instr_log(Principal::anonymous(), 0, 100);
        let err = futures::executor::block_on(fut).expect_err("native unavailable");
        assert!(err.contains("unavailable"));
    }

    #[test]
    fn ordered_graph_client_rejects_empty_batch_before_call() {
        let args = OrderedEdgeBatchGraphArgs::V1(OrderedEdgeBatchGraphArgsV1 {
            mutation_id: 1.into(),
            graph_request_fingerprint: [0; 32],
            execution_mode: gleaph_graph_kernel::plan_exec::OrderedBatchExecutionModeV1::Atomic,
            indexed_property_catalog: Default::default(),
            request: OrderedEdgeBatchGraphRequest::V1(OrderedEdgeBatchGraphRequestV1 {
                graph_id: GraphId::from_raw(0),
                target_shard_id: ShardId::new(0),
                target_graph_canister: Principal::anonymous(),
                resolved_labels: Default::default(),
                resolved_properties: Default::default(),
                items: Vec::new(),
            }),
        });
        let err = futures::executor::block_on(execute_ordered_edge_batch_on_graph(
            Principal::anonymous(),
            args,
        ))
        .expect_err("empty ordered batch must be rejected");
        assert!(err.contains("requires at least one item"));
    }

    #[test]
    fn ordered_retirement_client_reports_native_call_boundary() {
        let args = OrderedMutationRetirementArgs::V1(OrderedMutationRetirementArgsV1 {
            mutation_id: 1.into(),
            retired_below: 1.into(),
            graph_request_fingerprint: [0; 32],
        });
        let err = futures::executor::block_on(retire_ordered_mutation_on_graph(
            Principal::anonymous(),
            args,
        ))
        .expect_err("native graph call must be unavailable");
        assert!(err.contains("unavailable"));
    }
}
