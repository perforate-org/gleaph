//! Shared Provision control-plane wire types.
//!
//! These types are returned by `upsert_deployment_grant` and `artifact_audit_history`-adjacent
//! bootstrap authority surfaces. Provision, the ingress client, and the CLI must encode the
//! same field and variant names; defining them once removes the three hand-maintained mirrors.

#![expect(
    clippy::exhaustive_structs,
    reason = "Candid records: the fields are the wire contract, and both ends build them by literal"
)]
use candid::{CandidType, Principal};
use serde::{Deserialize, Serialize};

/// What an issuer may name as the deployment in a `ProvisionRequest`.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum DeploymentGrantScope {
    /// The issuer is the deployment; `deployment_id` must equal the caller's principal text.
    #[default]
    OwnDeployment = 0,
    /// A trusted relay (Account) may name the account it issues for.
    Relay = 1,
}

/// Action recorded for every bootstrap-authority decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum BootstrapAuthAction {
    /// First authority seed at init.
    InitialSeed,
    /// A successful grant upsert.
    Upsert,
    /// A rejected upsert before the authority was seeded.
    RejectNotSeeded,
    /// A rejected upsert by a non-governance caller (or anonymous issuer).
    RejectUnauthorized,
}

/// One durable audit row in `PROVISION_BOOTSTRAP_AUDIT_LOG` (`MemoryId` 5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct BootstrapAuthEntry {
    /// Caller that produced the decision.
    pub caller: Principal,
    /// Related deployment (= issuer principal text), if any.
    pub deployment_id: Option<String>,
    /// Recorded action.
    pub action: BootstrapAuthAction,
    /// Timestamp (IC NNS nanoseconds).
    pub timestamp_ns: u64,
}

/// Arguments for `upsert_deployment_grant`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct UpsertDeploymentGrantArgs {
    /// Whether the issuer may name a deployment other than itself.
    pub scope: DeploymentGrantScope,
    /// The principal authorized to request issuance.
    pub issuer: Principal,
}

/// One canister recorded for a deployment, with whether an active job still references it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "`active` is a derived summary for display, not a state the record moves through"
)]
pub struct DeploymentCanister {
    /// The canister id.
    pub canister: Principal,
    /// True when at least one non-Failed job for the deployment records this canister.
    pub active: bool,
}

/// Error returned by `upsert_deployment_grant`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum UpsertDeploymentGrantError {
    /// Bootstrap authority has not been seeded yet.
    NoBootstrapAuthority,
    /// Caller is not the governance authority (or the issuer is anonymous).
    Unauthorized,
}

/// One row of the deployment job list. This is an operator view, not the full job record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct DeploymentJobSummary {
    /// Canonical request id.
    pub request_id: [u8; 32],
    /// Current state name.
    pub state_name: String,
    /// Index into `resources` currently being processed.
    pub active_resource_index: u32,
    /// Number of completed management-canister effects.
    pub completed_effect_count: u32,
    /// Resource count for this job.
    pub resource_count: u32,
    /// Graph name requested by the job.
    pub graph_name: String,
    /// Reserved graph id, if the job reserved one.
    pub reserved_graph_id: Option<u32>,
    /// Creation timestamp (IC NNS nanoseconds).
    pub created_at_ns: u64,
    /// Last transition timestamp (IC NNS nanoseconds).
    pub last_transition_ns: u64,
}

/// Errors from an explicit Managed -> `SelfCustody` controller handover.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum TakeOwnershipError {
    /// The caller is not the deployment's owner.
    Unauthorized,
    /// No deployment record has this id.
    UnknownDeployment,
    /// The deployment is already self-custodied.
    AlreadySelfCustody,
    /// A controller update failed and every canister changed so far was rolled back; the deployment
    /// stays Managed and the call can be retried.
    ManagementCallFailed,
    /// A controller update failed and the rollback could not be confirmed on some canisters, which
    /// need repair.
    RollbackFailed {
        /// Canisters whose rollback to the previous controller could not be confirmed.
        canisters: Vec<Principal>,
    },
    /// The deployment record has no operator or could not be marked self-custodied.
    InvalidState,
}

/// Errors from a governance repair of a Managed deployment's owner.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum DeploymentOwnerUpdateError {
    /// The caller is not the governance authority.
    Unauthorized,
    /// No deployment record has this id.
    UnknownDeployment,
    /// The new owner is the anonymous principal.
    AnonymousOwner,
    /// The deployment is self-custodied (or its record does not fit Managed custody), so its owner
    /// changes through a controller handover instead.
    SelfCustody,
    /// The deployment record is in a state the owner update cannot apply to.
    InvalidState,
}

/// Errors from a governance transfer of a `SelfCustody` deployment's owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum SelfCustodyTransferError {
    /// The caller is not the governance authority.
    Unauthorized,
    /// No deployment record has this id.
    UnknownDeployment,
    /// The new owner is the anonymous principal.
    AnonymousOwner,
    /// The deployment is Managed, not self-custodied.
    Managed,
    /// The new owner is already the owner.
    SameOwner,
    /// A controller update failed and every canister changed so far was rolled back to the previous
    /// owner; the call can be retried.
    ManagementCallFailed,
    /// A controller update failed and the rollback could not be confirmed on some canisters, which
    /// need repair.
    RollbackFailed {
        /// Canisters whose rollback to the previous controller could not be confirmed.
        canisters: Vec<Principal>,
    },
    /// The controllers moved but the record could not be updated; they were moved back to the
    /// previous owner.
    InvalidState,
}

/// Read view of one applied billing grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct BillingGrantView {
    /// Billing authority that applied the grant.
    pub authority: Principal,
    /// Caller-chosen key that makes a repeated grant a replay.
    pub idempotency_key: [u8; 32],
    /// Deployment the grant credits.
    pub deployment_id: gleaph_graph_kernel::provisioning::DeploymentId,
    /// Credit granted to the deployment, in cycles.
    pub amount: u128,
    /// When the grant was applied (IC NNS nanoseconds).
    pub credited_at_ns: u64,
    /// When the grant was fully reversed (IC NNS nanoseconds); `None` while it stands.
    pub reversed_at_ns: Option<u64>,
}

/// Read view of one provisioning job, exposed to the deployment read authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "`is_authorized_caller` answers a question about the caller, not about the job"
)]
pub struct ProvisionJobView {
    /// Canonical request id.
    pub request_id: [u8; 32],
    /// Deployment the job provisions for.
    pub deployment_id: gleaph_graph_kernel::provisioning::DeploymentId,
    /// Graph id reserved by the job, if it reserved one.
    pub reserved_graph_id: Option<gleaph_graph_kernel::entry::GraphId>,
    /// Graph name requested by the job.
    pub graph_name: String,
    /// Current state name.
    pub state_name: String,
    /// Index into `resources` currently being processed.
    pub active_resource_index: u32,
    /// Number of completed management-canister effects.
    pub completed_effect_count: u32,
    /// Resources the job provisions, in processing order.
    pub resources: Vec<ResourceJobView>,
    /// Whether the caller is the job's end user; grant holders and governance may read jobs they
    /// do not own.
    pub is_authorized_caller: bool,
}

/// One resource recorded by a provisioning job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct ResourceJobView {
    /// Which logical resource of the deployment this entry provisions.
    pub logical_resource: gleaph_graph_kernel::provisioning::LogicalResource,
    /// Created canister; `None` until canister creation completes.
    pub canister_id: Option<Principal>,
    /// Hash of the installed artifact; `None` until install completes.
    pub artifact_hash: Option<[u8; 32]>,
}

/// Why a deployment was suspended. Free text is retained verbatim in the audit record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct DeploymentTermination {
    /// Suspended deployment.
    pub deployment_id: gleaph_graph_kernel::provisioning::DeploymentId,
    /// Caller that requested the suspension.
    pub initiator: Principal,
    /// Free-text reason given by the initiator.
    pub reason: String,
    /// Where the termination stands.
    pub state: DeploymentTerminationState,
    /// When the suspension was requested (IC NNS nanoseconds).
    pub requested_at_ns: u64,
    /// End of the 30-day grace period before deletion may proceed without a governance force
    /// (IC NNS nanoseconds).
    pub grace_until_ns: u64,
    /// When the suspension was cancelled (IC NNS nanoseconds), if it was.
    pub cancelled_at_ns: Option<u64>,
    /// When deletion completed (IC NNS nanoseconds), if it did.
    pub deleted_at_ns: Option<u64>,
    /// Set when the grace sweep marked this record; deletion still needs an explicit call.
    pub grace_expired_at_ns: Option<u64>,
    /// Every canister the suspension stopped (or will stop).
    pub canisters: Vec<Principal>,
    /// Remaining stop list while `SuspensionPending`.
    pub pending_canisters: Vec<Principal>,
}

/// Phase 1 termination state. Deletion is deliberately absent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum DeploymentTerminationState {
    /// Persisted before the first stop call; `pending_canisters` is the retry list.
    SuspensionPending,
    /// Every recorded canister is stopped; data is retained.
    Suspended,
    /// Suspension was cancelled and the canisters were started again.
    Cancelled,
    /// The grace period expired and the sweep recorded it; deletion is still explicit.
    GraceExpired,
    /// Deletion is in progress; `pending_canisters` is the retry list.
    Deleting,
    /// Every recorded canister was deleted; the record remains as audit history.
    Deleted,
}

/// One `CleanupPending` job a cleanup sweep attempted, as it stands after the attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct CleanupSweepJob {
    /// Deployment the job belongs to.
    pub deployment_id: gleaph_graph_kernel::provisioning::DeploymentId,
    /// Canonical request id of the job.
    pub request_id: [u8; 32],
    /// Where the job ended up after this attempt.
    pub outcome: CleanupSweepOutcome,
}

/// Where a swept job ended up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum CleanupSweepOutcome {
    /// Every created canister is gone; the job is `Failed` and its intent claims are released.
    Completed,
    /// A stop/delete call failed again; the job stays `CleanupPending` with these canisters.
    StillPending {
        /// Canisters still to stop and delete.
        remaining: Vec<Principal>,
    },
}

/// Errors from the cleanup sweep.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum CleanupSweepError {
    /// The caller is neither the operator nor the governance authority.
    Unauthorized,
}

/// Errors from suspension/cancellation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum DeploymentTerminationError {
    /// The caller may not act on this deployment.
    Unauthorized,
    /// No deployment record has this id.
    UnknownDeployment,
    /// A canonical job is not terminal; finish or repair it first.
    ActiveJob,
    /// The deployment is already suspended (or pending suspension, or past its grace period).
    AlreadySuspended,
    /// The deployment has no suspension this call can act on.
    NotSuspended,
    /// The 30-day grace period has not expired and the caller is not governance-forcing.
    GraceNotExpired,
    /// A positive deployment credit remains; settle it before deleting.
    CreditNotSettled,
    /// The confirmation principal does not match the deployment.
    ConfirmationMismatch,
    /// Deletion already completed.
    AlreadyDeleted,
    /// One or more management calls failed; retry with the same request.
    ManagementCallFailed {
        /// Canisters whose stop or delete call failed.
        canisters: Vec<Principal>,
    },
}

/// Outcome of deleting one failed-job canister during repair.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum FailedCanisterRepair {
    /// The canister was stopped and deleted.
    Deleted,
    /// The canister no longer exists, so nothing was deleted.
    AlreadyAbsent,
    /// The canister became active again between the scan and the delete.
    SkippedActive,
    /// Stop/delete failed; the reason is retained for the operator.
    Failed {
        /// Error text from the failed management call.
        reason: String,
    },
}

#[cfg(feature = "stable")]
#[expect(
    clippy::expect_used,
    reason = "Storable cannot return an error: a stored value that fails to encode or decode is a broken invariant"
)]
mod stable {
    use super::BootstrapAuthEntry;
    use candid::{Decode, Encode};
    use ic_stable_structures::storable::{Bound, Storable};
    use std::borrow::Cow;

    impl Storable for super::DeploymentGrantScope {
        const BOUND: Bound = Bound::Bounded {
            max_size: 1,
            is_fixed_size: true,
        };

        fn to_bytes(&self) -> Cow<'_, [u8]> {
            Cow::Owned(self.into_bytes())
        }

        fn into_bytes(self) -> Vec<u8> {
            vec![match self {
                Self::OwnDeployment => 0,
                Self::Relay => 1,
            }]
        }

        fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
            match bytes.first() {
                Some(0) => Self::OwnDeployment,
                Some(1) => Self::Relay,
                other => panic!("unknown DeploymentGrantScope tag: {other:?}"),
            }
        }
    }

    impl Storable for super::DeploymentTermination {
        const BOUND: Bound = Bound::Unbounded;

        fn to_bytes(&self) -> Cow<'_, [u8]> {
            Cow::Owned(Encode!(self).expect("encode DeploymentTermination"))
        }

        fn into_bytes(self) -> Vec<u8> {
            Encode!(&self).expect("encode DeploymentTermination")
        }

        fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
            Decode!(bytes.as_ref(), Self).expect("decode DeploymentTermination")
        }
    }

    impl Storable for BootstrapAuthEntry {
        const BOUND: Bound = Bound::Unbounded;

        fn to_bytes(&self) -> Cow<'_, [u8]> {
            Cow::Owned(Encode!(self).expect("encode BootstrapAuthEntry"))
        }

        fn into_bytes(self) -> Vec<u8> {
            Encode!(&self).expect("encode BootstrapAuthEntry")
        }

        fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
            Decode!(bytes.as_ref(), Self).expect("decode BootstrapAuthEntry")
        }
    }
}
