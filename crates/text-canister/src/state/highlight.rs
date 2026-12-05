//! Where a query matched a value: what `snippets` and `highlights` mark.
//!
//! The value is analyzed again, by the index's own pipeline, with each unit's bytes in the value
//! ([`Pipeline::locate`]), so a match is exactly what ranking counted: a word or its stem, a CJK
//! bigram, a dictionary lemma (marking the inflected surface it came from). The query reads as
//! `text_score` reads it ([`Quoted`](super::quoted::Quoted), then
//! [`wanted`](super::operators::wanted)): when it quotes a phrase, the phrases are marked where
//! their surface units stand at their relative positions and the words outside the quotes are
//! marked anywhere; otherwise every word of the query is. A word with `*` or `~` marks every unit
//! it asks for, by the rule the search expands it by ([`Word::matches`]). Nothing is stored for this: the index
//! keeps no offsets, and only the few values a query returns are analyzed again.
//!
//! Each term weighs about its inverse document frequency, a phrase the sum of its units, so a
//! snippet prefers the rare words of the query ([`concorde_highlight`] picks the window).

use super::operators::{Wanted, wanted};
use crate::analyzer::{Located, Pipeline, Positioned, Role};
use concorde_highlight::Mark;
use concorde_segment::Word;
use gleaph_graph_kernel::provisioning::init_args::TextPositions;
use std::collections::HashMap;

/// What a query asks to be marked: its terms and its phrases, each with a weight.
#[derive(Debug)]
pub(crate) struct Highlight {
    /// What the words outside the quotes ask for.
    words: Wanted,
    /// The weight of each of [`Self::words`], in order.
    weights: Vec<u32>,
    /// Each phrase: its surface units at their slots counted from the first, and its weight.
    phrases: Vec<(Vec<(u32, String)>, u32)>,
}

impl Highlight {
    /// What `query`, as `text_score` reads it under `pipeline`, marks. `weight` gives a unit's
    /// weight (from its document frequency).
    pub(crate) fn new(pipeline: Pipeline, query: &str, weight: impl Fn(&str) -> u32) -> Self {
        let quoted = super::quoted::Quoted::parse(query);
        let phrases: Vec<(Vec<(u32, String)>, u32)> = quoted
            .phrases()
            .iter()
            .map(|phrase| {
                let analyzed = pipeline.analyze_positioned(phrase, TextPositions::Kept);
                let units: Vec<(u32, &str)> = analyzed.surface().collect();
                let first = units.first().map_or(0, |(slot, _)| *slot);
                let units: Vec<(u32, String)> = units
                    .into_iter()
                    .map(|(slot, unit)| (slot.saturating_sub(first), unit.to_owned()))
                    .collect();
                let total = units
                    .iter()
                    .fold(0_u32, |sum, (_, unit)| sum.saturating_add(weight(unit)));
                (units, total)
            })
            .filter(|(units, _)| !units.is_empty())
            .collect();
        // Quotes around nothing are punctuation, as `text_score` reads them.
        let free = if phrases.is_empty() {
            query
        } else {
            quoted.free()
        };
        let words = wanted(pipeline, free);
        let weights = words.words().map(|(term, _)| weight(term)).collect();
        Self {
            words,
            weights,
            phrases,
        }
    }

    /// The marks of `located`, a value analyzed by [`Pipeline::locate`]. Parts number the words
    /// in order, then the phrases.
    pub(crate) fn marks(&self, located: &Positioned<Located>) -> Vec<Mark> {
        let mut marks = Vec::new();
        let words: Vec<(Word<'_>, u32)> = self
            .words
            .words()
            .map(|(_, word)| word)
            .zip(self.weights.iter().copied())
            .collect();
        for unit in located.located() {
            let found = words
                .iter()
                .zip(0_u32..)
                .find(|((word, _), _)| word.matches(unit.unit().as_bytes()));
            if let Some(((_, weight), part)) = found {
                marks.push(Mark::new(unit.span(), part, *weight));
            }
        }
        if self.phrases.is_empty() {
            return marks;
        }
        // The surface units at each slot, with their bytes.
        let mut surface: HashMap<(u32, &str), std::ops::Range<usize>> = HashMap::new();
        let mut starts: HashMap<&str, Vec<u32>> = HashMap::new();
        for unit in located.located() {
            if unit.role() == Role::Surface {
                surface.insert((unit.slot(), unit.unit()), unit.span());
                starts.entry(unit.unit()).or_default().push(unit.slot());
            }
        }
        let first_phrase = u32::try_from(self.weights.len()).unwrap_or(u32::MAX);
        for ((units, weight), part) in self.phrases.iter().zip(first_phrase..) {
            let Some((_, head)) = units.first() else {
                continue;
            };
            for &slot in starts.get(head.as_str()).into_iter().flatten() {
                let spans: Option<Vec<&std::ops::Range<usize>>> = units
                    .iter()
                    .map(|(offset, unit)| {
                        surface.get(&(slot.saturating_add(*offset), unit.as_str()))
                    })
                    .collect();
                let Some(spans) = spans else {
                    continue;
                };
                let start = spans.iter().map(|span| span.start).min().unwrap_or(0);
                let end = spans.iter().map(|span| span.end).max().unwrap_or(0);
                marks.push(Mark::new(start..end, part, *weight));
            }
        }
        marks
    }
}

/// A unit's weight from the documents of `docs` that hold it (`df`): about `log2(docs / df)`,
/// at least 1, so a rare term outweighs a common one and every term counts.
pub(crate) fn idf_weight(docs: u64, df: u64) -> u32 {
    let ratio = docs
        .saturating_add(1)
        .saturating_mul(16)
        .checked_div(df.saturating_add(1))
        .unwrap_or(1);
    ratio.checked_ilog2().unwrap_or(0).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyzer::{ANALYZER_MULTILINGUAL, Pipeline};
    use concorde_highlight::{Length, highlights, snippet};

    fn marked(query: &str, text: &str) -> Vec<String> {
        let pipeline = Pipeline::of(ANALYZER_MULTILINGUAL);
        let highlight = Highlight::new(pipeline, query, |_| 1);
        let marks = highlight.marks(&pipeline.locate(text));
        highlights(text, &marks)
            .into_iter()
            .map(|span| {
                text.chars()
                    .skip(span.start as usize)
                    .take((span.end - span.start) as usize)
                    .collect()
            })
            .collect()
    }

    #[test]
    fn terms_mark_every_occurrence() {
        assert_eq!(
            marked("Quick FOX", "The quick brown fox; a QUICK fox."),
            ["quick", "fox", "QUICK", "fox"]
        );
        assert_eq!(
            marked("東京都", "私は東京都と京都に住む"),
            ["東京都", "京都"]
        );
    }

    #[test]
    fn prefix_and_fuzzy_words_mark_what_they_ask_for() {
        assert_eq!(
            marked("data*", "data, a database, a dataset and a date"),
            ["data", "database", "dataset"]
        );
        assert_eq!(
            marked("databse~ graph", "a database, a databse, a graph"),
            ["database", "databse", "graph"]
        );
        // A run asks for its bigrams and for the units starting with its last character.
        assert_eq!(
            marked("東京タ*", "東京タワーと東京駅"),
            ["東京タワ", "東京"]
        );
        // `~` over a CJK run adds nothing to the run itself.
        assert_eq!(marked("東京~", "東京と京都"), ["東京"]);
    }

    #[test]
    fn phrases_mark_only_where_their_words_stand_together() {
        assert_eq!(
            marked("\"quick fox\" brown", "quick brown fox, quick fox, brown"),
            ["brown", "quick fox", "brown"]
        );
        // Quotes around nothing are punctuation.
        assert_eq!(marked("\"\" fox", "a fox"), ["fox"]);
    }

    #[test]
    fn stems_mark_the_word_they_came_from() {
        let pipeline = Pipeline::new(
            ANALYZER_MULTILINGUAL,
            crate::analyzer::Words::stemmed(
                gleaph_graph_kernel::provisioning::init_args::TextLanguage::English,
            ),
        );
        let text = "She runs; they were running.";
        let highlight = Highlight::new(pipeline, "run", |_| 1);
        let marks = highlight.marks(&pipeline.locate(text));
        let snippet = snippet(text, &marks, Length::DEFAULT);
        assert_eq!(snippet.highlights(), [4..8, 20..27]);
    }

    #[test]
    fn rare_terms_weigh_more() {
        assert!(idf_weight(1_000, 1) > idf_weight(1_000, 500));
        assert_eq!(idf_weight(10, 10), 4);
        assert_eq!(idf_weight(0, 0), 4);
        assert!(idf_weight(1, 1_000_000) >= 1);
    }
}
