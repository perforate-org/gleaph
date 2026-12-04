//! Provision canister durable bootstrap authority + audit-log facade (ADR 0035).
//!
//! Two independent stable structures on two dedicated `MemoryIds`:
//! - `PROVISION_BOOTSTRAP_AUTH` (`MemoryId` 4): `StableCell<Option<BootstrapAuthorityRecord>>` singleton.
//! - `PROVISION_BOOTSTRAP_AUDIT_LOG` (`MemoryId` 5): append-oriented `(Principal, u64) -> BootstrapAuthEntry`.
//!
//! The audit log uses `(Principal, sequence) -> Entry` keys (matching the artifact audit log) so
//! each append is O(1) rather than the old read-modify-write of an unbounded `Vec`, and enforces a
//! per-principal cap by evicting the oldest rows.
//!
//! Placing both structures on the same `MemoryId` would corrupt them at runtime because each
//! `ic_stable_structures` collection writes at offset 0 of its own `MemoryId`.

use crate::stable::memory::{
    MEMORY_MANAGER, Memory, PROVISION_BOOTSTRAP_AUDIT_LOG, PROVISION_BOOTSTRAP_AUTH,
};
use crate::types::{BootstrapAuthEntry, BootstrapAuthorityRecord};
use candid::Principal;
use ic_stable_structures::{StableBTreeMap, StableCell};
use std::cell::RefCell;

/// Per-principal cap on bootstrap audit-log entries. Bounded append-heavy log (R5 strict).
pub(crate) const BOOTSTRAP_AUDIT_LOG_PER_PRINCIPAL_CAP: usize = 1024;

thread_local! {
    static BOOTSTRAP_AUTH: RefCell<StableCell<Option<BootstrapAuthorityRecord>, Memory>> =
        RefCell::new(init_bootstrap_auth_cell());
    static BOOTSTRAP_AUDIT_LOG: RefCell<
        StableBTreeMap<(Principal, u64), BootstrapAuthEntry, Memory>,
    > = RefCell::new(init_bootstrap_audit_log_map());
}

fn init_bootstrap_auth_cell() -> StableCell<Option<BootstrapAuthorityRecord>, Memory> {
    // Read-or-create (`StableCell::init`), never write-on-build: thread-local initializers run at
    // EVERY process start, so an eager `StableCell::new(memory, None)` would wipe the seeded
    // authority on each upgrade before any handler runs (GAP-2026-08-26-005). `init` decodes the
    // existing cell and only writes `None` when this MemoryId region is still empty (fresh install).
    StableCell::init(
        MEMORY_MANAGER.with(|mm| mm.borrow().get(PROVISION_BOOTSTRAP_AUTH)),
        None,
    )
}

fn init_bootstrap_audit_log_map() -> StableBTreeMap<(Principal, u64), BootstrapAuthEntry, Memory> {
    StableBTreeMap::init(MEMORY_MANAGER.with(|mm| mm.borrow().get(PROVISION_BOOTSTRAP_AUDIT_LOG)))
}

/// Facade for the durable bootstrap authority singleton and the per-governance audit log.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProvisionBootstrapAuthStore;

impl ProvisionBootstrapAuthStore {
    /// Handle to the bootstrap authority stable memory; holds no state of its own.
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// Read the singleton bootstrap authority record, if it has been seeded.
    #[must_use]
    pub fn get_authority(&self) -> Option<BootstrapAuthorityRecord> {
        BOOTSTRAP_AUTH.with_borrow(|cell| cell.get().clone())
    }

    /// First init-time write of the singleton. `StableCell::init` decodes any existing durable
    /// value (an upgrade replay must not clobber a seeded authority), so we overwrite with `set`
    /// only when the cell is currently empty. This keeps the call idempotent across upgrades while
    /// still establishing the seed on first init.
    pub fn init_authority(&self, record: BootstrapAuthorityRecord) {
        let memory = MEMORY_MANAGER.with(|mm| mm.borrow().get(PROVISION_BOOTSTRAP_AUTH));
        BOOTSTRAP_AUTH.with_borrow_mut(|cell| {
            *cell = StableCell::init(memory, Some(record.clone()));
            if cell.get().is_none() {
                cell.set(Some(record));
            }
        });
    }

    /// Subsequent overwrite of the singleton (used by upgrade/re-init forward tests).
    pub fn set_authority(&self, record: BootstrapAuthorityRecord) {
        BOOTSTRAP_AUTH.with_borrow_mut(|cell| {
            cell.set(Some(record));
        });
    }

    /// Return the next monotonic sequence number for `principal` in the audit log.
    fn next_sequence(&self, principal: Principal) -> u64 {
        BOOTSTRAP_AUDIT_LOG.with_borrow(|map| {
            let end = (principal, u64::MAX);
            map.range((principal, 0u64)..=end)
                .last()
                .map_or(0, |e| e.key().1.saturating_add(1))
        })
    }

    /// Append one audit row under `principal`. Enforces the per-principal cap by evicting the
    /// oldest (lowest-sequence) entries when the bound is exceeded (R5 strict).
    pub fn put_record(&self, principal: Principal, entry: BootstrapAuthEntry) {
        let seq = self.next_sequence(principal);
        BOOTSTRAP_AUDIT_LOG.with_borrow_mut(|map| {
            map.insert((principal, seq), entry);

            let start = (principal, 0u64);
            let end = (principal, u64::MAX);
            let count = map.range(start..=end).count();
            if count > BOOTSTRAP_AUDIT_LOG_PER_PRINCIPAL_CAP {
                let to_evict = count - BOOTSTRAP_AUDIT_LOG_PER_PRINCIPAL_CAP;
                let evict_seqs: Vec<u64> = map
                    .range(start..=end)
                    .map(|e| e.key().1)
                    .take(to_evict)
                    .collect();
                for evict_seq in evict_seqs {
                    map.remove(&(principal, evict_seq));
                }
            }
        });
    }

    /// Return the bounded audit history for a governance principal, in sequence order.
    #[must_use]
    pub fn history(&self, principal: Principal) -> Vec<BootstrapAuthEntry> {
        BOOTSTRAP_AUDIT_LOG.with_borrow(|map| {
            let start = (principal, 0u64);
            let end = (principal, u64::MAX);
            map.range(start..=end).map(|e| e.value().clone()).collect()
        })
    }

    /// Return the latest audit entry for a governance principal, if any.
    #[must_use]
    pub fn latest(&self, principal: Principal) -> Option<BootstrapAuthEntry> {
        BOOTSTRAP_AUDIT_LOG.with_borrow(|map| {
            let end = (principal, u64::MAX);
            map.range((principal, 0u64)..=end)
                .last()
                .map(|e| e.value().clone())
        })
    }
}

/// Test-only helper to clear the bootstrap authority singleton and audit log.
#[cfg(test)]
pub(crate) fn reset_bootstrap_auth_maps() {
    BOOTSTRAP_AUTH.with_borrow_mut(|cell| {
        cell.set(None);
    });
    BOOTSTRAP_AUDIT_LOG.with_borrow_mut(ic_stable_structures::BTreeMap::clear_new);
}

/// Test-only helper simulating a process restart: rebuild the authority cell through its
/// constructor over the same durable `MemoryId` without clearing any persisted value.
#[cfg(test)]
pub(crate) fn reopen_bootstrap_auth_cell_for_test() {
    BOOTSTRAP_AUTH.with(|slot| slot.replace(init_bootstrap_auth_cell()));
}
