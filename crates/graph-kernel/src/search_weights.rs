//! The weights a vector index keeps for the searches over it (ADR 0159).
//!
//! A hybrid search's TEXT share, `RERANK`'s weight and passage count, and `EXPAND`'s page rank
//! and adjacency weights all depend on the embedding model and the graph, so the index carries
//! them: `CREATE VECTOR INDEX … OPTIONS` sets them, `ALTER VECTOR INDEX … SET OPTIONS` (which
//! `gleaph search tune` writes) changes them, and a query's `WEIGHT` / `WEIGHTS` overrides them.
//! Without an option the engine default holds.
use candid::CandidType;
use serde::{Deserialize, Serialize};

use crate::search_expand::{ExpandWeight, ExpandWeights};

/// The TEXT ranking's share of a hybrid search's score fusion; the vector ranking takes the rest.
/// Strictly between 0 and 1, so both rankings count.
#[derive(Clone, Copy, Debug, CandidType, Serialize, Deserialize)]
pub struct TextShare(f64);

impl TextShare {
    /// `value` when it is strictly between 0 and 1.
    #[must_use]
    pub fn new(value: f64) -> Option<Self> {
        (value > 0.0 && value < 1.0).then_some(Self(value))
    }

    /// The TEXT ranking's weight.
    #[must_use]
    pub const fn text(self) -> f64 {
        self.0
    }

    /// The vector ranking's weight: `1 - text`.
    #[must_use]
    pub fn vector(self) -> f64 {
        1.0 - self.0
    }
}

impl Default for TextShare {
    /// With bekko-embedding-v1-a8m, a dense share of 0.65 to 0.8 was best on MIRACL-ja,
    /// MIRACL-fr and MLDR-en, and 0.7 stayed within 0.01 nDCG@10 of the best on each (ADR 0153).
    fn default() -> Self {
        Self(0.3)
    }
}

impl PartialEq for TextShare {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for TextShare {}

/// `RERANK`'s share `β` of the mixed score `(1 − β)·minmax(search) + β·minmax(MaxSim)`, in
/// `0..=1`.
#[derive(Clone, Copy, Debug, CandidType, Serialize, Deserialize)]
pub struct RerankWeight(f64);

impl RerankWeight {
    /// `value` when it lies in `0..=1`.
    #[must_use]
    pub fn new(value: f64) -> Option<Self> {
        (0.0..=1.0).contains(&value).then_some(Self(value))
    }

    /// The weight.
    #[must_use]
    pub const fn get(self) -> f64 {
        self.0
    }
}

impl Default for RerankWeight {
    /// On MIRACL-ja/fr and MLDR-en, 0.5 gained +0.074 / +0.049 / +0.033 nDCG@10 over the fused
    /// ranking (ADR 0157).
    fn default() -> Self {
        Self(0.5)
    }
}

impl PartialEq for RerankWeight {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}

impl Eq for RerankWeight {}

/// How many of each hit's passages nearest to the query `RERANK` scores; the hit takes the best.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct RerankPassages(u8);

impl RerankPassages {
    /// The most passages per hit: with the 400-passage cap per query, `LIMIT` 100.
    pub const MAX: u8 = 4;

    /// `value` when it lies in `1..=MAX`.
    #[must_use]
    pub fn new(value: u64) -> Option<Self> {
        u8::try_from(value)
            .ok()
            .filter(|count| (1..=Self::MAX).contains(count))
            .map(Self)
    }

    /// The passage count.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl Default for RerankPassages {
    /// On long MLDR pages, scoring every passage lost to the fused ranking and the nearest two
    /// won (ADR 0157).
    fn default() -> Self {
        Self(2)
    }
}

/// Every search weight one vector index keeps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct SearchWeights {
    text_share: TextShare,
    rerank_weight: RerankWeight,
    rerank_passages: RerankPassages,
    expand: ExpandWeights,
}

impl SearchWeights {
    /// A hybrid search's TEXT share under score fusion.
    #[must_use]
    pub const fn text_share(self) -> TextShare {
        self.text_share
    }

    /// `RERANK`'s weight.
    #[must_use]
    pub const fn rerank_weight(self) -> RerankWeight {
        self.rerank_weight
    }

    /// `RERANK`'s passages per hit.
    #[must_use]
    pub const fn rerank_passages(self) -> RerankPassages {
        self.rerank_passages
    }

    /// `EXPAND`'s weights.
    #[must_use]
    pub const fn expand(self) -> ExpandWeights {
        self.expand
    }

    /// These weights with every value `patch` sets replaced.
    #[must_use]
    pub fn patched(self, patch: &SearchWeightsPatch) -> Self {
        Self {
            text_share: patch.text_share.unwrap_or(self.text_share),
            rerank_weight: patch.rerank_weight.unwrap_or(self.rerank_weight),
            rerank_passages: patch.rerank_passages.unwrap_or(self.rerank_passages),
            expand: ExpandWeights {
                pagerank: patch.expand_pagerank.unwrap_or(self.expand.pagerank),
                adjacent: patch.expand_adjacent.unwrap_or(self.expand.adjacent),
            },
        }
    }
}

/// The search weights one statement (or one `search_score_parts` call) sets; the rest keep their
/// value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct SearchWeightsPatch {
    /// `hybrid_text_weight`.
    pub text_share: Option<TextShare>,
    /// `rerank_weight`.
    pub rerank_weight: Option<RerankWeight>,
    /// `rerank_passages`.
    pub rerank_passages: Option<RerankPassages>,
    /// `expand_pagerank`.
    pub expand_pagerank: Option<ExpandWeight>,
    /// `expand_adjacent`.
    pub expand_adjacent: Option<ExpandWeight>,
}

impl SearchWeightsPatch {
    /// Whether the patch sets no weight.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// What `gleaph search tune --apply` records with the weights it writes (ADR 0159): how many
/// labelled questions chose them and by which metric. `ALTER VECTOR INDEX … SET OPTIONS
/// { tuned_questions: n, tuned_metric: 'ndcg@10', … }` carries it.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct TuningNote {
    questions: u32,
    metric: String,
}

impl TuningNote {
    /// The longest metric name a note keeps.
    pub const MAX_METRIC_BYTES: usize = 32;

    /// A note for `questions` (at least one) and a metric name of 1 to
    /// [`Self::MAX_METRIC_BYTES`] ASCII letters, digits and `@ _ - .`.
    #[must_use]
    pub fn new(questions: u32, metric: &str) -> Option<Self> {
        let name = !metric.is_empty()
            && metric.len() <= Self::MAX_METRIC_BYTES
            && metric
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'@' | b'_' | b'-' | b'.'));
        (questions > 0 && name).then(|| Self {
            questions,
            metric: metric.to_owned(),
        })
    }

    /// The labelled questions the weights were tuned on.
    #[must_use]
    pub const fn questions(&self) -> u32 {
        self.questions
    }

    /// The metric they were tuned for, such as `ndcg@10`.
    #[must_use]
    pub fn metric(&self) -> &str {
        &self.metric
    }
}

/// The record an index keeps of the tuning that chose its current weights: the note, when it
/// was written, and the model image the index held then. A later model image means the weights
/// were tuned for another model.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct SearchTuning {
    /// What the tuning reported.
    pub note: TuningNote,
    /// When the `ALTER` ran, in nanoseconds since the Unix epoch.
    pub at_ns: u64,
    /// The index's model image then; `None` for an index without one.
    pub model_image: Option<[u8; 32]>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tuning_note_names_a_plain_metric() {
        let note = TuningNote::new(120, "ndcg@10").expect("a note");
        assert_eq!((note.questions(), note.metric()), (120, "ndcg@10"));
        for (questions, metric) in [(0, "ndcg@10"), (1, ""), (1, "it's"), (1, &"x".repeat(33))] {
            assert!(TuningNote::new(questions, metric).is_none(), "{metric}");
        }
    }

    #[test]
    fn defaults_are_the_measured_engine_values() {
        let weights = SearchWeights::default();
        assert_eq!(weights.text_share().text().to_bits(), 0.3_f64.to_bits());
        assert_eq!(weights.rerank_weight().get().to_bits(), 0.5_f64.to_bits());
        assert_eq!(weights.rerank_passages().get(), 2);
        assert_eq!(weights.expand(), ExpandWeights::default());
    }

    #[test]
    fn a_patch_replaces_only_what_it_sets() {
        let patch = SearchWeightsPatch {
            text_share: TextShare::new(0.2),
            rerank_passages: RerankPassages::new(3),
            ..SearchWeightsPatch::default()
        };
        let weights = SearchWeights::default().patched(&patch);
        assert_eq!(weights.text_share(), TextShare::new(0.2).unwrap());
        assert_eq!(weights.rerank_passages().get(), 3);
        assert_eq!(weights.rerank_weight(), RerankWeight::default());
        assert_eq!(weights.expand(), ExpandWeights::default());
        assert!(SearchWeightsPatch::default().is_empty());
        assert!(!patch.is_empty());
    }

    #[test]
    fn values_outside_their_range_are_refused() {
        assert!(TextShare::new(0.0).is_none());
        assert!(TextShare::new(1.0).is_none());
        assert!(TextShare::new(f64::NAN).is_none());
        assert!(RerankWeight::new(1.5).is_none());
        assert!(RerankWeight::new(1.0).is_some());
        assert!(RerankPassages::new(0).is_none());
        assert!(RerankPassages::new(5).is_none());
        assert!(RerankPassages::new(4).is_some());
    }
}
