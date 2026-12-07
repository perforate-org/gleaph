//! Federated derived vector canister (`gleaph-vector-canister`).
//!
//! The sole owner of embedding bytes (ADR 0064). Every state change goes through the
//! Verus-verified `gleaph-vector-core`; this crate is the Candid surface, authorization and the
//! canister's small metadata (see [`store`]).
//!
//! ## API visibility
//!
//! Admin APIs and reads are Router-only (`guard_router_canister`). Sync updates authorize the
//! caller against the shard catalog: the Router may write any shard, an attached graph shard
//! only its own.

#![expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::fn_params_excessive_bools,
    clippy::indexing_slicing,
    clippy::missing_panics_doc,
    clippy::needless_pass_by_value,
    clippy::unnecessary_wraps,
    unreachable_pub,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![cfg_attr(
    test,
    expect(
        clippy::cast_precision_loss,
        clippy::too_many_lines,
        clippy::unwrap_used,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

pub mod init;
pub mod state;
pub mod store;

mod guards;

pub use init::VectorCanisterInitArgs;
pub use state::VectorCanisterError;

use crate::guards::guard_router_canister;
use candid::{Encode, Principal};
use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::federation::{ShardDetachCursor, ShardDetachStepResult, ShardId};
use gleaph_graph_kernel::vector_index::{
    VectorEmbeddingSyncOp, VectorIndexRetireCursor, VectorIndexRetireStep, VectorIndexStatus,
    VectorLateRequest, VectorLateResult, VectorMaintenanceProgress, VectorSearchRequest,
    VectorSearchResult, VectorSubject, VectorSyncBatchOutcome, VectorSyncBatchUnavailable,
};
use ic_cdk::api::msg_caller;
use ic_cdk_macros::{init, post_upgrade, query, update};

#[cfg(feature = "pocket-ic-e2e")]
use std::cell::Cell;

#[cfg(feature = "pocket-ic-e2e")]
thread_local! {
    static E2E_FRONTIER_RECEIPT: Cell<(u64, Option<(u32, u64)>)> = const { Cell::new((0, None)) };
}

#[init]
fn init(args: VectorCanisterInitArgs) {
    if args.router_canister == Principal::anonymous() {
        ic_cdk::trap(VectorCanisterError::AnonymousRouter.to_string());
    }
    store::init(args.router_canister);
}

#[post_upgrade]
fn post_upgrade() {
    store::post_upgrade();
}

/// Test-only seam: the typed batch endpoint reports the store unavailable from now on, without
/// touching stable memory. Heap only, so an upgrade clears it.
#[cfg(feature = "pocket-ic-e2e")]
#[update(guard = "guard_router_canister")]
fn e2e_unbind_definition_store() -> Result<(), String> {
    store::set_unavailable_for_test();
    Ok(())
}

#[update(guard = "guard_router_canister")]
fn admin_attach_shard_canister(
    graph_id: GraphId,
    shard_id: ShardId,
    shard_canister_principal: Principal,
) -> Result<(), String> {
    store::attach_shard(msg_caller(), graph_id, shard_id, shard_canister_principal)
        .map_err(|e| e.to_string())
}

/// One bounded step of detaching a shard: drops its authorization, then purges its subjects.
#[update(guard = "guard_router_canister")]
fn admin_detach_shard_canister(
    shard_id: ShardId,
    resume: Option<ShardDetachCursor>,
) -> Result<ShardDetachStepResult, String> {
    store::detach_shard_step(msg_caller(), shard_id, resume).map_err(|e| e.to_string())
}

/// One bounded step of an index's retirement (ADR 0138); the Router repeats
/// until `next` is `None`. A retired index never comes back.
#[update(guard = "guard_router_canister")]
fn admin_retire_vector_index(
    index_id: u32,
    resume: Option<VectorIndexRetireCursor>,
) -> Result<VectorIndexRetireStep, String> {
    store::retire_index_step(msg_caller(), index_id, resume).map_err(|e| e.to_string())
}

/// Records the Router's contiguous frontier for one attached shard and runs one bounded
/// collection step of deleted clocks.
#[update(guard = "guard_router_canister")]
fn admin_advance_router_frontier(shard_id: ShardId, frontier: u64) -> Result<(), String> {
    let result =
        store::advance_router_frontier(msg_caller(), shard_id, frontier).map_err(|e| e.to_string());
    #[cfg(feature = "pocket-ic-e2e")]
    if result.is_ok() {
        E2E_FRONTIER_RECEIPT.with(|state| {
            let (count, _) = state.get();
            state.set((count + 1, Some((shard_id.raw(), frontier))));
        });
    }
    result
}

/// Test-only receipt of successful frontier calls (heap only).
#[cfg(feature = "pocket-ic-e2e")]
#[query(guard = "guard_router_canister")]
fn e2e_frontier_receipt_probe() -> (u64, Option<(u32, u64)>) {
    E2E_FRONTIER_RECEIPT.with(Cell::get)
}

/// Test-only probe of one vertex subject's watermarks and clock.
#[cfg(feature = "pocket-ic-e2e")]
#[query(guard = "guard_router_canister")]
fn e2e_frontier_probe(
    index_id: u32,
    shard_id: ShardId,
    vertex_id: u32,
) -> Result<(u64, u64, Option<(u64, bool)>), String> {
    Ok(store::frontier_probe(index_id, shard_id, vertex_id))
}

#[update]
fn vector_upsert(op: VectorEmbeddingSyncOp) -> Result<(), VectorCanisterError> {
    store::sync_one(msg_caller(), &op, false)
}

#[update]
fn vector_remove(op: VectorEmbeddingSyncOp) -> Result<(), VectorCanisterError> {
    store::sync_one(msg_caller(), &op, true)
}

#[update]
fn vector_sync_batch_outcome(
    operations: Vec<VectorEmbeddingSyncOp>,
) -> Result<VectorSyncBatchOutcome, VectorSyncBatchUnavailable> {
    let request_bytes =
        Encode!(&(&operations,)).expect("vector_sync_batch_outcome request encoding");
    if request_bytes.len() > gleaph_message_sizing::MAX_SAFE_INTER_CANISTER_REQUEST_PAYLOAD_BYTES {
        ic_cdk::trap("vector_sync_batch_outcome request exceeds the safe payload limit");
    }
    store::sync_batch(msg_caller(), &operations, ic_cdk::api::instruction_counter)
}

/// Splits one oversized partition now. A timer does the same on its own while any partition is
/// oversized; this lets an operator drive or observe it.
#[update(guard = "guard_router_canister")]
fn admin_vector_maintenance_step() -> Result<VectorMaintenanceProgress, String> {
    store::maintenance_step(msg_caller()).map_err(|e| e.to_string())
}

/// Size and shape of one index.
#[query(guard = "guard_router_canister")]
fn admin_vector_index_status(index_id: u32) -> Result<VectorIndexStatus, String> {
    store::index_status(msg_caller(), index_id).map_err(|e| e.to_string())
}

/// The contract version this canister speaks; the Router checks it before attaching a shard.
#[query]
fn wire_version() -> u32 {
    gleaph_graph_kernel::vector_index::VECTOR_WIRE_VERSION
}

/// Top-k search: the nearest partitions' rows scored exactly, or exactly the given candidates.
/// Router-guarded: the Router is the activation-gated public surface.
#[query(guard = "guard_router_canister")]
fn vector_search(req: VectorSearchRequest) -> Result<VectorSearchResult, VectorCanisterError> {
    store::search(&req)
}

/// The token vectors `RERANK` scores: each subject's passages nearest to the query.
#[query(guard = "guard_router_canister")]
fn vector_late_tails(req: VectorLateRequest) -> Result<VectorLateResult, VectorCanisterError> {
    store::late_tails(&req)
}

/// One live subject's vector as little-endian `f32` bytes, for `SEARCH ... FOR $anchor.embedding`.
#[query(guard = "guard_router_canister")]
fn vector_embedding(
    index_id: u32,
    subject: VectorSubject,
) -> Result<Option<Vec<u8>>, VectorCanisterError> {
    Ok(store::embedding(index_id, subject))
}

/// The Candid service, kept in a private module so the `get_candid_pointer` export the macro
/// writes (`#[no_mangle]`, so still exported from the wasm) is not part of this crate's API.
mod candid_export {
    use super::{
        GraphId, Principal, ShardDetachCursor, ShardDetachStepResult, ShardId, VectorCanisterError,
        VectorCanisterInitArgs, VectorEmbeddingSyncOp, VectorIndexRetireCursor,
        VectorIndexRetireStep, VectorIndexStatus, VectorLateRequest, VectorLateResult,
        VectorMaintenanceProgress, VectorSearchRequest, VectorSearchResult, VectorSubject,
        VectorSyncBatchOutcome, VectorSyncBatchUnavailable,
    };

    ic_cdk::export_candid!();

    /// This canister's Candid service description.
    #[cfg(all(test, not(feature = "pocket-ic-e2e")))]
    pub(super) fn service() -> String {
        __export_service()
    }
}

// The e2e build adds test seams to the interface; the committed file is the production one.
#[cfg(all(test, not(feature = "pocket-ic-e2e")))]
mod candid_interface {
    /// The committed `vector.did` is the generated interface; a contract change shows up as a
    /// diff here. Regenerate with `UPDATE_VECTOR_DID=1 cargo test -p gleaph-vector-canister`.
    #[test]
    fn committed_did_matches_the_service() {
        let generated = super::candid_export::service();
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/vector.did");
        if std::env::var_os("UPDATE_VECTOR_DID").is_some() {
            std::fs::write(path, &generated).expect("write vector.did");
        }
        let committed = std::fs::read_to_string(path).expect("read vector.did");
        assert_eq!(
            committed, generated,
            "vector.did is stale: the Candid interface changed. If intended, regenerate it and \
             decide whether VECTOR_WIRE_VERSION must change"
        );
    }
}
