//! How `SEARCH` scores its candidates once the indexes have answered: the fusion of a hybrid
//! search (ADR 0153), `RERANK`'s mix (ADR 0157) and `EXPAND`'s score (ADR 0156). The Router ranks
//! live queries with these functions and `gleaph search tune` re-ranks the parts the Router
//! returns with them (ADR 0159), so a tuned weight ranks offline exactly as it will online.
//!
//! A hybrid search ranks the same vertices twice, once by vector similarity and once by BM25,
//! and the two scores live on unrelated scales (a cosine score in `[-1, 1]`, an unbounded BM25
//! sum). Two fusions bridge them, each defined over the lists' windows (a candidate missing from
//! a list earns nothing from it) and each scaling a list's share by its [`FusionWeight`]:
//!
//! - [`normalized_score_fusion`] (`FUSE BY SCORE`, the default): each list's scores are min-max
//!   normalized over its window and the fused score is the weighted sum (a convex combination
//!   when the weights sum to 1; Bruch, Gai and Ingber, TOIS 2023).
//! - [`reciprocal_rank_fusion`] (`FUSE BY RANK`): the scores are ignored; a candidate at 1-based
//!   rank `r` earns `w / (RRF_RANK_CONSTANT + r)` from a list (Cormack, Clarke and Büttcher,
//!   SIGIR 2009).

use std::collections::BTreeMap;

use candid::CandidType;
use serde::{Deserialize, Serialize};

use crate::search_expand::{ExpandCandidate, ExpandWeights};
use crate::search_weights::{SearchTuning, SearchWeights, TextShare};
use crate::vector_index::{VectorMetric, VectorOutputShape};

/// The rank constant `k` of RRF. 60 is the value of the original paper and the default of
/// `Elasticsearch`, `OpenSearch` and Azure AI Search; it damps the gap between the first ranks so
/// that one list's top hit does not outweigh agreement between the lists.
pub const RRF_RANK_CONSTANT: u32 = 60;

/// How much one list's ranks count: a finite, positive factor on `1 / (k + r)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FusionWeight(f64);

impl FusionWeight {
    /// The weight of a list without a `WEIGHT` under rank fusion.
    pub const ONE: Self = Self(1.0);

    /// The vector and TEXT lists' weights of a score fusion that gives TEXT `share`.
    #[must_use]
    pub fn score_shares(share: TextShare) -> [Self; 2] {
        [Self(share.vector()), Self(share.text())]
    }

    /// `value` as a weight, or `None` when it is not finite and positive.
    #[must_use]
    pub fn new(value: f64) -> Option<Self> {
        (value.is_finite() && value > 0.0).then_some(Self(value))
    }
}

/// One best-first list to fuse and its weight.
#[derive(Clone, Copy, Debug)]
pub struct Ranking<'a, K> {
    pub keys: &'a [K],
    pub weight: FusionWeight,
}

/// One best-first list with each key's own score (higher is better) and its weight.
#[derive(Clone, Copy, Debug)]
pub struct Scored<'a, K> {
    pub hits: &'a [(K, f64)],
    pub weight: FusionWeight,
}

/// One fused candidate and its fused score.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fused<K> {
    pub key: K,
    pub score: f64,
}

/// What 1-based rank `rank` earns in a list of weight `weight`.
fn contribution(rank: usize, weight: FusionWeight) -> f64 {
    // Ranks are bounded by the per-call candidate caps (thousands), so the conversion is exact.
    let rank = u32::try_from(rank).unwrap_or(u32::MAX);
    weight.0 / (f64::from(RRF_RANK_CONSTANT) + f64::from(rank))
}

/// Fuses best-first `rankings` into one list ordered by RRF score descending, then key
/// ascending. A key repeated within one ranking counts at its first (best) position only.
#[must_use]
pub fn reciprocal_rank_fusion<K: Ord + Copy>(rankings: &[Ranking<'_, K>]) -> Vec<Fused<K>> {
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

/// Fuses scored lists into one list ordered by the weighted sum of min-max normalized scores
/// descending, then key ascending. Within a list the best score maps to 1 and the worst to 0;
/// a list whose scores are all equal maps every key to 1. A key repeated within one list counts
/// at its first occurrence only. Non-finite scores are ignored.
#[must_use]
pub fn normalized_score_fusion<K: Ord + Copy>(lists: &[Scored<'_, K>]) -> Vec<Fused<K>> {
    let mut scores: BTreeMap<K, f64> = BTreeMap::new();
    for list in lists {
        let mut seen = std::collections::BTreeSet::new();
        let hits: Vec<(K, f64)> = list
            .hits
            .iter()
            .copied()
            .filter(|(key, score)| score.is_finite() && seen.insert(*key))
            .collect();
        let (low, high) = hits.iter().fold(
            (f64::INFINITY, f64::NEG_INFINITY),
            |(low, high), (_, score)| (low.min(*score), high.max(*score)),
        );
        let span = high - low;
        for (key, score) in hits {
            let normalized = if span > 0.0 {
                (score - low) / span
            } else {
                1.0
            };
            *scores.entry(key).or_insert(0.0) += list.weight.0 * normalized;
        }
    }
    let mut fused: Vec<Fused<K>> = scores
        .into_iter()
        .map(|(key, score)| Fused { key, score })
        .collect();
    fused.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.key.cmp(&b.key)));
    fused
}

/// Min-max scaled into `[0, 1]`; every value is 1 when they are all equal.
fn min_max(values: impl Iterator<Item = f64> + Clone) -> impl Fn(f64) -> f64 {
    let (low, high) = values.fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), v| {
        (low.min(v), high.max(v))
    });
    let span = high - low;
    move |v| if span > 0.0 { (v - low) / span } else { 1.0 }
}

/// `RERANK`'s order: `(1 - weight)·minmax(search score) + weight·minmax(MaxSim)` over the window,
/// best first, ties keeping the search's order. `window` is best first with higher-is-better
/// scores; `late` holds each hit's `MaxSim` in window order, and a hit without token vectors takes
/// the window's lowest.
#[must_use]
pub fn mix_rerank<K: Copy>(
    window: &[(K, f64)],
    late: &[Option<f32>],
    weight: f64,
) -> Vec<Fused<K>> {
    let search = min_max(window.iter().map(|&(_, v)| v));
    let late_values = late.iter().flatten().map(|&v| f64::from(v));
    let floor = late_values.clone().fold(f64::INFINITY, f64::min);
    let maxsim = min_max(late_values);
    let mut mixed: Vec<Fused<K>> = window
        .iter()
        .zip(late.iter().copied().chain(std::iter::repeat(None)))
        .map(|(&(key, value), late)| {
            let late = late.map_or(
                if floor.is_finite() {
                    maxsim(floor)
                } else {
                    0.0
                },
                |v| maxsim(f64::from(v)),
            );
            Fused {
                key,
                score: (1.0 - weight) * search(value) + weight * late,
            }
        })
        .collect();
    mixed.sort_by(|a, b| b.score.total_cmp(&a.score));
    mixed
}

/// A hit's `MaxSim` when `RERANK` scores its first `passages` passages, nearest to the query
/// first: the best of them, `None` without any.
#[must_use]
pub fn best_passage(scores: &[f32], passages: usize) -> Option<f32> {
    scores.iter().take(passages).copied().reduce(f32::max)
}

/// The floor a search's worst hit is scaled to, so that every hit seeds the walk: the graph
/// seeds only hits with a positive score.
pub const EXPAND_HIT_FLOOR: f64 = 0.05;

/// The hits that seed `EXPAND`, best first, with their higher-is-better scores scaled into
/// `[EXPAND_HIT_FLOOR, 1]` over those hits.
#[must_use]
pub fn seed_scores<K: Copy>(hits: &[(K, f64)]) -> Vec<(K, f64)> {
    let scale = min_max(hits.iter().map(|&(_, v)| v));
    hits.iter()
        .map(|&(key, v)| (key, EXPAND_HIT_FLOOR + (1.0 - EXPAND_HIT_FLOOR) * scale(v)))
        .collect()
}

/// `EXPAND`'s order over every shard's reached vertices, best first, ties by key, the best
/// `limit` kept: `hit score + pagerank·minmax(page rank) + adjacent·[neighbours a seed]`. A walk
/// whose page ranks are all equal adds nothing for page rank.
#[must_use]
pub fn score_reached<K: Ord + Copy>(
    reached: &[(K, ExpandCandidate)],
    weights: ExpandWeights,
    limit: usize,
) -> Vec<Fused<K>> {
    let (low, high) = reached
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), (_, c)| {
            (low.min(c.pagerank), high.max(c.pagerank))
        });
    let span = high - low;
    let mut scored: Vec<Fused<K>> = reached
        .iter()
        .map(|&(key, candidate)| {
            let pagerank = if span > 0.0 {
                (candidate.pagerank - low) / span
            } else {
                0.0
            };
            let adjacent = if candidate.adjacent { 1.0 } else { 0.0 };
            Fused {
                key,
                score: candidate.hit_score
                    + weights.pagerank.get() * pagerank
                    + weights.adjacent.get() * adjacent,
            }
        })
        .collect();
    scored.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.key.cmp(&b.key)));
    scored.truncate(limit);
    scored
}

/// The fusion of a hybrid search, as `search_score_parts` reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum PartsFusion {
    /// `FUSE BY SCORE`: min-max normalized scores, weighted by the TEXT share.
    Score,
    /// `FUSE BY RANK`: reciprocal rank fusion, equal weights.
    Rank,
}

/// A vertex of [`SearchScoreParts`]: its position in [`SearchScoreParts::vertices`].
pub type PartsVertex = u32;

/// A vector hit of a `search_score_parts` window: the vertex and the index's internal distance
/// (smaller is nearer under every metric).
#[derive(Clone, Copy, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct VectorPart {
    pub vertex: PartsVertex,
    pub distance: f32,
}

/// A TEXT hit of a `search_score_parts` window: the vertex and its BM25 score.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct TextPart {
    pub vertex: PartsVertex,
    pub score: u32,
}

/// A vertex's `MaxSim` per passage, nearest to the query first; empty without token vectors.
#[derive(Clone, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct LatePart {
    pub vertex: PartsVertex,
    pub passages: Vec<f32>,
}

/// A vertex `EXPAND` reached and what the walk found about it.
#[derive(Clone, Copy, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct ReachedPart {
    pub vertex: PartsVertex,
    pub candidate: ExpandCandidate,
}

/// The hybrid side of [`SearchScoreParts`].
#[derive(Clone, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct TextParts {
    pub fusion: PartsFusion,
    /// The TEXT index's best `window` vertices, best first.
    pub hits: Vec<TextPart>,
}

/// The `RERANK` side of [`SearchScoreParts`].
#[derive(Clone, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct LateParts {
    /// How many passages each vertex reports: at most the largest `rerank_passages`, fewer
    /// when the windows are wide (a call reads at most 400 passages).
    pub passages: u32,
    /// Every vertex of the vector and TEXT windows.
    pub hits: Vec<LatePart>,
}

/// The `EXPAND` side of [`SearchScoreParts`]: the walk seeded by the search ranked with the
/// parts' weights.
#[derive(Clone, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct ExpandParts {
    /// `EXPAND`'s `LIMIT`.
    pub limit: u32,
    pub reached: Vec<ReachedPart>,
    /// A shard's walk hit its edge budget or candidate cap.
    pub truncated: bool,
}

/// What one `SEARCH` sees before it weighs anything (`search_score_parts`, ADR 0159): each
/// index's window with its raw scores, each candidate's late-interaction scores, and what
/// `EXPAND` reached. [`SearchScoreParts::ranking`] ranks them exactly as the Router ranks a query
/// with the same weights.
#[derive(Clone, Debug, PartialEq, CandidType, Serialize, Deserialize)]
pub struct SearchScoreParts {
    /// The vector index the SEARCH reads, the one `ALTER VECTOR INDEX` writes tuned weights to.
    pub index_name: String,
    /// The weights the index holds now, with the request's overrides applied: the ones the parts
    /// below were collected with.
    pub weights: SearchWeights,
    /// The tuning that chose the index's weights; `None` when they were set by hand.
    pub tuned: Option<SearchTuning>,
    /// The model image the index's vectors are embedded with now: weights tuned under another
    /// image were tuned for another model.
    pub model_image: Option<[u8; 32]>,
    /// The query's `LIMIT`: the hits `RERANK` reorders and `EXPAND` seeds from.
    pub limit: u32,
    /// The vector index's metric, which turns a distance into the score a vector-only search
    /// ranks by.
    pub metric: VectorMetric,
    /// Every vertex the parts name, as encoded element ids, in the Router's tie order (by shard,
    /// then shard-local id); the parts below name a vertex by its position here.
    pub vertices: Vec<Vec<u8>>,
    /// The vector index's best `window` vertices, nearest first.
    pub vector: Vec<VectorPart>,
    /// Present for a hybrid search.
    pub text: Option<TextParts>,
    /// Present when the query has `RERANK`.
    pub late: Option<LateParts>,
    /// Present when the query has `EXPAND TO`.
    pub expand: Option<ExpandParts>,
}

impl SearchScoreParts {
    /// The vertices a query over these parts returns with `weights`, best first: the search's
    /// `LIMIT` hits, re-scored by `RERANK` when the query has it, or what `EXPAND` ranks.
    ///
    /// `EXPAND`'s hit scores come from the walk the Router seeded with [`Self::weights`], so
    /// with `EXPAND` only its own weights take effect; the others must equal the parts' to
    /// match the Router.
    #[must_use]
    pub fn ranking(&self, weights: SearchWeights) -> Vec<PartsVertex> {
        if let Some(expand) = &self.expand {
            let reached: Vec<(PartsVertex, ExpandCandidate)> = expand
                .reached
                .iter()
                .map(|part| (part.vertex, part.candidate))
                .collect();
            let limit = usize::try_from(expand.limit).unwrap_or(usize::MAX);
            return score_reached(&reached, weights.expand(), limit)
                .into_iter()
                .map(|fused| fused.key)
                .collect();
        }
        let window = self.window(weights);
        match &self.late {
            None => window.into_iter().map(|(vertex, _)| vertex).collect(),
            Some(late) => {
                let passages = usize::from(weights.rerank_passages().get());
                let best: Vec<Option<f32>> = window
                    .iter()
                    .map(|(vertex, _)| {
                        late.hits
                            .iter()
                            .find(|hit| hit.vertex == *vertex)
                            .and_then(|hit| best_passage(&hit.passages, passages))
                    })
                    .collect();
                mix_rerank(&window, &best, weights.rerank_weight().get())
                    .into_iter()
                    .map(|fused| fused.key)
                    .collect()
            }
        }
    }

    /// The search's first `limit` candidates, best first, with higher-is-better scores.
    fn window(&self, weights: SearchWeights) -> Vec<(PartsVertex, f64)> {
        let limit = usize::try_from(self.limit).unwrap_or(usize::MAX);
        let Some(text) = &self.text else {
            return self
                .vector
                .iter()
                .take(limit)
                .filter_map(|hit| {
                    vector_goodness(self.metric, hit.distance).map(|score| (hit.vertex, score))
                })
                .collect();
        };
        let fused = match text.fusion {
            PartsFusion::Rank => {
                let vector: Vec<PartsVertex> = self.vector.iter().map(|hit| hit.vertex).collect();
                let text: Vec<PartsVertex> = text.hits.iter().map(|hit| hit.vertex).collect();
                reciprocal_rank_fusion(&[
                    Ranking {
                        keys: &vector,
                        weight: FusionWeight::ONE,
                    },
                    Ranking {
                        keys: &text,
                        weight: FusionWeight::ONE,
                    },
                ])
            }
            PartsFusion::Score => {
                let [vector_weight, text_weight] = FusionWeight::score_shares(weights.text_share());
                let vector: Vec<(PartsVertex, f64)> = self
                    .vector
                    .iter()
                    .map(|hit| (hit.vertex, -f64::from(hit.distance)))
                    .collect();
                let text: Vec<(PartsVertex, f64)> = text
                    .hits
                    .iter()
                    .map(|hit| (hit.vertex, f64::from(hit.score)))
                    .collect();
                normalized_score_fusion(&[
                    Scored {
                        hits: &vector,
                        weight: vector_weight,
                    },
                    Scored {
                        hits: &text,
                        weight: text_weight,
                    },
                ])
            }
        };
        fused
            .into_iter()
            .take(limit)
            .map(|fused| (fused.key, fused.score))
            .collect()
    }
}

/// A vector hit's higher-is-better score: the negated distance, or the similarity of a metric
/// that reports one; `None` for a non-finite distance.
#[must_use]
pub fn vector_goodness(metric: VectorMetric, distance: f32) -> Option<f64> {
    match metric.output_shape() {
        VectorOutputShape::Distance => metric.to_user_distance(distance).map(|d| -f64::from(d)),
        VectorOutputShape::Score => metric.to_user_score(distance).map(f64::from),
    }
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
        let none: [(u32, f64); 0] = [];
        let lists = [Scored {
            hits: &none[..],
            weight: FusionWeight::ONE,
        }];
        assert!(normalized_score_fusion(&lists).is_empty());
    }

    fn scored(hits: &[(u32, f64)], weight: f64) -> Scored<'_, u32> {
        Scored {
            hits,
            weight: FusionWeight::new(weight).unwrap(),
        }
    }

    #[test]
    fn scores_are_min_max_normalized_per_list_then_weighted() {
        // Vector scores 0.9 / 0.8 / 0.5 -> 1, 0.75, 0. Text 12 / 2 -> 1, 0.
        let vector = [(1, 0.9), (2, 0.8), (3, 0.5)];
        let text = [(3, 12.0), (2, 2.0)];
        let fused = normalized_score_fusion(&[scored(&vector, 0.7), scored(&text, 0.3)]);
        assert_eq!(keys(&fused), vec![1, 2, 3]);
        assert!((fused[0].score - 0.7).abs() < 1e-12);
        assert!((fused[1].score - 0.7 * 0.75).abs() < 1e-12);
        assert!((fused[2].score - 0.3).abs() < 1e-12);
    }

    #[test]
    fn a_margin_counts_where_rank_fusion_sees_only_order() {
        // TEXT barely prefers 2 over 1; the vector strongly prefers 1. Rank fusion with equal
        // weights ties them, the score sum keeps the vector's margin.
        let vector = [(1, 0.9), (2, 0.1)];
        let text = [(2, 10.0), (1, 9.9)];
        let fused = normalized_score_fusion(&[scored(&vector, 0.5), scored(&text, 0.5)]);
        assert_eq!(keys(&fused), vec![1, 2]);
    }

    #[test]
    fn a_flat_list_counts_fully_for_each_member() {
        let vector = [(4, 0.3), (5, 0.3)];
        let fused = normalized_score_fusion(&[scored(&vector, 0.7)]);
        assert_eq!(keys(&fused), vec![4, 5]);
        assert_eq!(fused[0].score, 0.7);
        assert_eq!(fused[1].score, 0.7);
    }

    #[test]
    fn a_repeated_key_and_non_finite_scores_count_once_or_not_at_all() {
        let vector = [(1, 1.0), (1, 0.0), (2, f64::NAN), (3, 0.0)];
        let fused = normalized_score_fusion(&[scored(&vector, 1.0)]);
        assert_eq!(keys(&fused), vec![1, 3]);
        assert_eq!(fused[0].score, 1.0);
        assert_eq!(fused[1].score, 0.0);
    }

    #[test]
    fn a_hit_takes_its_best_of_the_first_passages() {
        let scores = [0.25, 0.75, 0.5];
        assert_eq!(best_passage(&scores, 1), Some(0.25));
        assert_eq!(best_passage(&scores, 2), Some(0.75));
        assert_eq!(best_passage(&scores, 8), Some(0.75));
        assert_eq!(best_passage(&[], 2), None);
    }
}
