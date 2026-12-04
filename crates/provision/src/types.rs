//! Provision canister public types and stable-memory encodings.

use candid::{CandidType, Decode, Encode, Principal};
use gleaph_graph_kernel::entry::GraphId;
pub use gleaph_graph_kernel::provisioning::ControllerMode;
use gleaph_graph_kernel::provisioning::DeploymentId;
use ic_stable_structures::storable::{Bound as StorableBound, Storable};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;

// Re-exports for the catalog key and the lock key (P2-5, P2-A).
// P1-A: `IntentLockMarker` is `pub(crate)` in router and cannot be re-exported.
// Use the provision-local marker defined below.
pub use gleaph_graph_kernel::provisioning::{LogicalResource, ProvisioningIntentKey};

pub use gleaph_graph_kernel::provisioning::wire::{
    AdmissionQuote, AdmissionQuoteError, CreatedResource, ProvisionRequest, ProvisionResult,
    ProvisionResultOutcome, ProvisionableResource, ResourceDeletionError, ResourceDeletionRequest,
    ResourceDeletionResponse, ResourceDeletionResult, RouterRegistrationAck,
    RouterRegistrationAckResponse, RouterRegistrationAckResult,
};

// === Provision-local intent lock marker (P1-A) ===
//
// Mirrors the router's `IntentLockMarker` (zero bytes, Unbounded) but is
// owned by the provision crate so it does not require a cross-crate visibility change to
// router. Encoded as an empty byte string; the assertion in `from_bytes` is fail-closed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProvisionIntentLockMarker;

impl Storable for ProvisionIntentLockMarker {
    // P2-D: router's `IntentLockMarker` uses `StorableBound::Unbounded` deliberately
    // (the unit-struct comment at types.rs:735 avoids the `()` Storable ambiguity
    // for the Bounded-0 path; Unbounded with zero-byte payload is the established pattern).
    // Match it exactly so Map 3's on-disk layout stays consistent with Router Map 47.
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(&[])
    }

    fn into_bytes(self) -> Vec<u8> {
        Vec::new()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        assert!(
            bytes.as_ref().is_empty(),
            "ProvisionIntentLockMarker is zero bytes"
        );
        Self
    }
}

// === Deployment grants (stable region 0) ===
//
// A deployment grant is a single principal authorized to request issuance. The store is a set of
// authorized issuers, not a deployment binding: an own-deployment issuer (a Router) names itself,
// while a trusted relay (the Account canister) names the account it issues for and carries the
// end user in `authorized_caller`. See `DeploymentGrantStore` (stable/store.rs).

// === Job state machine (stable regions 1–3) ===

/// Per-resource entry inside a `ProvisionJobRecord`. `current_state` lives on the parent
/// record (one linear machine per slice, indexed by `active_resource_index`); there is no
/// separate per-resource `ResourceJobState` enum in this slice. When a resource completes,
/// the parent `JobState` advances and `active_resource_index` moves to the next entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct ResourceJobEntry {
    /// The resource this entry issues.
    pub logical_resource: LogicalResource,
    /// None until canister creation completes.
    pub canister_id: Option<Principal>,
    /// Artifact hash set after install.
    pub artifact_hash: Option<[u8; 32]>,
}

// ResourceJobEntry is nested inside ProvisionJobRecord; it does not need its own Storable
// impl because it is encoded via the outer candid Encode!/Decode! body of
// `ProvisionJobStableRecord::V1` (P2-1).

/// One durable Router issuance reservation. The ledger is an index, not a second job state:
/// canonical `ProvisionJobRecord` remains the source of truth for state and resources.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IssuanceRecord {
    /// The job that holds the deployment's one Router issuance.
    pub request_id: [u8; 32],
}

impl Storable for IssuanceRecord {
    const BOUND: StorableBound = StorableBound::Bounded {
        max_size: 32,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(&self.request_id)
    }

    fn into_bytes(self) -> Vec<u8> {
        self.request_id.to_vec()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let mut request_id = [0u8; 32];
        request_id.copy_from_slice(bytes.as_ref());
        Self { request_id }
    }
}

/// One admission's cycle split. The cost is consumed by resource work; the fee and reserve are
/// withheld for the operating company and compensation pool. `total` is never stored separately.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct AdmissionCharge {
    /// Cycles spent on the resource work itself.
    pub cost: u128,
    /// Platform fee, withheld into `ServiceLedger::platform_fees`.
    pub fee: u128,
    /// Compensation reserve, withheld into `ServiceLedger::compensation_reserve`.
    pub reserve: u128,
}

impl AdmissionCharge {
    /// Sum of cost, fee and reserve in cycles.
    ///
    /// # Errors
    ///
    /// Returns `ArithmeticOverflow` when the sum exceeds `u128::MAX`.
    pub fn total(self) -> Result<u128, ArithmeticOverflow> {
        self.cost
            .checked_add(self.fee)
            .and_then(|value| value.checked_add(self.reserve))
            .ok_or(ArithmeticOverflow)
    }
}

/// Global accounting for the parts of an admission that are not resource cost. This is an ledger
/// of withheld cycles, not a transfer to another canister.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct ServiceLedger {
    /// Withheld platform fees in cycles, not yet withdrawn.
    pub platform_fees: u128,
    /// Withheld compensation reserve in cycles, not yet withdrawn.
    pub compensation_reserve: u128,
}

impl Storable for ServiceLedger {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode ServiceLedger"))
    }

    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("encode ServiceLedger")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(&bytes, ServiceLedger).expect("decode ServiceLedger")
    }
}

/// Which withheld pool a withdrawal debits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum WithdrawalKind {
    /// Debit `ServiceLedger::platform_fees`.
    PlatformFees,
    /// Debit `ServiceLedger::compensation_reserve`.
    CompensationReserve,
}

/// Durable status of one withdrawal request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum WithdrawalStatus {
    /// The ledger is debited and the transfer has not finished, or its outcome is unknown.
    Pending,
    /// The destination accepted the cycles.
    Completed,
    /// The transfer failed and the ledger was restored; holds the failure detail.
    Failed(String),
}

/// Idempotency identity and result of one external cycles withdrawal.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, CandidType,
)]
pub struct WithdrawalKey {
    /// The operator that requested the withdrawal.
    pub authority: Principal,
    /// Caller-chosen key; a repeat with the same key replays instead of transferring again.
    pub idempotency_key: [u8; 32],
}

impl Storable for WithdrawalKey {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode WithdrawalKey"))
    }

    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("encode WithdrawalKey")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(&bytes, WithdrawalKey).expect("decode WithdrawalKey")
    }
}

/// ADR 0138: the durable progress of deleting one issued canister, keyed by
/// that canister in `MemoryId` 23. It is written before the first management call, so a retry
/// resumes the same deletion instead of starting another, and it stays after `Deleted` so a
/// replay answers from it and every deployment scan can leave the canister out.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct ResourceDeletionRecord {
    /// The deployment that issued the canister.
    pub deployment_id: DeploymentId,
    /// The resource the canister served.
    pub logical_resource: LogicalResource,
    /// How far the deletion has got.
    pub state: ResourceDeletionState,
    /// When the deletion was first requested, in IC nanoseconds.
    pub requested_at_ns: u64,
}

impl ResourceDeletionRecord {
    /// `true` when the record is the deletion of `resource` for `deployment_id`.
    pub(crate) fn matches(&self, deployment_id: DeploymentId, resource: LogicalResource) -> bool {
        self.deployment_id == deployment_id && self.logical_resource == resource
    }
}

/// Progress of one resource deletion (ADR 0138).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum ResourceDeletionState {
    /// Recorded; the canister may be running, stopped, or already gone.
    DeletePending,
    /// `delete_canister` succeeded, or the canister was confirmed absent.
    Deleted {
        /// When the deletion finished, in IC nanoseconds.
        deleted_at_ns: u64,
    },
}

impl Storable for ResourceDeletionRecord {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode ResourceDeletionRecord"))
    }

    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("encode ResourceDeletionRecord")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(&bytes, ResourceDeletionRecord).expect("decode ResourceDeletionRecord")
    }
}

/// One withdrawal, keyed by [`WithdrawalKey`]. `amount` is cycles reserved from the ledger
/// before the transfer and only finalized after the destination accepted them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct WithdrawalRecord {
    /// The pool the amount is debited from.
    pub kind: WithdrawalKind,
    /// The canister receiving the cycles.
    pub destination: Principal,
    /// Cycles to transfer.
    pub amount: u128,
    /// Where the transfer stands.
    pub status: WithdrawalStatus,
}

impl Storable for WithdrawalRecord {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode WithdrawalRecord"))
    }

    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("encode WithdrawalRecord")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(&bytes, WithdrawalRecord).expect("decode WithdrawalRecord")
    }
}

/// Checked arithmetic failures are distinct from credit errors so callers do not guess.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArithmeticOverflow;

/// Durable deployment-scoped settings and cycles credit. Keyed by `DeploymentId` in `MemoryId` 17.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct DeploymentRecord {
    /// The deployment's owner; for `SelfCustody`, also a controller of its canisters.
    pub owner: Principal,
    /// Who controls the deployment's canisters.
    pub controller_mode: ControllerMode,
    /// Operator snapshot taken at first issuance; `Some` exactly when Managed.
    pub operator: Option<Principal>,
    /// Prepaid credit in cycles that admissions are charged against.
    pub credit_cycles: u128,
}

impl Storable for DeploymentRecord {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode DeploymentRecord"))
    }

    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("encode DeploymentRecord")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(&bytes, DeploymentRecord).expect("decode DeploymentRecord")
    }
}

/// Error surface for the governance-only service-config update.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum ServiceConfigUpdateError {
    /// The caller is not governance.
    Unauthorized,
    /// The new version is not above the current one.
    StaleVersion,
    /// The store rejected the config (rates above 100 % or an anonymous principal).
    InvalidConfig,
}

/// Request to move withheld cycles to a destination canister.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct WithdrawArgs {
    /// Caller-chosen key; a repeat with the same key replays instead of transferring again.
    pub idempotency_key: [u8; 32],
    /// The pool to debit.
    pub kind: WithdrawalKind,
    /// The canister receiving the cycles; must not be anonymous or Provision itself.
    pub destination: Principal,
    /// Cycles to transfer; must be non-zero.
    pub amount: u128,
}

/// Outcome of a completed withdrawal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct WithdrawResult {
    /// Cycles transferred.
    pub amount: u128,
    /// `true` when the key was already completed and nothing was transferred this time.
    pub replayed: bool,
}

/// Why a withdrawal or a withheld-ledger read was refused or did not complete.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum WithdrawError {
    /// The caller is not the operator (or governance, for the ledger read).
    Unauthorized,
    /// No operator is configured.
    OperatorNotConfigured,
    /// The destination is the anonymous principal.
    AnonymousDestination,
    /// The destination is Provision itself.
    InvalidDestination,
    /// The amount is zero.
    AmountZero,
    /// The pool holds fewer cycles than the amount.
    InsufficientLedger,
    /// The key was used with other arguments, or its transfer is still pending.
    IdempotencyConflict,
    /// The key's earlier transfer failed; retry with a new key.
    PreviousAttemptFailed,
    /// The withdrawal record or the ledger is in an unexpected state.
    InvalidState,
    /// The transfer outcome is unknown; the debit and `Pending` record stay for
    /// reconciliation.
    TransferPending,
    /// The management canister rejected the transfer; the ledger was restored.
    TransferFailed(String),
}

/// Error surface of the deployment read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum DeploymentQueryError {
    /// The caller lacks read authority for the deployment.
    Unauthorized,
    /// The deployment is not known to Provision.
    UnknownDeployment,
}

/// Errors from pre-registering a deployment before any job exists.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum InitializeDeploymentError {
    /// The caller is neither the owner nor a grant holder allowed to name the deployment.
    Unauthorized,
    /// The owner is the anonymous principal.
    AnonymousOwner,
    /// A Managed deployment needs an operator, and none is configured.
    MissingOperator,
    /// The deployment is already recorded with the other controller mode.
    ControllerModeMismatch,
    /// The deployment is already recorded with a different owner.
    OwnerMismatch,
    /// The deployment is already recorded with a different operator.
    OperatorMismatch,
    /// The store failed in a way this call does not expect.
    InvalidState,
}

/// Arguments for pre-registering a deployment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct InitializeDeploymentArgs {
    /// The deployment to register.
    pub deployment_id: DeploymentId,
    /// The deployment's owner; must not be anonymous.
    pub owner: Principal,
    /// Who will control the deployment's canisters.
    pub controller_mode: ControllerMode,
}

/// Idempotency key for a billing credit grant. The authority is part of the key so two billing
/// services cannot collide on the same external payment id.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BillingGrantKey {
    /// The billing authority that applied the grant.
    pub authority: Principal,
    /// The authority's external payment id.
    pub idempotency_key: [u8; 32],
}

impl Storable for BillingGrantKey {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.clone().into_bytes())
    }

    fn into_bytes(self) -> Vec<u8> {
        let principal = self.authority.as_slice();
        let mut out = Vec::with_capacity(1 + principal.len() + 32);
        out.push(principal.len() as u8);
        out.extend_from_slice(principal);
        out.extend_from_slice(&self.idempotency_key);
        out
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let bytes = bytes.as_ref();
        let principal_len = bytes[0] as usize;
        let principal = Principal::from_slice(&bytes[1..=principal_len]);
        let mut idempotency_key = [0u8; 32];
        idempotency_key.copy_from_slice(&bytes[1 + principal_len..1 + principal_len + 32]);
        Self {
            authority: principal,
            idempotency_key,
        }
    }
}

/// Durable record of one applied billing grant. The grant is a credit, not a cycle transfer; the
/// operating company has already received the fiat (or other consideration) off-chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct BillingGrantRecord {
    /// The deployment that received the credit.
    pub deployment_id: DeploymentId,
    /// Credited cycles.
    pub amount: u128,
    /// When the grant was applied, in IC nanoseconds.
    pub credited_at_ns: u64,
    /// Set once by a full reversal; a reversed grant is never applied twice.
    pub reversed_at_ns: Option<u64>,
}

impl Storable for BillingGrantRecord {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode BillingGrantRecord"))
    }

    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("encode BillingGrantRecord")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(&bytes, BillingGrantRecord).expect("decode BillingGrantRecord")
    }
}

/// Arguments for `grant_credit`, sent by the billing authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct GrantCreditArgs {
    /// The deployment to credit; it must already be registered.
    pub deployment_id: DeploymentId,
    /// Cycles to credit; must be non-zero.
    pub amount: u128,
    /// External payment id; a replay with the same id and payload is a no-op.
    pub idempotency_key: [u8; 32],
}

/// Outcome of `grant_credit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct GrantCreditResult {
    /// The credited deployment.
    pub deployment_id: DeploymentId,
    /// Cycles granted.
    pub amount: u128,
    /// The deployment's credit balance after the call.
    pub credit_cycles: u128,
    /// `true` when the grant was already applied and nothing was added this time.
    pub replayed: bool,
}

/// Arguments for `reverse_credit`, sent by the billing authority.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct ReverseCreditArgs {
    /// The authority that applied the grant; must not be anonymous.
    pub grant_authority: Principal,
    /// The external payment id the grant was applied under.
    pub idempotency_key: [u8; 32],
}

/// Outcome of `reverse_credit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct ReverseCreditResult {
    /// The deployment the credit was taken from.
    pub deployment_id: DeploymentId,
    /// Cycles reversed (the full grant).
    pub amount: u128,
    /// The deployment's credit balance after the call.
    pub credit_cycles: u128,
    /// `true` when the grant was already reversed and nothing was taken this time.
    pub replayed: bool,
}

/// Why a credit reversal was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum ReverseCreditError {
    /// The caller is not the billing authority.
    Unauthorized,
    /// No billing authority is configured.
    BillingAuthorityNotConfigured,
    /// No grant exists under the authority and key.
    UnknownGrant,
    /// The grant authority is the anonymous principal.
    AnonymousGrantAuthority,
    /// The deployment holds less credit than the grant, which was already spent.
    InsufficientCredit,
    /// The grant's deployment record is missing.
    InvalidState,
}

/// Why a credit grant was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum GrantCreditError {
    /// The caller is not the billing authority.
    Unauthorized,
    /// No billing authority is configured.
    BillingAuthorityNotConfigured,
    /// The deployment is not registered.
    UnknownDeployment,
    /// The amount is zero.
    AmountZero,
    /// The key was already used for another deployment or amount.
    IdempotencyConflict,
    /// The credit balance would overflow `u128`.
    CreditOverflow,
    /// The store failed in a way this call does not expect.
    InvalidState,
}

/// Whether a grant was applied now or was already applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantOutcome {
    /// The grant was applied by this call.
    Granted,
    /// The grant was already applied; nothing changed.
    Replayed,
}

/// Versioned commercial policy. One stable cell (`MemoryId` 18); changes apply to new jobs only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct ServiceConfig {
    /// Policy version; each update must raise it.
    pub version: u32,
    /// Production default is true. Test fixtures explicitly disable payment.
    pub require_prepaid_admission: bool,
    /// Platform fee in basis points of the admission cost.
    pub platform_fee_bps: u16,
    /// Compensation reserve in basis points of the admission cost.
    pub reserve_bps: u16,
    /// Intended cap, in cycles, on a compensation paid from the reserve. Only stored by
    /// `admin_set_service_config`: no code reads it, and no compensation payout exists (the
    /// reserve leaves only through an operator `withdraw_fees`).
    pub compensation_cap_cycles: u128,
    /// Intended bit set of failure classes the reserve compensates. Only stored by
    /// `admin_set_service_config`: no code reads it, and no bit is defined anywhere.
    pub covered_failure_classes: u32,
    /// Operator for Managed deployments, withdrawals and sweeps. `None` disables them.
    pub operator: Option<Principal>,
    /// The only principal allowed to grant fiat-backed credit. `None` disables grants.
    pub billing_authority: Option<Principal>,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            version: 1,
            require_prepaid_admission: true,
            platform_fee_bps: 0,
            reserve_bps: 0,
            compensation_cap_cycles: 0,
            covered_failure_classes: 0,
            operator: None,
            billing_authority: None,
        }
    }
}

impl ServiceConfig {
    /// Split an admission cost into resource cost, platform fee and reserve. All arithmetic is
    /// checked; a misconfigured rate fails closed rather than rounding into a negative balance.
    ///
    /// # Errors
    ///
    /// Returns `ArithmeticOverflow` when a rate product or the total exceeds `u128::MAX`.
    pub fn admission_charge(self, cost: u128) -> Result<AdmissionCharge, ArithmeticOverflow> {
        let ten_thousand = 10_000u128;
        let fee = cost
            .checked_mul(u128::from(self.platform_fee_bps))
            .ok_or(ArithmeticOverflow)?
            / ten_thousand;
        let reserve = cost
            .checked_mul(u128::from(self.reserve_bps))
            .ok_or(ArithmeticOverflow)?
            / ten_thousand;
        let charge = AdmissionCharge { cost, fee, reserve };
        charge.total()?;
        Ok(charge)
    }
}

impl Storable for ServiceConfig {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode ServiceConfig"))
    }

    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("encode ServiceConfig")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(&bytes, ServiceConfig).expect("decode ServiceConfig")
    }
}

/// Canonical job record persisted by Provision (ADR 0035).
/// Stable key: (`request_id`, `deployment_id`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct ProvisionJobRecord {
    /// Caller-chosen request id; with `deployment_id` it keys the job.
    pub request_id: [u8; 32],
    /// The deployment the job issues resources for.
    pub deployment_id: DeploymentId,
    /// Intent of the request, used for the intent ownership and lock maps.
    pub intent_key: ProvisioningIntentKey,
    /// Graph id reserved by the Router for this job, if any.
    pub reserved_graph_id: Option<GraphId>,
    /// Name of the graph being provisioned.
    pub graph_name: String,
    /// The end user the issuer acted for.
    pub authorized_caller: Principal,
    /// Release the job installs, pinned to the active release when the job first deploys and
    /// kept for every later resource and retry, so an activation never mixes releases inside one
    /// job. `None` until a release is active: the job then waits in `Reserved`. Callers do not
    /// pick the release; the operator does, by activating one.
    pub release_id: Option<String>,
    /// Service policy version accepted under. Later policy changes apply only to new jobs.
    pub service_config_version: u32,
    /// The split reserved by this admission. Zero for a replay or an unpaid test admission.
    pub admission_charge: AdmissionCharge,
    /// Set once when a no-effect admission is refunded, so a second refund cannot double-credit.
    pub admission_refunded: bool,
    /// Digest of the complete immutable accepted request envelope. A same-key request with any
    /// different effect-bearing field is a conflict and cannot join this job.
    pub immutable_request_digest: [u8; 32],
    /// One entry per resource, in issue order.
    pub resources: Vec<ResourceJobEntry>,
    /// Where the job stands; see the transition table below.
    pub current_state: JobState,
    /// Tracks which resource is currently being processed (index into resources).
    pub active_resource_index: usize,
    /// Number of management-canister calls already completed for this job.
    pub completed_effect_count: u32,
    /// Timestamp (IC NNS timestamp) when the job was created.
    pub created_at_ns: u64,
    /// Timestamp when the job last transitioned state.
    pub last_transition_ns: u64,
}

impl Storable for ProvisionJobRecord {
    const BOUND: StorableBound = StorableBound::Unbounded;
    // Encode/Decode via ProvisionJobStableRecord::V1 wrapper (P2-1).
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(
            Encode!(&ProvisionJobStableRecord::V1(self.clone()))
                .expect("encode ProvisionJobRecord"),
        )
    }
    fn into_bytes(self) -> Vec<u8> {
        Encode!(&ProvisionJobStableRecord::V1(self)).expect("encode ProvisionJobRecord")
    }
    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        match Decode!(bytes.as_ref(), ProvisionJobStableRecord).expect("decode ProvisionJobRecord")
        {
            ProvisionJobStableRecord::V1(v1) => v1,
        }
    }
}

#[derive(Clone, Debug, CandidType, Serialize, Deserialize)]
pub(crate) enum ProvisionJobStableRecord {
    V1(ProvisionJobRecord),
}

/// Top-level job state (ADR 0035 full linear machine; P1-3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum JobState {
    /// Accepted, nothing reserved yet.
    Submitted,
    /// Intent locks and admission are held.
    Reserved,
    /// Canister creation is in flight for the active resource.
    CreatePending,
    /// The active resource's canister exists.
    CanisterCreated,
    /// Code install is in flight for the active resource.
    InstallPending,
    /// The active resource is installed.
    Installed,
    /// Waiting for the Router to acknowledge the graph registration.
    RouterRegistrationPending,
    /// Every resource is issued and registered. Terminal.
    Completed,
    /// Issuance failed after an external effect. `remaining` lists created canisters whose
    /// stop/delete has not been confirmed yet; a replay of the same request resumes cleanup.
    CleanupPending {
        /// Why the issuance failed.
        reason: String,
        /// Created canisters still to stop and delete.
        remaining: Vec<Principal>,
    },
    /// Issuance failed and cleanup is done. Terminal.
    Failed {
        /// Why the issuance failed.
        reason: String,
    },
}

pub(crate) fn state_name(state: &JobState) -> &'static str {
    match state {
        JobState::Submitted => "Submitted",
        JobState::Reserved => "Reserved",
        JobState::CreatePending => "CreatePending",
        JobState::CanisterCreated => "CanisterCreated",
        JobState::InstallPending => "InstallPending",
        JobState::Installed => "Installed",
        JobState::RouterRegistrationPending => "RouterRegistrationPending",
        JobState::Completed => "Completed",
        JobState::CleanupPending { .. } => "CleanupPending",
        JobState::Failed { .. } => "Failed",
    }
}

pub(crate) fn is_terminal_state(state: &JobState) -> bool {
    matches!(state, JobState::Completed | JobState::Failed { .. })
}

// === Legal `JobState` transition table (P2-E) ===
//
// Derived from ADR 0035's durable job state. The table is:
//
//   1. Linear forward sequence (the only path to `Completed`):
//        Submitted                          -> Reserved
//        Reserved                           -> CreatePending
//        CreatePending                      -> CanisterCreated
//        CanisterCreated                    -> InstallPending
//        InstallPending                     -> Installed
//        Installed                          -> RouterRegistrationPending
//        RouterRegistrationPending          -> Completed
//
//   1b. A multi-resource request re-enters the create half from `Installed`:
//        Installed -> CreatePending (the *next* resource starts its own cycle)
//
//   2. Failure path: any non-terminal state may transition to `Failed { reason }`. The
//      transition MUST record the reason. `Completed` and `Failed` are terminal — no
//      transition leaves a terminal state.
//
// Explicitly illegal: skipping a forward step, reversing a forward step, leaving a terminal
// state (Completed / Failed -> anything).
//
// Caller (`advance_state`) treats the result as a hard gate: `false` becomes
// `Err(JobAdvanceError::InvalidTransition)` and the record is not mutated.
pub(crate) fn is_legal_transition(from: &JobState, to: &JobState) -> bool {
    use JobState::*;
    if matches!(from, Completed | Failed { .. }) {
        return false;
    }
    if let Failed { .. } = to {
        // Any non-terminal -> Failed { reason } is legal.
        return true;
    }
    if matches!(to, CleanupPending { .. }) {
        // Any non-terminal may start cleanup; progress on a cleanup job is also a
        // CleanupPending -> CleanupPending transition that shrinks `remaining`.
        return true;
    }
    matches!(
        (from, to),
        (Submitted, Reserved)
            | (Reserved | Installed, CreatePending)
            | (CreatePending, CanisterCreated)
            | (CanisterCreated, InstallPending)
            | (InstallPending, Installed)
            | (Installed, RouterRegistrationPending)
            | (RouterRegistrationPending, Completed)
    )
}

// === Supporting stable key types ===

/// Canonical primary key for Map 1: `(request_id, deployment_id) -> ProvisionJobRecord`.
/// Mirrors `gleaph_router::types::ProvisioningRequestKey` (P2-3).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProvisionJobRequestKey {
    /// Caller-chosen request id.
    pub request_id: [u8; 32],
    /// The deployment the job belongs to.
    pub deployment_id: DeploymentId,
}

impl ProvisionJobRequestKey {
    /// Key for `request_id` in `deployment_id`.
    #[must_use]
    pub fn new(request_id: &[u8; 32], deployment_id: DeploymentId) -> Self {
        Self {
            request_id: *request_id,
            deployment_id,
        }
    }
}

impl Storable for ProvisionJobRequestKey {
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

// P2-A: JobByDeploymentKey is removed. Map 2 derived key is the re-exported
// `gleaph_graph_kernel::provisioning::ProvisioningIntentKey` (same fields, same encoding, same SSOT
// principle as the accepted P2-5 resolution for Map 3). Map 2 = `(intent) -> ProvisionJobRequestKey`.

// P2-5: `JobIntentLockKey` was removed. The stable region 3 lock key is the re-exported
// `gleaph_graph_kernel::provisioning::ProvisioningIntentKey`, matching Router Map 47.
// === Bootstrap authority + audit types (ADR 0035) ===

/// Durable bootstrap authority singleton stored in `PROVISION_BOOTSTRAP_AUTH` (`MemoryId` 4).
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct BootstrapAuthorityRecord {
    /// The governance principal named at `init`.
    pub governance_principal: Principal,
    /// When `init` seeded it, in IC nanoseconds.
    pub seeded_at_ns: u64,
}

impl Storable for BootstrapAuthorityRecord {
    const BOUND: StorableBound = StorableBound::Unbounded;
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode BootstrapAuthorityRecord"))
    }
    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("encode BootstrapAuthorityRecord")
    }
    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(bytes.as_ref(), Self).expect("decode BootstrapAuthorityRecord")
    }
}

pub use gleaph_provision_api::{
    BillingGrantView, BootstrapAuthAction, BootstrapAuthEntry, CleanupSweepError, CleanupSweepJob,
    CleanupSweepOutcome, DeploymentCanister, DeploymentGrantScope, DeploymentJobSummary,
    DeploymentOwnerUpdateError, DeploymentTermination, DeploymentTerminationError,
    DeploymentTerminationState, FailedCanisterRepair, ProvisionJobView, ResourceJobView,
    SelfCustodyTransferError, TakeOwnershipError, UpsertDeploymentGrantArgs,
    UpsertDeploymentGrantError,
};

/// Internal alias used by handler code and unit tests.
pub type ProvisionAdminError = UpsertDeploymentGrantError;

// === Artifact/release wire types (owned by gleaph-artifact-api) =============

pub use gleaph_artifact_api::types::{
    ArtifactAuditAction, ArtifactAuditEntry, ArtifactAuditOutcome, ArtifactError, ArtifactId,
    ArtifactMetadata, ArtifactPublishMetadataArgs, ArtifactStorageId, ArtifactUpload,
    ArtifactUploadChunkArgs, ArtifactUploadState, ArtifactVerification, CanisterKind, InstallError,
    MAX_ARTIFACT_BYTES, MAX_ARTIFACT_CHUNKS, MAX_ARTIFACT_SEMANTIC_VERSION_LEN,
    ReleaseActivateArgs, ReleaseActivateResult, ReleaseError, ReleaseId, ReleaseInstallArgs,
    ReleaseInstallResult, ReleaseManifest, ReleasePublishArgs,
};

/// Stable key for one chunk of one artifact: fixed-length `(storage_id, chunk_index)` so the
/// compact internal storage id (not the full `ArtifactId`) is carried per chunk row.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, CandidType,
)]
pub struct ArtifactChunkKey {
    /// Internal storage id of the artifact.
    pub storage_id: ArtifactStorageId,
    /// Zero-based chunk position in the artifact.
    pub chunk_index: u32,
}

/// Verified canonical chunk bytes. Named-field wrapper required by the stable Storable contract.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct ArtifactChunk {
    /// The chunk's bytes, verified against its declared hash.
    pub bytes: Vec<u8>,
}

// === Dictionary catalog types (plan 0335 todo 1) ============================

/// Max length of each identifier component (`kind`, `version`) of a `DictCatalogKey`
/// (mirrors `MAX_ARTIFACT_SEMANTIC_VERSION_LEN`).
pub const MAX_DICT_CATALOG_ID_LEN: usize = 128;
/// Hard cap on one catalog entry's accumulated compressed bytes. The measured operating
/// point is 10,892,359 B (ipadic 2.7.0, zstd-19); this bound is fail-closed headroom.
pub const MAX_DICT_CATALOG_COMPRESSED_BYTES: u64 = 32 * 1024 * 1024;

/// Bounded per-principal audit log entries for dictionary catalog operations (R5 strict,
/// mirrors `ARTIFACT_AUDIT_LOG_PER_PRINCIPAL_CAP`).
pub const MAX_DICT_CATALOG_AUDIT_PER_PRINCIPAL_CAP: usize = 1024;

/// Composite stable key identifying one dictionary catalog entry: dictionary kind plus
/// dictionary version (first expected entry: kind "ipadic", version "2.7.0").
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, CandidType,
)]
pub struct DictCatalogKey {
    /// Dictionary kind, such as `ipadic`; at most `MAX_DICT_CATALOG_ID_LEN` bytes.
    pub kind: String,
    /// Dictionary version, such as `2.7.0`; at most `MAX_DICT_CATALOG_ID_LEN` bytes.
    pub version: String,
}

/// Lifecycle of a dictionary catalog entry: Uploading -> Finalized. Finalized is terminal;
/// digest mismatch at finalize is fail-closed and leaves the entry unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum DictCatalogState {
    /// Frames may still be appended.
    Uploading,
    /// Raw metadata is pinned; no more frames are accepted.
    Finalized,
}

/// Catalog entry metadata. Each frame (compressed bytes) lives as a `DictChunk` row in the
/// dedicated chunk region (ADR 0087 chunk-store shape) so the relay (todo 3) can re-stream
/// frame i as relay call i without reassembling the artifact. Frame boundaries are part of
/// the artifact identity: each row is one independent zstd frame whose digest the relay
/// forwards to the text canister for pre-decode verification (plan 0342).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct DictCatalogEntry {
    /// The entry's identity.
    pub key: DictCatalogKey,
    /// Whether frames may still be appended.
    pub state: DictCatalogState,
    /// Number of appended frames. During Uploading, the next append must target this index.
    /// Invariant: `per_frame_digests.len() == chunks_received as usize`.
    pub chunks_received: u32,
    /// Accumulated compressed byte length across all appended frames (status display).
    pub compressed_len: u64,
    /// `xxh3_128` of each appended frame, verified at upload time. Length matches
    /// `chunks_received`; the relay forwards per-frame digests to the text canister.
    pub per_frame_digests: Vec<u128>,
    /// `xxh3_128` over the RAW container, computed off-band by the uploader and pinned as
    /// metadata (Provision never decompresses).
    pub raw_digest: Option<u128>,
    /// Length of the RAW container in bytes, pinned at finalize.
    pub raw_len: Option<u64>,
    /// When the first frame arrived, in IC nanoseconds.
    pub started_at_ns: u64,
    /// When the entry was finalized, in IC nanoseconds.
    pub finalized_at_ns: Option<u64>,
}

/// One compressed zstd frame of a dictionary catalog entry (≤ the kernel relay cap).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct DictChunk {
    /// The frame's compressed bytes.
    pub bytes: Vec<u8>,
}

/// Stable key for one chunk of one catalog entry.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, CandidType,
)]
pub struct DictChunkKey {
    /// The entry the frame belongs to.
    pub catalog_key: DictCatalogKey,
    /// Zero-based frame position.
    pub chunk_index: u32,
}

/// Bytes-free status view returned by the three dictionary catalog endpoints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct DictCatalogStatus {
    /// The entry's identity.
    pub key: DictCatalogKey,
    /// Whether frames may still be appended.
    pub state: DictCatalogState,
    /// Number of appended frames; the next upload must use this index.
    pub chunks_received: u32,
    /// Accumulated compressed bytes across all frames.
    pub compressed_len: u64,
    /// `xxh3_128` of each frame, verified at upload time (empty while Uploading with no
    /// frames yet — length always equals `chunks_received`).
    pub per_frame_digests: Vec<u128>,
    /// `xxh3_128` of the RAW container; `None` until finalized.
    pub raw_digest: Option<u128>,
    /// Length of the RAW container in bytes; `None` until finalized.
    pub raw_len: Option<u64>,
}

/// Arguments for `admin_upload_dict_catalog_chunk`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct DictCatalogUploadChunkArgs {
    /// The entry to append to.
    pub key: DictCatalogKey,
    /// Frame position; must equal `chunks_received`, or name an already stored frame for a
    /// replay.
    pub chunk_index: u32,
    /// `xxh3_128` over `bytes` (frame i's digest, verified before the row is appended).
    pub frame_digest: u128,
    /// One compressed zstd frame, at most the kernel relay cap.
    pub bytes: Vec<u8>,
}

/// Arguments for `admin_finalize_dict_catalog`. The former whole-stream compressed digest
/// is gone: rows are digest-verified at upload time (plan 0342), so finalize only pins the
/// raw metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct DictCatalogFinalizeArgs {
    /// The entry to finalize.
    pub key: DictCatalogKey,
    /// `xxh3_128` over the RAW container (pinned as metadata, never verified here).
    pub raw_digest: u128,
    /// Length of the RAW container in bytes; must be non-zero.
    pub raw_len: u64,
}

/// Errors returned by dictionary catalog ingress methods.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum DictCatalogError {
    /// The caller is not the bootstrap governance principal.
    Unauthorized,
    /// No entry exists for the key.
    NotFound(DictCatalogKey),
    /// `kind` or `version` is longer than `max` bytes.
    IdentifierTooLong {
        /// The identifier length limit.
        max: u32,
    },
    /// The frame has no bytes.
    EmptyChunk,
    /// The frame is longer than the kernel relay cap.
    ChunkTooLarge {
        /// The frame's length in bytes.
        len: u64,
        /// The relay cap in bytes.
        max: u32,
    },
    /// Append received at an index other than the next append position.
    ChunkOutOfOrder {
        /// The next append position.
        expected_chunk_index: u32,
        /// The index the call named.
        received: u32,
    },
    /// Replay of an already-received chunk whose bytes do not match the stored chunk.
    ChunkReplayMismatch {
        /// The replayed frame's index.
        chunk_index: u32,
    },
    /// Frame digest mismatch: the appended bytes do not hash to `frame_digest`. Fail-closed
    /// for that call only, no state change (plan 0342 per-frame verification).
    ChunkDigestMismatch {
        /// The frame whose digest did not match.
        chunk_index: u32,
    },
    /// The entry would exceed `MAX_DICT_CATALOG_COMPRESSED_BYTES`.
    CompressedTooLarge {
        /// The entry's compressed length with this frame.
        len: u64,
        /// The compressed length limit.
        max: u64,
    },
    /// Finalize invariant violation (frame-digest/count mismatch): fail-closed, no change.
    FrameDigestIncomplete,
    /// Chunk append against an entry that already reached Finalized.
    AlreadyFinalized(DictCatalogKey),
    /// Replay of finalize (or metadata pin) with different values: fail-closed.
    ReplayMismatch,
    /// `raw_len` is zero.
    InvalidRawLen,
}

/// Action recorded for every dictionary catalog decision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum DictCatalogAuditAction {
    /// An `admin_upload_dict_catalog_chunk` call.
    UploadChunk,
    /// An `admin_finalize_dict_catalog` call.
    Finalize,
}

/// One durable audit row for dictionary catalog operations (mirrors the artifact audit
/// precedent, ADR 0087; per-principal bounded).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct DictCatalogAuditEntry {
    /// The principal that made the call.
    pub caller: Principal,
    /// Which call it was.
    pub action: DictCatalogAuditAction,
    /// The entry the call named.
    pub key: Option<DictCatalogKey>,
    /// Whether the call succeeded or was rejected.
    pub outcome: ArtifactAuditOutcome,
    /// Why it was rejected; `None` on success.
    pub reason: Option<String>,
    /// When the call ran, in IC nanoseconds.
    pub timestamp_ns: u64,
}

impl Storable for DictCatalogKey {
    const BOUND: StorableBound = StorableBound::Unbounded;
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode DictCatalogKey"))
    }
    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("encode DictCatalogKey")
    }
    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(bytes.as_ref(), Self).expect("decode DictCatalogKey")
    }
}

impl Storable for DictCatalogEntry {
    const BOUND: StorableBound = StorableBound::Unbounded;
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode DictCatalogEntry"))
    }
    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("encode DictCatalogEntry")
    }
    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(bytes.as_ref(), Self).expect("decode DictCatalogEntry")
    }
}

impl Storable for DictChunkKey {
    const BOUND: StorableBound = StorableBound::Unbounded;
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode DictChunkKey"))
    }
    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("encode DictChunkKey")
    }
    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(bytes.as_ref(), Self).expect("decode DictChunkKey")
    }
}

impl Storable for DictChunk {
    const BOUND: StorableBound = StorableBound::Unbounded;
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode DictChunk"))
    }
    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("encode DictChunk")
    }
    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(bytes.as_ref(), Self).expect("decode DictChunk")
    }
}

impl Storable for DictCatalogAuditEntry {
    const BOUND: StorableBound = StorableBound::Unbounded;
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode DictCatalogAuditEntry"))
    }
    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("encode DictCatalogAuditEntry")
    }
    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(bytes.as_ref(), Self).expect("decode DictCatalogAuditEntry")
    }
}

//
// Shared artifact/release types implement `Storable` in `gleaph-artifact-api` behind its
// `stable` feature. Only the Provision-local chunk key/value are encoded here.

impl Storable for ArtifactChunkKey {
    const BOUND: StorableBound = StorableBound::Unbounded;
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode ArtifactChunkKey"))
    }
    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("encode ArtifactChunkKey")
    }
    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(bytes.as_ref(), Self).expect("decode ArtifactChunkKey")
    }
}

impl Storable for ArtifactChunk {
    const BOUND: StorableBound = StorableBound::Unbounded;
    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(self).expect("encode ArtifactChunk"))
    }
    fn into_bytes(self) -> Vec<u8> {
        Encode!(&self).expect("encode ArtifactChunk")
    }
    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Decode!(bytes.as_ref(), Self).expect("decode ArtifactChunk")
    }
}

/// Compute the SHA-256 digest of `bytes`. Used by handlers and tests.
#[must_use]
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

#[cfg(test)]
#[expect(
    unused_qualifications,
    reason = "the tests name the shared types to pin that provision re-exports them"
)]
mod shared_wire_tests {
    use super::*;
    use candid::{Decode, Encode};
    use gleaph_artifact_api::types as shared;

    /// Provision and the neutral artifact API must expose the same types, not merely
    /// Candid-compatible copies. The re-exports make this a type equality; the round-trip
    /// covers the metadata field the old mirror carried as a different type.
    #[test]
    fn artifact_metadata_round_trips_between_provision_and_the_shared_contract() {
        let id = ArtifactId::new(CanisterKind::Graph, "1.0.0".to_owned(), [0x11; 32]);
        let metadata = ArtifactMetadata {
            verification: ArtifactVerification::Pending,
            artifact_id: id.clone(),
            chunk_hashes: vec![[0x22; 32]],
            byte_length: 3,
            created_at_ns: 4,
            storage_id: ArtifactStorageId(7),
        };
        let encoded = Encode!(&metadata).expect("encode provision metadata");
        let decoded: shared::ArtifactMetadata =
            Decode!(&encoded, shared::ArtifactMetadata).expect("decode shared metadata");
        assert_eq!(decoded.storage_id, shared::ArtifactStorageId(7));
        assert_eq!(decoded.artifact_id, id);
        let back: ArtifactMetadata = Decode!(
            &Encode!(&decoded).expect("encode shared metadata"),
            ArtifactMetadata
        )
        .expect("decode provision metadata");
        assert_eq!(back, metadata);
    }

    #[test]
    fn install_and_audit_wire_types_round_trip_against_the_shared_contract() {
        let id = ArtifactId::new(CanisterKind::Router, "2.0.0".to_owned(), [0x33; 32]);
        let args = ReleaseInstallArgs {
            target_canister_kind: CanisterKind::Router,
            registry_version: 9,
            install_args: vec![1, 2, 3],
            target_canister_id: Some(Principal::anonymous()),
        };
        let shared_args: shared::ReleaseInstallArgs = Decode!(
            &Encode!(&args).expect("encode install args"),
            shared::ReleaseInstallArgs
        )
        .expect("decode shared install args");
        assert_eq!(shared_args, args);

        let entry = ArtifactAuditEntry {
            action: ArtifactAuditAction::InstallRelease,
            timestamp_ns: 10,
            artifact_id: Some(id.clone()),
            release_id: Some(ReleaseId("rel".to_owned())),
            target_canister: Some(Principal::anonymous()),
            caller: Principal::anonymous(),
            outcome: ArtifactAuditOutcome::Success,
            deployment_id: Some("dep".to_owned()),
            reason: None,
        };
        let shared_entry: shared::ArtifactAuditEntry = Decode!(
            &Encode!(&entry).expect("encode audit entry"),
            shared::ArtifactAuditEntry
        )
        .expect("decode shared audit entry");
        assert_eq!(shared_entry, entry);

        let install_error = InstallError::ArtifactNotFound(id);
        let shared_error: shared::InstallError = Decode!(
            &Encode!(&install_error).expect("encode install error"),
            shared::InstallError
        )
        .expect("decode shared install error");
        assert_eq!(shared_error, install_error);
    }
}
