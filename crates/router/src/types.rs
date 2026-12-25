//! Candid-shaped router types.

use candid::{CandidType, Decode, Encode, Principal};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::BTreeSet;

pub use gleaph_gql_ic::graph_registry::{GraphRegistryEntry, GraphStatus, ProvisioningState};
pub use gleaph_graph_kernel::entry::{EdgeLabelId, GraphId, PropertyId, VertexLabelId};
pub use gleaph_graph_kernel::federation::{
    GlobalVertexId, GraphShardKey, LocalVertexId, ShardId, ShardRegistryEntry,
};
use gleaph_graph_kernel::plan_exec::{MutationId, MutationLifecyclePhase};
use gleaph_graph_kernel::provisioning::DeploymentId;
pub use gleaph_graph_kernel::provisioning::wire::{
    CreatedResource, ProvisionAcceptResponse, ProvisionRequest, ProvisionResult,
    ProvisionResultOutcome, ProvisionableResource, RouterRegistrationAck,
    RouterRegistrationAckResponse,
};
pub use gleaph_graph_kernel::provisioning::{LogicalResource, ProvisioningIntentKey};
use gleaph_graph_kernel::vector_index::VectorMetric;
use ic_stable_structures::storable::{Bound as StorableBound, Storable};
use sha2::{Digest, Sha256};

pub use crate::facade::stable::label_stats::{ClientMutationKey, RouterMutationRecord};

pub use gleaph_bulk_load_api::{
    AtomicInsertEdgeV1, AtomicInsertEndpointV1, AtomicInsertOperationV1, AtomicInsertPropertyV1,
    AtomicInsertReceiptV1, AtomicInsertVertexV1, BulkLoadChunkReceiptV1, BulkLoadChunkV1,
    BulkLoadCommand, BulkLoadEdgeV1, BulkLoadEndpointV1, BulkLoadJobId, BulkLoadPropertyEndpointV1,
    BulkLoadPublicStateV1, BulkLoadResponse, BulkLoadStatusPage, BulkLoadUpdateV1,
    MAX_ATOMIC_INSERT_OPERATIONS, MAX_BULK_LOAD_RECEIPTS_PER_PAGE,
};

/// Registry-local summary row for one logical graph (ADR 0056). Computed from Router stable
/// state only; no cross-canister calls, so `list_graphs` stays cheap for UI/CLI polling.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Deserialize, Serialize)]
pub struct GraphSummary {
    /// Router-assigned canonical id of the graph.
    pub graph_id: GraphId,
    /// Logical graph name callers address the graph by.
    pub graph_name: String,
    /// Lifecycle status from the graph registry entry.
    pub status: GraphStatus,
    /// Provisioning progress from the graph registry entry.
    pub provisioning_state: ProvisioningState,
    /// Number of shards registered for the graph.
    pub shard_count: u32,
    /// IC time (ns) of the last change to the registry entry.
    pub updated_at_ns: u64,
}

/// Best-effort graph-level operational snapshot (ADR 0056). Composite query; bounded and
/// partial results are reported in `notes` rather than failing the call.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Deserialize, Serialize)]
pub struct GraphHealthView {
    /// Registry summary of the graph this snapshot describes.
    pub graph: GraphSummary,
    /// Shards that answered a liveness check.
    pub reachable_shard_count: u32,
    /// All shards' index-sync converged.
    pub index_sync_converged: bool,
    /// Number of vector indexes defined on the graph.
    pub vector_index_count: u32,
    /// Unhealthy vector-index names only; detail lives at the L3 surface.
    pub unhealthy_vector_indexes: Vec<String>,
    /// Bounded, best-effort repair guidance.
    pub notes: Vec<String>,
}

/// Intent for `register_graph` (ADR 0056), the public graph-creation call. Dev mode (no Provision
/// canister configured) registers the graph and `shards` from caller-installed canisters and
/// ignores `requested_resources`; provisioned mode sends `requested_resources` to Provision and
/// registers the shards it returns, ignoring `shards` and `is_home`.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Deserialize, Serialize)]
pub struct RegisterGraphArgs {
    /// Logical name of the graph to register.
    pub graph_name: String,
    /// Graph owner; holds implicit root authority over the graph.
    pub owner: Principal,
    /// Additional principals seeded as graph admins.
    pub admins: BTreeSet<Principal>,
    /// Dev mode: whether this graph is the HOME graph for callers without an explicit `USE GRAPH`
    /// (ADR 0011). The legacy home designation is a client-visible graph property, so it stays in
    /// the intent; federation topology (shards, canister ids) stays internal.
    pub is_home: bool,
    /// Dev mode: the caller-installed shard canisters (one graph + index canister per shard).
    pub shards: Vec<RegisterGraphShard>,
    /// Provisioned mode: resources requested from the configured Provision canister.
    pub requested_resources: Vec<ProvisionableResource>,
}

/// One dev-mode shard placement, mirroring `AdminRegisterShardArgs`. The Router validates
/// `shard_id` against its graph-local dense allocation (mismatch is `Conflict`). Shards
/// bootstrap indexless (ADR 0054): the index target is wired afterwards through the attach
/// flow (`admin_attach_index_shard` in dev mode, `ensure_index_canisters_provisioned` in
/// provisioned mode), never through registration arguments.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Deserialize, Serialize)]
pub struct RegisterGraphShard {
    /// Shard id; must equal the next id of the graph's dense shard allocation.
    pub shard_id: ShardId,
    /// Caller-installed graph canister that serves this shard.
    pub graph_canister: Principal,
}

/// Operator/SDK-facing status of a federated mutation (ADR 0029).
///
/// Pull-based observability for the autonomous recovery driver: a caller polls this to learn
/// whether a saga converged, which shard is outstanding, and what (if any) explicit action
/// is required. It deliberately carries no read-your-writes token — the token is issued with
/// the original DML result; this query reports lifecycle, not freshness watermarks.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct MutationStatus {
    /// Router-assigned id of the mutation.
    pub mutation_id: MutationId,
    /// Current lifecycle phase of the saga.
    pub phase: MutationLifecyclePhase,
    /// Most recent recovery diagnostic, if any.
    pub last_error: Option<String>,
    /// First shard still outstanding (incomplete canonical write, else lagging projection).
    pub target_shard: Option<ShardId>,
    /// Human-readable next step: `none` when terminal/auto-converging, or the explicit retry
    /// guidance when caller action is required.
    pub next_action: String,
}

/// Public result for one Router atomic insert.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AtomicInsertResponse {
    /// Lifecycle status of the mutation.
    pub status: MutationStatus,
    /// Present after Graph commits the canonical vertex and/or edge operations.
    pub receipt: Option<AtomicInsertReceiptV1>,
}

impl AtomicInsertResponse {
    /// Project a durable ordered Graph receipt into the public graph-scoped receipt.
    ///
    /// Graph owns allocation and persists local IDs. Router owns the public encoding key and
    /// derives the opaque IDs at the response boundary, so the encoded list is never persisted
    /// as a second source of truth.
    pub(crate) fn from_record_with_encoding_key(
        record: &RouterMutationRecord,
        encoding_key: &gleaph_graph_kernel::federation::ElementIdEncodingKey,
    ) -> Self {
        use crate::facade::stable::label_stats::{
            OrderedEdgeBatchTargetProgressV1, OrderedMixedBatchTargetProgressV1,
            OrderedVertexBatchTargetProgressV1, RouterMutationPayloadV1,
        };

        let receipt = match record.payload() {
            RouterMutationPayloadV1::OrderedEdgeBatch(replay) => match &replay.target.progress {
                OrderedEdgeBatchTargetProgressV1::CanonicalCommitted(receipt)
                | OrderedEdgeBatchTargetProgressV1::ProjectionPending(receipt)
                | OrderedEdgeBatchTargetProgressV1::ProjectionAdvanced(receipt)
                | OrderedEdgeBatchTargetProgressV1::RetirementPending(receipt) => {
                    Some(edge_receipt(receipt.logical_edge_count))
                }
                OrderedEdgeBatchTargetProgressV1::CanonicalPending => None,
            },
            RouterMutationPayloadV1::CompletedOrderedEdgeBatch { receipt, .. } => {
                Some(edge_receipt(receipt.logical_edge_count))
            }
            RouterMutationPayloadV1::OrderedVertexBatch(replay) => match &replay.target.progress {
                OrderedVertexBatchTargetProgressV1::CanonicalCommitted(receipt)
                | OrderedVertexBatchTargetProgressV1::ProjectionPending(receipt)
                | OrderedVertexBatchTargetProgressV1::ProjectionAdvanced(receipt)
                | OrderedVertexBatchTargetProgressV1::RetirementPending(receipt) => {
                    Some(vertex_receipt(
                        receipt.logical_vertex_count,
                        replay.target.request.target_shard_id,
                        &receipt.allocated_vertex_ids,
                        encoding_key,
                    ))
                }
                OrderedVertexBatchTargetProgressV1::CanonicalPending => None,
            },
            RouterMutationPayloadV1::CompletedOrderedVertexBatch {
                receipt,
                projection_watermark,
                ..
            } => Some(vertex_receipt(
                receipt.logical_vertex_count,
                projection_watermark.shard_id,
                &receipt.allocated_vertex_ids,
                encoding_key,
            )),
            RouterMutationPayloadV1::OrderedMixedBatch(replay) => match &replay.target.progress {
                OrderedMixedBatchTargetProgressV1::CanonicalCommitted(receipt)
                | OrderedMixedBatchTargetProgressV1::ProjectionPending(receipt)
                | OrderedMixedBatchTargetProgressV1::ProjectionAdvanced(receipt)
                | OrderedMixedBatchTargetProgressV1::RetirementPending(receipt) => {
                    Some(mixed_receipt(
                        receipt.logical_operation_count,
                        receipt.logical_vertex_count,
                        receipt.logical_edge_count,
                        replay.target.request.target_shard_id,
                        &receipt.allocated_vertex_ids,
                        encoding_key,
                    ))
                }
                OrderedMixedBatchTargetProgressV1::CanonicalPending => None,
            },
            RouterMutationPayloadV1::CompletedOrderedMixedBatch {
                receipt,
                projection_watermark,
                ..
            } => Some(mixed_receipt(
                receipt.logical_operation_count,
                receipt.logical_vertex_count,
                receipt.logical_edge_count,
                projection_watermark.shard_id,
                &receipt.allocated_vertex_ids,
                encoding_key,
            )),
            // Bulk-load receipts live in MemoryId 49, and scalar/routing payloads have no
            // Graph-committed receipt yet. Enumerate them so a future receipt-bearing
            // variant cannot silently project as "succeeded without a receipt".
            RouterMutationPayloadV1::BulkLoadCoordinator(_)
            | RouterMutationPayloadV1::Scalar { .. }
            | RouterMutationPayloadV1::OrderedEdgeBatchRouting
            | RouterMutationPayloadV1::OrderedVertexBatchRouting
            | RouterMutationPayloadV1::OrderedMixedBatchRouting => None,
        };
        Self {
            status: MutationStatus::from_record(record),
            receipt,
        }
    }

    /// Host-only projection helper for unit tests that do not have a Router graph registry.
    /// Production ingress always calls [`Self::from_record_with_encoding_key`].
    #[cfg(test)]
    pub(crate) fn from_record(record: &RouterMutationRecord) -> Self {
        Self::from_record_with_encoding_key(
            record,
            &gleaph_graph_kernel::federation::ElementIdEncodingKey::host_test_fixture(),
        )
    }
}

/// Encode the graph-scoped local IDs allocated by Graph into the opaque Router-owned receipt IDs.
///
/// Graph owns allocation and persists local IDs; the Router derives the public IDs at the
/// response boundary, so the encoded list is never persisted as a second source of truth.
fn encoded_vertex_ids(
    shard_id: ShardId,
    local_ids: &[LocalVertexId],
    encoding_key: &gleaph_graph_kernel::federation::ElementIdEncodingKey,
) -> Vec<Vec<u8>> {
    local_ids
        .iter()
        .copied()
        .map(|local_id| {
            gleaph_graph_kernel::federation::encode_global_vertex_id(
                encoding_key,
                GlobalVertexId::new(shard_id, local_id),
            )
            .0
            .to_vec()
        })
        .collect()
}

/// Project an edge-only Graph receipt into the public receipt shape.
fn edge_receipt(count: u64) -> AtomicInsertReceiptV1 {
    AtomicInsertReceiptV1 {
        logical_operation_count: count,
        logical_vertex_count: 0,
        logical_edge_count: count,
        allocated_vertex_ids: Vec::new(),
    }
}

/// Project a vertex-only Graph receipt into the public receipt shape.
fn vertex_receipt(
    count: u64,
    shard_id: ShardId,
    local_ids: &[LocalVertexId],
    encoding_key: &gleaph_graph_kernel::federation::ElementIdEncodingKey,
) -> AtomicInsertReceiptV1 {
    AtomicInsertReceiptV1 {
        logical_operation_count: count,
        logical_vertex_count: count,
        logical_edge_count: 0,
        allocated_vertex_ids: encoded_vertex_ids(shard_id, local_ids, encoding_key),
    }
}

/// Project a mixed Graph receipt into the public receipt shape.
fn mixed_receipt(
    operation_count: u64,
    vertex_count: u64,
    edge_count: u64,
    shard_id: ShardId,
    local_ids: &[LocalVertexId],
    encoding_key: &gleaph_graph_kernel::federation::ElementIdEncodingKey,
) -> AtomicInsertReceiptV1 {
    AtomicInsertReceiptV1 {
        logical_operation_count: operation_count,
        logical_vertex_count: vertex_count,
        logical_edge_count: edge_count,
        allocated_vertex_ids: encoded_vertex_ids(shard_id, local_ids, encoding_key),
    }
}

/// Reject invalid page caps before stable iteration and prove the maximum public page fits the
/// IC response bound. The `64` value is owned by `gleaph-bulk-load-api`; this Router-side
/// admission additionally proves the worst-case page fits the canister response bound.
pub(crate) fn validate_max_receipts(max_receipts: u32) -> Result<(), String> {
    if max_receipts == 0 || max_receipts > MAX_BULK_LOAD_RECEIPTS_PER_PAGE {
        return Err(format!(
            "max_receipts must be in 1..={MAX_BULK_LOAD_RECEIPTS_PER_PAGE}"
        ));
    }
    if max_receipts != MAX_BULK_LOAD_RECEIPTS_PER_PAGE {
        return Ok(());
    }
    let receipt = AtomicInsertReceiptV1 {
        logical_operation_count: MAX_ATOMIC_INSERT_OPERATIONS as u64,
        logical_vertex_count: MAX_ATOMIC_INSERT_OPERATIONS as u64,
        logical_edge_count: 0,
        allocated_vertex_ids: vec![
            vec![0; gleaph_graph_kernel::federation::ENCODED_VERTEX_ID_BYTES];
            MAX_ATOMIC_INSERT_OPERATIONS
        ],
    };
    let page = BulkLoadStatusPage {
        state: BulkLoadPublicStateV1::Failed {
            reason: "x"
                .repeat(crate::facade::stable::label_stats::MAX_MUTATION_RECOVERY_DIAGNOSTIC_BYTES),
        },
        next_chunk_index: u32::MAX,
        committed_chunk_count: u32::MAX,
        completed_chunk_count: u32::MAX,
        terminal_at_ns: Some(u64::MAX),
        expires_at_ns: Some(u64::MAX),
        receipts: (0..MAX_BULK_LOAD_RECEIPTS_PER_PAGE)
            .map(|chunk_index| BulkLoadChunkReceiptV1 {
                chunk_index,
                receipt: receipt.clone(),
                updated_row_count: 0,
            })
            .collect(),
        next_receipt_cursor: Some(u32::MAX),
    };
    let encoded = Encode!(&Result::<BulkLoadStatusPage, crate::state::RouterError>::Ok(page))
        .map_err(|error| format!("bulk-load status page proof encode: {error}"))?;
    if encoded.len() > gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES {
        return Err("bulk-load status page exceeds the safe payload bound".into());
    }
    Ok(())
}

/// Versioned public request for Router-owned ordered batch mutation.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum AtomicInsertRequest {
    /// Version 1 of the request.
    V1(AtomicInsertRequestV1),
}

/// Version 1 body of an [`AtomicInsertRequest`].
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AtomicInsertRequestV1 {
    /// The request's place in the caller's mutation session; retries reuse it with identical
    /// data.
    pub mutation_request: gleaph_graph_kernel::federation::MutationRequest,
    /// Optional logical graph name; `None` resolves the caller's default (HOME) graph.
    pub graph_name: Option<String>,
    /// Ordered vertex and edge inserts; `1..=MAX_ATOMIC_INSERT_OPERATIONS` entries, applied in
    /// order.
    pub operations: Vec<AtomicInsertOperationV1>,
}

pub(crate) enum ClassifiedAtomicInsertRequest {
    Edge(OrderedEdgeBatchRequest),
    Vertex(OrderedVertexBatchRequest),
    Mixed(OrderedMixedBatchRequest),
}

impl AtomicInsertRequest {
    /// Check the request before it is journaled: a non-empty graph name when one is given,
    /// `1..=MAX_ATOMIC_INSERT_OPERATIONS` well-formed operations, and request and response sizes
    /// within the safe inter-canister payload bound.
    ///
    /// # Errors
    ///
    /// Returns `Err` with a human-readable reason when any of those checks fails or the request
    /// cannot be Candid-encoded.
    pub fn validate(&self) -> Result<(), String> {
        self.validate_with_operation_cap(Some(MAX_ATOMIC_INSERT_OPERATIONS))
    }

    /// Validate as a bulk-load candidate chunk: no fixed operation cap (ADR 0060), but the
    /// chunk must be non-empty and fit the payload bound.
    pub(crate) fn validate_bulk_chunk(&self) -> Result<(), String> {
        self.validate_with_operation_cap(None)
    }

    fn validate_with_operation_cap(&self, cap: Option<usize>) -> Result<(), String> {
        let Self::V1(request) = self;
        if let Some(name) = &request.graph_name
            && name.is_empty()
        {
            return Err("atomic insert graph name must not be empty when present".into());
        }
        if request.operations.is_empty() {
            return Err("atomic insert operations must contain at least 1 entry".into());
        }
        if cap.is_some_and(|cap| request.operations.len() > cap) {
            return Err(format!(
                "atomic insert operations must contain 1..={MAX_ATOMIC_INSERT_OPERATIONS} entries"
            ));
        }
        let vertex_count = request
            .operations
            .iter()
            .filter(|operation| matches!(operation, AtomicInsertOperationV1::Vertex(_)))
            .count() as u32;
        preflight_atomic_insert_response_size(request.operations.len(), vertex_count as usize)?;
        gleaph_bulk_load_api::validate_atomic_insert_operations(&request.operations, vertex_count)?;
        let encoded =
            Encode!(self).map_err(|error| format!("atomic insert request encode: {error}"))?;
        if encoded.len() > gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES {
            return Err("atomic insert request exceeds the safe payload bound".into());
        }
        Ok(())
    }

    /// Compute the Router-owned idempotency fingerprint without the client mutation key.
    pub(crate) fn public_fingerprint(&self) -> Result<[u8; 32], String> {
        self.validate()?;
        let Self::V1(request) = self;
        let mut operations = request.operations.clone();
        for operation in &mut operations {
            match operation {
                AtomicInsertOperationV1::Vertex(item) => {
                    item.vertex_labels
                        .sort_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
                    item.initial_properties.sort_by(|left, right| {
                        left.property_name
                            .as_bytes()
                            .cmp(right.property_name.as_bytes())
                    });
                }
                AtomicInsertOperationV1::Edge(item) => {
                    item.initial_edge_properties.sort_by(|left, right| {
                        left.property_name
                            .as_bytes()
                            .cmp(right.property_name.as_bytes())
                    });
                }
            }
        }
        let encoded = Encode!(&(request.graph_name.clone(), operations))
            .map_err(|error| format!("batch fingerprint encode: {error}"))?;
        let mut hasher = Sha256::new();
        hasher.update(b"gleaph:atomic-insert-public:v1\0");
        hasher.update(encoded);
        Ok(hasher.finalize().into())
    }

    pub(crate) fn into_classified(
        self,
    ) -> Result<(ClassifiedAtomicInsertRequest, [u8; 32]), String> {
        let public_fingerprint = self.public_fingerprint()?;
        let classified = self.classify()?;
        Ok((classified, public_fingerprint))
    }

    /// Classify a bulk-load candidate chunk without the atomic-insert operation cap: `bulk_load`
    /// has no fixed operation ceiling (ADR 0060), the payload bound governs the candidate
    /// size, and the runtime instruction budget decides the committed prefix. No atomic-insert
    /// public fingerprint is computed (the durable chunk fingerprint derives from the chunk
    /// envelope instead).
    pub(crate) fn into_classified_bulk(self) -> Result<ClassifiedAtomicInsertRequest, String> {
        self.validate_bulk_chunk()?;
        self.classify()
    }

    fn classify(self) -> Result<ClassifiedAtomicInsertRequest, String> {
        let Self::V1(request) = self;
        let AtomicInsertRequestV1 {
            mutation_request,
            graph_name,
            operations,
        } = request;
        let has_vertex = operations
            .iter()
            .any(|operation| matches!(operation, AtomicInsertOperationV1::Vertex(_)));
        let has_edge = operations
            .iter()
            .any(|operation| matches!(operation, AtomicInsertOperationV1::Edge(_)));
        let classified = match (has_vertex, has_edge) {
            (true, false) => {
                let items = operations
                    .into_iter()
                    .map(|operation| match operation {
                        AtomicInsertOperationV1::Vertex(item) => Ok(item),
                        AtomicInsertOperationV1::Edge(_) => {
                            Err("vertex-only batch contains an edge operation".to_string())
                        }
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                ClassifiedAtomicInsertRequest::Vertex(OrderedVertexBatchRequest::V1(
                    OrderedVertexBatchRequestV1 {
                        mutation_request,
                        graph_name,
                        items,
                    },
                ))
            }
            (false, true) => {
                let items = operations
                    .into_iter()
                    .map(|operation| {
                        let AtomicInsertOperationV1::Edge(item) = operation else {
                            return Err("edge-only batch contains a vertex operation".to_string());
                        };
                        let AtomicInsertEndpointV1::Existing(source) = item.source else {
                            return Err(
                                "edge-only batch source must reference an existing vertex".into()
                            );
                        };
                        let AtomicInsertEndpointV1::Existing(target) = item.target else {
                            return Err(
                                "edge-only batch target must reference an existing vertex".into()
                            );
                        };
                        Ok(OrderedEdgeInsertRequestItemV1 {
                            source,
                            target,
                            directed: item.directed,
                            edge_label_name: item.edge_label_name,
                            inline_property: item.inline_property,
                            initial_edge_properties: item.initial_edge_properties,
                        })
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                ClassifiedAtomicInsertRequest::Edge(OrderedEdgeBatchRequest::V1(
                    OrderedEdgeBatchRequestV1 {
                        mutation_request,
                        graph_name,
                        items,
                    },
                ))
            }
            (true, true) => ClassifiedAtomicInsertRequest::Mixed(OrderedMixedBatchRequest::V1(
                OrderedMixedBatchRequestV1 {
                    mutation_request,
                    graph_name,
                    operations,
                },
            )),
            (false, false) => return Err("batch requires at least one operation".into()),
        };
        Ok(classified)
    }
}

/// Exact encoded size of the largest reachable successful public response for this request shape.
///
/// Every lifecycle phase is encoded with its real `next_action`, a maximum bounded recovery
/// diagnostic, a maximum-width target shard, and the full fixed-width vertex-ID receipt. Encoding
/// the outer `Result::Ok` keeps this proof aligned with the actual canister method response.
fn worst_case_atomic_insert_response_size(
    operation_count: usize,
    vertex_count: usize,
) -> Result<usize, String> {
    let edge_count = operation_count
        .checked_sub(vertex_count)
        .ok_or_else(|| "atomic insert vertex count exceeds operation count".to_string())?;
    let operation_count = u64::try_from(operation_count)
        .map_err(|_| "atomic insert operation count overflows u64")?;
    let vertex_count_u64 =
        u64::try_from(vertex_count).map_err(|_| "atomic insert vertex count overflows u64")?;
    let edge_count =
        u64::try_from(edge_count).map_err(|_| "atomic insert edge count overflows u64")?;
    let receipt = AtomicInsertReceiptV1 {
        logical_operation_count: operation_count,
        logical_vertex_count: vertex_count_u64,
        logical_edge_count: edge_count,
        allocated_vertex_ids: vec![
            vec![0; gleaph_graph_kernel::federation::ENCODED_VERTEX_ID_BYTES];
            vertex_count
        ],
    };
    let diagnostic =
        "x".repeat(crate::facade::stable::label_stats::MAX_MUTATION_RECOVERY_DIAGNOSTIC_BYTES);
    MutationStatus::ALL_PHASES
        .into_iter()
        .map(|phase| {
            let response: Result<AtomicInsertResponse, crate::state::RouterError> =
                Ok(AtomicInsertResponse {
                    status: MutationStatus {
                        mutation_id: MutationId::new(u64::MAX),
                        phase,
                        last_error: Some(diagnostic.clone()),
                        target_shard: Some(ShardId::new(u32::MAX)),
                        next_action: MutationStatus::next_action_for_phase(phase).to_owned(),
                    },
                    receipt: Some(receipt.clone()),
                });
            Encode!(&response)
                .map(|encoded| encoded.len())
                .map_err(|error| {
                    format!("atomic insert worst-case response encode failed: {error}")
                })
        })
        .try_fold(0usize, |maximum, encoded_len| {
            encoded_len.map(|encoded_len| maximum.max(encoded_len))
        })
}

fn preflight_atomic_insert_response_size(
    operation_count: usize,
    vertex_count: usize,
) -> Result<(), String> {
    preflight_atomic_insert_response_size_at_limit(
        operation_count,
        vertex_count,
        gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES,
    )
}

fn preflight_atomic_insert_response_size_at_limit(
    operation_count: usize,
    vertex_count: usize,
    response_limit: usize,
) -> Result<(), String> {
    if worst_case_atomic_insert_response_size(operation_count, vertex_count)? > response_limit {
        return Err("atomic insert worst-case response exceeds the safe payload bound".into());
    }
    Ok(())
}

/// Router-internal edge-only form selected from [`AtomicInsertRequest`].
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) enum OrderedEdgeBatchRequest {
    V1(OrderedEdgeBatchRequestV1),
}

#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct OrderedEdgeBatchRequestV1 {
    pub mutation_request: gleaph_graph_kernel::federation::MutationRequest,
    pub graph_name: Option<String>,
    pub items: Vec<OrderedEdgeInsertRequestItemV1>,
}

#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct OrderedEdgeInsertRequestItemV1 {
    /// Candid bytes for the encoded global vertex identifier.
    pub source: Vec<u8>,
    /// Candid bytes for the encoded global vertex identifier.
    pub target: Vec<u8>,
    pub directed: bool,
    pub edge_label_name: Option<String>,
    pub inline_property: Option<Vec<u8>>,
    pub initial_edge_properties: Vec<AtomicInsertPropertyV1>,
}

impl OrderedEdgeBatchRequest {
    pub(crate) fn validate(&self) -> Result<(), String> {
        let OrderedEdgeBatchRequest::V1(request) = self;
        if let Some(name) = &request.graph_name
            && name.is_empty()
        {
            return Err("ordered edge batch graph name must not be empty when present".into());
        }
        if request.items.is_empty() {
            return Err("ordered edge batch requires at least one item".into());
        }
        for (ordinal, item) in request.items.iter().enumerate() {
            for (endpoint_name, endpoint) in [("source", &item.source), ("target", &item.target)] {
                if endpoint.len() != gleaph_graph_kernel::federation::ENCODED_VERTEX_ID_BYTES {
                    return Err(format!(
                        "ordered edge item {ordinal} {endpoint_name} must be exactly {} bytes",
                        gleaph_graph_kernel::federation::ENCODED_VERTEX_ID_BYTES
                    ));
                }
            }
            if let Some(bytes) = &item.inline_property
                && bytes.len() > gleaph_graph_kernel::entry::MAX_EDGE_INLINE_PROPERTY_BYTES
            {
                return Err(format!(
                    "ordered edge item {ordinal} inline property exceeds the byte bound"
                ));
            }
            for property in &item.initial_edge_properties {
                if property.property_name.is_empty() {
                    return Err(format!(
                        "ordered edge item {ordinal} contains an empty property name"
                    ));
                }
                if property.value.len()
                    > gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES
                {
                    return Err(format!(
                        "ordered edge item {ordinal} property value exceeds the payload bound"
                    ));
                }
            }
            let mut property_names = BTreeSet::new();
            for property in &item.initial_edge_properties {
                if !property_names.insert(&property.property_name) {
                    return Err(format!(
                        "ordered edge item {ordinal} repeats property name {}",
                        property.property_name
                    ));
                }
            }
        }
        let encoded =
            Encode!(self).map_err(|error| format!("ordered edge batch encode: {error}"))?;
        if encoded.len() > gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES {
            return Err("ordered edge batch exceeds the safe payload bound".into());
        }
        Ok(())
    }

    /// Decode every classified endpoint and prove that the complete batch has one home shard.
    ///
    /// Each edge is returned as `(home, other)`: a directed edge's source and target, an
    /// undirected edge's larger end by global id and its smaller one. The home end's shard writes
    /// the edge; an edge whose other end is on another shard is a remote edge (ADR 0161), whose
    /// mirror copy that shard pins for the Router to deliver.
    ///
    /// This is deliberately a read-only wire-boundary operation. Catalog resolution and the
    /// mutation reservation happen only after this proof succeeds.
    pub(crate) fn decode_home_shard_endpoints(
        &self,
        key: &gleaph_graph_kernel::federation::ElementIdEncodingKey,
    ) -> Result<Vec<(GlobalVertexId, GlobalVertexId)>, String> {
        self.validate()?;
        let Self::V1(request) = self;
        let mut decoded = Vec::with_capacity(request.items.len());
        let mut home_shard = None;
        for (ordinal, item) in request.items.iter().enumerate() {
            let source_bytes: [u8; gleaph_graph_kernel::federation::ENCODED_VERTEX_ID_BYTES] =
                item.source.as_slice().try_into().map_err(|_| {
                    format!("ordered edge item {ordinal} source endpoint has invalid width")
                })?;
            let target_bytes: [u8; gleaph_graph_kernel::federation::ENCODED_VERTEX_ID_BYTES] =
                item.target.as_slice().try_into().map_err(|_| {
                    format!("ordered edge item {ordinal} target endpoint has invalid width")
                })?;
            let source = gleaph_graph_kernel::federation::decode_global_vertex_id(
                key,
                gleaph_graph_kernel::federation::EncodedVertexId(source_bytes),
            );
            let target = gleaph_graph_kernel::federation::decode_global_vertex_id(
                key,
                gleaph_graph_kernel::federation::EncodedVertexId(target_bytes),
            );
            let (home, other) = if item.directed || source >= target {
                (source, target)
            } else {
                (target, source)
            };
            if let Some(expected) = home_shard {
                if expected != home.shard_id {
                    return Err("ordered edge batch resolves to multiple home shards".into());
                }
            } else {
                home_shard = Some(home.shard_id);
            }
            decoded.push((home, other));
        }
        Ok(decoded)
    }

    /// Convert a resolved classified request into the immutable Router → Graph request envelope.
    pub(crate) fn to_graph_request(
        &self,
        graph_id: GraphId,
        target_shard_id: ShardId,
        target_graph_canister: Principal,
        endpoints: &[(GlobalVertexId, GlobalVertexId)],
        resolved_labels: gleaph_graph_kernel::plan_exec::ResolvedLabelTable,
        resolved_properties: gleaph_graph_kernel::plan_exec::ResolvedPropertyTable,
    ) -> Result<gleaph_graph_kernel::plan_exec::OrderedEdgeBatchGraphRequest, String> {
        self.validate()?;
        let Self::V1(request) = self;
        if endpoints.len() != request.items.len() {
            return Err("ordered endpoint resolution count does not match classified items".into());
        }
        let items = request
            .items
            .iter()
            .zip(endpoints)
            .enumerate()
            .map(|(ordinal, (item, (source, target)))| {
                if source.shard_id != target_shard_id {
                    return Err(format!(
                        "ordered edge item {ordinal} does not target the selected shard"
                    ));
                }
                let catalog_edge_label_id = item
                    .edge_label_name
                    .as_ref()
                    .map(|name| {
                        resolved_labels
                            .edge
                            .iter()
                            .find(|entry| entry.name == *name)
                            .map(|entry| entry.id)
                            .ok_or_else(|| format!("ordered edge label {name} was not resolved"))
                    })
                    .transpose()?;
                let resolved_initial_edge_properties = item
                    .initial_edge_properties
                    .iter()
                    .map(|property| {
                        let property_id = resolved_properties
                            .properties
                            .iter()
                            .find(|entry| entry.name == property.property_name)
                            .map(|entry| entry.id)
                            .ok_or_else(|| {
                                format!(
                                    "ordered edge property {} was not resolved",
                                    property.property_name
                                )
                            })?;
                        Ok(
                            gleaph_graph_kernel::plan_exec::ResolvedOrderedEdgePropertyV1 {
                                property_id,
                                value: property.value.clone(),
                            },
                        )
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                Ok(
                    gleaph_graph_kernel::plan_exec::OrderedEdgeBatchGraphItemV1 {
                        source_local_vertex_id: source.local_vertex_id,
                        target: if target.shard_id == target_shard_id {
                            gleaph_graph_kernel::plan_exec::OrderedEdgeTargetV1::Local(
                                target.local_vertex_id,
                            )
                        } else {
                            gleaph_graph_kernel::plan_exec::OrderedEdgeTargetV1::Remote(*target)
                        },
                        directed: item.directed,
                        catalog_edge_label_id,
                        inline_property_bytes: item.inline_property.clone().unwrap_or_default(),
                        resolved_initial_edge_properties,
                    },
                )
            })
            .collect::<Result<Vec<_>, String>>()?;
        let request = gleaph_graph_kernel::plan_exec::OrderedEdgeBatchGraphRequest::V1(
            gleaph_graph_kernel::plan_exec::OrderedEdgeBatchGraphRequestV1 {
                graph_id,
                target_shard_id,
                target_graph_canister,
                resolved_labels,
                resolved_properties,
                items,
            },
        );
        request.validate()?;
        Ok(request)
    }
}

/// Router-internal vertex-only form selected from [`AtomicInsertRequest`].
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) enum OrderedVertexBatchRequest {
    V1(OrderedVertexBatchRequestV1),
}

#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct OrderedVertexBatchRequestV1 {
    pub mutation_request: gleaph_graph_kernel::federation::MutationRequest,
    pub graph_name: Option<String>,
    pub items: Vec<AtomicInsertVertexV1>,
}

impl OrderedVertexBatchRequest {
    pub(crate) fn validate(&self) -> Result<(), String> {
        let Self::V1(request) = self;
        if let Some(name) = &request.graph_name
            && name.is_empty()
        {
            return Err("ordered vertex batch graph name must not be empty when present".into());
        }
        if request.items.is_empty() {
            return Err("ordered vertex batch requires at least one item".into());
        }
        for (ordinal, item) in request.items.iter().enumerate() {
            for label in &item.vertex_labels {
                if label.is_empty() {
                    return Err(format!(
                        "ordered vertex item {ordinal} contains an empty label"
                    ));
                }
            }
            let mut property_names = BTreeSet::new();
            for property in &item.initial_properties {
                if property.property_name.is_empty() {
                    return Err(format!(
                        "ordered vertex item {ordinal} contains an empty property name"
                    ));
                }
                if !property_names.insert(&property.property_name) {
                    return Err(format!(
                        "ordered vertex item {ordinal} repeats property name {}",
                        property.property_name
                    ));
                }
                if property.value.len()
                    > gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES
                {
                    return Err(format!(
                        "ordered vertex item {ordinal} property value exceeds the payload bound"
                    ));
                }
            }
        }
        let encoded =
            Encode!(self).map_err(|error| format!("ordered vertex batch encode: {error}"))?;
        if encoded.len() > gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES {
            return Err("ordered vertex batch exceeds the safe payload bound".into());
        }
        Ok(())
    }

    pub(crate) fn to_graph_request(
        &self,
        graph_id: GraphId,
        target_shard_id: ShardId,
        target_graph_canister: Principal,
        resolved_labels: gleaph_graph_kernel::plan_exec::ResolvedLabelTable,
        resolved_properties: gleaph_graph_kernel::plan_exec::ResolvedPropertyTable,
    ) -> Result<gleaph_graph_kernel::plan_exec::OrderedVertexBatchGraphRequest, String> {
        self.validate()?;
        let Self::V1(request) = self;
        let items = request
            .items
            .iter()
            .enumerate()
            .map(|(ordinal, item)| {
                let labels = item
                    .vertex_labels
                    .iter()
                    .map(|name| {
                        resolved_labels
                            .vertex
                            .iter()
                            .find(|entry| entry.name == *name)
                            .map(|entry| entry.id.raw())
                            .ok_or_else(|| format!("ordered vertex label {name} was not resolved"))
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                let properties = item
                    .initial_properties
                    .iter()
                    .map(|property| {
                        let property_id = resolved_properties
                            .properties
                            .iter()
                            .find(|entry| entry.name == property.property_name)
                            .map(|entry| entry.id)
                            .ok_or_else(|| {
                                format!(
                                    "ordered vertex property {} was not resolved",
                                    property.property_name
                                )
                            })?;
                        Ok(
                            gleaph_graph_kernel::plan_exec::ResolvedOrderedEdgePropertyV1 {
                                property_id,
                                value: property.value.clone(),
                            },
                        )
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                let _ = ordinal;
                Ok(
                    gleaph_graph_kernel::plan_exec::OrderedVertexBatchGraphItemV1 {
                        resolved_vertex_labels: labels,
                        resolved_initial_properties: properties,
                    },
                )
            })
            .collect::<Result<Vec<_>, String>>()?;
        let request = gleaph_graph_kernel::plan_exec::OrderedVertexBatchGraphRequest::V1(
            gleaph_graph_kernel::plan_exec::OrderedVertexBatchGraphRequestV1 {
                graph_id,
                target_shard_id,
                target_graph_canister,
                resolved_labels,
                resolved_properties,
                items,
            },
        );
        request.validate()?;
        Ok(request)
    }
}

/// Router-internal mixed form selected from [`AtomicInsertRequest`].
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) enum OrderedMixedBatchRequest {
    V1(OrderedMixedBatchRequestV1),
}

#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct OrderedMixedBatchRequestV1 {
    pub mutation_request: gleaph_graph_kernel::federation::MutationRequest,
    pub graph_name: Option<String>,
    pub operations: Vec<AtomicInsertOperationV1>,
}

impl OrderedMixedBatchRequest {
    pub(crate) fn validate(&self) -> Result<(), String> {
        let Self::V1(request) = self;
        if let Some(name) = &request.graph_name
            && name.is_empty()
        {
            return Err("ordered mixed batch graph name must not be empty when present".into());
        }
        if request.operations.is_empty() {
            return Err("ordered mixed batch requires at least one operation".into());
        }
        if !request
            .operations
            .iter()
            .any(|operation| matches!(operation, AtomicInsertOperationV1::Vertex(_)))
            || !request
                .operations
                .iter()
                .any(|operation| matches!(operation, AtomicInsertOperationV1::Edge(_)))
        {
            return Err("ordered mixed batch requires at least one vertex and one edge".into());
        }
        let vertex_count = request
            .operations
            .iter()
            .filter(|operation| matches!(operation, AtomicInsertOperationV1::Vertex(_)))
            .count() as u32;
        for (ordinal, operation) in request.operations.iter().enumerate() {
            match operation {
                AtomicInsertOperationV1::Vertex(item) => {
                    for label in &item.vertex_labels {
                        if label.is_empty() {
                            return Err(format!(
                                "mixed operation {ordinal} contains an empty vertex label"
                            ));
                        }
                    }
                    validate_classified_properties(ordinal, &item.initial_properties)?;
                }
                AtomicInsertOperationV1::Edge(item) => {
                    validate_mixed_endpoint(ordinal, "source", &item.source, vertex_count)?;
                    validate_mixed_endpoint(ordinal, "target", &item.target, vertex_count)?;
                    if let Some(label) = &item.edge_label_name
                        && label.is_empty()
                    {
                        return Err(format!(
                            "mixed operation {ordinal} contains an empty edge label"
                        ));
                    }
                    if let Some(inline) = &item.inline_property
                        && inline.len() > gleaph_graph_kernel::entry::MAX_EDGE_INLINE_PROPERTY_BYTES
                    {
                        return Err(format!(
                            "mixed operation {ordinal} inline property exceeds the byte bound"
                        ));
                    }
                    validate_classified_properties(ordinal, &item.initial_edge_properties)?;
                }
            }
        }
        let encoded =
            Encode!(self).map_err(|error| format!("ordered mixed batch encode: {error}"))?;
        if encoded.len() > gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES {
            return Err("ordered mixed batch exceeds the safe payload bound".into());
        }
        Ok(())
    }

    /// Convert the classified request into the immutable Graph envelope after Router has resolved
    /// the graph catalogs. Existing endpoints are decoded here so the selected shard is checked
    /// at the Router → Graph boundary; new-vertex ordinals remain request-local references.
    pub(crate) fn to_graph_request(
        &self,
        graph_id: GraphId,
        target_shard_id: ShardId,
        target_graph_canister: Principal,
        encoding_key: &gleaph_graph_kernel::federation::ElementIdEncodingKey,
        resolved_labels: gleaph_graph_kernel::plan_exec::ResolvedLabelTable,
        resolved_properties: gleaph_graph_kernel::plan_exec::ResolvedPropertyTable,
    ) -> Result<gleaph_graph_kernel::plan_exec::OrderedMixedBatchGraphRequest, String> {
        self.validate()?;
        let Self::V1(request) = self;
        let operations = request
            .operations
            .iter()
            .enumerate()
            .map(|(ordinal, operation)| match operation {
                AtomicInsertOperationV1::Vertex(item) => {
                    let labels = item
                        .vertex_labels
                        .iter()
                        .map(|name| {
                            resolved_labels
                                .vertex
                                .iter()
                                .find(|entry| entry.name == *name)
                                .map(|entry| entry.id.raw())
                                .ok_or_else(|| {
                                    format!("ordered mixed vertex label {name} was not resolved")
                                })
                        })
                        .collect::<Result<Vec<_>, String>>()?;
                    let properties = item
                        .initial_properties
                        .iter()
                        .map(|property| {
                            resolved_initial_property(
                                &resolved_properties,
                                &property.property_name,
                                property.value.clone(),
                            )
                        })
                        .collect::<Result<Vec<_>, String>>()?;
                    Ok(
                        gleaph_graph_kernel::plan_exec::OrderedMixedGraphOperationV1::Vertex(
                            gleaph_graph_kernel::plan_exec::OrderedVertexBatchGraphItemV1 {
                                resolved_vertex_labels: labels,
                                resolved_initial_properties: properties,
                            },
                        ),
                    )
                }
                AtomicInsertOperationV1::Edge(item) => {
                    let source = decode_mixed_endpoint(
                        ordinal,
                        "source",
                        &item.source,
                        encoding_key,
                        target_shard_id,
                    )?;
                    let target = decode_mixed_endpoint(
                        ordinal,
                        "target",
                        &item.target,
                        encoding_key,
                        target_shard_id,
                    )?;
                    let catalog_edge_label_id = item
                        .edge_label_name
                        .as_ref()
                        .map(|name| {
                            resolved_labels
                                .edge
                                .iter()
                                .find(|entry| entry.name == *name)
                                .map(|entry| entry.id)
                                .ok_or_else(|| {
                                    format!("ordered mixed edge label {name} was not resolved")
                                })
                        })
                        .transpose()?;
                    let properties = item
                        .initial_edge_properties
                        .iter()
                        .map(|property| {
                            resolved_initial_property(
                                &resolved_properties,
                                &property.property_name,
                                property.value.clone(),
                            )
                        })
                        .collect::<Result<Vec<_>, String>>()?;
                    Ok(
                        gleaph_graph_kernel::plan_exec::OrderedMixedGraphOperationV1::Edge(
                            gleaph_graph_kernel::plan_exec::OrderedMixedGraphEdgeItemV1 {
                                source,
                                target,
                                directed: item.directed,
                                catalog_edge_label_id,
                                inline_property_bytes: item
                                    .inline_property
                                    .clone()
                                    .unwrap_or_default(),
                                resolved_initial_edge_properties: properties,
                            },
                        ),
                    )
                }
            })
            .collect::<Result<Vec<_>, String>>()?;
        let graph_request = gleaph_graph_kernel::plan_exec::OrderedMixedBatchGraphRequest::V1(
            gleaph_graph_kernel::plan_exec::OrderedMixedBatchGraphRequestV1 {
                graph_id,
                target_shard_id,
                target_graph_canister,
                resolved_labels,
                resolved_properties,
                operations,
            },
        );
        graph_request.validate()?;
        Ok(graph_request)
    }

    /// Return the shard carried by existing endpoints, proving that all such endpoints agree.
    /// New-vertex-only requests return `None`; Router then applies the graph's latest-shard
    /// placement policy.
    pub(crate) fn existing_endpoint_shard(
        &self,
        encoding_key: &gleaph_graph_kernel::federation::ElementIdEncodingKey,
    ) -> Result<Option<ShardId>, String> {
        self.validate()?;
        let Self::V1(request) = self;
        let mut target_shard = None;
        for (ordinal, operation) in request.operations.iter().enumerate() {
            let AtomicInsertOperationV1::Edge(item) = operation else {
                continue;
            };
            for (name, endpoint) in [("source", &item.source), ("target", &item.target)] {
                let AtomicInsertEndpointV1::Existing(bytes) = endpoint else {
                    continue;
                };
                let encoded: [u8; gleaph_graph_kernel::federation::ENCODED_VERTEX_ID_BYTES] =
                    bytes.as_slice().try_into().map_err(|_| {
                        format!("mixed operation {ordinal} {name} endpoint has invalid width")
                    })?;
                let vertex = gleaph_graph_kernel::federation::decode_global_vertex_id(
                    encoding_key,
                    gleaph_graph_kernel::federation::EncodedVertexId(encoded),
                );
                if let Some(expected) = target_shard {
                    if expected != vertex.shard_id {
                        return Err("ordered mixed batch resolves to multiple shards".into());
                    }
                } else {
                    target_shard = Some(vertex.shard_id);
                }
            }
        }
        Ok(target_shard)
    }
}

fn resolved_initial_property(
    resolved_properties: &gleaph_graph_kernel::plan_exec::ResolvedPropertyTable,
    property_name: &str,
    value: Vec<u8>,
) -> Result<gleaph_graph_kernel::plan_exec::ResolvedOrderedEdgePropertyV1, String> {
    let property_id = resolved_properties
        .properties
        .iter()
        .find(|entry| entry.name == property_name)
        .map(|entry| entry.id)
        .ok_or_else(|| format!("ordered mixed property {property_name} was not resolved"))?;
    Ok(gleaph_graph_kernel::plan_exec::ResolvedOrderedEdgePropertyV1 { property_id, value })
}

fn decode_mixed_endpoint(
    ordinal: usize,
    name: &str,
    endpoint: &AtomicInsertEndpointV1,
    encoding_key: &gleaph_graph_kernel::federation::ElementIdEncodingKey,
    target_shard_id: ShardId,
) -> Result<gleaph_graph_kernel::plan_exec::OrderedMixedGraphEndpointV1, String> {
    match endpoint {
        AtomicInsertEndpointV1::NewVertexOrdinal(vertex_ordinal) => Ok(
            gleaph_graph_kernel::plan_exec::OrderedMixedGraphEndpointV1::NewVertexOrdinal(
                *vertex_ordinal,
            ),
        ),
        AtomicInsertEndpointV1::Existing(bytes) => {
            let encoded: [u8; gleaph_graph_kernel::federation::ENCODED_VERTEX_ID_BYTES] =
                bytes.as_slice().try_into().map_err(|_| {
                    format!("mixed operation {ordinal} {name} endpoint has invalid width")
                })?;
            let vertex = gleaph_graph_kernel::federation::decode_global_vertex_id(
                encoding_key,
                gleaph_graph_kernel::federation::EncodedVertexId(encoded),
            );
            if vertex.shard_id != target_shard_id {
                return Err(format!(
                    "mixed operation {ordinal} {name} endpoint does not target the selected shard"
                ));
            }
            Ok(
                gleaph_graph_kernel::plan_exec::OrderedMixedGraphEndpointV1::Existing(
                    vertex.local_vertex_id,
                ),
            )
        }
    }
}

fn validate_mixed_endpoint(
    ordinal: usize,
    name: &str,
    endpoint: &AtomicInsertEndpointV1,
    vertex_count: u32,
) -> Result<(), String> {
    match endpoint {
        AtomicInsertEndpointV1::Existing(bytes)
            if bytes.len() != gleaph_graph_kernel::federation::ENCODED_VERTEX_ID_BYTES =>
        {
            Err(format!(
                "mixed operation {ordinal} {name} must be exactly {} bytes",
                gleaph_graph_kernel::federation::ENCODED_VERTEX_ID_BYTES
            ))
        }
        AtomicInsertEndpointV1::NewVertexOrdinal(vertex_ordinal)
            if *vertex_ordinal >= vertex_count =>
        {
            Err(format!(
                "mixed operation {ordinal} {name} references unknown vertex ordinal {vertex_ordinal}"
            ))
        }
        _ => Ok(()),
    }
}

fn validate_classified_properties(
    ordinal: usize,
    properties: &[AtomicInsertPropertyV1],
) -> Result<(), String> {
    let mut names = BTreeSet::new();
    for property in properties {
        if property.property_name.is_empty() {
            return Err(format!(
                "mixed operation {ordinal} contains an empty property name"
            ));
        }
        if !names.insert(&property.property_name) {
            return Err(format!(
                "mixed operation {ordinal} repeats property name {}",
                property.property_name
            ));
        }
        if property.value.len()
            > gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES
        {
            return Err(format!(
                "mixed operation {ordinal} property value exceeds the payload bound"
            ));
        }
    }
    Ok(())
}

impl MutationStatus {
    /// The status projection, with the in-doubt view's answer overriding the lifecycle phase's own guidance.
    ///
    /// The view owns *whether the outcome can be established*; this only reports it, so the two cannot disagree.
    pub(crate) fn from_record_with_in_doubt(
        record: &RouterMutationRecord,
        in_doubt: crate::facade::store::InDoubt,
    ) -> Self {
        let mut status = Self::from_record(record);
        if let Some(action) = in_doubt.next_action() {
            status.next_action = action.to_owned();
        }
        status
    }

    const ALL_PHASES: [MutationLifecyclePhase; 6] = [
        MutationLifecyclePhase::Routing,
        MutationLifecyclePhase::CanonicalPending,
        MutationLifecyclePhase::CanonicalCommitted,
        MutationLifecyclePhase::ProjectionPending,
        MutationLifecyclePhase::Completed,
        MutationLifecyclePhase::Failed,
    ];

    fn next_action_for_phase(phase: MutationLifecyclePhase) -> &'static str {
        match phase {
            MutationLifecyclePhase::Completed => "none",
            MutationLifecyclePhase::Failed => "resubmit as a new request (a new seq)",
            MutationLifecyclePhase::Routing => {
                "routing in progress; retry the idempotent mutation if it does not settle"
            }
            MutationLifecyclePhase::CanonicalPending => {
                "retry the idempotent mutation to resume the remaining canonical shard writes"
            }
            MutationLifecyclePhase::CanonicalCommitted
            | MutationLifecyclePhase::ProjectionPending => {
                "none; projection recovery is automatic (poll mutation_status or use AtLeast reads)"
            }
        }
    }

    /// Build the public status view of a journaled mutation record. `target_shard` is the first
    /// shard with an incomplete canonical write, else the first with a lagging projection.
    pub fn from_record(record: &RouterMutationRecord) -> Self {
        let phase = record.lifecycle_phase();
        let target_shard = record
            .shards()
            .unwrap_or_default()
            .iter()
            .find(|shard| !shard.completed())
            .or_else(|| {
                record
                    .shards()
                    .unwrap_or_default()
                    .iter()
                    .find(|shard| !shard.projection_advanced())
            })
            .map(super::facade::stable::label_stats::RouterMutationShardV1::shard_id);
        let next_action = Self::next_action_for_phase(phase).to_string();
        Self {
            mutation_id: record.as_v1().mutation_id,
            phase,
            last_error: record.as_v1().last_error.clone(),
            target_shard,
            next_action,
        }
    }
}

/// Arguments for replacing the admin capability bitmask of one principal.
#[derive(CandidType, Deserialize)]
pub struct GrantCapsArgs {
    /// Principal whose capabilities are replaced.
    pub target: Principal,
    /// Full replacement capability bitmask (`gleaph_auth::AdminCaps` bits).
    pub caps: u64,
}

// ──── JIT metadata elevation ([ADR 0080]) ────

/// Constrained elevation window ([ADR 0080]): the friction stays real because only
/// these four durations are expressible on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum ElevationWindow {
    /// One hour.
    Hour1,
    /// Four hours.
    Hour4,
    /// 24 hours.
    Hour24,
    /// Seven days.
    Day7,
}

impl ElevationWindow {
    /// Window length in nanoseconds, added to the issuance time to form `expires_at`.
    #[must_use]
    pub fn ns(self) -> u64 {
        const HOUR_NS: u64 = 3_600_000_000_000;
        match self {
            ElevationWindow::Hour1 => HOUR_NS,
            ElevationWindow::Hour4 => 4 * HOUR_NS,
            ElevationWindow::Hour24 => 24 * HOUR_NS,
            ElevationWindow::Day7 => 7 * 24 * HOUR_NS,
        }
    }
}

/// Scope of an elevation request or listed elevation row (graph by logical name; the
/// canonical id is resolved inside the Router).
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum ElevationScopeView {
    /// One graph, by logical name.
    Graph(String),
    /// The Router's control plane rather than any one graph.
    ControlPlane,
}

/// Arguments of `elevate_request`: one validated, canonical elevation request. The
/// request stage persists nothing — the issued grant row is the sole evidence chain
/// ([ADR 0080]), so approval restates exactly these fields.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct ElevateRequestArgs {
    /// Principal to elevate; usually the caller, but a `MANAGE_AUTHORIZATION` holder
    /// may file on behalf of another operator.
    pub requester: Principal,
    /// Graph or control plane the elevation covers.
    pub scope: ElevationScopeView,
    /// Non-empty incident reference / justification, bounded by
    /// `gleaph_auth::MAX_ELEVATION_JUSTIFICATION_BYTES`.
    pub justification: String,
    /// How long the issued elevation stays active.
    pub window: ElevationWindow,
}

/// Approval payload of `elevate_approve`: the request being approved plus whether the
/// emergency self-elevation form is used.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct ElevateApproveArgs {
    /// The request being approved, restated field for field.
    pub request: ElevateRequestArgs,
    /// Emergency form ([ADR 0080]): requires `EMERGENCY_ELEVATE`, requires
    /// `requester == caller`, writes approver = requester with the emergency flag set.
    pub emergency: bool,
}

/// Evidence fields of a stored elevation row, as surfaced by introspection. `approver`
/// and `justification` are `Some` exactly on loop-issued rows; grammar-written rows
/// carry no evidence payload.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct GrantEvidenceView {
    /// Text form of the approving principal; for an emergency row, the requester itself.
    pub approver: Option<String>,
    /// Incident reference or justification copied from the request.
    pub justification: Option<String>,
    /// Whether the row was issued through the emergency self-elevation form.
    pub emergency: bool,
}

// ──── Data-plane grant introspection (ADR 0074) ────

/// Subject of a listed grant row: a concrete principal (text form) or the virtual
/// `PUBLIC` pseudo-subject.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum GrantSubjectView {
    /// A concrete principal, in text form.
    Principal(String),
    /// The virtual `PUBLIC` subject: every caller.
    Public,
}

/// Logical traversal direction of a directional `TRAVERSE` grant
/// (`OUTGOING = source → target`). Absent on non-directional rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum GrantDirectionView {
    /// From source to target.
    Outgoing,
    /// From target to source.
    Incoming,
}

/// Privilege operation of a listed grant row ([ADR 0074]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum GrantOperationView {
    /// `MATCH`: see the element in pattern matching.
    Match,
    /// `TRAVERSE`: walk the edge, optionally in one direction only.
    Traverse,
    /// `READ`: read the element's properties.
    Read,
    /// `READ_PROPERTY`: read one named property.
    ReadProperty,
    /// `CREATE`: insert elements of the label.
    Create,
    /// `UPDATE`: change elements of the label.
    Update,
    /// `DELETE`: remove elements of the label.
    Delete,
    /// Metadata-plane elevation row (`READ_METADATA`, [ADR 0080]).
    ReadMetadata,
    /// Marker of the registry owner's implicit root authority over the whole graph
    /// (ADR 0074). Synthesized by introspection only — ownership is
    /// never materialized as a stored grant row.
    ImplicitRoot,
}

/// Kind of the granted resource selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum GrantResourceKindView {
    /// A vertex label.
    Vertex,
    /// An edge label.
    Edge,
    /// Whole-graph coverage marker; used only by the synthesized
    /// [`GrantOperationView::ImplicitRoot`] entry.
    Graph,
}

/// Resource of a listed grant row: selector kind plus reverse-resolved names.
///
/// `property` is set only for `READ_PROPERTY` rows and names one property of the
/// vertex label. For `Graph`-kind entries (the implicit-root marker) `label` carries
/// the graph name and `property` is `None`.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct GrantResourceView {
    /// Selector kind.
    pub kind: GrantResourceKindView,
    /// Label name, or the graph name for a `Graph`-kind entry.
    pub label: String,
    /// Property name of a `READ_PROPERTY` row; `None` otherwise.
    pub property: Option<String>,
}

/// One stored grant row of one graph, as listed by the owner-only introspection query.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct GraphGrantSummary {
    /// Who the grant is for.
    pub subject: GrantSubjectView,
    /// What the grant permits.
    pub operation: GrantOperationView,
    /// Traversal direction of a directional `TRAVERSE` row; `None` otherwise.
    pub direction: Option<GrantDirectionView>,
    /// Label (and property) the grant covers.
    pub resource: GrantResourceView,
    /// Expiry: standing rows are `None`; elevation rows carry the window end
    /// (expired rows read as absent but remain listed until GC).
    pub expires_at_ns: Option<u64>,
    /// Compiled conditional-policy condition printed inline ([ADR 0075]), e.g.
    /// `WHERE visibility = 'public' AND owner = MSG_CALLER()`. Property names resolve
    /// through the graph catalogs; unresolved ids print as `<property N>`.
    pub predicate: Option<String>,
    /// Approval evidence; `Some` exactly on loop-issued elevation rows ([ADR 0080]).
    pub evidence: Option<GrantEvidenceView>,
}

/// One stored elevation row ([ADR 0080]), as listed by the caps-gated review
/// surface. Active and recently-expired rows both appear — expired rows remain stored
/// until GC so post-use review is possible.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct ElevationSummary {
    /// Elevated principal (= the requester the approval named).
    pub requester: GrantSubjectView,
    /// Graph or control plane the elevation covers.
    pub scope: ElevationScopeView,
    /// Window end; `active` compares it against the current time.
    pub expires_at_ns: u64,
    /// Whether `expires_at_ns` is still in the future.
    pub active: bool,
    /// Approval evidence; `None` on grammar-written rows.
    pub evidence: Option<GrantEvidenceView>,
}

/// Arguments for one expired client-mutation-key sweep step. The sweep is
/// operator-driven (like backfill / label-stats projection): call repeatedly,
/// feeding `next_cursor` back as `start_after`, until `done` is true.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AdminSweepMutationKeysStepArgs {
    /// Resume scanning strictly after this key; `None` starts from the beginning.
    pub start_after: Option<ClientMutationKey>,
    /// Maximum journal entries to scan in this step (must be > 0).
    pub max_scan: u32,
}

/// Progress from one expired client-mutation-key sweep step.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AdminSweepMutationKeysStepResult {
    /// Entries examined in this step.
    pub scanned: u32,
    /// Expired entries removed in this step.
    pub removed: u32,
    /// Feed back as `start_after` to continue; `None` when the scan reached the end.
    pub next_cursor: Option<ClientMutationKey>,
    /// True when the whole journal has been scanned in this step.
    pub done: bool,
}

/// Page request for the in-doubt mutation listing.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AdminListInDoubtArgs {
    /// Resume scanning strictly after this key; `None` starts from the beginning.
    pub start_after: Option<ClientMutationKey>,
    /// Maximum journal entries to scan in this step (must be > 0).
    pub max_scan: u32,
}

/// One mutation whose canonical outcome the Router cannot establish.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct InDoubtMutationV1 {
    /// Client key of the in-doubt mutation.
    pub key: ClientMutationKey,
    /// How long it has gone without progress, in nanoseconds.
    pub idle_ns: u64,
}

/// Page of in-doubt mutations plus the scan progress that produced it.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AdminListInDoubtResult {
    /// In-doubt mutations found in this step.
    pub unresolved: Vec<InDoubtMutationV1>,
    /// Feed back as `start_after` to continue; `None` when the scan reached the end.
    pub next_cursor: Option<ClientMutationKey>,
    /// Entries examined in this step.
    pub scanned: u32,
    /// True when the whole journal has been scanned in this step.
    pub done: bool,
}

/// Request to resolve one in-doubt mutation by recording an operator verdict.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AdminResolveInDoubtArgs {
    /// Client key of the in-doubt mutation to resolve.
    pub key: ClientMutationKey,
}

/// The mutation an operator resolved.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AdminResolveInDoubtResult {
    /// Router-assigned id of the resolved mutation.
    pub mutation_id: MutationId,
}

/// Admin: register one caller-installed graph canister as a shard of an existing logical
/// graph (dev mode). The shard bootstraps indexless; attach its index afterwards.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AdminRegisterShardArgs {
    /// Shard id; must equal the next id of the graph's dense shard allocation.
    pub shard_id: ShardId,
    /// Graph canister that serves the shard.
    pub graph_canister: Principal,
    /// Logical graph the shard joins.
    pub logical_graph_name: String,
}

/// Admin: attach (or re-point) a graph-index canister onto an already-registered shard
/// (ADR 0054 indexless bootstrap). Registration never wires an index target; dev mode and
/// operations attach one explicitly through this command, while provisioned mode gets the
/// same wiring through `ensure_index_canisters_provisioned` (ADR 0035 issuance + retrofit
/// attach). Mirrors `AdminAttachVectorIndexShardArgs`, which carries the derived vector
/// target through the same attach-after-registration shape.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AdminAttachIndexShardArgs {
    /// Logical graph that owns the shard.
    pub logical_graph_name: String,
    /// Already-registered shard to attach the index to.
    pub shard_id: ShardId,
    /// Graph-index canister to attach.
    pub index_canister: Principal,
}

/// Admin: wire (or retrofit) a derived vector-index target onto an already-registered shard and
/// drive the attach handshake. The Router records the target in the shard
/// registry, calls the graph shard's router-guarded `admin_set_vector_canister` so its
/// **local** `FederationRouting` carries the target, attaches the shard to the vector canister, and
/// only then flips the durable `vector_index_attached` readiness bit. Idempotent; serves both fresh
/// and existing (upgraded) shards. Rejects an anonymous target.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AdminAttachVectorIndexShardArgs {
    /// Logical graph that owns the shard.
    pub logical_graph_name: String,
    /// Already-registered shard to attach the vector target to.
    pub shard_id: ShardId,
    /// Vector canister to attach; must not be anonymous.
    pub vector_canister: Principal,
}

/// One router-orchestrated batch of label posting backfill on a graph shard.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AdminLabelBackfillStepArgs {
    /// Logical graph that owns the shard.
    pub logical_graph_name: String,
    /// Shard to backfill.
    pub shard_id: ShardId,
    /// Maximum local vertices to scan on the shard in this step (must be > 0).
    pub max_vertices: u32,
}

/// Progress from one router backfill step.
#[derive(CandidType, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdminLabelBackfillStepResult {
    /// Shard the step ran on.
    pub shard_id: ShardId,
    /// First local vertex id the next step scans.
    pub next_vertex_id: LocalVertexId,
    /// Local vertices scanned in this step.
    pub vertices_processed: u32,
    /// Label postings written in this step.
    pub postings_synced: u32,
    /// True when the shard's vertex range is exhausted; further steps are no-ops.
    pub done: bool,
}

/// Router-stable cursor for label posting backfill on one shard.
#[derive(CandidType, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct LabelBackfillShardStatus {
    /// Shard the cursor belongs to.
    pub shard_id: ShardId,
    /// First local vertex id the next step scans.
    pub next_vertex_id: LocalVertexId,
    /// True once the backfill has covered the whole shard.
    pub done: bool,
}

/// One router-orchestrated batch of vertex property posting backfill on a graph shard.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AdminVertexPropertyBackfillStepArgs {
    /// Logical graph that owns the shard.
    pub logical_graph_name: String,
    /// Shard to backfill.
    pub shard_id: ShardId,
    /// Maximum local vertices to scan on the shard in this step (must be > 0).
    pub max_vertices: u32,
}

/// Progress from one router vertex property backfill step.
#[derive(CandidType, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdminVertexPropertyBackfillStepResult {
    /// Shard the step ran on.
    pub shard_id: ShardId,
    /// First local vertex id the next step scans.
    pub next_vertex_id: LocalVertexId,
    /// Local vertices scanned in this step.
    pub vertices_processed: u32,
    /// Vertex property postings written in this step.
    pub postings_synced: u32,
    /// True when the shard's vertex range is exhausted; further steps are no-ops.
    pub done: bool,
}

/// Router-stable cursor for vertex property posting backfill on one shard.
#[derive(CandidType, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct VertexPropertyBackfillShardStatus {
    /// Shard the cursor belongs to.
    pub shard_id: ShardId,
    /// First local vertex id the next step scans.
    pub next_vertex_id: LocalVertexId,
    /// True once the backfill has covered the whole shard.
    pub done: bool,
}

/// One graph shard whose graph-index convergence is queried through the Router.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AdminIndexSyncStatusArgs {
    /// Logical graph that owns the shard.
    pub logical_graph_name: String,
    /// Shard whose index-sync status is queried.
    pub shard_id: ShardId,
}

/// One router-orchestrated batch of edge property posting backfill on a graph shard.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AdminEdgeBackfillStepArgs {
    /// Logical graph that owns the shard.
    pub logical_graph_name: String,
    /// Shard to backfill.
    pub shard_id: ShardId,
    /// Maximum edge property entries to scan on the shard in this step (must be > 0).
    pub max_entries: u32,
}

/// Progress from one router edge backfill step.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AdminEdgeBackfillStepResult {
    /// Shard the step ran on.
    pub shard_id: ShardId,
    /// Opaque shard-side key the next step resumes after; `None` starts from the beginning.
    pub next_after_key: Option<Vec<u8>>,
    /// Edge property entries scanned in this step.
    pub entries_processed: u32,
    /// Edge property postings written in this step.
    pub postings_synced: u32,
    /// True when the shard's edge property entries are exhausted; further steps are no-ops.
    pub done: bool,
}

/// Router-stable cursor for edge property posting backfill on one shard.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct EdgeBackfillShardStatus {
    /// Shard the cursor belongs to.
    pub shard_id: ShardId,
    /// Opaque shard-side key the next step resumes after; `None` starts from the beginning.
    pub after_key: Option<Vec<u8>>,
    /// True once the backfill has covered the whole shard.
    pub done: bool,
}

/// Which posting-backfill cursor a reset (and `advance_backfill`, ADR 0056) targets.
/// `advance_backfill` interprets `max_work` per kind (vertices / entries / deltas) and iterates
/// shards internally. `LabelStats` drives the label-stats projection drain.
#[derive(
    CandidType, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord,
)]
pub enum BackfillKind {
    /// Label posting backfill.
    Label,
    /// Vertex property posting backfill.
    VertexProperty,
    /// Edge property posting backfill.
    Edge,
    /// Label-stats projection drain.
    LabelStats,
}

/// One shard's advance outcome within `advance_backfill` (ADR 0056).
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Deserialize, Serialize)]
pub struct BackfillShardAdvance {
    /// Shard the unit of work ran on.
    pub shard_id: ShardId,
    /// True when this shard has nothing left to do for the kind.
    pub done: bool,
}

/// Graph-level result of one `advance_backfill` call (one bounded unit per shard; the Router
/// iterates shards internally, so shard ids are not exposed at L2 as arguments).
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Deserialize, Serialize)]
pub struct AdvanceBackfillResult {
    /// True when every shard reports `done`.
    pub all_done: bool,
    /// Per-shard outcome of this call.
    pub shards: Vec<BackfillShardAdvance>,
}

/// One shard's backfill status in the kind-keyed `list_backfill_status` view (ADR 0056).
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Deserialize, Serialize)]
pub struct BackfillShardStatus {
    /// Backfill driver the row reports on.
    pub kind: BackfillKind,
    /// Shard the row reports on.
    pub shard_id: ShardId,
    /// True once the driver has covered the whole shard.
    pub done: bool,
}

/// Operator recovery: clear a stuck `in_progress` claim on one shard's backfill
/// cursor (see ADR 0009). Only use after confirming no step is in flight for the
/// shard, since clearing a legitimately in-flight claim re-enables the cursor race.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AdminResetBackfillClaimArgs {
    /// Logical graph that owns the shard.
    pub logical_graph_name: String,
    /// Shard whose claim is cleared.
    pub shard_id: ShardId,
    /// Backfill cursor whose claim is cleared.
    pub kind: BackfillKind,
}

/// One router-orchestrated batch advancing label stats projection for a graph shard.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AdminLabelStatsProjectionStepArgs {
    /// Logical graph that owns the shard.
    pub logical_graph_name: String,
    /// Shard whose label-stats deltas are projected.
    pub shard_id: ShardId,
    /// Maximum pending deltas to apply from the shard log in this step (must be > 0).
    pub max_deltas: u32,
}

/// Progress from one router label stats projection step.
#[derive(CandidType, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdminLabelStatsProjectionStepResult {
    /// Shard the step ran on.
    pub shard_id: ShardId,
    /// Deltas applied to the Router's label stats in this step.
    pub deltas_applied: u32,
    /// True when the shard log had no further pending deltas.
    pub done: bool,
}

/// Wire view of a derived vector-index activation state. Mirrors the internal
/// `VectorIndexActivationState`; `DispatchEnabled` is unreachable in Slice 3 (fail-closed gate).
#[derive(CandidType, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorIndexActivationStateView {
    /// Defined, with no dispatch target set.
    Registered,
    /// Has a target, but dispatch stays blocked by the fail-closed gate.
    DispatchBlocked,
    /// Dispatch to the target is enabled.
    DispatchEnabled,
    /// `DROP VECTOR INDEX` has begun and not finished; a retried drop resumes it.
    Dropping,
}

/// Admin: assign the single dispatch target of an existing vector index.
/// Replaying the same target is idempotent; a different target is rejected.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SetVectorIndexTargetArgs {
    /// Logical graph the index belongs to.
    pub logical_graph_name: String,
    /// Index to assign the target to.
    pub index_id: u32,
    /// Vector canister to dispatch to; must not be anonymous.
    pub target: Principal,
}

/// Wire view of a stored vector-index definition. Algorithm-neutral: physical
/// search knobs (centroids, nlist, page geometry) are deliberately not exposed.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct VectorIndexInfo {
    /// Index id, unique within the graph.
    pub index_id: u32,
    /// Interned id of the embedding name the index covers.
    pub embedding_name_id: u16,
    /// Vector dimension.
    pub dims: u16,
    /// Distance metric.
    pub metric: VectorMetric,
    /// Single dispatch target; `None` until one is assigned.
    pub target: Option<Principal>,
    /// Current activation state.
    pub activation_state: VectorIndexActivationStateView,
    /// SHA-256 of the model image the index's vectors were embedded with (ADR 0155).
    pub model_image: Option<[u8; 32]>,
    /// The weights searches over the index use without a query `WEIGHT` (ADR 0159).
    pub search_weights: gleaph_graph_kernel::search_weights::SearchWeights,
    /// The `gleaph search tune` run that chose them; `None` when set by hand.
    pub tuned: Option<gleaph_graph_kernel::search_weights::SearchTuning>,
}

/// Activation status + fail-closed explanation for one vector-index definition.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct VectorIndexActivationStatus {
    /// Index id, unique within the graph.
    pub index_id: u32,
    /// Current activation state.
    pub activation_state: VectorIndexActivationStateView,
    /// `Some(reason)` while production dispatch/backfill is fail-closed; `None` otherwise.
    pub blocked_reason: Option<String>,
}

/// Wire view of a stored TEXT index status (plan 0297). `Registered` = declared without
/// backfill convergence; `Backfilling` = migration-driven backfill in flight;
/// `Ready` = converged and sealed — the ONLY planner/query-visible state; `Dropping` =
/// `DROP TEXT INDEX` is deleting the canister and a repeated drop resumes it (ADR 0138).
#[derive(CandidType, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextIndexStatusView {
    /// Declared; backfill has not converged.
    Registered,
    /// Migration-driven backfill in flight.
    Backfilling,
    /// Converged and sealed; the only state the planner and queries use.
    Ready,
    /// `DROP TEXT INDEX` in progress; a repeated drop resumes it.
    Dropping,
}

/// Wire view of one TEXT index definition (plan 0297). The logical name itself resolves
/// through the shared index-name catalog; this row carries the creation-fixed shape.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TextIndexInfo {
    /// TEXT index id, unique within the graph.
    pub text_index_id: u32,
    /// Raw `VertexLabelId` of the indexed label.
    pub label_id: u16,
    /// Raw `PropertyId` of the indexed property.
    pub property_id: u32,
    /// Analyzer: 0 = koine, 1 = unicode-bigram, 2 = japanese.
    pub analyzer_id: u32,
    /// TEXT canister serving the index; `None` until one is provisioned.
    pub canister: Option<Principal>,
    /// Current lifecycle status.
    pub status: TextIndexStatusView,
}

/// Physical stable-memory inventory for one registered graph shard.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct GraphStableMemoryStats {
    /// Shard the stats belong to.
    pub shard_id: ShardId,
    /// Graph canister that serves the shard.
    pub graph_canister: Principal,
    /// Stable-memory inventory reported by the graph canister.
    pub memory: gleaph_graph_kernel::stable_memory::StableMemoryStats,
}

/// One page of the Graph shard's batch instruction log, forwarded by the Router
/// so callers do not need Router principal access.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct GraphBatchInstrLogPage {
    /// Shard the log belongs to.
    pub shard_id: ShardId,
    /// Graph canister that serves the shard.
    pub graph_canister: Principal,
    /// Log lines as the graph canister returned them.
    pub lines: Vec<String>,
}

/// Admin: ingest one finite F32 vertex embedding through Router into the owning Graph shard
/// (plan 0048). The caller supplies only the logical graph name, the opaque encoded vertex id,
/// the registered embedding name, and the vector values; Router resolves ownership and the
/// definition, asks Graph to validate vertex metadata, and delivers the values to Vector.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AdminIngestVertexEmbeddingArgs {
    /// Logical graph the vertex belongs to.
    pub logical_graph_name: String,
    /// Opaque 8-byte graph-scoped vertex id (`ELEMENT_ID(v)`).
    pub encoded_vertex_id: Vec<u8>,
    /// Registered embedding name the vector is stored under.
    pub embedding_name: String,
    /// Vector components, every value finite: one vector of the index dimension, or the vertex's
    /// passage vectors concatenated in order (at most `MAX_EMBEDDING_PASSAGES`); the index ranks
    /// the vertex by its nearest passage (ADR 0152).
    pub values: Vec<f32>,
}

/// One item in a batch vertex-embedding ingestion request.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AdminIngestVertexEmbeddingBatchItem {
    /// Opaque 8-byte graph-scoped vertex id (`ELEMENT_ID(v)`).
    pub encoded_vertex_id: Vec<u8>,
    /// Vector components, every value finite: one vector of the index dimension, or the vertex's
    /// passage vectors concatenated in order (at most `MAX_EMBEDDING_PASSAGES`); the index ranks
    /// the vertex by its nearest passage (ADR 0152).
    pub values: Vec<f32>,
    /// Each passage's token vectors for `RERANK`, in the index's `late_interaction` format
    /// (`LateFormat::tail_words` words per passage, in passage order). Required by an index with
    /// late interaction and refused by one without.
    pub late: Option<Vec<u32>>,
}

/// Admin: ingest many finite F32 vertex embeddings through Router into the owning Graph shard(s)
/// via the Router-initiated two-call flow (ADR 0064). Router durably owns each allocated stamp
/// before Graph `stamp_embedding` validates vertex metadata; accepted intents then proceed to
/// Vector with bytes + stamp.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AdminIngestVertexEmbeddingBatchArgs {
    /// Logical graph the vertices belong to.
    pub logical_graph_name: String,
    /// Registered embedding name the vectors are stored under.
    pub embedding_name: String,
    /// The model the vectors were embedded with; it must be the index's model (`None` for an
    /// index that names none), because vectors from another model are not comparable with the
    /// text queries the index embeds (ADR 0148).
    pub model: Option<gleaph_routing_wire::EmbeddingModelId>,
    /// SHA-256 of the model image the vectors were embedded with. Required when `model` is set and
    /// absent otherwise. The first ingestion records it on the index, later ones must match, and
    /// text queries on the index are embedded with this image (ADR 0155).
    pub model_image: Option<[u8; 32]>,
    /// Vertices and their vectors.
    pub items: Vec<AdminIngestVertexEmbeddingBatchItem>,
}

// === ADR 0035 provisioning types ==============================================

/// Stable-memory key for Map 45: `RouterProvisioningRequest` by (`request_id`, `deployment_id`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ProvisioningRequestKey {
    pub request_id: [u8; 32],
    pub deployment_id: DeploymentId,
}

impl ProvisioningRequestKey {
    pub(crate) fn new(request_id: &[u8; 32], deployment_id: DeploymentId) -> Self {
        Self {
            request_id: *request_id,
            deployment_id,
        }
    }
}

impl Storable for ProvisioningRequestKey {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.clone().into_bytes())
    }

    fn into_bytes(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(32 + 30);
        out.extend_from_slice(&self.request_id);
        out.extend_from_slice(&self.deployment_id.to_bytes());
        out
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let bytes = bytes.as_ref();
        let mut request_id = [0u8; 32];
        request_id.copy_from_slice(&bytes[0..32]);
        let deployment_len = 1 + bytes[32] as usize;
        let deployment_id =
            DeploymentId::from_bytes(Cow::Borrowed(&bytes[32..32 + deployment_len]));
        Self {
            request_id,
            deployment_id,
        }
    }
}

/// Secondary index key for Map 46: (`deployment_id`, `graph_name`, `request_id`) → `ProvisioningRequestKey`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ProvisioningByGraphKey {
    pub deployment_id: DeploymentId,
    pub graph_name: String,
    pub request_id: [u8; 32],
}

impl ProvisioningByGraphKey {
    pub(crate) fn new(
        deployment_id: DeploymentId,
        graph_name: &str,
        request_id: &[u8; 32],
    ) -> Self {
        Self {
            deployment_id,
            graph_name: graph_name.to_owned(),
            request_id: *request_id,
        }
    }
}

impl Storable for ProvisioningByGraphKey {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.clone().into_bytes())
    }

    fn into_bytes(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(38 + self.graph_name.len() + 32);
        out.extend_from_slice(&self.deployment_id.to_bytes());
        out.extend_from_slice(&(self.graph_name.len() as u32).to_le_bytes());
        out.extend_from_slice(self.graph_name.as_bytes());
        out.extend_from_slice(&self.request_id);
        out
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let bytes = bytes.as_ref();
        let deployment_len = 1 + bytes[0] as usize;
        let deployment_id = DeploymentId::from_bytes(Cow::Borrowed(&bytes[..deployment_len]));
        let mut offset = deployment_len;
        let graph_name_len = u32::from_le_bytes(
            bytes[offset..offset + 4]
                .try_into()
                .expect("graph_name len"),
        ) as usize;
        offset += 4;
        let graph_name = String::from_utf8(bytes[offset..offset + graph_name_len].to_vec())
            .expect("graph_name utf8");
        offset += graph_name_len;
        let mut request_id = [0u8; 32];
        request_id.copy_from_slice(&bytes[offset..offset + 32]);
        Self {
            deployment_id,
            graph_name,
            request_id,
        }
    }
}

/// Identity of the provisioning request that holds an intent lock in Map 47.
///
/// Each lock is owner-bound to a specific `(request_id, deployment_id)`, so a lock held by one
/// request cannot satisfy the preflight of another request, and a release can only remove locks
/// owned by the request being advanced or rolled back. `request_id` is the content hash, so it
/// already distinguishes different request content; no separate fingerprint is needed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IntentLockOwner {
    pub request_key: ProvisioningRequestKey,
}

impl IntentLockOwner {
    pub(crate) fn new(request_key: ProvisioningRequestKey) -> Self {
        Self { request_key }
    }
}

impl Storable for IntentLockOwner {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        self.request_key.to_bytes()
    }

    fn into_bytes(self) -> Vec<u8> {
        self.request_key.into_bytes()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Self {
            request_key: ProvisioningRequestKey::from_bytes(bytes),
        }
    }
}

/// Router-side lifecycle state for a provisioning request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub(crate) enum RouterProvisioningRequestState {
    Pending,
    Submitted,
    AwaitingAck,
    Completed,
    Failed { reason: String },
}

/// Router canonical record for an issuance intent (ADR 0035).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub(crate) struct RouterProvisioningRequest {
    pub request_id: [u8; 32],
    pub caller: Principal,
    pub owner: Principal,
    pub admins: BTreeSet<Principal>,
    pub provision_target: Principal,
    /// Exact Candid argument bytes dispatched to Provision. Retry sends these bytes verbatim.
    pub resolved_request_bytes: Vec<u8>,
    pub state: RouterProvisioningRequestState,
    pub created_at_ns: u64,
}

#[derive(Clone, Debug, CandidType, Serialize, Deserialize)]
enum RouterProvisioningRequestStableRecord {
    V1(RouterProvisioningRequest),
}

impl Storable for RouterProvisioningRequest {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(
            Encode!(&RouterProvisioningRequestStableRecord::V1(self.clone()))
                .expect("encode RouterProvisioningRequest"),
        )
    }

    fn into_bytes(self) -> Vec<u8> {
        Encode!(&RouterProvisioningRequestStableRecord::V1(self))
            .expect("encode RouterProvisioningRequest")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        match Decode!(bytes.as_ref(), RouterProvisioningRequestStableRecord)
            .expect("decode RouterProvisioningRequest")
        {
            RouterProvisioningRequestStableRecord::V1(v1) => v1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::stable::label_stats::RouterMutationShardV1;

    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "ratchet: replace these flags with an enum parameter"
    )]
    fn shard(id: u32, completed: bool, projection_advanced: bool) -> RouterMutationShardV1 {
        let mut shard = RouterMutationShardV1::new(ShardId::new(id), Principal::anonymous(), None);
        shard.set_completed(completed);
        shard.set_projection_advanced(projection_advanced);
        shard
    }

    fn record_with(shards: Vec<RouterMutationShardV1>) -> RouterMutationRecord {
        let mut record = RouterMutationRecord::new(7.into(), 0, [0; 32]);
        record.as_v1_mut().routing_in_progress = false;
        record.as_v1_mut().payload =
            crate::facade::stable::label_stats::RouterMutationPayloadV1::Scalar {
                shards,
                retirement: None,
            };
        record
    }

    #[test]
    fn status_for_canonical_pending_points_at_outstanding_shard_and_asks_retry() {
        let record = record_with(vec![shard(0, true, true), shard(1, false, false)]);
        let status = MutationStatus::from_record(&record);
        assert_eq!(status.mutation_id, 7);
        assert_eq!(status.phase, MutationLifecyclePhase::CanonicalPending);
        assert_eq!(status.target_shard, Some(ShardId::new(1)));
        assert!(status.next_action.contains("retry"));
    }

    #[test]
    fn status_for_projection_pending_is_automatic_recovery() {
        let record = record_with(vec![shard(0, true, false)]);
        let status = MutationStatus::from_record(&record);
        assert_eq!(status.phase, MutationLifecyclePhase::CanonicalCommitted);
        assert_eq!(status.target_shard, Some(ShardId::new(0)));
        assert!(status.next_action.starts_with("none"));
    }

    #[test]
    fn status_for_completed_has_no_target_or_action() {
        let mut record = record_with(vec![shard(0, true, true)]);
        record.as_v1_mut().completed_row_count = Some(3);
        let status = MutationStatus::from_record(&record);
        assert_eq!(status.phase, MutationLifecyclePhase::Completed);
        assert_eq!(status.target_shard, None);
        assert_eq!(status.next_action, "none");
    }

    #[test]
    fn bulk_load_status_page_64_fits_safe_candid_bound() {
        validate_max_receipts(MAX_BULK_LOAD_RECEIPTS_PER_PAGE)
            .expect("maximum status page must fit the safe response bound");
    }

    #[test]
    fn bulk_load_status_page_65_rejects_before_iteration() {
        let error = validate_max_receipts(MAX_BULK_LOAD_RECEIPTS_PER_PAGE + 1)
            .expect_err("status page cap must reject before stable iteration");
        assert!(error.contains("1..=64"), "{error}");
    }

    #[test]
    fn bulk_load_chunk_fingerprint_normalizes_catalog_order_but_not_item_order() {
        let first = BulkLoadChunkV1::Vertices(vec![AtomicInsertVertexV1 {
            vertex_labels: vec!["z".into(), "a".into()],
            initial_properties: vec![
                AtomicInsertPropertyV1 {
                    property_name: "z".into(),
                    value: vec![2],
                },
                AtomicInsertPropertyV1 {
                    property_name: "a".into(),
                    value: vec![1],
                },
            ],
        }]);
        let reordered_catalogs = BulkLoadChunkV1::Vertices(vec![AtomicInsertVertexV1 {
            vertex_labels: vec!["a".into(), "z".into()],
            initial_properties: vec![
                AtomicInsertPropertyV1 {
                    property_name: "a".into(),
                    value: vec![1],
                },
                AtomicInsertPropertyV1 {
                    property_name: "z".into(),
                    value: vec![2],
                },
            ],
        }]);
        assert_eq!(
            first.fingerprint().unwrap(),
            reordered_catalogs.fingerprint().unwrap()
        );
        let changed = BulkLoadChunkV1::Vertices(vec![
            AtomicInsertVertexV1 {
                vertex_labels: vec!["a".into()],
                initial_properties: Vec::new(),
            },
            AtomicInsertVertexV1 {
                vertex_labels: vec!["z".into()],
                initial_properties: Vec::new(),
            },
        ]);
        assert_ne!(first.fingerprint().unwrap(), changed.fingerprint().unwrap());
    }

    #[test]
    fn bulk_load_chunk_exceeding_atomic_insert_cap_is_admitted() {
        // Resumable bulk-load chunks are not capped at MAX_ATOMIC_INSERT_OPERATIONS (ADR 0060):
        // the runtime instruction budget decides the committed prefix, and the payload bound
        // bounds the candidate size.
        let chunk = BulkLoadChunkV1::Vertices(
            (0..=MAX_ATOMIC_INSERT_OPERATIONS)
                .map(|_| AtomicInsertVertexV1 {
                    vertex_labels: vec!["Person".to_owned()],
                    initial_properties: Vec::new(),
                })
                .collect(),
        );
        chunk
            .validate()
            .expect("chunk above the atomic-insert cap must pass bulk-load validation");
    }

    #[test]
    fn bulk_load_chunk_above_atomic_insert_cap_classifies() {
        // ADR 0060: `bulk_load` has no fixed operation cap; the classification path used by
        // `build_graph_request` must admit chunks above MAX_ATOMIC_INSERT_OPERATIONS even though
        // the shared atomic-insert request validate still caps the public `atomic_insert` path.
        let vertex = || AtomicInsertVertexV1 {
            vertex_labels: vec!["Person".to_owned()],
            initial_properties: Vec::new(),
        };
        let request = AtomicInsertRequest::V1(AtomicInsertRequestV1 {
            mutation_request: gleaph_graph_kernel::federation::MutationRequest {
                session: 1,
                seq: 1,
                ack_below: 0,
            },
            graph_name: Some("tenant.main".into()),
            operations: (0..=MAX_ATOMIC_INSERT_OPERATIONS)
                .map(|_| AtomicInsertOperationV1::Vertex(vertex()))
                .collect(),
        });
        let classified = request
            .clone()
            .into_classified_bulk()
            .expect("bulk chunk above the atomic-insert cap must classify");
        assert!(matches!(
            classified,
            ClassifiedAtomicInsertRequest::Vertex(_)
        ));
        // The public atomic-insert path still enforces the cap.
        assert!(request.validate().is_err());
        // An empty bulk chunk is still rejected.
        let empty = AtomicInsertRequest::V1(AtomicInsertRequestV1 {
            mutation_request: gleaph_graph_kernel::federation::MutationRequest {
                session: 1,
                seq: 2,
                ack_below: 0,
            },
            graph_name: Some("tenant.main".into()),
            operations: Vec::new(),
        });
        assert!(empty.into_classified_bulk().is_err());
    }

    #[test]
    fn batch_response_projects_graph_specific_receipts_to_common_counts() {
        use gleaph_graph_kernel::plan_exec::{
            GraphOrderedEdgeBatchReceiptV1, GraphOrderedMixedBatchReceiptV1,
            GraphOrderedVertexBatchReceiptV1, MutationTokenShard,
        };

        let watermark = MutationTokenShard {
            shard_id: ShardId::new(0),
            label_stats_seq: None,
        };
        let encoding_key =
            gleaph_graph_kernel::federation::ElementIdEncodingKey::host_test_fixture();
        let encoded = |local_id| {
            gleaph_graph_kernel::federation::encode_global_vertex_id(
                &encoding_key,
                GlobalVertexId::new(ShardId::new(0), local_id),
            )
            .0
            .to_vec()
        };
        let mut record = record_with(Vec::new());
        record.as_v1_mut().payload =
            crate::facade::stable::label_stats::RouterMutationPayloadV1::CompletedOrderedEdgeBatch {
                graph_request_fingerprint: [0; 32],
                receipt: GraphOrderedEdgeBatchReceiptV1 {
                    logical_edge_count: 3,
                    emitted_delta_first_seq: None,
                    emitted_delta_last_seq: None,
                    hot_forward_vertices: gleaph_graph_kernel::federation::LocalVertexIds::new(),
                },
                projection_watermark: watermark.clone(),
            };
        assert_eq!(
            AtomicInsertResponse::from_record(&record).receipt,
            Some(AtomicInsertReceiptV1 {
                logical_operation_count: 3,
                logical_vertex_count: 0,
                logical_edge_count: 3,
                allocated_vertex_ids: Vec::new(),
            })
        );

        record.as_v1_mut().payload = crate::facade::stable::label_stats::RouterMutationPayloadV1::
            CompletedOrderedVertexBatch {
                graph_request_fingerprint: [0; 32],
                receipt: GraphOrderedVertexBatchReceiptV1 {
                    logical_vertex_count: 2,
                    emitted_delta_first_seq: None,
                    emitted_delta_last_seq: None,
                    hot_forward_vertices: gleaph_graph_kernel::federation::LocalVertexIds::new(),
                    allocated_vertex_ids: vec![2.into(), 3.into()].into(),
                },
                projection_watermark: watermark.clone(),
            };
        assert_eq!(
            AtomicInsertResponse::from_record(&record).receipt,
            Some(AtomicInsertReceiptV1 {
                logical_operation_count: 2,
                logical_vertex_count: 2,
                logical_edge_count: 0,
                allocated_vertex_ids: vec![encoded(2.into()), encoded(3.into())],
            })
        );

        record.as_v1_mut().payload = crate::facade::stable::label_stats::RouterMutationPayloadV1::
            CompletedOrderedMixedBatch {
                graph_request_fingerprint: [0; 32],
                receipt: GraphOrderedMixedBatchReceiptV1 {
                    logical_operation_count: 5,
                    logical_vertex_count: 2,
                    logical_edge_count: 3,
                    emitted_delta_first_seq: None,
                    emitted_delta_last_seq: None,
                    hot_forward_vertices: gleaph_graph_kernel::federation::LocalVertexIds::new(),
                    allocated_vertex_ids: vec![2.into(), 3.into()].into(),
                },
                projection_watermark: watermark,
            };
        assert_eq!(
            AtomicInsertResponse::from_record(&record).receipt,
            Some(AtomicInsertReceiptV1 {
                logical_operation_count: 5,
                logical_vertex_count: 2,
                logical_edge_count: 3,
                allocated_vertex_ids: vec![encoded(2.into()), encoded(3.into())],
            })
        );
    }

    #[test]
    fn atomic_insert_response_preflight_uses_full_public_status_envelope() {
        let operation_count = MAX_ATOMIC_INSERT_OPERATIONS;
        let vertex_count = MAX_ATOMIC_INSERT_OPERATIONS;
        let worst_case = worst_case_atomic_insert_response_size(operation_count, vertex_count)
            .expect("worst-case response size");

        let undercounted: Result<AtomicInsertResponse, crate::state::RouterError> =
            Ok(AtomicInsertResponse {
                status: MutationStatus {
                    mutation_id: MutationId::new(u64::MAX),
                    phase: MutationLifecyclePhase::Completed,
                    last_error: None,
                    target_shard: None,
                    next_action: String::new(),
                },
                receipt: Some(AtomicInsertReceiptV1 {
                    logical_operation_count: operation_count as u64,
                    logical_vertex_count: vertex_count as u64,
                    logical_edge_count: 0,
                    allocated_vertex_ids: vec![
                        vec![0; gleaph_graph_kernel::federation::ENCODED_VERTEX_ID_BYTES];
                        vertex_count
                    ],
                }),
            });
        let undercounted_size = Encode!(&undercounted)
            .expect("encode undercounted response")
            .len();
        assert!(
            worst_case > undercounted_size,
            "omitting diagnostics, target shard, and real next_action must undercount"
        );
        assert!(
            worst_case <= gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES,
            "the configured atomic insert maximum must remain publicly returnable"
        );
    }

    #[test]
    fn atomic_insert_response_preflight_enforces_exact_encoded_boundary() {
        let exact =
            worst_case_atomic_insert_response_size(7, 5).expect("exact worst-case response size");
        preflight_atomic_insert_response_size_at_limit(7, 5, exact)
            .expect("an exact-boundary response fits");
        assert_eq!(
            preflight_atomic_insert_response_size_at_limit(7, 5, exact - 1),
            Err("atomic insert worst-case response exceeds the safe payload bound".into()),
            "a receipt-only or empty-status implementation would wrongly accept this limit"
        );
    }

    #[test]
    fn atomic_insert_request_round_trips_fingerprints_without_client_key_and_classifies_edge() {
        let request = AtomicInsertRequest::V1(AtomicInsertRequestV1 {
            mutation_request: gleaph_graph_kernel::federation::MutationRequest {
                session: 1,
                seq: 3,
                ack_below: 0,
            },
            graph_name: Some("tenant.main".into()),
            operations: vec![AtomicInsertOperationV1::Edge(AtomicInsertEdgeV1 {
                source: AtomicInsertEndpointV1::Existing(vec![1; 8]),
                target: AtomicInsertEndpointV1::Existing(vec![2; 8]),
                directed: true,
                edge_label_name: Some("KNOWS".into()),
                inline_property: Some(vec![1, 2]),
                initial_edge_properties: vec![AtomicInsertPropertyV1 {
                    property_name: "weight".into(),
                    value: vec![3, 4],
                }],
            })],
        });
        request.validate().expect("valid atomic insert request");
        let fingerprint = request
            .public_fingerprint()
            .expect("atomic insert fingerprint");
        let bytes = Encode!(&request).expect("encode atomic insert request");
        let decoded: AtomicInsertRequest =
            Decode!(&bytes, AtomicInsertRequest).expect("decode atomic insert request");
        assert_eq!(decoded, request);
        let mut retry = request.clone();
        let AtomicInsertRequest::V1(ref mut retry_request) = retry;
        retry_request.mutation_request.seq += 1;
        assert_eq!(retry.public_fingerprint().unwrap(), fingerprint);
        let (classified, classified_fingerprint) = request.into_classified().unwrap();
        assert_eq!(classified_fingerprint, fingerprint);
        assert!(matches!(classified, ClassifiedAtomicInsertRequest::Edge(_)));
    }

    #[test]
    fn atomic_insert_request_classifies_vertex_only_operations() {
        let request = AtomicInsertRequest::V1(AtomicInsertRequestV1 {
            mutation_request: gleaph_graph_kernel::federation::MutationRequest {
                session: 1,
                seq: 4,
                ack_below: 0,
            },
            graph_name: Some("tenant.main".into()),
            operations: vec![AtomicInsertOperationV1::Vertex(AtomicInsertVertexV1 {
                vertex_labels: vec!["Person".into(), "User".into()],
                initial_properties: vec![AtomicInsertPropertyV1 {
                    property_name: "name".into(),
                    value: vec![1, 2],
                }],
            })],
        });
        let (classified, _) = request.into_classified().unwrap();
        assert!(matches!(
            classified,
            ClassifiedAtomicInsertRequest::Vertex(_)
        ));
    }

    #[test]
    fn atomic_insert_request_classifies_mixed_operations_and_validates_vertex_ordinals() {
        let request = AtomicInsertRequest::V1(AtomicInsertRequestV1 {
            mutation_request: gleaph_graph_kernel::federation::MutationRequest {
                session: 1,
                seq: 5,
                ack_below: 0,
            },
            graph_name: Some("tenant.main".into()),
            operations: vec![
                AtomicInsertOperationV1::Vertex(AtomicInsertVertexV1 {
                    vertex_labels: vec!["Person".into()],
                    initial_properties: Vec::new(),
                }),
                AtomicInsertOperationV1::Edge(AtomicInsertEdgeV1 {
                    source: AtomicInsertEndpointV1::NewVertexOrdinal(0),
                    target: AtomicInsertEndpointV1::Existing(vec![2; 8]),
                    directed: true,
                    edge_label_name: None,
                    inline_property: None,
                    initial_edge_properties: Vec::new(),
                }),
            ],
        });
        let (classified, _) = request.into_classified().unwrap();
        assert!(matches!(
            classified,
            ClassifiedAtomicInsertRequest::Mixed(_)
        ));
    }

    #[test]
    fn ordered_mixed_target_shard_comes_from_existing_endpoints() {
        let key = gleaph_graph_kernel::federation::ElementIdEncodingKey::host_test_fixture();
        let existing = gleaph_graph_kernel::federation::encode_global_vertex_id(
            &key,
            GlobalVertexId::new(ShardId::new(4), 11.into()),
        );
        let request = OrderedMixedBatchRequest::V1(OrderedMixedBatchRequestV1 {
            mutation_request: gleaph_graph_kernel::federation::MutationRequest {
                session: 1,
                seq: 6,
                ack_below: 0,
            },
            graph_name: Some("tenant.main".into()),
            operations: vec![
                AtomicInsertOperationV1::Vertex(AtomicInsertVertexV1 {
                    vertex_labels: Vec::new(),
                    initial_properties: Vec::new(),
                }),
                AtomicInsertOperationV1::Edge(AtomicInsertEdgeV1 {
                    source: AtomicInsertEndpointV1::NewVertexOrdinal(0),
                    target: AtomicInsertEndpointV1::Existing(existing.0.to_vec()),
                    directed: true,
                    edge_label_name: None,
                    inline_property: None,
                    initial_edge_properties: Vec::new(),
                }),
            ],
        });
        assert_eq!(
            request.existing_endpoint_shard(&key).unwrap(),
            Some(ShardId::new(4))
        );
    }

    #[test]
    fn ordered_mixed_target_shard_rejects_existing_endpoints_from_multiple_shards() {
        let key = gleaph_graph_kernel::federation::ElementIdEncodingKey::host_test_fixture();
        let first = gleaph_graph_kernel::federation::encode_global_vertex_id(
            &key,
            GlobalVertexId::new(ShardId::new(4), 11.into()),
        );
        let second = gleaph_graph_kernel::federation::encode_global_vertex_id(
            &key,
            GlobalVertexId::new(ShardId::new(5), 12.into()),
        );
        let request = OrderedMixedBatchRequest::V1(OrderedMixedBatchRequestV1 {
            mutation_request: gleaph_graph_kernel::federation::MutationRequest {
                session: 1,
                seq: 7,
                ack_below: 0,
            },
            graph_name: Some("tenant.main".into()),
            operations: vec![
                AtomicInsertOperationV1::Vertex(AtomicInsertVertexV1 {
                    vertex_labels: Vec::new(),
                    initial_properties: Vec::new(),
                }),
                AtomicInsertOperationV1::Edge(AtomicInsertEdgeV1 {
                    source: AtomicInsertEndpointV1::Existing(first.0.to_vec()),
                    target: AtomicInsertEndpointV1::Existing(second.0.to_vec()),
                    directed: true,
                    edge_label_name: None,
                    inline_property: None,
                    initial_edge_properties: Vec::new(),
                }),
            ],
        });
        assert!(request.existing_endpoint_shard(&key).is_err());
    }

    #[test]
    fn ordered_mixed_request_converts_to_graph_operation_phases() {
        let request = OrderedMixedBatchRequest::V1(OrderedMixedBatchRequestV1 {
            mutation_request: gleaph_graph_kernel::federation::MutationRequest {
                session: 1,
                seq: 8,
                ack_below: 0,
            },
            graph_name: Some("tenant.main".into()),
            operations: vec![
                AtomicInsertOperationV1::Vertex(AtomicInsertVertexV1 {
                    vertex_labels: Vec::new(),
                    initial_properties: Vec::new(),
                }),
                AtomicInsertOperationV1::Edge(AtomicInsertEdgeV1 {
                    source: AtomicInsertEndpointV1::NewVertexOrdinal(0),
                    target: AtomicInsertEndpointV1::NewVertexOrdinal(0),
                    directed: false,
                    edge_label_name: None,
                    inline_property: Some(vec![7, 8]),
                    initial_edge_properties: Vec::new(),
                }),
            ],
        });
        let graph_request = request
            .to_graph_request(
                GraphId::from_raw(11),
                ShardId::new(3),
                Principal::from_slice(&[1]),
                &gleaph_graph_kernel::federation::ElementIdEncodingKey::host_test_fixture(),
                Default::default(),
                Default::default(),
            )
            .expect("convert mixed request");
        let gleaph_graph_kernel::plan_exec::OrderedMixedBatchGraphRequest::V1(graph_request) =
            graph_request;
        assert_eq!(graph_request.operations.len(), 2);
        assert!(matches!(
            graph_request.operations[0],
            gleaph_graph_kernel::plan_exec::OrderedMixedGraphOperationV1::Vertex(_)
        ));
        let gleaph_graph_kernel::plan_exec::OrderedMixedGraphOperationV1::Edge(edge) =
            &graph_request.operations[1]
        else {
            panic!("second operation must remain an edge");
        };
        assert_eq!(
            edge.source,
            gleaph_graph_kernel::plan_exec::OrderedMixedGraphEndpointV1::NewVertexOrdinal(0)
        );
        assert_eq!(edge.inline_property_bytes, vec![7, 8]);
    }

    #[test]
    fn atomic_insert_request_rejects_unknown_vertex_ordinal() {
        let request = AtomicInsertRequest::V1(AtomicInsertRequestV1 {
            mutation_request: gleaph_graph_kernel::federation::MutationRequest {
                session: 1,
                seq: 9,
                ack_below: 0,
            },
            graph_name: Some("tenant.main".into()),
            operations: vec![AtomicInsertOperationV1::Edge(AtomicInsertEdgeV1 {
                source: AtomicInsertEndpointV1::NewVertexOrdinal(0),
                target: AtomicInsertEndpointV1::Existing(vec![2; 8]),
                directed: true,
                edge_label_name: None,
                inline_property: None,
                initial_edge_properties: Vec::new(),
            })],
        });
        assert!(request.validate().is_err());
    }

    #[test]
    fn atomic_insert_fingerprint_canonicalizes_property_order_only() {
        let mut request = AtomicInsertRequest::V1(AtomicInsertRequestV1 {
            mutation_request: gleaph_graph_kernel::federation::MutationRequest {
                session: 1,
                seq: 10,
                ack_below: 0,
            },
            graph_name: Some("tenant.main".into()),
            operations: vec![AtomicInsertOperationV1::Edge(AtomicInsertEdgeV1 {
                source: AtomicInsertEndpointV1::Existing(vec![1; 8]),
                target: AtomicInsertEndpointV1::Existing(vec![2; 8]),
                directed: true,
                edge_label_name: None,
                inline_property: None,
                initial_edge_properties: vec![
                    AtomicInsertPropertyV1 {
                        property_name: "zeta".into(),
                        value: vec![1],
                    },
                    AtomicInsertPropertyV1 {
                        property_name: "alpha".into(),
                        value: vec![2],
                    },
                ],
            })],
        });
        let fingerprint = request.public_fingerprint().expect("fingerprint");
        {
            let AtomicInsertRequest::V1(ref mut request_v1) = request;
            let AtomicInsertOperationV1::Edge(item) = &mut request_v1.operations[0] else {
                panic!("operation must remain an edge");
            };
            item.initial_edge_properties.swap(0, 1);
        }
        assert_eq!(request.public_fingerprint().unwrap(), fingerprint);

        {
            let AtomicInsertRequest::V1(ref mut request_v1) = request;
            let AtomicInsertOperationV1::Edge(item) = &mut request_v1.operations[0] else {
                panic!("operation must remain an edge");
            };
            item.target = AtomicInsertEndpointV1::Existing(vec![3; 8]);
        }
        assert_ne!(request.public_fingerprint().unwrap(), fingerprint);
    }

    #[test]
    fn atomic_insert_request_rejects_empty_property_name() {
        let request = AtomicInsertRequest::V1(AtomicInsertRequestV1 {
            mutation_request: gleaph_graph_kernel::federation::MutationRequest {
                session: 1,
                seq: 11,
                ack_below: 0,
            },
            graph_name: Some("tenant.main".into()),
            operations: vec![AtomicInsertOperationV1::Edge(AtomicInsertEdgeV1 {
                source: AtomicInsertEndpointV1::Existing(vec![1; 8]),
                target: AtomicInsertEndpointV1::Existing(vec![2; 8]),
                directed: true,
                edge_label_name: None,
                inline_property: None,
                initial_edge_properties: vec![AtomicInsertPropertyV1 {
                    property_name: String::new(),
                    value: Vec::new(),
                }],
            })],
        });
        assert!(request.validate().is_err());
    }

    #[test]
    fn atomic_insert_request_enforces_operation_and_property_name_bounds() {
        let operation = AtomicInsertOperationV1::Vertex(AtomicInsertVertexV1 {
            vertex_labels: Vec::new(),
            initial_properties: Vec::new(),
        });
        let empty = AtomicInsertRequest::V1(AtomicInsertRequestV1 {
            mutation_request: gleaph_graph_kernel::federation::MutationRequest {
                session: 1,
                seq: 12,
                ack_below: 0,
            },
            graph_name: Some("tenant.main".into()),
            operations: Vec::new(),
        });
        assert!(empty.validate().is_err());

        let oversized = AtomicInsertRequest::V1(AtomicInsertRequestV1 {
            mutation_request: gleaph_graph_kernel::federation::MutationRequest {
                session: 1,
                seq: 13,
                ack_below: 0,
            },
            graph_name: Some("tenant.main".into()),
            operations: vec![operation; MAX_ATOMIC_INSERT_OPERATIONS + 1],
        });
        assert!(oversized.validate().is_err());

        let duplicate = AtomicInsertRequest::V1(AtomicInsertRequestV1 {
            mutation_request: gleaph_graph_kernel::federation::MutationRequest {
                session: 1,
                seq: 14,
                ack_below: 0,
            },
            graph_name: Some("tenant.main".into()),
            operations: vec![AtomicInsertOperationV1::Vertex(AtomicInsertVertexV1 {
                vertex_labels: Vec::new(),
                initial_properties: vec![
                    AtomicInsertPropertyV1 {
                        property_name: "name".into(),
                        value: vec![1],
                    },
                    AtomicInsertPropertyV1 {
                        property_name: "name".into(),
                        value: vec![2],
                    },
                ],
            })],
        });
        assert!(duplicate.validate().is_err());
    }

    #[test]
    fn ordered_edge_request_decodes_with_the_home_end_first() {
        use gleaph_graph_kernel::federation::{
            ElementIdEncodingKey, GlobalVertexId, encode_global_vertex_id,
        };

        let key = ElementIdEncodingKey::host_test_fixture();
        let source = encode_global_vertex_id(&key, GlobalVertexId::new(ShardId::new(3), 11.into()));
        let target = encode_global_vertex_id(&key, GlobalVertexId::new(ShardId::new(3), 12.into()));
        let request = OrderedEdgeBatchRequest::V1(OrderedEdgeBatchRequestV1 {
            mutation_request: gleaph_graph_kernel::federation::MutationRequest {
                session: 1,
                seq: 15,
                ack_below: 0,
            },
            graph_name: Some("tenant.main".into()),
            items: vec![OrderedEdgeInsertRequestItemV1 {
                source: source.0.to_vec(),
                target: target.0.to_vec(),
                directed: false,
                edge_label_name: None,
                inline_property: None,
                initial_edge_properties: vec![AtomicInsertPropertyV1 {
                    property_name: "weight".into(),
                    value: vec![7, 8],
                }],
            }],
        });
        assert_eq!(
            request.decode_home_shard_endpoints(&key).unwrap(),
            vec![(
                GlobalVertexId::new(ShardId::new(3), 12.into()),
                GlobalVertexId::new(ShardId::new(3), 11.into()),
            )]
        );

        let graph_request = request
            .to_graph_request(
                GraphId::from_raw(7),
                ShardId::new(3),
                Principal::self_authenticating([9; 32]),
                &[(
                    GlobalVertexId::new(ShardId::new(3), 12.into()),
                    GlobalVertexId::new(ShardId::new(3), 11.into()),
                )],
                gleaph_graph_kernel::plan_exec::ResolvedLabelTable::default(),
                gleaph_graph_kernel::plan_exec::ResolvedPropertyTable {
                    properties: vec![gleaph_graph_kernel::plan_exec::ResolvedProperty {
                        name: "weight".into(),
                        id: PropertyId::from_raw(4),
                    }],
                    declared_numbers: vec![],
                },
            )
            .unwrap();
        let gleaph_graph_kernel::plan_exec::OrderedEdgeBatchGraphRequest::V1(graph_request) =
            graph_request;
        assert_eq!(graph_request.graph_id, GraphId::from_raw(7));
        assert_eq!(graph_request.items[0].source_local_vertex_id, 12);
        assert_eq!(
            graph_request.items[0].target,
            gleaph_graph_kernel::plan_exec::OrderedEdgeTargetV1::Local(11.into())
        );
        assert_eq!(
            graph_request.items[0].resolved_initial_edge_properties[0].property_id,
            PropertyId::from_raw(4)
        );
    }

    #[test]
    fn ordered_edge_request_names_a_remote_end_and_refuses_two_home_shards() {
        use gleaph_graph_kernel::federation::{
            ElementIdEncodingKey, GlobalVertexId, encode_global_vertex_id,
        };

        let key = ElementIdEncodingKey::host_test_fixture();
        let at = |shard: u32, local: u32| {
            encode_global_vertex_id(&key, GlobalVertexId::new(ShardId::new(shard), local.into()))
                .0
                .to_vec()
        };
        let item = |source: Vec<u8>, target: Vec<u8>| OrderedEdgeInsertRequestItemV1 {
            source,
            target,
            directed: true,
            edge_label_name: None,
            inline_property: None,
            initial_edge_properties: vec![],
        };
        let request = |items| {
            OrderedEdgeBatchRequest::V1(OrderedEdgeBatchRequestV1 {
                mutation_request: gleaph_graph_kernel::federation::MutationRequest {
                    session: 1,
                    seq: 16,
                    ack_below: 0,
                },
                graph_name: None,
                items,
            })
        };

        let remote = request(vec![item(at(3, 11), at(4, 12))]);
        let endpoints = remote.decode_home_shard_endpoints(&key).unwrap();
        let far = GlobalVertexId::new(ShardId::new(4), 12.into());
        assert_eq!(
            endpoints,
            vec![(GlobalVertexId::new(ShardId::new(3), 11.into()), far)]
        );
        let gleaph_graph_kernel::plan_exec::OrderedEdgeBatchGraphRequest::V1(graph_request) =
            remote
                .to_graph_request(
                    GraphId::from_raw(7),
                    ShardId::new(3),
                    Principal::self_authenticating([9; 32]),
                    &endpoints,
                    gleaph_graph_kernel::plan_exec::ResolvedLabelTable::default(),
                    gleaph_graph_kernel::plan_exec::ResolvedPropertyTable::default(),
                )
                .unwrap();
        assert_eq!(
            graph_request.items[0].target,
            gleaph_graph_kernel::plan_exec::OrderedEdgeTargetV1::Remote(far)
        );

        let split = request(vec![item(at(3, 11), at(4, 12)), item(at(4, 13), at(3, 14))]);
        assert!(split.decode_home_shard_endpoints(&key).is_err());
    }
}

// === ADR 0035: Router outbound accept_envelope send ==================

/// Router-side ingress error enum for the outbound Provision call.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum RouterOutboundError {
    /// The call to Provision failed in transport, or Provision rejected it.
    CallFailed(String),
    /// Provision does not know the Router's deployment.
    UnknownDeployment,
    /// Provision rejected the request before any effect (unauthorized, intent lock held or invalid
    /// resources).
    ProvenPreEffectRejection(String),
    /// Provision reported a conflicting request.
    Conflict,
    /// Provision rejected the request for another reason; carries its error in debug form.
    IngressRejected(String),
    /// The Provision reply could not be Candid-decoded.
    EncodingFailed(String),
}

/// Router ingress arguments for `provision_graph`.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct ProvisionGraphArgs {
    /// Logical name of the graph to provision.
    pub graph_name: String,
    /// Resources to provision; the first is the canonical intent. Must be non-empty.
    pub requested_resources: Vec<ProvisionableResource>,
    /// End user the Provision job is attributed to; must not be anonymous.
    pub authorized_caller: Principal,
    /// Graph owner (receives `Admin` + owner role). Required so the Router can register the
    /// provisioned graph into its catalog from `created_resources`.
    pub owner: Principal,
    /// Additional graph admins seeded at registration.
    pub admins: BTreeSet<Principal>,
    /// Analyzer id baked into the install args of a provisioned TEXT canister
    /// (plan 0334; plan 0343 renames the DDL identifier `mecab` to `japanese`, id
    /// unchanged): 0 = koine, 1 = unicode-bigram, 2 = japanese. Ignored for other resource
    /// kinds; the issuer always sets it.
    pub text_analyzer_id: u32,
    /// Dictionary kinds selected via `WITH DICTIONARY` (plan 0343), in admission
    /// canonical order (sorted, deduped). Empty means no dictionary (the default);
    /// ignored for other resource kinds.
    pub text_kinds: Vec<gleaph_graph_kernel::provisioning::dictionary::DictKind>,
    /// Whether a provisioned TEXT canister keeps term positions (`WITH POSITIONS`); ignored
    /// for other resource kinds.
    pub text_positions: gleaph_graph_kernel::provisioning::init_args::TextPositions,
    /// Snowball language of a provisioned TEXT canister (`LANGUAGE <name>`); `Unspecified`
    /// means no stemming. Ignored for other resource kinds.
    pub text_language: gleaph_graph_kernel::provisioning::init_args::TextLanguage,
    /// Whether a provisioned TEXT canister drops its language's stop words
    /// (`WITHOUT STOP WORDS`). Ignored for other resource kinds.
    pub text_stop_words: gleaph_graph_kernel::provisioning::init_args::TextStopWords,
    /// The longest value a provisioned TEXT canister indexes (`MAX DOCUMENT BYTES <n>`).
    /// Ignored for other resource kinds.
    pub text_document_limit: gleaph_graph_kernel::provisioning::init_args::TextDocumentLimit,
}

/// Router ingress response for `provision_graph`: a mirror of `ProvisionAcceptResponse`.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum ProvisionGraphResponse {
    /// Provision admitted the request as new.
    Accepted {
        /// Redacted Provision job summary.
        job_view: gleaph_graph_kernel::provisioning::wire::ProvisionJobSummary,
        /// Number of the request's intent locks Provision currently holds.
        intent_lock_count: u32,
        /// Canister ids created so far, in `requested_resources` order; empty while the deploy is
        /// in flight.
        created_resources: Vec<CreatedResource>,
    },
    /// Provision had already admitted the same request; this reports its current state.
    Replay {
        /// Redacted Provision job summary.
        job_view: gleaph_graph_kernel::provisioning::wire::ProvisionJobSummary,
        /// Number of the request's intent locks Provision currently holds.
        intent_lock_count: u32,
        /// Canister ids created so far, in `requested_resources` order; empty while the deploy is
        /// in flight.
        created_resources: Vec<CreatedResource>,
    },
    /// The request already reached durable `Completed` state on a prior call.
    Completed,
}

#[cfg(test)]
mod outbound_tests {
    use super::*;

    // === ADR 0035 Candid roundtrip tests =================================

    use candid::{Decode, Encode};

    #[test]
    fn test_router_outbound_error_variants_are_candid_representable() {
        for variant in [
            RouterOutboundError::CallFailed("x".to_owned()),
            RouterOutboundError::UnknownDeployment,
            RouterOutboundError::Conflict,
            RouterOutboundError::IngressRejected("x".to_owned()),
            RouterOutboundError::EncodingFailed("x".to_owned()),
        ] {
            let bytes = Encode!(&variant)
                .unwrap_or_else(|e| panic!("encode RouterOutboundError variant {variant:?}: {e}"));
            let decoded: RouterOutboundError = Decode!(&bytes, RouterOutboundError)
                .unwrap_or_else(|e| panic!("decode RouterOutboundError variant {variant:?}: {e}"));
            assert_eq!(decoded, variant);
        }
    }

    #[test]
    fn test_provision_graph_args_roundtrip() {
        let args = ProvisionGraphArgs {
            graph_name: "g".to_owned(),
            requested_resources: vec![],
            authorized_caller: Principal::from_slice(&[0xAB; 29]),
            owner: Principal::from_slice(&[0xAB; 29]),
            admins: BTreeSet::new(),
            text_analyzer_id: 1,
            text_kinds: vec![gleaph_graph_kernel::provisioning::dictionary::DictKind::Japanese],
            text_positions: Default::default(),
            text_language: Default::default(),
            text_stop_words: Default::default(),
            text_document_limit: Default::default(),
        };
        let bytes = Encode!(&args).expect("encode ProvisionGraphArgs");
        let decoded: ProvisionGraphArgs =
            Decode!(&bytes, ProvisionGraphArgs).expect("decode ProvisionGraphArgs");
        assert_eq!(decoded, args);
    }

    #[test]
    fn test_provision_graph_response_roundtrip() {
        use gleaph_graph_kernel::provisioning::wire::ProvisionJobSummary;
        let summary = ProvisionJobSummary {
            request_id: [1u8; 32],
            deployment_id: DeploymentId::new(Principal::from_slice(b"deploy-1")),
            state: "Submitted".to_owned(),
            active_resource_index: 0,
            completed_effect_count: 0,
        };
        let response = ProvisionGraphResponse::Accepted {
            job_view: summary.clone(),
            intent_lock_count: 1,
            created_resources: vec![],
        };
        let bytes = Encode!(&response).expect("encode ProvisionGraphResponse");
        let decoded: ProvisionGraphResponse =
            Decode!(&bytes, ProvisionGraphResponse).expect("decode ProvisionGraphResponse");
        assert_eq!(decoded, response);

        let completed_response = ProvisionGraphResponse::Completed;
        let bytes = Encode!(&completed_response).expect("encode ProvisionGraphResponse Completed");
        let decoded: ProvisionGraphResponse = Decode!(&bytes, ProvisionGraphResponse)
            .expect("decode ProvisionGraphResponse Completed");
        assert_eq!(decoded, completed_response);
    }
}
