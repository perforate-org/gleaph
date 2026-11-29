//! Stable-memory-backed index fragments (router, shard/canister catalog, postings).

use std::cell::RefCell;

pub(crate) mod build_state;
pub(crate) mod layout;
pub(crate) mod memory;
pub(crate) mod posting_lists;

use crate::key::PostingKey;
use ic_stable_structures::{BTreeSet, Memory, Storable};
use std::ops::Bound;

/// What one bounded sweep over a posting set did: the keys it examined and removed, the last key
/// examined, and whether it reached the end of its range.
pub(crate) struct Sweep<K> {
    pub(crate) examined: u32,
    pub(crate) removed: u32,
    pub(crate) last: Option<K>,
    pub(crate) exhausted: bool,
}

/// The ordered-set operations the bounded purge and cleanup steps run over a posting set,
/// whichever way the set is stored.
pub(crate) trait OrderedKeySet<K: Clone> {
    fn range_keys(&self, range: (Bound<K>, Bound<K>)) -> impl Iterator<Item = K> + '_;
    fn remove_key(&mut self, key: &K) -> bool;

    /// Examines up to `budget` keys of `range` in order and removes those `matches` accepts.
    /// Reaching the budget with keys left leaves `exhausted` false.
    fn sweep(
        &mut self,
        range: (Bound<K>, Bound<K>),
        budget: u32,
        matches: impl Fn(&K) -> bool,
    ) -> Sweep<K> {
        let mut sweep = Sweep {
            examined: 0,
            removed: 0,
            last: None,
            exhausted: true,
        };
        let mut doomed = Vec::new();
        for key in self.range_keys(range) {
            if sweep.examined >= budget {
                sweep.exhausted = false;
                break;
            }
            sweep.examined += 1;
            if matches(&key) {
                doomed.push(key.clone());
            }
            sweep.last = Some(key);
        }
        for key in &doomed {
            self.remove_key(key);
        }
        sweep.removed = u32::try_from(doomed.len()).unwrap_or(u32::MAX);
        sweep
    }
}

impl<K: Storable + Ord + Clone, M: Memory> OrderedKeySet<K> for BTreeSet<K, M> {
    fn range_keys(&self, range: (Bound<K>, Bound<K>)) -> impl Iterator<Item = K> + '_ {
        self.range(range)
    }

    fn remove_key(&mut self, key: &K) -> bool {
        self.remove(key)
    }
}

impl<M: Memory> OrderedKeySet<PostingKey> for posting_lists::PostingLists<M> {
    fn range_keys(
        &self,
        range: (Bound<PostingKey>, Bound<PostingKey>),
    ) -> impl Iterator<Item = PostingKey> + '_ {
        self.range(range)
    }

    fn remove_key(&mut self, key: &PostingKey) -> bool {
        self.remove(key)
    }

    fn sweep(
        &mut self,
        range: (Bound<PostingKey>, Bound<PostingKey>),
        budget: u32,
        matches: impl Fn(&PostingKey) -> bool,
    ) -> Sweep<PostingKey> {
        self.sweep(range, budget, matches)
    }
}

thread_local! {
    pub(crate) static INDEX_ROUTER: RefCell<memory::StableIndexRouterCell> =
        RefCell::new(memory::init_index_router());

    pub(crate) static INDEX_SHARD_CANISTER_CATALOG: RefCell<memory::ShardCanisterCatalog> =
        RefCell::new(memory::init_index_shard_canister_catalog());

    pub(crate) static INDEX_OWNERSHIP_CONFIG: RefCell<memory::StableIndexOwnershipConfigCell> =
        RefCell::new(memory::init_index_ownership_config());

    pub(crate) static INDEX_VERTEX_POSTINGS: RefCell<memory::StableIndexVertexPostingSet> =
        RefCell::new(memory::init_index_vertex_postings());

    pub(crate) static INDEX_VERTEX_LABEL_POSTINGS: RefCell<memory::StableIndexVertexLabelPostingSet> =
        RefCell::new(memory::init_index_vertex_label_postings());

    pub(crate) static INDEX_EDGE_POSTINGS: RefCell<memory::StableIndexEdgePostingSet> =
        RefCell::new(memory::init_index_edge_postings());

    pub(crate) static INDEX_BUILD_STATES: RefCell<memory::StableIndexBuildStateMap> =
        RefCell::new(memory::init_index_build_states());

    pub(crate) static INDEX_BUILD_TOUCHED_SUBJECTS: RefCell<memory::StableIndexBuildTouchedSet> =
        RefCell::new(memory::init_index_build_touched_subjects());
}
