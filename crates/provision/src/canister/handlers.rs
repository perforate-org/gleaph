//! Provision canister IC-runtime entry-point shims (ADR 0035).
//!
//! This is the only module that reads `ic_cdk::api::msg_caller()`. The thin
//! wrappers forward to the existing `*_with_caller(...)` functions, which remain
//! `pub(crate)` so the 33+ unit tests and the candid export tests can drive every branch without WASM.

use candid::Principal;
use gleaph_graph_kernel::provisioning::DeploymentId;

use crate::canister::{
    ArtifactUpload, ProvisionIngressResult, ProvisionJobView, RouterRegistrationAckResult,
    accept_envelope_with_caller_and_cycles, admin_finalize_dict_catalog_with_caller,
    admin_get_dict_catalog_status, admin_upload_dict_catalog_chunk_with_caller,
    artifact_audit_history_with_caller, artifact_get_status, artifact_publish_metadata_with_caller,
    artifact_upload_chunk_with_caller, billing_grant_status_with_caller,
    billing_grants_with_caller, cancel_deployment_termination_with_caller,
    complete_graph_registration_with_caller, delete_deployment_canisters_with_caller,
    delete_resource_with_caller, deployment_canisters_with_caller, deployment_job_with_caller,
    deployment_jobs_with_caller, deployment_termination_with_caller, deployment_with_caller,
    expire_deployment_suspensions_with_caller, grant_credit_with_caller,
    initialize_deployment_with_caller, query_job_with_caller, quote_admission,
    release_activate_with_caller, release_get_active, release_install_with_caller,
    release_publish_with_caller, repair_failed_deployment_canisters_with_caller,
    request_deployment_termination_with_caller, resume_pending_cleanups_with_caller,
    reverse_credit_with_caller, service_ledger_with_caller, set_deployment_owner_with_caller,
    take_ownership_with_caller, transfer_self_custody_with_caller,
    upsert_deployment_grant_with_caller, withdraw_with_caller, withdrawal_with_caller,
};
use crate::stable::store::{DeploymentGrantStore, ProvisionJobStore};
use crate::types::{
    AdmissionQuote, AdmissionQuoteError, ArtifactAuditEntry, ArtifactError, ArtifactId,
    ArtifactMetadata, ArtifactPublishMetadataArgs, ArtifactUploadChunkArgs,
    DeploymentOwnerUpdateError, DeploymentQueryError, DeploymentRecord, EmbeddingModelImage,
    EmbeddingModelRetireArgs, GrantCreditArgs, GrantCreditError, GrantCreditResult,
    InitializeDeploymentArgs, InitializeDeploymentError, InstallError, ProvisionRequest,
    ReleaseActivateArgs, ReleaseActivateResult, ReleaseError, ReleaseId, ReleaseInstallArgs,
    ReleaseInstallResult, ReleaseManifest, ReleasePublishArgs, ReverseCreditArgs,
    ReverseCreditError, ReverseCreditResult, RouterRegistrationAck, SelfCustodyTransferError,
    TakeOwnershipError, UpsertDeploymentGrantArgs, WithdrawArgs, WithdrawError, WithdrawResult,
    WithdrawalRecord,
};

/// Bootstrap the deployment trust store from init args.
pub fn init_handler(args: crate::canister::init::ProvisionInitArgs) {
    crate::canister::init::init(args);
}

/// No-op: all stable stores survive upgrades via stable memory already.
pub fn post_upgrade_handler() {}

/// Authorize and pre-register a deployment before its first job.
///
/// # Errors
///
/// Returns `InitializeDeploymentError::AnonymousOwner` for an anonymous owner, `Unauthorized`
/// when the caller is neither the owner nor a grant holder allowed to name the deployment,
/// `MissingOperator` for a Managed deployment without a configured operator, and
/// `OwnerMismatch`, `ControllerModeMismatch` or `OperatorMismatch` when an existing record differs.
pub fn initialize_deployment_handler(
    args: InitializeDeploymentArgs,
) -> Result<DeploymentRecord, InitializeDeploymentError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    let deployment_store = DeploymentGrantStore::new();
    initialize_deployment_with_caller(caller, &store, &deployment_store, args)
}

/// Authorize `accept_envelope` from the IC runtime and forward to the handler.
pub async fn accept_envelope_handler(req: ProvisionRequest) -> ProvisionIngressResult {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    let deployment_store = DeploymentGrantStore::new();
    let deployment_id = req.deployment_id;
    let attached_cycles = ic_cdk::api::msg_cycles_available();
    let result = accept_envelope_with_caller_and_cycles(
        caller,
        &store,
        &deployment_store,
        req,
        crate::ic_time_ns(),
        attached_cycles,
        true,
    )
    .await;
    match result {
        Ok(v) => {
            // The ledger credits `attached_cycles`; accept exactly that amount only after the
            // job/credit transaction succeeded. Unaccepted cycles are refunded by the IC on an
            // error return, so the error path deliberately does not call accept.
            if attached_cycles > 0 {
                let accepted = ic_cdk::api::msg_cycles_accept(attached_cycles);
                if accepted < attached_cycles {
                    store
                        .debit_deployment(deployment_id, attached_cycles.saturating_sub(accepted))
                        .ok();
                }
            }
            ProvisionIngressResult::Ok(v)
        }
        Err(e) => ProvisionIngressResult::Err(e),
    }
}

/// Authorize an explicit Managed -> `SelfCustody` handover.
///
/// # Errors
///
/// Returns `TakeOwnershipError::UnknownDeployment`, `AlreadySelfCustody`, `Unauthorized` when the
/// caller is not the owner, `ManagementCallFailed` or `RollbackFailed` when a controller update
/// fails, and `InvalidState` when the record has no operator or cannot be flipped.
pub async fn take_ownership_handler(
    deployment_id: DeploymentId,
) -> Result<DeploymentRecord, TakeOwnershipError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    take_ownership_with_caller(caller, &store, deployment_id).await
}

/// Governance-only repair of a Managed deployment's owner.
///
/// # Errors
///
/// Returns `DeploymentOwnerUpdateError::Unauthorized` when the caller is not governance,
/// `AnonymousOwner`, `UnknownDeployment`, and `SelfCustody` for a `SelfCustody` deployment.
pub fn set_deployment_owner_handler(
    deployment_id: DeploymentId,
    new_owner: Principal,
) -> Result<DeploymentRecord, DeploymentOwnerUpdateError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    set_deployment_owner_with_caller(caller, &store, deployment_id, new_owner)
}

/// Authorize a governance-only `SelfCustody` owner transfer and forward to the controller handover.
///
/// # Errors
///
/// Returns `SelfCustodyTransferError::Unauthorized` when the caller is not governance,
/// `UnknownDeployment`, `Managed`, `AnonymousOwner`, `SameOwner`, `ManagementCallFailed` or
/// `RollbackFailed` when a controller update fails, and `InvalidState` when the record cannot
/// be updated after the handover.
pub async fn transfer_self_custody_handler(
    deployment_id: DeploymentId,
    new_owner: Principal,
) -> Result<DeploymentRecord, SelfCustodyTransferError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    transfer_self_custody_with_caller(caller, &store, deployment_id, new_owner).await
}

/// Authorize a billing credit grant from the configured billing authority.
///
/// # Errors
///
/// Returns `GrantCreditError::BillingAuthorityNotConfigured`, `Unauthorized` when the caller is
/// not the billing authority, `AmountZero`, `IdempotencyConflict` when the key was used with a
/// different payload, `UnknownDeployment`, and `CreditOverflow`.
pub fn grant_credit_handler(args: GrantCreditArgs) -> Result<GrantCreditResult, GrantCreditError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    grant_credit_with_caller(caller, &store, args, crate::ic_time_ns())
}

/// Authorize `reverse_credit` from the IC runtime and forward to the handler.
///
/// # Errors
///
/// Returns `ReverseCreditError::BillingAuthorityNotConfigured`, `Unauthorized` when the caller
/// is not the billing authority, `AnonymousGrantAuthority`, `UnknownGrant`, `InsufficientCredit`
/// when the deployment no longer holds the full amount, and `InvalidState` when the grant's
/// deployment record is missing.
pub fn reverse_credit_handler(
    args: ReverseCreditArgs,
) -> Result<ReverseCreditResult, ReverseCreditError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    reverse_credit_with_caller(caller, &store, args, crate::ic_time_ns())
}

/// Authorize a deployment read from the IC runtime.
///
/// # Errors
///
/// Returns `DeploymentQueryError::UnknownDeployment`, or `Unauthorized` when the caller is not
/// the owner, operator, billing authority or governance.
pub fn deployment_handler(
    deployment_id: DeploymentId,
) -> Result<DeploymentRecord, DeploymentQueryError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    deployment_with_caller(caller, &store, deployment_id)
}

/// Recorded canisters for one deployment (read-only reconciliation input).
///
/// # Errors
///
/// Returns `DeploymentQueryError::UnknownDeployment`, or `Unauthorized` when the caller lacks the
/// deployment read authority.
pub fn deployment_canisters_handler(
    deployment_id: DeploymentId,
) -> Result<Vec<crate::types::DeploymentCanister>, DeploymentQueryError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    deployment_canisters_with_caller(caller, &store, deployment_id)
}

/// All jobs for one deployment (read-only).
///
/// # Errors
///
/// Returns `DeploymentQueryError::UnknownDeployment`, or `Unauthorized` when the caller lacks the
/// deployment read authority.
pub fn deployment_jobs_handler(
    deployment_id: DeploymentId,
) -> Result<Vec<crate::types::DeploymentJobSummary>, DeploymentQueryError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    deployment_jobs_with_caller(caller, &store, deployment_id)
}

/// Operator/governance repair of failed-job canisters.
///
/// # Errors
///
/// Returns `DeploymentQueryError::Unauthorized` when no operator is configured or the caller is
/// neither the operator nor governance, and `UnknownDeployment`. A failed delete is reported per
/// canister in the `Ok` list, not as an error.
pub async fn repair_failed_deployment_canisters_handler(
    deployment_id: DeploymentId,
) -> Result<Vec<crate::types::FailedCanisterRepair>, DeploymentQueryError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    repair_failed_deployment_canisters_with_caller(caller, &store, deployment_id).await
}

/// One job detail for the deployment read authority.
///
/// # Errors
///
/// Returns `DeploymentQueryError::UnknownDeployment`, or `Unauthorized` when the caller lacks the
/// deployment read authority.
pub fn deployment_job_handler(
    deployment_id: DeploymentId,
    request_id: [u8; 32],
) -> Result<Option<ProvisionJobView>, DeploymentQueryError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    deployment_job_with_caller(caller, &store, deployment_id, request_id)
}

/// Billing grants recorded for one deployment.
///
/// # Errors
///
/// Returns `DeploymentQueryError::UnknownDeployment`, or `Unauthorized` when the caller lacks the
/// deployment read authority.
pub fn billing_grants_handler(
    deployment_id: DeploymentId,
) -> Result<Vec<crate::types::BillingGrantView>, DeploymentQueryError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    billing_grants_with_caller(caller, &store, deployment_id)
}

/// One billing grant by authority and idempotency key.
///
/// # Errors
///
/// Returns `DeploymentQueryError::Unauthorized` unless the caller is governance, or is the
/// configured billing authority asking for its own `authority`.
pub fn billing_grant_status_handler(
    authority: Principal,
    idempotency_key: [u8; 32],
) -> Result<Option<crate::types::BillingGrantView>, DeploymentQueryError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    billing_grant_status_with_caller(caller, &store, authority, idempotency_key)
}

/// Request a reversible deployment suspension.
///
/// # Errors
///
/// Returns `DeploymentTerminationError::UnknownDeployment`, `Unauthorized` unless the caller is
/// the owner, operator or governance, `AlreadySuspended`, `AlreadyDeleted`, `ActiveJob` while a
/// job is still running, and `ManagementCallFailed` when a stop fails (the record keeps the
/// canisters left to stop).
pub async fn request_deployment_termination_handler(
    deployment_id: DeploymentId,
    reason: String,
) -> Result<crate::types::DeploymentTermination, crate::types::DeploymentTerminationError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    request_deployment_termination_with_caller(
        caller,
        &store,
        deployment_id,
        reason,
        crate::ic_time_ns(),
    )
    .await
}

/// Cancel a suspension and start the recorded canisters again.
///
/// # Errors
///
/// Returns `DeploymentTerminationError::UnknownDeployment`, `Unauthorized` unless the caller is
/// the owner, operator or governance, `NotSuspended`, and `ManagementCallFailed` listing every
/// canister that did not start.
pub async fn cancel_deployment_termination_handler(
    deployment_id: DeploymentId,
) -> Result<crate::types::DeploymentTermination, crate::types::DeploymentTerminationError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    cancel_deployment_termination_with_caller(caller, &store, deployment_id, crate::ic_time_ns())
        .await
}

/// Mark grace-expired suspensions (operator or governance); no deletion.
///
/// # Errors
///
/// Returns `DeploymentTerminationError::Unauthorized` unless the caller is the operator or
/// governance.
pub fn expire_deployment_suspensions_handler(
    limit: u32,
) -> Result<Vec<crate::types::DeploymentTermination>, crate::types::DeploymentTerminationError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    expire_deployment_suspensions_with_caller(caller, &store, crate::ic_time_ns(), limit)
}

/// Resume cleanup of `CleanupPending` jobs (operator or governance).
///
/// # Errors
///
/// Returns `CleanupSweepError::Unauthorized` unless the caller is the operator or governance.
pub async fn resume_pending_cleanups_handler(
    limit: u32,
) -> Result<Vec<crate::types::CleanupSweepJob>, crate::types::CleanupSweepError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    resume_pending_cleanups_with_caller(caller, &store, crate::ic_time_ns(), limit).await
}

/// Delete a suspended deployment after grace and credit settlement.
///
/// # Errors
///
/// Returns `DeploymentTerminationError::UnknownDeployment`, `NotSuspended`, `AlreadyDeleted`,
/// `Unauthorized` unless the caller is the owner or governance, `ConfirmationMismatch` when
/// `confirmation` is not the deployment id text, `GraceNotExpired` before the deadline without
/// `force`, `CreditNotSettled` while credit remains, and `ManagementCallFailed` when a canister
/// cannot be checked or deleted.
pub async fn delete_deployment_canisters_handler(
    deployment_id: DeploymentId,
    confirmation: String,
    force: bool,
) -> Result<crate::types::DeploymentTermination, crate::types::DeploymentTerminationError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    delete_deployment_canisters_with_caller(
        caller,
        &store,
        deployment_id,
        confirmation,
        force,
        crate::ic_time_ns(),
    )
    .await
}

/// Read the suspension record under the deployment read authority.
///
/// # Errors
///
/// Returns `DeploymentQueryError::UnknownDeployment`, or `Unauthorized` when the caller lacks the
/// deployment read authority.
pub fn deployment_termination_handler(
    deployment_id: DeploymentId,
) -> Result<Option<crate::types::DeploymentTermination>, DeploymentQueryError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    deployment_termination_with_caller(caller, &store, deployment_id)
}

/// Operator/governance read of the current withheld pools.
///
/// # Errors
///
/// Returns `WithdrawError::OperatorNotConfigured`, or `Unauthorized` when the caller is neither
/// the operator nor governance.
pub fn service_ledger_handler() -> Result<crate::types::ServiceLedger, WithdrawError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    service_ledger_with_caller(caller, &store)
}

/// Operator read of one withdrawal record, keyed by the caller and idempotency key.
///
/// # Errors
///
/// Returns `WithdrawError::OperatorNotConfigured`, or `Unauthorized` when the caller is not the
/// operator.
pub fn withdrawal_handler(
    idempotency_key: [u8; 32],
) -> Result<Option<WithdrawalRecord>, WithdrawError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    withdrawal_with_caller(caller, &store, idempotency_key)
}

/// Authorize an operator withdrawal from one withheld ledger pool and transfer the cycles.
///
/// # Errors
///
/// Returns `WithdrawError::OperatorNotConfigured`, `Unauthorized` when the caller is not the
/// operator, `AnonymousDestination`, `InvalidDestination` for Provision itself, `AmountZero`,
/// `InsufficientLedger`, `IdempotencyConflict`, `PreviousAttemptFailed`, `TransferPending` when
/// the transfer outcome is unknown, `TransferFailed` when it was rejected, and `InvalidState`
/// for a ledger or record inconsistency.
pub async fn withdraw_handler(args: WithdrawArgs) -> Result<WithdrawResult, WithdrawError> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    withdraw_with_caller(caller, &store, args).await
}

/// Public price quote; it exposes only the configured fee policy, not deployment state.
///
/// # Errors
///
/// Returns `AdmissionQuoteError::ArithmeticOverflow` when the cost, fee, reserve or total
/// overflows `u128`.
pub fn quote_admission_handler(resource_count: u32) -> Result<AdmissionQuote, AdmissionQuoteError> {
    quote_admission(resource_count)
}

/// Authorize `query_job` from the IC runtime and map all errors to `None`.
///
/// The wire surface returns `opt ProvisionJobView` per `provision.did`; callers do not
/// distinguish `NotAuthorized` from `NotFound`. The auth check still runs inside
/// `query_job_with_caller` before the mapping.
#[must_use]
pub fn query_job_handler(
    request_id: [u8; 32],
    deployment_id: DeploymentId,
) -> Option<ProvisionJobView> {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    let deployment_store = DeploymentGrantStore::new();
    query_job_with_caller(caller, &store, &deployment_store, request_id, deployment_id).ok()
}

/// Authorize Router registration completion from the IC runtime and forward to the handler.
#[must_use]
pub fn complete_graph_registration_handler(
    ack: RouterRegistrationAck,
) -> RouterRegistrationAckResult {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    let deployment_store = DeploymentGrantStore::new();
    match complete_graph_registration_with_caller(
        caller,
        &store,
        &deployment_store,
        ack,
        crate::ic_time_ns(),
    ) {
        Ok(v) => RouterRegistrationAckResult::Ok(v),
        Err(e) => RouterRegistrationAckResult::Err(e),
    }
}

/// Authorize a Router resource deletion (ADR 0138) from the IC runtime and forward to the handler.
pub async fn delete_resource_handler(
    req: crate::types::ResourceDeletionRequest,
) -> crate::types::ResourceDeletionResult {
    let caller = ic_cdk::api::msg_caller();
    let store = ProvisionJobStore::new();
    let deployment_store = DeploymentGrantStore::new();
    match delete_resource_with_caller(caller, &store, &deployment_store, req, crate::ic_time_ns())
        .await
    {
        Ok(response) => crate::types::ResourceDeletionResult::Ok(response),
        Err(error) => crate::types::ResourceDeletionResult::Err(error),
    }
}

/// Authorize `upsert_deployment_grant` from the IC runtime and forward to the handler.
///
/// # Errors
///
/// Returns `ProvisionAdminError::NoBootstrapAuthority` before `init` seeded governance, and
/// `Unauthorized` when the caller is not governance or the issuer is anonymous. Both rejections
/// are audited.
pub fn upsert_deployment_grant_handler(
    args: UpsertDeploymentGrantArgs,
) -> Result<crate::types::BootstrapAuthEntry, crate::types::ProvisionAdminError> {
    let caller = ic_cdk::api::msg_caller();
    upsert_deployment_grant_with_caller(caller, args, crate::ic_time_ns())
}

/// Authorize `artifact_publish_metadata` from the IC runtime and forward to the handler.
///
/// # Errors
///
/// Returns `ArtifactError::Unauthorized` when the caller is not governance, `NotProvision` for a
/// kind outside the installable allowlist, `SemanticVersionTooLong`, `ArtifactTooLarge`,
/// `TooManyChunks` (also for zero chunks), and `ConflictingMetadata` when the id is already
/// verified.
pub fn artifact_publish_metadata_handler(
    args: ArtifactPublishMetadataArgs,
) -> Result<ArtifactMetadata, ArtifactError> {
    let caller = ic_cdk::api::msg_caller();
    artifact_publish_metadata_with_caller(caller, args, crate::ic_time_ns())
}

/// Authorize `artifact_upload_chunk` from the IC runtime and forward to the handler.
///
/// # Errors
///
/// Returns `ArtifactError::Unauthorized` when the caller is not governance, `UnknownArtifact`,
/// `ChunkOutOfRange`, `ChunkHashMismatch`, `ConflictingMetadata`, and `FullSha256Mismatch` when
/// the assembled artifact does not hash to its id.
pub fn artifact_upload_chunk_handler(
    args: ArtifactUploadChunkArgs,
) -> Result<ArtifactUpload, ArtifactError> {
    let caller = ic_cdk::api::msg_caller();
    artifact_upload_chunk_with_caller(caller, args, crate::ic_time_ns())
}

/// Authorize `artifact_get_status` from the IC runtime and forward to the handler.
#[must_use]
pub fn artifact_get_status_handler(artifact_id: ArtifactId) -> Option<ArtifactUpload> {
    artifact_get_status(artifact_id)
}

/// Authorize `release_publish` from the IC runtime and forward to the handler.
///
/// # Errors
///
/// Returns `ReleaseError::NoBootstrapAuthority` or `Unauthorized` for a non-governance caller,
/// `IncompleteManifest`, `ProvisionKindForbidden`, `ArtifactNotFound`, `NotUniquePerKind`, and
/// `ConflictingRelease` when the release id is already published.
pub fn release_publish_handler(args: ReleasePublishArgs) -> Result<ReleaseManifest, ReleaseError> {
    let caller = ic_cdk::api::msg_caller();
    release_publish_with_caller(caller, args, crate::ic_time_ns())
}

/// Authorize `release_activate` from the IC runtime and forward to the handler.
///
/// # Errors
///
/// Returns `ReleaseError::NoBootstrapAuthority` or `Unauthorized` for a non-governance caller,
/// `UnknownRelease`, `ProvisionKindForbidden`, `ArtifactNotFound`, and `ArtifactNotVerified`.
pub fn release_activate_handler(
    args: ReleaseActivateArgs,
) -> Result<ReleaseActivateResult, ReleaseError> {
    let caller = ic_cdk::api::msg_caller();
    release_activate_with_caller(caller, args, crate::ic_time_ns())
}

/// Return the currently active release, if any. Any caller.
#[must_use]
pub fn release_get_active_handler() -> Option<ReleaseActivateResult> {
    release_get_active()
}

/// The manifest published as `release_id`, if any. Any caller: an operator builds the next release
/// from it (`gleaph-operator release embedding-model`).
#[must_use]
pub fn release_get_manifest_handler(release_id: &ReleaseId) -> Option<ReleaseManifest> {
    crate::stable::release::ProvisionReleaseStore::new().get_manifest(release_id)
}

/// The active release's embedding model image, for clients that embed documents with it.
#[must_use]
pub fn embedding_model_image_handler() -> Option<EmbeddingModelImage> {
    super::embedding_model::active_image()
}

/// Every verified embedding model image in the catalog (ADR 0155).
#[must_use]
pub fn embedding_model_images_handler() -> Vec<EmbeddingModelImage> {
    super::embedding_model::images()
}

/// One chunk of a published embedding model image.
///
/// # Errors
///
/// `ArtifactError::UnknownArtifact` when `artifact_id` is not a verified embedding model image,
/// `ChunkOutOfRange` past its last chunk.
pub fn embedding_model_image_chunk_handler(
    artifact_id: &ArtifactId,
    chunk_index: u32,
) -> Result<Vec<u8>, ArtifactError> {
    super::embedding_model::image_chunk(artifact_id, chunk_index)
}

/// Authorize `artifact_audit_history` from the IC runtime and forward to the handler.
///
/// # Errors
///
/// Returns `ArtifactError::Unauthorized` when the caller is not governance.
pub fn artifact_audit_history_handler() -> Result<Vec<ArtifactAuditEntry>, ArtifactError> {
    let caller = ic_cdk::api::msg_caller();
    artifact_audit_history_with_caller(caller)
}

/// Authorize `release_install` from the IC runtime and forward to the handler.
///
/// # Errors
///
/// Returns `InstallError::NoBootstrapAuthority` or `Unauthorized` for a non-governance caller,
/// `TargetCanisterKindForbidden`, `NoActiveRelease`, `ArtifactNotFound`, `ArtifactNotVerified`,
/// and `ManagementCanisterCallFailed` when a chunk upload or the install call fails.
pub async fn release_install_handler(
    args: ReleaseInstallArgs,
) -> Result<ReleaseInstallResult, InstallError> {
    let caller = ic_cdk::api::msg_caller();
    release_install_with_caller(caller, args, crate::ic_time_ns()).await
}

/// Authorize `embedding_model_retire` from the IC runtime and forward to the handler.
///
/// # Errors
///
/// `InstallError::Unauthorized` when the caller is not governance, `EmbeddingModelInUse` when a
/// vector index still embeds with the image, `EmbeddingModelRetireFailed` when a call fails.
pub async fn embedding_model_retire_handler(
    args: EmbeddingModelRetireArgs,
) -> Result<(), InstallError> {
    let caller = ic_cdk::api::msg_caller();
    super::embedding_model_retire_with_caller(caller, args, crate::ic_time_ns()).await
}

/// Authorize `admin_upload_dict_catalog_chunk` from the IC runtime and forward to the handler.
///
/// # Errors
///
/// Returns `DictCatalogError::Unauthorized` when the caller is not governance,
/// `IdentifierTooLong`, `EmptyChunk`, `ChunkTooLarge`, `ChunkDigestMismatch`, `ChunkOutOfOrder`,
/// `ChunkReplayMismatch`, `CompressedTooLarge`, and `AlreadyFinalized`.
pub fn admin_upload_dict_catalog_chunk_handler(
    args: crate::types::DictCatalogUploadChunkArgs,
) -> Result<crate::types::DictCatalogStatus, crate::types::DictCatalogError> {
    let caller = ic_cdk::api::msg_caller();
    admin_upload_dict_catalog_chunk_with_caller(caller, args, crate::ic_time_ns())
}

/// Authorize `admin_finalize_dict_catalog` from the IC runtime and forward to the handler.
///
/// # Errors
///
/// Returns `DictCatalogError::Unauthorized` when the caller is not governance, `InvalidRawLen`
/// for a zero `raw_len`, `NotFound`, `ReplayMismatch` when a finalized entry pinned other
/// values, and `FrameDigestIncomplete` when the entry has no frames or a digest is missing.
pub fn admin_finalize_dict_catalog_handler(
    args: crate::types::DictCatalogFinalizeArgs,
) -> Result<crate::types::DictCatalogStatus, crate::types::DictCatalogError> {
    let caller = ic_cdk::api::msg_caller();
    admin_finalize_dict_catalog_with_caller(caller, args, crate::ic_time_ns())
}

/// Forward `admin_get_dict_catalog_status` (read-only, any caller) to the handler.
#[must_use]
pub fn admin_get_dict_catalog_status_handler(
    key: crate::types::DictCatalogKey,
) -> Option<crate::types::DictCatalogStatus> {
    admin_get_dict_catalog_status(key)
}
