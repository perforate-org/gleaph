//! Bounded sweeps: examine a budget of keys in order and remove those a predicate accepts.

use crate::lists::{ListKey, PostingLists};
use ic_stable_structures::{BTreeSet, Memory, Storable};
use std::ops::Bound;

/// Whether a sweep reached the end of its range or stopped at its budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    Exhausted,
    Stopped,
}

/// What one bounded sweep over a posting set did: the keys it examined and removed, and where the
/// next sweep resumes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sweep<K> {
    pub(crate) examined: u32,
    pub(crate) removed: u32,
    pub(crate) last: Option<K>,
    pub(crate) reach: Reach,
}

impl<K> Sweep<K> {
    pub(crate) const fn begin() -> Self {
        Self {
            examined: 0,
            removed: 0,
            last: None,
            reach: Reach::Exhausted,
        }
    }

    /// Keys the sweep examined.
    #[must_use]
    pub const fn examined(&self) -> u32 {
        self.examined
    }

    /// Keys the sweep removed.
    #[must_use]
    pub const fn removed(&self) -> u32 {
        self.removed
    }

    /// The last key examined, after which the next sweep of the range resumes; `None` once the
    /// sweep reached the end of its range.
    #[must_use]
    pub fn resume_after(self) -> Option<K> {
        match self.reach {
            Reach::Exhausted => None,
            Reach::Stopped => self.last,
        }
    }
}

/// The ordered-set operations the bounded purge and cleanup steps run over a posting set,
/// whichever way the set is stored.
pub trait OrderedKeySet<K: Clone> {
    /// The keys of `range`, in order.
    fn range_keys(&self, range: (Bound<K>, Bound<K>)) -> impl Iterator<Item = K> + '_;
    /// Removes `key`, answering whether it was present.
    fn remove_key(&mut self, key: &K) -> bool;

    /// Examines up to `budget` keys of `range` in order and removes those `matches` accepts.
    /// Reaching the budget with keys left makes the sweep resume after its last key.
    fn sweep(
        &mut self,
        range: (Bound<K>, Bound<K>),
        budget: u32,
        matches: impl Fn(&K) -> bool,
    ) -> Sweep<K> {
        let mut sweep = Sweep::begin();
        let mut doomed = Vec::new();
        for key in self.range_keys(range) {
            if sweep.examined >= budget {
                sweep.reach = Reach::Stopped;
                break;
            }
            sweep.examined = sweep.examined.saturating_add(1);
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

impl<K: ListKey, M: Memory> OrderedKeySet<K> for PostingLists<K, M> {
    fn range_keys(&self, range: (Bound<K>, Bound<K>)) -> impl Iterator<Item = K> + '_ {
        self.range(range)
    }

    fn remove_key(&mut self, key: &K) -> bool {
        self.remove(key)
    }

    fn sweep(
        &mut self,
        range: (Bound<K>, Bound<K>),
        budget: u32,
        matches: impl Fn(&K) -> bool,
    ) -> Sweep<K> {
        self.sweep_chunks(range, budget, matches)
    }
}
