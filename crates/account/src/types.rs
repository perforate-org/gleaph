//! Account canister public types and stable-memory encodings (ADR 0068).
//!
//! Slice 1: account enum (Personal / Org), member RBAC, lifecycle.
//! Slice 2: Router mapping (`routers`).

use candid::{CandidType, Decode, Encode, Principal};
use ic_stable_structures::storable::{Bound as StorableBound, Storable};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::BTreeMap;

/// Org account role. Ordering is meaningful: `owner >= admin >= member`.
#[repr(u8)]
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, CandidType,
)]
pub enum Role {
    /// Can read the account and resolve or list its Routers.
    Member = 0,
    /// Member rights plus registering Routers and authorizing their issuance.
    Admin = 1,
    /// Full control: membership changes, Router unregistration, deletion. An Org always keeps
    /// at least one.
    Owner = 2,
}

impl Role {
    /// True when `self` is at least `min` in the hierarchy.
    #[must_use]
    pub fn at_least(self, min: Role) -> bool {
        (self as u8) >= (min as u8)
    }
}

/// A Router owned by an account. `router_id` is a logical name unique within the account.
/// An unissued Router is simply absent from the map; no separate status field is needed yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub struct RouterEntry {
    /// Logical Router name, unique within the owning account; the key in `routers`.
    pub router_id: String,
    /// Canister id of the issued Router.
    pub router_canister: Principal,
}

/// Account ownership boundary. The **enum variant is the discriminator**; no separate
/// `AccountKind` field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, CandidType)]
pub enum Account {
    /// Single-owner account; `account_id == principal`.
    Personal {
        /// Display name chosen at creation.
        name: String,
        /// The sole owner, which is also the `account_id`.
        principal: Principal,
        /// Issued Routers keyed by `router_id`.
        routers: BTreeMap<String, RouterEntry>,
    },
    /// Multi-member account with an owner-independent generated id (a Reserved id, so it is
    /// neither a canister nor a user).
    Org {
        /// Display name chosen at creation.
        name: String,
        /// Generated Reserved id (see [`generate_org_account_id`]).
        account_id: Principal,
        /// Every member with its role; always holds at least one `Owner`.
        members: BTreeMap<Principal, Role>,
        /// Issued Routers keyed by `router_id`.
        routers: BTreeMap<String, RouterEntry>,
    },
}

impl Account {
    /// Canonical storage key (the `account_id`), as a Principal.
    #[must_use]
    pub fn id(&self) -> Principal {
        match self {
            Account::Personal { principal, .. } => *principal,
            Account::Org { account_id, .. } => *account_id,
        }
    }

    /// Display name chosen at creation.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Account::Personal { name, .. } => name,
            Account::Org { name, .. } => name,
        }
    }

    /// True when `caller` is an owner.
    #[must_use]
    pub fn is_owner(&self, caller: &Principal) -> bool {
        match self {
            Account::Personal { principal, .. } => caller == principal,
            Account::Org { members, .. } => members.get(caller).is_some_and(|r| *r == Role::Owner),
        }
    }

    /// True when `caller` is an owner or admin.
    #[must_use]
    pub fn is_owner_or_admin(&self, caller: &Principal) -> bool {
        match self {
            Account::Personal { principal, .. } => caller == principal,
            Account::Org { members, .. } => {
                members.get(caller).is_some_and(|r| r.at_least(Role::Admin))
            }
        }
    }

    /// True when `caller` is any member (owner/admin/member).
    #[must_use]
    pub fn is_member(&self, caller: &Principal) -> bool {
        match self {
            Account::Personal { principal, .. } => caller == principal,
            Account::Org { members, .. } => members.contains_key(caller),
        }
    }
}

impl Storable for Account {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(Encode!(&AccountStableRecord::V1(self.clone())).expect("encode Account"))
    }

    fn into_bytes(self) -> Vec<u8> {
        Encode!(&AccountStableRecord::V1(self)).expect("encode Account")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        match Decode!(bytes.as_ref(), AccountStableRecord).expect("decode Account") {
            AccountStableRecord::V1(v1) => v1,
        }
    }
}

/// Versioned envelope an [`Account`] is Candid-encoded in when stored in stable memory.
#[derive(Clone, Debug, CandidType, Serialize, Deserialize)]
pub enum AccountStableRecord {
    /// The current layout: the account as is.
    V1(Account),
}

/// Candid wire errors for the account lifecycle surface.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum AccountError {
    /// The caller lacks the role the operation needs, or the operation does not apply to a
    /// Personal account.
    NotAuthorized,
    /// No account (or Router) with the given id.
    NotFound,
    /// The account id or `router_id` is already taken.
    AlreadyExists,
    /// The anonymous principal cannot own or join an account.
    AnonymousPrincipal,
    /// The change would leave an Org without an owner.
    InvalidRole,
    /// Cross-canister or internal failure (e.g. Provision call).
    Message(String),
}

/// Generate an Org `account_id` as a **Reserved id** (`blob · 0x7f`), so it is neither a
/// canister nor a user (IC interface spec, Principals). Deterministic from `caller` + `counter`
/// for testability.
#[must_use]
pub fn generate_org_account_id(caller: &Principal, counter: u64) -> Principal {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(caller.as_slice());
    hasher.update(counter.to_be_bytes());
    let digest = hasher.finalize();
    // Reserved id: blob (0..28 bytes) · 0x7f.
    let mut bytes = digest[..28].to_vec();
    bytes.push(0x7f);
    Principal::from_slice(&bytes)
}
