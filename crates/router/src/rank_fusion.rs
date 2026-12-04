//! Reciprocal rank fusion (RRF) of ranked candidate lists, for hybrid `SEARCH`.
//!
//! A hybrid search ranks the same vertices twice, once by vector similarity and once by BM25,
//! and the two scores live on unrelated scales (a cosine score in `[-1, 1]`, an unbounded BM25
//! sum). RRF ignores the scores and fuses the positions: a candidate at 1-based rank `r` in a
//! list earns `1 / (RRF_RANK_CONSTANT + r)` from that list, and its fused score is the sum over
//! the lists that hold it (Cormack, Clarke and Büttcher, SIGIR 2009). A candidate missing from a
//! list earns nothing from it, so the fused ranking is defined over the lists' windows. A list
//! may carry a [`FusionWeight`] that scales what its ranks earn (weighted RRF); the default is 1.

use std::collections::BTreeMap;

/// The rank constant `k` of RRF. 60 is the value of the original paper and the default of
/// `Elasticsearch`, `OpenSearch` and Azure AI Search; it damps the gap between the first ranks so
/// that one list's top hit does not outweigh agreement between the lists.
pub(crate) const RRF_RANK_CONSTANT: u32 = 60;

/// How much one list's ranks count: a finite, positive factor on `1 / (k + r)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FusionWeight(f64);

impl FusionWeight {
    /// The weight of a list without a `WEIGHT`.
    pub(crate) const ONE: Self = Self(1.0);

    /// `value` as a weight, or `None` when it is not finite and positive.
    pub(crate) fn new(value: f64) -> Option<Self> {
        (value.is_finite() && value > 0.0).then_some(Self(value))
    }
}

/// One best-first list to fuse and its weight.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Ranking<'a, K> {
    pub(crate) keys: &'a [K],
    pub(crate) weight: FusionWeight,
}

/// One fused candidate and its RRF score.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Fused<K> {
    pub(crate) key: K,
    pub(crate) score: f64,
}

/// What 1-based rank `rank` earns in a list of weight `weight`.
fn contribution(rank: usize, weight: FusionWeight) -> f64 {
    // Ranks are bounded by the per-call candidate caps (thousands), so the conversion is exact.
    let rank = u32::try_from(rank).unwrap_or(u32::MAX);
    weight.0 / (f64::from(RRF_RANK_CONSTANT) + f64::from(rank))
}

/// Fuses best-first `rankings` into one list ordered by RRF score descending, then key
/// ascending. A key repeated within one ranking counts at its first (best) position only.
pub(crate) fn reciprocal_rank_fusion<K: Ord + Copy>(rankings: &[Ranking<'_, K>]) -> Vec<Fused<K>> {
    let mut scores: BTreeMap<K, f64> = BTreeMap::new();
    for ranking in rankings {
        let mut seen = std::collections::BTreeSet::new();
        for (index, key) in ranking.keys.iter().enumerate() {
            if seen.insert(*key) {
                *scores.entry(*key).or_insert(0.0) += contribution(index + 1, ranking.weight);
            }
        }
    }
    let mut fused: Vec<Fused<K>> = scores
        .into_iter()
        .map(|(key, score)| Fused { key, score })
        .collect();
    // Two-list sums of the same ranks are equal bit for bit (addition commutes), so equal
    // agreement ties exactly and falls to the key order.
    fused.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.key.cmp(&b.key)));
    fused
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(fused: &[Fused<u32>]) -> Vec<u32> {
        fused.iter().map(|f| f.key).collect()
    }

    fn equal<'a>(lists: &[&'a [u32]]) -> Vec<Ranking<'a, u32>> {
        lists
            .iter()
            .map(|keys| Ranking {
                keys,
                weight: FusionWeight::ONE,
            })
            .collect()
    }

    #[test]
    fn a_lighter_list_loses_the_tie() {
        let vector = [1, 2];
        let text = [2, 1];
        let rankings = [
            Ranking {
                keys: &vector[..],
                weight: FusionWeight::ONE,
            },
            Ranking {
                keys: &text[..],
                weight: FusionWeight::new(0.3).unwrap(),
            },
        ];
        let fused = reciprocal_rank_fusion(&rankings);
        assert_eq!(keys(&fused), vec![1, 2], "the vector order wins");
        assert_eq!(fused[0].score, 1.0 / 61.0 + 0.3 / 62.0);
    }

    #[test]
    fn weights_are_finite_and_positive() {
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert!(FusionWeight::new(bad).is_none(), "{bad}");
        }
        assert_eq!(FusionWeight::new(1.0), Some(FusionWeight::ONE));
    }

    #[test]
    fn agreement_outranks_one_list_top_hit() {
        // 3 is second in both lists; 1 and 2 each top one list and miss the other.
        let vector = [1, 3, 4];
        let text = [2, 3, 5];
        let fused = reciprocal_rank_fusion(&equal(&[&vector, &text]));
        assert_eq!(keys(&fused), vec![3, 1, 2, 4, 5]);
        assert_eq!(fused[0].score, 2.0 / 62.0);
        assert_eq!(fused[1].score, 1.0 / 61.0);
    }

    #[test]
    fn mirrored_ranks_tie_and_fall_to_the_key_order() {
        let vector = [7, 9];
        let text = [9, 7];
        let fused = reciprocal_rank_fusion(&equal(&[&vector, &text]));
        assert_eq!(keys(&fused), vec![7, 9]);
        assert_eq!(fused[0].score, fused[1].score);
    }

    #[test]
    fn one_list_keeps_its_order() {
        let only = [5, 2, 8];
        let fused = reciprocal_rank_fusion(&equal(&[&only, &[]]));
        assert_eq!(keys(&fused), vec![5, 2, 8]);
    }

    #[test]
    fn a_repeated_key_counts_once_at_its_best_rank() {
        let vector = [4, 4, 6];
        let fused = reciprocal_rank_fusion(&equal(&[&vector]));
        assert_eq!(keys(&fused), vec![4, 6]);
        assert_eq!(fused[0].score, 1.0 / 61.0);
        assert_eq!(fused[1].score, 1.0 / 63.0);
    }

    #[test]
    fn empty_lists_fuse_to_nothing() {
        let empty: [u32; 0] = [];
        assert!(reciprocal_rank_fusion(&equal(&[&empty, &empty])).is_empty());
    }
}
