//! The typed Provision artifact/release surface over an [`IcIngress`].
//!
//! Inherent methods return `Result<Result<T, E>, IngressError>` so callers can distinguish
//! server rejections from transport failures; the [`ArtifactTransport`] implementation feeds
//! the shared ingestion driver (`crates/artifact-api/src/driver.rs`).

use std::future::Future;
use std::sync::Arc;

use gleaph_artifact_api::ArtifactTransport;
use gleaph_artifact_api::types::{
    ArtifactError, ArtifactId, ArtifactMetadata, ArtifactPublishMetadataArgs, ArtifactUpload,
    ArtifactUploadChunkArgs, ReleaseActivateArgs, ReleaseActivateResult, ReleaseError, ReleaseId,
    ReleaseManifest, ReleasePublishArgs,
};

use crate::ingress::{IcIngress, IngressError};
use crate::wire::{
    ArtifactAuditEntry, BillingGrantView, BootstrapAuthEntry, CleanupSweepError, CleanupSweepJob,
    DeploymentCanister, DeploymentJobSummary, DeploymentOwnerUpdateError, DeploymentQueryError,
    DeploymentRecord, DeploymentTermination, DeploymentTerminationError, EmbeddingModelRetireArgs,
    FailedCanisterRepair, GrantCreditArgs, GrantCreditError, GrantCreditResult, InstallError,
    ProvisionJobView, ReleaseInstallArgs, ReleaseInstallResult, ReverseCreditArgs,
    ReverseCreditError, ReverseCreditResult, SelfCustodyTransferError, ServiceLedger,
    TakeOwnershipError, UpsertDeploymentGrantArgs, UpsertDeploymentGrantError, WithdrawArgs,
    WithdrawError, WithdrawResult, WithdrawalRecord,
};

/// Typed Provision artifact/release surface over an [`IcIngress`].
pub struct ProvisionClient<'a> {
    ingress: &'a IcIngress,
    provision: candid::Principal,
    on_chunk_uploaded: Option<Arc<dyn Fn(u32) + Send + Sync>>,
}

impl<'a> ProvisionClient<'a> {
    /// Build a client against the Provision canister at `provision`.
    #[must_use]
    pub fn new(ingress: &'a IcIngress, provision: candid::Principal) -> Self {
        Self {
            ingress,
            provision,
            on_chunk_uploaded: None,
        }
    }

    /// Register a progress sink invoked after each accepted chunk upload with the chunk's
    /// zero-based index. Used by `artifact ingest` for simple per-chunk progress output; the
    /// total chunk count stays at the call site that knows the plan.
    pub fn set_on_chunk_uploaded(&mut self, sink: Arc<dyn Fn(u32) + Send + Sync>) {
        self.on_chunk_uploaded = Some(sink);
    }

    /// Typed `artifact_get_status` (query). Distinct from the trait method so transport
    /// failures keep their own error channel outside driver runs.
    ///
    /// The did declares `(ArtifactId) -> (opt ArtifactUpload)` — a plain option, not a
    /// `Result` envelope — so the only failure mode is transport.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails; this method has no server-side error.
    pub async fn artifact_status(
        &self,
        artifact_id: ArtifactId,
    ) -> Result<Option<ArtifactUpload>, IngressError> {
        self.ingress
            .query_value(self.provision, "artifact_get_status", &artifact_id)
            .await
    }

    /// Typed `release_get_active` (query); plain `opt` response, not a `Result` envelope.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails; this method has no server-side error.
    pub async fn release_get_active(&self) -> Result<Option<ReleaseActivateResult>, IngressError> {
        self.ingress
            .query_value(self.provision, "release_get_active", &())
            .await
    }

    /// Typed `release_get_manifest`: the manifest published as `release_id`, if any.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails; this method has no server-side error.
    pub async fn release_get_manifest(
        &self,
        release_id: ReleaseId,
    ) -> Result<Option<ReleaseManifest>, IngressError> {
        self.ingress
            .query_value(self.provision, "release_get_manifest", &(release_id,))
            .await
    }

    /// Typed `release_publish`.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(ReleaseError)`.
    pub async fn release_publish(
        &self,
        args: ReleasePublishArgs,
    ) -> Result<Result<ReleaseManifest, ReleaseError>, IngressError> {
        self.ingress
            .update_result(self.provision, "release_publish", &args)
            .await
    }

    /// Typed `release_activate`.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(ReleaseError)`.
    pub async fn release_activate(
        &self,
        args: ReleaseActivateArgs,
    ) -> Result<Result<ReleaseActivateResult, ReleaseError>, IngressError> {
        self.ingress
            .update_result(self.provision, "release_activate", &args)
            .await
    }

    /// Typed `release_install`.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(InstallError)`.
    pub async fn release_install(
        &self,
        args: ReleaseInstallArgs,
    ) -> Result<Result<ReleaseInstallResult, InstallError>, IngressError> {
        self.ingress
            .update_result(self.provision, "release_install", &args)
            .await
    }

    /// Typed `embedding_model_retire` (ADR 0155).
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(InstallError)`.
    pub async fn embedding_model_retire(
        &self,
        args: EmbeddingModelRetireArgs,
    ) -> Result<Result<(), InstallError>, IngressError> {
        self.ingress
            .update_result(self.provision, "embedding_model_retire", &args)
            .await
    }

    /// Typed `upsert_deployment_grant`.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(UpsertDeploymentGrantError)`.
    pub async fn upsert_deployment_grant(
        &self,
        args: UpsertDeploymentGrantArgs,
    ) -> Result<Result<BootstrapAuthEntry, UpsertDeploymentGrantError>, IngressError> {
        self.ingress
            .update_result(self.provision, "upsert_deployment_grant", &args)
            .await
    }

    /// Typed `artifact_audit_history` (query).
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(ArtifactError)`.
    pub async fn artifact_audit_history(
        &self,
    ) -> Result<Result<Vec<ArtifactAuditEntry>, ArtifactError>, IngressError> {
        self.ingress
            .query_result(self.provision, "artifact_audit_history", &())
            .await
    }

    /// Typed `get_deployment` (query); owner/operator/billing-authority/governance only.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(DeploymentQueryError)`.
    pub async fn deployment(
        &self,
        deployment_id: candid::Principal,
    ) -> Result<Result<DeploymentRecord, DeploymentQueryError>, IngressError> {
        self.ingress
            .query_result(self.provision, "get_deployment", &deployment_id)
            .await
    }

    /// Recorded canisters for one deployment (read-only reconciliation input).
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(DeploymentQueryError)`.
    pub async fn deployment_canisters(
        &self,
        deployment_id: candid::Principal,
    ) -> Result<Result<Vec<DeploymentCanister>, DeploymentQueryError>, IngressError> {
        self.ingress
            .query_result(self.provision, "get_deployment_canisters", &deployment_id)
            .await
    }

    /// Job list for one deployment (read-only operator view).
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(DeploymentQueryError)`.
    pub async fn deployment_jobs(
        &self,
        deployment_id: candid::Principal,
    ) -> Result<Result<Vec<DeploymentJobSummary>, DeploymentQueryError>, IngressError> {
        self.ingress
            .query_result(self.provision, "deployment_jobs", &deployment_id)
            .await
    }

    /// One job detail for the deployment read authority.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(DeploymentQueryError)`.
    pub async fn deployment_job(
        &self,
        deployment_id: candid::Principal,
        request_id: [u8; 32],
    ) -> Result<Result<Option<ProvisionJobView>, DeploymentQueryError>, IngressError> {
        self.ingress
            .query_result(
                self.provision,
                "deployment_job",
                &(deployment_id, request_id),
            )
            .await
    }

    /// Governance repair of a Managed deployment's owner.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(DeploymentOwnerUpdateError)`.
    pub async fn set_deployment_owner(
        &self,
        deployment_id: candid::Principal,
        owner: candid::Principal,
    ) -> Result<Result<DeploymentRecord, DeploymentOwnerUpdateError>, IngressError> {
        self.ingress
            .update_result(
                self.provision,
                "admin_set_deployment_owner",
                &(deployment_id, owner),
            )
            .await
    }

    /// Managed -> `SelfCustody` controller handover by the deployment owner.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(TakeOwnershipError)`.
    pub async fn take_ownership(
        &self,
        deployment_id: candid::Principal,
    ) -> Result<Result<DeploymentRecord, TakeOwnershipError>, IngressError> {
        self.ingress
            .update_result(self.provision, "take_ownership", &deployment_id)
            .await
    }

    /// Governance transfer of a `SelfCustody` deployment's owner.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(SelfCustodyTransferError)`.
    pub async fn transfer_self_custody(
        &self,
        deployment_id: candid::Principal,
        owner: candid::Principal,
    ) -> Result<Result<DeploymentRecord, SelfCustodyTransferError>, IngressError> {
        self.ingress
            .update_result(
                self.provision,
                "admin_transfer_self_custody",
                &(deployment_id, owner),
            )
            .await
    }

    /// Billing grants recorded for one deployment.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(DeploymentQueryError)`.
    pub async fn billing_grants(
        &self,
        deployment_id: candid::Principal,
    ) -> Result<Result<Vec<BillingGrantView>, DeploymentQueryError>, IngressError> {
        self.ingress
            .query_result(self.provision, "billing_grants", &deployment_id)
            .await
    }

    /// One billing grant by authority and idempotency key.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(DeploymentQueryError)`.
    pub async fn billing_grant_status(
        &self,
        authority: candid::Principal,
        idempotency_key: [u8; 32],
    ) -> Result<Result<Option<BillingGrantView>, DeploymentQueryError>, IngressError> {
        self.ingress
            .query_result(
                self.provision,
                "billing_grant_status",
                &(authority, idempotency_key),
            )
            .await
    }

    /// Request a reversible deployment suspension.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(DeploymentTerminationError)`.
    pub async fn request_deployment_termination(
        &self,
        deployment_id: candid::Principal,
        reason: String,
    ) -> Result<Result<DeploymentTermination, DeploymentTerminationError>, IngressError> {
        self.ingress
            .update_result(
                self.provision,
                "request_deployment_termination",
                &(deployment_id, reason),
            )
            .await
    }

    /// Cancel a suspension and start the recorded canisters.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(DeploymentTerminationError)`.
    pub async fn cancel_deployment_termination(
        &self,
        deployment_id: candid::Principal,
    ) -> Result<Result<DeploymentTermination, DeploymentTerminationError>, IngressError> {
        self.ingress
            .update_result(
                self.provision,
                "cancel_deployment_termination",
                &deployment_id,
            )
            .await
    }

    /// Mark grace-expired suspensions (operator/governance); never deletes.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(DeploymentTerminationError)`.
    pub async fn expire_deployment_suspensions(
        &self,
        limit: u32,
    ) -> Result<Result<Vec<DeploymentTermination>, DeploymentTerminationError>, IngressError> {
        self.ingress
            .update_result(self.provision, "expire_deployment_suspensions", &limit)
            .await
    }

    /// Resume cleanup of `CleanupPending` jobs (operator/governance).
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(CleanupSweepError)`.
    pub async fn resume_pending_cleanups(
        &self,
        limit: u32,
    ) -> Result<Result<Vec<CleanupSweepJob>, CleanupSweepError>, IngressError> {
        self.ingress
            .update_result(self.provision, "resume_pending_cleanups", &limit)
            .await
    }

    /// Delete every canister of a suspended deployment after grace and credit settlement.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(DeploymentTerminationError)`.
    pub async fn delete_deployment_canisters(
        &self,
        deployment_id: candid::Principal,
        confirmation: String,
        force: bool,
    ) -> Result<Result<DeploymentTermination, DeploymentTerminationError>, IngressError> {
        self.ingress
            .update_result(
                self.provision,
                "delete_deployment_canisters",
                &(deployment_id, confirmation, force),
            )
            .await
    }

    /// Read the suspension record under the deployment read authority.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(DeploymentQueryError)`.
    pub async fn deployment_termination(
        &self,
        deployment_id: candid::Principal,
    ) -> Result<Result<Option<DeploymentTermination>, DeploymentQueryError>, IngressError> {
        self.ingress
            .query_result(self.provision, "deployment_termination", &deployment_id)
            .await
    }

    /// Typed `repair_failed_deployment_canisters` (operator/governance update).
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(DeploymentQueryError)`.
    pub async fn repair_failed_deployment_canisters(
        &self,
        deployment_id: candid::Principal,
    ) -> Result<Result<Vec<FailedCanisterRepair>, DeploymentQueryError>, IngressError> {
        self.ingress
            .update_result(
                self.provision,
                "repair_failed_deployment_canisters",
                &deployment_id,
            )
            .await
    }

    /// Typed `grant_credit` (update); billing authority only.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(GrantCreditError)`.
    pub async fn grant_credit(
        &self,
        args: GrantCreditArgs,
    ) -> Result<Result<GrantCreditResult, GrantCreditError>, IngressError> {
        self.ingress
            .update_result(self.provision, "grant_credit", &args)
            .await
    }

    /// Typed `reverse_credit` (update); billing authority only.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(ReverseCreditError)`.
    pub async fn reverse_credit(
        &self,
        args: ReverseCreditArgs,
    ) -> Result<Result<ReverseCreditResult, ReverseCreditError>, IngressError> {
        self.ingress
            .update_result(self.provision, "reverse_credit", &args)
            .await
    }

    /// Typed `get_service_ledger` (query); operator/governance only.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(WithdrawError)`.
    pub async fn service_ledger(
        &self,
    ) -> Result<Result<ServiceLedger, WithdrawError>, IngressError> {
        self.ingress
            .query_result(self.provision, "get_service_ledger", &())
            .await
    }

    /// Typed `get_withdrawal` (query) for one caller-owned idempotency key.
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(WithdrawError)`.
    pub async fn get_withdrawal(
        &self,
        idempotency_key: [u8; 32],
    ) -> Result<Result<Option<WithdrawalRecord>, WithdrawError>, IngressError> {
        self.ingress
            .query_result(self.provision, "get_withdrawal", &idempotency_key)
            .await
    }

    /// Typed `withdraw_fees` (update).
    ///
    /// # Errors
    ///
    /// Returns [`IngressError`] when the call fails in transport or its Candid encoding or
    /// decoding fails. Provision's own rejection arrives as the inner `Err(WithdrawError)`.
    pub async fn withdraw_fees(
        &self,
        args: WithdrawArgs,
    ) -> Result<Result<WithdrawResult, WithdrawError>, IngressError> {
        self.ingress
            .update_result(self.provision, "withdraw_fees", &args)
            .await
    }

    fn fail_transport(&self, method: &str, error: IngressError) -> ! {
        transport_failure(method, self.provision, &error)
    }
}

/// Terminal handler for ingress failures observed inside an
/// [`gleaph_artifact_api::ingest_artifact`] run. The trait exposes only the server's
/// typed error channel, so there is no honest wire value for "the network failed"; failing
/// loudly keeps the driver's contract intact. Ingestion is idempotent — re-running the same
/// command resumes from the server-reported state.
fn transport_failure(method: &str, provision: candid::Principal, error: &IngressError) -> ! {
    panic!(
        "transient IC failure while calling {method} on provision {provision}: {error}; \
         fix connectivity and re-run the command — ingestion resumes idempotently"
    )
}

impl ArtifactTransport for ProvisionClient<'_> {
    fn publish_metadata(
        &self,
        args: ArtifactPublishMetadataArgs,
    ) -> impl Future<Output = Result<ArtifactMetadata, ArtifactError>> + Send {
        async move {
            self.ingress
                .update_result(self.provision, "artifact_publish_metadata", &args)
                .await
                .unwrap_or_else(|error| self.fail_transport("artifact_publish_metadata", error))
        }
    }

    fn upload_chunk(
        &self,
        args: ArtifactUploadChunkArgs,
    ) -> impl Future<Output = Result<ArtifactUpload, ArtifactError>> + Send {
        async move {
            let inner = self
                .ingress
                .update_result(self.provision, "artifact_upload_chunk", &args)
                .await
                .unwrap_or_else(|error| self.fail_transport("artifact_upload_chunk", error));
            if inner.is_ok()
                && let Some(sink) = &self.on_chunk_uploaded
            {
                sink(args.chunk_index);
            }
            inner
        }
    }

    fn get_status(
        &self,
        artifact_id: ArtifactId,
    ) -> impl Future<Output = Result<Option<ArtifactUpload>, ArtifactError>> + Send {
        async move {
            // The did declares `(ArtifactId) -> (opt ArtifactUpload)`: the wire carries a
            // plain option — there is no server error channel on this method. Decode the
            // option explicitly (a Result target here would decode-fail against the plain
            // opt) and lift into the trait's error channel; any transport failure
            // terminates the run per the crate-level policy.
            let status: Option<ArtifactUpload> = self
                .ingress
                .query_value(self.provision, "artifact_get_status", &artifact_id)
                .await
                .unwrap_or_else(|error| self.fail_transport("artifact_get_status", error));
            Ok(status)
        }
    }

    fn release_publish(
        &self,
        args: ReleasePublishArgs,
    ) -> impl Future<Output = Result<ReleaseManifest, ReleaseError>> + Send {
        async move {
            self.ingress
                .update_result(self.provision, "release_publish", &args)
                .await
                .unwrap_or_else(|error| self.fail_transport("release_publish", error))
        }
    }

    fn release_activate(
        &self,
        args: ReleaseActivateArgs,
    ) -> impl Future<Output = Result<ReleaseActivateResult, ReleaseError>> + Send {
        async move {
            self.ingress
                .update_result(self.provision, "release_activate", &args)
                .await
                .unwrap_or_else(|error| self.fail_transport("release_activate", error))
        }
    }
}
