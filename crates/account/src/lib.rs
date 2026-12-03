//! Gleaph Account canister — ADR 0068.
//!
//! Owns developer identity/registration and the account↔Router mapping.
//! Does not own graph topology, graph tenancy, or routing catalogs.

#![expect(
    clippy::as_conversions,
    clippy::default_trait_access,
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::match_same_arms,
    clippy::needless_pass_by_value,
    clippy::trivially_copy_pass_by_ref,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]

pub mod canister;
/// Stable-memory layout and the [`stable::store::AccountStore`] facade over it.
pub mod stable;
pub mod types;

use canister::{
    add_member_with_caller, authorize_router_issuance_with_caller, create_account_with_caller,
    create_org_account_with_caller, delete_account_with_caller, get_account_with_caller,
    list_routers_with_caller, register_router_with_caller, remove_member_with_caller,
    resolve_my_accounts_with_caller, resolve_router_with_caller, unregister_router_with_caller,
};
use ic_cdk_macros::{init, post_upgrade, query, update};
use types::{Account, AccountError, Role, RouterEntry};

#[init]
fn init() {
    // All account state lives in stable memory; nothing to seed.
}

#[post_upgrade]
fn post_upgrade() {}

#[update]
fn create_account(name: String) -> Result<Account, AccountError> {
    create_account_with_caller(
        ic_cdk::api::msg_caller(),
        name,
        &stable::store::AccountStore::new(),
    )
}

#[update]
fn create_org_account(name: String) -> Result<Account, AccountError> {
    create_org_account_with_caller(
        ic_cdk::api::msg_caller(),
        name,
        ic_time_ns(),
        &stable::store::AccountStore::new(),
    )
}

#[query]
fn get_account(account_id: candid::Principal) -> Result<Account, AccountError> {
    get_account_with_caller(
        ic_cdk::api::msg_caller(),
        &account_id,
        &stable::store::AccountStore::new(),
    )
}

#[update]
fn delete_account(account_id: candid::Principal) -> Result<(), AccountError> {
    delete_account_with_caller(
        ic_cdk::api::msg_caller(),
        &account_id,
        &stable::store::AccountStore::new(),
    )
}

#[update]
fn add_member(
    account_id: candid::Principal,
    principal: candid::Principal,
    role: Role,
) -> Result<(), AccountError> {
    add_member_with_caller(
        ic_cdk::api::msg_caller(),
        &account_id,
        principal,
        role,
        &stable::store::AccountStore::new(),
    )
}

#[update]
fn remove_member(
    account_id: candid::Principal,
    principal: candid::Principal,
) -> Result<(), AccountError> {
    remove_member_with_caller(
        ic_cdk::api::msg_caller(),
        &account_id,
        principal,
        &stable::store::AccountStore::new(),
    )
}

#[query]
fn resolve_my_accounts() -> Vec<candid::Principal> {
    resolve_my_accounts_with_caller(
        ic_cdk::api::msg_caller(),
        &stable::store::AccountStore::new(),
    )
}

#[update]
fn register_router(account_id: candid::Principal, router: RouterEntry) -> Result<(), AccountError> {
    register_router_with_caller(
        ic_cdk::api::msg_caller(),
        &account_id,
        router,
        &stable::store::AccountStore::new(),
    )
}

#[update]
fn unregister_router(account_id: candid::Principal, router_id: String) -> Result<(), AccountError> {
    unregister_router_with_caller(
        ic_cdk::api::msg_caller(),
        &account_id,
        &router_id,
        &stable::store::AccountStore::new(),
    )
}

#[query]
fn list_routers(account_id: candid::Principal) -> Result<Vec<RouterEntry>, AccountError> {
    list_routers_with_caller(
        ic_cdk::api::msg_caller(),
        &account_id,
        &stable::store::AccountStore::new(),
    )
}

#[query]
fn resolve_router(
    account_id: candid::Principal,
    router_id: String,
) -> Result<candid::Principal, AccountError> {
    resolve_router_with_caller(
        ic_cdk::api::msg_caller(),
        &account_id,
        &router_id,
        &stable::store::AccountStore::new(),
    )
}

#[update]
async fn authorize_router_issuance(
    account_id: candid::Principal,
    router_id: String,
    provision_canister: candid::Principal,
    controller_mode: gleaph_graph_kernel::provisioning::ControllerMode,
) -> Result<gleaph_graph_kernel::provisioning::wire::ProvisionAcceptResponse, AccountError> {
    authorize_router_issuance_with_caller(
        ic_cdk::api::msg_caller(),
        &account_id,
        &router_id,
        provision_canister,
        controller_mode,
        &stable::store::AccountStore::new(),
    )
    .await
}

/// The canister's Candid interface as text, for the interface snapshot test.
#[cfg(test)]
#[must_use]
pub fn export_service_string() -> String {
    candid_export::service()
}

/// The Candid service, kept in a private module so the `get_candid_pointer` export the macro
/// writes (`#[no_mangle]`, so still exported from the wasm) is not part of this crate's API.
mod candid_export {
    use super::{Account, AccountError, Role, RouterEntry};

    ic_cdk::export_candid!();

    /// This canister's Candid service description.
    #[cfg(test)]
    pub(super) fn service() -> String {
        __export_service()
    }
}

/// IC NNS timestamp in nanoseconds (0 off-wasm, for deterministic unit tests).
pub(crate) fn ic_time_ns() -> u64 {
    #[cfg(target_family = "wasm")]
    {
        ic_cdk::api::time()
    }
    #[cfg(not(target_family = "wasm"))]
    {
        0
    }
}
