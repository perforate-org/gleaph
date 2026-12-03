//! Router authorization and shard/canister attachment registry.

use super::IndexStore;
use crate::edge_key::EdgePostingKey;
use crate::facade::stable::OrderedKeySet;
use crate::init::IndexInitArgs;
use crate::key::PostingKey;
use crate::label_key::LabelPostingKey;
use crate::state::IndexError;
use candid::Principal;
use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::federation::{
    ShardDetachCursor, ShardDetachPhase, ShardDetachStepResult, ShardId,
};
use ic_stable_structures::Storable;
use std::borrow::Cow;
use std::ops::Bound;

use crate::facade::stable::memory::{ActiveShardDetach, ShardCanisterCatalogInsertError};
use crate::facade::stable::{
    INDEX_BUILD_STATES, INDEX_BUILD_TOUCHED_SUBJECTS, INDEX_EDGE_POSTINGS, INDEX_OWNERSHIP_CONFIG,
    INDEX_ROUTER, INDEX_SHARD_CANISTER_CATALOG, INDEX_VERTEX_LABEL_POSTINGS, INDEX_VERTEX_POSTINGS,
};

/// Upper bound on posting keys examined per [`IndexStore::admin_detach_shard_canister`]
/// step. Keeps a single detach message within the canister instruction and
/// stable read/write budgets regardless of total index size; the router resumes
/// until the purge reports `done`.
const MAX_DETACH_EXAMINE_PER_STEP: u32 = 20_000;

/// Maximum number of distinct shard detach sessions retained in the ownership control cell.
pub(super) const MAX_CONCURRENT_SHARD_DETACHES: usize = 64;

/// A posting key carrying the `shard_id` used to scope detach purges.
trait ShardScopedPostingKey: Storable + Ord + Clone {
    fn key_shard_id(&self) -> ShardId;
}

impl ShardScopedPostingKey for PostingKey {
    fn key_shard_id(&self) -> ShardId {
        self.shard_id
    }
}

impl ShardScopedPostingKey for LabelPostingKey {
    fn key_shard_id(&self) -> ShardId {
        self.shard_id
    }
}

impl ShardScopedPostingKey for EdgePostingKey {
    fn key_shard_id(&self) -> ShardId {
        self.shard_id
    }
}

/// Outcome of purging up to `budget` keys from one posting set.
struct PhaseStep {
    examined: u32,
    removed: u32,
    /// Resume key when the set was not fully scanned, or `None` when exhausted.
    resume_key: Option<Vec<u8>>,
}

/// Scans up to `budget` keys of `set` (resuming after `resume_key`), removing
/// those owned by `shard_id`.
fn purge_postings_step<K: ShardScopedPostingKey>(
    set: &mut impl OrderedKeySet<K>,
    shard_id: ShardId,
    resume_key: &[u8],
    budget: u32,
) -> PhaseStep {
    let lower = if resume_key.is_empty() {
        Bound::Unbounded
    } else {
        Bound::Excluded(K::from_bytes(Cow::Borrowed(resume_key)))
    };
    let sweep = set.sweep((lower, Bound::Unbounded), budget, |key| {
        key.key_shard_id() == shard_id
    });
    PhaseStep {
        examined: sweep.examined,
        removed: sweep.removed,
        resume_key: if sweep.exhausted {
            None
        } else {
            sweep.last.map(Storable::into_bytes)
        },
    }
}

impl IndexStore {
    fn assert_attach_allowed(&self, shard_id: ShardId) -> Result<(), IndexError> {
        INDEX_OWNERSHIP_CONFIG.with_borrow(|cell| {
            let active = cell.get().active_detaches.as_deref().unwrap_or_default();
            if active.iter().any(|detach| detach.shard_id == shard_id) {
                return Err(IndexError::DetachInProgress);
            }
            Ok(())
        })
    }

    fn begin_or_resume_detach(&self, shard_id: ShardId) -> Result<u64, IndexError> {
        INDEX_OWNERSHIP_CONFIG.with_borrow_mut(|cell| {
            let mut config = cell.get().clone();
            if let Some(generation) = config
                .active_detaches
                .as_deref()
                .unwrap_or_default()
                .iter()
                .find_map(|detach| (detach.shard_id == shard_id).then_some(detach.generation))
            {
                return Ok(generation);
            }
            if config.active_detaches.as_ref().map_or(0, Vec::len) >= MAX_CONCURRENT_SHARD_DETACHES
            {
                return Err(IndexError::TooManyActiveDetaches);
            }

            let generation = config.next_detach_generation.unwrap_or(1);
            let next_generation = generation
                .checked_add(1)
                .ok_or(IndexError::DetachGenerationExhausted)?;
            config
                .active_detaches
                .get_or_insert_with(Vec::new)
                .push(ActiveShardDetach {
                    shard_id,
                    generation,
                });
            config.next_detach_generation = Some(next_generation);
            cell.set(config);
            Ok(generation)
        })
    }

    fn validate_detach_resume(
        &self,
        shard_id: ShardId,
        generation: u64,
    ) -> Result<u64, IndexError> {
        INDEX_OWNERSHIP_CONFIG.with_borrow(|cell| {
            let valid = cell
                .get()
                .active_detaches
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|detach| detach.shard_id == shard_id && detach.generation == generation);
            valid
                .then_some(generation)
                .ok_or(IndexError::LegacyOrStaleDetachCursor)
        })
    }

    fn finish_detach(&self, shard_id: ShardId, generation: u64) -> Result<(), IndexError> {
        INDEX_OWNERSHIP_CONFIG.with_borrow_mut(|cell| {
            let mut config = cell.get().clone();
            let active = config
                .active_detaches
                .as_mut()
                .ok_or(IndexError::LegacyOrStaleDetachCursor)?;
            let position = active
                .iter()
                .position(|detach| detach.shard_id == shard_id && detach.generation == generation)
                .ok_or(IndexError::LegacyOrStaleDetachCursor)?;
            active.remove(position);
            cell.set(config);
            Ok(())
        })
    }

    /// Clears shard/canister catalog and postings; seeds router principal from init args.
    ///
    /// Validates `router_canister` before mutating any stable state: an anonymous router is
    /// rejected up front so a failed init never clears the catalog/postings or persists an
    /// anonymous (and therefore untrusted) router principal.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::AnonymousRouter`] when `args.router_canister` is the anonymous
    /// principal; nothing is cleared in that case.
    pub fn init_from_args(&self, args: &IndexInitArgs) -> Result<(), IndexError> {
        if args.router_canister == Principal::anonymous() {
            return Err(IndexError::AnonymousRouter);
        }
        INDEX_SHARD_CANISTER_CATALOG
            .with_borrow_mut(super::super::stable::memory::ShardCanisterCatalog::clear_new);
        INDEX_VERTEX_POSTINGS
            .with_borrow_mut(super::super::stable::posting_lists::PostingLists::clear);
        INDEX_VERTEX_LABEL_POSTINGS
            .with_borrow_mut(super::super::stable::posting_lists::PostingLists::clear);
        INDEX_EDGE_POSTINGS
            .with_borrow_mut(super::super::stable::posting_lists::PostingLists::clear);
        INDEX_BUILD_STATES.with_borrow_mut(ic_stable_structures::BTreeMap::clear_new);
        INDEX_BUILD_TOUCHED_SUBJECTS.with_borrow_mut(ic_stable_structures::BTreeSet::clear);
        INDEX_ROUTER.with_borrow_mut(|router| {
            router.set(args.router_canister);
        });
        INDEX_OWNERSHIP_CONFIG.with_borrow_mut(|cell| {
            cell.set(crate::facade::stable::memory::IndexOwnershipConfig::default());
        });
        Ok(())
    }

    pub(super) fn commit_attach_shard_canister(
        &self,
        graph_id: GraphId,
        index_group_size: u32,
        group_index: u32,
        shard_id: ShardId,
        shard_canister_principal: Principal,
    ) -> Result<(), IndexError> {
        if shard_canister_principal == Principal::anonymous() {
            return Err(IndexError::InvalidPrincipalInRegistry);
        }
        if index_group_size == 0 {
            return Err(IndexError::InvalidIndexGroupConfig);
        }
        let group_start = u64::from(group_index) * u64::from(index_group_size);
        let group_end = group_start + u64::from(index_group_size);
        let shard_raw = u64::from(shard_id.raw());
        if shard_raw < group_start || shard_raw >= group_end {
            return Err(IndexError::ShardOutOfRangeForGroup);
        }
        self.assert_attach_allowed(shard_id)?;
        INDEX_OWNERSHIP_CONFIG.with_borrow_mut(|cell| {
            let mut cfg = cell.get().clone();
            if cfg.graph_id.is_none() {
                cfg.graph_id = Some(graph_id);
                cfg.index_group_size = index_group_size;
                cfg.group_index = group_index;
                cell.set(cfg);
                return Ok(());
            }
            if cfg.graph_id != Some(graph_id)
                || cfg.index_group_size != index_group_size
                || cfg.group_index != group_index
            {
                return Err(IndexError::GraphOwnershipMismatch);
            }
            Ok(())
        })?;
        INDEX_SHARD_CANISTER_CATALOG
            .with_borrow_mut(|catalog| catalog.insert(shard_id, shard_canister_principal))
            .map_err(|e| match e {
                ShardCanisterCatalogInsertError::ShardAlreadyAttached { .. } => {
                    IndexError::ShardCanisterAlreadyAttached
                }
                ShardCanisterCatalogInsertError::CanisterAlreadyAttached { .. } => {
                    IndexError::ShardCanisterAlreadyAttached
                }
            })
    }

    fn commit_detach_shard_step_with_budget(
        &self,
        shard_id: ShardId,
        resume: Option<ShardDetachCursor>,
        budget: u32,
    ) -> Result<ShardDetachStepResult, IndexError> {
        let (cursor, generation) = if let Some(cursor) = resume {
            let generation = self.validate_detach_resume(shard_id, cursor.detach_generation)?;
            (cursor, generation)
        } else {
            let generation = self.begin_or_resume_detach(shard_id)?;
            // Drop the auth mapping first so the shard canister can no longer
            // insert postings while the bounded purge runs across steps.
            INDEX_SHARD_CANISTER_CATALOG.with_borrow_mut(|catalog| {
                catalog.remove_shard(shard_id);
            });
            (
                ShardDetachCursor {
                    detach_generation: generation,
                    phase: ShardDetachPhase::Vertex,
                    resume_key: Vec::new(),
                },
                generation,
            )
        };

        let step = match cursor.phase {
            ShardDetachPhase::Vertex => INDEX_VERTEX_POSTINGS.with_borrow_mut(|set| {
                purge_postings_step(set, shard_id, &cursor.resume_key, budget)
            }),
            ShardDetachPhase::Label => INDEX_VERTEX_LABEL_POSTINGS.with_borrow_mut(|set| {
                purge_postings_step(set, shard_id, &cursor.resume_key, budget)
            }),
            ShardDetachPhase::Edge => INDEX_EDGE_POSTINGS.with_borrow_mut(|set| {
                purge_postings_step(set, shard_id, &cursor.resume_key, budget)
            }),
        };

        let next = match step.resume_key {
            Some(resume_key) => Some(ShardDetachCursor {
                detach_generation: generation,
                phase: cursor.phase,
                resume_key,
            }),
            None => match cursor.phase {
                ShardDetachPhase::Vertex => Some(ShardDetachCursor {
                    detach_generation: generation,
                    phase: ShardDetachPhase::Label,
                    resume_key: Vec::new(),
                }),
                ShardDetachPhase::Label => Some(ShardDetachCursor {
                    detach_generation: generation,
                    phase: ShardDetachPhase::Edge,
                    resume_key: Vec::new(),
                }),
                ShardDetachPhase::Edge => {
                    self.finish_detach(shard_id, generation)
                        .expect("validated detach session remains active until finalization");
                    None
                }
            },
        };

        Ok(ShardDetachStepResult {
            done: next.is_none(),
            next,
            examined: step.examined,
            removed: step.removed,
        })
    }

    pub(super) fn commit_detach_shard_step(
        &self,
        shard_id: ShardId,
        resume: Option<ShardDetachCursor>,
    ) -> Result<ShardDetachStepResult, IndexError> {
        self.commit_detach_shard_step_with_budget(shard_id, resume, MAX_DETACH_EXAMINE_PER_STEP)
    }

    /// Router-only: binds this index canister to `graph_id`'s index group `group_index` (groups of
    /// `index_group_size` shards) on first use and authorizes `shard_canister_principal` to write
    /// postings for `shard_id`.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::NotAuthorized`] unless `caller` is the router,
    /// [`IndexError::InvalidPrincipalInRegistry`] for an anonymous shard principal,
    /// [`IndexError::InvalidIndexGroupConfig`] for a zero group size,
    /// [`IndexError::ShardOutOfRangeForGroup`] when `shard_id` lies outside the group,
    /// [`IndexError::DetachInProgress`] while the shard's detach session is active,
    /// [`IndexError::GraphOwnershipMismatch`] when the canister is already bound to another graph
    /// or group, and [`IndexError::ShardCanisterAlreadyAttached`] when the shard or the principal is
    /// already attached to a different counterpart.
    pub fn admin_attach_shard_canister(
        &self,
        caller: Principal,
        graph_id: GraphId,
        index_group_size: u32,
        group_index: u32,
        shard_id: ShardId,
        shard_canister_principal: Principal,
    ) -> Result<(), IndexError> {
        self.assert_router_caller(caller)?;
        self.commit_attach_shard_canister(
            graph_id,
            index_group_size,
            group_index,
            shard_id,
            shard_canister_principal,
        )
    }

    /// Performs one bounded step of a generation-fenced shard posting purge. `resume == None`
    /// begins or restarts the shard's active session before dropping authorization. The router
    /// resumes from [`ShardDetachStepResult::next`] until `done`.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError::NotAuthorized`] unless `caller` is the router,
    /// [`IndexError::LegacyOrStaleDetachCursor`] when `resume` does not belong to the shard's
    /// active session, [`IndexError::TooManyActiveDetaches`] when a new session would exceed the
    /// concurrent-detach limit, and [`IndexError::DetachGenerationExhausted`] when no new session
    /// generation is left.
    pub fn admin_detach_shard_canister(
        &self,
        caller: Principal,
        shard_id: ShardId,
        resume: Option<ShardDetachCursor>,
    ) -> Result<ShardDetachStepResult, IndexError> {
        self.assert_router_caller(caller)?;
        self.commit_detach_shard_step(shard_id, resume)
    }

    /// One shard-detach step with a caller-chosen examine budget and no router check, so tests can
    /// force a detach across several steps.
    ///
    /// # Errors
    ///
    /// Whatever the detach step itself reports, as in the router-checked entry point above.
    #[cfg(test)]
    pub fn detach_shard_step_for_test(
        &self,
        shard_id: ShardId,
        resume: Option<ShardDetachCursor>,
        budget: u32,
    ) -> Result<ShardDetachStepResult, IndexError> {
        self.commit_detach_shard_step_with_budget(shard_id, resume, budget)
    }

    pub(super) fn assert_router_caller(&self, caller: Principal) -> Result<(), IndexError> {
        // Defense in depth: the anonymous principal is never the trusted router, even if a corrupt
        // router record named it.
        if caller == Principal::anonymous() {
            return Err(IndexError::NotAuthorized);
        }
        let router = INDEX_ROUTER.with_borrow(|r| *r.get());
        if caller != router {
            return Err(IndexError::NotAuthorized);
        }
        Ok(())
    }

    pub(super) fn assert_shard_canister(
        &self,
        caller: Principal,
        shard_id: ShardId,
    ) -> Result<(), IndexError> {
        let registered =
            INDEX_SHARD_CANISTER_CATALOG.with_borrow(|catalog| catalog.shard_canister(shard_id));
        let Some(reg) = registered else {
            return Err(IndexError::UnknownShard);
        };
        if caller != reg {
            return Err(IndexError::WrongShardCanister);
        }
        Ok(())
    }
}
