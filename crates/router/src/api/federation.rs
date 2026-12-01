//! L3 federation surface (ADR 0056 §5).
//!
//! Client-invisible: the graph/index/vector canisters and operator deep tooling. Shard resolution,
//! catalogs, vector wiring, physical diagnostics, manual rebuild control, and
//! maintenance policy CRUD. Useful-but-unused operator functionality is retained here rather than
//! deleted. `provision_graph` is a documented-internal seam (Slice A) kept only for `adr0035`
//! outbound/ack coverage; it is removed in Slice B.

use candid::Principal;
use ic_cdk::api::msg_caller;
use ic_cdk_macros::{query, update};

use crate::facade::auth;
use crate::facade::store::RouterStore;
use crate::state::RouterError;
use crate::types;

#[query]
fn get_shard(
    logical_graph_name: String,
    shard_id: types::ShardId,
) -> Result<types::ShardRegistryEntry, RouterError> {
    let graph_id =
        RouterStore::new().resolve_graph_id_authorized(&logical_graph_name, msg_caller())?;
    RouterStore::new().resolve_shard(graph_id, shard_id)
}

#[query]
fn get_graph_id(graph_name: String) -> Result<gleaph_graph_kernel::entry::GraphId, RouterError> {
    RouterStore::new().resolve_graph_id_authorized(&graph_name, msg_caller())
}

#[query]
fn get_id_encoding_key(logical_graph_name: String) -> Result<[u8; 16], RouterError> {
    auth::require_cap(&msg_caller(), gleaph_auth::AdminCaps::MANAGE_FEDERATION)?;
    let graph_id = RouterStore::new().resolve_graph_id(&logical_graph_name)?;
    Ok(RouterStore::new()
        .graph_element_id_encoding_key(graph_id)?
        .0)
}

#[query]
fn list_shards(logical_graph_name: String) -> Result<Vec<types::ShardRegistryEntry>, RouterError> {
    let graph_id =
        RouterStore::new().resolve_graph_id_authorized(&logical_graph_name, msg_caller())?;
    RouterStore::new().list_shards_for_graph_id(graph_id)
}

/// Router-sourced snapshot of which properties are indexed for a graph (ADR 0023
/// D1/D3/P2). Graph shards consult this ephemerally per operation — including the
/// async maintenance tick that re-keys postings after compaction — so they never
/// persist derived index state across the upgrade boundary.
#[query]
fn get_indexed_property_catalog(
    logical_graph_name: String,
) -> Result<gleaph_graph_kernel::index::IndexedPropertyCatalog, RouterError> {
    let graph_id =
        RouterStore::new().resolve_graph_id_authorized(&logical_graph_name, msg_caller())?;
    Ok(crate::facade::stable::indexed_catalog::load_indexed_property_catalog(graph_id))
}

#[query]
fn get_indexed_text_catalog(
    logical_graph_name: String,
) -> Result<Vec<gleaph_graph_kernel::index::IndexedTextSpecEntry>, RouterError> {
    let graph_id =
        RouterStore::new().resolve_graph_id_authorized(&logical_graph_name, msg_caller())?;
    Ok(
        crate::facade::stable::text_index_catalog::planning_visible_text_indexes(graph_id)
            .into_iter()
            .map(|def| gleaph_graph_kernel::index::IndexedTextSpecEntry {
                property_id: def.property_id.raw(),
                label_id: def.label_id.raw(),
            })
            .collect(),
    )
}

#[query]
fn lookup_vertex_label_id(
    logical_graph_name: String,
    name: String,
) -> Result<types::VertexLabelId, RouterError> {
    let graph_id =
        RouterStore::new().resolve_graph_id_authorized(&logical_graph_name, msg_caller())?;
    RouterStore::new().lookup_vertex_label_id(graph_id, &name)
}

#[query]
fn lookup_edge_label_id(
    logical_graph_name: String,
    name: String,
) -> Result<types::EdgeLabelId, RouterError> {
    let graph_id =
        RouterStore::new().resolve_graph_id_authorized(&logical_graph_name, msg_caller())?;
    RouterStore::new().lookup_edge_label_id(graph_id, &name)
}

#[query]
fn lookup_property_id(
    logical_graph_name: String,
    name: String,
) -> Result<types::PropertyId, RouterError> {
    let graph_id =
        RouterStore::new().resolve_graph_id_authorized(&logical_graph_name, msg_caller())?;
    RouterStore::new().lookup_property_id(graph_id, &name)
}

#[query]
fn reverse_vertex_label_name(
    logical_graph_name: String,
    label_id: types::VertexLabelId,
) -> Result<String, RouterError> {
    let graph_id =
        RouterStore::new().resolve_graph_id_authorized(&logical_graph_name, msg_caller())?;
    RouterStore::new().reverse_vertex_label_name(graph_id, label_id)
}

#[query]
fn reverse_edge_label_name(
    logical_graph_name: String,
    label_id: types::EdgeLabelId,
) -> Result<String, RouterError> {
    let graph_id =
        RouterStore::new().resolve_graph_id_authorized(&logical_graph_name, msg_caller())?;
    RouterStore::new().reverse_edge_label_name(graph_id, label_id)
}

#[query]
fn reverse_property_name(
    logical_graph_name: String,
    property_id: types::PropertyId,
) -> Result<String, RouterError> {
    let graph_id =
        RouterStore::new().resolve_graph_id_authorized(&logical_graph_name, msg_caller())?;
    RouterStore::new().reverse_property_name(graph_id, property_id)
}

#[update]
fn update_graph_status(
    graph_name: String,
    status: gleaph_gql_ic::graph_registry::GraphStatus,
    version: u64,
) -> Result<(), RouterError> {
    RouterStore::new().admin_update_graph_status(msg_caller(), &graph_name, status, version)
}

#[update]
async fn register_shard(args: types::AdminRegisterShardArgs) -> Result<(), RouterError> {
    RouterStore::new()
        .admin_register_shard(msg_caller(), args)
        .await
}

#[update]
async fn unregister_shard(
    logical_graph_name: String,
    shard_id: types::ShardId,
) -> Result<(), RouterError> {
    RouterStore::new()
        .admin_unregister_shard(msg_caller(), &logical_graph_name, shard_id)
        .await
}

/// Verify router registry denormalization invariants (regions 1–5, 15–16). `Ok(())`
/// means consistent; `Err(Internal(detail))` reports the first divergence. Read-only
/// oracle so registry consistency can be checked on demand, including across upgrades.
#[query]
fn check_registry_invariants() -> Result<(), RouterError> {
    auth::require_cap(&msg_caller(), gleaph_auth::AdminCaps::MANAGE_FEDERATION)?;
    RouterStore::new()
        .check_registry_invariants()
        .map_err(RouterError::Internal)
}

/// Evict expired client-mutation idempotency records in a bounded, paginated pass.
/// Call repeatedly, feeding `next_cursor` back as `start_after`, until `done`.
#[update]
fn sweep_expired_mutation_keys(
    args: types::AdminSweepMutationKeysStepArgs,
) -> Result<types::AdminSweepMutationKeysStepResult, RouterError> {
    RouterStore::new().admin_sweep_expired_client_mutation_keys(
        msg_caller(),
        args.start_after,
        args.max_scan,
    )
}

/// List the mutations whose outcome an operator must resolve, oldest idle first within a bounded page.
///
/// Read-only: it reports the same classification `mutation_status` uses and changes nothing. Page through it with the
/// returned cursor until `done`.
#[query]
fn list_in_doubt_mutations(
    args: types::AdminListInDoubtArgs,
) -> Result<types::AdminListInDoubtResult, RouterError> {
    auth::require_cap(&msg_caller(), gleaph_auth::AdminCaps::MANAGE_FEDERATION)?;
    let store = crate::facade::store::RouterStore::new();
    let view = crate::facade::store::InDoubtView::new(&store, crate::facade::store::ic_time_ns());
    let (found, last_examined, scanned) =
        view.scan(args.start_after.as_ref(), args.max_scan as usize);
    Ok(types::AdminListInDoubtResult {
        unresolved: found
            .into_iter()
            .map(|(key, idle_ns)| types::InDoubtMutationV1 { key, idle_ns })
            .collect(),
        next_cursor: last_examined,
        scanned,
        done: (scanned as usize) < args.max_scan as usize,
    })
}

/// Resolve one in-doubt mutation by recording the operator's verdict.
///
/// This is the only automatic-free path out of an in-doubt state: it writes the decision durably, then the retirement of
/// the Graph evidence proceeds best-effort (a failed retirement leaves the evidence in place rather than losing the fact
/// that a decision was made).
#[update]
async fn resolve_in_doubt_mutation(
    args: types::AdminResolveInDoubtArgs,
) -> Result<types::AdminResolveInDoubtResult, RouterError> {
    auth::require_cap(&msg_caller(), gleaph_auth::AdminCaps::MANAGE_FEDERATION)?;
    let store = crate::facade::store::RouterStore::new();
    let view = crate::facade::store::InDoubtView::new(&store, crate::facade::store::ic_time_ns());
    let key = args.key;
    let mutation_id = view.resolve(&key, crate::facade::store::InDoubtResolution::AbortInDoubt)?;
    // Best-effort evidence release, through the same driver the recovery path uses (wasm-only: it makes an
    // inter-canister call). A failed release leaves the evidence in place; the recorded decision is what matters.
    #[cfg(target_family = "wasm")]
    if let Some(record) = store.router_mutation_record(&key)
        && record.scalar_retirement_pending()
    {
        let _ = crate::gql::retire_scalar_record_for_resolution(&store, &key, &record).await;
    }
    Ok(types::AdminResolveInDoubtResult { mutation_id })
}

/// Operator recovery: clear a stuck `in_progress` claim on a shard's backfill
/// cursor (`MANAGE_FEDERATION`). Use only when no step is in flight for the shard.
#[update]
fn reset_backfill_claim(args: types::AdminResetBackfillClaimArgs) -> Result<(), RouterError> {
    RouterStore::new().admin_reset_backfill_claim(msg_caller(), &args)
}

// --- Vector wiring (ADR 0031 Slice 3/4) ---

/// Assign the single dispatch target of a vector index (ADR 0031 Slice 3; `authorize_index_ddl`).
/// Assignment is immutable after the first successful set; Slice 3 stores the target as
/// inspect-only metadata.
#[update]
fn set_vector_index_target(args: types::SetVectorIndexTargetArgs) -> Result<(), RouterError> {
    use crate::facade::stable::vector_index_catalog::{self, VectorIndexTarget};

    crate::rbac::authorize_index_ddl(&msg_caller())?;
    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id(&args.logical_graph_name)?;
    vector_index_catalog::set_vector_index_target(
        graph_id,
        args.index_id,
        VectorIndexTarget {
            canister: args.target,
        },
    )
}

/// Resolve a vector index's single dispatch target principal (ADR 0031 Slice 3, inspect-only).
#[query]
fn get_vector_index_target(
    logical_graph_name: String,
    index_id: u32,
) -> Result<Principal, RouterError> {
    use crate::facade::stable::vector_index_catalog;

    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id(&logical_graph_name)?;
    vector_index_catalog::vector_index_target_for(graph_id, index_id)
}

/// Report a vector index's activation state and, while fail-closed, the blocking reason
/// (ADR 0031 Slice 3).
#[query]
fn get_vector_index_status(
    logical_graph_name: String,
    index_id: u32,
) -> Result<types::VectorIndexActivationStatus, RouterError> {
    use crate::facade::stable::vector_index_catalog;

    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id(&logical_graph_name)?;
    let def = vector_index_catalog::get_vector_index(graph_id, index_id)
        .ok_or_else(|| RouterError::NotFound(format!("vector index {index_id}")))?;
    let global_enabled =
        crate::facade::stable::vector_activation::vector_dispatch_globally_enabled();
    let dispatch_ready = store.graph_vector_dispatch_ready(graph_id);
    let blocked_reason = match def.lifecycle {
        vector_index_catalog::VectorIndexLifecycle::Active => {
            vector_index_catalog::activation_block_reason(
                def.activation_state,
                global_enabled,
                dispatch_ready,
            )
            .map(|r| r.to_string())
        }
        vector_index_catalog::VectorIndexLifecycle::Dropping => {
            Some("the vector index is being dropped".to_owned())
        }
    };
    Ok(types::VectorIndexActivationStatus {
        index_id,
        activation_state: vector_index_catalog::definition_state_view(&def, dispatch_ready),
        blocked_reason,
    })
}

/// Flip the global vector-dispatch activation flag (ADR 0031 Slice 4; Admin only). `false` keeps
/// production dispatch/backfill fail-closed across all graphs. Reversible.
#[update]
fn set_vector_dispatch_enabled(enabled: bool) -> Result<(), RouterError> {
    crate::rbac::authorize_vector_activation(&msg_caller())?;
    crate::facade::stable::vector_activation::set_vector_dispatch_globally_enabled(enabled);
    Ok(())
}

/// Read the global vector-dispatch activation flag (ADR 0031 Slice 4).
#[query]
fn get_vector_dispatch_enabled() -> bool {
    crate::facade::stable::vector_activation::vector_dispatch_globally_enabled()
}

/// Wire (or retrofit) a derived vector-index target onto an already-registered shard and drive the
/// attach handshake (ADR 0031 Slice 4; Admin only). Idempotent; one vector-index target per graph.
#[update]
async fn attach_vector_shard(
    args: types::AdminAttachVectorIndexShardArgs,
) -> Result<(), RouterError> {
    let caller = msg_caller();
    crate::rbac::authorize_vector_activation(&caller)?;
    RouterStore::new()
        .admin_attach_vector_index_shard(caller, args)
        .await
}

// --- Vector physical diagnostics (ADR 0031 Slice 10, forwarded) ---
//
// All forwards are Admin-only (`authorize_vector_maintenance`) and fail closed unless the target is
// resolved, non-anonymous, and the per-graph dispatch gate is satisfied. Reads are exposed as
// composite queries, mutators/drivers as updates. The vector canister stays router-guarded, so these
// Router surfaces are the only operator entry points.

/// Resolves the vector target for one `(graph, index_id)` with the full fail-closed gate: graph
/// exists, the definition exists and is targeted to a non-anonymous canister, and the per-graph
/// dispatch activation gate is satisfied.
fn resolve_vector_maintenance_target(
    graph_name: &str,
    index_id: u32,
) -> Result<Principal, RouterError> {
    use crate::facade::stable::{vector_activation, vector_index_catalog};
    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id(graph_name)?;
    let def = vector_index_catalog::get_vector_index(graph_id, index_id)
        .ok_or_else(|| RouterError::NotFound(format!("vector index {index_id}")))?;
    let target = def
        .target
        .ok_or_else(|| RouterError::Conflict(format!("vector index {index_id} has no target set")))?
        .canister;
    if target == Principal::anonymous() {
        return Err(RouterError::Conflict(format!(
            "vector index {index_id} target is the anonymous principal"
        )));
    }
    let global_enabled = vector_activation::vector_dispatch_globally_enabled();
    let dispatch_ready = store.graph_vector_dispatch_ready(graph_id);
    if let Some(reason) = vector_index_catalog::activation_block_reason(
        def.activation_state,
        global_enabled,
        dispatch_ready,
    ) {
        return Err(RouterError::VectorDispatchActivationBlocked(reason));
    }
    Ok(target)
}

/// Size and shape of one vector index on the activated vector target.
#[query(composite = true)]
async fn get_vector_index_shape(
    graph_name: String,
    index_id: u32,
) -> Result<gleaph_graph_kernel::vector_index::VectorIndexStatus, RouterError> {
    crate::rbac::authorize_vector_maintenance(&msg_caller())?;
    let target = resolve_vector_maintenance_target(&graph_name, index_id)?;
    crate::vector_sync::vector_index_status(target, index_id)
        .await
        .map_err(RouterError::Internal)
}

/// Runs one maintenance step on the index's vector target now: it splits one oversized
/// partition. The target also does this on its own timer; this drives or observes it.
#[update]
async fn advance_vector_maintenance(
    graph_name: String,
    index_id: u32,
) -> Result<gleaph_graph_kernel::vector_index::VectorMaintenanceProgress, RouterError> {
    crate::rbac::authorize_vector_maintenance(&msg_caller())?;
    let target = resolve_vector_maintenance_target(&graph_name, index_id)?;
    crate::vector_sync::vector_maintenance_step(target)
        .await
        .map_err(RouterError::Internal)
}

/// **Internal seam (ADR 0056 §6 Slice A): not a client API.** Delegates to the shared provisioned
/// graph-admission flow in `provisioning::graph`. `register_graph` is the public graph-creation
/// surface (its provisioned fold calls the same flow); this endpoint is retained only so the
/// `adr0035` outbound/ack E2E coverage keeps running. Admin-only.
#[update]
async fn provision_graph(
    args: types::ProvisionGraphArgs,
) -> Result<types::ProvisionGraphResponse, RouterError> {
    let caller = ic_cdk::api::msg_caller();
    auth::require_cap(&caller, gleaph_auth::AdminCaps::MANAGE_FEDERATION)?;
    crate::provisioning::graph::provision_graph_flow(caller, args).await
}
