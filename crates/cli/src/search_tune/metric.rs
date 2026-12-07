//! The ranking quality `gleaph search tune` maximizes, averaged over the labelled questions.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use gleaph_graph_kernel::search_scoring::PartsVertex;

/// A ranking metric with its cutoff: `ndcg@k` (linear gain, as `trec_eval` and BEIR compute it),
/// `mrr@k` or `recall@k`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    /// Normalized discounted cumulative gain over the first k.
    Ndcg(usize),
    /// Reciprocal rank of the first relevant document within the first k.
    Mrr(usize),
    /// Share of the relevant documents within the first k.
    Recall(usize),
}

impl Default for Metric {
    fn default() -> Self {
        Self::Ndcg(10)
    }
}

impl FromStr for Metric {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let (name, cutoff) = text
            .split_once('@')
            .ok_or_else(|| format!("metric {text:?}: write ndcg@10, mrr@10 or recall@100"))?;
        let cutoff: usize = cutoff
            .parse()
            .ok()
            .filter(|k| *k > 0)
            .ok_or_else(|| format!("metric {text:?}: the cutoff must be a positive integer"))?;
        match name.to_ascii_lowercase().as_str() {
            "ndcg" => Ok(Self::Ndcg(cutoff)),
            "mrr" => Ok(Self::Mrr(cutoff)),
            "recall" => Ok(Self::Recall(cutoff)),
            _ => Err(format!("metric {text:?}: use ndcg, mrr or recall")),
        }
    }
}

impl fmt::Display for Metric {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ndcg(k) => write!(f, "ndcg@{k}"),
            Self::Mrr(k) => write!(f, "mrr@{k}"),
            Self::Recall(k) => write!(f, "recall@{k}"),
        }
    }
}

/// One question's relevance: the grade of each relevant vertex the parts name, and every
/// relevant document's grade (found or not), best first, for the ideal ranking.
#[derive(Clone, Debug, PartialEq)]
pub struct Grades {
    found: BTreeMap<PartsVertex, f64>,
    ideal: Vec<f64>,
}

impl Grades {
    /// `found` maps the parts' vertices to their grades; `all` holds every relevant document's
    /// grade, including documents the search never reached.
    #[must_use]
    pub fn new(found: BTreeMap<PartsVertex, f64>, all: impl IntoIterator<Item = f64>) -> Self {
        let mut ideal: Vec<f64> = all.into_iter().filter(|g| *g > 0.0).collect();
        ideal.sort_by(|a, b| b.total_cmp(a));
        Self { found, ideal }
    }

    /// How many relevant documents the question has.
    #[must_use]
    pub fn relevant(&self) -> usize {
        self.ideal.len()
    }
}

/// The discount of 0-based rank `rank`: `1 / log2(rank + 2)`.
fn discount(rank: usize) -> f64 {
    let position = u32::try_from(rank).unwrap_or(u32::MAX);
    1.0 / (f64::from(position) + 2.0).log2()
}

impl Metric {
    /// The metric of one ranking, best first.
    #[must_use]
    pub fn score(self, ranking: &[PartsVertex], grades: &Grades) -> f64 {
        let grade = |vertex: &PartsVertex| grades.found.get(vertex).copied().unwrap_or(0.0);
        match self {
            Self::Ndcg(k) => {
                let dcg: f64 = ranking
                    .iter()
                    .take(k)
                    .enumerate()
                    .map(|(rank, vertex)| grade(vertex) * discount(rank))
                    .sum();
                let ideal: f64 = grades
                    .ideal
                    .iter()
                    .take(k)
                    .enumerate()
                    .map(|(rank, g)| g * discount(rank))
                    .sum();
                if ideal > 0.0 { dcg / ideal } else { 0.0 }
            }
            Self::Mrr(k) => ranking
                .iter()
                .take(k)
                .position(|vertex| grade(vertex) > 0.0)
                .map_or(0.0, |rank| {
                    1.0 / f64::from(u32::try_from(rank + 1).unwrap_or(u32::MAX))
                }),
            Self::Recall(k) => {
                let hits = ranking
                    .iter()
                    .take(k)
                    .filter(|vertex| grade(vertex) > 0.0)
                    .count();
                let total = grades.relevant();
                if total == 0 {
                    0.0
                } else {
                    let count = |n: usize| f64::from(u32::try_from(n).unwrap_or(u32::MAX));
                    count(hits) / count(total)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_parse_and_print() {
        assert_eq!("ndcg@10".parse::<Metric>().unwrap(), Metric::Ndcg(10));
        assert_eq!("MRR@5".parse::<Metric>().unwrap(), Metric::Mrr(5));
        assert_eq!(Metric::Recall(100).to_string(), "recall@100");
        for bad in ["ndcg", "ndcg@0", "map@10", "ndcg@x"] {
            assert!(bad.parse::<Metric>().is_err(), "{bad}");
        }
    }

    #[test]
    fn scores_match_hand_computation() {
        // Relevant: vertex 2 (grade 2), vertex 5 (grade 1) and one document never reached.
        let grades = Grades::new([(2, 2.0), (5, 1.0)].into_iter().collect(), [2.0, 1.0, 1.0]);
        let ranking = [9, 2, 5];
        let dcg = 2.0 / 3f64.log2() + 1.0 / 4f64.log2();
        let ideal = 2.0 + 1.0 / 3f64.log2() + 1.0 / 4f64.log2();
        assert!((Metric::Ndcg(10).score(&ranking, &grades) - dcg / ideal).abs() < 1e-12);
        assert!((Metric::Mrr(10).score(&ranking, &grades) - 0.5).abs() < 1e-12);
        assert_eq!(Metric::Mrr(1).score(&ranking, &grades), 0.0);
        assert!((Metric::Recall(2).score(&ranking, &grades) - 1.0 / 3.0).abs() < 1e-12);
    }
}
