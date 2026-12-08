//! Provision canister ingress handler foundation (ADR 0035).
//!
//! These are plain `pub(crate)` functions with explicit caller injection so unit tests can
//! drive every authorization and idempotency branch. Callable canister endpoints
//! (`#[init]`/`#[query]`/`#[update]` annotations) remain a follow-up slice.

#![deny(clippy::wildcard_enum_match_arm, clippy::let_underscore_must_use)]

use candid::{Decode, Encode, Principal};
use gleaph_graph_kernel::provisioning::dictionary::{
    CompressedDictFinalize, CompressedDictUpload, DictKind, DictState, DictStatus,
    MAX_DICT_COMPRESSED_CHUNK_BYTES, dict_required,
};
use gleaph_graph_kernel::provisioning::init_args::TextCanisterInitArgs;
use sha2::Digest;
use std::collections::{BTreeSet, HashSet};

use gleaph_graph_kernel::provisioning::DeploymentId;
use gleaph_graph_kernel::provisioning::wire::{AdmissionQuote, AdmissionQuoteError};

use crate::stable::artifact::ProvisionArtifactStore;
use crate::stable::bootstrap_auth::ProvisionBootstrapAuthStore;
use crate::stable::release::ProvisionReleaseStore;
use crate::stable::store::{
    DeploymentGrantStore, ProvisionJobStore, WithdrawalReservation, WithdrawalStoreError,
};
use crate::types::{
    AdmissionCharge, ArtifactAuditAction, ArtifactAuditEntry, ArtifactAuditOutcome,
    BillingGrantKey, BillingGrantView, ControllerMode, DeploymentOwnerUpdateError,
    DeploymentQueryError, DeploymentRecord, EmbeddingModelRetireArgs, GrantCreditArgs,
    GrantCreditError, GrantCreditResult, InitializeDeploymentArgs, InitializeDeploymentError,
    InstallError, ReleaseInstallArgs, ReleaseInstallMode, ReleaseInstallResult, ReverseCreditArgs,
    ReverseCreditError, ReverseCreditResult, SelfCustodyTransferError, ServiceConfig,
    ServiceConfigUpdateError, ServiceLedger, TakeOwnershipError, WithdrawArgs, WithdrawError,
    WithdrawResult, WithdrawalKey, WithdrawalRecord,
};
use crate::types::{
    ArtifactChunk, ArtifactChunkKey, ArtifactError, ArtifactId, ArtifactMetadata,
    ArtifactPublishMetadataArgs, ArtifactUpload, ArtifactUploadChunkArgs, ArtifactUploadState,
    BootstrapAuthAction, BootstrapAuthEntry, CanisterKind, CreatedResource, DeploymentJobSummary,
    DeploymentTermination, DeploymentTerminationError, DeploymentTerminationState,
    DictCatalogAuditAction, DictCatalogAuditEntry, DictCatalogEntry, DictCatalogError,
    DictCatalogFinalizeArgs, DictCatalogKey, DictCatalogState, DictCatalogStatus,
    DictCatalogUploadChunkArgs, DictChunk, DictChunkKey, FailedCanisterRepair, JobState,
    LogicalResource, MAX_ARTIFACT_BYTES, MAX_ARTIFACT_CHUNKS, MAX_ARTIFACT_SEMANTIC_VERSION_LEN,
    MAX_DICT_CATALOG_COMPRESSED_BYTES, MAX_DICT_CATALOG_ID_LEN, ProvisionAdminError,
    ProvisionJobRecord, ProvisionJobRequestKey, ProvisionRequest, ProvisionResult,
    ProvisionResultOutcome, ReleaseActivateArgs, ReleaseActivateResult, ReleaseError, ReleaseId,
    ReleaseManifest, ReleasePublishArgs, ResourceDeletionError, ResourceDeletionRequest,
    ResourceDeletionResponse, ResourceDeletionState, ResourceJobEntry, RouterRegistrationAck,
    RouterRegistrationAckResponse, UpsertDeploymentGrantArgs, sha256, state_name,
};

mod embedding_model;
pub mod handlers;
pub mod init;

/// What one artifact/release audit row records, apart from who wrote it and when.
///
/// Six of these were positional arguments of [`append_artifact_audit`]: `artifact_id`, `release_id` and `target_canister` are all
/// `Option`s of different types, and `action` and `outcome` are both audit enums - so a call site could pair the wrong ones and the
/// row would still be written.
pub(super) struct ArtifactAuditRow {
    pub(super) action: ArtifactAuditAction,
    pub(super) artifact_id: Option<ArtifactId>,
    pub(super) release_id: Option<ReleaseId>,
    pub(super) target_canister: Option<Principal>,
    pub(super) outcome: ArtifactAuditOutcome,
    pub(super) reason: Option<String>,
}

/// Append one artifact/release audit row to `PROVISION_ARTIFACT_AUDIT_LOG` (`MemoryId` 11).
fn append_artifact_audit(caller: Principal, row: ArtifactAuditRow, timestamp_ns: u64) {
    let ArtifactAuditRow {
        action,
        artifact_id,
        release_id,
        target_canister,
        outcome,
        reason,
    } = row;
    let entry = ArtifactAuditEntry {
        caller,
        action,
        artifact_id,
        release_id,
        deployment_id: None,
        target_canister,
        timestamp_ns,
        outcome,
        reason,
    };
    ProvisionArtifactStore::new().append_audit_entry(entry);
}

// Re-export the shared Candid wire surface from the neutral graph-kernel crate.
// These types are single-sourced in `gleaph_graph_kernel::provisioning::wire` so the
// Router canister can decode provisioning responses without depending on this crate.
pub use gleaph_graph_kernel::provisioning::wire::{
    ProvisionAcceptResponse, ProvisionIngressError, ProvisionIngressResult, ProvisionJobSummary,
    RouterRegistrationAckResult,
};

/// Why the job read behind `query_job` was refused. The wire endpoint maps every case
/// to `None`, so callers never see which one it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProvisionQueryError {
    /// The caller holds no deployment grant and is not governance, or holds an
    /// `OwnDeployment` grant for another deployment.
    NotAuthorized,
    /// No job is recorded for this request id and deployment, including when the deployment
    /// itself is unknown.
    NotFound,
}

// === Wire views ==============================================================

pub use gleaph_provision_api::{ProvisionJobView, ResourceJobView};

// === Helpers =================================================================

/// Read the durable governance authority principal, if seeded.
pub(crate) fn authority_governance() -> Option<Principal> {
    ProvisionBootstrapAuthStore::new()
        .get_authority()
        .map(|record| record.governance_principal)
}

/// Current price for a paid admission. The caller attaches this total; the accept path recomputes
/// from the then-current config, so a concurrent config change can require a retry.
pub(crate) fn quote_admission(resource_count: u32) -> Result<AdmissionQuote, AdmissionQuoteError> {
    let store = ProvisionJobStore::new();
    let config = store.service_config();
    // Free admission mode does not ask the provider for cycles. Returning a non-zero total here
    // made Account attach cycles that were credited to the deployment without ever being charged.
    if !config.require_prepaid_admission {
        return Ok(AdmissionQuote {
            resource_count,
            cost: 0,
            fee: 0,
            reserve: 0,
            total: 0,
            service_config_version: config.version,
        });
    }
    let cost = usize::try_from(resource_count)
        .ok()
        .and_then(|count| u128::try_from(count).ok())
        .and_then(|count| initial_canister_cycles().checked_mul(count))
        .ok_or(AdmissionQuoteError::ArithmeticOverflow)?;
    let charge = config
        .admission_charge(cost)
        .map_err(|_| AdmissionQuoteError::ArithmeticOverflow)?;
    let total = charge
        .total()
        .map_err(|_| AdmissionQuoteError::ArithmeticOverflow)?;
    Ok(AdmissionQuote {
        resource_count,
        cost: charge.cost,
        fee: charge.fee,
        reserve: charge.reserve,
        total,
        service_config_version: config.version,
    })
}

fn admission_cost(resource_count: usize) -> Result<u128, ProvisionIngressError> {
    let count = u128::try_from(resource_count).map_err(|_| ProvisionIngressError::InvalidState)?;
    initial_canister_cycles()
        .checked_mul(count)
        .ok_or(ProvisionIngressError::InvalidState)
}

/// Remove a credited deposit and restore a reserved admission after an insert failure. Called only
/// before any resource mutation, so the operation is a pure ledger rollback.
fn rollback_admission_credit(
    store: &ProvisionJobStore,
    deployment_id: DeploymentId,
    attached_cycles: u128,
    admission_charge: AdmissionCharge,
    reserved: bool,
) {
    if reserved {
        store
            .release_reservation(deployment_id, admission_charge)
            .ok();
    }
    if attached_cycles > 0 {
        store.debit_deployment(deployment_id, attached_cycles).ok();
    }
}

/// Return an admission reserve only when the job created no canister. A created canister consumed
/// its initial balance even if install or cleanup later failed, so it is not refunded here.
fn refund_admission_if_no_canister(
    store: &ProvisionJobStore,
    req: &ProvisionRequest,
    admission_charge: AdmissionCharge,
    reserved: bool,
) {
    if !reserved {
        return;
    }
    let Some(record) = store.get_by_request(&req.request_id, req.deployment_id) else {
        return;
    };
    if record
        .resources
        .iter()
        .all(|resource| resource.canister_id.is_none())
    {
        let key = ProvisionJobRequestKey::new(&req.request_id, req.deployment_id);
        store.refund_admission(&key, admission_charge).ok();
    }
}

/// A new key or a retry after a failed/cleanup job performs work and must reserve an admission.
/// A live or completed job is a replay; it must not require a fresh balance.
fn needs_admission_charge(record: Option<&ProvisionJobRecord>) -> bool {
    match record.map(|record| &record.current_state) {
        None => true,
        Some(JobState::Failed { .. } | JobState::CleanupPending { .. }) => true,
        Some(
            JobState::Submitted
            | JobState::Reserved
            | JobState::CreatePending
            | JobState::CanisterCreated
            | JobState::InstallPending
            | JobState::Installed
            | JobState::RouterRegistrationPending
            | JobState::Completed,
        ) => false,
    }
}

pub(crate) fn build_record_from_request(
    req: ProvisionRequest,
    now_ns: u64,
    service_config_version: u32,
) -> ProvisionJobRecord {
    let immutable_request_digest =
        sha256(&Encode!(&req).expect("encode immutable ProvisionRequest comparison envelope"));
    ProvisionJobRecord {
        request_id: req.request_id,
        deployment_id: req.deployment_id,
        intent_key: req.intent_key,
        reserved_graph_id: req.reserved_graph_id,
        graph_name: req.graph_name,
        authorized_caller: req.authorized_caller,
        release_id: None,
        service_config_version,
        admission_charge: AdmissionCharge::default(),
        admission_refunded: false,
        immutable_request_digest,
        resources: req
            .requested_resources
            .into_iter()
            .map(|r| ResourceJobEntry {
                logical_resource: r.logical_resource,
                canister_id: None,
                artifact_hash: None,
            })
            .collect(),
        current_state: JobState::Submitted,
        active_resource_index: 0,
        completed_effect_count: 0,
        created_at_ns: now_ns,
        last_transition_ns: now_ns,
    }
}

/// Map a canonical `ProvisionJobRecord` to the terminal `ProvisionResult` envelope.
///
/// `ProvisionResult` is reserved for terminal outcomes only. A non-terminal state is
/// not a valid input to this mapper; it returns `Err(InvalidState)` so callers cannot
/// accidentally forge a terminal result for a job that is still in progress.
#[cfg_attr(not(test), expect(dead_code, reason = "only tests call it"))]
pub(crate) fn record_to_result(
    record: &ProvisionJobRecord,
) -> Result<ProvisionResult, ProvisionIngressError> {
    match &record.current_state {
        JobState::Completed => {
            let created_resources: Result<Vec<CreatedResource>, ProvisionIngressError> = record
                .resources
                .iter()
                .map(|r| {
                    let canister_id = r
                        .canister_id
                        .ok_or(ProvisionIngressError::ResultMappingError)?;
                    let artifact_hash = r
                        .artifact_hash
                        .ok_or(ProvisionIngressError::ResultMappingError)?;
                    Ok(CreatedResource {
                        logical_resource: r.logical_resource,
                        canister_id,
                        artifact_hash,
                    })
                })
                .collect();
            Ok(ProvisionResult {
                request_id: record.request_id,
                release_id: record.release_id.clone(),
                created_resources: created_resources?,
                terminal_outcome: ProvisionResultOutcome::Installed,
            })
        }
        JobState::Failed { reason } => Ok(ProvisionResult {
            request_id: record.request_id,
            release_id: record.release_id.clone(),
            created_resources: vec![],
            terminal_outcome: ProvisionResultOutcome::Failed {
                reason: reason.clone(),
            },
        }),
        JobState::Submitted
        | JobState::Reserved
        | JobState::CreatePending
        | JobState::CanisterCreated
        | JobState::InstallPending
        | JobState::Installed
        | JobState::RouterRegistrationPending
        | JobState::CleanupPending { .. } => Err(ProvisionIngressError::InvalidState),
    }
}

pub(crate) fn build_job_summary(record: &ProvisionJobRecord) -> ProvisionJobSummary {
    ProvisionJobSummary {
        request_id: record.request_id,
        deployment_id: record.deployment_id,
        state: state_name(&record.current_state).to_owned(),
        active_resource_index: record.active_resource_index as u32,
        completed_effect_count: record.completed_effect_count,
    }
}

fn build_job_view(record: &ProvisionJobRecord, caller: Principal) -> ProvisionJobView {
    ProvisionJobView {
        request_id: record.request_id,
        deployment_id: record.deployment_id,
        reserved_graph_id: record.reserved_graph_id,
        graph_name: record.graph_name.clone(),
        state_name: state_name(&record.current_state).to_owned(),
        active_resource_index: record.active_resource_index as u32,
        completed_effect_count: record.completed_effect_count,
        resources: record
            .resources
            .iter()
            .map(|r| ResourceJobView {
                logical_resource: r.logical_resource,
                canister_id: r.canister_id,
                artifact_hash: r.artifact_hash,
            })
            .collect(),
        // This is "is the caller the deployment's end user", not "does the record have one".
        // Grant holders and the governance authority may read a job they do not own.
        is_authorized_caller: record.authorized_caller == caller,
    }
}

// === Handlers ================================================================

/// Governance-only update of the versioned service policy. The version must increase so a job's
/// recorded `service_config_version` can never be silently re-interpreted.
pub(crate) fn set_service_config_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    config: ServiceConfig,
) -> Result<ServiceConfig, ServiceConfigUpdateError> {
    if authority_governance() != Some(caller) {
        return Err(ServiceConfigUpdateError::Unauthorized);
    }
    let current = store.service_config();
    if config.version <= current.version {
        return Err(ServiceConfigUpdateError::StaleVersion);
    }
    store
        .set_service_config(config)
        .map_err(|_| ServiceConfigUpdateError::InvalidConfig)?;
    Ok(store.service_config())
}

/// Grant fiat-backed credit from the configured billing authority. The key is the authority plus
/// the external payment id; the store makes exact replays idempotent and rejects key reuse.
pub(crate) fn grant_credit_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    args: GrantCreditArgs,
    now_ns: u64,
) -> Result<GrantCreditResult, GrantCreditError> {
    let authority = store
        .service_config()
        .billing_authority
        .ok_or(GrantCreditError::BillingAuthorityNotConfigured)?;
    if caller != authority {
        return Err(GrantCreditError::Unauthorized);
    }
    store.grant_credit(
        BillingGrantKey {
            authority,
            idempotency_key: args.idempotency_key,
        },
        args.deployment_id,
        args.amount,
        now_ns,
    )
}

pub(crate) fn reverse_credit_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    args: ReverseCreditArgs,
    now_ns: u64,
) -> Result<ReverseCreditResult, ReverseCreditError> {
    let authority = store
        .service_config()
        .billing_authority
        .ok_or(ReverseCreditError::BillingAuthorityNotConfigured)?;
    if caller != authority {
        return Err(ReverseCreditError::Unauthorized);
    }
    if args.grant_authority == Principal::anonymous() {
        return Err(ReverseCreditError::AnonymousGrantAuthority);
    }
    store.reverse_grant(
        &BillingGrantKey {
            authority: args.grant_authority,
            idempotency_key: args.idempotency_key,
        },
        now_ns,
    )
}

/// Read one deployment record. The deployment owner, its operator, the current billing
/// authority (for credit reconciliation), and governance may read it.
pub(crate) fn deployment_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_id: DeploymentId,
) -> Result<DeploymentRecord, DeploymentQueryError> {
    let record = store
        .deployment_record(deployment_id)
        .ok_or(DeploymentQueryError::UnknownDeployment)?;
    let config = store.service_config();
    let allowed = caller == record.owner
        || record.operator == Some(caller)
        || config.billing_authority == Some(caller)
        || authority_governance() == Some(caller);
    if !allowed {
        return Err(DeploymentQueryError::Unauthorized);
    }
    Ok(record)
}

/// Recorded canisters for one deployment, using the same read authority as
/// [`deployment_with_caller`]. Failed jobs are excluded by the store.
pub(crate) fn deployment_canisters_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_id: DeploymentId,
) -> Result<Vec<crate::types::DeploymentCanister>, DeploymentQueryError> {
    deployment_with_caller(caller, store, deployment_id)?;
    Ok(store.deployment_canister_records(deployment_id))
}

/// Repair failed-job canisters for one deployment. Operator or governance only. Re-scans the
/// deployment before each delete so a canister that became active again is skipped.
pub(crate) async fn repair_failed_deployment_canisters_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_id: DeploymentId,
) -> Result<Vec<FailedCanisterRepair>, DeploymentQueryError> {
    let operator = store
        .service_config()
        .operator
        .ok_or(DeploymentQueryError::Unauthorized)?;
    if caller != operator && authority_governance() != Some(caller) {
        return Err(DeploymentQueryError::Unauthorized);
    }
    if store.deployment_record(deployment_id).is_none() {
        return Err(DeploymentQueryError::UnknownDeployment);
    }
    let mut outcomes = Vec::new();
    for recorded in store.deployment_canister_records(deployment_id) {
        if recorded.active {
            continue;
        }
        // A job may have advanced (or a retry may have reused the canister) since the snapshot.
        if store
            .deployment_canister_records(deployment_id)
            .iter()
            .any(|current| current.canister == recorded.canister && current.active)
        {
            outcomes.push(FailedCanisterRepair::SkippedActive);
            continue;
        }
        match delete_canister_call(recorded.canister).await {
            Ok(()) => outcomes.push(FailedCanisterRepair::Deleted),
            Err(reason) => outcomes.push(FailedCanisterRepair::Failed { reason }),
        }
    }
    Ok(outcomes)
}

/// All jobs for one deployment, using the same read authority as [`deployment_with_caller`].
pub(crate) fn deployment_jobs_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_id: DeploymentId,
) -> Result<Vec<DeploymentJobSummary>, DeploymentQueryError> {
    deployment_with_caller(caller, store, deployment_id)?;
    Ok(store
        .jobs_for_deployment(deployment_id)
        .iter()
        .map(|record| DeploymentJobSummary {
            request_id: record.request_id,
            state_name: state_name(&record.current_state).to_owned(),
            active_resource_index: record.active_resource_index as u32,
            completed_effect_count: record.completed_effect_count,
            resource_count: record.resources.len() as u32,
            graph_name: record.graph_name.clone(),
            reserved_graph_id: record
                .reserved_graph_id
                .map(gleaph_graph_kernel::entry::GraphId::raw),
            created_at_ns: record.created_at_ns,
            last_transition_ns: record.last_transition_ns,
        })
        .collect())
}

/// All billing grants recorded for one deployment, using the deployment read authority.
pub(crate) fn billing_grants_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_id: DeploymentId,
) -> Result<Vec<BillingGrantView>, DeploymentQueryError> {
    deployment_with_caller(caller, store, deployment_id)?;
    Ok(store
        .billing_grants_for_deployment(deployment_id)
        .into_iter()
        .map(|(key, record)| billing_grant_view(&key, &record))
        .collect())
}

/// One billing grant by its authority/key. Only the configured billing authority (or governance)
/// may read it, and a non-governance caller cannot ask for another authority's key.
pub(crate) fn billing_grant_status_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    authority: Principal,
    idempotency_key: [u8; 32],
) -> Result<Option<BillingGrantView>, DeploymentQueryError> {
    let configured = store.service_config().billing_authority;
    let governance = authority_governance() == Some(caller);
    if !governance && (configured != Some(caller) || authority != caller) {
        return Err(DeploymentQueryError::Unauthorized);
    }
    let key = BillingGrantKey {
        authority,
        idempotency_key,
    };
    Ok(store
        .billing_grant(&key)
        .map(|record| billing_grant_view(&key, &record)))
}

fn billing_grant_view(
    key: &BillingGrantKey,
    record: &crate::types::BillingGrantRecord,
) -> BillingGrantView {
    BillingGrantView {
        authority: key.authority,
        idempotency_key: key.idempotency_key,
        deployment_id: record.deployment_id,
        amount: record.amount,
        credited_at_ns: record.credited_at_ns,
        reversed_at_ns: record.reversed_at_ns,
    }
}

/// One job detail, using the deployment read authority (owner/operator/billing/governance).
pub(crate) fn deployment_job_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_id: DeploymentId,
    request_id: [u8; 32],
) -> Result<Option<ProvisionJobView>, DeploymentQueryError> {
    deployment_with_caller(caller, store, deployment_id)?;
    Ok(store
        .get_by_request(&request_id, deployment_id)
        .map(|record| build_job_view(&record, caller)))
}

/// Request a reversible suspension: persist the intent, stop every active recorded canister, and
/// leave the deployment suspended. A failed stop keeps the remaining list for a retry.
pub(crate) async fn request_deployment_termination_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_id: DeploymentId,
    reason: String,
    now_ns: u64,
) -> Result<DeploymentTermination, DeploymentTerminationError> {
    let record = store
        .deployment_record(deployment_id)
        .ok_or(DeploymentTerminationError::UnknownDeployment)?;
    let operator = store.service_config().operator;
    let allowed = caller == record.owner
        || operator == Some(caller)
        || authority_governance() == Some(caller);
    if !allowed {
        return Err(DeploymentTerminationError::Unauthorized);
    }
    if let Some(existing) = store.deployment_termination(deployment_id) {
        if matches!(
            existing.state,
            DeploymentTerminationState::Suspended
                | DeploymentTerminationState::SuspensionPending
                | DeploymentTerminationState::GraceExpired
        ) {
            return Err(DeploymentTerminationError::AlreadySuspended);
        }
        if matches!(existing.state, DeploymentTerminationState::Deleted) {
            return Err(DeploymentTerminationError::AlreadyDeleted);
        }
    }
    if store.jobs_for_deployment(deployment_id).iter().any(|job| {
        !matches!(
            job.current_state,
            JobState::Completed | JobState::Failed { .. }
        )
    }) {
        return Err(DeploymentTerminationError::ActiveJob);
    }
    let canisters: Vec<Principal> = store
        .deployment_canister_records(deployment_id)
        .into_iter()
        .filter(|record| record.active)
        .map(|record| record.canister)
        .collect();
    let mut pending = canisters.clone();
    let mut termination = DeploymentTermination {
        deployment_id,
        initiator: caller,
        reason,
        state: DeploymentTerminationState::SuspensionPending,
        requested_at_ns: now_ns,
        grace_until_ns: now_ns.saturating_add(30 * 24 * 60 * 60 * 1_000_000_000),
        cancelled_at_ns: None,
        deleted_at_ns: None,
        grace_expired_at_ns: None,
        canisters: canisters.clone(),
        pending_canisters: pending.clone(),
    };
    store.put_deployment_termination(termination.clone());
    while let Some(canister) = pending.first().copied() {
        if let Err(_reason) = stop_canister_call(canister).await {
            termination.pending_canisters = pending;
            store.put_deployment_termination(termination);
            return Err(DeploymentTerminationError::ManagementCallFailed {
                canisters: vec![canister],
            });
        }
        pending.remove(0);
        termination.pending_canisters.clone_from(&pending);
        store.put_deployment_termination(termination.clone());
    }
    termination.state = DeploymentTerminationState::Suspended;
    store.put_deployment_termination(termination.clone());
    let _ = reason;
    Ok(termination)
}

/// Cancel a suspension by starting every recorded canister again.
pub(crate) async fn cancel_deployment_termination_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_id: DeploymentId,
    now_ns: u64,
) -> Result<DeploymentTermination, DeploymentTerminationError> {
    let record = store
        .deployment_record(deployment_id)
        .ok_or(DeploymentTerminationError::UnknownDeployment)?;
    let operator = store.service_config().operator;
    let allowed = caller == record.owner
        || operator == Some(caller)
        || authority_governance() == Some(caller);
    if !allowed {
        return Err(DeploymentTerminationError::Unauthorized);
    }
    let mut termination = store
        .deployment_termination(deployment_id)
        .ok_or(DeploymentTerminationError::NotSuspended)?;
    if !matches!(
        termination.state,
        DeploymentTerminationState::Suspended
            | DeploymentTerminationState::SuspensionPending
            | DeploymentTerminationState::GraceExpired
    ) {
        return Err(DeploymentTerminationError::NotSuspended);
    }
    let mut failed = Vec::new();
    for canister in &termination.canisters {
        if start_canister_call(*canister).await.is_err() {
            failed.push(*canister);
        }
    }
    if !failed.is_empty() {
        return Err(DeploymentTerminationError::ManagementCallFailed { canisters: failed });
    }
    termination.state = DeploymentTerminationState::Cancelled;
    termination.cancelled_at_ns = Some(now_ns);
    termination.pending_canisters.clear();
    store.put_deployment_termination(termination.clone());
    Ok(termination)
}

/// Delete every recorded canister after the grace period and a zero-credit settlement.
/// This is the irreversible phase: the caller must repeat the deployment principal and the
/// owner/governance authority is required.
pub(crate) async fn delete_deployment_canisters_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_id: DeploymentId,
    confirmation: String,
    force: bool,
    now_ns: u64,
) -> Result<DeploymentTermination, DeploymentTerminationError> {
    let deployment = store
        .deployment_record(deployment_id)
        .ok_or(DeploymentTerminationError::UnknownDeployment)?;
    let mut termination = store
        .deployment_termination(deployment_id)
        .ok_or(DeploymentTerminationError::NotSuspended)?;
    if matches!(termination.state, DeploymentTerminationState::Deleted) {
        return Err(DeploymentTerminationError::AlreadyDeleted);
    }
    if !matches!(
        termination.state,
        DeploymentTerminationState::Suspended
            | DeploymentTerminationState::GraceExpired
            | DeploymentTerminationState::Deleting
    ) {
        return Err(DeploymentTerminationError::NotSuspended);
    }
    let governance = authority_governance() == Some(caller);
    if caller != deployment.owner && !governance {
        return Err(DeploymentTerminationError::Unauthorized);
    }
    if confirmation != deployment_id.to_string() {
        return Err(DeploymentTerminationError::ConfirmationMismatch);
    }
    if !force && now_ns < termination.grace_until_ns {
        return Err(DeploymentTerminationError::GraceNotExpired);
    }
    if deployment.credit_cycles != 0 {
        return Err(DeploymentTerminationError::CreditNotSettled);
    }
    let mut pending = if termination.pending_canisters.is_empty() {
        termination.canisters.clone()
    } else {
        termination.pending_canisters.clone()
    };
    termination.state = DeploymentTerminationState::Deleting;
    termination.pending_canisters.clone_from(&pending);
    store.put_deployment_termination(termination.clone());
    while let Some(canister) = pending.first().copied() {
        match canister_exists_call(canister).await {
            Ok(false) => {}
            Ok(true) => {
                if let Err(_reason) = delete_canister_call(canister).await {
                    termination.pending_canisters = pending;
                    store.put_deployment_termination(termination);
                    return Err(DeploymentTerminationError::ManagementCallFailed {
                        canisters: vec![canister],
                    });
                }
            }
            Err(_reason) => {
                termination.pending_canisters = pending;
                store.put_deployment_termination(termination);
                return Err(DeploymentTerminationError::ManagementCallFailed {
                    canisters: vec![canister],
                });
            }
        }
        pending.remove(0);
        termination.pending_canisters.clone_from(&pending);
        store.put_deployment_termination(termination.clone());
    }
    termination.state = DeploymentTerminationState::Deleted;
    termination.deleted_at_ns = Some(now_ns);
    store.put_deployment_termination(termination.clone());
    Ok(termination)
}

/// Whether `caller` may run an operator sweep: the configured operator or governance.
fn may_run_sweep(store: &ProvisionJobStore, caller: Principal) -> bool {
    store.service_config().operator == Some(caller) || authority_governance() == Some(caller)
}

/// Records one sweep call may act on. Every sweep clamps its `limit` argument through this.
fn sweep_limit(limit: u32) -> usize {
    const MAX_SWEEP_RECORDS: usize = 100;
    usize::try_from(limit)
        .unwrap_or(MAX_SWEEP_RECORDS)
        .clamp(1, MAX_SWEEP_RECORDS)
}

/// Mark suspensions whose grace deadline has passed. This never deletes; an explicit owner or
/// governance delete remains required. Bounded so one sweep cannot scan unbounded state.
pub(crate) fn expire_deployment_suspensions_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    now_ns: u64,
    limit: u32,
) -> Result<Vec<DeploymentTermination>, DeploymentTerminationError> {
    if !may_run_sweep(store, caller) {
        return Err(DeploymentTerminationError::Unauthorized);
    }
    let limit = sweep_limit(limit);
    let mut expired = Vec::new();
    for mut termination in store.suspended_terminations() {
        if expired.len() >= limit {
            break;
        }
        if now_ns < termination.grace_until_ns {
            continue;
        }
        termination.state = DeploymentTerminationState::GraceExpired;
        termination.grace_expired_at_ns = Some(now_ns);
        store.put_deployment_termination(termination.clone());
        expired.push(termination);
    }
    Ok(expired)
}

/// Read one suspension record under the deployment read authority.
pub(crate) fn deployment_termination_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_id: DeploymentId,
) -> Result<Option<DeploymentTermination>, DeploymentQueryError> {
    deployment_with_caller(caller, store, deployment_id)?;
    Ok(store.deployment_termination(deployment_id))
}

/// Operator/governance read of the current withheld pools.
pub(crate) fn service_ledger_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
) -> Result<ServiceLedger, WithdrawError> {
    let operator = store
        .service_config()
        .operator
        .ok_or(WithdrawError::OperatorNotConfigured)?;
    if caller != operator && authority_governance() != Some(caller) {
        return Err(WithdrawError::Unauthorized);
    }
    Ok(store.service_ledger())
}

/// Operator read of one idempotency record. The record is keyed by caller, so a governance
/// caller cannot accidentally read another authority's withdrawal.
pub(crate) fn withdrawal_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    idempotency_key: [u8; 32],
) -> Result<Option<WithdrawalRecord>, WithdrawError> {
    let operator = store
        .service_config()
        .operator
        .ok_or(WithdrawError::OperatorNotConfigured)?;
    if caller != operator {
        return Err(WithdrawError::Unauthorized);
    }
    Ok(store.withdrawal(&WithdrawalKey {
        authority: caller,
        idempotency_key,
    }))
}

/// Move withheld cycles to a destination canister. The ledger debit and `Pending` record are
/// committed before the inter-canister call, so a concurrent withdrawal cannot spend the same
/// cycles. The transfer is finalized only after the destination accepted it; a failed call
/// restores the ledger and records the failure. The idempotency key prevents a replay from
/// transferring again.
pub(crate) async fn withdraw_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    args: WithdrawArgs,
) -> Result<WithdrawResult, WithdrawError> {
    let operator = store
        .service_config()
        .operator
        .ok_or(WithdrawError::OperatorNotConfigured)?;
    if caller != operator {
        return Err(WithdrawError::Unauthorized);
    }
    if args.destination == Principal::anonymous() {
        return Err(WithdrawError::AnonymousDestination);
    }
    #[cfg(target_family = "wasm")]
    if args.destination == ic_cdk::api::canister_self() {
        return Err(WithdrawError::InvalidDestination);
    }
    if args.amount == 0 {
        return Err(WithdrawError::AmountZero);
    }
    let key = WithdrawalKey {
        authority: caller,
        idempotency_key: args.idempotency_key,
    };
    match store
        .reserve_withdrawal(key, args.kind, args.destination, args.amount)
        .map_err(withdraw_store_error)?
    {
        WithdrawalReservation::Replayed(amount) => {
            return Ok(WithdrawResult {
                amount,
                replayed: true,
            });
        }
        WithdrawalReservation::Reserved => {}
    }
    use ic_cdk::call::{Call, CallFailed, RejectCode};

    let transfer = Call::bounded_wait(Principal::management_canister(), "deposit_cycles")
        .with_arg(&DepositCyclesArgs {
            canister_id: args.destination,
        })
        .with_cycles(args.amount)
        .await;
    match transfer {
        Ok(_) => {
            store
                .complete_withdrawal(&key)
                .map_err(withdraw_store_error)?;
            Ok(WithdrawResult {
                amount: args.amount,
                replayed: false,
            })
        }
        Err(error) => {
            // SysUnknown/SysTransient means the management call may have landed even though
            // its reply is unavailable. Keep the ledger debit and the Pending record for
            // reconciliation; restoring here could allow a second transfer.
            let uncertain = matches!(
                &error,
                CallFailed::CallRejected(rejected)
                    if matches!(
                        rejected.reject_code(),
                        Ok(RejectCode::SysUnknown | RejectCode::SysTransient)
                    )
            );
            if uncertain {
                return Err(WithdrawError::TransferPending);
            }
            let detail = format!("deposit_cycles failed: {error:?}");
            store
                .fail_withdrawal(&key, detail.clone())
                .map_err(withdraw_store_error)?;
            Err(WithdrawError::TransferFailed(detail))
        }
    }
}

fn withdraw_store_error(error: WithdrawalStoreError) -> WithdrawError {
    match error {
        WithdrawalStoreError::UnknownWithdrawal | WithdrawalStoreError::NotPending => {
            WithdrawError::InvalidState
        }
        WithdrawalStoreError::Pending => WithdrawError::IdempotencyConflict,
        WithdrawalStoreError::AmountZero => WithdrawError::AmountZero,
        WithdrawalStoreError::InsufficientLedger => WithdrawError::InsufficientLedger,
        WithdrawalStoreError::LedgerOverflow => WithdrawError::InvalidState,
        WithdrawalStoreError::IdempotencyConflict => WithdrawError::IdempotencyConflict,
        WithdrawalStoreError::PreviousAttemptFailed => WithdrawError::PreviousAttemptFailed,
    }
}

#[derive(candid::CandidType)]
struct DepositCyclesArgs {
    canister_id: Principal,
}

#[cfg_attr(not(test), expect(dead_code, reason = "only tests call it"))]
pub(crate) async fn accept_envelope_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_store: &DeploymentGrantStore,
    req: ProvisionRequest,
    now_ns: u64,
) -> Result<ProvisionAcceptResponse, ProvisionIngressError> {
    accept_envelope_with_caller_and_cycles(caller, store, deployment_store, req, now_ns, 0, false)
        .await
}

pub(crate) async fn accept_envelope_with_caller_and_cycles(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_store: &DeploymentGrantStore,
    req: ProvisionRequest,
    now_ns: u64,
    attached_cycles: u128,
    enforce_credit: bool,
) -> Result<ProvisionAcceptResponse, ProvisionIngressError> {
    // 1. Authenticate first (Step 5A). Unauthorized callers never reach the store.
    //
    // A deployment grant authorizes one issuer principal with a scope. An `OwnDeployment`
    // issuer (Router) must name itself; a `Relay` issuer (Account) may name the account it
    // issues for. Authorization is therefore `caller ∈ grants` plus the scope check below.
    let Some(scope) = deployment_store.scope(&caller) else {
        return Err(ProvisionIngressError::NotAuthorized);
    };
    if scope == crate::types::DeploymentGrantScope::OwnDeployment
        && req.deployment_id.as_principal() != caller
    {
        return Err(ProvisionIngressError::NotAuthorized);
    }
    // The envelope is self-describing about *whose* deployment it acts for. Two issuer kinds
    // share the grant set:
    //   - an own-deployment issuer (a Router) names itself in `deployment_id`;
    //   - a trusted relay (the Account canister) names the account it issues for and carries
    //     the end user in `authorized_caller`.
    // What is verifiable here is that the envelope is internally consistent: the deployment it
    // keys on, the intent it locks, and the user it attributes the job to. The relay/own split
    // itself is the grant set's trust boundary; a relay grant must not be issued to a
    // deployment that is meant to act only for itself.
    if let Some(termination) = store.deployment_termination(req.deployment_id)
        && !matches!(termination.state, DeploymentTerminationState::Cancelled)
    {
        return Err(ProvisionIngressError::DeploymentSuspended);
    }
    if req.authorized_caller == Principal::anonymous() {
        return Err(ProvisionIngressError::NotAuthorized);
    }
    if req.intent_key.deployment_id != req.deployment_id {
        return Err(ProvisionIngressError::InvalidResources {
            reason: "intent_key deployment_id does not match deployment_id".to_owned(),
        });
    }
    // Deployment-scoped contract: the first accepted issuance fixes owner, controller mode and
    // the operator snapshot. Managed is only available after the service operator is configured.
    let service_config = store.service_config();
    let operator = match req.controller_mode {
        ControllerMode::Managed => Some(
            service_config
                .operator
                .ok_or(ProvisionIngressError::InvalidState)?,
        ),
        ControllerMode::SelfCustody => None,
    };
    store
        .ensure_deployment_record(
            req.deployment_id,
            req.authorized_caller,
            req.controller_mode,
            operator,
        )
        .map_err(|error| match error {
            crate::stable::store::DeploymentRecordError::AnonymousOwner => {
                ProvisionIngressError::NotAuthorized
            }
            crate::stable::store::DeploymentRecordError::ControllerModeMismatch
            | crate::stable::store::DeploymentRecordError::OwnerMismatch
            | crate::stable::store::DeploymentRecordError::OperatorMismatch => {
                ProvisionIngressError::Conflict
            }
            crate::stable::store::DeploymentRecordError::MissingOperator
            | crate::stable::store::DeploymentRecordError::UnexpectedOperator
            | crate::stable::store::DeploymentRecordError::UnknownDeployment
            | crate::stable::store::DeploymentRecordError::CreditOverflow
            | crate::stable::store::DeploymentRecordError::InsufficientCredit
            | crate::stable::store::DeploymentRecordError::AlreadySelfCustody
            | crate::stable::store::DeploymentRecordError::NotSelfCustody
            | crate::stable::store::DeploymentRecordError::SameOwner
            | crate::stable::store::DeploymentRecordError::AdmissionAccountingOverflow
            | crate::stable::store::DeploymentRecordError::AdmissionAccountingUnderflow
            | crate::stable::store::DeploymentRecordError::AdmissionChargeMismatch => {
                ProvisionIngressError::InvalidState
            }
        })?;

    // 2. Validate requested_resources and install_args alignment.
    if req.requested_resources.is_empty() {
        return Err(ProvisionIngressError::InvalidResources {
            reason: "requested_resources is empty".to_owned(),
        });
    }
    if req.install_args.len() != req.requested_resources.len() {
        return Err(ProvisionIngressError::InvalidResources {
            reason: "install_args length does not match requested_resources".to_owned(),
        });
    }
    let mut seen = HashSet::new();
    for resource in &req.requested_resources {
        if !seen.insert(resource.logical_resource) {
            return Err(ProvisionIngressError::InvalidResources {
                reason: format!("duplicate resource: {:?}", resource.logical_resource),
            });
        }
    }
    let canonical_intent_present = req
        .requested_resources
        .iter()
        .any(|resource| resource.logical_resource == req.intent_key.logical_resource);
    if !canonical_intent_present {
        return Err(ProvisionIngressError::InvalidResources {
            reason: "envelope intent_key is not represented in requested_resources".to_owned(),
        });
    }

    // 3. Credit accounting. The attached cycles are a ledger credit (the handler accepts the
    // actual cycles only after this function returns Ok), so every error path must remove the
    // credited amount before returning. The admission withholds resource cost plus the configured
    // fee/reserve split.
    let resource_cost = admission_cost(req.requested_resources.len())?;
    let admission_charge = service_config
        .admission_charge(resource_cost)
        .map_err(|_| ProvisionIngressError::InvalidState)?;
    let required = admission_charge
        .total()
        .map_err(|_| ProvisionIngressError::InvalidState)?;
    if attached_cycles > 0 {
        store
            .credit_deployment(req.deployment_id, attached_cycles)
            .map_err(|_| ProvisionIngressError::InvalidState)?;
    }
    let existing = store.get_by_request(&req.request_id, req.deployment_id);
    let charge_admission = enforce_credit
        && service_config.require_prepaid_admission
        && needs_admission_charge(existing.as_ref());
    let mut reserved = false;
    if charge_admission {
        match store.reserve_admission(req.deployment_id, admission_charge) {
            Ok(()) => reserved = true,
            Err(crate::stable::store::DeploymentRecordError::InsufficientCredit) => {
                let available = store
                    .deployment_record(req.deployment_id)
                    .map_or(0, |record| record.credit_cycles);
                store
                    .debit_deployment(req.deployment_id, attached_cycles)
                    .ok();
                return Err(ProvisionIngressError::InsufficientCycles {
                    required,
                    available,
                });
            }
            Err(_) => {
                store
                    .debit_deployment(req.deployment_id, attached_cycles)
                    .ok();
                return Err(ProvisionIngressError::InvalidState);
            }
        }
    }

    // 4. Single store boundary: preflights locks, co-writes job + derived rows + locks,
    // and advances the fresh record to Reserved atomically.
    let mut record = build_record_from_request(req.clone(), now_ns, service_config.version);
    if reserved {
        record.admission_charge = admission_charge;
    }
    let outcome = match store.insert_with_intent_locks(record, now_ns) {
        Ok(crate::stable::store::InsertWithLocksOutcome::InsertedFresh(updated)) => {
            // 4. Async deploy: drive Reserved -> CreatePending -> CanisterCreated ->
            //    InstallPending -> Installed for each resource, recording canister_id and
            //    artifact_hash, then advance to RouterRegistrationPending.
            let created = match deploy_job_resources(store, &req, caller, now_ns).await {
                Ok(created) => created,
                Err(error) => {
                    refund_admission_if_no_canister(store, &req, admission_charge, reserved);
                    return Err(error);
                }
            };
            let updated = store
                .get_by_request_key(&ProvisionJobRequestKey::new(
                    &req.request_id,
                    req.deployment_id,
                ))
                .unwrap_or(updated);
            refund_admission_if_no_canister(store, &req, admission_charge, reserved);
            ProvisionAcceptResponse::Accepted {
                job_view: build_job_summary(&updated),
                intent_lock_count: store.intent_lock_count_for_record(&updated) as u32,
                created_resources: created,
            }
        }
        Ok(crate::stable::store::InsertWithLocksOutcome::IdempotentReplay(existing)) => {
            // A replay does not consume a new admission; restore the debit but keep any attached
            // prepayment as available credit for a later job.
            if reserved {
                store
                    .release_reservation(req.deployment_id, admission_charge)
                    .ok();
            }
            // A replay is also the cleanup retry entry: if the previous attempt stopped at
            // CleanupPending, resume stop/delete before reporting the job view.
            let key = ProvisionJobRequestKey::new(&existing.request_id, existing.deployment_id);
            let existing = if matches!(existing.current_state, JobState::CleanupPending { .. }) {
                // A failed resume leaves the job in `CleanupPending`; the next replay retries it.
                drop(resume_cleanup(store, &key, now_ns).await);
                store.get_by_request_key(&key).unwrap_or(existing)
            } else {
                existing
            };
            // Cleaned or failed jobs no longer own live resources, so a replay reports none.
            let created = if matches!(
                existing.current_state,
                JobState::Failed { .. } | JobState::CleanupPending { .. }
            ) {
                Vec::new()
            } else {
                existing
                    .resources
                    .iter()
                    .filter_map(|r| {
                        Some(CreatedResource {
                            logical_resource: r.logical_resource,
                            canister_id: r.canister_id?,
                            artifact_hash: r.artifact_hash?,
                        })
                    })
                    .collect()
            };
            ProvisionAcceptResponse::Replay {
                job_view: build_job_summary(&existing),
                intent_lock_count: store.intent_lock_count_for_record(&existing) as u32,
                created_resources: created,
            }
        }
        Err(crate::stable::store::InsertWithLocksError::Conflict) => {
            rollback_admission_credit(
                store,
                req.deployment_id,
                attached_cycles,
                admission_charge,
                reserved,
            );
            return Err(ProvisionIngressError::Conflict);
        }
        Err(crate::stable::store::InsertWithLocksError::IntentLockHeld) => {
            rollback_admission_credit(
                store,
                req.deployment_id,
                attached_cycles,
                admission_charge,
                reserved,
            );
            return Err(ProvisionIngressError::IntentLockHeld);
        }
        Err(crate::stable::store::InsertWithLocksError::RouterAlreadyIssued { request_id }) => {
            rollback_admission_credit(
                store,
                req.deployment_id,
                attached_cycles,
                admission_charge,
                reserved,
            );
            return Err(ProvisionIngressError::RouterAlreadyIssued { request_id });
        }
        Err(crate::stable::store::InsertWithLocksError::RouterIssuanceInProgress) => {
            rollback_admission_credit(
                store,
                req.deployment_id,
                attached_cycles,
                admission_charge,
                reserved,
            );
            return Err(ProvisionIngressError::RouterIssuanceInProgress);
        }
        Err(crate::stable::store::InsertWithLocksError::RouterIssuanceIndexCorrupt) => {
            rollback_admission_credit(
                store,
                req.deployment_id,
                attached_cycles,
                admission_charge,
                reserved,
            );
            return Err(ProvisionIngressError::InvalidState);
        }
    };
    Ok(outcome)
}

/// Governance repair for a Managed deployment's owner. `SelfCustody` is intentionally excluded:
/// its owner is also a controller, so the change needs a controller handover, not a record edit.
pub(crate) fn set_deployment_owner_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_id: DeploymentId,
    new_owner: Principal,
) -> Result<DeploymentRecord, DeploymentOwnerUpdateError> {
    if authority_governance() != Some(caller) {
        return Err(DeploymentOwnerUpdateError::Unauthorized);
    }
    store
        .set_deployment_owner(deployment_id, new_owner)
        .map_err(|error| match error {
            crate::stable::store::DeploymentRecordError::AnonymousOwner => {
                DeploymentOwnerUpdateError::AnonymousOwner
            }
            crate::stable::store::DeploymentRecordError::UnknownDeployment => {
                DeploymentOwnerUpdateError::UnknownDeployment
            }
            crate::stable::store::DeploymentRecordError::AlreadySelfCustody => {
                DeploymentOwnerUpdateError::SelfCustody
            }
            crate::stable::store::DeploymentRecordError::CreditOverflow
            | crate::stable::store::DeploymentRecordError::InsufficientCredit
            | crate::stable::store::DeploymentRecordError::MissingOperator
            | crate::stable::store::DeploymentRecordError::UnexpectedOperator
            | crate::stable::store::DeploymentRecordError::ControllerModeMismatch => {
                DeploymentOwnerUpdateError::SelfCustody
            }
            crate::stable::store::DeploymentRecordError::NotSelfCustody
            | crate::stable::store::DeploymentRecordError::SameOwner
            | crate::stable::store::DeploymentRecordError::OwnerMismatch
            | crate::stable::store::DeploymentRecordError::OperatorMismatch
            | crate::stable::store::DeploymentRecordError::AdmissionAccountingOverflow
            | crate::stable::store::DeploymentRecordError::AdmissionAccountingUnderflow
            | crate::stable::store::DeploymentRecordError::AdmissionChargeMismatch => {
                DeploymentOwnerUpdateError::InvalidState
            }
        })
}

/// Pre-register a deployment so a billing authority can grant credit before the first job. The
/// caller must be the owner, a Relay grant holder, or an `OwnDeployment` issuer naming itself.
pub(crate) fn initialize_deployment_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_store: &DeploymentGrantStore,
    args: InitializeDeploymentArgs,
) -> Result<DeploymentRecord, InitializeDeploymentError> {
    if args.owner == Principal::anonymous() {
        return Err(InitializeDeploymentError::AnonymousOwner);
    }
    let scope = deployment_store.scope(&caller);
    let authorized = caller == args.owner
        || scope == Some(crate::types::DeploymentGrantScope::Relay)
        || (scope == Some(crate::types::DeploymentGrantScope::OwnDeployment)
            && caller == args.deployment_id.as_principal());
    if !authorized {
        return Err(InitializeDeploymentError::Unauthorized);
    }
    let config = store.service_config();
    let operator = match args.controller_mode {
        ControllerMode::Managed => Some(
            config
                .operator
                .ok_or(InitializeDeploymentError::MissingOperator)?,
        ),
        ControllerMode::SelfCustody => None,
    };
    store
        .initialize_deployment(
            args.deployment_id,
            args.owner,
            args.controller_mode,
            operator,
        )
        .map_err(|error| match error {
            crate::stable::store::DeploymentRecordError::AnonymousOwner => {
                InitializeDeploymentError::AnonymousOwner
            }
            crate::stable::store::DeploymentRecordError::MissingOperator
            | crate::stable::store::DeploymentRecordError::UnexpectedOperator => {
                InitializeDeploymentError::MissingOperator
            }
            crate::stable::store::DeploymentRecordError::ControllerModeMismatch => {
                InitializeDeploymentError::ControllerModeMismatch
            }
            crate::stable::store::DeploymentRecordError::OwnerMismatch => {
                InitializeDeploymentError::OwnerMismatch
            }
            crate::stable::store::DeploymentRecordError::OperatorMismatch => {
                InitializeDeploymentError::OperatorMismatch
            }
            crate::stable::store::DeploymentRecordError::UnknownDeployment
            | crate::stable::store::DeploymentRecordError::CreditOverflow
            | crate::stable::store::DeploymentRecordError::InsufficientCredit
            | crate::stable::store::DeploymentRecordError::AlreadySelfCustody
            | crate::stable::store::DeploymentRecordError::NotSelfCustody
            | crate::stable::store::DeploymentRecordError::SameOwner
            | crate::stable::store::DeploymentRecordError::AdmissionAccountingOverflow
            | crate::stable::store::DeploymentRecordError::AdmissionAccountingUnderflow
            | crate::stable::store::DeploymentRecordError::AdmissionChargeMismatch => {
                InitializeDeploymentError::InvalidState
            }
        })
}

/// Hand a Managed deployment to its owner. Every canister is moved to `[Provision, owner]` before
/// the durable record is flipped; a failed update rolls back the canisters already changed and
/// leaves the deployment Managed.
pub(crate) async fn take_ownership_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_id: DeploymentId,
) -> Result<DeploymentRecord, TakeOwnershipError> {
    let record = store
        .deployment_record(deployment_id)
        .ok_or(TakeOwnershipError::UnknownDeployment)?;
    if record.controller_mode == ControllerMode::SelfCustody {
        return Err(TakeOwnershipError::AlreadySelfCustody);
    }
    if caller != record.owner {
        return Err(TakeOwnershipError::Unauthorized);
    }
    let operator = record.operator.ok_or(TakeOwnershipError::InvalidState)?;
    handover_deployment_controllers(store, deployment_id, operator, record.owner)
        .await
        .map_err(|error| match error {
            ControllerHandoverError::ManagementCallFailed => {
                TakeOwnershipError::ManagementCallFailed
            }
            ControllerHandoverError::RollbackFailed { canisters } => {
                TakeOwnershipError::RollbackFailed { canisters }
            }
        })?;

    match store.mark_self_custody(deployment_id) {
        Ok(record) => Ok(record),
        Err(crate::stable::store::DeploymentRecordError::AlreadySelfCustody) => {
            Err(TakeOwnershipError::AlreadySelfCustody)
        }
        Err(_) => {
            match handover_deployment_controllers(store, deployment_id, record.owner, operator)
                .await
            {
                Ok(()) => Err(TakeOwnershipError::InvalidState),
                Err(ControllerHandoverError::ManagementCallFailed) => {
                    Err(TakeOwnershipError::InvalidState)
                }
                Err(ControllerHandoverError::RollbackFailed { canisters }) => {
                    Err(TakeOwnershipError::RollbackFailed { canisters })
                }
            }
        }
    }
}

/// Governance transfers a `SelfCustody` deployment to a new owner. The canister controllers move
/// first; the record changes only after every update succeeded, and a record failure rolls the
/// controllers back to the previous owner.
pub(crate) async fn transfer_self_custody_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_id: DeploymentId,
    new_owner: Principal,
) -> Result<DeploymentRecord, SelfCustodyTransferError> {
    if authority_governance() != Some(caller) {
        return Err(SelfCustodyTransferError::Unauthorized);
    }
    let record = store
        .deployment_record(deployment_id)
        .ok_or(SelfCustodyTransferError::UnknownDeployment)?;
    if record.controller_mode != ControllerMode::SelfCustody {
        return Err(SelfCustodyTransferError::Managed);
    }
    if new_owner == Principal::anonymous() {
        return Err(SelfCustodyTransferError::AnonymousOwner);
    }
    if new_owner == record.owner {
        return Err(SelfCustodyTransferError::SameOwner);
    }
    handover_deployment_controllers(store, deployment_id, record.owner, new_owner)
        .await
        .map_err(|error| match error {
            ControllerHandoverError::ManagementCallFailed => {
                SelfCustodyTransferError::ManagementCallFailed
            }
            ControllerHandoverError::RollbackFailed { canisters } => {
                SelfCustodyTransferError::RollbackFailed { canisters }
            }
        })?;

    match store.set_self_custody_owner(deployment_id, new_owner) {
        Ok(record) => Ok(record),
        Err(_) => {
            match handover_deployment_controllers(store, deployment_id, new_owner, record.owner)
                .await
            {
                Ok(()) => Err(SelfCustodyTransferError::InvalidState),
                Err(ControllerHandoverError::ManagementCallFailed) => {
                    Err(SelfCustodyTransferError::InvalidState)
                }
                Err(ControllerHandoverError::RollbackFailed { canisters }) => {
                    Err(SelfCustodyTransferError::RollbackFailed { canisters })
                }
            }
        }
    }
}

enum ControllerHandoverError {
    ManagementCallFailed,
    RollbackFailed { canisters: Vec<Principal> },
}

/// Move every recorded canister from one controller to another, rolling back the already-updated
/// prefix if one update fails. The failed canister is not treated as updated.
async fn handover_deployment_controllers(
    store: &ProvisionJobStore,
    deployment_id: DeploymentId,
    from: Principal,
    to: Principal,
) -> Result<(), ControllerHandoverError> {
    let self_id = provision_self_principal();
    let target = canister_controllers(self_id, to, None);
    let rollback = canister_controllers(self_id, from, None);
    let mut updated = Vec::new();
    for canister_id in store.deployment_canisters(deployment_id) {
        if update_canister_controllers(canister_id, target.clone()).await {
            updated.push(canister_id);
        } else {
            let unconfirmed = rollback_controllers(updated, &rollback).await;
            return if unconfirmed.is_empty() {
                Err(ControllerHandoverError::ManagementCallFailed)
            } else {
                Err(ControllerHandoverError::RollbackFailed {
                    canisters: unconfirmed,
                })
            };
        }
    }
    Ok(())
}

/// Restore the operator controller on every already-changed canister. Returns the canisters whose
/// rollback could not be confirmed, so the caller can report a repairable partial handover.
async fn rollback_controllers(canisters: Vec<Principal>, rollback: &[Principal]) -> Vec<Principal> {
    let mut unconfirmed = BTreeSet::new();
    for canister in canisters {
        if !update_canister_controllers(canister, rollback.to_vec()).await {
            unconfirmed.insert(canister);
        }
    }
    unconfirmed.into_iter().collect()
}

#[cfg(test)]
thread_local! {
    static UPDATE_SETTINGS_CALLS: std::cell::RefCell<Vec<(Principal, Vec<Principal>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static UPDATE_SETTINGS_FAILURES: std::cell::RefCell<BTreeSet<Principal>> =
        const { std::cell::RefCell::new(BTreeSet::new()) };
    static UPDATE_SETTINGS_FAIL_ON_CALLS: std::cell::RefCell<BTreeSet<usize>> =
        const { std::cell::RefCell::new(BTreeSet::new()) };
    static UPDATE_SETTINGS_CALL_INDEX: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_update_settings_test_state() {
    UPDATE_SETTINGS_CALLS.with_borrow_mut(Vec::clear);
    UPDATE_SETTINGS_FAILURES.with_borrow_mut(BTreeSet::clear);
    UPDATE_SETTINGS_FAIL_ON_CALLS.with_borrow_mut(BTreeSet::clear);
    UPDATE_SETTINGS_CALL_INDEX.with(|index| index.set(0));
}

#[cfg(test)]
pub(crate) fn fail_update_settings_for(canister_id: Principal) {
    UPDATE_SETTINGS_FAILURES.with_borrow_mut(|failures| {
        failures.insert(canister_id);
    });
}

#[cfg(test)]
pub(crate) fn fail_update_settings_on_calls(calls: &[usize]) {
    UPDATE_SETTINGS_FAIL_ON_CALLS.with_borrow_mut(|failures| {
        failures.extend(calls.iter().copied());
    });
}

#[cfg(test)]
pub(crate) fn update_settings_calls() -> Vec<(Principal, Vec<Principal>)> {
    UPDATE_SETTINGS_CALLS.with_borrow(Clone::clone)
}

#[cfg(test)]
fn record_update_settings_call(canister_id: Principal, controllers: &[Principal]) -> bool {
    UPDATE_SETTINGS_CALLS.with_borrow_mut(|calls| {
        calls.push((canister_id, controllers.to_vec()));
    });
    let call_index = UPDATE_SETTINGS_CALL_INDEX.with(|index| {
        let current = index.get();
        index.set(current + 1);
        current
    });
    let fail_by_canister =
        UPDATE_SETTINGS_FAILURES.with_borrow(|failures| failures.contains(&canister_id));
    let fail_by_call =
        UPDATE_SETTINGS_FAIL_ON_CALLS.with_borrow(|calls| calls.contains(&call_index));
    !fail_by_canister && !fail_by_call
}

fn provision_self_principal() -> Principal {
    #[cfg(target_family = "wasm")]
    {
        ic_cdk::api::canister_self()
    }
    #[cfg(not(target_family = "wasm"))]
    {
        Principal::from_slice(&[0x50; 29])
    }
}

#[cfg(target_family = "wasm")]
async fn update_canister_controllers(canister_id: Principal, controllers: Vec<Principal>) -> bool {
    use ic_cdk_management_canister::{CanisterSettings, UpdateSettingsArgs, update_settings};
    let args = UpdateSettingsArgs {
        canister_id,
        settings: CanisterSettings {
            controllers: Some(controllers),
            ..CanisterSettings::default()
        },
    };
    update_settings(&args).await.is_ok()
}

#[cfg(not(target_family = "wasm"))]
async fn update_canister_controllers(canister_id: Principal, controllers: Vec<Principal>) -> bool {
    #[cfg(test)]
    {
        record_update_settings_call(canister_id, &controllers)
    }
    #[cfg(not(test))]
    {
        let _ = (canister_id, controllers);
        true
    }
}

/// Mark a failed issuance for cleanup and try to remove the canisters it already created.
/// On a management-call error the job stays `CleanupPending`; a replay of the same request
/// resumes cleanup. The canonical record is retained so the failure remains observable.
async fn fail_job_with_cleanup(
    store: &ProvisionJobStore,
    key: &ProvisionJobRequestKey,
    reason: String,
    now_ns: u64,
) -> Result<(), ProvisionIngressError> {
    let record = store
        .get_by_request_key(key)
        .ok_or(ProvisionIngressError::NotFound)?;
    let remaining: Vec<Principal> = record
        .resources
        .iter()
        .filter_map(|resource| resource.canister_id)
        .collect();
    advance_job_state(
        store,
        key,
        JobState::CleanupPending {
            reason: reason.clone(),
            remaining,
        },
        None,
        now_ns,
    )?;
    // The job is durably `CleanupPending`: a failed first pass is retried by the next replay.
    drop(resume_cleanup(store, key, now_ns).await);
    Ok(())
}

/// Resume cleanup for the oldest `CleanupPending` jobs without waiting for a request replay, so a
/// job whose issuer never retries does not keep its created canisters. Each job is attempted once;
/// the result reports where it stands afterwards, and a job that fails again is simply returned by
/// the next sweep.
pub(crate) async fn resume_pending_cleanups_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    now_ns: u64,
    limit: u32,
) -> Result<Vec<crate::types::CleanupSweepJob>, crate::types::CleanupSweepError> {
    use crate::types::{CleanupSweepError, CleanupSweepJob, CleanupSweepOutcome};

    if !may_run_sweep(store, caller) {
        return Err(CleanupSweepError::Unauthorized);
    }
    let mut swept = Vec::new();
    for pending in store
        .cleanup_pending_jobs()
        .into_iter()
        .take(sweep_limit(limit))
    {
        let key = ProvisionJobRequestKey::new(&pending.request_id, pending.deployment_id);
        // The outcome is read back from the job record below, which is what a retry acts on.
        drop(resume_cleanup(store, &key, now_ns).await);
        let Some(record) = store.get_by_request_key(&key) else {
            continue;
        };
        let outcome = match record.current_state {
            JobState::Failed { .. } => CleanupSweepOutcome::Completed,
            JobState::CleanupPending { remaining, .. } => {
                CleanupSweepOutcome::StillPending { remaining }
            }
            JobState::Submitted
            | JobState::Reserved
            | JobState::CreatePending
            | JobState::CanisterCreated
            | JobState::InstallPending
            | JobState::Installed
            | JobState::RouterRegistrationPending
            | JobState::Completed => continue,
        };
        swept.push(CleanupSweepJob {
            deployment_id: record.deployment_id,
            request_id: record.request_id,
            outcome,
        });
    }
    Ok(swept)
}

/// Stop and delete every canister still listed by a `CleanupPending` job, then release its
/// intent locks/ownership and record the original failure as terminal.
async fn resume_cleanup(
    store: &ProvisionJobStore,
    key: &ProvisionJobRequestKey,
    now_ns: u64,
) -> Result<(), ProvisionIngressError> {
    loop {
        let Some(record) = store.get_by_request_key(key) else {
            return Err(ProvisionIngressError::NotFound);
        };
        let (reason, mut remaining) = match &record.current_state {
            JobState::CleanupPending { reason, remaining } => (reason.clone(), remaining.clone()),
            JobState::Submitted
            | JobState::Reserved
            | JobState::CreatePending
            | JobState::CanisterCreated
            | JobState::InstallPending
            | JobState::Installed
            | JobState::RouterRegistrationPending
            | JobState::Completed
            | JobState::Failed { .. } => return Ok(()),
        };
        if remaining.is_empty() {
            store.release_intent_claims_for_record(&record);
            advance_job_state(store, key, JobState::Failed { reason }, None, now_ns)?;
            return Ok(());
        }
        let canister_id = remaining.remove(0);
        delete_canister_call(canister_id)
            .await
            .map_err(|_| ProvisionIngressError::InvalidState)?;
        advance_job_state(
            store,
            key,
            JobState::CleanupPending { reason, remaining },
            None,
            now_ns,
        )?;
    }
}

#[cfg(target_family = "wasm")]
async fn canister_exists_call(canister_id: Principal) -> Result<bool, String> {
    use ic_cdk_management_canister::{CanisterStatusArgs, canister_status};
    match canister_status(&CanisterStatusArgs { canister_id }).await {
        Ok(_) => Ok(true),
        Err(_) => Ok(false),
    }
}

#[cfg(all(not(target_family = "wasm"), test))]
async fn canister_exists_call(canister_id: Principal) -> Result<bool, String> {
    Ok(!ABSENT_CANISTERS.with_borrow(|absent| absent.contains(&canister_id)))
}

#[cfg(all(not(target_family = "wasm"), not(test)))]
async fn canister_exists_call(_canister_id: Principal) -> Result<bool, String> {
    Ok(true)
}

#[cfg(target_family = "wasm")]
async fn stop_canister_call(canister_id: Principal) -> Result<(), String> {
    use ic_cdk_management_canister::{StopCanisterArgs, stop_canister};
    stop_canister(&StopCanisterArgs { canister_id })
        .await
        .map_err(|error| format!("stop_canister: {error:?}"))
}

#[cfg(not(target_family = "wasm"))]
async fn stop_canister_call(_canister_id: Principal) -> Result<(), String> {
    Ok(())
}

#[cfg(target_family = "wasm")]
async fn start_canister_call(canister_id: Principal) -> Result<(), String> {
    use ic_cdk_management_canister::{StartCanisterArgs, start_canister};
    start_canister(&StartCanisterArgs { canister_id })
        .await
        .map_err(|error| format!("start_canister: {error:?}"))
}

#[cfg(not(target_family = "wasm"))]
async fn start_canister_call(_canister_id: Principal) -> Result<(), String> {
    Ok(())
}

/// Stop then delete one Provision-created canister. Native tests have no management canister.
#[cfg(target_family = "wasm")]
async fn delete_canister_call(canister_id: Principal) -> Result<(), String> {
    use ic_cdk_management_canister::{
        DeleteCanisterArgs, StopCanisterArgs, delete_canister, stop_canister,
    };
    stop_canister(&StopCanisterArgs { canister_id })
        .await
        .map_err(|error| format!("stop_canister: {error:?}"))?;
    delete_canister(&DeleteCanisterArgs { canister_id })
        .await
        .map_err(|error| format!("delete_canister: {error:?}"))
}

#[cfg(not(target_family = "wasm"))]
async fn delete_canister_call(_canister_id: Principal) -> Result<(), String> {
    #[cfg(test)]
    {
        if FORCE_CLEANUP_ERROR.with(std::cell::Cell::get) {
            return Err("forced cleanup failure".to_string());
        }
        DELETED_CANISTERS.with_borrow_mut(|deleted| deleted.push(_canister_id));
    }
    Ok(())
}

/// Drive one job's resources through the create/install state machine. Each resource is
/// processed in sequence: advance to `CreatePending`, call `create_canister`, record the
/// canister id (advancing to `CanisterCreated`), advance to `InstallPending`, install the
/// artifact of the job's pinned release, record its hash (advancing to `Installed`). After the
/// last resource,
/// advance to `RouterRegistrationPending`. Returns the created resources in
/// `requested_resources` order.
///
/// A management-canister failure at any step aborts the remaining resources and leaves the job
/// in a non-terminal state (the created prefix is preserved for reconciliation). The caller's
/// `accept_envelope` still returns `Accepted` with whatever was created.
async fn deploy_job_resources(
    store: &ProvisionJobStore,
    req: &ProvisionRequest,
    caller: Principal,
    now_ns: u64,
) -> Result<Vec<CreatedResource>, ProvisionIngressError> {
    let mut created = Vec::with_capacity(req.requested_resources.len());
    let deployment = store
        .deployment_record(req.deployment_id)
        .ok_or(ProvisionIngressError::InvalidState)?;
    let deployment_controller =
        deployment_controller(&deployment).ok_or(ProvisionIngressError::InvalidState)?;

    let key = ProvisionJobRequestKey::new(&req.request_id, req.deployment_id);

    // The job installs the release that is active when it first deploys, pinned on the record so
    // every resource and every retry uses it even if another release is activated meanwhile.
    // With no release pinned or active yet (the catalog was never seeded) the job stays
    // `Reserved` without a remote effect; this is also the path unit tests hit, so the state
    // machine stays driveable without a management call.
    let release_store = ProvisionReleaseStore::new();
    let Some(release_id) = store
        .pin_release(&key, || release_store.get_active())
        .map_err(|_| ProvisionIngressError::InvalidState)?
    else {
        return Ok(created);
    };
    // Manifests are immutable and never removed, so a pinned release always resolves; a miss
    // means a corrupt catalog and fails the job before any canister is created.
    let Some(manifest) = release_store.get_manifest(&release_id) else {
        fail_job_with_cleanup(
            store,
            &key,
            format!("release {:?} is not published", release_id.0),
            now_ns,
        )
        .await?;
        return Ok(Vec::new());
    };

    for (index, resource) in req.requested_resources.iter().enumerate() {
        // CanisterKind from the logical resource.
        let kind = match resource.logical_resource {
            LogicalResource::Router => CanisterKind::Router,
            LogicalResource::GraphShard(_) => CanisterKind::Graph,
            LogicalResource::PropertyIndex(_) => CanisterKind::PropertyIndex,
            LogicalResource::VectorIndex(_) => CanisterKind::VectorCanister,
            LogicalResource::TextIndex(_) => CanisterKind::TextCanister,
            LogicalResource::Inference => CanisterKind::Inference,
        };

        // Advance Reserved/CreatePending -> CreatePending (skipped on the first resource which
        // is already Reserved).
        advance_job_state(store, &key, JobState::CreatePending, Some(index), now_ns)?;
        // create_canister with controllers [Provision, deployment controller]. Managed deployments
        // use the platform operator; SelfCustody deployments use the owner. The deployment
        // inference canister also gets the requesting Router as a controller: only the Router can
        // install and forward model packs (ADR 0111).
        let extra_controller = (kind == CanisterKind::Inference).then_some(caller);
        let Some(canister_id) = create_canister_call(deployment_controller, extra_controller).await
        else {
            fail_job_with_cleanup(
                store,
                &key,
                format!("canister creation failed for resource {index}"),
                now_ns,
            )
            .await?;
            return Ok(Vec::new());
        };

        store.set_resource_canister_id(&key, index, canister_id);
        advance_job_state(store, &key, JobState::CanisterCreated, Some(index), now_ns)?;

        // Auto-grant: a freshly issued Router is authorized to request issuance for its own
        // deployment (it issues the graph resources afterwards). Every deploy is independent:
        // the issuer set simply gains one entry per issued Router.
        let is_router = kind == CanisterKind::Router;
        let is_text_canister = kind == CanisterKind::TextCanister;

        // Install the release artifact for this kind.
        advance_job_state(store, &key, JobState::InstallPending, Some(index), now_ns)?;
        let install_result =
            install_resource(&manifest, kind, canister_id, &req.install_args[index]).await;
        let artifact_hash = match install_result {
            Ok(hash) => hash,
            Err(error) => {
                fail_job_with_cleanup(
                    store,
                    &key,
                    format!("install failed for resource {index}: {error:?}"),
                    now_ns,
                )
                .await?;
                return Ok(Vec::new());
            }
        };

        store.set_resource_artifact_hash(&key, index, artifact_hash);
        advance_job_state(store, &key, JobState::Installed, Some(index), now_ns)?;

        // Plan 0335 todo 3: post-install dictionary relay for dictionary-carrying text
        // canisters. Relay failure is a provisioning failure with the exact install-failure
        // vocabulary: one terminal Failed transition, the created prefix returned, and no
        // retry path (re-provisioning is the only re-entry, short-circuited by the relay).
        if is_text_canister
            && relay_dict_catalog(canister_id, &req.install_args[index])
                .await
                .is_err()
        {
            fail_job_with_cleanup(
                store,
                &key,
                format!("dictionary relay failed for resource {index}"),
                now_ns,
            )
            .await?;
            return Ok(Vec::new());
        }

        // The release's embedding model goes into the Inference canister before the job
        // completes, with the dictionary relay's failure vocabulary (ADR 0148).
        if kind == CanisterKind::Inference
            && let Err(error) = embedding_model::relay_embedding_model(&manifest, canister_id).await
        {
            fail_job_with_cleanup(
                store,
                &key,
                format!("embedding model relay failed for resource {index}: {error}"),
                now_ns,
            )
            .await?;
            return Ok(Vec::new());
        }

        // Auto-grant: a freshly issued Router is authorized to request issuance for its own
        // deployment (it issues the graph resources afterwards). Every deploy is independent:
        // the issuer set simply gains one entry per issued Router.
        if is_router {
            DeploymentGrantStore::new().insert(canister_id);
        }

        created.push(CreatedResource {
            logical_resource: resource.logical_resource,
            canister_id,
            artifact_hash,
        });
    }

    // All resources installed: the job is ready for Router catalog reconciliation.
    advance_job_state(
        store,
        &key,
        JobState::RouterRegistrationPending,
        None,
        now_ns,
    )?;
    Ok(created)
}

/// Advances one job through the linear machine, treating an illegal transition as a hard error
/// instead of dropping it on the floor. The deploy loop depends on every step having committed
/// before it performs the corresponding remote effect.
fn advance_job_state(
    store: &ProvisionJobStore,
    key: &ProvisionJobRequestKey,
    next: JobState,
    active_resource_index: Option<usize>,
    now_ns: u64,
) -> Result<(), ProvisionIngressError> {
    store
        .advance_state(key, next, active_resource_index, now_ns)
        .map_err(|_| ProvisionIngressError::StateAdvanceFailed)
}

thread_local! {
    /// Test-only script for the dictionary-relay cross-canister call seam (native builds:
    /// unit tests enqueue one entry per expected seam call). Each entry is consumed in order
    /// by the next seam invocation; `None` simulates a transport-level call failure.
    #[cfg(not(target_family = "wasm"))]
    static DICT_RELAY_CALL_SCRIPT: std::cell::RefCell<Vec<Option<Vec<u8>>>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Test-only ordered log of relay seam calls, for call-order and byte-exactness
    /// assertions.
    #[cfg(not(target_family = "wasm"))]
    static DICT_RELAY_CALL_LOG: std::cell::RefCell<Vec<DictRelayCall>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Test-only ordered log of relay seam calls (native builds).
#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DictRelayCall {
    Status,
    Upload { bytes: Vec<u8> },
    Finalize,
}

/// Test-only: enqueue one scripted seam outcome. `None` fails the call (transport error);
/// `Some(bytes)` returns the encoded Candid reply the text canister would send.
#[cfg(not(target_family = "wasm"))]
#[cfg_attr(
    not(any(test, target_family = "wasm")),
    expect(dead_code, reason = "only the wasm entry points and tests call it")
)]
pub(crate) fn script_dict_relay_call(reply: Option<Vec<u8>>) {
    DICT_RELAY_CALL_SCRIPT.with_borrow_mut(|script| script.push(reply));
}

/// Test-only: ordered log of issued relay seam calls.
#[cfg(all(not(target_family = "wasm"), test))]
pub(crate) fn dict_relay_call_log_for_test() -> Vec<DictRelayCall> {
    DICT_RELAY_CALL_LOG.with_borrow(Clone::clone)
}

/// Test-only: clear the relay script and call log.
#[cfg(all(not(target_family = "wasm"), test))]
pub(crate) fn reset_dict_relay_script_for_test() {
    DICT_RELAY_CALL_SCRIPT.with_borrow_mut(Vec::clear);
    DICT_RELAY_CALL_LOG.with_borrow_mut(Vec::clear);
}

#[cfg(not(target_family = "wasm"))]
fn pop_dict_relay_call_script() -> Option<Vec<u8>> {
    DICT_RELAY_CALL_SCRIPT.with_borrow_mut(|script| {
        if script.is_empty() {
            None
        } else {
            script.remove(0)
        }
    })
}

/// Query the text canister's dictionary status (`admin_get_dict_status`, no args).
#[cfg(target_family = "wasm")]
async fn dict_relay_status_call(target: Principal) -> Result<DictStatus, String> {
    use ic_cdk::call::Call;
    Call::unbounded_wait(target, "admin_get_dict_status")
        .await
        .map_err(|e| format!("admin_get_dict_status call failed: {e:?}"))?
        .candid::<DictStatus>()
        .map_err(|e| format!("admin_get_dict_status decode failed: {e}"))
}

#[cfg(not(target_family = "wasm"))]
async fn dict_relay_status_call(target: Principal) -> Result<DictStatus, String> {
    let _ = target;
    DICT_RELAY_CALL_LOG.with_borrow_mut(|log| log.push(DictRelayCall::Status));
    match pop_dict_relay_call_script() {
        Some(bytes) => Ok(Decode!(&bytes, DictStatus).expect("scripted DictStatus bytes")),
        None => Err("admin_get_dict_status call failed (no scripted reply)".to_owned()),
    }
}

/// Append one compressed chunk (`admin_upload_dict_chunk(bytes, Some(CompressedDictUpload))`).
#[cfg(target_family = "wasm")]
async fn dict_relay_upload_chunk_call(
    target: Principal,
    bytes: Vec<u8>,
    meta: CompressedDictUpload,
) -> Result<u64, String> {
    use ic_cdk::call::Call;
    Call::unbounded_wait(target, "admin_upload_dict_chunk")
        .with_args(&(bytes, Some(meta)))
        .await
        .map_err(|e| format!("admin_upload_dict_chunk call failed: {e:?}"))?
        .candid::<Result<u64, String>>()
        .map_err(|e| format!("admin_upload_dict_chunk decode failed: {e}"))?
        .map_err(|e| format!("admin_upload_dict_chunk: {e}"))
}

#[cfg(not(target_family = "wasm"))]
async fn dict_relay_upload_chunk_call(
    target: Principal,
    bytes: Vec<u8>,
    _meta: CompressedDictUpload,
) -> Result<u64, String> {
    let _ = target;
    DICT_RELAY_CALL_LOG.with_borrow_mut(|log| {
        log.push(DictRelayCall::Upload {
            bytes: bytes.clone(),
        });
    });
    match pop_dict_relay_call_script() {
        Some(bytes) => {
            let reply: Result<u64, String> =
                Decode!(&bytes, Result<u64, String>).expect("scripted upload reply bytes");
            reply.map_err(|e| format!("admin_upload_dict_chunk: {e}"))
        }
        None => Err("admin_upload_dict_chunk call failed (no scripted reply)".to_owned()),
    }
}

/// Finalize the compressed dictionary relay
/// (`admin_finalize_dict_upload(raw_digest, Some(CompressedDictFinalize))`). The first tuple
/// element keeps the existing raw-finalize slot vocabulary: the `xxh3_128` over the RAW
/// container, which compressed mode re-pins via the trailing metadata.
#[cfg(target_family = "wasm")]
async fn dict_relay_finalize_call(
    target: Principal,
    raw_digest: u128,
    meta: CompressedDictFinalize,
) -> Result<DictStatus, String> {
    use ic_cdk::call::Call;
    Call::unbounded_wait(target, "admin_finalize_dict_upload")
        .with_args(&(raw_digest, Some(meta)))
        .await
        .map_err(|e| format!("admin_finalize_dict_upload call failed: {e:?}"))?
        .candid::<Result<DictStatus, String>>()
        .map_err(|e| format!("admin_finalize_dict_upload decode failed: {e}"))?
        .map_err(|e| format!("admin_finalize_dict_upload: {e}"))
}

#[cfg(not(target_family = "wasm"))]
async fn dict_relay_finalize_call(
    target: Principal,
    _raw_digest: u128,
    _meta: CompressedDictFinalize,
) -> Result<DictStatus, String> {
    let _ = target;
    DICT_RELAY_CALL_LOG.with_borrow_mut(|log| log.push(DictRelayCall::Finalize));
    match pop_dict_relay_call_script() {
        Some(bytes) => {
            let reply: Result<DictStatus, String> =
                Decode!(&bytes, Result<DictStatus, String>).expect("scripted finalize reply bytes");
            reply.map_err(|e| format!("admin_finalize_dict_upload: {e}"))
        }
        None => Err("admin_finalize_dict_upload call failed (no scripted reply)".to_owned()),
    }
}

/// Provision-owned policy mapping: a selected dictionary kind resolves to the catalog entry
/// carrying its MPD container (plan 0343: one entry per kind). Total over `DictKind`, so no
/// fallback arm exists — an unmapped kind is a compile error, not a silent default.
fn dict_catalog_key_for_kind(kind: DictKind) -> DictCatalogKey {
    match kind {
        DictKind::Japanese => DictCatalogKey {
            kind: "ipadic".to_owned(),
            version: "2.7.0".to_owned(),
        },
        DictKind::Korean => DictCatalogKey {
            kind: "korean".to_owned(),
            version: "2.1.1-20180720".to_owned(),
        },
        DictKind::Thai => DictCatalogKey {
            kind: "thai".to_owned(),
            version: "pythainlp-5.4.0".to_owned(),
        },
        DictKind::Chinese => DictCatalogKey {
            kind: "chinese".to_owned(),
            version: "jieba-0.42.1".to_owned(),
        },
    }
}

/// Relay the Finalized compressed dictionary container from the catalog to a freshly
/// installed text canister (plan 0335 todo 3; plan 0343: ONLY the selected kinds stream,
/// one catalog entry per kind). Skipped when the (analyzer, kinds) pair selects no
/// dictionary and short-circuited when the target is already Finalized with the catalog's
/// raw digest (re-provision replay). Any call, decode, or catalog failure is fail-closed:
/// the caller records one terminal `Failed { reason }` and the relay never retries.
async fn relay_dict_catalog(text_canister: Principal, install_args: &[u8]) -> Result<(), String> {
    // Decode the Router-built init args to resolve the pinned analyzer id and the selected
    // dictionary kinds. Fail-closed on decode; an absent analyzer id means the 0332 koine
    // default (0), and an empty kinds list means no dictionary (the plan 0343 default).
    let init: TextCanisterInitArgs = Decode!(install_args, TextCanisterInitArgs)
        .map_err(|e| format!("dictionary relay decode of install args failed: {e}"))?;
    let analyzer_id = init.analyzer_id.unwrap_or(0);
    // Defensive normalization: admission pins canonical (sorted, deduped) order. The relay
    // re-normalizes so a non-canonical sender cannot change the streamed set.
    let mut kinds: Vec<DictKind> = init.kinds;
    kinds.sort();
    kinds.dedup();
    if !dict_required(analyzer_id, &kinds) {
        return Ok(());
    }
    // Multi-container layout is undecided (plan 0343案b): fail this canister's relay in
    // preflight, BEFORE any text-canister call — a partial single-kind stream followed by
    // failure is prohibited.
    if kinds.len() > 1 {
        return Err(
            "dictionary relay: multi-container layout undecided (kinds.len() > 1)".to_owned(),
        );
    }

    let catalog_key = dict_catalog_key_for_kind(kinds[0]);
    let dict_store = crate::stable::dict_catalog::ProvisionDictCatalogStore::new();
    let entry = dict_store
        .get_entry(&catalog_key)
        .ok_or_else(|| format!("dictionary catalog entry not found: {catalog_key:?}"))?;
    if entry.state != DictCatalogState::Finalized {
        return Err(format!(
            "dictionary catalog entry {catalog_key:?} is not Finalized"
        ));
    }
    let raw_digest = entry
        .raw_digest
        .ok_or_else(|| format!("dictionary catalog entry {catalog_key:?} has no raw digest"))?;
    let raw_len = entry
        .raw_len
        .ok_or_else(|| format!("dictionary catalog entry {catalog_key:?} has no raw length"))?;

    // Re-provision replay: an already-relayed canister is not re-appended.
    let status = dict_relay_status_call(text_canister).await?;
    if status.state == DictState::Finalized && status.digest == Some(raw_digest) {
        return Ok(());
    }

    // Frame i = catalog row i = relay call i (plan 0342): no buffering, no boundary logic.
    // Each frame carries its verified digest for the receiver's pre-decode check, and the
    // declared raw length drives the receiver's bomb gate.
    if entry.per_frame_digests.len() != entry.chunks_received as usize {
        return Err(format!(
            "dictionary catalog entry {catalog_key:?} is inconsistent (per-frame digests != chunks received)"
        ));
    }
    for chunk_index in 0..entry.chunks_received {
        let chunk = dict_store
            .get_chunk(&DictChunkKey {
                catalog_key: catalog_key.clone(),
                chunk_index,
            })
            .ok_or_else(|| {
                format!("dictionary catalog chunk {chunk_index} missing for {catalog_key:?}")
            })?;
        dict_relay_upload_chunk_call(
            text_canister,
            chunk.bytes,
            CompressedDictUpload {
                frame_digest: entry.per_frame_digests[chunk_index as usize],
                raw_len,
            },
        )
        .await?;
    }

    dict_relay_finalize_call(
        text_canister,
        raw_digest,
        CompressedDictFinalize {
            raw_digest,
            raw_len,
        },
    )
    .await?;
    Ok(())
}

/// Install `manifest`'s artifact for one resource into an already-created canister. Returns the
/// artifact's full SHA-256 on success.
async fn install_resource(
    manifest: &ReleaseManifest,
    kind: CanisterKind,
    target_canister_id: Principal,
    install_args: &[u8],
) -> Result<[u8; 32], InstallError> {
    let artifact_store = ProvisionArtifactStore::new();

    let artifact_id = manifest
        .code_artifact(kind)
        .ok_or(InstallError::TargetCanisterKindForbidden(kind))?;

    let metadata = artifact_store
        .get_metadata(artifact_id)
        .ok_or(InstallError::ArtifactNotFound(artifact_id.clone()))?;

    // Re-validate via the durable verified flag (O(1)); avoids re-scanning/re-hashing the chunks.
    if !artifact_store.is_verified(artifact_id) {
        return Err(InstallError::ArtifactNotVerified(artifact_id.clone()));
    }

    // Upload each chunk one at a time, reading it from stable memory immediately before sending.
    // The whole WASM is never materialized as one `Vec<u8>` and no chunk is cloned wholesale.
    let chunk_count = metadata.chunk_hashes.len() as u32;
    let mut chunk_hashes = Vec::with_capacity(chunk_count as usize);
    for i in 0..chunk_count {
        let chunk = artifact_store
            .get_chunk(&ArtifactChunkKey {
                storage_id: metadata.storage_id,
                chunk_index: i,
            })
            .ok_or_else(|| InstallError::ArtifactNotVerified(artifact_id.clone()))?;
        let hash = install_upload_chunk(target_canister_id, chunk.bytes).await?;
        chunk_hashes.push(hash);
    }

    install_chunked_code_call(
        target_canister_id,
        ReleaseInstallMode::Install,
        chunk_hashes,
        metadata.artifact_id.sha256,
        install_args.to_vec(),
    )
    .await?;

    Ok(metadata.artifact_id.sha256)
}

pub(crate) fn query_job_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_store: &DeploymentGrantStore,
    request_id: [u8; 32],
    deployment_id: DeploymentId,
) -> Result<ProvisionJobView, ProvisionQueryError> {
    // Authorized: a grant holder within its scope, or the governance authority. An
    // `OwnDeployment` issuer may read only its own deployment's job view.
    match deployment_store.scope(&caller) {
        Some(crate::types::DeploymentGrantScope::OwnDeployment)
            if deployment_id.as_principal() != caller =>
        {
            return Err(ProvisionQueryError::NotAuthorized);
        }
        Some(_) => {}
        None if authority_governance() == Some(caller) => {}
        None => return Err(ProvisionQueryError::NotAuthorized),
    }
    let record = store
        .get_by_request(&request_id, deployment_id)
        .ok_or(ProvisionQueryError::NotFound)?;
    Ok(build_job_view(&record, caller))
}

pub(crate) fn complete_graph_registration_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_store: &DeploymentGrantStore,
    ack: RouterRegistrationAck,
    now_ns: u64,
) -> Result<RouterRegistrationAckResponse, ProvisionIngressError> {
    // Only a granted issuer completes registration; an own-deployment issuer may only
    // acknowledge its own deployment.
    let Some(scope) = deployment_store.scope(&caller) else {
        return Err(ProvisionIngressError::NotAuthorized);
    };
    if scope == crate::types::DeploymentGrantScope::OwnDeployment
        && ack.deployment_id.as_principal() != caller
    {
        return Err(ProvisionIngressError::NotAuthorized);
    }

    let key = ProvisionJobRequestKey::new(&ack.request_id, ack.deployment_id);
    store
        .complete_graph_registration(&key, now_ns)
        .map_err(|error| match error {
            crate::stable::store::CompleteGraphRegistrationError::NotFound => {
                ProvisionIngressError::NotFound
            }
            crate::stable::store::CompleteGraphRegistrationError::InvalidState => {
                ProvisionIngressError::InvalidState
            }
        })
}

// === delete_resource (ADR 0138) =======================================

/// Stop and delete one add-on canister that this deployment's issuance job installed. The
/// deletion is recorded (`MemoryId` 23) before the first management call and resumes from that
/// record on retry; an already-absent canister counts as deleted. Finishing releases the
/// deleted intent's Map 2/3 rows and removes the canister from every deployment scan.
///
/// The caller is authenticated exactly like a registration ack: a granted issuer, restricted to
/// its own deployment under `OwnDeployment`. Provision owns which canister belongs to which
/// intent, so the request must name the canister a job recorded for that intent, whether the job
/// still awaits its registration ACK or has completed.
pub(crate) async fn delete_resource_with_caller(
    caller: Principal,
    store: &ProvisionJobStore,
    deployment_store: &DeploymentGrantStore,
    req: ResourceDeletionRequest,
    now_ns: u64,
) -> Result<ResourceDeletionResponse, ResourceDeletionError> {
    let Some(scope) = deployment_store.scope(&caller) else {
        return Err(ResourceDeletionError::NotAuthorized);
    };
    if scope == crate::types::DeploymentGrantScope::OwnDeployment
        && req.deployment_id.as_principal() != caller
    {
        return Err(ResourceDeletionError::NotAuthorized);
    }
    match req.logical_resource {
        LogicalResource::PropertyIndex(_)
        | LogicalResource::VectorIndex(_)
        | LogicalResource::TextIndex(_)
        | LogicalResource::Inference => {}
        LogicalResource::GraphShard(_) | LogicalResource::Router => {
            return Err(ResourceDeletionError::UnsupportedResource);
        }
    }

    if let Some(existing) = store.resource_deletion(&req.canister_id) {
        if !existing.matches(req.deployment_id, req.logical_resource) {
            return Err(ResourceDeletionError::Conflict);
        }
        if matches!(existing.state, ResourceDeletionState::Deleted { .. }) {
            return Ok(ResourceDeletionResponse::Replay);
        }
    } else {
        let jobs = store.jobs_issuing(req.deployment_id, req.logical_resource);
        if jobs.is_empty() {
            return Err(ResourceDeletionError::NotFound);
        }
        let job = jobs
            .into_iter()
            .find_map(|(job, canister)| (canister == Some(req.canister_id)).then_some(job))
            .ok_or(ResourceDeletionError::Conflict)?;
        if !matches!(
            job.current_state,
            JobState::RouterRegistrationPending | JobState::Completed
        ) {
            return Err(ResourceDeletionError::InvalidState);
        }
        store.begin_resource_deletion(
            req.canister_id,
            req.deployment_id,
            req.logical_resource,
            now_ns,
        );
    }

    let exists = canister_exists_call(req.canister_id)
        .await
        .map_err(|reason| ResourceDeletionError::ManagementCallFailed { reason })?;
    if exists {
        delete_canister_call(req.canister_id)
            .await
            .map_err(|reason| ResourceDeletionError::ManagementCallFailed { reason })?;
    }
    if store.finish_resource_deletion(req.canister_id, now_ns) {
        Ok(ResourceDeletionResponse::Deleted)
    } else {
        // A concurrent call finished the same deletion while this one awaited.
        Ok(ResourceDeletionResponse::Replay)
    }
}

// === upsert_deployment_grant =========================================

/// Governance-only upsert of a deployment grant: authorize `args.issuer` to request issuance
/// under `args.scope` (`OwnDeployment` for a Router, `Relay` for the Account canister). Idempotent
/// and rewrites the scope. The bootstrap authority singleton must be seeded.
pub(crate) fn upsert_deployment_grant_with_caller(
    caller: Principal,
    args: UpsertDeploymentGrantArgs,
    now_ns: u64,
) -> Result<BootstrapAuthEntry, ProvisionAdminError> {
    use crate::stable::bootstrap_auth::ProvisionBootstrapAuthStore;
    use crate::stable::store::DeploymentGrantStore;

    let auth_store = ProvisionBootstrapAuthStore::new();
    let deployment_store = DeploymentGrantStore::new();

    // The authority must be seeded; only the governance principal may upsert grants.
    let authority = if let Some(record) = auth_store.get_authority() {
        record
    } else {
        let entry = BootstrapAuthEntry {
            caller,
            deployment_id: Some(args.issuer.to_text()),
            action: BootstrapAuthAction::RejectNotSeeded,
            timestamp_ns: now_ns,
        };
        auth_store.put_record(caller, entry);
        return Err(ProvisionAdminError::NoBootstrapAuthority);
    };
    if caller != authority.governance_principal || args.issuer == Principal::anonymous() {
        let entry = BootstrapAuthEntry {
            caller,
            deployment_id: Some(args.issuer.to_text()),
            action: BootstrapAuthAction::RejectUnauthorized,
            timestamp_ns: now_ns,
        };
        auth_store.put_record(caller, entry);
        return Err(ProvisionAdminError::Unauthorized);
    }

    deployment_store.insert_with_scope(args.issuer, args.scope);
    let entry = BootstrapAuthEntry {
        caller,
        deployment_id: Some(args.issuer.to_text()),
        action: BootstrapAuthAction::Upsert,
        timestamp_ns: now_ns,
    };
    auth_store.put_record(caller, entry.clone());
    Ok(entry)
}

// === Artifact catalog handlers (ADR 0036) ======================================

/// Publish immutable artifact metadata. Governance-only.
pub(crate) fn artifact_publish_metadata_with_caller(
    caller: Principal,
    args: ArtifactPublishMetadataArgs,
    now_ns: u64,
) -> Result<ArtifactMetadata, ArtifactError> {
    use crate::stable::bootstrap_auth::ProvisionBootstrapAuthStore;

    let auth_store = ProvisionBootstrapAuthStore::new();
    let authority = auth_store
        .get_authority()
        .ok_or(ArtifactError::Unauthorized)?
        .governance_principal;
    if caller != authority {
        return Err(ArtifactError::Unauthorized);
    }

    // Explicit allowlist; Provision self-upgrade is forbidden.
    if !matches!(
        args.canister_kind,
        CanisterKind::Router
            | CanisterKind::Graph
            | CanisterKind::PropertyIndex
            | CanisterKind::VectorCanister
            | CanisterKind::TextCanister
            | CanisterKind::Inference
            | CanisterKind::EmbeddingModel
    ) {
        return Err(ArtifactError::NotProvision(args.canister_kind));
    }

    // Explicit bounds on identity and payload. These reject a malformed artifact before any
    // stable write, so a huge `byte_length` can never drive a `Vec::with_capacity` allocation.
    if args.semantic_version.len() > MAX_ARTIFACT_SEMANTIC_VERSION_LEN {
        return Err(ArtifactError::SemanticVersionTooLong {
            max: MAX_ARTIFACT_SEMANTIC_VERSION_LEN as u32,
        });
    }
    if args.byte_length > MAX_ARTIFACT_BYTES {
        return Err(ArtifactError::ArtifactTooLarge {
            byte_length: args.byte_length,
            max: MAX_ARTIFACT_BYTES,
        });
    }
    if args.chunk_hashes.is_empty() {
        return Err(ArtifactError::TooManyChunks {
            declared: 0,
            max: MAX_ARTIFACT_CHUNKS,
        });
    }
    if args.chunk_hashes.len() as u32 > MAX_ARTIFACT_CHUNKS {
        return Err(ArtifactError::TooManyChunks {
            declared: args.chunk_hashes.len() as u32,
            max: MAX_ARTIFACT_CHUNKS,
        });
    }

    let artifact_id = ArtifactId::new(args.canister_kind, args.semantic_version, args.sha256);
    let store = ProvisionArtifactStore::new();
    // `storage_id` is assigned by `publish_metadata` (the internal chunk-store prefix).
    let metadata = ArtifactMetadata {
        artifact_id: artifact_id.clone(),
        storage_id: crate::types::ArtifactStorageId(0),
        byte_length: args.byte_length,
        chunk_hashes: args.chunk_hashes,
        created_at_ns: now_ns,
        verification: crate::types::ArtifactVerification::Pending,
    };

    let result = store.publish_metadata(metadata);
    match &result {
        Ok(m) => {
            append_artifact_audit(
                caller,
                ArtifactAuditRow {
                    action: ArtifactAuditAction::PublishArtifact,
                    artifact_id: Some(m.artifact_id.clone()),
                    release_id: None,
                    target_canister: None,
                    outcome: ArtifactAuditOutcome::Success,
                    reason: None,
                },
                now_ns,
            );
        }
        Err(e) => {
            append_artifact_audit(
                caller,
                ArtifactAuditRow {
                    action: ArtifactAuditAction::PublishArtifact,
                    artifact_id: Some(artifact_id),
                    release_id: None,
                    target_canister: None,
                    outcome: if matches!(e, ArtifactError::Unauthorized) {
                        ArtifactAuditOutcome::Rejected
                    } else {
                        ArtifactAuditOutcome::Failed
                    },
                    reason: Some(format!("{e:?}")),
                },
                now_ns,
            );
        }
    }
    result
}

/// Upload one artifact chunk. Governance-only. Verifies per-chunk hash immediately and runs full
/// SHA-256 verification once every declared chunk has been received.
pub(crate) fn artifact_upload_chunk_with_caller(
    caller: Principal,
    args: ArtifactUploadChunkArgs,
    now_ns: u64,
) -> Result<ArtifactUpload, ArtifactError> {
    use crate::stable::bootstrap_auth::ProvisionBootstrapAuthStore;

    let auth_store = ProvisionBootstrapAuthStore::new();
    let authority = if let Some(record) = auth_store.get_authority() {
        record.governance_principal
    } else {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::UploadChunk,
                artifact_id: Some(args.artifact_id.clone()),
                release_id: None,
                target_canister: None,
                outcome: ArtifactAuditOutcome::Rejected,
                reason: Some("bootstrap authority not seeded".to_owned()),
            },
            now_ns,
        );
        return Err(ArtifactError::Unauthorized);
    };
    if caller != authority {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::UploadChunk,
                artifact_id: Some(args.artifact_id.clone()),
                release_id: None,
                target_canister: None,
                outcome: ArtifactAuditOutcome::Rejected,
                reason: Some("caller is not bootstrap governance principal".to_owned()),
            },
            now_ns,
        );
        return Err(ArtifactError::Unauthorized);
    }

    let artifact_store = ProvisionArtifactStore::new();
    let metadata = if let Some(m) = artifact_store.get_metadata(&args.artifact_id) {
        m
    } else {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::UploadChunk,
                artifact_id: Some(args.artifact_id.clone()),
                release_id: None,
                target_canister: None,
                outcome: ArtifactAuditOutcome::Rejected,
                reason: Some("artifact metadata not found".to_owned()),
            },
            now_ns,
        );
        return Err(ArtifactError::UnknownArtifact(Box::new(
            args.artifact_id.clone(),
        )));
    };

    let chunk_count = metadata.chunk_hashes.len() as u32;
    if args.chunk_index >= chunk_count {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::UploadChunk,
                artifact_id: Some(args.artifact_id.clone()),
                release_id: None,
                target_canister: None,
                outcome: ArtifactAuditOutcome::Rejected,
                reason: Some(format!(
                    "chunk index {} out of range (declared {})",
                    args.chunk_index, chunk_count
                )),
            },
            now_ns,
        );
        return Err(ArtifactError::ChunkOutOfRange {
            artifact_id: Box::new(args.artifact_id.clone()),
            chunk_index: args.chunk_index,
            declared: chunk_count,
        });
    }
    let expected_chunk_hash = metadata.chunk_hashes[args.chunk_index as usize];
    if sha256(&args.bytes) != expected_chunk_hash {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::UploadChunk,
                artifact_id: Some(args.artifact_id.clone()),
                release_id: None,
                target_canister: None,
                outcome: ArtifactAuditOutcome::Rejected,
                reason: Some(format!("chunk hash mismatch at index {}", args.chunk_index)),
            },
            now_ns,
        );
        return Err(ArtifactError::ChunkHashMismatch {
            artifact_id: Box::new(args.artifact_id.clone()),
            chunk_index: args.chunk_index,
        });
    }
    // A failed attempt is a diagnostic record, not a terminal identity: discard its progress
    // and staged chunks, then restart from chunk zero.
    if let Some(upload) = artifact_store.get_upload(&args.artifact_id)
        && matches!(upload.state, ArtifactUploadState::Failed { .. })
    {
        artifact_store.reset_upload_for_retry(&args.artifact_id);
    }

    // Derived verified predicate: the durable metadata flag is set once on the final chunk after
    // full SHA-256 verification, so this is O(1) and never re-scans or re-hashes the chunk store.
    if artifact_store.is_verified(&args.artifact_id) {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::UploadChunk,
                artifact_id: Some(args.artifact_id.clone()),
                release_id: None,
                target_canister: None,
                outcome: ArtifactAuditOutcome::Rejected,
                reason: Some("artifact already verified".to_owned()),
            },
            now_ns,
        );
        return Err(ArtifactError::ConflictingMetadata {
            existing: Box::new(args.artifact_id.clone()),
            requested: Box::new(args.artifact_id.clone()),
        });
    }

    // Stage the chunk in region 8.
    let chunk_key = ArtifactChunkKey {
        storage_id: metadata.storage_id,
        chunk_index: args.chunk_index,
    };
    artifact_store.put_chunk(chunk_key, ArtifactChunk { bytes: args.bytes });

    // Update mutable upload progress in region 7.
    let mut upload = artifact_store.get_or_create_upload(&args.artifact_id, now_ns);
    upload.received_chunks.insert(args.chunk_index);

    if upload.received_chunks.len() < metadata.chunk_hashes.len() {
        upload.state = ArtifactUploadState::Receiving;
        artifact_store.put_upload(&args.artifact_id, upload.clone());
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::UploadChunk,
                artifact_id: Some(args.artifact_id.clone()),
                release_id: None,
                target_canister: None,
                outcome: ArtifactAuditOutcome::Success,
                reason: None,
            },
            now_ns,
        );
        return Ok(upload);
    }

    // All chunks received: run full SHA-256 verification, streaming each chunk through the hasher
    // so the whole WASM is never materialized as a single `Vec<u8>`.
    upload.state = ArtifactUploadState::Verifying;
    artifact_store.put_upload(&args.artifact_id, upload.clone());

    let mut hasher = sha2::Sha256::new();
    let mut stream_ok = true;
    for i in 0..chunk_count {
        let key = ArtifactChunkKey {
            storage_id: metadata.storage_id,
            chunk_index: i,
        };
        if let Some(chunk) = artifact_store.get_chunk(&key) {
            hasher.update(&chunk.bytes);
        } else {
            stream_ok = false;
            break;
        }
    }
    if !stream_ok {
        // A chunk is missing after we just staged all of them: treat as verification failure.
        artifact_store.remove_all_chunks(metadata.storage_id);
        let reason = "chunk store incomplete during verification".to_owned();
        upload.state = ArtifactUploadState::Failed {
            reason: reason.clone(),
        };
        artifact_store.put_upload(&args.artifact_id, upload.clone());
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::VerifyArtifact,
                artifact_id: Some(args.artifact_id.clone()),
                release_id: None,
                target_canister: None,
                outcome: ArtifactAuditOutcome::Failed,
                reason: Some(reason),
            },
            now_ns,
        );
        return Err(ArtifactError::FullSha256Mismatch {
            artifact_id: Box::new(args.artifact_id.clone()),
            actual: [0u8; 32],
        });
    }

    let full_sha: [u8; 32] = hasher.finalize().into();
    if full_sha != metadata.artifact_id.sha256 {
        // Verification failure: remove all staged chunks and mark upload Failed.
        artifact_store.remove_all_chunks(metadata.storage_id);
        let reason = format!(
            "full SHA-256 mismatch: expected {}, got {}",
            hex_string(&metadata.artifact_id.sha256),
            hex_string(&full_sha)
        );
        upload.state = ArtifactUploadState::Failed {
            reason: reason.clone(),
        };
        artifact_store.put_upload(&args.artifact_id, upload.clone());
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::VerifyArtifact,
                artifact_id: Some(args.artifact_id.clone()),
                release_id: None,
                target_canister: None,
                outcome: ArtifactAuditOutcome::Failed,
                reason: Some(reason),
            },
            now_ns,
        );
        return Err(ArtifactError::FullSha256Mismatch {
            artifact_id: Box::new(args.artifact_id.clone()),
            actual: full_sha,
        });
    }

    // Verification success: persist the verified flag, promote region 8 chunks to verified
    // canonical, and reclaim region 7.
    artifact_store.mark_verified(&args.artifact_id);
    upload.state = ArtifactUploadState::Verified {
        verified_at_ns: now_ns,
    };
    upload.verified_at_ns = Some(now_ns);
    artifact_store.remove_upload(&args.artifact_id);
    append_artifact_audit(
        caller,
        ArtifactAuditRow {
            action: ArtifactAuditAction::UploadChunk,
            artifact_id: Some(args.artifact_id.clone()),
            release_id: None,
            target_canister: None,
            outcome: ArtifactAuditOutcome::Success,
            reason: None,
        },
        now_ns,
    );
    append_artifact_audit(
        caller,
        ArtifactAuditRow {
            action: ArtifactAuditAction::VerifyArtifact,
            artifact_id: Some(args.artifact_id.clone()),
            release_id: None,
            target_canister: None,
            outcome: ArtifactAuditOutcome::Success,
            reason: None,
        },
        now_ns,
    );
    Ok(upload)
}

/// Query the current mutable upload state. Any caller.
pub(crate) fn artifact_get_status(artifact_id: ArtifactId) -> Option<ArtifactUpload> {
    let store = ProvisionArtifactStore::new();
    store.get_upload(&artifact_id)
}

// === Dictionary catalog handlers (plan 0335 todo 1) ==========================

/// Governance/bootstrap-authority guard for dictionary catalog admin endpoints, mirroring
/// the artifact upload precedent (ADR 0087). Provision's own controller identity is not
/// consulted: this canister's admin plane is the seeded governance principal.
fn require_dict_catalog_authority(caller: Principal) -> Result<(), DictCatalogError> {
    use crate::stable::bootstrap_auth::ProvisionBootstrapAuthStore;
    let auth_store = ProvisionBootstrapAuthStore::new();
    match auth_store.get_authority() {
        Some(record) if record.governance_principal == caller => Ok(()),
        _ => Err(DictCatalogError::Unauthorized),
    }
}

fn append_dict_catalog_audit(
    caller: Principal,
    action: DictCatalogAuditAction,
    key: Option<DictCatalogKey>,
    outcome: ArtifactAuditOutcome,
    reason: Option<String>,
    timestamp_ns: u64,
) {
    use crate::stable::dict_catalog::ProvisionDictCatalogStore;
    ProvisionDictCatalogStore::new().append_audit_entry(DictCatalogAuditEntry {
        caller,
        action,
        key,
        outcome,
        reason,
        timestamp_ns,
    });
}

fn dict_catalog_status(entry: &DictCatalogEntry) -> DictCatalogStatus {
    DictCatalogStatus {
        key: entry.key.clone(),
        state: entry.state.clone(),
        chunks_received: entry.chunks_received,
        compressed_len: entry.compressed_len,
        per_frame_digests: entry.per_frame_digests.clone(),
        raw_digest: entry.raw_digest,
        raw_len: entry.raw_len,
    }
}

/// Append one compressed zstd frame to a dictionary catalog entry. Governance-only.
/// Append-only semantics: frames must arrive in order; each frame is digest-verified on
/// arrival (`xxh3_128` over the bytes must equal `args.frame_digest` — plan 0342 per-frame
/// verification), so finalize never re-hashes the stream. A replay of an already-received
/// frame is idempotent only when the bytes match the stored row exactly.
pub(crate) fn admin_upload_dict_catalog_chunk_with_caller(
    caller: Principal,
    args: DictCatalogUploadChunkArgs,
    now_ns: u64,
) -> Result<DictCatalogStatus, DictCatalogError> {
    use crate::stable::dict_catalog::ProvisionDictCatalogStore;

    if let Err(e) = require_dict_catalog_authority(caller) {
        append_dict_catalog_audit(
            caller,
            DictCatalogAuditAction::UploadChunk,
            Some(args.key.clone()),
            ArtifactAuditOutcome::Rejected,
            Some("caller is not the governance principal".to_owned()),
            now_ns,
        );
        return Err(e);
    }
    if args.key.kind.len() > MAX_DICT_CATALOG_ID_LEN
        || args.key.version.len() > MAX_DICT_CATALOG_ID_LEN
    {
        append_dict_catalog_audit(
            caller,
            DictCatalogAuditAction::UploadChunk,
            Some(args.key.clone()),
            ArtifactAuditOutcome::Rejected,
            Some("catalog identifier too long".to_owned()),
            now_ns,
        );
        return Err(DictCatalogError::IdentifierTooLong {
            max: MAX_DICT_CATALOG_ID_LEN as u32,
        });
    }
    if args.bytes.is_empty() {
        append_dict_catalog_audit(
            caller,
            DictCatalogAuditAction::UploadChunk,
            Some(args.key.clone()),
            ArtifactAuditOutcome::Rejected,
            Some("empty chunk".to_owned()),
            now_ns,
        );
        return Err(DictCatalogError::EmptyChunk);
    }
    // Frame i = catalog row i = relay call i: the row cap is the kernel relay cap (SSOT).
    if args.bytes.len() > MAX_DICT_COMPRESSED_CHUNK_BYTES {
        append_dict_catalog_audit(
            caller,
            DictCatalogAuditAction::UploadChunk,
            Some(args.key.clone()),
            ArtifactAuditOutcome::Rejected,
            Some("frame exceeds the relay cap".to_owned()),
            now_ns,
        );
        return Err(DictCatalogError::ChunkTooLarge {
            len: args.bytes.len() as u64,
            max: MAX_DICT_COMPRESSED_CHUNK_BYTES as u32,
        });
    }
    // Plan 0342 per-frame verification: reject a frame whose bytes do not hash to the
    // declared digest BEFORE any state change (this call only fails; the entry is intact).
    if xxhash_rust::xxh3::xxh3_128(&args.bytes) != args.frame_digest {
        append_dict_catalog_audit(
            caller,
            DictCatalogAuditAction::UploadChunk,
            Some(args.key.clone()),
            ArtifactAuditOutcome::Rejected,
            Some("frame digest mismatch".to_owned()),
            now_ns,
        );
        return Err(DictCatalogError::ChunkDigestMismatch {
            chunk_index: args.chunk_index,
        });
    }

    let store = ProvisionDictCatalogStore::new();
    let chunk_key = DictChunkKey {
        catalog_key: args.key.clone(),
        chunk_index: args.chunk_index,
    };
    match store.get_entry(&args.key) {
        None => {
            if args.chunk_index != 0 {
                append_dict_catalog_audit(
                    caller,
                    DictCatalogAuditAction::UploadChunk,
                    Some(args.key.clone()),
                    ArtifactAuditOutcome::Rejected,
                    Some("first chunk must be index 0".to_owned()),
                    now_ns,
                );
                return Err(DictCatalogError::ChunkOutOfOrder {
                    expected_chunk_index: 0,
                    received: args.chunk_index,
                });
            }
            if args.bytes.len() as u64 > MAX_DICT_CATALOG_COMPRESSED_BYTES {
                append_dict_catalog_audit(
                    caller,
                    DictCatalogAuditAction::UploadChunk,
                    Some(args.key.clone()),
                    ArtifactAuditOutcome::Rejected,
                    Some("compressed stream exceeds cap".to_owned()),
                    now_ns,
                );
                return Err(DictCatalogError::CompressedTooLarge {
                    len: args.bytes.len() as u64,
                    max: MAX_DICT_CATALOG_COMPRESSED_BYTES,
                });
            }
            let entry = DictCatalogEntry {
                key: args.key.clone(),
                state: DictCatalogState::Uploading,
                chunks_received: 1,
                compressed_len: args.bytes.len() as u64,
                per_frame_digests: vec![args.frame_digest],
                raw_digest: None,
                raw_len: None,
                started_at_ns: now_ns,
                finalized_at_ns: None,
            };
            store.put_chunk(chunk_key, DictChunk { bytes: args.bytes });
            store.put_entry(entry);
            let entry = store.get_entry(&args.key).expect("entry just inserted");
            append_dict_catalog_audit(
                caller,
                DictCatalogAuditAction::UploadChunk,
                Some(args.key),
                ArtifactAuditOutcome::Success,
                None,
                now_ns,
            );
            Ok(dict_catalog_status(&entry))
        }
        Some(entry) => {
            if args.chunk_index < entry.chunks_received {
                // Replay of an already-received chunk: idempotent only when bytes match.
                let replay_ok = matches!(store.get_chunk(&chunk_key), Some(stored) if stored.bytes == args.bytes);
                if replay_ok {
                    return Ok(dict_catalog_status(&entry));
                }
                append_dict_catalog_audit(
                    caller,
                    DictCatalogAuditAction::UploadChunk,
                    Some(args.key.clone()),
                    ArtifactAuditOutcome::Rejected,
                    Some("chunk replay bytes mismatch".to_owned()),
                    now_ns,
                );
                return Err(DictCatalogError::ChunkReplayMismatch {
                    chunk_index: args.chunk_index,
                });
            }
            if args.chunk_index > entry.chunks_received {
                append_dict_catalog_audit(
                    caller,
                    DictCatalogAuditAction::UploadChunk,
                    Some(args.key.clone()),
                    ArtifactAuditOutcome::Rejected,
                    Some("chunk out of order".to_owned()),
                    now_ns,
                );
                return Err(DictCatalogError::ChunkOutOfOrder {
                    expected_chunk_index: entry.chunks_received,
                    received: args.chunk_index,
                });
            }
            if matches!(entry.state, DictCatalogState::Finalized) {
                append_dict_catalog_audit(
                    caller,
                    DictCatalogAuditAction::UploadChunk,
                    Some(args.key.clone()),
                    ArtifactAuditOutcome::Rejected,
                    Some("entry already finalized".to_owned()),
                    now_ns,
                );
                return Err(DictCatalogError::AlreadyFinalized(args.key));
            }
            let new_len = entry.compressed_len + args.bytes.len() as u64;
            if new_len > MAX_DICT_CATALOG_COMPRESSED_BYTES {
                append_dict_catalog_audit(
                    caller,
                    DictCatalogAuditAction::UploadChunk,
                    Some(args.key.clone()),
                    ArtifactAuditOutcome::Rejected,
                    Some("compressed stream exceeds cap".to_owned()),
                    now_ns,
                );
                return Err(DictCatalogError::CompressedTooLarge {
                    len: new_len,
                    max: MAX_DICT_CATALOG_COMPRESSED_BYTES,
                });
            }
            let mut entry = entry;
            entry.chunks_received += 1;
            entry.compressed_len = new_len;
            entry.per_frame_digests.push(args.frame_digest);
            store.put_chunk(chunk_key, DictChunk { bytes: args.bytes });
            store.put_entry(entry);
            let entry = store.get_entry(&args.key).expect("entry just updated");
            append_dict_catalog_audit(
                caller,
                DictCatalogAuditAction::UploadChunk,
                Some(args.key),
                ArtifactAuditOutcome::Success,
                None,
                now_ns,
            );
            Ok(dict_catalog_status(&entry))
        }
    }
}

/// Finalize a dictionary catalog entry. The former whole-stream compressed re-hash is gone
/// (plan 0342): every frame was digest-verified at upload time, so finalize only checks the
/// entry invariant (per-frame digest count == `chunks_received`) and pins the uploader-supplied
/// raw metadata, flipping Uploading -> Finalized. Exact replay of an already-finalized entry
/// with identical metadata is idempotent; any mismatch is fail-closed with no state change.
/// Provision never decompresses: the raw digest is pinned as metadata only.
pub(crate) fn admin_finalize_dict_catalog_with_caller(
    caller: Principal,
    args: DictCatalogFinalizeArgs,
    now_ns: u64,
) -> Result<DictCatalogStatus, DictCatalogError> {
    use crate::stable::dict_catalog::ProvisionDictCatalogStore;

    if let Err(e) = require_dict_catalog_authority(caller) {
        append_dict_catalog_audit(
            caller,
            DictCatalogAuditAction::Finalize,
            Some(args.key.clone()),
            ArtifactAuditOutcome::Rejected,
            Some("caller is not the governance principal".to_owned()),
            now_ns,
        );
        return Err(e);
    }
    if args.raw_len == 0 {
        append_dict_catalog_audit(
            caller,
            DictCatalogAuditAction::Finalize,
            Some(args.key.clone()),
            ArtifactAuditOutcome::Rejected,
            Some("raw_len must be non-zero".to_owned()),
            now_ns,
        );
        return Err(DictCatalogError::InvalidRawLen);
    }

    let store = ProvisionDictCatalogStore::new();
    let entry = if let Some(entry) = store.get_entry(&args.key) {
        entry
    } else {
        append_dict_catalog_audit(
            caller,
            DictCatalogAuditAction::Finalize,
            Some(args.key.clone()),
            ArtifactAuditOutcome::Rejected,
            Some("catalog entry not found".to_owned()),
            now_ns,
        );
        return Err(DictCatalogError::NotFound(args.key));
    };

    if matches!(entry.state, DictCatalogState::Finalized) {
        if entry.raw_digest == Some(args.raw_digest) && entry.raw_len == Some(args.raw_len) {
            return Ok(dict_catalog_status(&entry));
        }
        append_dict_catalog_audit(
            caller,
            DictCatalogAuditAction::Finalize,
            Some(args.key.clone()),
            ArtifactAuditOutcome::Rejected,
            Some("finalize replay metadata mismatch".to_owned()),
            now_ns,
        );
        return Err(DictCatalogError::ReplayMismatch);
    }

    // Entry invariant: every appended frame carries its verified digest. A mismatch means
    // the entry was corrupted after upload (impossible through the ingress path) — fail
    // closed without any state change.
    if entry.per_frame_digests.len() != entry.chunks_received as usize || entry.chunks_received == 0
    {
        append_dict_catalog_audit(
            caller,
            DictCatalogAuditAction::Finalize,
            Some(args.key.clone()),
            ArtifactAuditOutcome::Rejected,
            Some("per-frame digest count mismatch".to_owned()),
            now_ns,
        );
        return Err(DictCatalogError::FrameDigestIncomplete);
    }

    let mut entry = entry;
    entry.state = DictCatalogState::Finalized;
    entry.raw_digest = Some(args.raw_digest);
    entry.raw_len = Some(args.raw_len);
    entry.finalized_at_ns = Some(now_ns);
    store.put_entry(entry);
    let entry = store.get_entry(&args.key).expect("entry just updated");
    append_dict_catalog_audit(
        caller,
        DictCatalogAuditAction::Finalize,
        Some(args.key),
        ArtifactAuditOutcome::Success,
        None,
        now_ns,
    );
    Ok(dict_catalog_status(&entry))
}

/// Query the dictionary catalog status. Any caller (read-only).
pub(crate) fn admin_get_dict_catalog_status(key: DictCatalogKey) -> Option<DictCatalogStatus> {
    use crate::stable::dict_catalog::ProvisionDictCatalogStore;
    ProvisionDictCatalogStore::new()
        .get_entry(&key)
        .map(|entry| dict_catalog_status(&entry))
}

// === Release manifest + active release handlers (ADR 0036) ====================

fn require_bootstrap_authority(caller: Principal) -> Result<Principal, ReleaseError> {
    use crate::stable::bootstrap_auth::ProvisionBootstrapAuthStore;

    let auth_store = ProvisionBootstrapAuthStore::new();
    let authority = auth_store
        .get_authority()
        .ok_or(ReleaseError::NoBootstrapAuthority)?
        .governance_principal;
    if caller != authority {
        return Err(ReleaseError::Unauthorized);
    }
    Ok(authority)
}

/// Canonicalize a `Vec<ArtifactId>` into the release manifest: one artifact per code kind
/// ([`CanisterKind::CODE`]) and at most one embedding model.
fn build_release_manifest(
    release_id: ReleaseId,
    artifact_ids: Vec<ArtifactId>,
    artifact_store: &ProvisionArtifactStore,
) -> Result<ReleaseManifest, ReleaseError> {
    let code_kinds = CanisterKind::CODE.len();
    if artifact_ids.len() != code_kinds && artifact_ids.len() != code_kinds + 1 {
        return Err(ReleaseError::IncompleteManifest {
            release_id,
            missing: vec![],
        });
    }

    use std::collections::BTreeMap;
    let mut by_kind: BTreeMap<CanisterKind, ArtifactId> = BTreeMap::new();
    for artifact_id in &artifact_ids {
        if artifact_store.get_metadata(artifact_id).is_none() {
            return Err(ReleaseError::ArtifactNotFound(artifact_id.clone()));
        }
        if let Some(existing) = by_kind.insert(artifact_id.canister_kind, artifact_id.clone()) {
            return Err(ReleaseError::NotUniquePerKind {
                release_id: release_id.clone(),
                kind: artifact_id.canister_kind,
                conflicting: vec![existing, artifact_id.clone()],
            });
        }
    }

    let missing: Vec<ArtifactId> = CanisterKind::CODE
        .into_iter()
        .filter(|kind| !by_kind.contains_key(kind))
        .map(|kind| ArtifactId::new(kind, String::new(), [0u8; 32]))
        .collect();
    if !missing.is_empty() {
        return Err(ReleaseError::IncompleteManifest {
            release_id,
            missing,
        });
    }
    let embedding_model_artifact = by_kind.remove(&CanisterKind::EmbeddingModel);
    if let Some(artifact_id) = &embedding_model_artifact
        && embedding_model::embedding_model_of(artifact_id).is_none()
    {
        return Err(ReleaseError::UnknownEmbeddingModel(artifact_id.clone()));
    }

    Ok(ReleaseManifest {
        release_id,
        router_artifact: by_kind.remove(&CanisterKind::Router).unwrap(),
        graph_artifact: by_kind.remove(&CanisterKind::Graph).unwrap(),
        property_index_artifact: by_kind.remove(&CanisterKind::PropertyIndex).unwrap(),
        vector_canister_artifact: by_kind.remove(&CanisterKind::VectorCanister).unwrap(),
        text_canister_artifact: by_kind.remove(&CanisterKind::TextCanister).unwrap(),
        inference_artifact: by_kind.remove(&CanisterKind::Inference).unwrap(),
        embedding_model_artifact,
    })
}

/// Publish an immutable release manifest. Governance-only.
pub(crate) fn release_publish_with_caller(
    caller: Principal,
    args: ReleasePublishArgs,
    _now_ns: u64,
) -> Result<ReleaseManifest, ReleaseError> {
    if let Err(e) = require_bootstrap_authority(caller) {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::PublishRelease,
                artifact_id: None,
                release_id: Some(args.release_id.clone()),
                target_canister: None,
                outcome: ArtifactAuditOutcome::Rejected,
                reason: Some(format!("{e:?}")),
            },
            _now_ns,
        );
        return Err(e);
    }

    let artifact_store = ProvisionArtifactStore::new();
    let manifest =
        match build_release_manifest(args.release_id.clone(), args.artifact_ids, &artifact_store) {
            Ok(m) => m,
            Err(e) => {
                append_artifact_audit(
                    caller,
                    ArtifactAuditRow {
                        action: ArtifactAuditAction::PublishRelease,
                        artifact_id: None,
                        release_id: Some(args.release_id.clone()),
                        target_canister: None,
                        outcome: ArtifactAuditOutcome::Rejected,
                        reason: Some(format!("{e:?}")),
                    },
                    _now_ns,
                );
                return Err(e);
            }
        };

    let release_store = ProvisionReleaseStore::new();
    let result = release_store.publish_manifest(manifest);
    match &result {
        Ok(m) => {
            append_artifact_audit(
                caller,
                ArtifactAuditRow {
                    action: ArtifactAuditAction::PublishRelease,
                    artifact_id: None,
                    release_id: Some(m.release_id.clone()),
                    target_canister: None,
                    outcome: ArtifactAuditOutcome::Success,
                    reason: None,
                },
                _now_ns,
            );
        }
        Err(e) => {
            append_artifact_audit(
                caller,
                ArtifactAuditRow {
                    action: ArtifactAuditAction::PublishRelease,
                    artifact_id: None,
                    release_id: Some(args.release_id),
                    target_canister: None,
                    outcome: ArtifactAuditOutcome::Rejected,
                    reason: Some(format!("{e:?}")),
                },
                _now_ns,
            );
        }
    }
    result
}

/// Atomically activate a release after re-validating its artifacts. Governance-only.
pub(crate) fn release_activate_with_caller(
    caller: Principal,
    args: ReleaseActivateArgs,
    now_ns: u64,
) -> Result<ReleaseActivateResult, ReleaseError> {
    if let Err(e) = require_bootstrap_authority(caller) {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::ActivateRelease,
                artifact_id: None,
                release_id: Some(args.release_id.clone()),
                target_canister: None,
                outcome: ArtifactAuditOutcome::Rejected,
                reason: Some(format!("{e:?}")),
            },
            now_ns,
        );
        return Err(e);
    }

    let release_store = ProvisionReleaseStore::new();
    let manifest = if let Some(m) = release_store.get_manifest(&args.release_id) {
        m
    } else {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::ActivateRelease,
                artifact_id: None,
                release_id: Some(args.release_id.clone()),
                target_canister: None,
                outcome: ArtifactAuditOutcome::Rejected,
                reason: Some("release manifest not found".to_owned()),
            },
            now_ns,
        );
        return Err(ReleaseError::UnknownRelease(args.release_id.clone()));
    };

    // Re-validate every referenced artifact against the derived verified predicate.
    let artifact_store = ProvisionArtifactStore::new();
    let slots = CanisterKind::CODE
        .into_iter()
        .filter_map(|kind| {
            manifest
                .code_artifact(kind)
                .map(|artifact_id| (kind, artifact_id))
        })
        .chain(
            manifest
                .embedding_model_artifact
                .as_ref()
                .map(|artifact_id| (CanisterKind::EmbeddingModel, artifact_id)),
        );
    for (slot_kind, artifact_id) in slots {
        if artifact_id.canister_kind != slot_kind {
            append_artifact_audit(
                caller,
                ArtifactAuditRow {
                    action: ArtifactAuditAction::ActivateRelease,
                    artifact_id: Some((*artifact_id).clone()),
                    release_id: Some(manifest.release_id.clone()),
                    target_canister: None,
                    outcome: ArtifactAuditOutcome::Rejected,
                    reason: Some(format!(
                        "forbidden canister kind: {:?}",
                        artifact_id.canister_kind
                    )),
                },
                now_ns,
            );
            return Err(ReleaseError::ProvisionKindForbidden((*artifact_id).clone()));
        }
        if artifact_store.get_metadata(artifact_id).is_none() {
            append_artifact_audit(
                caller,
                ArtifactAuditRow {
                    action: ArtifactAuditAction::ActivateRelease,
                    artifact_id: Some((*artifact_id).clone()),
                    release_id: Some(manifest.release_id.clone()),
                    target_canister: None,
                    outcome: ArtifactAuditOutcome::Rejected,
                    reason: Some("artifact metadata not found".to_owned()),
                },
                now_ns,
            );
            return Err(ReleaseError::ArtifactNotFound((*artifact_id).clone()));
        }

        // Re-validate via the durable verified flag (set once on the final upload chunk after full
        // SHA-256 verification). This is O(1) and avoids re-reading/re-hashing the whole artifact.
        if !artifact_store.is_verified(artifact_id) {
            append_artifact_audit(
                caller,
                ArtifactAuditRow {
                    action: ArtifactAuditAction::ActivateRelease,
                    artifact_id: Some((*artifact_id).clone()),
                    release_id: Some(manifest.release_id.clone()),
                    target_canister: None,
                    outcome: ArtifactAuditOutcome::Rejected,
                    reason: Some("artifact chunks missing or incomplete".to_owned()),
                },
                now_ns,
            );
            return Err(ReleaseError::ArtifactNotVerified((*artifact_id).clone()));
        }
    }

    let previous_release_id = release_store.get_active();
    release_store.set_active(args.release_id.clone());

    let result = ReleaseActivateResult {
        release_id: args.release_id,
        activated_at_ns: now_ns,
        previous_release_id,
    };
    append_artifact_audit(
        caller,
        ArtifactAuditRow {
            action: ArtifactAuditAction::ActivateRelease,
            artifact_id: None,
            release_id: Some(result.release_id.clone()),
            target_canister: None,
            outcome: ArtifactAuditOutcome::Success,
            reason: None,
        },
        now_ns,
    );
    Ok(result)
}

/// Read the active release id, if any. Any caller.
pub(crate) fn release_get_active() -> Option<ReleaseActivateResult> {
    let release_store = ProvisionReleaseStore::new();
    release_store
        .get_active()
        .map(|release_id| ReleaseActivateResult {
            release_id,
            activated_at_ns: 0,
            previous_release_id: None,
        })
}

/// Return the artifact audit history for the caller. Governance-only.
pub(crate) fn artifact_audit_history_with_caller(
    caller: Principal,
) -> Result<Vec<ArtifactAuditEntry>, ArtifactError> {
    use crate::stable::bootstrap_auth::ProvisionBootstrapAuthStore;

    let auth_store = ProvisionBootstrapAuthStore::new();
    let authority = auth_store
        .get_authority()
        .ok_or(ArtifactError::Unauthorized)?
        .governance_principal;
    if caller != authority {
        return Err(ArtifactError::Unauthorized);
    }
    Ok(ProvisionArtifactStore::new().audit_history(caller))
}

// === Release install handler (ADR 0036) ====================

const MAX_INSTALL_CHUNK_BYTES: usize = 1024 * 1024;

#[cfg(test)]
thread_local! {
    static FORCE_CLEANUP_ERROR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn set_force_cleanup_error_for_test(value: bool) {
    FORCE_CLEANUP_ERROR.with(|flag| flag.set(value));
}

#[cfg(test)]
thread_local! {
    /// Canisters the native `canister_exists_call` fake reports as already gone.
    static ABSENT_CANISTERS: std::cell::RefCell<BTreeSet<Principal>> =
        const { std::cell::RefCell::new(BTreeSet::new()) };
    /// Canisters the native `delete_canister_call` fake was asked to delete, in call order.
    static DELETED_CANISTERS: std::cell::RefCell<Vec<Principal>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) fn set_canister_absent_for_test(canister: Principal) {
    ABSENT_CANISTERS.with_borrow_mut(|absent| absent.insert(canister));
}

#[cfg(test)]
pub(crate) fn deleted_canisters_for_test() -> Vec<Principal> {
    DELETED_CANISTERS.with_borrow(Clone::clone)
}

#[cfg(test)]
pub(crate) fn reset_management_fakes_for_test() {
    ABSENT_CANISTERS.with_borrow_mut(BTreeSet::clear);
    DELETED_CANISTERS.with_borrow_mut(Vec::clear);
    set_force_cleanup_error_for_test(false);
}

// A newly created canister starts with no cycles after the management-canister creation fee is
// charged. Keep a bounded install budget on the target so its first memory growth and install can
// complete. The amount is intentionally local to this deployment step; there is no durable per-step
// cycle reservation (admission is charged against prepaid deployment credit instead).
const INITIAL_CANISTER_CYCLES: u128 = 1_000_000_000_000;

#[inline]
const fn initial_canister_cycles() -> u128 {
    INITIAL_CANISTER_CYCLES
}

/// The controller a deployment record contributes to every provisioned canister. Managed uses the
/// operator snapshot; `SelfCustody` uses the owner. The singleton invariant is checked by the store;
/// a record that violates it is rejected here rather than producing a governance-controlled child.
fn deployment_controller(record: &DeploymentRecord) -> Option<Principal> {
    match record.controller_mode {
        ControllerMode::Managed => record.operator,
        ControllerMode::SelfCustody => Some(record.owner),
    }
}

/// One place that builds the controller set: Provision always co-controls, the deployment
/// contributes exactly one controller, and an optional extra (Router for inference) is added
/// without duplicates.
fn canister_controllers(
    self_id: Principal,
    deployment_controller: Principal,
    extra_controller: Option<Principal>,
) -> Vec<Principal> {
    let mut controllers = vec![self_id, deployment_controller];
    if let Some(extra) = extra_controller
        && !controllers.contains(&extra)
    {
        controllers.push(extra);
    }
    controllers
}

/// Create a canister with controllers `[Provision, deployment_controller]` plus an optional extra
/// controller (the requesting Router for the deployment inference canister). Returns the new
/// canister id.
/// On wasm this calls the IC management canister; on native (unit tests) it synthesizes a
/// deterministic principal so the state machine can be exercised without a management call.
#[cfg(target_family = "wasm")]
async fn create_canister_call(
    deployment_controller: Principal,
    extra_controller: Option<Principal>,
) -> Option<Principal> {
    use ic_cdk_management_canister::{
        CanisterSettings, CreateCanisterArgs, create_canister_with_extra_cycles,
    };
    let controllers = canister_controllers(
        ic_cdk::api::canister_self(),
        deployment_controller,
        extra_controller,
    );
    let args = CreateCanisterArgs {
        settings: Some(CanisterSettings {
            controllers: Some(controllers),
            ..CanisterSettings::default()
        }),
    };
    match create_canister_with_extra_cycles(&args, initial_canister_cycles()).await {
        Ok(id) => Some(id.canister_id),
        Err(_) => None,
    }
}

#[cfg(not(target_family = "wasm"))]
async fn create_canister_call(
    _deployment_controller: Principal,
    _extra_controller: Option<Principal>,
) -> Option<Principal> {
    static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let mut bytes = [0u8; 29];
    bytes[..4].copy_from_slice(&n.to_le_bytes());
    Some(Principal::from_slice(&bytes))
}

#[cfg(target_family = "wasm")]
async fn install_upload_chunk(
    target_canister_id: Principal,
    chunk_bytes: Vec<u8>,
) -> Result<Vec<u8>, InstallError> {
    if chunk_bytes.len() > MAX_INSTALL_CHUNK_BYTES {
        return Err(InstallError::ManagementCanisterCallFailed(format!(
            "chunk exceeds {MAX_INSTALL_CHUNK_BYTES} bytes"
        )));
    }
    use ic_cdk_management_canister::{UploadChunkArgs, upload_chunk};
    let arg = UploadChunkArgs {
        canister_id: target_canister_id,
        chunk: chunk_bytes,
    };
    match upload_chunk(&arg).await {
        Ok(result) => Ok(result.hash),
        Err(err) => Err(InstallError::ManagementCanisterCallFailed(format!(
            "upload_chunk: {err:?}"
        ))),
    }
}

#[cfg(not(target_family = "wasm"))]
async fn install_upload_chunk(
    _target_canister_id: Principal,
    chunk_bytes: Vec<u8>,
) -> Result<Vec<u8>, InstallError> {
    if chunk_bytes.len() > MAX_INSTALL_CHUNK_BYTES {
        return Err(InstallError::ManagementCanisterCallFailed(format!(
            "chunk exceeds {MAX_INSTALL_CHUNK_BYTES} bytes"
        )));
    }
    Ok(sha256(&chunk_bytes).to_vec())
}

#[cfg(target_family = "wasm")]
async fn install_chunked_code_call(
    target_canister_id: Principal,
    mode: ReleaseInstallMode,
    chunk_hashes: Vec<Vec<u8>>,
    wasm_module_hash: [u8; 32],
    install_args: Vec<u8>,
) -> Result<(), InstallError> {
    use ic_cdk_management_canister::{
        CanisterInstallMode, ChunkHash, InstallChunkedCodeArgs, install_chunked_code,
    };
    let arg = InstallChunkedCodeArgs {
        mode: match mode {
            ReleaseInstallMode::Install => CanisterInstallMode::Install,
            ReleaseInstallMode::Upgrade => CanisterInstallMode::Upgrade(None),
        },
        target_canister: target_canister_id,
        store_canister: Some(target_canister_id),
        chunk_hashes_list: chunk_hashes
            .into_iter()
            .map(|h| ChunkHash { hash: h })
            .collect(),
        wasm_module_hash: wasm_module_hash.to_vec(),
        arg: install_args,
    };
    match install_chunked_code(&arg).await {
        Ok(()) => Ok(()),
        Err(err) => Err(InstallError::ManagementCanisterCallFailed(format!(
            "install_chunked_code: {err:?}"
        ))),
    }
}

#[cfg(not(target_family = "wasm"))]
async fn install_chunked_code_call(
    _target_canister_id: Principal,
    _mode: ReleaseInstallMode,
    _chunk_hashes: Vec<Vec<u8>>,
    _wasm_module_hash: [u8; 32],
    _install_args: Vec<u8>,
) -> Result<(), InstallError> {
    Ok(())
}

/// Drop an embedding image from a deployment's Inference canister (ADR 0155). Governance-only.
/// The Router is asked first: an image that a vector index still embeds its text queries with is
/// refused, as is the Inference canister's default image.
pub(crate) async fn embedding_model_retire_with_caller(
    caller: Principal,
    args: EmbeddingModelRetireArgs,
    now_ns: u64,
) -> Result<(), InstallError> {
    use crate::stable::bootstrap_auth::ProvisionBootstrapAuthStore;

    let reject = |outcome: ArtifactAuditOutcome, reason: String| {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::RetireEmbeddingModel,
                artifact_id: None,
                release_id: None,
                target_canister: Some(args.inference_canister_id),
                outcome,
                reason: Some(reason),
            },
            now_ns,
        );
    };
    let Some(authority) = ProvisionBootstrapAuthStore::new().get_authority() else {
        reject(
            ArtifactAuditOutcome::Rejected,
            "bootstrap authority not seeded".to_owned(),
        );
        return Err(InstallError::NoBootstrapAuthority);
    };
    if caller != authority.governance_principal {
        reject(
            ArtifactAuditOutcome::Rejected,
            "caller is not bootstrap governance principal".to_owned(),
        );
        return Err(InstallError::Unauthorized);
    }
    let in_use = match embedding_model::images_in_use(args.router_canister_id).await {
        Ok(in_use) => in_use,
        Err(error) => {
            reject(ArtifactAuditOutcome::Failed, error.clone());
            return Err(InstallError::EmbeddingModelRetireFailed(error));
        }
    };
    if in_use.contains(&args.sha256) {
        reject(
            ArtifactAuditOutcome::Rejected,
            "a vector index still embeds with the image".to_owned(),
        );
        return Err(InstallError::EmbeddingModelInUse);
    }
    if let Err(error) =
        embedding_model::retire_embedding_model(args.inference_canister_id, args.sha256).await
    {
        reject(ArtifactAuditOutcome::Failed, error.clone());
        return Err(InstallError::EmbeddingModelRetireFailed(error));
    }
    append_artifact_audit(
        caller,
        ArtifactAuditRow {
            action: ArtifactAuditAction::RetireEmbeddingModel,
            artifact_id: None,
            release_id: None,
            target_canister: Some(args.inference_canister_id),
            outcome: ArtifactAuditOutcome::Success,
            reason: None,
        },
        now_ns,
    );
    Ok(())
}

/// Install the artifact matching `args.target_canister_kind` into `args.target_canister_id`.
/// Governance-only. Cross-canister `upload_chunk` + `install_chunked_code`.
pub(crate) async fn release_install_with_caller(
    caller: Principal,
    args: ReleaseInstallArgs,
    now_ns: u64,
) -> Result<ReleaseInstallResult, InstallError> {
    use crate::stable::bootstrap_auth::ProvisionBootstrapAuthStore;

    let artifact_store = ProvisionArtifactStore::new();
    let release_store = ProvisionReleaseStore::new();

    let authority = if let Some(record) = ProvisionBootstrapAuthStore::new().get_authority() {
        record.governance_principal
    } else {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::InstallRelease,
                artifact_id: None,
                release_id: None,
                target_canister: None,
                outcome: ArtifactAuditOutcome::Rejected,
                reason: Some("bootstrap authority not seeded".to_owned()),
            },
            now_ns,
        );
        return Err(InstallError::NoBootstrapAuthority);
    };
    if caller != authority {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::InstallRelease,
                artifact_id: None,
                release_id: None,
                target_canister: None,
                outcome: ArtifactAuditOutcome::Rejected,
                reason: Some("caller is not bootstrap governance principal".to_owned()),
            },
            now_ns,
        );
        return Err(InstallError::Unauthorized);
    }

    if !args.target_canister_kind.is_code() {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::InstallRelease,
                artifact_id: None,
                release_id: None,
                target_canister: None,
                outcome: ArtifactAuditOutcome::Rejected,
                reason: Some(format!(
                    "forbidden target canister kind: {:?}",
                    args.target_canister_kind
                )),
            },
            now_ns,
        );
        return Err(InstallError::TargetCanisterKindForbidden(
            args.target_canister_kind,
        ));
    }

    let target_canister_id = if let Some(id) = args.target_canister_id {
        id
    } else {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::InstallRelease,
                artifact_id: None,
                release_id: None,
                target_canister: None,
                outcome: ArtifactAuditOutcome::Rejected,
                reason: Some("target_canister_id must be provided explicitly".to_owned()),
            },
            now_ns,
        );
        return Err(InstallError::ManagementCanisterCallFailed(
            "target_canister_id is required".to_owned(),
        ));
    };

    let active_release_id = if let Some(id) = release_store.get_active() {
        id
    } else {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::InstallRelease,
                artifact_id: None,
                release_id: None,
                target_canister: None,
                outcome: ArtifactAuditOutcome::Failed,
                reason: Some("no active release".to_owned()),
            },
            now_ns,
        );
        return Err(InstallError::NoActiveRelease);
    };

    let manifest = if let Some(m) = release_store.get_manifest(&active_release_id) {
        m
    } else {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::InstallRelease,
                artifact_id: None,
                release_id: Some(active_release_id.clone()),
                target_canister: None,
                outcome: ArtifactAuditOutcome::Failed,
                reason: Some("active release manifest not found".to_owned()),
            },
            now_ns,
        );
        return Err(InstallError::NoActiveRelease);
    };

    let Some(artifact_id) = manifest.code_artifact(args.target_canister_kind) else {
        return Err(InstallError::TargetCanisterKindForbidden(
            args.target_canister_kind,
        ));
    };

    let metadata = if let Some(m) = artifact_store.get_metadata(artifact_id) {
        m
    } else {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::InstallRelease,
                artifact_id: Some(artifact_id.clone()),
                release_id: Some(manifest.release_id.clone()),
                target_canister: Some(target_canister_id),
                outcome: ArtifactAuditOutcome::Failed,
                reason: Some("artifact metadata not found".to_owned()),
            },
            now_ns,
        );
        return Err(InstallError::ArtifactNotFound(artifact_id.clone()));
    };

    // Re-validate via the durable verified flag (set once on the final upload chunk). This is O(1)
    // and does not re-scan or re-hash the chunk store.
    if !artifact_store.is_verified(artifact_id) {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::InstallRelease,
                artifact_id: Some(artifact_id.clone()),
                release_id: Some(manifest.release_id.clone()),
                target_canister: Some(target_canister_id),
                outcome: ArtifactAuditOutcome::Failed,
                reason: Some("artifact chunks missing or incomplete".to_owned()),
            },
            now_ns,
        );
        return Err(InstallError::ArtifactNotVerified(artifact_id.clone()));
    }

    // Upload each chunk to the target one at a time, reading each chunk from stable memory and
    // uploading it immediately. We never materialize the whole WASM as a single `Vec<u8>` nor
    // clone every chunk, so peak heap stays ~one chunk. The per-chunk stable read is O(1).
    let chunk_count = metadata.chunk_hashes.len() as u32;
    let mut chunk_hashes = Vec::with_capacity(chunk_count as usize);
    for i in 0..chunk_count {
        let chunk = if let Some(c) = artifact_store.get_chunk(&ArtifactChunkKey {
            storage_id: metadata.storage_id,
            chunk_index: i,
        }) {
            c
        } else {
            append_artifact_audit(
                caller,
                ArtifactAuditRow {
                    action: ArtifactAuditAction::InstallRelease,
                    artifact_id: Some(artifact_id.clone()),
                    release_id: Some(manifest.release_id.clone()),
                    target_canister: Some(target_canister_id),
                    outcome: ArtifactAuditOutcome::Failed,
                    reason: Some("artifact chunks missing or incomplete".to_owned()),
                },
                now_ns,
            );
            return Err(InstallError::ArtifactNotVerified(artifact_id.clone()));
        };
        let hash = match install_upload_chunk(target_canister_id, chunk.bytes).await {
            Ok(h) => h,
            Err(e) => {
                append_artifact_audit(
                    caller,
                    ArtifactAuditRow {
                        action: ArtifactAuditAction::InstallRelease,
                        artifact_id: Some(artifact_id.clone()),
                        release_id: Some(manifest.release_id.clone()),
                        target_canister: Some(target_canister_id),
                        outcome: ArtifactAuditOutcome::Failed,
                        reason: Some(format!("{e:?}")),
                    },
                    now_ns,
                );
                return Err(e);
            }
        };
        chunk_hashes.push(hash);
    }

    if let Err(e) = install_chunked_code_call(
        target_canister_id,
        args.mode.unwrap_or_default(),
        chunk_hashes,
        metadata.artifact_id.sha256,
        args.install_args,
    )
    .await
    {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::InstallRelease,
                artifact_id: Some(artifact_id.clone()),
                release_id: Some(manifest.release_id.clone()),
                target_canister: Some(target_canister_id),
                outcome: ArtifactAuditOutcome::Failed,
                reason: Some(format!("{e:?}")),
            },
            now_ns,
        );
        return Err(e);
    }

    // An upgraded or reinstalled Inference canister gets the release's embedding model; one
    // that already holds it is left alone (ADR 0148).
    if args.target_canister_kind == CanisterKind::Inference
        && let Err(error) =
            embedding_model::relay_embedding_model(&manifest, target_canister_id).await
    {
        append_artifact_audit(
            caller,
            ArtifactAuditRow {
                action: ArtifactAuditAction::InstallRelease,
                artifact_id: manifest.embedding_model_artifact.clone(),
                release_id: Some(manifest.release_id.clone()),
                target_canister: Some(target_canister_id),
                outcome: ArtifactAuditOutcome::Failed,
                reason: Some(error.clone()),
            },
            now_ns,
        );
        return Err(InstallError::EmbeddingModelRelayFailed(error));
    }

    let result = ReleaseInstallResult {
        release_id: manifest.release_id.clone(),
        target_canister_id,
        installed_chunks: chunk_count,
        install_chunked_code_hash: metadata.artifact_id.sha256,
        installed_at_ns: now_ns,
    };
    append_artifact_audit(
        caller,
        ArtifactAuditRow {
            action: ArtifactAuditAction::InstallRelease,
            artifact_id: Some(artifact_id.clone()),
            release_id: Some(result.release_id.clone()),
            target_canister: Some(target_canister_id),
            outcome: ArtifactAuditOutcome::Success,
            reason: None,
        },
        now_ns,
    );
    Ok(result)
}

fn hex_string(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests;
