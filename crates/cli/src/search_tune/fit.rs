//! Choosing weights from labelled questions (ADR 0159): each stage searches a grid of one
//! search step's weights over the questions' score parts, estimates the gain on held-out
//! questions by k-fold cross-validation, and adopts its best value only when enough questions
//! back it and the gain's bootstrap confidence interval lies above zero.

use gleaph_graph_kernel::search_expand::ExpandWeight;
use gleaph_graph_kernel::search_scoring::{PartsFusion, SearchScoreParts};
use gleaph_graph_kernel::search_weights::{
    RerankPassages, RerankWeight, SearchWeights, SearchWeightsPatch, TextShare,
};
use serde::Serialize;

use super::metric::{Grades, Metric};

/// Fewer labelled questions than this never change the index: on the `STaRK` graphs, weights
/// tuned on 5 to 20 questions lost to the defaults in 8 to 14% of draws.
pub const MIN_QUESTIONS: usize = 100;
/// Cross-validation folds.
const FOLDS: usize = 5;
/// Bootstrap resamples of the held-out gain.
const RESAMPLES: usize = 2_000;
/// Values within this much of the best mean count as tied; the one nearest the current value
/// wins, so noise does not move a weight.
const NEAR_TIE: f64 = 0.002;
/// The shuffle and bootstrap seed: a run over the same parts reports the same numbers.
const SEED: u64 = 0x5EA2_C47E_0159;

/// One labelled question: what its search saw and which vertices are relevant.
#[derive(Clone, Debug)]
pub struct Question {
    /// What the Router's search saw.
    pub parts: SearchScoreParts,
    /// The relevant vertices' grades.
    pub grades: Grades,
}

/// A search step whose weights a stage tunes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// The TEXT share of a hybrid search's score fusion.
    Fusion,
    /// `RERANK`'s weight and passages per hit.
    Rerank,
    /// `EXPAND`'s page rank and adjacency weights.
    Expand,
}

/// What a stage did with its best value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// Adopted: enough questions, and the held-out gain's interval lies above zero.
    Adopted,
    /// The current value is the best (or tied with it).
    CurrentIsBest,
    /// Fewer than [`MIN_QUESTIONS`] questions.
    TooFewQuestions,
    /// The held-out gain's interval reaches zero.
    NoClearGain,
}

/// One stage's outcome.
#[derive(Clone, Debug, Serialize)]
pub struct StageReport {
    /// The step tuned.
    pub stage: Stage,
    /// The weights the stage started from.
    pub from: SearchWeights,
    /// The best weights over every question.
    pub best: SearchWeights,
    /// The metric's mean with `from` and with `best`, over every question.
    pub from_score: f64,
    /// The metric's mean with `best`.
    pub best_score: f64,
    /// The mean held-out gain of cross-validation and its 95% bootstrap interval.
    pub gain: f64,
    /// The interval's lower end.
    pub gain_low: f64,
    /// The interval's upper end.
    pub gain_high: f64,
    /// Whether `best` was adopted, and why not.
    pub decision: Decision,
}

/// What tuning found.
#[derive(Clone, Debug, Serialize)]
pub struct Tuning {
    /// The questions tuned with.
    pub questions: usize,
    /// The metric maximized.
    pub metric: String,
    /// The index's weights now.
    pub current: SearchWeights,
    /// Each stage, in search order.
    pub stages: Vec<StageReport>,
    /// The weights after every adopted stage.
    pub tuned: SearchWeights,
}

impl Tuning {
    /// The weights tuning changed.
    #[must_use]
    pub fn patch(&self) -> SearchWeightsPatch {
        let (now, tuned) = (self.current, self.tuned);
        SearchWeightsPatch {
            text_share: (tuned.text_share() != now.text_share()).then(|| tuned.text_share()),
            rerank_weight: (tuned.rerank_weight() != now.rerank_weight())
                .then(|| tuned.rerank_weight()),
            rerank_passages: (tuned.rerank_passages() != now.rerank_passages())
                .then(|| tuned.rerank_passages()),
            expand_pagerank: (tuned.expand().pagerank != now.expand().pagerank)
                .then(|| tuned.expand().pagerank),
            expand_adjacent: (tuned.expand().adjacent != now.expand().adjacent)
                .then(|| tuned.expand().adjacent),
        }
    }
}

/// The stages the questions' statement has, in search order.
///
/// # Errors
///
/// Returns a message when the questions disagree on the index or its weights, or when the
/// statement has nothing to tune.
pub fn stages(questions: &[Question]) -> Result<Vec<Stage>, String> {
    let first = questions
        .first()
        .ok_or_else(|| "no labelled question to tune with".to_owned())?;
    if questions.iter().any(|q| {
        q.parts.index_name != first.parts.index_name || q.parts.weights != first.parts.weights
    }) {
        return Err("the questions searched different indexes or weights".into());
    }
    let all = |test: fn(&SearchScoreParts) -> bool| questions.iter().all(|q| test(&q.parts));
    if all(|parts| parts.expand.is_some()) {
        return Ok(vec![Stage::Expand]);
    }
    let mut stages = Vec::new();
    if all(|parts| {
        parts
            .text
            .as_ref()
            .is_some_and(|text| text.fusion == PartsFusion::Score)
    }) {
        stages.push(Stage::Fusion);
    }
    if all(|parts| parts.late.is_some()) {
        stages.push(Stage::Rerank);
    }
    if stages.is_empty() {
        return Err(
            "nothing to tune: the statement has no hybrid TEXT under score fusion, no \
                    RERANK and no EXPAND"
                .into(),
        );
    }
    Ok(stages)
}

/// Tunes every stage in order, each from the weights the stages before it adopted.
///
/// # Errors
///
/// Fails as [`stages`] does.
pub fn tune(questions: &[Question], metric: Metric) -> Result<Tuning, String> {
    let stages = stages(questions)?;
    let current = questions
        .first()
        .map_or_else(SearchWeights::default, |q| q.parts.weights);
    let mut tuned = current;
    let mut reports = Vec::new();
    for stage in stages {
        let report = tune_stage(questions, metric, stage, tuned);
        if report.decision == Decision::Adopted {
            tuned = report.best;
        }
        reports.push(report);
    }
    Ok(Tuning {
        questions: questions.len(),
        metric: metric.to_string(),
        current,
        stages: reports,
        tuned,
    })
}

/// `base` with `patch` applied.
fn with(base: SearchWeights, patch: SearchWeightsPatch) -> SearchWeights {
    base.patched(&patch)
}

/// `numerator / denominator` for small grid indexes.
fn ratio(numerator: u8, denominator: u8) -> f64 {
    f64::from(numerator) / f64::from(denominator)
}

/// A stage's grid: the current weights first, then every other value with its distance from the
/// current one, which breaks near-ties.
fn candidates(
    stage: Stage,
    base: SearchWeights,
    questions: &[Question],
) -> Vec<(SearchWeights, f64)> {
    let mut grid = vec![(base, 0.0)];
    match stage {
        Stage::Fusion => {
            let now = base.text_share().text();
            for step in 1..20 {
                let share = ratio(step, 20);
                if let Some(text_share) = TextShare::new(share) {
                    let patch = SearchWeightsPatch {
                        text_share: Some(text_share),
                        ..SearchWeightsPatch::default()
                    };
                    grid.push((with(base, patch), (share - now).abs()));
                }
            }
        }
        Stage::Rerank => {
            let reported = questions
                .iter()
                .filter_map(|q| q.parts.late.as_ref().map(|late| late.passages))
                .min()
                .unwrap_or(1);
            let most = u8::try_from(reported)
                .unwrap_or(RerankPassages::MAX)
                .min(RerankPassages::MAX);
            let (now_weight, now_passages) =
                (base.rerank_weight().get(), base.rerank_passages().get());
            for passages in 1..=most {
                for step in 0..=20 {
                    let weight = ratio(step, 20);
                    let patch = SearchWeightsPatch {
                        rerank_weight: RerankWeight::new(weight),
                        rerank_passages: RerankPassages::new(passages.into()),
                        ..SearchWeightsPatch::default()
                    };
                    let distance = (weight - now_weight).abs()
                        + 0.25 * f64::from(passages.abs_diff(now_passages));
                    grid.push((with(base, patch), distance));
                }
            }
        }
        Stage::Expand => {
            const PAGERANK: [f64; 11] = [0.0, 0.05, 0.1, 0.2, 0.3, 0.5, 1.0, 2.0, 3.0, 5.0, 10.0];
            let now = base.expand();
            // Page rank weights span 200x across graphs: compare them on a log scale.
            let log = |v: f64| (v + 0.05).ln();
            for pagerank in PAGERANK {
                for step in 0..=10 {
                    let adjacent = ratio(step, 10);
                    let patch = SearchWeightsPatch {
                        expand_pagerank: ExpandWeight::new(pagerank),
                        expand_adjacent: ExpandWeight::new(adjacent),
                        ..SearchWeightsPatch::default()
                    };
                    let distance = (log(pagerank) - log(now.pagerank.get())).abs()
                        + (adjacent - now.adjacent.get()).abs();
                    grid.push((with(base, patch), distance));
                }
            }
        }
    }
    grid
}

/// The mean of `values`; 0 when empty.
fn mean(values: impl Iterator<Item = f64>) -> f64 {
    let (sum, count) = values.fold((0.0, 0u32), |(sum, count), v| (sum + v, count + 1));
    if count == 0 {
        0.0
    } else {
        sum / f64::from(count)
    }
}

/// The candidate with the best mean, or among those within [`NEAR_TIE`] of it the nearest to
/// the current value. `means` and `distances` are indexed alike and not empty.
fn choose(means: &[f64], distances: &[f64]) -> usize {
    let best = means.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    (0..means.len())
        .filter(|&c| means[c] >= best - NEAR_TIE)
        .min_by(|&a, &b| distances[a].total_cmp(&distances[b]))
        .unwrap_or(0)
}

/// `SplitMix64`: a small, seeded generator, enough for shuffling and resampling.
struct SplitMix(u64);

impl SplitMix {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A value in `0..bound` (`bound > 0`).
    fn below(&mut self, bound: usize) -> usize {
        let bound = u64::try_from(bound).unwrap_or(u64::MAX).max(1);
        usize::try_from(self.next() % bound).unwrap_or(0)
    }
}

fn tune_stage(
    questions: &[Question],
    metric: Metric,
    stage: Stage,
    base: SearchWeights,
) -> StageReport {
    let grid = candidates(stage, base, questions);
    let distances: Vec<f64> = grid.iter().map(|(_, d)| *d).collect();
    // scores[c][q]: question q's metric under candidate c.
    let scores: Vec<Vec<f64>> = grid
        .iter()
        .map(|(weights, _)| {
            questions
                .iter()
                .map(|q| metric.score(&q.parts.ranking(*weights), &q.grades))
                .collect()
        })
        .collect();
    let n = questions.len();
    let all_means: Vec<f64> = scores.iter().map(|s| mean(s.iter().copied())).collect();
    let best = choose(&all_means, &distances);

    // Cross-validation: each fold's held-out questions are scored with the value chosen on the
    // other folds, against the current value.
    let mut rng = SplitMix(SEED);
    let mut order: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        order.swap(i, rng.below(i + 1));
    }
    let folds = FOLDS.min(n);
    let mut gains = vec![0.0; n];
    if folds > 1 {
        for fold in 0..folds {
            let held_out = |position: usize| position % folds == fold;
            let train_means: Vec<f64> = scores
                .iter()
                .map(|s| {
                    mean(
                        order
                            .iter()
                            .enumerate()
                            .filter(|(position, _)| !held_out(*position))
                            .map(|(_, &q)| s[q]),
                    )
                })
                .collect();
            let chosen = choose(&train_means, &distances);
            for (position, &q) in order.iter().enumerate() {
                if held_out(position) {
                    gains[q] = scores[chosen][q] - scores[0][q];
                }
            }
        }
    }
    let gain = mean(gains.iter().copied());
    let (gain_low, gain_high) = bootstrap(&gains, &mut rng);
    let decision = if best == 0 || grid[best].0 == base {
        Decision::CurrentIsBest
    } else if n < MIN_QUESTIONS {
        Decision::TooFewQuestions
    } else if gain_low > 0.0 {
        Decision::Adopted
    } else {
        Decision::NoClearGain
    };
    StageReport {
        stage,
        from: base,
        best: grid[best].0,
        from_score: all_means[0],
        best_score: all_means[best],
        gain,
        gain_low,
        gain_high,
        decision,
    }
}

/// The 95% percentile interval of the mean of `values` over [`RESAMPLES`] resamples.
fn bootstrap(values: &[f64], rng: &mut SplitMix) -> (f64, f64) {
    if values.is_empty() {
        return (0.0, 0.0);
    }
    let mut means: Vec<f64> = (0..RESAMPLES)
        .map(|_| mean((0..values.len()).map(|_| values[rng.below(values.len())])))
        .collect();
    means.sort_by(f64::total_cmp);
    let low = RESAMPLES / 40;
    let high = RESAMPLES - 1 - low;
    (means[low], means[high])
}

#[cfg(test)]
mod tests {
    use gleaph_graph_kernel::search_scoring::{
        LatePart, LateParts, TextPart, TextParts, VectorPart,
    };
    use gleaph_graph_kernel::vector_index::VectorMetric;

    use super::*;

    /// A hybrid question over four vertices where the relevant vertex 1 ranks first by BM25 and
    /// last by distance, and its first passage's `MaxSim` is the best.
    fn question() -> Question {
        Question {
            parts: SearchScoreParts {
                index_name: "doc".into(),
                weights: SearchWeights::default(),
                tuned: None,
                model_image: None,
                limit: 3,
                metric: VectorMetric::L2Squared,
                vertices: (0..4u8).map(|v| vec![v]).collect(),
                vector: [(0, 0.1), (2, 0.2), (3, 0.3), (1, 0.9)]
                    .into_iter()
                    .map(|(vertex, distance)| VectorPart { vertex, distance })
                    .collect(),
                text: Some(TextParts {
                    fusion: PartsFusion::Score,
                    hits: [(1, 30), (0, 10)]
                        .into_iter()
                        .map(|(vertex, score)| TextPart { vertex, score })
                        .collect(),
                }),
                late: Some(LateParts {
                    passages: 2,
                    hits: [
                        (0, vec![0.1, 0.2]),
                        (1, vec![0.9, 0.1]),
                        (2, vec![0.2]),
                        (3, vec![]),
                    ]
                    .into_iter()
                    .map(|(vertex, passages)| LatePart { vertex, passages })
                    .collect(),
                }),
                expand: None,
            },
            grades: Grades::new([(1, 1.0)].into_iter().collect(), [1.0]),
        }
    }

    #[test]
    fn a_consistent_gain_is_adopted_with_enough_questions() {
        let questions = vec![question(); MIN_QUESTIONS];
        let tuning = tune(&questions, Metric::Mrr(1)).unwrap();
        assert_eq!(tuning.stages.len(), 2);
        let fusion = &tuning.stages[0];
        assert_eq!(fusion.stage, Stage::Fusion);
        assert!(fusion.best_score >= fusion.from_score);
        let rerank = &tuning.stages[1];
        assert_eq!(rerank.stage, Stage::Rerank);
        assert_eq!(rerank.best_score, 1.0);
        assert!(
            tuning
                .stages
                .iter()
                .any(|s| s.decision == Decision::Adopted)
        );
        let patch = tuning.patch();
        assert!(!patch.is_empty());
        // The tuned weights rank the relevant vertex first.
        let ranked = questions[0].parts.ranking(tuning.tuned);
        assert_eq!(ranked.first(), Some(&1));
    }

    #[test]
    fn too_few_questions_change_nothing() {
        let questions = vec![question(); MIN_QUESTIONS - 1];
        let tuning = tune(&questions, Metric::Mrr(1)).unwrap();
        assert!(tuning.stages.iter().all(|s| matches!(
            s.decision,
            Decision::TooFewQuestions | Decision::CurrentIsBest
        )));
        assert!(tuning.patch().is_empty());
        assert_eq!(tuning.tuned, tuning.current);
    }

    #[test]
    fn near_ties_keep_the_current_value() {
        assert_eq!(choose(&[0.5, 0.501, 0.4], &[0.0, 0.3, 0.1]), 0);
        assert_eq!(choose(&[0.5, 0.51, 0.4], &[0.0, 0.3, 0.1]), 1);
    }

    #[test]
    fn statements_without_tunable_steps_are_refused() {
        let mut plain = question();
        plain.parts.text = None;
        plain.parts.late = None;
        assert!(stages(&[plain]).unwrap_err().contains("nothing to tune"));
        let mut other = question();
        other.parts.index_name = "other".into();
        assert!(stages(&[question(), other]).is_err());
    }
}
