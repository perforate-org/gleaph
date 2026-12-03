//! Account canister stable-memory store facade (ADR 0068).

#![deny(clippy::wildcard_enum_match_arm, clippy::let_underscore_must_use)]

use crate::stable::memory;
use crate::types::{Account, AccountError, Role, RouterEntry};
use candid::Principal;

/// Durable account store. Keyed by `account_id`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AccountStore;

impl AccountStore {
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    #[must_use]
    pub fn get(&self, account_id: &Principal) -> Option<Account> {
        memory::ACCOUNTS.with_borrow(|map| map.get(account_id))
    }

    /// Insert an account. Returns `AlreadyExists` if the id is taken.
    ///
    /// The existence check is a read before the write: inserting first and inspecting the
    /// returned previous value would replace the stored account and *then* reject the call,
    /// losing its routers and membership on an error path.
    pub fn insert(&self, account: Account) -> Result<(), AccountError> {
        let id = account.id();
        if memory::ACCOUNTS.with_borrow(|map| map.contains_key(&id)) {
            return Err(AccountError::AlreadyExists);
        }
        memory::ACCOUNTS.with_borrow_mut(|map| {
            map.insert(id, account);
        });
        Ok(())
    }

    #[expect(
        clippy::must_use_candidate,
        reason = "writes stable memory, a side effect clippy cannot see; callers may ignore the result"
    )]
    pub fn remove(&self, account_id: &Principal) -> Option<Account> {
        memory::ACCOUNTS.with_borrow_mut(|map| map.remove(account_id))
    }

    /// Apply a membership change to an existing Org account. Returns `NotFound` / `NotAuthorized` /
    /// `InvalidRole` as appropriate.
    pub fn upsert_member(
        &self,
        account_id: &Principal,
        caller: Principal,
        target: Principal,
        role: Role,
    ) -> Result<(), AccountError> {
        memory::ACCOUNTS.with_borrow_mut(|map| {
            let mut account = map.get(account_id).ok_or(AccountError::NotFound)?;
            if !account.is_owner(&caller) {
                return Err(AccountError::NotAuthorized);
            }
            match &mut account {
                Account::Personal { .. } => return Err(AccountError::NotAuthorized),
                Account::Org { members, .. } => {
                    let demoting_last_owner = role != Role::Owner
                        && members.get(&target) == Some(&Role::Owner)
                        && members
                            .values()
                            .filter(|existing| **existing == Role::Owner)
                            .count()
                            == 1;
                    if demoting_last_owner {
                        return Err(AccountError::InvalidRole);
                    }
                    members.insert(target, role);
                }
            }
            map.insert(*account_id, account);
            Ok(())
        })
    }

    /// Remove a member from an existing Org account.
    pub fn remove_member(
        &self,
        account_id: &Principal,
        caller: Principal,
        target: Principal,
    ) -> Result<(), AccountError> {
        memory::ACCOUNTS.with_borrow_mut(|map| {
            let mut account = map.get(account_id).ok_or(AccountError::NotFound)?;
            if !account.is_owner(&caller) {
                return Err(AccountError::NotAuthorized);
            }
            match &mut account {
                Account::Personal { .. } => return Err(AccountError::NotAuthorized),
                Account::Org { members, .. } => {
                    let removing_last_owner = members.get(&target) == Some(&Role::Owner)
                        && members
                            .values()
                            .filter(|existing| **existing == Role::Owner)
                            .count()
                            == 1;
                    if removing_last_owner {
                        return Err(AccountError::InvalidRole);
                    }
                    members.remove(&target);
                }
            }
            map.insert(*account_id, account);
            Ok(())
        })
    }

    /// List account ids whose member set contains `caller` (owner/admin/member).
    #[must_use]
    pub fn accounts_of(&self, caller: Principal) -> Vec<Principal> {
        memory::ACCOUNTS.with_borrow(|map| {
            map.iter()
                .filter(|entry| entry.value().is_member(&caller))
                .map(|entry| *entry.key())
                .collect()
        })
    }

    /// Register a Router under an account. Owner/admin only. Returns `AlreadyExists` if the
    /// `router_id` is taken.
    pub fn register_router(
        &self,
        account_id: &Principal,
        caller: Principal,
        router: RouterEntry,
    ) -> Result<(), AccountError> {
        memory::ACCOUNTS.with_borrow_mut(|map| {
            let mut account = map.get(account_id).ok_or(AccountError::NotFound)?;
            if !account.is_owner_or_admin(&caller) {
                return Err(AccountError::NotAuthorized);
            }
            let routers = match &mut account {
                Account::Personal { routers, .. } => routers,
                Account::Org { routers, .. } => routers,
            };
            if routers.contains_key(&router.router_id) {
                return Err(AccountError::AlreadyExists);
            }
            routers.insert(router.router_id.clone(), router);
            map.insert(*account_id, account);
            Ok(())
        })
    }

    /// Unregister a Router. Owner only.
    pub fn unregister_router(
        &self,
        account_id: &Principal,
        caller: Principal,
        router_id: &str,
    ) -> Result<(), AccountError> {
        memory::ACCOUNTS.with_borrow_mut(|map| {
            let mut account = map.get(account_id).ok_or(AccountError::NotFound)?;
            if !account.is_owner(&caller) {
                return Err(AccountError::NotAuthorized);
            }
            let routers = match &mut account {
                Account::Personal { routers, .. } => routers,
                Account::Org { routers, .. } => routers,
            };
            routers.remove(router_id);
            map.insert(*account_id, account);
            Ok(())
        })
    }

    /// List the account's Routers. Any member.
    pub fn list_routers(
        &self,
        account_id: &Principal,
        caller: Principal,
    ) -> Result<Vec<RouterEntry>, AccountError> {
        let account = self.get(account_id).ok_or(AccountError::NotFound)?;
        if !account.is_member(&caller) {
            return Err(AccountError::NotAuthorized);
        }
        Ok(match &account {
            Account::Personal { routers, .. } => routers.values().cloned().collect(),
            Account::Org { routers, .. } => routers.values().cloned().collect(),
        })
    }

    /// Resolve a Router's canister id. Any member. Returns `NotFound` if the Router is not issued.
    pub fn resolve_router(
        &self,
        account_id: &Principal,
        caller: Principal,
        router_id: &str,
    ) -> Result<Principal, AccountError> {
        let account = self.get(account_id).ok_or(AccountError::NotFound)?;
        if !account.is_member(&caller) {
            return Err(AccountError::NotAuthorized);
        }
        let routers = match &account {
            Account::Personal { routers, .. } => routers,
            Account::Org { routers, .. } => routers,
        };
        routers
            .get(router_id)
            .map(|r| r.router_canister)
            .ok_or(AccountError::NotFound)
    }
}
