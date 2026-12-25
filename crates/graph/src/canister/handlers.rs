//! Request bodies for canister methods (called from `lib.rs` ic-cdk entrypoints).

use gleaph_graph_kernel::name_index::{LabelIndex, PropertyIndex};
use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::ops::Range;

#[cfg(test)]
use std::cell::Cell;

use gleaph_graph_kernel::federation::{ElementIdEncodingKey, GlobalVertexId, LocalVertexId};
use gleaph_graph_kernel::page::{NOT_PAGEABLE_WIRE_PREFIX, PagePosition, PageRequest};

use crate::declared_numbers::{keep_edge_values, keep_vertex_values};
use crate::facade::mutation_executor::{insert_vertices_with, validate_vertex_insert_items};
use crate::facade::{BatchEdgeInput, FederationRouting, GraphMetadata, GraphStore};
use crate::gql_execution_context::{GqlExecutionContext, PageStart, ScanPosition};
use crate::gql_run::{
    extend_delta_seq_range, kernel_execution_mode, run_wire_plans_last_read_row_count,
};
use crate::index::ic::IcPropertyIndexClient;
use crate::index::lookup::PropertyIndexLookup;
#[cfg(target_family = "wasm")]
use crate::index::repair_journal::drain_outbox_once;
#[cfg(not(target_family = "wasm"))]
use crate::index::router::verify_shard_attachment;
#[cfg(target_family = "wasm")]
use crate::index::vector_ic::IcVectorCanisterClient;
#[cfg(target_family = "wasm")]
use crate::index::vector_lookup::VectorCanisterLookup;
use crate::plan::PlanQueryError;
use crate::plan_wire_guard::ensure_federated_seeds_for_index_anchors;
use candid::{Decode, Encode};
use gleaph_gql_ic::decode_gql_params_blob;
use leaph_gql::Value;
use leaph_gql_planner::PhysicalPlan;

use gleaph_graph_kernel::plan_exec::{
    ExecutePlanArgs, ExecutePlanBatchArgs, ExecutePlanBatchMode, ExecutePlanBatchResult,
    ExecutePlanResult, GqlExecutionMode, GraphMutationRequestIdentityV1,
    GraphOrderedEdgeBatchResult, GraphOrderedMixedBatchResult, GraphOrderedVertexBatchResult,
    GraphOrderedVertexBatchResultV1, MutationId, OrderedBatchExecutionModeV1,
    OrderedEdgeBatchGraphArgs, OrderedEdgeBatchGraphArgsV1, OrderedEdgeBatchGraphRequest,
    OrderedMixedBatchGraphArgs, OrderedMixedBatchGraphRequest, OrderedMixedGraphOperationV1,
    OrderedMixedMutationRetirementAck, OrderedMutationRetirementAck, OrderedMutationRetirementArgs,
    OrderedVertexBatchGraphArgs, OrderedVertexBatchGraphArgsV1, OrderedVertexBatchGraphRequest,
    OrderedVertexMutationRetirementAck, OrderedVertexMutationRetirementArgs, ResolvedSearchWire,
    ResolvedVertexColumn, ScalarMutationRetirementAck, ScalarMutationRetirementArgs, ShardEventSeq,
};

use super::types::GraphInitArgs;
use gleaph_graph_kernel::vector_index::VertexEmbeddingIngestionArgs;

#[cfg(test)]
thread_local! {
    static TEST_CORRUPT_ORDERED_MIXED_RESULT_AFTER_COMMIT: Cell<bool> = const { Cell::new(false) };
}

#[cfg(test)]
struct TestCorruptOrderedMixedResultAfterCommitGuard;

#[cfg(test)]
impl Drop for TestCorruptOrderedMixedResultAfterCommitGuard {
    fn drop(&mut self) {
        TEST_CORRUPT_ORDERED_MIXED_RESULT_AFTER_COMMIT.with(|enabled| {
            assert!(
                enabled.replace(false),
                "test ordered mixed result corruption was already cleared"
            );
        });
    }
}

#[cfg(test)]
fn test_corrupt_ordered_mixed_result_after_commit() -> TestCorruptOrderedMixedResultAfterCommitGuard
{
    TEST_CORRUPT_ORDERED_MIXED_RESULT_AFTER_COMMIT.with(|enabled| {
        assert!(!enabled.replace(true));
    });
    TestCorruptOrderedMixedResultAfterCommitGuard
}

pub async fn init(args: GraphInitArgs) {
    // The Router resolves vector-index targets in its catalog but does **not** push them into graph
    // shards or enable production dispatch at install, so `vector_canister` is initialized to `None`
    // here. Wiring it is an activation-phase concern that should follow the existing
    // `index_canister` init/registration precedent (carried in `GraphInitArgs` / shard attachment)
    // unless a later operational requirement justifies a router-guarded runtime setter.
    let federation_routing = match (args.router_canister, args.shard_id, args.index_canister) {
        (Some(router_canister), Some(shard_id), Some(index_canister)) => Some(FederationRouting {
            router_canister,
            shard_id,
            index_canister,
            vector_canister: None,
            text_targets: Default::default(),
        }),
        #[cfg(target_family = "wasm")]
        (Some(_), Some(_), None) => ic_cdk::trap(
            "GraphInitArgs: index_canister is required with router_canister and shard_id during wasm init",
        ),
        #[cfg(not(target_family = "wasm"))]
        (Some(router_canister), Some(shard_id), None) => {
            let entry = verify_shard_attachment(
                router_canister,
                shard_id,
                args.logical_graph_name.as_deref(),
            )
            .unwrap_or_else(|e| panic!("{e}"));
            Some(FederationRouting {
                router_canister,
                shard_id,
                index_canister: entry.index_canister,
                vector_canister: None,
                text_targets: Default::default(),
            })
        }
        (None, None, None) => None,
        (None, None, Some(_)) => {
            ic_cdk::trap("GraphInitArgs: index_canister requires router_canister and shard_id")
        }
        _ => ic_cdk::trap(
            "GraphInitArgs: router_canister, shard_id, and index_canister must be set together or omitted",
        ),
    };

    let mut metadata = GraphMetadata::default();
    metadata.set_logical_graph_name(args.logical_graph_name);
    metadata.set_federation_routing(federation_routing);

    if let Err(err) = GraphStore::new().set_metadata(metadata) {
        ic_cdk::trap(err.to_string());
    }
    // Format the topology store at install, as `post_upgrade` reopens it, so its first message
    // does not pay for it.
    crate::facade::ensure_graph_initialized();
    // Before any router `GPL` plan decode (rkyv expr pools may contain `Value::Extension`).
    crate::facade::init_ic_gql_extensions();
    // Drains any maintenance the init path enqueued (normally none on a fresh graph).
    crate::facade::maintenance_timer::arm_if_needed();
}

/// Post-upgrade: a fresh Wasm instance loses process-global state, so re-install
/// the rkyv extension decode hook and re-arm the deferred-maintenance timer when
/// the stable queue still has pending reclamation (ADR 0020).
pub fn post_upgrade() {
    // Force stable-graph init at the upgrade boundary so a layout/version skew traps
    // here with an actionable message rather than lazily on the first query.
    crate::facade::ensure_graph_initialized();
    crate::facade::init_ic_gql_extensions();
    crate::facade::maintenance_timer::arm_if_needed();
}

/// Pre-upgrade: write the graph's heap-held counts back to stable memory.
pub fn pre_upgrade() {
    crate::facade::persist_graph_before_upgrade();
}

pub fn admin_stable_memory_stats() -> gleaph_graph_kernel::stable_memory::StableMemoryStats {
    crate::facade::stable_memory_stats()
}

pub(crate) fn decode_gql_param_map(params: Vec<u8>) -> Result<BTreeMap<String, Value>, String> {
    #[cfg(all(feature = "canbench", target_family = "wasm"))]
    let _scope = canbench_rs::bench_scope("gql_ic_params_blob_decode");
    decode_gql_params_blob(&params).map_err(|e| e.to_string())
}

fn wasm_index_client_holder() -> Option<IcPropertyIndexClient> {
    GraphStore::new()
        .federation_routing()
        .map(|r| IcPropertyIndexClient {
            index_principal: r.index_canister,
            shard_id: r.shard_id,
        })
}

#[cfg(target_family = "wasm")]
fn wasm_vector_index_client() -> Option<IcVectorCanisterClient> {
    GraphStore::new()
        .federation_routing()
        .and_then(|r| r.vector_canister)
        .map(|vector_principal| IcVectorCanisterClient { vector_principal })
}

async fn sync_drain_derived_index_outbox() -> Result<(), String> {
    #[cfg(target_family = "wasm")]
    {
        let Some(index) = wasm_index_client_holder() else {
            return Ok(());
        };
        let vector = wasm_vector_index_client();
        let ix = &index as &dyn PropertyIndexLookup;
        let vx = vector.as_ref().map(|c| c as &dyn VectorCanisterLookup);
        match drain_outbox_once(ix, vx).await {
            Ok(()) => Ok(()),
            Err(PlanQueryError::IndexFlushDeferred { .. }) => Ok(()),
            Err(other) => Err(other.to_string()),
        }
    }
    #[cfg(not(target_family = "wasm"))]
    {
        Ok(())
    }
}

fn ensure_execution_mode(
    args_mode: GqlExecutionMode,
    expected: GqlExecutionMode,
    entrypoint: &str,
) -> Result<(), String> {
    if args_mode != expected {
        return Err(format!(
            "{entrypoint} requires {expected:?} mode (got {args_mode:?})"
        ));
    }
    Ok(())
}

fn ensure_ordered_batch_instruction_budget(
    operation_count: usize,
    entrypoint: &str,
) -> Result<(), String> {
    gleaph_instruction_budget::preflight_operation_count(
        operation_count,
        gleaph_graph_kernel::GRAPH_BATCH_INSTRUCTION_ESTIMATE_PER_OPERATION,
        gleaph_graph_kernel::MAX_DYNAMIC_UPDATE_INSTRUCTIONS,
    )
    .map_err(|_| format!("{entrypoint} exceeds the dynamic instruction budget estimate"))
}

fn ordered_edge_hot_forward_vertex_count(
    items: &[gleaph_graph_kernel::plan_exec::OrderedEdgeBatchGraphItemV1],
) -> Result<usize, String> {
    let mut source_counts = BTreeMap::<u32, u32>::new();
    for item in items {
        let count = source_counts
            .entry(item.source_local_vertex_id.raw())
            .or_default();
        *count = count
            .checked_add(1)
            .ok_or_else(|| "ordered edge source count overflows u32".to_string())?;
    }
    Ok(source_counts
        .values()
        .filter(|&&count| {
            count >= gleaph_graph_kernel::federation::HOT_FORWARD_EDGE_INSERT_THRESHOLD
        })
        .count())
}

fn ordered_mixed_hot_forward_vertex_count(
    operations: &[OrderedMixedGraphOperationV1],
    allocation_start: u32,
) -> Result<usize, String> {
    // Resolve NewVertexOrdinal against the append frontier that the production allocator will use.
    // This keeps the count exact even when an Existing endpoint names the same local id as a new
    // ordinal would receive (a malformed request will still fail later at edge validation).
    let mut source_counts = BTreeMap::<(u8, u32), u32>::new();
    for operation in operations {
        let OrderedMixedGraphOperationV1::Edge(item) = operation else {
            continue;
        };
        let source_id = match item.source {
            gleaph_graph_kernel::plan_exec::OrderedMixedGraphEndpointV1::Existing(vertex_id) => {
                vertex_id
            }
            gleaph_graph_kernel::plan_exec::OrderedMixedGraphEndpointV1::NewVertexOrdinal(
                ordinal,
            ) => allocation_start
                .checked_add(ordinal)
                .map(LocalVertexId::new)
                .ok_or_else(|| "ordered mixed allocated vertex id overflows u32".to_string())?,
        };
        let count = source_counts.entry((0, source_id.raw())).or_default();
        *count = count
            .checked_add(1)
            .ok_or_else(|| "ordered mixed source count overflows u32".to_string())?;
    }
    Ok(source_counts
        .values()
        .filter(|&&count| {
            count >= gleaph_graph_kernel::federation::HOT_FORWARD_EDGE_INSERT_THRESHOLD
        })
        .count())
}

/// Conservative budget for the synchronous derived-index drain that follows
/// a successful batch. Observed cost is ~1.5K instructions; this reserve is
/// deliberately large to absorb spikes under index pressure.
const BATCH_DRAIN_BUDGET_ESTIMATE: u64 = 500_000_000;

/// Conservative next-operation cost used by the plan-batch cutoff before any
/// operation in the batch has been measured.
const MIN_OP_INSTRUCTION_ESTIMATE: u64 = 50_000_000;

/// The most edges a `Resumable` batch writes at once: 64 together cost as little each as 1,024
/// do.
const EDGE_PORTION: NonZeroUsize = NonZeroUsize::new(64).unwrap();

fn ensure_execute_plan_result_payload(
    result: &ExecutePlanResult,
    entrypoint: &str,
) -> Result<(), String> {
    let encoded =
        Encode!(result).map_err(|error| format!("{entrypoint} response encode failed: {error}"))?;
    if encoded.len() > gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES {
        return Err(format!(
            "{entrypoint} response exceeds the safe payload limit of {} bytes",
            gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES
        ));
    }
    Ok(())
}

/// Call-context instruction counter for the current ingress; host builds return 0.
fn current_instruction_counter() -> u64 {
    gleaph_instruction_budget::call_context_instruction_counter()
}

/// Instruction counter for the current message only.
///
/// `get_mutation_journal_entries` is invoked by the Router over the replicated (update)
/// path. Using the call-context counter would count the Router's earlier work against this
/// read's local budget and cause premature cutoff; the per-message counter measures only the
/// journal lookup itself.
fn message_instruction_counter() -> u64 {
    gleaph_instruction_budget::instruction_counter()
}

/// The execution shape of one `execute_plan_*` entry point.
///
/// The former `execute_plan_impl` arguments (`drain_outbox_after`, `check_journal`,
/// `write_incomplete_journal`, `write_complete_journal`) were four booleans with one legal
/// combination per endpoint. Naming the endpoint's shape keeps the journal policy and the outbox
/// drain in one place instead of repeating the same tuple at every call site.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExecutionProfile {
    /// Read-only: replay lookup, no journal writes, no synchronous outbox drain.
    Query,
    /// Single update: replay lookup, completed record, synchronous outbox drain.
    Update,
    /// Update batch: replay lookup, incomplete + completed records, no drain (the batch caller owns it).
    BatchUpdate,
    /// Bulk load: no journal, no drain; the bulk receipt is the idempotency record.
    BulkUpdate,
}

impl ExecutionProfile {
    const fn journal_mode(self) -> crate::gql_run::JournalMode {
        use crate::gql_run::JournalMode;
        match self {
            Self::Query => JournalMode::CheckOnly,
            Self::Update => JournalMode::CompleteOnly,
            Self::BatchUpdate => JournalMode::CompleteAndIncomplete,
            Self::BulkUpdate => JournalMode::Disabled,
        }
    }

    const fn drains_outbox_after(self) -> bool {
        matches!(self, Self::Update)
    }
}

pub async fn execute_plan_query(args: ExecutePlanArgs) -> Result<ExecutePlanResult, String> {
    ensure_execution_mode(args.mode, GqlExecutionMode::Query, "execute_plan_query")?;
    let result = execute_plan_impl(args, ExecutionProfile::Query).await?.0;
    ensure_execute_plan_result_payload(&result, "execute_plan_query")?;
    Ok(result)
}

pub async fn execute_plan_update(args: ExecutePlanArgs) -> Result<ExecutePlanResult, String> {
    ensure_execution_mode(args.mode, GqlExecutionMode::Update, "execute_plan_update")?;
    // Router-sourced TEXT catalog install: kept alive for the whole operation so DML text
    // derivation can enqueue document mutations (plan 0297).
    let _text_catalog =
        crate::index::text_catalog_context::enter_from_router(&GraphStore::new()).await;
    let result = execute_plan_impl(args, ExecutionProfile::Update).await?.0;
    ensure_execute_plan_result_payload(&result, "execute_plan_update")?;
    Ok(result)
}

/// Router → graph: journal-first ordered edge batch execution boundary (ADR 0049).
///
/// `Atomic` mode commits the whole request as one journal entry (atomic-insert contract).
/// `Resumable` mode (ADR 0060) executes the largest budget-fitting prefix through the scalar
/// owner boundary and commits that prefix as one journal entry; the receipt count is the prefix.
pub async fn execute_ordered_edge_batch(
    args: OrderedEdgeBatchGraphArgs,
) -> Result<GraphOrderedEdgeBatchResult, String> {
    // Router-sourced TEXT catalog install for the whole batch (plan 0297).
    let _text_catalog =
        crate::index::text_catalog_context::enter_from_router(&GraphStore::new()).await;
    execute_ordered_edge_batch_impl(args, message_instruction_counter).await
}

async fn execute_ordered_edge_batch_impl(
    args: OrderedEdgeBatchGraphArgs,
    instruction_source: impl FnMut() -> u64,
) -> Result<GraphOrderedEdgeBatchResult, String> {
    args.recompute_and_validate_fingerprint()?;
    let OrderedEdgeBatchGraphArgs::V1(args) = &args;
    args.request
        .validate()
        .map_err(|error| format!("ordered Graph request validation: {error}"))?;
    let OrderedEdgeBatchGraphRequest::V1(request) = &args.request;
    if args.execution_mode == OrderedBatchExecutionModeV1::Atomic {
        ensure_ordered_batch_instruction_budget(request.items.len(), "ordered edge batch")?;
    }
    #[cfg(target_family = "wasm")]
    if request.target_graph_canister != ic_cdk::api::canister_self() {
        return Err("ordered Graph request target canister does not match receiver".into());
    }
    if args.execution_mode == OrderedBatchExecutionModeV1::Resumable {
        return execute_ordered_edge_batch_resumable(args, instruction_source).await;
    }

    #[cfg(feature = "pocket-ic-e2e")]
    if crate::test_fault::begin_ordered_dispatch() {
        return Err("pocket-ic-e2e rejected a second ordered dispatch".into());
    }

    let logical_item_count = u32::try_from(request.items.len())
        .map_err(|_| "ordered Graph request item count exceeds u32".to_string())?;
    let identity = GraphMutationRequestIdentityV1::OrderedEdgeBatch {
        canonical_encoding_version: 1,
        graph_request_fingerprint: args.graph_request_fingerprint,
        logical_item_count,
    };
    let store = GraphStore::new();
    if let Some(result) = store
        .ordered_edge_batch_replay_result(args.mutation_id, &identity)
        .map_err(str::to_string)?
    {
        return Ok(result);
    }
    let hot_forward_vertex_count = ordered_edge_hot_forward_vertex_count(&request.items)?;
    crate::facade::stable::label_stats_delta::preflight_ordered_journal_record_capacity(
        &identity,
        hot_forward_vertex_count,
        None,
    )?;
    let edges = request
        .items
        .iter()
        .map(|item| {
            let mut initial_edge_properties = item
                .resolved_initial_edge_properties
                .iter()
                .map(|property| {
                    let value = Value::from_binary_bytes(&property.value).map_err(|error| {
                        format!(
                            "ordered Graph property {} value decode failed: {error}",
                            property.property_id.raw()
                        )
                    })?;
                    Ok((property.property_id, value))
                })
                .collect::<Result<Vec<_>, String>>()?;
            keep_edge_values(
                &request.resolved_properties.declared_numbers,
                item.catalog_edge_label_id,
                &mut initial_edge_properties,
            );
            Ok(BatchEdgeInput {
                source_vertex_id: item.source_local_vertex_id.into(),
                target: item.target.into(),
                catalog_label: item.catalog_edge_label_id,
                directed: item.directed,
                inline_property_bytes: item.inline_property_bytes.clone(),
                initial_edge_properties,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    let labels =
        LabelIndex::try_from(request.resolved_labels.clone()).map_err(|e| e.to_string())?;
    refuse_unconnectable_batch_edges(&store, &labels, &edges)?;
    let bound_labels = crate::edge_inline_property_schema::enter_resolved_labels(labels);
    let _catalog = crate::index::catalog_context::enter(args.indexed_property_catalog.clone());
    store
        .validate_batch_edges(&edges)
        .map_err(|error| format!("ordered Graph batch validation failed: {error}"))?;
    let result = store.execute_ordered_edge_batch(args.mutation_id, identity, &edges);
    drop(bound_labels);
    flush_ordered_batch_postings(args.mutation_id.raw())
        .await
        .map_err(|error| error.to_string())?;
    #[cfg(feature = "pocket-ic-e2e")]
    if crate::test_fault::inject_ordered_response_loss() {
        return Err("pocket-ic-e2e ordered response loss after commit".into());
    }
    Ok(result)
}

/// Flush the ordered batch's volatile property-index postings to the index canister (ADR 0060:
/// postings are chunk-scoped). The shared flush batches vertex, edge, and label postings into one
/// `posting_batch` call, message-size paging and following the index's instruction budget; a
/// failure journals the remainder for durable repair (ADR 0023), so a committed chunk never
/// loses postings. Native (non-wasm) execution has no index client and skips the flush.
async fn flush_ordered_batch_postings(mutation_id: u64) -> Result<(), PlanQueryError> {
    // The committed chunk's text ops become durable before the first await of this message.
    crate::index::text_pending::persist_pending(mutation_id);
    #[cfg(target_family = "wasm")]
    {
        // Deliver derived text rows before returning: a query issued right after the load must
        // not depend on the maintenance timer. Undelivered rows stay durable for the timer. The
        // shared helper resolves each row's index target from the routing map.
        let _ = crate::index::text_ic::drain_text_outbox_from_routing().await;
        let Some(index) = wasm_index_client_holder() else {
            return Ok(());
        };
        crate::index::pending::flush_all_pending(
            Some(&index as &dyn PropertyIndexLookup),
            Some(mutation_id),
        )
        .await
    }
    #[cfg(not(target_family = "wasm"))]
    {
        Ok(())
    }
}

/// `Resumable` ordered edge execution (ADR 0060): commit the largest budget-fitting prefix of the
/// candidate request as one atomic journal entry.
async fn execute_ordered_edge_batch_resumable(
    args: &OrderedEdgeBatchGraphArgsV1,
    instruction_source: impl FnMut() -> u64,
) -> Result<GraphOrderedEdgeBatchResult, String> {
    let OrderedEdgeBatchGraphRequest::V1(request) = &args.request;
    let store = GraphStore::new();
    if let Some(result) = store
        .ordered_edge_batch_resumable_replay_result(
            args.mutation_id,
            args.graph_request_fingerprint,
        )
        .map_err(str::to_string)?
    {
        return Ok(result);
    }
    let mut edges = Vec::with_capacity(request.items.len());
    for item in &request.items {
        let mut initial_edge_properties = item
            .resolved_initial_edge_properties
            .iter()
            .map(|property| {
                let value = Value::from_binary_bytes(&property.value).map_err(|error| {
                    format!(
                        "ordered Graph property {} value decode failed: {error}",
                        property.property_id.raw()
                    )
                })?;
                Ok((property.property_id, value))
            })
            .collect::<Result<Vec<_>, String>>()?;
        keep_edge_values(
            &request.resolved_properties.declared_numbers,
            item.catalog_edge_label_id,
            &mut initial_edge_properties,
        );
        edges.push(BatchEdgeInput {
            source_vertex_id: item.source_local_vertex_id.into(),
            target: item.target.into(),
            catalog_label: item.catalog_edge_label_id,
            directed: item.directed,
            inline_property_bytes: item.inline_property_bytes.clone(),
            initial_edge_properties,
        });
    }
    // The whole candidate is checked before its first edge is written: a refused edge refuses
    // this chunk, and chunks committed by earlier messages stay (Resumable is not atomic).
    let labels =
        LabelIndex::try_from(request.resolved_labels.clone()).map_err(|e| e.to_string())?;
    refuse_unconnectable_batch_edges(&store, &labels, &edges)?;
    let bound_labels = crate::edge_inline_property_schema::enter_resolved_labels(labels);
    let _catalog = crate::index::catalog_context::enter(args.indexed_property_catalog.clone());
    store
        .validate_batch_edges(&edges)
        .map_err(|error| format!("ordered Graph batch validation failed: {error}"))?;
    let committed = resumable_prefix_len(
        request.items.len(),
        EDGE_PORTION,
        instruction_source,
        |portion| store.execute_ordered_edges(&edges[portion], args.mutation_id),
    );
    drop(bound_labels);
    let logical_item_count = u32::try_from(committed)
        .map_err(|_| "resumable ordered edge committed count exceeds u32".to_string())?;
    let identity = GraphMutationRequestIdentityV1::OrderedEdgeBatch {
        canonical_encoding_version: 1,
        graph_request_fingerprint: args.graph_request_fingerprint,
        logical_item_count,
    };
    let result =
        store.commit_ordered_edge_batch_receipt(args.mutation_id, identity, &edges[..committed]);
    flush_ordered_batch_postings(args.mutation_id.raw())
        .await
        .map_err(|error| error.to_string())?;
    Ok(result)
}

/// Router → Graph: journal-first ordered vertex bulk placement (ADR 0049).
///
/// `Atomic` mode commits the whole request as one journal entry (atomic-insert contract).
/// `Resumable` mode (ADR 0060) executes the largest budget-fitting prefix and commits that prefix
/// as one journal entry; the receipt counts are the committed prefix, which is the chunk.
pub async fn execute_ordered_vertex_batch(
    args: OrderedVertexBatchGraphArgs,
) -> Result<GraphOrderedVertexBatchResult, String> {
    execute_ordered_vertex_batch_impl(args, message_instruction_counter).await
}

async fn execute_ordered_vertex_batch_impl(
    args: OrderedVertexBatchGraphArgs,
    instruction_source: impl FnMut() -> u64,
) -> Result<GraphOrderedVertexBatchResult, String> {
    args.recompute_and_validate_fingerprint()?;

    // Router-sourced TEXT catalog install for the whole batch (plan 0297).
    let _text_catalog =
        crate::index::text_catalog_context::enter_from_router(&GraphStore::new()).await;
    let OrderedVertexBatchGraphArgs::V1(args) = &args;
    args.request
        .validate()
        .map_err(|error| format!("ordered vertex Graph request validation: {error}"))?;
    let OrderedVertexBatchGraphRequest::V1(request) = &args.request;
    if args.execution_mode == OrderedBatchExecutionModeV1::Atomic {
        ensure_ordered_batch_instruction_budget(request.items.len(), "ordered vertex batch")?;
    }
    #[cfg(target_family = "wasm")]
    if request.target_graph_canister != ic_cdk::api::canister_self() {
        return Err("ordered vertex Graph request target canister does not match receiver".into());
    }
    if args.execution_mode == OrderedBatchExecutionModeV1::Resumable {
        return execute_ordered_vertex_batch_resumable(args, instruction_source).await;
    }

    #[cfg(feature = "pocket-ic-e2e")]
    if crate::test_fault::begin_ordered_dispatch() {
        return Err("pocket-ic-e2e rejected a second ordered dispatch".into());
    }

    let logical_item_count = u32::try_from(request.items.len())
        .map_err(|_| "ordered vertex Graph request item count exceeds u32".to_string())?;
    let identity = GraphMutationRequestIdentityV1::OrderedVertexBatch {
        canonical_encoding_version: 1,
        graph_request_fingerprint: args.graph_request_fingerprint,
        logical_item_count,
    };
    let store = GraphStore::new();
    if let Some(result) = store
        .ordered_vertex_batch_replay_result(args.mutation_id, &identity)
        .map_err(str::to_string)?
    {
        return Ok(result);
    }
    crate::facade::stable::label_stats_delta::preflight_ordered_journal_record_capacity(
        &identity,
        request.items.len(),
        Some(request.items.len()),
    )?;

    let _catalog = crate::index::catalog_context::enter(args.indexed_property_catalog.clone());
    let vertices = request
        .items
        .iter()
        .map(|item| {
            let labels: Vec<gleaph_graph_kernel::entry::VertexLabelId> = item
                .resolved_vertex_labels
                .iter()
                .copied()
                .map(gleaph_graph_kernel::entry::VertexLabelId::from_raw)
                .collect();
            let mut properties = item
                .resolved_initial_properties
                .iter()
                .map(|property| {
                    let value = Value::from_binary_bytes(&property.value).map_err(|error| {
                        format!(
                            "ordered vertex property {} value decode failed: {error}",
                            property.property_id.raw()
                        )
                    })?;
                    Ok((property.property_id, value))
                })
                .collect::<Result<Vec<_>, String>>()?;
            keep_vertex_values(
                &request.resolved_properties.declared_numbers,
                &labels,
                &mut properties,
            );
            Ok((labels, properties))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let vertex_labels: Vec<Vec<gleaph_graph_kernel::entry::VertexLabelId>> =
        vertices.iter().map(|(labels, _)| labels.clone()).collect();
    let ids = insert_vertices_with(&store, vertices, args.mutation_id)
        .map_err(|error| error.to_string())?;
    let label_stats_delta = crate::facade::batch_write::vertex_label_stats_delta(&vertex_labels);
    let (emitted_delta_first_seq, emitted_delta_last_seq) =
        store.commit_ordered_label_stats_delta(args.mutation_id, label_stats_delta);
    let mut hot_forward_vertices: Vec<LocalVertexId> =
        ids.iter().copied().map(Into::into).collect();
    hot_forward_vertices.sort_unstable();
    let allocated_vertex_ids: Vec<LocalVertexId> = ids.iter().copied().map(Into::into).collect();
    store.commit_record_completed_ordered_vertex_batch_journal(
        crate::facade::JournalDelta {
            mutation_id: args.mutation_id,
            row_count: ids.len() as u64,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices: hot_forward_vertices.clone(),
        },
        identity,
        allocated_vertex_ids.clone(),
    );
    flush_ordered_batch_postings(args.mutation_id.raw())
        .await
        .map_err(|error| error.to_string())?;
    #[cfg(feature = "pocket-ic-e2e")]
    if crate::test_fault::inject_ordered_response_loss() {
        return Err("pocket-ic-e2e ordered response loss after commit".into());
    }
    Ok(GraphOrderedVertexBatchResult::V1(
        GraphOrderedVertexBatchResultV1::Completed(
            gleaph_graph_kernel::plan_exec::GraphOrderedVertexBatchReceiptV1 {
                logical_vertex_count: ids.len() as u64,
                emitted_delta_first_seq,
                emitted_delta_last_seq,
                hot_forward_vertices: hot_forward_vertices.into(),
                allocated_vertex_ids: allocated_vertex_ids.into(),
            },
        ),
    ))
}

/// Refuses an edge batch with an edge its graph type does not let connect its ends.
fn refuse_unconnectable_batch_edges(
    store: &GraphStore,
    table: &LabelIndex,
    edges: &[BatchEdgeInput],
) -> Result<(), String> {
    use crate::facade::BatchEdgeTarget;
    // A remote end's labels are on its own shard, so a label that constrains its endpoints
    // (ADR 0147) cannot be checked here, and does not yet join two shards.
    for edge in edges {
        if let BatchEdgeTarget::Remote(_) = edge.target
            && let Some(entry) = edge.catalog_label.and_then(|id| table.edge(id))
            && !entry.endpoints.is_empty()
        {
            return Err(format!(
                "edge label `{}` constrains its endpoints, so it cannot join vertices of two shards yet",
                entry.name
            ));
        }
    }
    crate::facade::batch_write::refuse_unconnectable_edges(
        table,
        edges.iter().filter_map(|edge| match edge.target {
            BatchEdgeTarget::Local(target) => {
                Some((edge.catalog_label, edge.source_vertex_id, target))
            }
            BatchEdgeTarget::Remote(_) => None,
        }),
        |vertex| store.vertex_labels(vertex),
    )
}

/// Execute the largest budget-fitting prefix of a candidate ordered batch and return the
/// committed prefix length (ADR 0060 `Resumable` mode).
///
/// `instruction_source` reads the current per-message instruction count; `perform(portion)`
/// executes the pre-validated items of a range and must be infallible — an unexpected failure traps
/// so the IC rolls back the whole message instead of exposing a partially committed prefix.
///
/// The first portion is one item. Later ones double up to `most` items while two such portions
/// still cost no more than an unmeasured operation is taken to, and halve when one costs more:
/// items share the work of writing them, and what is checked before a portion covers it.
pub(crate) fn resumable_prefix_len(
    item_count: usize,
    most: NonZeroUsize,
    mut instruction_source: impl FnMut() -> u64,
    mut perform: impl FnMut(Range<usize>),
) -> usize {
    let mut tracker = gleaph_instruction_budget::OpCostTracker::new(MIN_OP_INSTRUCTION_ESTIMATE);
    let mut portion = 1usize;
    let mut committed = 0usize;
    while committed < item_count {
        let before = instruction_source();
        if gleaph_instruction_budget::should_cutoff(
            gleaph_graph_kernel::MAX_UPDATE_CALL_INSTRUCTIONS,
            before,
            tracker.next_op_estimate(),
            gleaph_graph_kernel::GRAPH_BATCH_FINAL_BOOKKEEPING_INSTRUCTION_HEADROOM,
            0,
        ) {
            break;
        }
        let end = committed.saturating_add(portion).min(item_count);
        perform(committed..end);
        committed = end;
        let cost = instruction_source().saturating_sub(before);
        tracker.observe(cost);
        if cost > MIN_OP_INSTRUCTION_ESTIMATE {
            portion = (portion / 2).max(1);
        } else if cost <= MIN_OP_INSTRUCTION_ESTIMATE / 2 {
            portion = portion.saturating_mul(2).min(most.get());
        }
    }
    committed
}

/// `Resumable` ordered vertex execution (ADR 0060): commit the largest budget-fitting prefix of
/// the candidate request as one atomic journal entry and return its receipt.
async fn execute_ordered_vertex_batch_resumable(
    args: &OrderedVertexBatchGraphArgsV1,
    instruction_source: impl FnMut() -> u64,
) -> Result<GraphOrderedVertexBatchResult, String> {
    let OrderedVertexBatchGraphRequest::V1(request) = &args.request;
    let store = GraphStore::new();
    if let Some(result) = store
        .ordered_vertex_batch_resumable_replay_result(
            args.mutation_id,
            args.graph_request_fingerprint,
        )
        .map_err(str::to_string)?
    {
        return Ok(result);
    }
    // Decode and validate every item before the first canonical write so a validation failure
    // can never expose a partially committed prefix as a recoverable error.
    let mut decoded = Vec::with_capacity(request.items.len());
    for item in &request.items {
        let labels: Vec<gleaph_graph_kernel::entry::VertexLabelId> = item
            .resolved_vertex_labels
            .iter()
            .copied()
            .map(gleaph_graph_kernel::entry::VertexLabelId::from_raw)
            .collect();
        let mut properties = item
            .resolved_initial_properties
            .iter()
            .map(|property| {
                let value = Value::from_binary_bytes(&property.value).map_err(|error| {
                    format!(
                        "ordered vertex property {} value decode failed: {error}",
                        property.property_id.raw()
                    )
                })?;
                Ok((property.property_id, value))
            })
            .collect::<Result<Vec<_>, String>>()?;
        keep_vertex_values(
            &request.resolved_properties.declared_numbers,
            &labels,
            &mut properties,
        );
        decoded.push((labels, properties));
    }
    validate_vertex_insert_items(&decoded)
        .map_err(|error| format!("ordered vertex Graph request validation: {error}"))?;
    let _catalog = crate::index::catalog_context::enter(args.indexed_property_catalog.clone());
    let mut ids: Vec<u32> = Vec::with_capacity(decoded.len());
    let committed = resumable_prefix_len(
        request.items.len(),
        NonZeroUsize::MIN,
        instruction_source,
        |portion| {
            let allocated =
                insert_vertices_with(&store, decoded[portion].to_vec(), args.mutation_id)
                    .unwrap_or_else(|error| {
                        panic!("resumable ordered vertex insert failed after preflight: {error}")
                    });
            ids.extend(allocated.into_iter().map(u32::from));
        },
    );
    let committed_labels: Vec<Vec<gleaph_graph_kernel::entry::VertexLabelId>> = decoded
        .iter()
        .take(committed)
        .map(|(labels, _)| labels.clone())
        .collect();
    let label_stats_delta = crate::facade::batch_write::vertex_label_stats_delta(&committed_labels);
    let (emitted_delta_first_seq, emitted_delta_last_seq) =
        store.commit_ordered_label_stats_delta(args.mutation_id, label_stats_delta);
    let logical_item_count = u32::try_from(committed)
        .map_err(|_| "resumable ordered vertex committed count exceeds u32".to_string())?;
    let identity = GraphMutationRequestIdentityV1::OrderedVertexBatch {
        canonical_encoding_version: 1,
        graph_request_fingerprint: args.graph_request_fingerprint,
        logical_item_count,
    };
    let mut hot_forward_vertices: Vec<LocalVertexId> =
        ids.iter().copied().map(Into::into).collect();
    hot_forward_vertices.sort_unstable();
    store.commit_record_completed_ordered_vertex_batch_journal(
        crate::facade::JournalDelta {
            mutation_id: args.mutation_id,
            row_count: committed as u64,
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            hot_forward_vertices: hot_forward_vertices.clone(),
        },
        identity,
        ids.iter().copied().map(Into::into).collect(),
    );
    flush_ordered_batch_postings(args.mutation_id.raw())
        .await
        .map_err(|error| error.to_string())?;
    Ok(GraphOrderedVertexBatchResult::V1(
        GraphOrderedVertexBatchResultV1::Completed(
            gleaph_graph_kernel::plan_exec::GraphOrderedVertexBatchReceiptV1 {
                logical_vertex_count: committed as u64,
                emitted_delta_first_seq,
                emitted_delta_last_seq,
                hot_forward_vertices: hot_forward_vertices.into(),
                allocated_vertex_ids: ids.into_iter().map(Into::into).collect(),
            },
        ),
    ))
}

/// Router → Graph: journal-first mixed vertex/edge execution (ADR 0049).
///
/// The vertex phase is allocated in request-local ordinal order. The phase planner then
/// resolves new endpoints and the existing ordered edge writer performs the edge phase.
/// Any failure after vertex allocation is an invariant violation and traps so a Graph update
/// cannot expose stranded vertices as an ordinary recoverable error.
pub async fn execute_ordered_mixed_batch(
    args: OrderedMixedBatchGraphArgs,
) -> Result<GraphOrderedMixedBatchResult, String> {
    args.recompute_and_validate_fingerprint()?;
    // Router-sourced TEXT catalog install for the whole batch (plan 0297).
    let _text_catalog =
        crate::index::text_catalog_context::enter_from_router(&GraphStore::new()).await;
    let OrderedMixedBatchGraphArgs::V1(args) = &args;
    args.request
        .validate()
        .map_err(|error| format!("ordered mixed Graph request validation: {error}"))?;
    if args.execution_mode == OrderedBatchExecutionModeV1::Resumable {
        return Err("ordered mixed Graph batch does not support resumable execution".into());
    }

    #[cfg(feature = "pocket-ic-e2e")]
    if crate::test_fault::begin_ordered_dispatch() {
        return Err("pocket-ic-e2e rejected a second ordered dispatch".into());
    }
    let OrderedMixedBatchGraphRequest::V1(request) = &args.request;
    ensure_ordered_batch_instruction_budget(request.operations.len(), "ordered mixed batch")?;
    #[cfg(target_family = "wasm")]
    if request.target_graph_canister != ic_cdk::api::canister_self() {
        return Err("ordered mixed Graph request target canister does not match receiver".into());
    }

    let logical_operation_count = u32::try_from(request.operations.len())
        .map_err(|_| "ordered mixed Graph operation count exceeds u32".to_string())?;
    let logical_vertex_count = request
        .operations
        .iter()
        .filter(|operation| matches!(operation, OrderedMixedGraphOperationV1::Vertex(_)))
        .count() as u32;
    let logical_edge_count = logical_operation_count - logical_vertex_count;
    let identity = GraphMutationRequestIdentityV1::OrderedMixedBatch {
        canonical_encoding_version: 1,
        graph_request_fingerprint: args.graph_request_fingerprint,
        logical_operation_count,
        logical_vertex_count,
        logical_edge_count,
    };
    let store = GraphStore::new();
    if let Some(result) = store
        .ordered_mixed_batch_replay_result(args.mutation_id, &identity)
        .map_err(str::to_string)?
    {
        return Ok(result);
    }
    let allocation_start = store.vertex_count();
    let hot_forward_vertex_count =
        ordered_mixed_hot_forward_vertex_count(&request.operations, allocation_start)?;
    crate::facade::stable::label_stats_delta::preflight_ordered_journal_record_capacity(
        &identity,
        hot_forward_vertex_count,
        Some(logical_vertex_count as usize),
    )?;

    // Decode every fallible property value before the first canonical vertex write.
    let mut vertices = Vec::new();
    let mut edge_properties = Vec::new();
    for operation in &request.operations {
        match operation {
            OrderedMixedGraphOperationV1::Vertex(item) => {
                let mut properties = item
                    .resolved_initial_properties
                    .iter()
                    .map(|property| {
                        let value = Value::from_binary_bytes(&property.value).map_err(|error| {
                            format!(
                                "ordered mixed vertex property {} value decode failed: {error}",
                                property.property_id.raw()
                            )
                        })?;
                        Ok((
                            gleaph_graph_kernel::entry::PropertyId::from_raw(
                                property.property_id.raw(),
                            ),
                            value,
                        ))
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                let labels: Vec<gleaph_graph_kernel::entry::VertexLabelId> = item
                    .resolved_vertex_labels
                    .iter()
                    .copied()
                    .map(gleaph_graph_kernel::entry::VertexLabelId::from_raw)
                    .collect();
                keep_vertex_values(
                    &request.resolved_properties.declared_numbers,
                    &labels,
                    &mut properties,
                );
                vertices.push((labels, properties));
            }
            OrderedMixedGraphOperationV1::Edge(item) => {
                let mut properties = item
                    .resolved_initial_edge_properties
                    .iter()
                    .map(|property| {
                        let value = Value::from_binary_bytes(&property.value).map_err(|error| {
                            format!(
                                "ordered mixed edge property {} value decode failed: {error}",
                                property.property_id.raw()
                            )
                        })?;
                        Ok((
                            gleaph_graph_kernel::entry::PropertyId::from_raw(
                                property.property_id.raw(),
                            ),
                            value,
                        ))
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                keep_edge_values(
                    &request.resolved_properties.declared_numbers,
                    item.catalog_edge_label_id,
                    &mut properties,
                );
                edge_properties.push(properties);
            }
        }
    }

    let vertex_labels: Vec<Vec<gleaph_graph_kernel::entry::VertexLabelId>> =
        vertices.iter().map(|(labels, _)| labels.clone()).collect();
    // A new vertex's labels are the ones it is about to be written with.
    let edge_labels =
        LabelIndex::try_from(request.resolved_labels.clone()).map_err(|e| e.to_string())?;
    crate::facade::batch_write::refuse_unconnectable_edges(
        &edge_labels,
        request
            .operations
            .iter()
            .filter_map(|operation| match operation {
                OrderedMixedGraphOperationV1::Edge(item) => {
                    Some((item.catalog_edge_label_id, item.source, item.target))
                }
                OrderedMixedGraphOperationV1::Vertex(_) => None,
            }),
        |end| match end {
            gleaph_graph_kernel::plan_exec::OrderedMixedGraphEndpointV1::Existing(vertex) => {
                store.vertex_labels(vertex.into())
            }
            gleaph_graph_kernel::plan_exec::OrderedMixedGraphEndpointV1::NewVertexOrdinal(
                ordinal,
            ) => usize::try_from(ordinal)
                .ok()
                .and_then(|ordinal| vertex_labels.get(ordinal))
                .cloned()
                .unwrap_or_default(),
        },
    )?;
    let vertex_label_stats_delta =
        crate::facade::batch_write::vertex_label_stats_delta(&vertex_labels);
    let _catalog = crate::index::catalog_context::enter(args.indexed_property_catalog.clone());
    let allocated_vertex_ids = insert_vertices_with(&store, vertices, args.mutation_id)
        .unwrap_or_else(|error| {
            panic!("ordered mixed vertex phase failed after preflight: {error}")
        });
    let allocated_local_ids: Vec<LocalVertexId> = allocated_vertex_ids
        .iter()
        .copied()
        .map(Into::into)
        .collect();
    let phases = args
        .request
        .plan_phases(&allocated_local_ids)
        .unwrap_or_else(|error| {
            panic!("ordered mixed phase planning failed after vertex write: {error}")
        });
    let OrderedEdgeBatchGraphRequest::V1(edge_request) = phases.edge_request;
    let edges = edge_request
        .items
        .into_iter()
        .zip(edge_properties)
        .map(|(item, initial_edge_properties)| BatchEdgeInput {
            source_vertex_id: item.source_local_vertex_id.into(),
            target: item.target.into(),
            catalog_label: item.catalog_edge_label_id,
            directed: item.directed,
            inline_property_bytes: item.inline_property_bytes,
            initial_edge_properties,
        })
        .collect::<Vec<_>>();
    let bound_labels = crate::edge_inline_property_schema::enter_resolved_labels(edge_labels);
    let result = store
        .execute_ordered_edge_phase_for_mixed(
            args.mutation_id,
            identity,
            &edges,
            vertex_label_stats_delta,
            u64::from(logical_vertex_count),
            u64::from(logical_operation_count),
            allocated_local_ids,
        )
        .unwrap_or_else(|error| {
            panic!("ordered mixed edge phase failed after vertex write: {error}")
        });
    drop(bound_labels);
    #[cfg(test)]
    let result = {
        let mut result = result;
        TEST_CORRUPT_ORDERED_MIXED_RESULT_AFTER_COMMIT.with(|enabled| {
            if enabled.get() {
                let GraphOrderedMixedBatchResult::V1(
                    gleaph_graph_kernel::plan_exec::GraphOrderedMixedBatchResultV1::Completed(
                        receipt,
                    ),
                ) = &mut result
                else {
                    panic!("test expected a completed ordered mixed result");
                };
                receipt.logical_operation_count = receipt
                    .logical_operation_count
                    .checked_add(1)
                    .expect("test ordered mixed operation count must be incrementable");
            }
        });
        result
    };
    result.validate().unwrap_or_else(|error| {
        panic!("ordered mixed result validation failed after journal commit: {error}")
    });
    flush_ordered_batch_postings(args.mutation_id.raw())
        .await
        .map_err(|error| error.to_string())?;
    #[cfg(feature = "pocket-ic-e2e")]
    if crate::test_fault::inject_ordered_response_loss() {
        return Err("pocket-ic-e2e ordered response loss after commit".into());
    }
    Ok(result)
}

pub async fn execute_plan_update_batch(
    args: ExecutePlanBatchArgs,
) -> Result<ExecutePlanBatchResult, String> {
    execute_plan_batch(args, "execute_plan_update_batch").await
}

/// One batch execution's instruction summary, as the `batch-instr-log` seam reports it.
///
/// Eight scalars, five of them counters - the seam takes them as a value so the enabled and disabled variants cannot drift apart, and so
/// a call site cannot pass `max_instr` where `min_instr` belongs. Its fields are read only by the wasm logging variant, so the struct
/// is dead on a native build that still calls the seam.
#[cfg_attr(
    not(all(feature = "batch-instr-log", target_family = "wasm")),
    expect(dead_code, reason = "only the wasm logging variant reads the fields")
)]
struct BatchSummary<'a> {
    entrypoint: &'a str,
    mode: ExecutePlanBatchMode,
    ops_executed: usize,
    total_instr: u64,
    max_instr: u64,
    min_instr: u64,
    errors: usize,
    next_index: Option<u32>,
}

#[cfg(feature = "batch-instr-log")]
const BATCH_INSTR_OP_THRESHOLD: u64 = 500_000_000;

#[cfg(all(feature = "batch-instr-log", target_family = "wasm"))]
fn log_batch_op(
    entrypoint: &str,
    mode: ExecutePlanBatchMode,
    index: usize,
    cost: u64,
    result: &Result<ExecutePlanResult, String>,
) {
    let line = format!(
        "GLEAPH_BATCH_OP entrypoint={} mode={:?} index={} cost={} result={}",
        entrypoint,
        mode,
        index,
        cost,
        if result.is_ok() { "ok" } else { "err" },
    );
    crate::instr_log::push(line);
}

#[cfg(all(feature = "batch-instr-log", not(target_family = "wasm")))]
#[inline]
fn log_batch_op(
    _entrypoint: &str,
    _mode: ExecutePlanBatchMode,
    _index: usize,
    _cost: u64,
    _result: &Result<ExecutePlanResult, String>,
) {
}

#[cfg(all(feature = "batch-instr-log", target_family = "wasm"))]
fn log_batch_summary(summary: BatchSummary<'_>) {
    let BatchSummary {
        entrypoint,
        mode,
        ops_executed,
        total_instr,
        max_instr,
        min_instr,
        errors,
        next_index,
    } = summary;
    let line = format!(
        "GLEAPH_BATCH_SUMMARY entrypoint={} mode={:?} ops={} total={} max={} min={} errors={} next_index={:?}",
        entrypoint, mode, ops_executed, total_instr, max_instr, min_instr, errors, next_index,
    );
    crate::instr_log::push(line);
}

#[cfg(all(feature = "batch-instr-log", not(target_family = "wasm")))]
#[inline]
fn log_batch_summary(_summary: BatchSummary<'_>) {}

#[cfg(all(feature = "batch-instr-log", target_family = "wasm"))]
fn log_batch_phase(entrypoint: &str, phase: &str, cost: u64) {
    let line = format!(
        "GLEAPH_BATCH_PHASE entrypoint={} phase={} cost={}",
        entrypoint, phase, cost
    );
    crate::instr_log::push(line);
}

#[cfg(all(feature = "batch-instr-log", not(target_family = "wasm")))]
#[inline]
#[allow(
    dead_code,
    reason = "one of a cfg-paired seam: this variant exists so callers compile unchanged in every feature/target combination"
)]
fn log_batch_phase(_entrypoint: &str, _phase: &str, _cost: u64) {}

#[cfg(not(feature = "batch-instr-log"))]
#[inline]
#[expect(
    dead_code,
    reason = "one of a cfg-paired seam: this variant exists so callers compile unchanged in every feature/target combination"
)]
fn log_batch_op(
    _entrypoint: &str,
    _mode: ExecutePlanBatchMode,
    _index: usize,
    _cost: u64,
    _result: &Result<ExecutePlanResult, String>,
) {
}

#[cfg(not(feature = "batch-instr-log"))]
#[inline]
#[allow(
    dead_code,
    reason = "one of a cfg-paired seam: this variant exists so callers compile unchanged in every feature/target combination"
)]
fn log_batch_summary(_summary: BatchSummary<'_>) {}

#[cfg(not(feature = "batch-instr-log"))]
#[inline]
#[allow(
    dead_code,
    reason = "one of a cfg-paired seam: this variant exists so callers compile unchanged in every feature/target combination"
)]
fn log_batch_phase(_entrypoint: &str, _phase: &str, _cost: u64) {}

async fn execute_plan_batch(
    args: ExecutePlanBatchArgs,
    entrypoint: &str,
) -> Result<ExecutePlanBatchResult, String> {
    // Router-sourced TEXT catalog install for the whole batch (plan 0297).
    let _text_catalog =
        crate::index::text_catalog_context::enter_from_router(&GraphStore::new()).await;
    if args.operations.is_empty() {
        return Err(format!("{entrypoint} requires at least one operation"));
    }
    let request_bytes =
        Encode!(&args).map_err(|err| format!("{entrypoint} request encode failed: {err}"))?;
    if request_bytes.len() > gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES {
        return Err(format!(
            "{entrypoint} request exceeds the safe payload limit of {}",
            gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES
        ));
    }
    let mode = args.mode;
    execute_plan_batch_internal(args.operations, mode, entrypoint).await
}

async fn execute_plan_batch_internal(
    operations: Vec<ExecutePlanArgs>,
    mode: ExecutePlanBatchMode,
    entrypoint: &str,
) -> Result<ExecutePlanBatchResult, String> {
    if operations.is_empty() {
        return Err(format!("{entrypoint} requires at least one operation"));
    }
    let total_ops = operations.len();
    let store = GraphStore::new();
    // Bound the whole transport request, not just operations reached after an earlier await.
    let bulk_mutation_id = detect_bulk_mutation_id(&operations);
    let run = async {
        let mut results = Vec::with_capacity(total_ops);
        let mut next_index = None;
        let mut total_instr = 0u64;
        let mut max_instr = 0u64;
        let mut min_instr = u64::MAX;
        let mut errors = 0usize;

        // The internal plan-batch path may carry one mutation id across its independently journaled
        // operations; atomic-insert and bulk-load requests use their ordered Graph handlers instead.
        let is_bulk = bulk_mutation_id.is_some();
        let mut bulk_state = if let Some(mutation_id) = bulk_mutation_id {
            if let Some(journal) = store
                .mutation_journal_entry_for_replay(
                    mutation_id,
                    &GraphMutationRequestIdentityV1::PlanExecution,
                )
                .map_err(str::to_owned)?
            {
                if journal.is_completed() {
                    return replay_plan_batch(&journal, total_ops, entrypoint);
                }
                let start = journal
                    .next_index()
                    .ok_or_else(|| format!("{entrypoint}: incomplete bulk journal has no cursor"))?
                    as usize;
                let progress = journal.bulk_progress().as_ref().ok_or_else(|| {
                    format!("{entrypoint}: incomplete bulk journal has no progress")
                })?;
                if progress.operation_count() as usize != total_ops
                    || progress.completed_count() as usize != start
                    || progress.operation_row_counts().len() != start
                    || start > total_ops
                {
                    return Err(format!(
                        "{entrypoint}: incomplete bulk journal progress does not match the request"
                    ));
                }
                Some(BulkState {
                    mutation_id,
                    start_index: start,
                    completed_count: progress.completed_count(),
                    row_count: journal.row_count(),
                    emitted_delta_first_seq: journal.emitted_delta_first_seq(),
                    emitted_delta_last_seq: journal.emitted_delta_last_seq(),
                    hot_forward_vertices: journal.hot_forward_vertices().clone(),
                    operation_row_counts: progress.operation_row_counts().to_vec(),
                })
            } else {
                Some(BulkState {
                    mutation_id,
                    start_index: 0,
                    completed_count: 0,
                    row_count: 0,
                    emitted_delta_first_seq: None,
                    emitted_delta_last_seq: None,
                    hot_forward_vertices: Vec::new(),
                    operation_row_counts: Vec::new(),
                })
            }
        } else {
            None
        };

        for (index, operation) in operations.into_iter().enumerate() {
            // Bulk op that was already completed: emit a synthetic success and continue.
            if let Some(ref mut state) = bulk_state
                && index < state.start_index
            {
                let row_count = *state.operation_row_counts.get(index).ok_or_else(|| {
                    format!(
                        "{entrypoint}: bulk journal row-count prefix is missing operation {index}"
                    )
                })?;
                results.push(Ok(ExecutePlanResult {
                    row_count,
                    rows_blob: None,
                    hot_forward_vertices: gleaph_graph_kernel::federation::LocalVertexIds::new(),
                    search_chain_receipt: None,
                    next_page: None,
                    walk_exits_blob: None,
                }));
                continue;
            }

            let before = current_instruction_counter();
            // Early cutoff: stop before starting the next operation if the
            // remaining per-message budget is unlikely to cover it plus drain and
            // final bookkeeping. The Router will re-invoke the batch with the
            // continuation cursor (next_index) inside the same ingress call.
            if mode == ExecutePlanBatchMode::Dynamic
                && gleaph_instruction_budget::should_cutoff(
                    gleaph_graph_kernel::MAX_UPDATE_CALL_INSTRUCTIONS,
                    before,
                    max_instr.max(MIN_OP_INSTRUCTION_ESTIMATE),
                    gleaph_graph_kernel::GRAPH_BATCH_FINAL_BOOKKEEPING_INSTRUCTION_HEADROOM,
                    BATCH_DRAIN_BUDGET_ESTIMATE,
                )
            {
                next_index = Some(index as u32);
                log_batch_summary(BatchSummary {
                    entrypoint,
                    mode,
                    ops_executed: index,
                    total_instr,
                    max_instr,
                    min_instr: if min_instr == u64::MAX { 0 } else { min_instr },
                    errors,
                    next_index,
                });
                break;
            }

            let profile = if is_bulk {
                ExecutionProfile::BulkUpdate
            } else {
                ExecutionProfile::BatchUpdate
            };
            let raw_result =
                match ensure_execution_mode(operation.mode, GqlExecutionMode::Update, entrypoint) {
                    Ok(()) => execute_plan_impl(operation, profile).await,
                    Err(err) => Err(err),
                };
            let after = current_instruction_counter();
            let cost = after.saturating_sub(before);
            total_instr += cost;
            max_instr = max_instr.max(cost);
            min_instr = min_instr.min(cost);
            let result_for_caller = raw_result
                .as_ref()
                .map(|(r, _first, _last)| r.clone())
                .map_err(Clone::clone);
            if raw_result.is_err() {
                errors += 1;
            }
            #[cfg(feature = "batch-instr-log")]
            if cost >= BATCH_INSTR_OP_THRESHOLD {
                log_batch_op(entrypoint, mode, index, cost, &result_for_caller);
            }

            // Aggregate bulk mutation durable state for the operations that committed.
            if let Some(ref mut state) = bulk_state {
                match raw_result {
                    Ok((exec_result, first_seq, last_seq)) => {
                        state.row_count = state.row_count.saturating_add(exec_result.row_count);
                        if let Some(seq) = first_seq {
                            extend_delta_seq_range(
                                &mut state.emitted_delta_first_seq,
                                &mut state.emitted_delta_last_seq,
                                seq,
                            );
                        }
                        if let Some(seq) = last_seq {
                            extend_delta_seq_range(
                                &mut state.emitted_delta_first_seq,
                                &mut state.emitted_delta_last_seq,
                                seq,
                            );
                        }
                        state
                            .hot_forward_vertices
                            .extend(exec_result.hot_forward_vertices.clone());
                        state.completed_count += 1;
                        state.operation_row_counts.push(exec_result.row_count);
                        results.push(Ok(exec_result));
                    }
                    Err(error) => {
                        // Partial failure: persist progress before the failed op and stop.
                        next_index = Some(index as u32);
                        results.push(Err(error));
                        break;
                    }
                }
            } else {
                results.push(result_for_caller);
            }
        }

        // Persist the durable bulk journal entry when we managed one for this batch.
        if let Some(ref state) = bulk_state {
            let store = GraphStore::new();
            store.commit_record_bulk_mutation_journal(
                crate::facade::JournalDelta {
                    mutation_id: state.mutation_id,
                    row_count: state.row_count,
                    emitted_delta_first_seq: state.emitted_delta_first_seq,
                    emitted_delta_last_seq: state.emitted_delta_last_seq,
                    hot_forward_vertices: state.hot_forward_vertices.clone(),
                },
                total_ops as u32,
                state.completed_count,
                state.operation_row_counts.clone(),
                next_index,
            );
        }

        if next_index.is_none() && bulk_state.is_none() {
            log_batch_summary(BatchSummary {
                entrypoint,
                mode,
                ops_executed: total_ops,
                total_instr,
                max_instr,
                min_instr: if min_instr == u64::MAX { 0 } else { min_instr },
                errors,
                next_index: None,
            });
        } else if next_index.is_some() && bulk_state.is_none() {
            // summary already logged at cutoff
        } else if let Some(ref state) = bulk_state {
            log_batch_summary(BatchSummary {
                entrypoint,
                mode,
                ops_executed: state.completed_count as usize,
                total_instr,
                max_instr,
                min_instr: if min_instr == u64::MAX { 0 } else { min_instr },
                errors,
                next_index,
            });
        }

        // Synchronously drain the postings emitted by the successfully executed
        // operations in this batch. If the drain cannot complete now, the entries
        // remain in the durable derived-index outbox and the maintenance timer will
        // converge the index asynchronously.
        if results.iter().all(Result::is_ok) && next_index.is_none() {
            let _drain_before = current_instruction_counter();
            if let Err(e) = sync_drain_derived_index_outbox().await {
                return Err(format!("{entrypoint}: synchronous index drain failed: {e}"));
            }
            #[cfg(all(feature = "batch-instr-log", target_family = "wasm"))]
            {
                let line = format!(
                    "GLEAPH_BATCH_DRAIN entrypoint={} cost={}",
                    entrypoint,
                    current_instruction_counter().saturating_sub(_drain_before),
                );
                crate::instr_log::push(line);
            }
        }
        let result = ExecutePlanBatchResult {
            results,
            next_index,
        };
        let response_bytes = Encode!(&result)
            .map_err(|err| format!("{entrypoint} response encode failed: {err}"))?;
        if response_bytes.len()
            > gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES
        {
            return Err(format!(
                "{entrypoint} response exceeds the safe payload limit of {}",
                gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES
            ));
        }
        Ok(result)
    };
    use std::ops::ControlFlow;
    let result = store.guard_plan_continuation(bulk_mutation_id, run).await;
    // An outer batch fence can drop a suspended scalar future before its own cleanup runs.
    crate::edge_inline_property_schema::clear_execution_resolved_labels();
    match result.map_err(str::to_owned)? {
        ControlFlow::Break(journal) => replay_plan_batch(&journal, total_ops, entrypoint),
        ControlFlow::Continue(result) => result,
    }
}

fn replay_plan_batch(
    journal: &crate::facade::stable::label_stats_delta::GraphMutationJournalEntry,
    total_ops: usize,
    entrypoint: &str,
) -> Result<ExecutePlanBatchResult, String> {
    let progress = journal
        .bulk_progress()
        .as_ref()
        .ok_or_else(|| format!("{entrypoint}: completed bulk journal has no progress"))?;
    if !journal.is_completed()
        || progress.operation_count() as usize != total_ops
        || progress.completed_count() as usize != total_ops
        || progress.operation_row_counts().len() != total_ops
    {
        return Err(format!(
            "{entrypoint}: completed bulk journal progress does not match the request"
        ));
    }
    Ok(ExecutePlanBatchResult {
        results: progress
            .operation_row_counts()
            .iter()
            .map(|&row_count| {
                Ok(ExecutePlanResult {
                    row_count,
                    rows_blob: None,
                    hot_forward_vertices: gleaph_graph_kernel::federation::LocalVertexIds::new(),
                    search_chain_receipt: None,
                    next_page: None,
                    walk_exits_blob: None,
                })
            })
            .collect(),
        next_index: None,
    })
}

/// Detects a bulk mutation: all operations must share the same `mutation_id`.
fn detect_bulk_mutation_id(operations: &[ExecutePlanArgs]) -> Option<MutationId> {
    if operations.is_empty() {
        return None;
    }
    let first = operations.first()?.mutation_id?;
    if operations.iter().all(|op| op.mutation_id == Some(first)) {
        Some(first)
    } else {
        None
    }
}

/// Aggregated durable state for a bulk mutation group managed by `execute_plan_batch`.
struct BulkState {
    mutation_id: MutationId,
    start_index: usize,
    completed_count: u32,
    row_count: u64,
    emitted_delta_first_seq: Option<ShardEventSeq>,
    emitted_delta_last_seq: Option<ShardEventSeq>,
    hot_forward_vertices: Vec<LocalVertexId>,
    operation_row_counts: Vec<u64>,
}

/// What decides whether an execution can run as a page (ADR 0158).
struct PagedRun {
    mode: GqlExecutionMode,
    shard: gleaph_graph_kernel::federation::ShardId,
    seeds: PageSeeds,
    statements: usize,
}

/// What the Router sent in place of the plan's leading pattern.
enum PageSeeds {
    /// Nothing: the shard scans its own label postings.
    None,
    /// One variable's vertices from one index walk, in index order: the page runs over them.
    IndexWalk,
    /// Anything else (edges, row-shaped seeds, several variables, a mutation target).
    Other,
}

impl PageSeeds {
    fn of(seeds: Option<&gleaph_graph_kernel::plan_exec::SeedBindingsWire>) -> Self {
        use gleaph_graph_kernel::plan_exec::SeedBindingsWire;
        match seeds {
            None => Self::None,
            Some(SeedBindingsWire::Relation(relation))
                if relation.rows.is_empty()
                    && matches!(relation.entries.as_slice(), [entry] if entry.local_edge_postings.is_empty()) =>
            {
                Self::IndexWalk
            }
            Some(_) => Self::Other,
        }
    }
}

/// Where a paged read starts its leading vertex scan: the request's cursor, read with the graph's
/// element-id key. `None` when the read is not paged.
fn page_start(
    request: Option<PageRequest>,
    run: PagedRun,
    key: &ElementIdEncodingKey,
) -> Result<Option<PageStart>, String> {
    let Some(request) = request else {
        return Ok(None);
    };
    let refusal = match run {
        PagedRun {
            mode: GqlExecutionMode::Update,
            ..
        } => Some("a paged read is a query, not a mutation"),
        PagedRun {
            seeds: PageSeeds::Other,
            ..
        } => Some(
            "the query's leading pattern is answered by more than one vertex property index walk; page a query that matches vertices by label or from one property index",
        ),
        PagedRun { statements, .. } if statements != 1 => Some("a paged read is one statement"),
        PagedRun { .. } => None,
    };
    if let Some(reason) = refusal {
        return Err(format!("{NOT_PAGEABLE_WIRE_PREFIX}{reason}"));
    }
    let Some(cursor) = request.after else {
        return Ok(Some(PageStart::First));
    };
    let position = PagePosition::decode(&cursor, key).map_err(|error| error.to_string())?;
    if position.anchor().shard_id != run.shard {
        return Err("page cursor names another shard".into());
    }
    Ok(Some(PageStart::After(ScanPosition {
        anchor: position.anchor().local_vertex_id.raw().into(),
        rows: position.rows(),
    })))
}

fn ensure_target_shard(
    target_shard_id: gleaph_graph_kernel::federation::ShardId,
) -> Result<(), String> {
    let routing = GraphStore::new()
        .federation_routing()
        .ok_or("federation routing not configured")?;
    if routing.shard_id != target_shard_id {
        return Err(format!(
            "target_shard_id {} does not match this graph shard {}",
            target_shard_id, routing.shard_id
        ));
    }
    Ok(())
}

async fn execute_plan_impl(
    args: ExecutePlanArgs,
    profile: ExecutionProfile,
) -> Result<
    (
        ExecutePlanResult,
        Option<ShardEventSeq>,
        Option<ShardEventSeq>,
    ),
    String,
> {
    let _phase_t0 = current_instruction_counter();
    let journal = profile.journal_mode();
    ensure_target_shard(args.target_shard_id)?;
    let store = GraphStore::new();
    // ADR 0023: install the router-sourced indexed catalog for this
    // operation. The guard clears it on return, so the shard never persists
    // derived index state. Held until after plan execution and posting flush.
    let _catalog_guard = args
        .indexed_properties
        .map(crate::index::catalog_context::enter);
    // The Router supplies the indexed-embedding catalog per operation, mirroring
    // `indexed_properties`. In production this is fail-closed (empty) until incarnation fencing
    // activates dispatch, so `vector_dispatch::spec_for` returns `None` and derived vector sync stays
    // inert. The guard clears it on return; the shard never persists vector index definitions.
    let _vector_catalog_guard = args
        .indexed_embeddings
        .map(crate::index::vector_catalog_context::enter);
    let pmap = decode_gql_param_map(args.params_blob)?;
    let seeds = match args.seed_bindings_blob {
        Some(blob) => Some(
            gleaph_graph_kernel::seed_wire::decode_seed_bindings(&blob)
                .map_err(|e| format!("seed_bindings decode: {e}"))?,
        ),
        None => None,
    };
    let vertex_columns = ResolvedVertexColumn::decode_all(args.vertex_columns_blob.as_deref())
        .map_err(|e| format!("vertex_columns decode: {e}"))?;
    let resolved_search = match args.resolved_search_blob {
        Some(blob) => Some(
            Decode!(&blob, ResolvedSearchWire)
                .map_err(|e| format!("resolved_search decode: {e}"))?,
        ),
        None => None,
    };
    crate::facade::init_ic_gql_extensions();
    let cached_bundle = crate::index::plan_cache::decode_plan_bundle_cached(&args.plan_blob)
        .map_err(|e| e.to_string())?;
    let bundle_requires_write = cached_bundle.requires_write_path;
    let plans: &[PhysicalPlan] = &cached_bundle.plans;
    let page_key = ElementIdEncodingKey(args.element_id_encoding_key);
    let union_arms_read = args.page.as_ref().map_or(0, |page| page.union_arms_read);
    let page = page_start(
        args.page,
        PagedRun {
            mode: args.mode,
            shard: args.target_shard_id,
            seeds: PageSeeds::of(seeds.as_ref()),
            statements: plans.len(),
        },
        &page_key,
    )?;
    let _phase_t1 = current_instruction_counter();
    let (hits, misses) = crate::index::plan_cache::take_hit_miss_counts();
    log_batch_phase(
        "execute_plan_impl",
        &format!("decode hits={hits} misses={misses}"),
        _phase_t1.saturating_sub(_phase_t0),
    );
    // ADR 0162: rows another shard's walk handed here resume mid-plan; a read from the start may
    // hand rows on only when this shard has edges to other shards' vertices, or the graph has
    // other shards whose vertices its joins meet (ADR 0166).
    let resumed = args
        .walk_resume_blob
        .as_deref()
        .map(gleaph_graph_kernel::walk_wire::decode_walk_rows)
        .transpose()?;
    let walk = match resumed {
        // ADR 0168: a write's read prefix walks with nothing written, from its start or from rows
        // another shard's walk of it handed here.
        rows if args.walk_purpose
            == Some(gleaph_graph_kernel::walk_wire::WalkPurposeV1::ReadBeforeWrite) =>
        {
            Some(crate::gql_run::WireWalk::BeforeWrite(rows))
        }
        // ADR 0170: which read-prefix rows of a vertex MERGE match here, with nothing written.
        None if args.walk_purpose
            == Some(gleaph_graph_kernel::walk_wire::WalkPurposeV1::MergeProbe) =>
        {
            Some(crate::gql_run::WireWalk::MergeProbe)
        }
        Some(_)
            if args.walk_purpose
                == Some(gleaph_graph_kernel::walk_wire::WalkPurposeV1::MergeProbe) =>
        {
            return Err("a MERGE probe resumes no walk".into());
        }
        Some(rows) => Some(crate::gql_run::WireWalk::Resume(rows)),
        None if args.mode == GqlExecutionMode::Query
            && page.is_none()
            && plans.len() == 1
            && store.federation_routing().is_some()
            && (crate::facade::topology::proxy::count() > 0
                || (args.other_live_shards.is_some_and(|others| others > 0)
                    && plans.first().is_some_and(|plan| {
                        crate::plan::query::meets_other_shards(plan.ops())
                    }))) =>
        {
            Some(crate::gql_run::WireWalk::Across)
        }
        None => None,
    };
    // A label page scans this shard's own label postings (ADR 0123) instead of Router seeds, and
    // its leading op must be that scan, so it needs none; an index page is seeded (ADR 0158).
    // Resumed rows stand for the whole prefix they already ran.
    let resumes = matches!(
        walk,
        Some(crate::gql_run::WireWalk::Resume(_) | crate::gql_run::WireWalk::BeforeWrite(Some(_)))
    );
    if resumes && seeds.is_some() {
        return Err("resumed walk rows replace the plan's seeds".into());
    }
    if !resumes && (page.is_none() || seeds.is_some()) {
        ensure_federated_seeds_for_index_anchors(
            seeds.as_ref(),
            store.federation_routing().is_some(),
            plans,
        )
        .map_err(|e| e.0)?;
    }
    // Router-owned index anchors: federated graph shards must not call index on read path.
    // Update plans still need the index client to flush mutation postings after local writes.
    #[cfg(target_family = "wasm")]
    let index_holder = match args.mode {
        GqlExecutionMode::Update => wasm_index_client_holder(),
        GqlExecutionMode::Query if seeds.is_some() || store.federation_routing().is_some() => None,
        GqlExecutionMode::Query => wasm_index_client_holder(),
    };
    #[cfg(target_family = "wasm")]
    let ix = index_holder.as_ref().map(|c| c as &dyn PropertyIndexLookup);
    #[cfg(not(target_family = "wasm"))]
    let ix: Option<&dyn PropertyIndexLookup> = None;

    let run = run_wire_plans_last_read_row_count(
        crate::gql_run::WirePlanRun {
            store: &store,
            parameters: &pmap,
            mode: kernel_execution_mode(args.mode),
            index: ix,
            execution: GqlExecutionContext {
                caller: Some(args.caller),
                resolved_labels: args
                    .resolved_labels
                    .map(LabelIndex::try_from)
                    .transpose()
                    .map_err(|e| e.to_string())?,
                resolved_properties: args
                    .resolved_properties
                    .map(PropertyIndex::try_from)
                    .transpose()
                    .map_err(|e| e.to_string())?,
                vertex_columns,
                element_id_encoding_key: Some(args.element_id_encoding_key),
                unique_claims: args.unique_claims.unwrap_or_default(),
                constrained_properties: args.constrained_properties.unwrap_or_default(),
                local_unique_claims: args.local_unique_claims.unwrap_or_default(),
                local_constrained_properties: args.local_constrained_properties.unwrap_or_default(),
                resolved_search,
                write_journal: journal.writes_incomplete(),
                page,
                union_arms_read,
            },
            seeds,
            mutation_id: args.mutation_id,
            walk,
        },
        plans,
        bundle_requires_write,
        journal,
    )
    .await
    .map_err(|e| e.to_string())?;
    let _phase_t2 = current_instruction_counter();
    log_batch_phase(
        "execute_plan_impl",
        "run_wire_plans",
        _phase_t2.saturating_sub(_phase_t1),
    );
    // One maintenance drain per message, before the outbox drain crosses the canister boundary.
    GraphStore::new()
        .drain_maintenance_at_message_end()
        .map_err(|e| format!("execute_plan_impl: maintenance drain failed: {e}"))?;
    if profile.drains_outbox_after()
        && let Err(e) = sync_drain_derived_index_outbox().await
    {
        return Err(format!(
            "execute_plan_impl: synchronous index drain failed: {e}"
        ));
    }
    let _phase_t3 = current_instruction_counter();
    log_batch_phase(
        "execute_plan_impl",
        "drain",
        _phase_t3.saturating_sub(_phase_t2),
    );

    let result = ExecutePlanResult {
        row_count: run.row_count as u64,
        rows_blob: run.rows_blob,
        hot_forward_vertices: run
            .hot_forward_vertices
            .iter()
            .copied()
            .map(Into::into)
            .collect(),
        search_chain_receipt: run.search_chain_receipt.map(|record| vec![record]),
        next_page: run.next_page.map(|end| {
            PagePosition::new(
                GlobalVertexId::new(args.target_shard_id, LocalVertexId::new(end.anchor.into())),
                end.rows,
            )
            .encode(&page_key)
        }),
        walk_exits_blob: if run.walk_exits.is_empty() {
            None
        } else {
            Some(gleaph_graph_kernel::walk_wire::encode_walk_exits(
                &run.walk_exits,
            )?)
        },
    };
    let emitted_delta_first_seq = run.emitted_delta_first_seq;
    let emitted_delta_last_seq = run.emitted_delta_last_seq;
    let _phase_t4 = current_instruction_counter();
    log_batch_phase(
        "execute_plan_impl",
        "result_build",
        _phase_t4.saturating_sub(_phase_t3),
    );
    Ok((result, emitted_delta_first_seq, emitted_delta_last_seq))
}

pub fn ack_label_stats_deltas_through(through_seq: ShardEventSeq) {
    GraphStore::new().ack_label_stats_deltas_through(through_seq);
}

pub fn list_pending_label_stats_deltas(
    from_seq: ShardEventSeq,
    limit: u32,
) -> Vec<gleaph_graph_kernel::plan_exec::LabelStatsDeltaEventWire> {
    GraphStore::new().pending_label_stats_deltas(from_seq, limit)
}

pub fn get_mutation_journal_entry(
    mutation_id: MutationId,
) -> Option<gleaph_graph_kernel::plan_exec::GraphMutationJournalEntryWire> {
    GraphStore::new().get_mutation_journal_entry(mutation_id)
}

/// Router → graph: retire an exact ordered mutation after projection convergence (ADR 0049).
pub fn retire_ordered_mutation(
    args: OrderedMutationRetirementArgs,
) -> Result<OrderedMutationRetirementAck, String> {
    let OrderedMutationRetirementArgs::V1(args) = args;
    let store = GraphStore::new();
    if args.retired_below > args.mutation_id {
        return Err("retired watermark passes the retired mutation".into());
    }
    let ack = store
        .retire_ordered_mutation(args.mutation_id, args.graph_request_fingerprint)
        .map_err(str::to_string)?
        .ok_or_else(|| "ordered mutation journal entry not found".to_string())?;
    store.advance_retired_watermark(args.retired_below);
    Ok(ack)
}

/// Router → graph: retire an exact scalar (`PlanExecution`) outcome once its replay permission is over.
///
/// The caller passes the receipt it captured, so a retirement can never mark evidence for a different result; the
/// entry goes once the Router's retired watermark passes it.
pub fn retire_scalar_mutation(
    args: ScalarMutationRetirementArgs,
) -> Result<ScalarMutationRetirementAck, String> {
    let ScalarMutationRetirementArgs::V1(args) = args;
    let store = GraphStore::new();
    if args.retired_below > args.mutation_id {
        return Err("retired watermark passes the retired mutation".into());
    }
    let ack = store
        .retire_scalar_mutation(args.mutation_id, args.row_count)
        .map_err(str::to_string)?
        .ok_or_else(|| "scalar mutation journal entry not found".to_string())?;
    store.advance_retired_watermark(args.retired_below);
    Ok(ack)
}

/// Router → graph: retire an exact ordered mixed mutation after projection convergence.
pub fn retire_ordered_mixed_mutation(
    args: OrderedMutationRetirementArgs,
) -> Result<OrderedMixedMutationRetirementAck, String> {
    let OrderedMutationRetirementArgs::V1(args) = args;
    let store = GraphStore::new();
    if args.retired_below > args.mutation_id {
        return Err("retired watermark passes the retired mutation".into());
    }
    let ack = store
        .retire_ordered_mixed_mutation(args.mutation_id, args.graph_request_fingerprint)
        .map_err(str::to_string)?
        .ok_or_else(|| "ordered mixed mutation journal entry not found".to_string())?;
    store.advance_retired_watermark(args.retired_below);
    Ok(ack)
}

/// Router → graph: retire an exact ordered vertex mutation after projection convergence.
pub fn retire_ordered_vertex_mutation(
    args: OrderedVertexMutationRetirementArgs,
) -> Result<OrderedVertexMutationRetirementAck, String> {
    let OrderedVertexMutationRetirementArgs::V1(args) = args;
    let store = GraphStore::new();
    if args.retired_below > args.mutation_id {
        return Err("retired watermark passes the retired mutation".into());
    }
    let ack = store
        .retire_ordered_vertex_mutation(args.mutation_id, args.graph_request_fingerprint)
        .map_err(str::to_string)?
        .ok_or_else(|| "ordered vertex mutation journal entry not found".to_string())?;
    store.advance_retired_watermark(args.retired_below);
    Ok(ack)
}

pub fn get_mutation_journal_entries(
    args: gleaph_graph_kernel::plan_exec::GetMutationJournalEntriesArgs,
) -> gleaph_graph_kernel::plan_exec::GetMutationJournalEntriesResult {
    let store = GraphStore::new();
    let mut entries = Vec::with_capacity(args.mutation_ids.len());
    let mut next = None;
    for mutation_id in args.mutation_ids {
        if message_instruction_counter() >= gleaph_graph_kernel::MAX_QUERY_CALL_INSTRUCTIONS {
            next = Some(mutation_id);
            break;
        }
        entries.push(store.get_mutation_journal_entry(mutation_id));
    }
    gleaph_graph_kernel::plan_exec::GetMutationJournalEntriesResult { entries, next }
}

/// Router → graph (replicated read): the `Acquire` commit proof for each claim. `acquire` is
/// `Some(UniqueAcquireEvidence { effect_id, owner_element_id })` iff a matching pinned `Acquire`
/// effect exists (the `effect_id` lets the Router ack that exact effect after Confirm); `None` is
/// authoritative non-commit while the reservation is non-terminal (ADR 0030). Runs as an
/// update so the answer is replicated — a single-replica query is insufficient evidence to cancel a
/// reservation.
pub fn read_unique_effect_proof(
    claim_ids: Vec<gleaph_graph_kernel::federation::ClaimId>,
) -> Vec<gleaph_graph_kernel::federation::UniqueAcquireProof> {
    let store = GraphStore::new();
    claim_ids
        .into_iter()
        .map(
            |claim_id| gleaph_graph_kernel::federation::UniqueAcquireProof {
                claim_id,
                acquire: store.unique_acquire_evidence(claim_id),
            },
        )
        .collect()
}

/// Router → graph (replicated read): one page of a mutation's pinned `Release` effects (ADR 0030),
/// with `effect_ordinal > after_ordinal`, capped at `limit` (the shard also clamps to a
/// hard maximum so an arbitrary-cardinality DELETE cannot overflow the IC response). A `Release` is
/// matched at the Router by `owner_element_id` (not by `ClaimId`, since the releasing mutation
/// differs from the original `Acquire`), so the Router pages through them, reconciles each by owner,
/// and advances the cursor. Runs as an update so the answer is replicated.
pub fn read_unique_release_effects(
    mutation_id: MutationId,
    after_ordinal: Option<u32>,
    limit: u32,
) -> Vec<gleaph_graph_kernel::federation::UniqueEffectReceipt> {
    let limit = (limit as usize).min(MAX_RELEASE_EFFECTS_PAGE);
    GraphStore::new().unique_release_effects_page(mutation_id, after_ordinal, limit)
}

/// Hard cap on a single [`read_unique_release_effects`] page. Each receipt carries an
/// `encoded_value` of at most [`gleaph_gql_ic::unique_key::MAX_UNIQUE_ENCODED_VALUE_LEN`] (2 KiB)
/// plus small fixed fields, so 256 receipts stays well under the IC 2 MiB response limit.
pub const MAX_RELEASE_EFFECTS_PAGE: usize = 256;

/// Router → graph (replicated read): one page of **all** of a mutation's pinned effects (`Acquire`
/// and `Release`), with `effect_ordinal > after_ordinal`, capped at `limit` (clamped to the shard's
/// hard maximum). Backs the Router's unified slice-6 effect recovery (Driver 2): it discovers every
/// un-acked effect — an orphan `Acquire` no reservation can resolve, as well as `Release`s. An empty
/// page is the only end-of-stream signal. Runs as an update so the answer is replicated.
pub fn read_unique_mutation_effects(
    mutation_id: MutationId,
    after_ordinal: Option<u32>,
    limit: u32,
) -> Vec<gleaph_graph_kernel::federation::UniqueEffectReceipt> {
    let limit = (limit as usize).min(MAX_RELEASE_EFFECTS_PAGE);
    GraphStore::new().unique_effects_page(mutation_id, after_ordinal, limit)
}

/// Router → graph (DROP drain, ADR 0030): delete up to `budget` of a `ShardLocalGlobal`
/// constraint's local unique entries and report whether that constraint's local range is now empty.
/// The Router gates the terminal `Removed` transition on this returning `true` from the **exact
/// recorded owning canister**; an unreachable owner or a `false` keeps the constraint `Dropping`.
/// An update so the purge is replicated.
pub fn purge_local_unique_constraint(
    constraint_id: gleaph_graph_kernel::entry::ConstraintNameId,
    budget: u32,
) -> bool {
    GraphStore::new()
        .local_unique_purge(constraint_id, budget as usize)
        .done
}

/// Router → graph: set this shard's local derived vector-index target. The
/// router-guarded ingress in `lib.rs` calls this as the first step of the vector attach handshake,
/// so the shard's local `FederationRouting` carries the target before the Router attaches the shard
/// to the vector canister and flips the durable `vector_index_attached` readiness bit. Rejects an
/// anonymous target and a graph with no federation routing.
pub fn admin_set_text_canister(
    label_id: u16,
    property_id: u32,
    text_canister: candid::Principal,
) -> Result<(), String> {
    if text_canister == candid::Principal::anonymous() {
        return Err("text_canister must not be the anonymous principal".to_string());
    }
    GraphStore::new()
        .set_text_target(label_id, property_id, text_canister)
        .map_err(|e| e.to_string())?;
    // The Router authorizes this shard on the text canister before it writes the target, so a
    // definition parked by an earlier writer rejection can deliver again.
    crate::index::text_pending::release_parked(label_id, property_id);
    Ok(())
}

/// Router → graph (`DROP TEXT INDEX`): retire this shard's text-index target for one
/// (label, property) definition. The drain discards the definition's pending rows from now on;
/// releasing a parked definition lets that discard run instead of leaving the rows waiting for
/// a re-attachment that will not come.
pub fn admin_retire_text_target(label_id: u16, property_id: u32) -> Result<(), String> {
    GraphStore::new()
        .retire_text_target(label_id, property_id)
        .map_err(|e| e.to_string())?;
    crate::index::text_pending::release_parked(label_id, property_id);
    Ok(())
}

pub fn admin_set_vector_canister(vector_canister: candid::Principal) -> Result<(), String> {
    if vector_canister == candid::Principal::anonymous() {
        return Err("vector_canister must not be the anonymous principal".to_string());
    }
    GraphStore::new()
        .set_vector_canister(Some(vector_canister))
        .map_err(|e| e.to_string())
}

/// Router → graph (ADR 0054 retrofit): set this shard's local property-index target within its
/// existing federation routing. The Router calls this as the graph leg of the retrofit attach
/// handshake — an indexless-bootstrap shard is installed with the anonymous index sentinel in its
/// local routing, so the Router re-points it here before index flushes, the canonical-export
/// default puller resolution, and the maintenance timer can use it. Rejects an anonymous target;
/// the router guard already rejects a graph with no federation routing.
pub fn admin_set_index_canister(index_canister: candid::Principal) -> Result<(), String> {
    if index_canister == candid::Principal::anonymous() {
        return Err("index_canister must not be the anonymous principal".to_string());
    }
    GraphStore::new()
        .set_index_canister(index_canister)
        .map_err(|e| e.to_string())
}

/// Router → graph: freeze one immutable canonical export scope for a physical index namespace.
pub fn admin_register_index_export_scope(
    physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
    scope: gleaph_graph_kernel::canonical_export::CanonicalExportScope,
    authorized_puller: Option<candid::Principal>,
) -> Result<(), gleaph_graph_kernel::canonical_export::CanonicalExportError> {
    // Posting builds keep today's admission exactly: an omitted puller binds this shard's
    // configured graph-index canister. The TEXT backfill lane passes its text canister
    // explicitly so its pulls are authorized without widening the fn-level guard.
    let authorized_puller = match authorized_puller {
        Some(puller) => puller,
        None => match GraphStore::new().federation_routing() {
            Some(routing) => routing.index_canister,
            None => {
                return Err(gleaph_graph_kernel::canonical_export::CanonicalExportError::Storage);
            }
        },
    };
    crate::index::canonical_export::register_scope(physical_index_id, scope, authorized_puller)
}

/// Router → graph: remove an export scope only under its complete current owner contract.
pub fn admin_remove_index_export_scope(
    physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
    scope: gleaph_graph_kernel::canonical_export::CanonicalExportScope,
) -> Result<(), gleaph_graph_kernel::canonical_export::CanonicalExportError> {
    crate::index::canonical_export::remove_scope(physical_index_id, &scope)
}

/// Router → graph: seal one export scope at a fresh catalog epoch (captures the old-epoch
/// admission watermark and rejects new affected admissions retryably).
pub fn admin_seal_index_export_scope(
    physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
    expected_scope: gleaph_graph_kernel::canonical_export::CanonicalExportScope,
    new_epoch: u64,
) -> Result<
    gleaph_graph_kernel::canonical_export::CanonicalExportStatus,
    gleaph_graph_kernel::canonical_export::CanonicalExportError,
> {
    crate::index::canonical_export::seal_scope(physical_index_id, expected_scope, new_epoch)
}

/// Router → graph: publish one export scope `Active` after the graph-index convergence proof
/// matches this Graph's captured seal watermark.
pub fn admin_activate_index_export_scope(
    physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
    proof: gleaph_graph_kernel::index::IndexBuildSealStatus,
) -> Result<
    gleaph_graph_kernel::canonical_export::CanonicalExportStatus,
    gleaph_graph_kernel::canonical_export::CanonicalExportError,
> {
    crate::index::canonical_export::activate_scope(physical_index_id, proof)
}

/// Router → graph: mark one export scope `Aborting` under its original registration identity.
pub fn admin_abort_index_export_scope(
    physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
    expected_scope: gleaph_graph_kernel::canonical_export::CanonicalExportScope,
) -> Result<
    gleaph_graph_kernel::canonical_export::CanonicalExportStatus,
    gleaph_graph_kernel::canonical_export::CanonicalExportError,
> {
    crate::index::canonical_export::abort_scope(physical_index_id, expected_scope)
}

/// Router → graph: exact durable status for one export scope.
pub fn admin_index_export_scope_status(
    physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
) -> Result<
    gleaph_graph_kernel::canonical_export::CanonicalExportStatus,
    gleaph_graph_kernel::canonical_export::CanonicalExportError,
> {
    crate::index::canonical_export::scope_status(physical_index_id)
}

/// Router → graph: bounded drain of one namespace's build-DML outbox entries to graph-index.
///
/// A transport or ambiguous failure stops the drain and keeps the envelope for an exact replay;
/// the returned progress reports how far the step got.
pub async fn admin_drain_index_build_outbox(
    request: gleaph_graph_kernel::canonical_export::IndexBuildOutboxDrainRequest,
) -> Result<
    gleaph_graph_kernel::canonical_export::IndexBuildOutboxDrainProgress,
    gleaph_graph_kernel::canonical_export::CanonicalExportError,
> {
    #[cfg(target_family = "wasm")]
    {
        let index = wasm_index_client_holder()
            .ok_or(gleaph_graph_kernel::canonical_export::CanonicalExportError::Storage)?;
        let ix = &index as &dyn PropertyIndexLookup;
        crate::index::canonical_export::drain_index_build_outbox(ix, request).await
    }
    #[cfg(not(target_family = "wasm"))]
    {
        // Canister-only endpoint: the native unit tests drive the drain logic directly through
        // `crate::index::canonical_export::drain_index_build_outbox` with a mock index client.
        let _ = request;
        Err(gleaph_graph_kernel::canonical_export::CanonicalExportError::Storage)
    }
}

/// Graph-index → graph: emit one bounded page from canonical Graph storage.
pub fn index_export_page(
    request: gleaph_graph_kernel::canonical_export::CanonicalExportRequest,
) -> Result<
    gleaph_graph_kernel::canonical_export::CanonicalExportPage,
    gleaph_graph_kernel::canonical_export::CanonicalExportError,
> {
    // Scope-bound admission replaces the single-canister fn guard: every frozen scope names
    // exactly one authorized puller and reads fail closed for everyone else.
    #[cfg(target_family = "wasm")]
    crate::index::canonical_export::authorize_page_pull(
        ic_cdk::api::msg_caller(),
        request.physical_index_id,
    )?;
    crate::index::canonical_export::export_page(request)
}

/// Router → graph (ADR 0064): validate vertex/embedding metadata for a Router-issued
/// `mutation_id` without a DML mutation or canonical write. The Router sends the embedding bytes
/// directly to the vector canister. Graph receives no values and does not update its idempotency
/// records, mutation journal, outbox, or derived-index watermarks.
pub async fn stamp_embedding(args: VertexEmbeddingIngestionArgs) -> Result<u64, String> {
    let store = GraphStore::new();
    let vertex_id = gleaph_graph_kernel::entry::VertexId::from(args.local_vertex_id);

    if !store.vertex_exists(vertex_id) {
        return Err(format!("vertex {} not found", args.local_vertex_id));
    }
    if !store.is_vertex_live(vertex_id) {
        return Err(format!("vertex {} is tombstoned", args.local_vertex_id));
    }
    if args.spec.embedding_name_id == 0 {
        return Err("embedding name id 0 is reserved".to_string());
    }
    // Model Y: the stored encoding may be F32 or I8; Router sends canonical F32 bytes directly to
    // the vector canister. The vector canister quantizes internally; this gate only rejects
    // unsupported encodings in the metadata stamp.
    if !matches!(
        args.spec.encoding,
        gleaph_graph_kernel::vector_index::VectorEncoding::F32
            | gleaph_graph_kernel::vector_index::VectorEncoding::I8
    ) {
        return Err(format!(
            "encoding {:?} is not supported for ingestion",
            args.spec.encoding
        ));
    }
    // ADR 0064: label membership is the graph-side upper bound for vector presence.
    // The vertex must carry at least one of the index's creation-fixed labels; the vector canister's
    // subject map is the exact authority.
    if !args
        .spec
        .labels
        .iter()
        .any(|label| store.vertex_has_label(vertex_id, *label))
    {
        return Err(format!(
            "vertex {} has none of the labels required by embedding name {}",
            args.local_vertex_id, args.spec.embedding_name_id
        ));
    }
    // Return the validated mutation_id without changing Graph state. Vector orders by this stamp.
    #[cfg(feature = "pocket-ic-e2e")]
    crate::test_fault::maybe_trap_on_embedding_stamp_reply();
    Ok(args.mutation_id)
}

/// Hard cap on a [`read_remote_copies`] page and an [`apply_remote_copies`] batch. A copy is a
/// few dozen bytes plus its inline value of at most 16, so a page stays far under the 2 MiB
/// response limit, and a batch's writes under a message's instruction limit.
pub const MAX_REMOTE_COPIES_PAGE: usize = 256;

/// Router → graph (replicated read): one page of a mutation's pinned remote-edge copies.
pub fn read_remote_copies(
    mutation_id: MutationId,
    after: Option<u64>,
    limit: u32,
) -> Vec<gleaph_graph_kernel::federation::RemoteCopyEffect> {
    let limit = usize::try_from(limit)
        .unwrap_or(MAX_REMOTE_COPIES_PAGE)
        .min(MAX_REMOTE_COPIES_PAGE);
    GraphStore::new().remote_copies_page(mutation_id, after, limit)
}

/// Router → graph: writes the copies `from` pinned for this shard, each once; a batch past
/// [`MAX_REMOTE_COPIES_PAGE`] is refused whole.
pub fn apply_remote_copies(
    from: gleaph_graph_kernel::federation::ShardId,
    copies: Vec<gleaph_graph_kernel::federation::RemoteCopyEffect>,
) -> Vec<gleaph_graph_kernel::federation::RemoteCopyApplied> {
    if copies.len() > MAX_REMOTE_COPIES_PAGE {
        ic_cdk::trap("remote copy batch exceeds the page limit");
    }
    GraphStore::new().apply_remote_copies(from, &copies)
}

/// Router → graph: unpins delivered remote-edge copies.
pub fn ack_remote_copies(ids: Vec<gleaph_graph_kernel::federation::RemoteCopyId>) {
    GraphStore::new().ack_remote_copies(ids);
}

/// Router → graph: forgets that copies `from` sent were written, once `from` has unpinned them.
pub fn forget_remote_copies(
    from: gleaph_graph_kernel::federation::ShardId,
    ids: Vec<gleaph_graph_kernel::federation::RemoteCopyId>,
) {
    GraphStore::new().forget_remote_copies(from, ids);
}

/// Router → graph: unpin (ack) unique effects after the Router has durably applied them. Per-effect;
/// acking one effect never unpins a sibling of the same mutation (ADR 0030).
pub fn ack_unique_effects(effect_ids: Vec<gleaph_graph_kernel::federation::EffectId>) {
    // ADR 0030 (failure injection): trap the ack so the `Acquire` stays pinned and the Router's
    // Confirm keeps its `pending_acquire_ack` — the Confirm→ack boundary recovery re-acks. See
    // `crate::test_fault`.
    #[cfg(feature = "pocket-ic-e2e")]
    crate::test_fault::maybe_trap_on_unique_ack();
    GraphStore::new().ack_unique_effects(effect_ids);
}

/// Smallest tracked mutation id whose ordinary graph-index postings remain in the durable
/// first-delivery outbox or failed-flush repair journal, or `None` when both owners have drained
/// (ADR 0029 watermark). Graph maintains the exact floor in the owner-local stable index;
/// Router uses it to resolve a mutation token's index barrier, so a read for mutation `M` is
/// index-satisfied iff the result is `None` or `M < value`.
/// Router → graph (ADR 0156): the `SEARCH … EXPAND TO` walk from this shard's hits.
pub fn search_expand_query(
    args: gleaph_graph_kernel::search_expand::SearchExpandArgs,
) -> Result<gleaph_graph_kernel::search_expand::SearchExpandResult, String> {
    use gleaph_graph_kernel::search_expand::MAX_HITS;
    if args.hits.len() > MAX_HITS {
        return Err(format!(
            "EXPAND takes at most {MAX_HITS} hits per shard, got {}",
            args.hits.len()
        ));
    }
    GraphStore::new()
        .search_expand(&args)
        .map_err(|error| error.to_string())
}

/// The lowest mutation whose ordinary work is not done: index postings still to deliver, or a
/// remote-edge copy (ADR 0161) still pinned for another shard. A read at least as new as a
/// mutation waits until this passes it.
pub fn index_pending_min_mutation_id() -> Option<MutationId> {
    let store = GraphStore::new();
    let index = store.index_pending_min_mutation_id().map(MutationId::new);
    let copies = store.lowest_pinned_remote_copy_mutation();
    index.into_iter().chain(copies).min()
}

/// Graph-side index convergence snapshot: durable derived-index work (first-delivery
/// outbox + failed-flush repair journal) not yet applied to graph-index. Seeding and
/// backfill orchestration polls this until `converged` before dispatching index-dependent
/// waves.
pub fn index_sync_status() -> gleaph_graph_kernel::federation::IndexSyncStatus {
    GraphStore::new().index_sync_status()
}

/// Installs the Router-owned indexed-property catalog for a PocketIC fixture write.
///
/// Production GQL execution carries this catalog on the Router → Graph request. The
/// direct PocketIC helpers deliberately bypass that request to preserve explicit
/// shard placement, so they must fetch the same authoritative catalog before their
/// first canonical write rather than synthesize physical index identities.
#[cfg(feature = "pocket-ic-e2e")]
async fn e2e_router_catalog_guard(
    store: &GraphStore,
) -> Result<crate::index::catalog_context::CatalogGuard, String> {
    let catalog = fetch_e2e_router_catalog(store).await?;
    Ok(crate::index::catalog_context::enter(catalog))
}

#[cfg(feature = "pocket-ic-e2e")]
async fn fetch_e2e_router_catalog(
    store: &GraphStore,
) -> Result<gleaph_graph_kernel::index::IndexedPropertyCatalog, String> {
    let routing = store
        .federation_routing()
        .ok_or_else(|| "federation not configured".to_string())?;
    let graph_name = store
        .logical_graph_name()
        .ok_or_else(|| "logical graph name not configured".to_string())?;
    let catalog = crate::index::federation_routing::fetch_indexed_catalog(
        routing.router_canister,
        &graph_name,
    )
    .await
    .map_err(|err| err.to_string())?;
    Ok(catalog)
}

#[cfg(feature = "pocket-ic-e2e")]
pub async fn e2e_insert_vertex() -> Result<super::types::E2eInsertVertexResult, String> {
    use crate::index::federation_routing;
    let store = GraphStore::new();
    let vertex_id = store.insert_vertex().map_err(|e| e.to_string())?;
    let global_vertex_id = store
        .global_vertex_id(vertex_id)
        .ok_or_else(|| "global id missing after insert".to_string())?;
    Ok(super::types::E2eInsertVertexResult {
        local_vertex_id: federation_routing::local_vertex_id_raw(vertex_id),
        global_vertex_id,
    })
}

#[cfg(feature = "pocket-ic-e2e")]
pub async fn e2e_insert_vertex_with_property(
    args: super::types::E2eInsertVertexWithPropertyArgs,
) -> Result<super::types::E2eInsertVertexResult, String> {
    use crate::index::pending;
    use gleaph_graph_kernel::entry::PropertyId;
    use leaph_gql::Value;

    let store = GraphStore::new();
    let _catalog = e2e_router_catalog_guard(&store).await?;
    let vertex_id = store.insert_vertex().map_err(|e| e.to_string())?;
    let property_id = PropertyId::from_raw(args.property_id);
    store
        .set_vertex_property(vertex_id, property_id, Value::Int64(args.value))
        .map_err(|e| e.to_string())?;
    let index = wasm_index_client_holder().ok_or("federation not configured")?;
    pending::flush_pending(Some(&index as &dyn PropertyIndexLookup), None)
        .await
        .map_err(|e| e.to_string())?;
    let global_vertex_id = store
        .global_vertex_id(vertex_id)
        .ok_or_else(|| "global id missing after insert".to_string())?;
    Ok(super::types::E2eInsertVertexResult {
        local_vertex_id: crate::index::federation_routing::local_vertex_id_raw(vertex_id),
        global_vertex_id,
    })
}

#[cfg(feature = "pocket-ic-e2e")]
pub async fn e2e_insert_vertex_with_two_properties(
    args: super::types::E2eInsertVertexWithTwoPropertiesArgs,
) -> Result<super::types::E2eInsertVertexResult, String> {
    use crate::index::pending;
    use gleaph_graph_kernel::entry::PropertyId;
    use leaph_gql::Value;

    let store = GraphStore::new();
    let _catalog = e2e_router_catalog_guard(&store).await?;
    let vertex_id = store.insert_vertex().map_err(|e| e.to_string())?;
    store
        .set_vertex_property(
            vertex_id,
            PropertyId::from_raw(args.property_a),
            Value::Int64(args.value_a),
        )
        .map_err(|e| e.to_string())?;
    store
        .set_vertex_property(
            vertex_id,
            PropertyId::from_raw(args.property_b),
            Value::Int64(args.value_b),
        )
        .map_err(|e| e.to_string())?;
    let index = wasm_index_client_holder().ok_or("federation not configured")?;
    pending::flush_pending(Some(&index as &dyn PropertyIndexLookup), None)
        .await
        .map_err(|e| e.to_string())?;
    let global_vertex_id = store
        .global_vertex_id(vertex_id)
        .ok_or_else(|| "global id missing after insert".to_string())?;
    Ok(super::types::E2eInsertVertexResult {
        local_vertex_id: crate::index::federation_routing::local_vertex_id_raw(vertex_id),
        global_vertex_id,
    })
}

#[cfg(feature = "pocket-ic-e2e")]
pub async fn e2e_insert_vertex_with_label(
    args: super::types::E2eInsertVertexWithLabelArgs,
) -> Result<super::types::E2eInsertVertexResult, String> {
    use crate::index::label_pending;
    use crate::index::pending;
    use gleaph_graph_kernel::entry::VertexLabelId;

    let store = GraphStore::new();
    let vertex_id = store.insert_vertex().map_err(|e| e.to_string())?;
    store
        .vertex_exists(vertex_id)
        .then_some(())
        .ok_or_else(|| "newly inserted vertex must be readable".to_string())?;
    let label = VertexLabelId::from_raw(args.label_id);
    store
        .set_vertex_labels(vertex_id, std::iter::once(label))
        .map_err(|e| e.to_string())?;
    let index = wasm_index_client_holder().ok_or("federation not configured")?;
    let ix = &index as &dyn PropertyIndexLookup;
    pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    label_pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    let global_vertex_id = store
        .global_vertex_id(vertex_id)
        .ok_or_else(|| "global id missing after insert".to_string())?;
    Ok(super::types::E2eInsertVertexResult {
        local_vertex_id: crate::index::federation_routing::local_vertex_id_raw(vertex_id),
        global_vertex_id,
    })
}

#[cfg(feature = "pocket-ic-e2e")]
pub async fn e2e_insert_vertex_with_label_and_property(
    args: super::types::E2eInsertVertexWithLabelAndPropertyArgs,
) -> Result<super::types::E2eInsertVertexResult, String> {
    use crate::index::{label_pending, pending};
    use gleaph_graph_kernel::entry::{PropertyId, VertexLabelId};
    use leaph_gql::Value;

    let store = GraphStore::new();
    let vertex_id = store.insert_vertex().map_err(|e| e.to_string())?;
    store
        .vertex_exists(vertex_id)
        .then_some(())
        .ok_or_else(|| "newly inserted vertex must be readable".to_string())?;
    let label = VertexLabelId::from_raw(args.label_id);
    store
        .set_vertex_labels(vertex_id, std::iter::once(label))
        .map_err(|e| e.to_string())?;
    let property_id = PropertyId::from_raw(args.property_id);
    let _catalog = e2e_router_catalog_guard(&store).await?;
    store
        .set_vertex_property(vertex_id, property_id, Value::Int64(args.value))
        .map_err(|e| e.to_string())?;
    let index = wasm_index_client_holder().ok_or("federation not configured")?;
    let ix = &index as &dyn PropertyIndexLookup;
    pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    label_pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    let global_vertex_id = store
        .global_vertex_id(vertex_id)
        .ok_or_else(|| "global id missing after insert".to_string())?;
    Ok(super::types::E2eInsertVertexResult {
        local_vertex_id: crate::index::federation_routing::local_vertex_id_raw(vertex_id),
        global_vertex_id,
    })
}

/// Text-seed variant of [`e2e_insert_vertex_with_label_and_property`] (ADR 0059 text backfill
/// proof): stores `Value::Text` so the raw-text canonical export can project it.
#[cfg(feature = "pocket-ic-e2e")]
pub async fn e2e_insert_vertex_with_label_and_text_property(
    args: super::types::E2eInsertVertexWithLabelAndTextPropertyArgs,
) -> Result<super::types::E2eInsertVertexResult, String> {
    use crate::index::label_pending;
    use gleaph_graph_kernel::entry::{PropertyId, VertexLabelId};
    use leaph_gql::Value;

    let store = GraphStore::new();
    let vertex_id = store.insert_vertex().map_err(|e| e.to_string())?;
    store
        .vertex_exists(vertex_id)
        .then_some(())
        .ok_or_else(|| "newly inserted vertex must be readable".to_string())?;
    let label = VertexLabelId::from_raw(args.label_id);
    store
        .set_vertex_labels(vertex_id, std::iter::once(label))
        .map_err(|e| e.to_string())?;
    let property_id = PropertyId::from_raw(args.property_id);
    let _catalog = e2e_router_catalog_guard(&store).await?;
    store
        .set_vertex_property(vertex_id, property_id, Value::Text(args.value))
        .map_err(|e| e.to_string())?;
    let index = wasm_index_client_holder().ok_or("federation not configured")?;
    label_pending::flush_pending(Some(&index as &dyn PropertyIndexLookup), None)
        .await
        .map_err(|e| e.to_string())?;
    let global_vertex_id = store
        .global_vertex_id(vertex_id)
        .ok_or_else(|| "global id missing after insert".to_string())?;
    Ok(super::types::E2eInsertVertexResult {
        local_vertex_id: crate::index::federation_routing::local_vertex_id_raw(vertex_id),
        global_vertex_id,
    })
}

#[cfg(feature = "pocket-ic-e2e")]
pub async fn e2e_insert_vertex_with_label_and_record(
    args: super::types::E2eInsertVertexWithLabelAndRecordArgs,
) -> Result<super::types::E2eInsertVertexResult, String> {
    use super::types::E2eRecordFieldValue;
    use crate::index::{label_pending, pending};
    use gleaph_graph_kernel::entry::{PropertyId, VertexLabelId};
    use leaph_gql::Value;

    fn to_value(field: &E2eRecordFieldValue) -> Value {
        match field {
            E2eRecordFieldValue::Int(value) => Value::Int64(*value),
            E2eRecordFieldValue::IntList(values) => {
                Value::List(values.iter().map(|value| Value::Int64(*value)).collect())
            }
            E2eRecordFieldValue::Record(fields) => Value::Record(
                fields
                    .iter()
                    .map(|(name, value)| (name.clone(), to_value(value)))
                    .collect(),
            ),
        }
    }

    let store = GraphStore::new();
    let vertex_id = store.insert_vertex().map_err(|e| e.to_string())?;
    store
        .vertex_exists(vertex_id)
        .then_some(())
        .ok_or_else(|| "newly inserted vertex must be readable".to_string())?;
    let label = VertexLabelId::from_raw(args.label_id);
    store
        .set_vertex_labels(vertex_id, std::iter::once(label))
        .map_err(|e| e.to_string())?;
    let property_id = PropertyId::from_raw(args.property_id);
    let record = Value::Record(
        args.record
            .iter()
            .map(|(name, value)| (name.clone(), to_value(value)))
            .collect(),
    );
    let _catalog = e2e_router_catalog_guard(&store).await?;
    store
        .set_vertex_property(vertex_id, property_id, record)
        .map_err(|e| e.to_string())?;
    let index = wasm_index_client_holder().ok_or("federation not configured")?;
    let ix = &index as &dyn PropertyIndexLookup;
    pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    label_pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    let global_vertex_id = store
        .global_vertex_id(vertex_id)
        .ok_or_else(|| "global id missing after insert".to_string())?;
    Ok(super::types::E2eInsertVertexResult {
        local_vertex_id: crate::index::federation_routing::local_vertex_id_raw(vertex_id),
        global_vertex_id,
    })
}

#[cfg(feature = "pocket-ic-e2e")]
pub async fn e2e_insert_vertex_with_label_and_two_properties(
    args: super::types::E2eInsertVertexWithLabelAndTwoPropertiesArgs,
) -> Result<super::types::E2eInsertVertexResult, String> {
    use crate::index::{label_pending, pending};
    use gleaph_graph_kernel::entry::{PropertyId, VertexLabelId};
    use leaph_gql::Value;

    let store = GraphStore::new();
    let vertex_id = store.insert_vertex().map_err(|e| e.to_string())?;
    store
        .vertex_exists(vertex_id)
        .then_some(())
        .ok_or_else(|| "newly inserted vertex must be readable".to_string())?;
    let label = VertexLabelId::from_raw(args.label_id);
    store
        .set_vertex_labels(vertex_id, std::iter::once(label))
        .map_err(|e| e.to_string())?;
    let _catalog = e2e_router_catalog_guard(&store).await?;
    store
        .set_vertex_property(
            vertex_id,
            PropertyId::from_raw(args.property_a),
            Value::Int64(args.value_a),
        )
        .map_err(|e| e.to_string())?;
    store
        .set_vertex_property(
            vertex_id,
            PropertyId::from_raw(args.property_b),
            Value::Int64(args.value_b),
        )
        .map_err(|e| e.to_string())?;
    let index = wasm_index_client_holder().ok_or("federation not configured")?;
    let ix = &index as &dyn PropertyIndexLookup;
    pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    label_pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    let global_vertex_id = store
        .global_vertex_id(vertex_id)
        .ok_or_else(|| "global id missing after insert".to_string())?;
    Ok(super::types::E2eInsertVertexResult {
        local_vertex_id: crate::index::federation_routing::local_vertex_id_raw(vertex_id),
        global_vertex_id,
    })
}

#[cfg(feature = "pocket-ic-e2e")]
pub async fn e2e_set_vertex_property(
    args: super::types::E2eSetVertexPropertyArgs,
) -> Result<(), String> {
    use crate::index::pending;
    use gleaph_graph_kernel::entry::PropertyId;
    use gleaph_graph_kernel::entry::VertexId;
    use leaph_gql::Value;

    let store = GraphStore::new();
    let vertex_id = VertexId::from(args.local_vertex_id);
    store
        .vertex_exists(vertex_id)
        .then_some(())
        .ok_or_else(|| "vertex must exist".to_string())?;
    let _catalog = e2e_router_catalog_guard(&store).await?;
    store
        .set_vertex_property(
            vertex_id,
            PropertyId::from_raw(args.property_id),
            Value::Int64(args.value),
        )
        .map_err(|e| e.to_string())?;
    let index = wasm_index_client_holder().ok_or("federation not configured")?;
    let ix = &index as &dyn PropertyIndexLookup;
    pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(feature = "pocket-ic-e2e")]
pub async fn e2e_set_vertex_record(
    args: super::types::E2eSetVertexRecordArgs,
) -> Result<(), String> {
    use super::types::E2eRecordFieldValue;
    use crate::index::pending;
    use gleaph_graph_kernel::entry::PropertyId;
    use gleaph_graph_kernel::entry::VertexId;
    use leaph_gql::Value;

    fn to_value(field: &E2eRecordFieldValue) -> Value {
        match field {
            E2eRecordFieldValue::Int(value) => Value::Int64(*value),
            E2eRecordFieldValue::IntList(values) => {
                Value::List(values.iter().map(|value| Value::Int64(*value)).collect())
            }
            E2eRecordFieldValue::Record(fields) => Value::Record(
                fields
                    .iter()
                    .map(|(name, value)| (name.clone(), to_value(value)))
                    .collect(),
            ),
        }
    }

    let store = GraphStore::new();
    let vertex_id = VertexId::from(args.local_vertex_id);
    store
        .vertex_exists(vertex_id)
        .then_some(())
        .ok_or_else(|| "vertex must exist".to_string())?;
    let record = Value::Record(
        args.record
            .iter()
            .map(|(name, value)| (name.clone(), to_value(value)))
            .collect(),
    );
    let _catalog = e2e_router_catalog_guard(&store).await?;
    store
        .set_vertex_property(vertex_id, PropertyId::from_raw(args.property_id), record)
        .map_err(|e| e.to_string())?;
    let index = wasm_index_client_holder().ok_or("federation not configured")?;
    let ix = &index as &dyn PropertyIndexLookup;
    pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(feature = "pocket-ic-e2e")]
pub async fn e2e_insert_directed_edge_with_label(
    args: super::types::E2eInsertDirectedEdgeWithLabelArgs,
) -> Result<(), String> {
    use crate::index::edge_pending;
    use gleaph_graph_kernel::entry::EdgeLabelId;

    let store = GraphStore::new();
    let source = gleaph_graph_kernel::entry::VertexId::from(args.source_local_vertex_id);
    let target = gleaph_graph_kernel::entry::VertexId::from(args.target_local_vertex_id);
    let label = EdgeLabelId::from_raw(args.edge_label_id);
    store
        .insert_directed_edge(source, target, Some(label))
        .map_err(|e| e.to_string())?;
    let index = wasm_index_client_holder().ok_or("federation not configured")?;
    let ix = &index as &dyn PropertyIndexLookup;
    edge_pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(feature = "pocket-ic-e2e")]
pub async fn e2e_insert_directed_edge_with_inline_property(
    args: super::types::E2eInsertDirectedEdgeWithInlinePropertyArgs,
) -> Result<(), String> {
    use crate::index::edge_pending;
    use gleaph_graph_kernel::entry::EdgeLabelId;
    use gleaph_graph_kernel::plan_exec::{ResolvedEdgeLabel, ResolvedLabelTable};

    let store = GraphStore::new();
    let source = gleaph_graph_kernel::entry::VertexId::from(args.source_local_vertex_id);
    let target = gleaph_graph_kernel::entry::VertexId::from(args.target_local_vertex_id);
    let label = EdgeLabelId::from_raw(args.edge_label_id);

    // ADR 0034 E2E seam: the Router normally supplies the resolved inline property profile on
    // the DML wire. Direct graph test helpers must provide the matching profile explicitly.
    let resolved = ResolvedLabelTable {
        edge: vec![ResolvedEdgeLabel::new(
            "ROAD",
            label,
            args.inline_property_profile.clone(),
        )],
        ..ResolvedLabelTable::default()
    };
    crate::edge_inline_property_schema::set_execution_resolved_labels(Some(
        LabelIndex::try_from(resolved).map_err(|e| e.to_string())?,
    ));
    let result = store
        .insert_directed_edge_with_inline_property_bytes(
            source,
            target,
            Some(label),
            &args.inline_property_bytes,
        )
        .map_err(|e| e.to_string());
    crate::edge_inline_property_schema::set_execution_resolved_labels(None);
    result?;

    let index = wasm_index_client_holder().ok_or("federation not configured")?;
    let ix = &index as &dyn PropertyIndexLookup;
    edge_pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(feature = "pocket-ic-e2e")]
pub fn e2e_insert_directed_edge(
    args: super::types::E2eInsertDirectedEdgeArgs,
) -> Result<(), String> {
    let store = GraphStore::new();
    let source = gleaph_graph_kernel::entry::VertexId::from(args.source_local_vertex_id);
    let target = gleaph_graph_kernel::entry::VertexId::from(args.target_local_vertex_id);
    store
        .insert_directed_edge(source, target, None)
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(feature = "pocket-ic-e2e")]
pub async fn e2e_insert_directed_edge_with_property(
    args: super::types::E2eInsertDirectedEdgeWithPropertyArgs,
) -> Result<(), String> {
    use crate::index::edge_pending;
    use crate::index::pending;
    use gleaph_graph_kernel::entry::{EdgeLabelId, PropertyId};
    use leaph_gql::Value;

    let store = GraphStore::new();
    let _catalog = e2e_router_catalog_guard(&store).await?;
    let source = gleaph_graph_kernel::entry::VertexId::from(args.source_local_vertex_id);
    let target = gleaph_graph_kernel::entry::VertexId::from(args.target_local_vertex_id);
    let label = EdgeLabelId::from_raw(args.edge_label_id);
    let handle = store
        .insert_directed_edge(source, target, Some(label))
        .map_err(|e| e.to_string())?;
    let property_id = PropertyId::from_raw(args.property_id);
    store
        .set_edge_property(
            handle.occurrence(gleaph_graph_kernel::entry::EdgeOrientation::Forward),
            property_id,
            Value::Int64(args.value),
        )
        .map_err(|e| e.to_string())?;
    let index = wasm_index_client_holder().ok_or("federation not configured")?;
    let ix = &index as &dyn PropertyIndexLookup;
    pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    edge_pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(feature = "pocket-ic-e2e")]
pub async fn e2e_insert_undirected_edge_with_property(
    args: super::types::E2eInsertUndirectedEdgeWithPropertyArgs,
) -> Result<(), String> {
    use crate::index::edge_pending;
    use crate::index::pending;
    use gleaph_graph_kernel::entry::{EdgeLabelId, PropertyId};
    use leaph_gql::Value;

    let store = GraphStore::new();
    let _catalog = e2e_router_catalog_guard(&store).await?;
    let source = gleaph_graph_kernel::entry::VertexId::from(args.source_local_vertex_id);
    let target = gleaph_graph_kernel::entry::VertexId::from(args.target_local_vertex_id);
    let label = EdgeLabelId::from_raw(args.edge_label_id);
    let handle = store
        .insert_undirected_edge(source, target, Some(label))
        .map_err(|e| e.to_string())?;
    let property_id = PropertyId::from_raw(args.property_id);
    store
        .set_edge_property(
            handle.occurrence(gleaph_graph_kernel::entry::EdgeOrientation::Forward),
            property_id,
            Value::Int64(args.value),
        )
        .map_err(|e| e.to_string())?;
    let index = wasm_index_client_holder().ok_or("federation not configured")?;
    let ix = &index as &dyn PropertyIndexLookup;
    pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    edge_pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Deletes the directed edge `source -> target` and flushes the resulting index
/// posting removal (PocketIC E2E only).
///
/// Removes the first (rank 0) of the parallel edges `source -> target`, so the
/// later ones move down a rank. Used in place of GQL `DELETE` because the
/// federated index-served edge `DELETE` plan does not carry the edge element
/// binding to the shard.
#[cfg(feature = "pocket-ic-e2e")]
pub async fn e2e_delete_directed_edge_with_property(
    args: super::types::E2eDeleteDirectedEdgeArgs,
) -> Result<(), String> {
    use crate::facade::EdgeHandle;
    use crate::index::{edge_pending, pending};
    use gleaph_graph_kernel::entry::TaggedEdgeLabelId;
    use gleaph_graph_kernel::entry::VertexId;

    let store = GraphStore::new();
    let source = VertexId::from(args.source_local_vertex_id);
    let target = VertexId::from(args.target_local_vertex_id);
    let edge = store
        .directed_out_edges(source)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|edge| edge.neighbor_vid() == target)
        .ok_or("directed edge source -> target not found")?;
    let handle = EdgeHandle::of_row(source, TaggedEdgeLabelId::from_raw(edge.label_id), &edge);
    let _catalog = e2e_router_catalog_guard(&store).await?;
    store
        .delete_edge_by_handle(handle)
        .map_err(|e| e.to_string())?;
    let index = wasm_index_client_holder().ok_or("federation not configured")?;
    let ix = &index as &dyn PropertyIndexLookup;
    pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    edge_pending::flush_pending(Some(ix), None)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Set a sidecar edge property on an existing directed edge (PocketIC E2E only).
///
/// Used to test inline-property precedence: the caller creates an edge with inline property bytes through
/// [`e2e_insert_directed_edge_with_inline_property`], then sets the same property id to a different
/// sidecar value here, and finally reads `e.property` to prove inline property bytes win.
#[cfg(feature = "pocket-ic-e2e")]
pub async fn e2e_set_edge_property(
    args: super::types::E2eSetEdgePropertyArgs,
) -> Result<(), String> {
    use crate::facade::EdgeHandle;
    use gleaph_graph_kernel::entry::PropertyId;
    use gleaph_graph_kernel::entry::TaggedEdgeLabelId;
    use gleaph_graph_kernel::entry::VertexId;
    use leaph_gql::Value;

    let store = GraphStore::new();
    let source = VertexId::from(args.source_local_vertex_id);
    let target = VertexId::from(args.target_local_vertex_id);
    let edge = store
        .directed_out_edges(source)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|edge| edge.neighbor_vid() == target)
        .ok_or("directed edge source -> target not found")?;
    let handle = EdgeHandle::of_row(source, TaggedEdgeLabelId::from_raw(edge.label_id), &edge);
    let property_id = PropertyId::from_raw(args.property_id);
    store
        .set_edge_property(
            handle.occurrence(gleaph_graph_kernel::entry::EdgeOrientation::Forward),
            property_id,
            Value::Int64(args.value),
        )
        .map_err(|e| e.to_string())?;
    // No index/catalog context: the inline read path must ignore this sidecar value regardless of
    // whether an index would have maintained postings for it.
    Ok(())
}

/// Pending deferred-maintenance work items in the stable queue (PocketIC E2E only).
///
/// Lets a test poll for timer-driven drain quiescence after advancing PocketIC
/// time to fire the maintenance timer.
#[cfg(feature = "pocket-ic-e2e")]
pub fn e2e_maintenance_queue_len() -> u64 {
    GraphStore::new().maintenance_queue_len()
}

/// Pending durable derived-index operations in the Plan 0088 outbox (PocketIC E2E only).
#[cfg(feature = "pocket-ic-e2e")]
pub fn e2e_derived_index_outbox_len() -> u64 {
    GraphStore::new().derived_index_outbox_len()
}

/// Whether every durable derived-index row is quarantined rather than retryable (PocketIC E2E
/// only). The total length remains separately observable so an empty queue cannot satisfy this
/// contract accidentally.
#[cfg(feature = "pocket-ic-e2e")]
pub fn e2e_derived_index_outbox_pending_is_empty() -> bool {
    GraphStore::new().derived_index_outbox_pending_is_empty()
}

/// Appends one bounded same-mutation vector group to the real durable outbox and arms its normal
/// maintenance owner (PocketIC E2E only).
#[cfg(feature = "pocket-ic-e2e")]
pub fn e2e_enqueue_vector_outbox(
    operations: Vec<gleaph_graph_kernel::vector_index::VectorEmbeddingSyncOp>,
) -> Result<(), String> {
    const MAX_OPERATIONS: usize = 2;

    let mutation_id = operations
        .first()
        .ok_or_else(|| "vector outbox fixture requires at least one operation".to_owned())?
        .mutation_id;
    if operations.len() > MAX_OPERATIONS {
        return Err(format!(
            "vector outbox fixture accepts at most {MAX_OPERATIONS} operations"
        ));
    }
    if operations
        .iter()
        .any(|operation| operation.mutation_id != mutation_id)
    {
        return Err("vector outbox fixture operations must share one mutation_id".to_owned());
    }

    GraphStore::new().derived_index_outbox_append(
        mutation_id,
        operations
            .into_iter()
            .map(|op| crate::facade::RepairPostingOp::VectorEmbedding { op }),
    );
    crate::facade::maintenance_timer::arm_if_needed();
    Ok(())
}

/// Pending repair-journal operations in stable memory (PocketIC E2E only).
#[cfg(feature = "pocket-ic-e2e")]
pub fn e2e_repair_journal_len() -> u64 {
    GraphStore::new().repair_journal_len()
}

/// Arm (or clear, with `0`) an ADR 0030 unique-effect ack fault (PocketIC E2E only), so the
/// failure-injection suite can trap the Router's `Acquire` ack and exercise re-ack recovery.
/// See [`crate::test_fault`].
#[cfg(feature = "pocket-ic-e2e")]
pub fn e2e_arm_unique_ack_fault(code: u8) -> Result<(), String> {
    let fault = crate::test_fault::fault_from_code(code)
        .ok_or_else(|| format!("unknown graph fault code {code}"))?;
    crate::test_fault::arm(fault);
    Ok(())
}

/// Arm (or clear, with `0`) the one-shot ordered response-loss seam (PocketIC E2E only).
#[cfg(feature = "pocket-ic-e2e")]
pub fn e2e_arm_ordered_response_loss(code: u8) -> Result<(), String> {
    match code {
        0 => crate::test_fault::clear_ordered_response_loss(),
        1 => crate::test_fault::arm_ordered_response_loss(),
        _ => return Err(format!("unknown ordered response-loss code {code}")),
    }
    Ok(())
}

/// Arm or clear the boundary used to lose validated embedding-stamp responses.
#[cfg(feature = "pocket-ic-e2e")]
pub fn e2e_arm_embedding_stamp_response_loss(armed: bool) {
    crate::test_fault::set_embedding_stamp_response_loss(armed);
}

/// Return the ordered dispatch count and one-shot reject-next marker (PocketIC E2E only).
#[cfg(feature = "pocket-ic-e2e")]
pub fn e2e_ordered_dispatch_state() -> Result<(u64, bool), String> {
    Ok(crate::test_fault::ordered_dispatch_state())
}

/// Count of currently pinned (un-acked) unique effects in the outbox (PocketIC E2E only). Lets a
/// test prove a pinned `Acquire` survives a graph mutation-journal eviction (decoupled retention,
/// ADR 0030) and that recovery eventually re-acks it (count returns to 0).
#[cfg(feature = "pocket-ic-e2e")]
pub fn e2e_unique_outbox_len() -> Result<u64, String> {
    Ok(GraphStore::new().e2e_unique_outbox_len())
}

/// Count of entries in the graph mutation journal (PocketIC E2E only).
#[cfg(feature = "pocket-ic-e2e")]
pub fn e2e_mutation_journal_len() -> Result<u64, String> {
    Ok(GraphStore::new().e2e_mutation_journal_len())
}

/// Remove every graph mutation-journal entry below the Router's retired watermark and return the
/// remaining entry count (PocketIC E2E only).
#[cfg(feature = "pocket-ic-e2e")]
pub fn e2e_evict_mutation_journal() -> Result<u64, String> {
    Ok(GraphStore::new().e2e_evict_mutation_journal())
}

/// Reads the `property_id` value of the directed edge `source -> target` through
/// the **reverse** in-edge → edge-alias → canonical-forward path (PocketIC E2E
/// only). Returns `None` when no such in-edge or property is found.
///
/// This is the alias-resolved read seam for ADR 0023 compaction re-keying: a
/// forward-span compaction moves the canonical forward slot and must re-key both
/// the edge-alias canonical target (`move_canonical_target`) and the property
/// sidecar (`EDGE_PROPERTIES`). Resolving the property from the reverse side
/// (`edge_property` → `canonical_edge_handle_for_sidecar` → alias lookup) reads
/// at the *moved* canonical slot, so a stale alias or un-moved sidecar surfaces
/// here as a missing/wrong value — unlike the forward index-served lookup, which
/// only proves the posting was re-keyed.
#[cfg(feature = "pocket-ic-e2e")]
pub fn e2e_reverse_resolved_edge_property(
    args: super::types::E2eReverseResolvedEdgePropertyArgs,
) -> Result<Option<i64>, String> {
    use crate::facade::EdgeHandle;
    use gleaph_graph_kernel::entry::PropertyId;
    use gleaph_graph_kernel::entry::TaggedEdgeLabelId;
    use gleaph_graph_kernel::entry::VertexId;
    use leaph_gql::Value;

    let store = GraphStore::new();
    let source = VertexId::from(args.source_local_vertex_id);
    let target = VertexId::from(args.target_local_vertex_id);
    let property_id = PropertyId::from_raw(args.property_id);

    // Locate the reverse in-edge `target <- source` and rebuild its reverse
    // handle (target row, reverse CSR slot), symmetric to the forward lookup in
    // `e2e_delete_directed_edge_with_property`.
    let Some(in_edge) = store
        .directed_in_edges(target)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|edge| edge.neighbor_vid() == source)
    else {
        return Ok(None);
    };
    let reverse_handle = EdgeHandle::of_row(
        target,
        TaggedEdgeLabelId::from_raw(in_edge.label_id),
        &in_edge,
    );
    match store.edge_property(
        reverse_handle.occurrence(gleaph_graph_kernel::entry::EdgeOrientation::Reverse),
        property_id,
    ) {
        Ok(Some(Value::Int64(v))) => Ok(Some(v)),
        Ok(Some(other)) => Err(format!("unexpected edge property value: {other:?}")),
        Ok(None) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

pub async fn backfill_label_postings(
    args: gleaph_graph_kernel::federation::PostingBackfillArgs,
) -> Result<gleaph_graph_kernel::federation::PostingBackfillResult, String> {
    let store = GraphStore::new();
    let Some(index) = wasm_index_client_holder() else {
        return Err("federation not configured".into());
    };
    crate::index::label_backfill::backfill_label_postings(&store, &index, args).await
}

/// Router → Graph: one step of a default fill (ADR 0149). The vertices it fills queue their
/// index work like any other write; it is delivered before the reply, or by the maintenance timer
/// when delivery fails.
pub async fn default_fill_step(
    request: gleaph_graph_kernel::federation::DefaultFillRequest,
) -> Result<gleaph_graph_kernel::federation::DefaultFillProgress, String> {
    let store = GraphStore::new();
    let _text_catalog = crate::index::text_catalog_context::enter_from_router(&store).await;
    let _catalog = crate::index::catalog_context::enter(request.catalog);
    let progress = store.default_fill_step(&request.step);
    crate::index::text_pending::persist_pending(0);
    #[cfg(target_family = "wasm")]
    if let Some(index) = wasm_index_client_holder() {
        let _ = crate::index::pending::flush_all_pending(
            Some(&index as &dyn PropertyIndexLookup),
            None,
        )
        .await;
    }
    progress
}

/// Router → Graph: one step of building or dropping a per-vertex edge index (ADR 0173). The
/// postings live on this shard, so nothing is delivered elsewhere.
pub fn per_vertex_edge_index_step(
    request: gleaph_graph_kernel::federation::PerVertexEdgeIndexRequest,
) -> Result<gleaph_graph_kernel::federation::PerVertexEdgeIndexProgress, String> {
    let store = GraphStore::new();
    let _catalog = crate::index::catalog_context::enter(request.catalog);
    store
        .per_vertex_edge_index_step(&request.step)
        .map_err(|error| error.to_string())
}

pub async fn backfill_vertex_property_postings(
    req: gleaph_graph_kernel::federation::VertexPropertyBackfillRequest,
) -> Result<gleaph_graph_kernel::federation::PostingBackfillResult, String> {
    let store = GraphStore::new();
    let Some(index) = wasm_index_client_holder() else {
        return Err("federation not configured".into());
    };
    // ADR 0023: the router supplies the indexed catalog per backfill step.
    let _catalog = crate::index::catalog_context::enter(req.catalog);
    crate::index::vertex_property_backfill::backfill_vertex_property_postings(
        &store, &index, req.args,
    )
    .await
}

pub async fn backfill_edge_property_postings(
    req: gleaph_graph_kernel::federation::EdgePropertyBackfillRequest,
) -> Result<gleaph_graph_kernel::federation::EdgePostingBackfillResult, String> {
    let store = GraphStore::new();
    let Some(index) = wasm_index_client_holder() else {
        return Err("federation not configured".into());
    };
    let _catalog = crate::index::catalog_context::enter(req.catalog);
    crate::index::edge_property_backfill::backfill_edge_property_postings(&store, &index, req.args)
        .await
}

const MAX_BULK_INGEST_FINALIZE_VERTICES: usize = 256;

pub fn finalize_bulk_ingest(
    args: gleaph_graph_kernel::federation::BulkIngestFinalizeArgs,
) -> Result<gleaph_graph_kernel::federation::BulkIngestFinalizeResult, String> {
    use crate::facade::{BulkIngestFinalizeReport, BulkIngestFinalizeSpec};
    use gleaph_graph_kernel::entry::VertexId;

    let store = GraphStore::new();
    let routing = store
        .federation_routing()
        .ok_or("federation routing not configured")?;
    if routing.shard_id != args.target_shard_id {
        return Err(format!(
            "target_shard_id {} does not match this graph shard {}",
            args.target_shard_id, routing.shard_id
        ));
    }
    let total_vertices = args
        .forward_vertices
        .len()
        .checked_add(args.reverse_vertices.len())
        .ok_or("vertex list length overflow")?;
    if total_vertices > MAX_BULK_INGEST_FINALIZE_VERTICES {
        return Err(format!(
            "vertex list too long: {total_vertices} > {MAX_BULK_INGEST_FINALIZE_VERTICES}"
        ));
    }
    let spec = BulkIngestFinalizeSpec {
        forward_vertices: args
            .forward_vertices
            .iter()
            .copied()
            .map(VertexId::from)
            .collect(),
        reverse_vertices: args
            .reverse_vertices
            .iter()
            .copied()
            .map(VertexId::from)
            .collect(),
    };

    let report = if args.enqueue {
        store
            .finalize_bulk_ingest(&spec)
            .map_err(|e| e.to_string())?
    } else {
        let maintenance = store
            .run_bulk_ingest_finalize_drain()
            .map_err(|e| e.to_string())?;
        BulkIngestFinalizeReport {
            maintenance,
            queued_forward: 0,
            queued_reverse: 0,
        }
    };

    Ok(gleaph_graph_kernel::federation::BulkIngestFinalizeResult {
        queued_forward: report.queued_forward,
        queued_reverse: report.queued_reverse,
        processed_work_items: report.maintenance.processed_work_items,
        remaining_queue_len: report.maintenance.remaining_queue_len,
        instruction_budget_exhausted: report.maintenance.instruction_budget_exhausted,
        instructions_used: report.maintenance.instructions_used,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use candid::Principal;
    use gleaph_gql_ic::encode_gql_params_blob;
    use gleaph_graph_kernel::declared_number::{DeclaredNumber, DeclaringLabel};
    use gleaph_graph_kernel::entry::VertexId;
    use gleaph_graph_kernel::entry::{EdgeLabelId, GraphId, PropertyId};
    use gleaph_graph_kernel::federation::{BulkIngestFinalizeArgs, ElementIdEncodingKey, ShardId};
    use gleaph_graph_kernel::plan_exec::{
        GraphOrderedEdgeBatchResultV1, GraphOrderedVertexBatchResultV1, OrderedEdgeBatchGraphArgs,
        OrderedEdgeBatchGraphArgsV1, OrderedEdgeBatchGraphItemV1, OrderedEdgeBatchGraphRequest,
        OrderedEdgeBatchGraphRequestV1, OrderedMixedBatchGraphArgs, OrderedMixedBatchGraphArgsV1,
        OrderedMixedBatchGraphRequest, OrderedMixedBatchGraphRequestV1,
        OrderedMixedGraphEdgeItemV1, OrderedMixedGraphEndpointV1, OrderedMixedGraphOperationV1,
        OrderedVertexBatchGraphArgs, OrderedVertexBatchGraphArgsV1, OrderedVertexBatchGraphItemV1,
        OrderedVertexBatchGraphRequest, OrderedVertexBatchGraphRequestV1, ResolvedLabelTable,
        ResolvedPropertyTable, SeedBindingEntry, SeedBindingsWire, SeedRelationWire,
        ordered_edge_batch_graph_request_fingerprint,
        ordered_mixed_batch_graph_request_fingerprint,
        ordered_vertex_batch_graph_request_fingerprint,
    };
    use leaph_gql::Value;
    use leaph_gql::ast::{CmpOp, Expr, ExprKind};
    use leaph_gql::types::LabelExpr;
    use leaph_gql_planner::plan::ScanValue;
    use leaph_gql_planner::plan::{PhysicalPlan, PlanOp, ProjectColumn};
    use leaph_gql_planner::wire::encode_block_plans;

    const TEST_SHARD_ID: ShardId = ShardId::new(0);
    const TEST_ELEMENT_ID_ENCODING_KEY: [u8; 16] = ElementIdEncodingKey::host_test_fixture().0;

    #[test]
    fn ordered_batch_instruction_admission_is_derived_from_shared_budget() {
        let per_operation = gleaph_graph_kernel::GRAPH_BATCH_INSTRUCTION_ESTIMATE_PER_OPERATION;
        let max_operations = gleaph_graph_kernel::MAX_DYNAMIC_UPDATE_INSTRUCTIONS / per_operation;
        assert!(ensure_ordered_batch_instruction_budget(max_operations as usize, "test").is_ok());
        assert!(
            ensure_ordered_batch_instruction_budget((max_operations + 1) as usize, "test").is_err()
        );
    }

    #[test]
    fn execute_plan_result_payload_guard_accepts_boundary_and_rejects_next_byte() {
        let limit = gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES;
        let result = |payload_len| ExecutePlanResult {
            row_count: 0,
            rows_blob: Some(vec![0; payload_len]),
            hot_forward_vertices: gleaph_graph_kernel::federation::LocalVertexIds::new(),
            search_chain_receipt: None,
            next_page: None,
            walk_exits_blob: None,
        };
        let mut low = 0usize;
        let mut high = limit;
        while low < high {
            let mid = low + (high - low).div_ceil(2);
            if ensure_execute_plan_result_payload(&result(mid), "test").is_ok() {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        assert!(ensure_execute_plan_result_payload(&result(low), "test").is_ok());
        assert!(ensure_execute_plan_result_payload(&result(low + 1), "test").is_err());
    }

    fn attach_test_federation(shard_id: ShardId) {
        let mut metadata = GraphMetadata::default();
        metadata.set_federation_routing(Some(FederationRouting {
            router_canister: Principal::management_canister(),
            index_canister: Principal::management_canister(),
            shard_id,
            vector_canister: None,
            text_targets: Default::default(),
        }));
        GraphStore::new()
            .set_metadata(metadata)
            .expect("attach federation routing");
    }

    fn label_intersection_plan_with_seeds(
        store: &GraphStore,
        person_label: &str,
        employee_label: &str,
    ) -> (Vec<u8>, Vec<u8>, u32) {
        let vid = store
            .insert_vertex_named([person_label, employee_label], Vec::<(&str, Value)>::new())
            .expect("vertex with both labels");
        let _person_only = store
            .insert_vertex_named([person_label], Vec::<(&str, Value)>::new())
            .expect("person only");
        let local_vid = u32::try_from(u64::from(vid)).expect("local vertex id");
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some(person_label.into()),
                property_projection: None,
            },
            PlanOp::PropertyFilter {
                predicates: vec![Expr::new(ExprKind::IsLabeled {
                    expr: Box::new(Expr::new(ExprKind::Variable("n".into()))),
                    label: LabelExpr::Name(employee_label.into()),
                    negated: false,
                })],
                stage: 0,
            },
            PlanOp::Project {
                columns: vec![ProjectColumn {
                    expr: Expr::new(ExprKind::Variable("n".into())),
                    alias: Some("n".into()),
                }],
                distinct: false,
            },
        ]);
        let plan_blob = encode_block_plans(&[plan], false).expect("encode plan");
        let seeds = SeedBindingsWire::Relation(SeedRelationWire {
            entries: vec![SeedBindingEntry {
                variable: "n".into(),
                local_vertex_ids: vec![local_vid],
                local_edge_postings: Vec::new(),
            }],
            rows: Vec::new(),
            complete_prefix_rows: false,
        });
        let seed_blob = gleaph_graph_kernel::seed_wire::encode_seed_bindings(&seeds);
        (plan_blob, seed_blob, local_vid)
    }

    #[test]
    fn ordered_vertex_handler_commits_and_replays_the_vertex_receipt() {
        let request = OrderedVertexBatchGraphRequest::V1(OrderedVertexBatchGraphRequestV1 {
            graph_id: GraphId::from_raw(72),
            target_shard_id: TEST_SHARD_ID,
            target_graph_canister: Principal::management_canister(),
            resolved_labels: ResolvedLabelTable::default(),
            resolved_properties: ResolvedPropertyTable::default(),
            items: vec![OrderedVertexBatchGraphItemV1 {
                resolved_vertex_labels: vec![72],
                resolved_initial_properties: vec![
                    gleaph_graph_kernel::plan_exec::ResolvedOrderedEdgePropertyV1 {
                        property_id: PropertyId::from_raw(72),
                        value: Value::Int64(42).to_binary_bytes().expect("encode property"),
                    },
                ],
            }],
        });
        let fingerprint =
            ordered_vertex_batch_graph_request_fingerprint(&request).expect("fingerprint");
        let args = OrderedVertexBatchGraphArgs::V1(OrderedVertexBatchGraphArgsV1 {
            mutation_id: 72_001.into(),
            graph_request_fingerprint: fingerprint,
            execution_mode: OrderedBatchExecutionModeV1::Atomic,
            indexed_property_catalog: gleaph_graph_kernel::index::IndexedPropertyCatalog::default(),
            request,
        });
        let result = pollster::block_on(execute_ordered_vertex_batch(args.clone()))
            .expect("vertex batch execution");
        let GraphOrderedVertexBatchResult::V1(GraphOrderedVertexBatchResultV1::Completed(receipt)) =
            &result
        else {
            panic!("expected completed vertex receipt");
        };
        assert_eq!(receipt.logical_vertex_count, 1);
        assert_eq!(receipt.hot_forward_vertices.len(), 1);
        assert_eq!(receipt.allocated_vertex_ids.len(), 1);
        let first = receipt
            .emitted_delta_first_seq
            .expect("vertex batch must emit its label delta");
        assert_eq!(receipt.emitted_delta_last_seq, Some(first));
        let pending = GraphStore::new().pending_label_stats_deltas(0.into(), 10);
        let event = pending
            .iter()
            .find(|event| event.mutation_id == MutationId::new(72_001))
            .expect("vertex batch label delta is pending");
        assert_eq!(
            event.label_stats_delta,
            gleaph_graph_kernel::plan_exec::LabelStatsDelta {
                vertex: vec![(gleaph_graph_kernel::entry::VertexLabelId::from_raw(72), 1)],
                edge: Vec::new(),
            }
        );
        let replay =
            pollster::block_on(execute_ordered_vertex_batch(args)).expect("vertex batch replay");
        assert_eq!(result, replay);
    }

    #[test]
    fn ordered_vertex_batch_queues_postings_for_cataloged_properties() {
        attach_test_federation(TEST_SHARD_ID);
        crate::index::pending::clear_pending();
        let property_id = PropertyId::from_raw(79);
        let target_physical_index_id =
            gleaph_graph_kernel::index::PhysicalIndexId::new(900_079).expect("target physical id");
        let decoy_physical_index_id =
            gleaph_graph_kernel::index::PhysicalIndexId::new(900_078).expect("decoy physical id");
        let request = OrderedVertexBatchGraphRequest::V1(OrderedVertexBatchGraphRequestV1 {
            graph_id: GraphId::from_raw(79),
            target_shard_id: TEST_SHARD_ID,
            target_graph_canister: Principal::management_canister(),
            resolved_labels: ResolvedLabelTable::default(),
            resolved_properties: ResolvedPropertyTable::default(),
            items: vec![OrderedVertexBatchGraphItemV1 {
                resolved_vertex_labels: vec![79],
                resolved_initial_properties: vec![
                    gleaph_graph_kernel::plan_exec::ResolvedOrderedEdgePropertyV1 {
                        property_id,
                        value: Value::Text("indexed".into())
                            .to_binary_bytes()
                            .expect("encode property"),
                    },
                ],
            }],
        });
        let fingerprint =
            ordered_vertex_batch_graph_request_fingerprint(&request).expect("fingerprint");
        let args = OrderedVertexBatchGraphArgs::V1(OrderedVertexBatchGraphArgsV1 {
            mutation_id: 79_001.into(),
            graph_request_fingerprint: fingerprint,
            execution_mode: OrderedBatchExecutionModeV1::Atomic,
            indexed_property_catalog: gleaph_graph_kernel::index::IndexedPropertyCatalog {
                vertex_indexes: vec![
                    gleaph_graph_kernel::index::IndexedVertexMembership {
                        physical_index_id: target_physical_index_id,
                        catalog_epoch: 1,
                        phase: gleaph_graph_kernel::index::IndexMaintenancePhase::Active,
                        property_id: property_id.raw(),
                        label_id: 79,
                        field_path: String::new(),
                        ancestor_property_id: 0,
                    },
                    gleaph_graph_kernel::index::IndexedVertexMembership {
                        physical_index_id: decoy_physical_index_id,
                        catalog_epoch: 1,
                        phase: gleaph_graph_kernel::index::IndexMaintenancePhase::Sealing,
                        property_id: property_id.raw(),
                        label_id: 178,
                        field_path: String::new(),
                        ancestor_property_id: 0,
                    },
                ],
                edge_indexes: Vec::new(),
            },
            request,
        });
        let result =
            pollster::block_on(execute_ordered_vertex_batch(args.clone())).expect("vertex batch");
        let GraphOrderedVertexBatchResult::V1(GraphOrderedVertexBatchResultV1::Completed(receipt)) =
            &result
        else {
            panic!("expected completed vertex receipt");
        };
        assert_eq!(receipt.allocated_vertex_ids.len(), 1);
        let pending = crate::index::pending::take_pending();
        assert_eq!(
            pending.len(),
            1,
            "ordered vertex batch must emit one posting total"
        );
        assert_eq!(
            pending
                .iter()
                .filter(|op| matches!(
                    op,
                    crate::index::pending::PendingPostingOp::Insert {
                        physical_index_id,
                        property_id: 79,
                        vertex_id,
                        ..
                    } if *physical_index_id == target_physical_index_id
                        && *vertex_id == receipt.allocated_vertex_ids[0]
                ))
                .count(),
            1,
            "the canonical label's target namespace must receive exactly one posting: {pending:?}"
        );
        assert_eq!(
            pending
                .iter()
                .filter(|op| matches!(
                    op,
                    crate::index::pending::PendingPostingOp::Insert {
                        physical_index_id,
                        ..
                    }
                    | crate::index::pending::PendingPostingOp::Remove {
                        physical_index_id,
                        ..
                    } if *physical_index_id == decoy_physical_index_id
                ))
                .count(),
            0,
            "the same-property different-label Sealing decoy must receive no posting: {pending:?}"
        );
        // Replay returns the stored journal result without re-executing, so it must not re-queue.
        pollster::block_on(execute_ordered_vertex_batch(args)).expect("vertex batch replay");
        assert!(
            crate::index::pending::take_pending().is_empty(),
            "replay must not re-queue postings"
        );
    }

    #[test]
    fn ordered_vertex_handler_preserves_non_sorted_allocator_order_through_journal_replay() {
        let property_id = PropertyId::from_raw(74);
        let request = OrderedVertexBatchGraphRequest::V1(OrderedVertexBatchGraphRequestV1 {
            graph_id: GraphId::from_raw(74),
            target_shard_id: TEST_SHARD_ID,
            target_graph_canister: Principal::management_canister(),
            resolved_labels: ResolvedLabelTable::default(),
            resolved_properties: ResolvedPropertyTable::default(),
            items: vec![
                OrderedVertexBatchGraphItemV1 {
                    resolved_vertex_labels: Vec::new(),
                    resolved_initial_properties: vec![
                        gleaph_graph_kernel::plan_exec::ResolvedOrderedEdgePropertyV1 {
                            property_id,
                            value: Value::Int64(101)
                                .to_binary_bytes()
                                .expect("encode first vertex property"),
                        },
                    ],
                },
                OrderedVertexBatchGraphItemV1 {
                    resolved_vertex_labels: Vec::new(),
                    resolved_initial_properties: vec![
                        gleaph_graph_kernel::plan_exec::ResolvedOrderedEdgePropertyV1 {
                            property_id,
                            value: Value::Int64(202)
                                .to_binary_bytes()
                                .expect("encode second vertex property"),
                        },
                    ],
                },
            ],
        });
        let fingerprint =
            ordered_vertex_batch_graph_request_fingerprint(&request).expect("fingerprint");
        let args = OrderedVertexBatchGraphArgs::V1(OrderedVertexBatchGraphArgsV1 {
            mutation_id: 74_001.into(),
            graph_request_fingerprint: fingerprint,
            execution_mode: OrderedBatchExecutionModeV1::Atomic,
            indexed_property_catalog: gleaph_graph_kernel::index::IndexedPropertyCatalog::default(),
            request,
        });

        let allocation_order_guard =
            crate::facade::mutation_executor::test_bulk_vertex_allocation_order(vec![1, 0]);
        let result = pollster::block_on(execute_ordered_vertex_batch(args.clone()))
            .expect("vertex batch execution");
        let GraphOrderedVertexBatchResult::V1(GraphOrderedVertexBatchResultV1::Completed(receipt)) =
            &result
        else {
            panic!("expected completed vertex receipt");
        };
        assert_eq!(receipt.allocated_vertex_ids.len(), 2);
        assert!(
            receipt.allocated_vertex_ids[0] > receipt.allocated_vertex_ids[1],
            "the test allocator deliberately returns a non-sorted ordinal sequence"
        );
        let store = GraphStore::new();
        assert_eq!(
            store.vertex_property(VertexId::from(receipt.allocated_vertex_ids[0]), property_id),
            Some(Value::Int64(101)),
            "first returned ID must own the first input vertex contents"
        );
        assert_eq!(
            store.vertex_property(VertexId::from(receipt.allocated_vertex_ids[1]), property_id),
            Some(Value::Int64(202)),
            "second returned ID must own the second input vertex contents"
        );
        let journal = store
            .mutation_journal_entry(74_001.into())
            .expect("ordered vertex journal entry");
        assert_eq!(
            journal.allocated_vertex_ids(),
            Some(receipt.allocated_vertex_ids.as_slice())
        );
        drop(allocation_order_guard);

        let replay =
            pollster::block_on(execute_ordered_vertex_batch(args)).expect("vertex batch replay");
        assert_eq!(result, replay);
    }

    /// An edge label `ROAD` that may only connect a `City` to a `City`.
    fn city_roads() -> (ResolvedLabelTable, u16, u16, EdgeLabelId) {
        use gleaph_graph_kernel::plan_exec::{
            EndpointOrientation, ResolvedEdgeEndpoints, ResolvedEdgeLabel,
        };
        let (city, person) = (5, 6);
        let road = EdgeLabelId::from_raw(7);
        let table = ResolvedLabelTable {
            edge: vec![
                ResolvedEdgeLabel::new(
                    "ROAD",
                    road,
                    gleaph_graph_kernel::entry::EdgeInlinePropertyProfile::no_inline_property(),
                )
                .with_endpoints(vec![ResolvedEdgeEndpoints {
                    source: vec![gleaph_graph_kernel::entry::VertexLabelId::from_raw(city)],
                    destination: vec![gleaph_graph_kernel::entry::VertexLabelId::from_raw(city)],
                    orientation: EndpointOrientation::Directed,
                }]),
            ],
            ..ResolvedLabelTable::default()
        };
        (table, city, person, road)
    }

    #[test]
    fn ordered_batches_refuse_an_edge_the_graph_type_does_not_allow() {
        let (table, city, person, road) = city_roads();
        let vertex = |label: u16| {
            OrderedMixedGraphOperationV1::Vertex(OrderedVertexBatchGraphItemV1 {
                resolved_vertex_labels: vec![label],
                resolved_initial_properties: Vec::new(),
            })
        };
        let mixed = |operations| {
            let request = OrderedMixedBatchGraphRequest::V1(OrderedMixedBatchGraphRequestV1 {
                graph_id: GraphId::from_raw(74),
                target_shard_id: TEST_SHARD_ID,
                target_graph_canister: Principal::management_canister(),
                resolved_labels: table.clone(),
                resolved_properties: ResolvedPropertyTable::default(),
                operations,
            });
            OrderedMixedBatchGraphArgs::V1(OrderedMixedBatchGraphArgsV1 {
                mutation_id: 74_001.into(),
                graph_request_fingerprint: ordered_mixed_batch_graph_request_fingerprint(&request)
                    .expect("fingerprint"),
                execution_mode: OrderedBatchExecutionModeV1::Atomic,
                indexed_property_catalog:
                    gleaph_graph_kernel::index::IndexedPropertyCatalog::default(),
                request,
            })
        };
        let edge = |source, target| {
            OrderedMixedGraphOperationV1::Edge(OrderedMixedGraphEdgeItemV1 {
                source,
                target,
                directed: true,
                catalog_edge_label_id: Some(road),
                inline_property_bytes: Vec::new(),
                resolved_initial_edge_properties: Vec::new(),
            })
        };
        let before = GraphStore::new().vertex_count();
        let error = pollster::block_on(execute_ordered_mixed_batch(mixed(vec![
            vertex(city),
            vertex(person),
            edge(
                OrderedMixedGraphEndpointV1::NewVertexOrdinal(0),
                OrderedMixedGraphEndpointV1::NewVertexOrdinal(1),
            ),
        ])))
        .expect_err("a road to a person");
        assert!(error.contains("ROAD"), "{error}");
        assert_eq!(
            GraphStore::new().vertex_count(),
            before,
            "the refusal comes before the vertex phase"
        );

        // The edge batch reads the labels of the vertices already stored.
        let store = GraphStore::new();
        let labelled = |label: u16| {
            let vertex = store.insert_vertex().expect("vertex");
            store
                .add_vertex_label(
                    vertex,
                    gleaph_graph_kernel::entry::VertexLabelId::from_raw(label),
                )
                .expect("label");
            vertex
        };
        let (tokyo, ann) = (labelled(city), labelled(person));
        let request = OrderedEdgeBatchGraphRequest::V1(OrderedEdgeBatchGraphRequestV1 {
            graph_id: GraphId::from_raw(74),
            target_shard_id: TEST_SHARD_ID,
            target_graph_canister: Principal::management_canister(),
            resolved_labels: table,
            resolved_properties: ResolvedPropertyTable::default(),
            items: vec![OrderedEdgeBatchGraphItemV1 {
                source_local_vertex_id: tokyo.into(),
                target: gleaph_graph_kernel::plan_exec::OrderedEdgeTargetV1::Local(ann.into()),
                directed: true,
                catalog_edge_label_id: Some(road),
                inline_property_bytes: Vec::new(),
                resolved_initial_edge_properties: Vec::new(),
            }],
        });
        for execution_mode in [
            OrderedBatchExecutionModeV1::Atomic,
            OrderedBatchExecutionModeV1::Resumable,
        ] {
            let args = OrderedEdgeBatchGraphArgs::V1(OrderedEdgeBatchGraphArgsV1 {
                mutation_id: 74_002.into(),
                graph_request_fingerprint: ordered_edge_batch_graph_request_fingerprint(&request)
                    .expect("fingerprint"),
                execution_mode,
                indexed_property_catalog:
                    gleaph_graph_kernel::index::IndexedPropertyCatalog::default(),
                request: request.clone(),
            });
            let error = pollster::block_on(execute_ordered_edge_batch(args))
                .expect_err("a road from a city to a person");
            assert!(error.contains("ROAD"), "{execution_mode:?}: {error}");
        }
        assert!(store.directed_out_edges(tokyo).expect("edges").is_empty());
    }

    #[test]
    fn ordered_mixed_handler_preserves_non_sorted_allocator_order_through_journal_replay() {
        let property_id = PropertyId::from_raw(73);
        let request = OrderedMixedBatchGraphRequest::V1(OrderedMixedBatchGraphRequestV1 {
            graph_id: GraphId::from_raw(73),
            target_shard_id: TEST_SHARD_ID,
            target_graph_canister: Principal::management_canister(),
            resolved_labels: ResolvedLabelTable::default(),
            resolved_properties: ResolvedPropertyTable::default(),
            operations: vec![
                OrderedMixedGraphOperationV1::Vertex(OrderedVertexBatchGraphItemV1 {
                    resolved_vertex_labels: Vec::new(),
                    resolved_initial_properties: vec![
                        gleaph_graph_kernel::plan_exec::ResolvedOrderedEdgePropertyV1 {
                            property_id,
                            value: Value::Int64(303)
                                .to_binary_bytes()
                                .expect("encode first mixed vertex property"),
                        },
                    ],
                }),
                OrderedMixedGraphOperationV1::Vertex(OrderedVertexBatchGraphItemV1 {
                    resolved_vertex_labels: Vec::new(),
                    resolved_initial_properties: vec![
                        gleaph_graph_kernel::plan_exec::ResolvedOrderedEdgePropertyV1 {
                            property_id,
                            value: Value::Int64(404)
                                .to_binary_bytes()
                                .expect("encode second mixed vertex property"),
                        },
                    ],
                }),
                OrderedMixedGraphOperationV1::Edge(OrderedMixedGraphEdgeItemV1 {
                    source: OrderedMixedGraphEndpointV1::NewVertexOrdinal(0),
                    target: OrderedMixedGraphEndpointV1::NewVertexOrdinal(1),
                    directed: true,
                    catalog_edge_label_id: None,
                    inline_property_bytes: Vec::new(),
                    resolved_initial_edge_properties: Vec::new(),
                }),
            ],
        });
        let fingerprint =
            ordered_mixed_batch_graph_request_fingerprint(&request).expect("fingerprint");
        let args = OrderedMixedBatchGraphArgs::V1(OrderedMixedBatchGraphArgsV1 {
            mutation_id: 73_001.into(),
            graph_request_fingerprint: fingerprint,
            execution_mode: OrderedBatchExecutionModeV1::Atomic,
            indexed_property_catalog: gleaph_graph_kernel::index::IndexedPropertyCatalog::default(),
            request,
        });
        let allocation_start = GraphStore::new().vertex_count();
        let expected_allocated_vertex_ids: Vec<LocalVertexId> = vec![
            allocation_start
                .checked_add(1)
                .expect("second allocated vertex id"),
            allocation_start,
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        let allocation_order_guard =
            crate::facade::mutation_executor::test_bulk_vertex_allocation_order(vec![1, 0]);
        let result = pollster::block_on(execute_ordered_mixed_batch(args.clone()))
            .expect("mixed batch execution");
        let GraphOrderedMixedBatchResult::V1(
            gleaph_graph_kernel::plan_exec::GraphOrderedMixedBatchResultV1::Completed(receipt),
        ) = &result
        else {
            panic!("expected completed mixed receipt");
        };
        assert_eq!(receipt.logical_operation_count, 3);
        assert_eq!(receipt.logical_vertex_count, 2);
        assert_eq!(receipt.logical_edge_count, 1);
        assert_eq!(
            receipt.allocated_vertex_ids, expected_allocated_vertex_ids,
            "mixed receipt must preserve vertex-operation ordinal order"
        );
        assert!(
            receipt.allocated_vertex_ids[0] > receipt.allocated_vertex_ids[1],
            "the test allocator deliberately returns a non-sorted ordinal sequence"
        );
        let store = GraphStore::new();
        assert_eq!(
            store.vertex_property(VertexId::from(receipt.allocated_vertex_ids[0]), property_id),
            Some(Value::Int64(303)),
            "first returned ID must own the first mixed input vertex contents"
        );
        assert_eq!(
            store.vertex_property(VertexId::from(receipt.allocated_vertex_ids[1]), property_id),
            Some(Value::Int64(404)),
            "second returned ID must own the second mixed input vertex contents"
        );
        let journal = store
            .mutation_journal_entry(73_001.into())
            .expect("ordered mixed journal entry");
        assert_eq!(
            journal.allocated_vertex_ids(),
            Some(expected_allocated_vertex_ids.as_slice())
        );
        drop(allocation_order_guard);

        let replay =
            pollster::block_on(execute_ordered_mixed_batch(args)).expect("mixed batch replay");
        assert_eq!(result, replay);
    }

    #[test]
    fn ordered_mixed_post_write_result_validation_failure_panics_instead_of_returning_error() {
        let mutation_id = MutationId::new(73_002);
        let request = OrderedMixedBatchGraphRequest::V1(OrderedMixedBatchGraphRequestV1 {
            graph_id: GraphId::from_raw(75),
            target_shard_id: TEST_SHARD_ID,
            target_graph_canister: Principal::management_canister(),
            resolved_labels: ResolvedLabelTable::default(),
            resolved_properties: ResolvedPropertyTable::default(),
            operations: vec![
                OrderedMixedGraphOperationV1::Vertex(OrderedVertexBatchGraphItemV1 {
                    resolved_vertex_labels: Vec::new(),
                    resolved_initial_properties: Vec::new(),
                }),
                OrderedMixedGraphOperationV1::Vertex(OrderedVertexBatchGraphItemV1 {
                    resolved_vertex_labels: Vec::new(),
                    resolved_initial_properties: Vec::new(),
                }),
                OrderedMixedGraphOperationV1::Edge(OrderedMixedGraphEdgeItemV1 {
                    source: OrderedMixedGraphEndpointV1::NewVertexOrdinal(0),
                    target: OrderedMixedGraphEndpointV1::NewVertexOrdinal(1),
                    directed: true,
                    catalog_edge_label_id: None,
                    inline_property_bytes: Vec::new(),
                    resolved_initial_edge_properties: Vec::new(),
                }),
            ],
        });
        let fingerprint =
            ordered_mixed_batch_graph_request_fingerprint(&request).expect("fingerprint");
        let args = OrderedMixedBatchGraphArgs::V1(OrderedMixedBatchGraphArgsV1 {
            mutation_id,
            graph_request_fingerprint: fingerprint,
            execution_mode: OrderedBatchExecutionModeV1::Atomic,
            indexed_property_catalog: gleaph_graph_kernel::index::IndexedPropertyCatalog::default(),
            request,
        });
        let store = GraphStore::new();
        let allocation_start = store.vertex_count();
        let corruption_guard = test_corrupt_ordered_mixed_result_after_commit();

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pollster::block_on(execute_ordered_mixed_batch(args))
        }));

        assert!(
            outcome.is_err(),
            "invalid post-write mixed result must panic, not return a recoverable Err"
        );
        assert_eq!(
            store.vertex_count(),
            allocation_start + 2,
            "the host-only corruption seam must run after both canonical vertex writes"
        );
        let source = VertexId::from(allocation_start);
        let target = VertexId::from(allocation_start + 1);
        assert!(
            store
                .directed_out_edges(source)
                .expect("committed mixed edge row")
                .iter()
                .any(|edge| edge.neighbor_vid() == target),
            "the host-only corruption seam must run after the canonical edge write"
        );
        assert!(
            store
                .mutation_journal_entry(mutation_id)
                .expect("committed mixed journal entry")
                .is_completed(),
            "the host-only corruption seam must run after journal completion"
        );
        drop(corruption_guard);
    }

    #[test]
    fn ordered_mixed_batch_takes_inline_values_of_the_labels_it_was_sent() {
        attach_test_federation(TEST_SHARD_ID);
        let road = EdgeLabelId::from_raw(8_101);
        let vertex = || {
            OrderedMixedGraphOperationV1::Vertex(OrderedVertexBatchGraphItemV1 {
                resolved_vertex_labels: vec![8_101],
                resolved_initial_properties: Vec::new(),
            })
        };
        let request = OrderedMixedBatchGraphRequest::V1(OrderedMixedBatchGraphRequestV1 {
            graph_id: GraphId::from_raw(82),
            target_shard_id: TEST_SHARD_ID,
            target_graph_canister: Principal::management_canister(),
            resolved_labels: ResolvedLabelTable {
                edge: vec![gleaph_graph_kernel::plan_exec::ResolvedEdgeLabel::new(
                    "MIXED_ROAD",
                    road,
                    gleaph_graph_kernel::entry::EdgeInlinePropertyProfile {
                        byte_width: 2,
                        encoding: gleaph_graph_kernel::entry::EdgeInlinePropertyEncoding::RawU16,
                    },
                )],
                ..ResolvedLabelTable::default()
            },
            resolved_properties: ResolvedPropertyTable::default(),
            operations: vec![
                vertex(),
                vertex(),
                OrderedMixedGraphOperationV1::Edge(OrderedMixedGraphEdgeItemV1 {
                    source: OrderedMixedGraphEndpointV1::NewVertexOrdinal(0),
                    target: OrderedMixedGraphEndpointV1::NewVertexOrdinal(1),
                    directed: true,
                    catalog_edge_label_id: Some(road),
                    inline_property_bytes: vec![7, 0],
                    resolved_initial_edge_properties: Vec::new(),
                }),
            ],
        });
        let result = pollster::block_on(execute_ordered_mixed_batch(
            OrderedMixedBatchGraphArgs::V1(OrderedMixedBatchGraphArgsV1 {
                mutation_id: 82_001.into(),
                graph_request_fingerprint: ordered_mixed_batch_graph_request_fingerprint(&request)
                    .expect("fingerprint"),
                execution_mode: OrderedBatchExecutionModeV1::Atomic,
                indexed_property_catalog:
                    gleaph_graph_kernel::index::IndexedPropertyCatalog::default(),
                request,
            }),
        ))
        .expect("mixed batch");
        let GraphOrderedMixedBatchResult::V1(
            gleaph_graph_kernel::plan_exec::GraphOrderedMixedBatchResultV1::Completed(receipt),
        ) = result
        else {
            panic!("expected completed mixed receipt");
        };
        let out = GraphStore::new()
            .directed_out_edges(receipt.allocated_vertex_ids[0].into())
            .expect("out edges");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].edge_inline_property_bytes(), [7, 0]);
    }

    #[test]
    fn a_resumable_prefix_doubles_its_portions_while_they_are_cheap() {
        // Every item costs 1M: 50 of them cost what one unmeasured item is taken to.
        let spent = Cell::new(0u64);
        let portions = std::cell::RefCell::new(Vec::new());
        let committed = resumable_prefix_len(
            200,
            NonZeroUsize::new(64).expect("nonzero"),
            || spent.get(),
            |portion| {
                spent.set(spent.get() + 1_000_000 * portion.len() as u64);
                portions.borrow_mut().push(portion);
            },
        );
        assert_eq!(committed, 200);
        let portions = portions.into_inner();
        assert_eq!(portions[0], 0..1);
        assert!(portions.windows(2).all(|pair| pair[0].end == pair[1].start));
        let lens: Vec<_> = portions.iter().map(ExactSizeIterator::len).collect();
        assert_eq!(lens, [1, 2, 4, 8, 16, 32, 32, 32, 32, 32, 9]);
    }

    #[test]
    fn ordered_mixed_batch_queues_vertex_and_edge_postings_for_cataloged_scopes() {
        attach_test_federation(TEST_SHARD_ID);
        crate::index::pending::clear_pending();
        crate::index::edge_pending::clear_pending();
        let vertex_property = PropertyId::from_raw(90);
        let edge_property = PropertyId::from_raw(91);
        let target_vertex_physical_index_id =
            gleaph_graph_kernel::index::PhysicalIndexId::new(900_090)
                .expect("target vertex physical id");
        let decoy_vertex_physical_index_id =
            gleaph_graph_kernel::index::PhysicalIndexId::new(900_089)
                .expect("decoy vertex physical id");
        let target_edge_physical_index_id =
            gleaph_graph_kernel::index::PhysicalIndexId::new(900_091)
                .expect("target edge physical id");
        let request = OrderedMixedBatchGraphRequest::V1(OrderedMixedBatchGraphRequestV1 {
            graph_id: GraphId::from_raw(81),
            target_shard_id: TEST_SHARD_ID,
            target_graph_canister: Principal::management_canister(),
            resolved_labels: ResolvedLabelTable::default(),
            resolved_properties: ResolvedPropertyTable::default(),
            operations: vec![
                OrderedMixedGraphOperationV1::Vertex(OrderedVertexBatchGraphItemV1 {
                    resolved_vertex_labels: vec![90],
                    resolved_initial_properties: vec![
                        gleaph_graph_kernel::plan_exec::ResolvedOrderedEdgePropertyV1 {
                            property_id: vertex_property,
                            value: Value::Text("indexed".into())
                                .to_binary_bytes()
                                .expect("encode property"),
                        },
                    ],
                }),
                OrderedMixedGraphOperationV1::Vertex(OrderedVertexBatchGraphItemV1 {
                    resolved_vertex_labels: vec![90],
                    resolved_initial_properties: Vec::new(),
                }),
                OrderedMixedGraphOperationV1::Edge(OrderedMixedGraphEdgeItemV1 {
                    source: OrderedMixedGraphEndpointV1::NewVertexOrdinal(0),
                    target: OrderedMixedGraphEndpointV1::NewVertexOrdinal(1),
                    directed: true,
                    catalog_edge_label_id: Some(EdgeLabelId::from_raw(90)),
                    inline_property_bytes: Vec::new(),
                    resolved_initial_edge_properties: vec![
                        gleaph_graph_kernel::plan_exec::ResolvedOrderedEdgePropertyV1 {
                            property_id: edge_property,
                            value: Value::Int64(5).to_binary_bytes().expect("encode property"),
                        },
                    ],
                }),
            ],
        });
        let fingerprint =
            ordered_mixed_batch_graph_request_fingerprint(&request).expect("fingerprint");
        let args = OrderedMixedBatchGraphArgs::V1(OrderedMixedBatchGraphArgsV1 {
            mutation_id: 81_001.into(),
            graph_request_fingerprint: fingerprint,
            execution_mode: OrderedBatchExecutionModeV1::Atomic,
            indexed_property_catalog: gleaph_graph_kernel::index::IndexedPropertyCatalog {
                vertex_indexes: vec![
                    gleaph_graph_kernel::index::IndexedVertexMembership {
                        physical_index_id: target_vertex_physical_index_id,
                        catalog_epoch: 1,
                        phase: gleaph_graph_kernel::index::IndexMaintenancePhase::Active,
                        property_id: vertex_property.raw(),
                        label_id: 90,
                        field_path: String::new(),
                        ancestor_property_id: 0,
                    },
                    gleaph_graph_kernel::index::IndexedVertexMembership {
                        physical_index_id: decoy_vertex_physical_index_id,
                        catalog_epoch: 1,
                        phase: gleaph_graph_kernel::index::IndexMaintenancePhase::Sealing,
                        property_id: vertex_property.raw(),
                        label_id: 189,
                        field_path: String::new(),
                        ancestor_property_id: 0,
                    },
                ],
                edge_indexes: vec![gleaph_graph_kernel::index::IndexedEdgeMembership {
                    physical_index_id: target_edge_physical_index_id,
                    catalog_epoch: 1,
                    phase: gleaph_graph_kernel::index::IndexMaintenancePhase::Active,
                    label_id: 90,
                    property_id: edge_property.raw(),
                    direction: gleaph_graph_kernel::index::EdgeIndexDirection::Any,
                    field_path: String::new(),
                    placement: gleaph_graph_kernel::index::EdgeIndexPlacement::GraphIndex,
                }],
            },
            request,
        });
        let result =
            pollster::block_on(execute_ordered_mixed_batch(args.clone())).expect("mixed batch");
        let GraphOrderedMixedBatchResult::V1(
            gleaph_graph_kernel::plan_exec::GraphOrderedMixedBatchResultV1::Completed(receipt),
        ) = &result
        else {
            panic!("expected completed mixed receipt");
        };
        assert_eq!(receipt.allocated_vertex_ids.len(), 2);
        assert!(
            receipt.emitted_delta_first_seq.is_some(),
            "mixed batch must emit one combined label delta"
        );
        assert_eq!(
            receipt.emitted_delta_last_seq,
            receipt.emitted_delta_first_seq
        );
        let pending = GraphStore::new().pending_label_stats_deltas(0.into(), 32);
        let mixed_delta = pending
            .iter()
            .find(|event| {
                !event.label_stats_delta.vertex.is_empty()
                    && !event.label_stats_delta.edge.is_empty()
            })
            .expect("mixed batch label delta contains both vertex and edge counts");
        assert_eq!(
            mixed_delta.label_stats_delta.vertex,
            vec![(gleaph_graph_kernel::entry::VertexLabelId::from_raw(90), 2)]
        );
        assert_eq!(
            mixed_delta.label_stats_delta.edge,
            vec![(EdgeLabelId::from_raw(90), 1)]
        );
        let vertex_pending = crate::index::pending::take_pending();
        let edge_pending = crate::index::edge_pending::take_pending();
        assert_eq!(
            vertex_pending.len(),
            1,
            "ordered mixed batch must emit one vertex posting total"
        );
        assert_eq!(
            edge_pending.len(),
            1,
            "ordered mixed batch must emit one edge posting total"
        );
        assert_eq!(
            vertex_pending
                .iter()
                .filter(|op| matches!(
                    op,
                    crate::index::pending::PendingPostingOp::Insert {
                        physical_index_id,
                        property_id: 90,
                        vertex_id,
                        ..
                    } if *physical_index_id == target_vertex_physical_index_id
                        && *vertex_id == receipt.allocated_vertex_ids[0]
                ))
                .count(),
            1,
            "the first canonical-label vertex must receive one target posting: {vertex_pending:?}"
        );
        assert_eq!(
            vertex_pending
                .iter()
                .filter(|op| matches!(
                    op,
                    crate::index::pending::PendingPostingOp::Insert {
                        physical_index_id,
                        ..
                    }
                    | crate::index::pending::PendingPostingOp::Remove {
                        physical_index_id,
                        ..
                    } if *physical_index_id == target_vertex_physical_index_id
                ))
                .count(),
            1,
            "the target vertex namespace must receive exactly one posting: {vertex_pending:?}"
        );
        assert_eq!(
            vertex_pending
                .iter()
                .filter(|op| matches!(
                    op,
                    crate::index::pending::PendingPostingOp::Insert {
                        physical_index_id,
                        ..
                    }
                    | crate::index::pending::PendingPostingOp::Remove {
                        physical_index_id,
                        ..
                    } if *physical_index_id == decoy_vertex_physical_index_id
                ))
                .count(),
            0,
            "the same-property different-label Sealing decoy must receive no posting: {vertex_pending:?}"
        );
        assert_eq!(
            edge_pending.len(),
            1,
            "mixed edge posting count: {edge_pending:?}"
        );
        let expected_edge_label_id = EdgeLabelId::from_raw(90)
            .pack(gleaph_graph_kernel::entry::EdgeDirectedness::Directed)
            .raw();
        let source_vertex_id = VertexId::from(receipt.allocated_vertex_ids[0]);
        let target_vertex_id = VertexId::from(receipt.allocated_vertex_ids[1]);
        let edge = GraphStore::new()
            .directed_out_edges(source_vertex_id)
            .expect("committed mixed edge")
            .into_iter()
            .find(|edge| {
                edge.neighbor_vid() == target_vertex_id && edge.label_id == expected_edge_label_id
            })
            .expect("cataloged mixed edge");
        let expected_owner_vertex_id = u32::try_from(u64::from(source_vertex_id))
            .expect("source vertex id fits edge posting owner");
        let expected_payload_bytes = leaph_gql::value_to_index_key_bytes(&Value::Int64(5))
            .expect("encode edge index key")
            .expect("edge index key present");
        let [
            crate::index::edge_pending::PendingEdgePostingOp::Insert {
                physical_index_id,
                catalog_epoch,
                phase,
                property_id,
                payload_bytes,
                label_id,
                owner_vertex_id,
                target,
                slot_index,
            },
        ] = edge_pending.as_slice()
        else {
            panic!("expected one cataloged mixed edge insertion: {edge_pending:?}");
        };
        assert_eq!(*physical_index_id, target_edge_physical_index_id);
        assert_eq!(*catalog_epoch, 1);
        assert_eq!(
            *phase,
            gleaph_graph_kernel::index::IndexMaintenancePhase::Active
        );
        assert_eq!(*property_id, edge_property.raw());
        assert_eq!(*payload_bytes, expected_payload_bytes);
        assert_eq!(*label_id, expected_edge_label_id);
        assert_eq!(*owner_vertex_id, expected_owner_vertex_id);
        assert_eq!(*target, edge.target.raw());
        assert_eq!(*slot_index, edge.edge_slot_index.raw());
        // Replay returns the stored journal result without re-executing, so it must not re-queue.
        pollster::block_on(execute_ordered_mixed_batch(args)).expect("mixed batch replay");
        assert!(
            crate::index::pending::take_pending().is_empty(),
            "mixed replay must not re-queue vertex postings"
        );
        assert!(
            crate::index::edge_pending::take_pending().is_empty(),
            "mixed replay must not re-queue edge postings"
        );
    }

    /// Scalar handler contract: `execute_plan_update` (single-message update) must omit
    /// the intermediate incomplete journal and keep only the completed journal. Replaying the
    /// same mutation id must therefore not re-execute the mutation.
    #[test]
    fn execute_plan_update_scalar_writes_only_completed_journal() {
        attach_test_federation(TEST_SHARD_ID);
        let plan = PhysicalPlan::from_ops(vec![PlanOp::InsertVertex {
            variable: Some("n".into()),
            labels: vec!["HandlerScalarVertex".into()],
            properties: vec![],
        }]);
        let plan_blob = encode_block_plans(&[plan], true).expect("encode mutation plan");
        let params_blob = encode_gql_params_blob(vec![]).expect("encode params");
        let args = ExecutePlanArgs {
            target_shard_id: TEST_SHARD_ID,
            element_id_encoding_key: TEST_ELEMENT_ID_ENCODING_KEY,
            mutation_id: Some(55.into()),
            caller: Principal::anonymous(),
            plan_blob,
            params_blob,
            mode: GqlExecutionMode::Update,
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
        };

        let first = pollster::block_on(execute_plan_update(args.clone())).expect("first update");
        let journal = GraphStore::new()
            .mutation_journal_entry(55.into())
            .expect("completed journal");
        assert!(
            journal.is_completed(),
            "scalar handler must write only a completed journal"
        );
        let initial_vertex_count = GraphStore::new().vertex_count();
        assert!(
            initial_vertex_count > 0,
            "mutation must create a vertex (got {initial_vertex_count})"
        );

        let second = pollster::block_on(execute_plan_update(args)).expect("replay update");
        assert_eq!(
            second.row_count, first.row_count,
            "replay must return the same row count"
        );
        let final_vertex_count = GraphStore::new().vertex_count();
        assert!(
            final_vertex_count >= initial_vertex_count,
            "completed-journal replay must not remove vertices"
        );
        assert!(
            (final_vertex_count <= initial_vertex_count),
            "completed-journal replay must not re-execute the mutation"
        );
    }

    #[test]
    fn exact_vertex_scalar_journal_records_zero_or_one_and_never_retargets() {
        use gleaph_graph_kernel::plan_exec::SeedVertexBinding;
        attach_test_federation(TEST_SHARD_ID);
        let store = GraphStore::new();
        for (case, expected) in [
            ("live", 1),
            ("missing", 0),
            ("tombstone", 0),
            ("label", 0),
            ("policy", 0),
        ] {
            let label = if case == "label" {
                "OtherExactVertex"
            } else {
                "ExactVertex"
            };
            let target = store
                .insert_vertex_named([label], [("nick", Value::Text("old".into()))])
                .unwrap();
            let decoy = store
                .insert_vertex_named(["ExactVertex"], [("nick", Value::Text("decoy".into()))])
                .unwrap();
            let property = store.property_id("nick").unwrap();
            if case == "tombstone" {
                store.delete_vertex(target).unwrap();
            }
            let local_vertex_id = if case == "missing" {
                u32::MAX
            } else {
                u32::try_from(u64::from(target)).unwrap()
            };
            let predicate = if case == "policy" {
                " WHERE v.nick = 'allowed'"
            } else {
                ""
            };
            let program = leaph_gql::parser::parse(&format!(
                "MATCH (v:ExactVertex){predicate} SET v.nick = 'written' RETURN v.nick"
            ))
            .unwrap();
            let block = program
                .transaction_activity
                .as_ref()
                .unwrap()
                .body
                .as_ref()
                .unwrap();
            let plan = leaph_gql_planner::build_block_plan_with_schema(
                block,
                None,
                &leaph_gql::type_check::NoSchema,
            )
            .unwrap();
            // Leave hydration labels empty to prove the original NodeScan label is checked,
            // independently of the Router's optional hydration constraints.
            let seeds = SeedBindingsWire::MutationTarget(SeedVertexBinding {
                variable: "v".into(),
                local_vertex_id,
                required_vertex_label_ids: Vec::new(),
            });
            let mutation_id = MutationId::new(80_000 + u64::from(target));
            let args = ExecutePlanArgs {
                target_shard_id: TEST_SHARD_ID,
                element_id_encoding_key: TEST_ELEMENT_ID_ENCODING_KEY,
                mutation_id: Some(mutation_id),
                caller: Principal::anonymous(),
                plan_blob: encode_block_plans(&[plan], true).unwrap(),
                params_blob: encode_gql_params_blob(vec![]).unwrap(),
                mode: GqlExecutionMode::Update,
                seed_bindings_blob: Some(gleaph_graph_kernel::seed_wire::encode_seed_bindings(
                    &seeds,
                )),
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
            };
            let first = pollster::block_on(execute_plan_update(args.clone())).expect(case);
            assert_eq!(first.row_count, expected, "{case}");
            let journal = store.mutation_journal_entry(mutation_id).unwrap();
            assert!(journal.is_completed(), "{case}");
            assert_eq!(journal.row_count(), expected, "{case}");
            assert_eq!(
                store.vertex_property(decoy, property),
                Some(Value::Text("decoy".into())),
                "{case}: no scan fallback"
            );
            if case != "tombstone" {
                assert_eq!(
                    store.vertex_property(target, property),
                    Some(Value::Text(
                        if expected == 1 { "written" } else { "old" }.into()
                    )),
                    "{case}"
                );
                // Change canonical state after the receipt: neither positive nor zero-effect
                // replay may execute the SET again, even when eligibility changes.
                store
                    .set_vertex_property(target, property, Value::Text("after-receipt".into()))
                    .unwrap();
                if case == "label" {
                    let label_id = store.vertex_labels(decoy)[0];
                    store.add_vertex_label(target, label_id).unwrap();
                }
            }
            let replay = pollster::block_on(execute_plan_update(args)).expect("receipt replay");
            assert_eq!(replay.row_count, expected, "{case}");
            if case != "tombstone" {
                assert_eq!(
                    store.vertex_property(target, property),
                    Some(Value::Text("after-receipt".into())),
                    "{case}: journal-first replay"
                );
            }
        }
    }

    #[test]
    fn plan_batch_replay_preserves_exact_counts_and_rejects_missing_progress() {
        use ic_stable_structures::Storable;
        let store = GraphStore::new();
        let id = MutationId::new(92_100);
        let args = ExecutePlanArgs {
            target_shard_id: TEST_SHARD_ID,
            element_id_encoding_key: TEST_ELEMENT_ID_ENCODING_KEY,
            mutation_id: Some(id),
            caller: Principal::anonymous(),
            // Replay must precede mutable decoding/execution, so neither blob is executable.
            plan_blob: vec![0],
            params_blob: vec![0],
            mode: GqlExecutionMode::Update,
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
        };
        let request = ExecutePlanBatchArgs {
            operations: vec![args.clone(), args],
            mode: ExecutePlanBatchMode::Fixed,
        };
        store.commit_record_bulk_mutation_journal(
            crate::facade::JournalDelta {
                mutation_id: id,
                row_count: 3,
                emitted_delta_first_seq: Some(7.into()),
                emitted_delta_last_seq: Some(8.into()),
                hot_forward_vertices: vec![3.into(), 9.into()],
            },
            2,
            2,
            vec![3, 0],
            None,
        );
        let saved = store
            .mutation_journal_entry(id)
            .unwrap()
            .to_bytes()
            .into_owned();
        let result = pollster::block_on(execute_plan_update_batch(request.clone())).unwrap();
        assert_eq!(result.next_index, None);
        assert_eq!(
            result
                .results
                .iter()
                .map(|result| result.as_ref().unwrap().row_count)
                .collect::<Vec<_>>(),
            vec![3, 0]
        );
        assert_eq!(
            store
                .mutation_journal_entry(id)
                .unwrap()
                .to_bytes()
                .as_ref(),
            saved
        );
        let mut wrong_count = request.clone();
        wrong_count.operations.pop();
        assert_eq!(pollster::block_on(execute_plan_update_batch(wrong_count)), Err("execute_plan_update_batch: completed bulk journal progress does not match the request".into()));
        assert_eq!(
            store
                .mutation_journal_entry(id)
                .unwrap()
                .to_bytes()
                .as_ref(),
            saved
        );

        store.commit_record_completed_mutation_journal(crate::facade::JournalDelta {
            mutation_id: id,
            row_count: 3,
            emitted_delta_first_seq: None,
            emitted_delta_last_seq: None,
            hot_forward_vertices: vec![],
        });
        let scalar = store.mutation_journal_entry(id).unwrap();
        assert_eq!(
            pollster::block_on(execute_plan_update_batch(request)),
            Err("execute_plan_update_batch: completed bulk journal has no progress".into())
        );
        assert_eq!(store.mutation_journal_entry(id), Some(scalar));
    }

    #[test]
    fn execute_plan_query_seed_bindings_skip_label_intersection() {
        attach_test_federation(TEST_SHARD_ID);
        let store = GraphStore::new();
        let (plan_blob, seed_blob, _local_vid) =
            label_intersection_plan_with_seeds(&store, "HandlerSeedPerson", "HandlerSeedEmployee");
        let params_blob = encode_gql_params_blob(vec![]).expect("encode params");
        let args = ExecutePlanArgs {
            target_shard_id: TEST_SHARD_ID,
            element_id_encoding_key: TEST_ELEMENT_ID_ENCODING_KEY,
            mutation_id: None,
            caller: Principal::anonymous(),
            plan_blob,
            params_blob,
            mode: GqlExecutionMode::Query,
            seed_bindings_blob: Some(seed_blob),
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
        };

        let result = pollster::block_on(execute_plan_query(args)).expect("execute_plan_query");

        assert_eq!(result.row_count, 1);
        let rows_blob = result.rows_blob.expect("query rows_blob");
        let wire = gleaph_gql_ic::GqlWireRows::decode_blob(&rows_blob).expect("decode");
        let materialized =
            crate::plan::plan_query_result_from_ic_wire(wire).expect("materialize rows");
        assert_eq!(materialized.rows.len(), 1);
        assert!(materialized.rows[0].contains_key("n"));
    }

    /// `MSG_CALLER()` in a user-written plan resolves to `ExecutePlanArgs::caller`, the
    /// principal that called the Router, not to the shard's own message caller. One plan blob
    /// serves every caller: the caller travels beside the blob, never inside it.
    #[test]
    fn execute_plan_query_resolves_msg_caller_to_dispatched_caller() {
        use gleaph_gql_ic::value_as_principal;

        attach_test_federation(TEST_SHARD_ID);
        let program = leaph_gql::parser::parse("RETURN MSG_CALLER() AS c").unwrap();
        let block = program
            .transaction_activity
            .as_ref()
            .unwrap()
            .body
            .as_ref()
            .unwrap();
        let plan = leaph_gql_planner::build_block_plan_with_schema(
            block,
            None,
            &leaph_gql::type_check::NoSchema,
        )
        .unwrap();
        let plan_blob = encode_block_plans(&[plan], false).expect("encode query plan");
        let params_blob = encode_gql_params_blob(vec![]).expect("encode params");

        for caller in [
            Principal::from_slice(&[1; 29]),
            Principal::from_slice(&[2; 29]),
        ] {
            let args = ExecutePlanArgs {
                target_shard_id: TEST_SHARD_ID,
                element_id_encoding_key: TEST_ELEMENT_ID_ENCODING_KEY,
                mutation_id: None,
                caller,
                plan_blob: plan_blob.clone(),
                params_blob: params_blob.clone(),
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
            };

            let result =
                pollster::block_on(execute_plan_query(args)).expect("MSG_CALLER() must resolve");

            let rows_blob = result.rows_blob.expect("query rows_blob");
            let wire = gleaph_gql_ic::GqlWireRows::decode_blob(&rows_blob).expect("decode");
            let materialized =
                crate::plan::plan_query_result_from_ic_wire(wire).expect("materialize rows");
            assert_eq!(materialized.rows.len(), 1);
            let cell = materialized.rows[0].get("c").expect("column c");
            assert_eq!(value_as_principal(cell), Some(caller));
        }
    }

    #[test]
    fn execute_plan_query_seed_bindings_skip_equality_index_scan() {
        attach_test_federation(TEST_SHARD_ID);
        let store = GraphStore::new();
        let vid = store
            .insert_vertex_named(["HandlerIxSeedEq"], [("age", Value::Uint8(5))])
            .expect("vertex");
        let local_vid = u32::try_from(u64::from(vid)).expect("local vertex id");
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::IndexScan {
                variable: "n".into(),
                property: "age".into(),
                value: ScanValue::Literal(Value::Int64(5)),
                cmp: CmpOp::Eq,
                property_projection: None,
                ordered_by_sort: None,
            },
            PlanOp::Project {
                columns: vec![ProjectColumn {
                    expr: Expr::new(ExprKind::Variable("n".into())),
                    alias: Some("n".into()),
                }],
                distinct: false,
            },
        ]);
        let plan_blob = encode_block_plans(&[plan], false).expect("encode plan");
        let seeds = SeedBindingsWire::Relation(SeedRelationWire {
            entries: vec![SeedBindingEntry {
                variable: "n".into(),
                local_vertex_ids: vec![local_vid],
                local_edge_postings: Vec::new(),
            }],
            rows: Vec::new(),
            complete_prefix_rows: false,
        });
        let seed_blob = gleaph_graph_kernel::seed_wire::encode_seed_bindings(&seeds);
        let params_blob = encode_gql_params_blob(vec![]).expect("encode params");
        let args = ExecutePlanArgs {
            target_shard_id: TEST_SHARD_ID,
            element_id_encoding_key: TEST_ELEMENT_ID_ENCODING_KEY,
            mutation_id: None,
            caller: Principal::anonymous(),
            plan_blob,
            params_blob,
            mode: GqlExecutionMode::Query,
            seed_bindings_blob: Some(seed_blob),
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
        };

        let result = pollster::block_on(execute_plan_query(args)).expect("execute_plan_query");

        assert_eq!(result.row_count, 1);
    }

    #[test]
    fn execute_plan_query_federated_rejects_index_scan_without_seeds() {
        attach_test_federation(TEST_SHARD_ID);
        let store = GraphStore::new();
        let _ = store
            .insert_vertex_named(["HandlerNoSeedIx"], [("age", Value::Uint8(5))])
            .expect("vertex");
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::IndexScan {
                variable: "n".into(),
                property: "age".into(),
                value: ScanValue::Literal(Value::Int64(5)),
                cmp: CmpOp::Eq,
                property_projection: None,
                ordered_by_sort: None,
            },
            PlanOp::Project {
                columns: vec![ProjectColumn {
                    expr: Expr::new(ExprKind::Variable("n".into())),
                    alias: Some("n".into()),
                }],
                distinct: false,
            },
        ]);
        let plan_blob = encode_block_plans(&[plan], false).expect("encode plan");
        let params_blob = encode_gql_params_blob(vec![]).expect("encode params");
        let args = ExecutePlanArgs {
            target_shard_id: TEST_SHARD_ID,
            element_id_encoding_key: TEST_ELEMENT_ID_ENCODING_KEY,
            mutation_id: None,
            caller: Principal::anonymous(),
            plan_blob,
            params_blob,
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
        };

        let err = pollster::block_on(execute_plan_query(args)).expect_err("missing seeds");
        assert!(
            err.contains("IndexScan(no index client)"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn execute_plan_query_rejects_shard_mismatch() {
        attach_test_federation(TEST_SHARD_ID);
        let store = GraphStore::new();
        let (plan_blob, seed_blob, _) = label_intersection_plan_with_seeds(
            &store,
            "HandlerShardPerson",
            "HandlerShardEmployee",
        );
        let params_blob = encode_gql_params_blob(vec![]).expect("encode params");
        let args = ExecutePlanArgs {
            target_shard_id: ShardId::new(1),
            element_id_encoding_key: TEST_ELEMENT_ID_ENCODING_KEY,
            mutation_id: None,
            caller: Principal::anonymous(),
            plan_blob,
            params_blob,
            mode: GqlExecutionMode::Query,
            seed_bindings_blob: Some(seed_blob),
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
        };

        let err = pollster::block_on(execute_plan_query(args)).expect_err("shard mismatch");
        assert!(
            err.contains("target_shard_id") && err.contains("does not match"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn finalize_bulk_ingest_rejects_shard_mismatch() {
        attach_test_federation(TEST_SHARD_ID);
        let args = BulkIngestFinalizeArgs {
            target_shard_id: ShardId::new(1),
            forward_vertices: vec![LocalVertexId::new(1)].into(),
            reverse_vertices: gleaph_graph_kernel::federation::LocalVertexIds::new(),
            enqueue: true,
        };
        let err = finalize_bulk_ingest(args).expect_err("shard mismatch");
        assert!(
            err.contains("target_shard_id") && err.contains("does not match"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn finalize_bulk_ingest_rejects_vertex_list_over_limit() {
        attach_test_federation(TEST_SHARD_ID);
        let args = BulkIngestFinalizeArgs {
            target_shard_id: TEST_SHARD_ID,
            forward_vertices: vec![0.into(); 200].into(),
            reverse_vertices: vec![0.into(); 57].into(),
            enqueue: true,
        };
        let err = finalize_bulk_ingest(args).expect_err("vertex limit");
        assert!(
            err.contains("vertex list too long"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn ordered_handler_replays_journal_and_rejects_fingerprint_mismatch() {
        let request = OrderedEdgeBatchGraphRequest::V1(OrderedEdgeBatchGraphRequestV1 {
            graph_id: GraphId::from_raw(71),
            target_shard_id: TEST_SHARD_ID,
            target_graph_canister: Principal::management_canister(),
            resolved_labels: ResolvedLabelTable::default(),
            resolved_properties: ResolvedPropertyTable::default(),
            items: vec![OrderedEdgeBatchGraphItemV1 {
                source_local_vertex_id: 3.into(),
                target: gleaph_graph_kernel::plan_exec::OrderedEdgeTargetV1::Local(9.into()),
                directed: true,
                catalog_edge_label_id: None,
                inline_property_bytes: Vec::new(),
                resolved_initial_edge_properties: Vec::new(),
            }],
        });
        let fingerprint =
            ordered_edge_batch_graph_request_fingerprint(&request).expect("fingerprint");
        let args = OrderedEdgeBatchGraphArgs::V1(OrderedEdgeBatchGraphArgsV1 {
            mutation_id: 71_001.into(),
            graph_request_fingerprint: fingerprint,
            execution_mode: OrderedBatchExecutionModeV1::Atomic,
            indexed_property_catalog: gleaph_graph_kernel::index::IndexedPropertyCatalog::default(),
            request: request.clone(),
        });
        let fresh_error = pollster::block_on(execute_ordered_edge_batch(args.clone()))
            .expect_err("fresh path is deferred");
        assert!(
            fresh_error.contains("batch validation failed") && fresh_error.contains("not live"),
            "unexpected fresh-path error: {fresh_error}"
        );

        GraphStore::new().commit_record_completed_ordered_edge_batch_journal(
            crate::facade::JournalDelta {
                mutation_id: 71_001.into(),
                row_count: 1,
                emitted_delta_first_seq: None,
                emitted_delta_last_seq: None,
                hot_forward_vertices: vec![],
            },
            GraphMutationRequestIdentityV1::OrderedEdgeBatch {
                canonical_encoding_version: 1,
                graph_request_fingerprint: fingerprint,
                logical_item_count: 1,
            },
        );
        let replay = pollster::block_on(execute_ordered_edge_batch(args)).expect("journal replay");
        assert!(matches!(
            replay,
            GraphOrderedEdgeBatchResult::V1(GraphOrderedEdgeBatchResultV1::Completed(_))
        ));

        let mut conflicting = request;
        let OrderedEdgeBatchGraphRequest::V1(ref mut request) = conflicting;
        request.items[0].target =
            gleaph_graph_kernel::plan_exec::OrderedEdgeTargetV1::Local(10.into());
        let conflicting_args = OrderedEdgeBatchGraphArgs::V1(OrderedEdgeBatchGraphArgsV1 {
            mutation_id: 71_001.into(),
            graph_request_fingerprint: fingerprint,
            execution_mode: OrderedBatchExecutionModeV1::Atomic,
            indexed_property_catalog: gleaph_graph_kernel::index::IndexedPropertyCatalog::default(),
            request: conflicting,
        });
        let mismatch = pollster::block_on(execute_ordered_edge_batch(conflicting_args))
            .expect_err("fingerprint mismatch must fail before journal lookup");
        assert!(mismatch.contains("fingerprint mismatch"));
    }

    fn record_scalar_outcome(mutation_id: u64, row_count: u64) {
        GraphStore::new().commit_record_completed_mutation_journal(crate::facade::JournalDelta {
            mutation_id: mutation_id.into(),
            row_count,
            emitted_delta_first_seq: None,
            emitted_delta_last_seq: None,
            hot_forward_vertices: vec![],
        });
    }

    /// A retirement carries the Router's watermark, and the Graph raises its own to it and drops the entries below.
    #[test]
    fn retire_handlers_apply_the_routers_watermark() {
        use gleaph_graph_kernel::plan_exec::{
            GraphMutationRequestIdentityV1, OrderedMutationRetirementArgsV1,
            ScalarMutationRetirementArgs, ScalarMutationRetirementArgsV1,
        };
        for id in [10, 11, 12] {
            record_scalar_outcome(id, 1);
        }
        retire_scalar_mutation(ScalarMutationRetirementArgs::V1(
            ScalarMutationRetirementArgsV1 {
                mutation_id: 11.into(),
                row_count: 1,
                retired_below: 11.into(),
            },
        ))
        .expect("scalar retirement");
        let store = GraphStore::new();
        assert_eq!(store.retired_watermark(), MutationId::new(11));
        assert!(store.mutation_journal_entry(10.into()).is_none());
        assert!(
            store.mutation_journal_entry(11.into()).is_some(),
            "the retired mutation itself stays until the watermark passes it"
        );

        let identity = GraphMutationRequestIdentityV1::OrderedEdgeBatch {
            canonical_encoding_version: 1,
            graph_request_fingerprint: [5; 32],
            logical_item_count: 1,
        };
        store.commit_record_completed_ordered_edge_batch_journal(
            crate::facade::JournalDelta {
                mutation_id: 13.into(),
                row_count: 1,
                emitted_delta_first_seq: None,
                emitted_delta_last_seq: None,
                hot_forward_vertices: vec![],
            },
            identity,
        );
        retire_ordered_mutation(OrderedMutationRetirementArgs::V1(
            OrderedMutationRetirementArgsV1 {
                mutation_id: 13.into(),
                graph_request_fingerprint: [5; 32],
                retired_below: 13.into(),
            },
        ))
        .expect("ordered retirement");
        assert_eq!(store.retired_watermark(), MutationId::new(13));
        assert!(store.mutation_journal_entry(11.into()).is_none());
        assert!(store.mutation_journal_entry(12.into()).is_none());
        assert!(store.mutation_journal_entry(13.into()).is_some());
    }

    /// The Router's watermark is the lowest id it may still retire, so one above the mutation it is retiring is a
    /// contradiction the Graph refuses rather than applies.
    #[test]
    fn retire_handler_refuses_a_watermark_past_the_retired_mutation() {
        use gleaph_graph_kernel::plan_exec::{
            ScalarMutationRetirementArgs, ScalarMutationRetirementArgsV1,
        };
        record_scalar_outcome(20, 1);
        record_scalar_outcome(21, 1);
        let error = retire_scalar_mutation(ScalarMutationRetirementArgs::V1(
            ScalarMutationRetirementArgsV1 {
                mutation_id: 20.into(),
                row_count: 1,
                retired_below: 22.into(),
            },
        ))
        .expect_err("a watermark past the retired mutation is refused");
        assert_eq!(error, "retired watermark passes the retired mutation");
        let store = GraphStore::new();
        assert_eq!(
            store.retired_watermark(),
            MutationId::new(0),
            "a refused watermark is not applied"
        );
        assert!(store.mutation_journal_entry(20.into()).is_some());
        assert!(store.mutation_journal_entry(21.into()).is_some());
    }

    #[test]
    fn ordered_handler_commits_supported_clean_slab_request() {
        let store = GraphStore::new();
        let source = store.insert_vertex().expect("source vertex");
        let target = store.insert_vertex().expect("target vertex");
        let label = EdgeLabelId::from_raw(7_104);
        let mutation_id = MutationId::new(71_004_001);
        let request = OrderedEdgeBatchGraphRequest::V1(OrderedEdgeBatchGraphRequestV1 {
            graph_id: GraphId::from_raw(71),
            target_shard_id: TEST_SHARD_ID,
            target_graph_canister: Principal::management_canister(),
            resolved_labels: ResolvedLabelTable::default(),
            resolved_properties: ResolvedPropertyTable::default(),
            items: vec![OrderedEdgeBatchGraphItemV1 {
                source_local_vertex_id: source.into(),
                target: gleaph_graph_kernel::plan_exec::OrderedEdgeTargetV1::Local(target.into()),
                directed: true,
                catalog_edge_label_id: Some(label),
                inline_property_bytes: Vec::new(),
                resolved_initial_edge_properties: Vec::new(),
            }],
        });
        let fingerprint =
            ordered_edge_batch_graph_request_fingerprint(&request).expect("fingerprint");
        let args = OrderedEdgeBatchGraphArgs::V1(OrderedEdgeBatchGraphArgsV1 {
            mutation_id,
            graph_request_fingerprint: fingerprint,
            execution_mode: OrderedBatchExecutionModeV1::Atomic,
            indexed_property_catalog: gleaph_graph_kernel::index::IndexedPropertyCatalog::default(),
            request,
        });

        let result =
            pollster::block_on(execute_ordered_edge_batch(args)).expect("ordered execution");
        let GraphOrderedEdgeBatchResult::V1(GraphOrderedEdgeBatchResultV1::Completed(receipt)) =
            result
        else {
            panic!("expected completed ordered receipt");
        };
        assert_eq!(receipt.logical_edge_count, 1);
        assert!(
            store.mutation_journal_entry(mutation_id).is_some(),
            "fresh ordered execution must persist its journal"
        );
    }

    /// Every batch that a new element can come in keeps its numbers as the types that its labels
    /// declare (ADR 0174), and leaves the numbers of other labels as they are.
    #[test]
    fn ordered_batches_keep_numbers_as_the_declared_types() {
        use gleaph_graph_kernel::declared_number::NumberType;
        use gleaph_graph_kernel::entry::VertexLabelId;
        use gleaph_graph_kernel::plan_exec::{OrderedEdgeTargetV1, ResolvedOrderedEdgePropertyV1};

        const LABEL: u16 = 7_174;
        let price = PropertyId::from_raw(7_174);
        let edge_label = EdgeLabelId::from_raw(LABEL);
        let store = GraphStore::new();
        let graph_id = GraphId::from_raw(74);
        let target_graph_canister = Principal::management_canister();
        let indexed_property_catalog =
            gleaph_graph_kernel::index::IndexedPropertyCatalog::default();
        let mut resolved_properties = ResolvedPropertyTable::default();
        for label in [
            DeclaringLabel::Vertex(VertexLabelId::from_raw(LABEL)),
            DeclaringLabel::Edge(edge_label),
        ] {
            resolved_properties.declared_numbers.push(DeclaredNumber {
                property: price,
                label,
                number: NumberType::Decimal {
                    precision: Some(10),
                    scale: Some(2),
                },
            });
        }
        let written = || {
            vec![ResolvedOrderedEdgePropertyV1 {
                property_id: price,
                value: Value::Float64(2.5).to_binary_bytes().expect("encode"),
            }]
        };
        let kept = Some(Value::Decimal("2.5".parse().expect("decimal")));
        let vertex = |label| OrderedVertexBatchGraphItemV1 {
            resolved_vertex_labels: vec![label],
            resolved_initial_properties: written(),
        };
        let price_of = |id: LocalVertexId| store.vertex_property(id.into(), price);
        let price_from = |id: LocalVertexId| {
            let edges = store.directed_out_edges(id.into()).expect("edges");
            let [edge] = edges.as_slice() else {
                panic!("expected one edge");
            };
            let label = gleaph_graph_kernel::entry::TaggedEdgeLabelId::from_raw(edge.label_id);
            let edge = crate::facade::EdgeHandle::of_row(id.into(), label, edge)
                .occurrence(gleaph_graph_kernel::entry::EdgeOrientation::Forward);
            store.edge_property(edge, price).expect("edge property")
        };

        let mut mutation_id = 74_000;
        for execution_mode in [
            OrderedBatchExecutionModeV1::Atomic,
            OrderedBatchExecutionModeV1::Resumable,
        ] {
            let request = OrderedVertexBatchGraphRequest::V1(OrderedVertexBatchGraphRequestV1 {
                graph_id,
                target_shard_id: TEST_SHARD_ID,
                target_graph_canister,
                resolved_labels: ResolvedLabelTable::default(),
                resolved_properties: resolved_properties.clone(),
                items: vec![vertex(LABEL), vertex(LABEL + 1)],
            });
            mutation_id += 1;
            let args = OrderedVertexBatchGraphArgs::V1(OrderedVertexBatchGraphArgsV1 {
                mutation_id: mutation_id.into(),
                graph_request_fingerprint: ordered_vertex_batch_graph_request_fingerprint(&request)
                    .expect("fingerprint"),
                execution_mode,
                indexed_property_catalog: indexed_property_catalog.clone(),
                request,
            });
            let GraphOrderedVertexBatchResult::V1(GraphOrderedVertexBatchResultV1::Completed(
                receipt,
            )) = pollster::block_on(execute_ordered_vertex_batch(args)).expect("vertex batch")
            else {
                panic!("expected a completed vertex receipt");
            };
            let [declared, other] = receipt.allocated_vertex_ids[..] else {
                panic!("expected two vertices");
            };
            assert_eq!(price_of(declared), kept, "{execution_mode:?}");
            assert_eq!(price_of(other), Some(Value::Float64(2.5)));

            let request = OrderedEdgeBatchGraphRequest::V1(OrderedEdgeBatchGraphRequestV1 {
                graph_id,
                target_shard_id: TEST_SHARD_ID,
                target_graph_canister,
                resolved_labels: ResolvedLabelTable::default(),
                resolved_properties: resolved_properties.clone(),
                items: vec![OrderedEdgeBatchGraphItemV1 {
                    source_local_vertex_id: declared,
                    target: OrderedEdgeTargetV1::Local(other),
                    directed: true,
                    catalog_edge_label_id: Some(edge_label),
                    inline_property_bytes: Vec::new(),
                    resolved_initial_edge_properties: written(),
                }],
            });
            mutation_id += 1;
            let args = OrderedEdgeBatchGraphArgs::V1(OrderedEdgeBatchGraphArgsV1 {
                mutation_id: mutation_id.into(),
                graph_request_fingerprint: ordered_edge_batch_graph_request_fingerprint(&request)
                    .expect("fingerprint"),
                execution_mode,
                indexed_property_catalog: indexed_property_catalog.clone(),
                request,
            });
            pollster::block_on(execute_ordered_edge_batch(args)).expect("edge batch");
            assert_eq!(price_from(declared), kept, "{execution_mode:?}");
        }

        let request = OrderedMixedBatchGraphRequest::V1(OrderedMixedBatchGraphRequestV1 {
            graph_id,
            target_shard_id: TEST_SHARD_ID,
            target_graph_canister,
            resolved_labels: ResolvedLabelTable::default(),
            resolved_properties,
            operations: vec![
                OrderedMixedGraphOperationV1::Vertex(vertex(LABEL)),
                OrderedMixedGraphOperationV1::Vertex(vertex(LABEL)),
                OrderedMixedGraphOperationV1::Edge(OrderedMixedGraphEdgeItemV1 {
                    source: OrderedMixedGraphEndpointV1::NewVertexOrdinal(0),
                    target: OrderedMixedGraphEndpointV1::NewVertexOrdinal(1),
                    directed: true,
                    catalog_edge_label_id: Some(edge_label),
                    inline_property_bytes: Vec::new(),
                    resolved_initial_edge_properties: written(),
                }),
            ],
        });
        let args = OrderedMixedBatchGraphArgs::V1(OrderedMixedBatchGraphArgsV1 {
            mutation_id: 74_100.into(),
            graph_request_fingerprint: ordered_mixed_batch_graph_request_fingerprint(&request)
                .expect("fingerprint"),
            execution_mode: OrderedBatchExecutionModeV1::Atomic,
            indexed_property_catalog,
            request,
        });
        let GraphOrderedMixedBatchResult::V1(
            gleaph_graph_kernel::plan_exec::GraphOrderedMixedBatchResultV1::Completed(receipt),
        ) = pollster::block_on(execute_ordered_mixed_batch(args)).expect("mixed batch")
        else {
            panic!("expected a completed mixed receipt");
        };
        let [first, second] = receipt.allocated_vertex_ids[..] else {
            panic!("expected two vertices");
        };
        assert_eq!(price_of(first), kept);
        assert_eq!(price_of(second), kept);
        assert_eq!(price_from(first), kept);
    }

    #[test]
    fn ordered_handler_publishes_once_and_replays() {
        let store = GraphStore::new();
        let source = store.insert_vertex().expect("source vertex");
        let first_target = store.insert_vertex().expect("first target vertex");
        let second_target = store.insert_vertex().expect("second target vertex");
        let label = EdgeLabelId::from_raw(7_105);
        let mutation_id = MutationId::new(71_005_001);
        let request = OrderedEdgeBatchGraphRequest::V1(OrderedEdgeBatchGraphRequestV1 {
            graph_id: GraphId::from_raw(71),
            target_shard_id: TEST_SHARD_ID,
            target_graph_canister: Principal::management_canister(),
            resolved_labels: ResolvedLabelTable::default(),
            resolved_properties: ResolvedPropertyTable::default(),
            items: vec![
                OrderedEdgeBatchGraphItemV1 {
                    source_local_vertex_id: source.into(),
                    target: gleaph_graph_kernel::plan_exec::OrderedEdgeTargetV1::Local(
                        first_target.into(),
                    ),
                    directed: true,
                    catalog_edge_label_id: Some(label),
                    inline_property_bytes: Vec::new(),
                    resolved_initial_edge_properties: Vec::new(),
                },
                OrderedEdgeBatchGraphItemV1 {
                    source_local_vertex_id: source.into(),
                    target: gleaph_graph_kernel::plan_exec::OrderedEdgeTargetV1::Local(
                        second_target.into(),
                    ),
                    directed: true,
                    catalog_edge_label_id: Some(label),
                    inline_property_bytes: Vec::new(),
                    resolved_initial_edge_properties: Vec::new(),
                },
            ],
        });
        let fingerprint =
            ordered_edge_batch_graph_request_fingerprint(&request).expect("fingerprint");
        let args = OrderedEdgeBatchGraphArgs::V1(OrderedEdgeBatchGraphArgsV1 {
            mutation_id,
            graph_request_fingerprint: fingerprint,
            execution_mode: OrderedBatchExecutionModeV1::Atomic,
            indexed_property_catalog: gleaph_graph_kernel::index::IndexedPropertyCatalog::default(),
            request,
        });

        let result = pollster::block_on(execute_ordered_edge_batch(args.clone()))
            .expect("ordered batch execution");
        let receipt = match result {
            GraphOrderedEdgeBatchResult::V1(GraphOrderedEdgeBatchResultV1::Completed(receipt)) => {
                receipt
            }
            GraphOrderedEdgeBatchResult::V1(_) => panic!("expected completed receipt"),
        };
        assert_eq!(receipt.logical_edge_count, 2);
        let journal = store
            .mutation_journal_entry(mutation_id)
            .expect("execution must persist the ordered journal");
        assert_eq!(journal.row_count(), 2);
        let first_delta_count = store
            .pending_label_stats_deltas(0.into(), 1_000)
            .into_iter()
            .filter(|event| event.mutation_id == mutation_id)
            .count();
        assert_eq!(
            first_delta_count, 1,
            "execution must publish exactly one label delta"
        );
        let outgoing = store.directed_out_edges(source).expect("outgoing edges");
        assert_eq!(outgoing[0].neighbor_vid(), first_target);
        assert_eq!(outgoing[1].neighbor_vid(), second_target);

        let replay = pollster::block_on(execute_ordered_edge_batch(args)).expect("ordered replay");
        assert!(matches!(
            replay,
            GraphOrderedEdgeBatchResult::V1(GraphOrderedEdgeBatchResultV1::Completed(_))
        ));
        let replay_delta_count = store
            .pending_label_stats_deltas(0.into(), 1_000)
            .into_iter()
            .filter(|event| event.mutation_id == mutation_id)
            .count();
        assert_eq!(
            replay_delta_count, 1,
            "journal replay must not publish a second label delta"
        );
        assert_eq!(
            store
                .directed_out_edges(source)
                .expect("outgoing edges after replay")
                .len(),
            2,
            "journal replay must not write canonical edges again"
        );
    }

    #[test]
    fn resumable_vertex_handler_commits_the_budget_fitting_prefix_and_replays() {
        let request = OrderedVertexBatchGraphRequest::V1(OrderedVertexBatchGraphRequestV1 {
            graph_id: GraphId::from_raw(76),
            target_shard_id: TEST_SHARD_ID,
            target_graph_canister: Principal::management_canister(),
            resolved_labels: ResolvedLabelTable::default(),
            resolved_properties: ResolvedPropertyTable::default(),
            items: (0..5)
                .map(|index| OrderedVertexBatchGraphItemV1 {
                    resolved_vertex_labels: vec![76],
                    resolved_initial_properties: vec![
                        gleaph_graph_kernel::plan_exec::ResolvedOrderedEdgePropertyV1 {
                            property_id: PropertyId::from_raw(76),
                            value: Value::Int64(index)
                                .to_binary_bytes()
                                .expect("encode vertex property"),
                        },
                    ],
                })
                .collect(),
        });
        let fingerprint =
            ordered_vertex_batch_graph_request_fingerprint(&request).expect("fingerprint");
        let args = OrderedVertexBatchGraphArgs::V1(OrderedVertexBatchGraphArgsV1 {
            mutation_id: 76_001.into(),
            graph_request_fingerprint: fingerprint,
            execution_mode: OrderedBatchExecutionModeV1::Resumable,
            indexed_property_catalog: gleaph_graph_kernel::index::IndexedPropertyCatalog::default(),
            request,
        });
        // Scripted per-message counter: two items fit, then the projected cost crosses the 40B
        // ceiling so the third item is never started.
        let scripted = Cell::new(0usize);
        let first =
            pollster::block_on(execute_ordered_vertex_batch_impl(args.clone(), move || {
                let call = scripted.get();
                scripted.set(call + 1);
                match call {
                    0 => 0,
                    1 => 10_000,
                    2 => 20_000,
                    3 => 30_000,
                    _ => 38_000_000_000,
                }
            }))
            .expect("resumable vertex execution");
        let GraphOrderedVertexBatchResult::V1(GraphOrderedVertexBatchResultV1::Completed(receipt)) =
            &first
        else {
            panic!("expected completed vertex receipt");
        };
        assert_eq!(
            receipt.logical_vertex_count, 2,
            "resumable execution must commit the budget-fitting prefix"
        );
        assert_eq!(receipt.allocated_vertex_ids.len(), 2);
        assert_eq!(receipt.hot_forward_vertices.len(), 2);
        let journal = GraphStore::new()
            .mutation_journal_entry(76_001.into())
            .expect("resumable execution must persist the prefix journal");
        assert_eq!(journal.row_count(), 2);
        let replay = pollster::block_on(execute_ordered_vertex_batch(args))
            .expect("resumable vertex replay");
        assert_eq!(
            first, replay,
            "replay must return the stored prefix receipt without re-execution"
        );
    }

    fn remote_edge_args(
        mutation_id: MutationId,
        source: VertexId,
        target: GlobalVertexId,
        labels: (ResolvedLabelTable, Option<EdgeLabelId>),
    ) -> OrderedEdgeBatchGraphArgs {
        let request = OrderedEdgeBatchGraphRequest::V1(OrderedEdgeBatchGraphRequestV1 {
            graph_id: GraphId::from_raw(77),
            target_shard_id: TEST_SHARD_ID,
            target_graph_canister: Principal::management_canister(),
            resolved_labels: labels.0,
            resolved_properties: ResolvedPropertyTable::default(),
            items: vec![OrderedEdgeBatchGraphItemV1 {
                source_local_vertex_id: source.into(),
                target: gleaph_graph_kernel::plan_exec::OrderedEdgeTargetV1::Remote(target),
                directed: true,
                catalog_edge_label_id: labels.1,
                inline_property_bytes: Vec::new(),
                resolved_initial_edge_properties: Vec::new(),
            }],
        });
        OrderedEdgeBatchGraphArgs::V1(OrderedEdgeBatchGraphArgsV1 {
            mutation_id,
            graph_request_fingerprint: ordered_edge_batch_graph_request_fingerprint(&request)
                .expect("fingerprint"),
            execution_mode: OrderedBatchExecutionModeV1::Atomic,
            indexed_property_catalog: gleaph_graph_kernel::index::IndexedPropertyCatalog::default(),
            request,
        })
    }

    #[test]
    fn ordered_edge_batch_with_a_remote_target_pins_the_mirror_copy() {
        attach_test_federation(TEST_SHARD_ID);
        let store = GraphStore::new();
        let source = store.insert_vertex().expect("source vertex");
        let target = GlobalVertexId::new(ShardId::new(5), 3.into());
        let mutation_id = MutationId::new(77_001);
        let result = pollster::block_on(execute_ordered_edge_batch(remote_edge_args(
            mutation_id,
            source,
            target,
            (ResolvedLabelTable::default(), None),
        )))
        .expect("remote edge batch");
        let GraphOrderedEdgeBatchResult::V1(GraphOrderedEdgeBatchResultV1::Completed(receipt)) =
            result
        else {
            panic!("expected a completed receipt");
        };
        assert_eq!(receipt.logical_edge_count, 1);
        let copies = store.remote_copies_page(mutation_id, None, 16);
        assert_eq!(copies.len(), 1, "the home shard pins one mirror copy");
        assert_eq!(copies[0].to_shard, ShardId::new(5));
        assert!(matches!(
            &copies[0].copy,
            gleaph_graph_kernel::federation::RemoteCopy::Edge(copy) if copy.target == target
        ));
    }

    #[test]
    fn ordered_edge_batch_refuses_a_constrained_label_across_shards() {
        attach_test_federation(TEST_SHARD_ID);
        let (table, _, _, road) = city_roads();
        let source = GraphStore::new().insert_vertex().expect("source vertex");
        let target = GlobalVertexId::new(ShardId::new(5), 3.into());
        let error = pollster::block_on(execute_ordered_edge_batch(remote_edge_args(
            MutationId::new(77_002),
            source,
            target,
            (table, Some(road)),
        )))
        .unwrap_err();
        assert!(
            error.contains("cannot join vertices of two shards"),
            "{error}"
        );
    }

    #[test]
    fn resumable_edge_handler_commits_the_budget_fitting_prefix() {
        let store = GraphStore::new();
        let source = store.insert_vertex().expect("source vertex");
        let targets: Vec<_> = (0..4)
            .map(|_| store.insert_vertex().expect("target vertex"))
            .collect();
        let label = EdgeLabelId::from_raw(7_605);
        let mutation_id = MutationId::new(76_005_001);
        let request = OrderedEdgeBatchGraphRequest::V1(OrderedEdgeBatchGraphRequestV1 {
            graph_id: GraphId::from_raw(76),
            target_shard_id: TEST_SHARD_ID,
            target_graph_canister: Principal::management_canister(),
            resolved_labels: ResolvedLabelTable::default(),
            resolved_properties: ResolvedPropertyTable::default(),
            items: targets
                .iter()
                .map(|&target| OrderedEdgeBatchGraphItemV1 {
                    source_local_vertex_id: source.into(),
                    target: gleaph_graph_kernel::plan_exec::OrderedEdgeTargetV1::Local(
                        target.into(),
                    ),
                    directed: true,
                    catalog_edge_label_id: Some(label),
                    inline_property_bytes: Vec::new(),
                    resolved_initial_edge_properties: Vec::new(),
                })
                .collect(),
        });
        let fingerprint =
            ordered_edge_batch_graph_request_fingerprint(&request).expect("fingerprint");
        let args = OrderedEdgeBatchGraphArgs::V1(OrderedEdgeBatchGraphArgsV1 {
            mutation_id,
            graph_request_fingerprint: fingerprint,
            execution_mode: OrderedBatchExecutionModeV1::Resumable,
            indexed_property_catalog: gleaph_graph_kernel::index::IndexedPropertyCatalog::default(),
            request,
        });
        let scripted = Cell::new(0usize);
        let first = pollster::block_on(execute_ordered_edge_batch_impl(args.clone(), move || {
            let call = scripted.get();
            scripted.set(call + 1);
            match call {
                0 => 0,
                1 => 10_000,
                2 => 20_000,
                3 => 30_000,
                _ => 38_000_000_000,
            }
        }))
        .expect("resumable edge execution");
        let GraphOrderedEdgeBatchResult::V1(GraphOrderedEdgeBatchResultV1::Completed(receipt)) =
            &first
        else {
            panic!("expected completed edge receipt");
        };
        assert_eq!(
            receipt.logical_edge_count, 3,
            "one edge, then two together, fit the budget; the fourth does not"
        );
        let journal = store
            .mutation_journal_entry(mutation_id)
            .expect("resumable edge execution must persist the prefix journal");
        assert_eq!(journal.row_count(), 3);
        let replay =
            pollster::block_on(execute_ordered_edge_batch(args)).expect("resumable edge replay");
        assert_eq!(
            first, replay,
            "replay must return the stored prefix receipt without re-execution"
        );
    }
}

#[cfg(test)]
mod vertex_embedding_ingestion_tests {
    use super::*;
    use crate::facade::{FederationRouting, GraphStore};
    use crate::index::federation_routing::local_vertex_id_raw;
    use candid::Principal;
    use gleaph_graph_kernel::federation::ShardId;
    use gleaph_graph_kernel::vector_index::{
        IndexedEmbeddingSpec, VectorEncoding, VectorIndexKind, VectorMetric,
    };

    fn spec(name_id: u16, dims: u16) -> IndexedEmbeddingSpec {
        IndexedEmbeddingSpec {
            embedding_name_id: name_id,
            index_id: 7,
            kind: VectorIndexKind::IvfFlat,
            metric: VectorMetric::L2Squared,
            encoding: VectorEncoding::F32,
            dims,
            labels: vec![gleaph_graph_kernel::entry::VertexLabelId::from_raw(1)],
            late: None,
        }
    }

    fn setup_routing() {
        GraphStore::new()
            .set_federation_routing(Some(FederationRouting {
                router_canister: Principal::management_canister(),
                index_canister: Principal::management_canister(),
                shard_id: ShardId::new(0),
                vector_canister: Some(Principal::management_canister()),
                text_targets: Default::default(),
            }))
            .expect("set routing");
    }

    fn clear_journals() {
        let store = GraphStore::new();
        for (seq, _) in store.repair_journal_peek(usize::MAX) {
            store.repair_journal_remove(seq);
        }
        crate::index::vector_pending::clear_pending();
    }

    fn insert_vertex() -> gleaph_graph_kernel::entry::VertexId {
        GraphStore::new().insert_vertex().expect("insert vertex")
    }

    #[test]
    fn stamp_embedding_returns_validated_mutation_id_without_graph_side_effects() {
        setup_routing();
        let vid = insert_vertex();
        clear_journals();
        let store = GraphStore::new();
        // The spec's label set requires the vertex to carry the label (ADR 0064).
        store
            .set_vertex_labels(
                vid,
                [gleaph_graph_kernel::entry::VertexLabelId::from_raw(1)],
            )
            .expect("set label");
        let stamp = pollster::block_on(stamp_embedding(VertexEmbeddingIngestionArgs {
            local_vertex_id: local_vertex_id_raw(vid),
            spec: spec(1, 2),
            mutation_id: 42,
        }))
        .expect("stamp");
        assert_eq!(stamp, 42);
        // Phantom stamp: no DML mutation, so no journal entry and no outbox/derived-index watermark
        // advance.
        assert!(
            store.repair_journal_peek(usize::MAX).is_empty(),
            "stamp_embedding must not create a mutation-journal entry"
        );
        assert!(
            crate::index::vector_pending::pending_snapshot().is_empty(),
            "stamp_embedding must not dispatch a derived vector op"
        );
    }

    #[test]
    fn stamp_embedding_rejects_vertex_without_required_label() {
        setup_routing();
        let vid = insert_vertex();
        clear_journals();
        // The vertex has no labels, but the spec's label set requires one (ADR 0064:
        // label membership is the graph-side upper bound for vector presence).
        let err = pollster::block_on(stamp_embedding(VertexEmbeddingIngestionArgs {
            local_vertex_id: local_vertex_id_raw(vid),
            spec: spec(1, 2),
            mutation_id: 42,
        }))
        .expect_err("vertex without the required label rejected");
        assert!(
            err.contains("none of the labels"),
            "unexpected error: {err}"
        );
        assert!(GraphStore::new().repair_journal_is_empty());
    }

    #[test]
    fn stamp_embedding_rejects_missing_vertex() {
        setup_routing();
        clear_journals();
        let err = pollster::block_on(stamp_embedding(VertexEmbeddingIngestionArgs {
            local_vertex_id: 9999.into(),
            spec: spec(1, 2),
            mutation_id: 1u64,
        }))
        .expect_err("missing vertex rejected");
        assert!(err.contains("not found"), "unexpected error: {err}");
        assert!(GraphStore::new().repair_journal_is_empty());
    }

    #[test]
    fn stamp_embedding_rejects_tombstoned_vertex_without_side_effects() {
        setup_routing();
        let store = GraphStore::new();
        let vid = insert_vertex();
        store.delete_vertex(vid).expect("tombstone vertex");
        clear_journals();

        let journal_before = store.repair_journal_peek(usize::MAX);
        let outbox_before = store.derived_index_outbox_len();
        let pending_before = crate::index::vector_pending::pending_snapshot();
        let err = pollster::block_on(stamp_embedding(VertexEmbeddingIngestionArgs {
            local_vertex_id: local_vertex_id_raw(vid),
            spec: spec(1, 2),
            mutation_id: 1u64,
        }))
        .expect_err("tombstoned vertex rejected");

        assert!(err.contains("tombstoned"), "unexpected error: {err}");
        assert_eq!(store.repair_journal_peek(usize::MAX), journal_before);
        assert_eq!(store.derived_index_outbox_len(), outbox_before);
        assert_eq!(
            crate::index::vector_pending::pending_snapshot(),
            pending_before
        );
    }

    #[test]
    fn stamp_embedding_rejects_reserved_embedding_name() {
        setup_routing();
        let vid = insert_vertex();
        clear_journals();
        let err = pollster::block_on(stamp_embedding(VertexEmbeddingIngestionArgs {
            local_vertex_id: local_vertex_id_raw(vid),
            spec: spec(0, 2),
            mutation_id: 1u64,
        }))
        .expect_err("reserved name rejected");
        assert!(err.contains("reserved"), "unexpected error: {err}");
        assert!(GraphStore::new().repair_journal_is_empty());
    }
}

#[cfg(test)]
mod execution_profile_tests {
    use super::ExecutionProfile;
    use crate::gql_run::JournalMode;

    #[test]
    fn each_endpoint_profile_has_one_journal_and_drain_shape() {
        assert_eq!(
            ExecutionProfile::Query.journal_mode(),
            JournalMode::CheckOnly
        );
        assert!(!ExecutionProfile::Query.drains_outbox_after());

        assert_eq!(
            ExecutionProfile::Update.journal_mode(),
            JournalMode::CompleteOnly
        );
        assert!(ExecutionProfile::Update.drains_outbox_after());

        assert_eq!(
            ExecutionProfile::BatchUpdate.journal_mode(),
            JournalMode::CompleteAndIncomplete
        );
        assert!(!ExecutionProfile::BatchUpdate.drains_outbox_after());

        assert_eq!(
            ExecutionProfile::BulkUpdate.journal_mode(),
            JournalMode::Disabled
        );
        assert!(!ExecutionProfile::BulkUpdate.drains_outbox_after());
    }
}
