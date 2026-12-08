//! Production text analyzer (the ADR 0077 default pipeline).
//!
//! Pipeline: UAX #29 word boundaries over the raw text, then per segment NFKC
//! normalization followed by Unicode lowercasing and the variation-selector strip
//! (the shared [`morph_dict::normalize`] pre-pass), then the kana counter-variant
//! fold (ヶ/ヵ → ケ) applied per segment BEFORE the CJK run accumulates — so the run
//! bigrams form over folded chars and non-CJK tokens emit folded (an emitted-unit
//! fold; the mecab analyzer folds its emitted lemmas instead, and the fold NEVER
//! applies to pre-mecab input) — then CJK-run expansion: contiguous
//! CJK characters (Hiragana, Katakana, CJK Unified Ideographs) become overlapping
//! bigrams while a lone CJK character stays a unigram; every other word passes through
//! whole. Segments consisting purely of separators/symbols are dropped, which also makes
//! NFKC expansions of symbols (e.g. ㍿ → 株式会社) indexable. Output units are a
//! deterministic function of the input, and analysis is idempotent:
//! `analyze(&units.join(" ")) == analyze(analyze_input)` holds for every fixture.
//!
//! This module supersedes the `PoC` corpus fixture helpers
//! (`ic_stable_text_postings::corpus::{is_cjk_token, expand_bigrams}`) for production:
//! those exist only to synthesize benchmark corpora and must not be reused here. The
//! pipeline identity is recorded as its analyzer id in the index meta cell so index
//! definitions can pin the exact analyzer that produced their postings.

pub use crate::analyzer_multilingual::Words;
use gleaph_graph_kernel::provisioning::init_args::{TextLanguage, TextPositions, TextStopWords};
use serde::{Deserialize, Serialize};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

/// Registered identity of the script-dispatched multilingual composite (plan 0332,
/// branded `koine`). DDL identifier: `multilingual`. The DEFAULT for any absent
/// `ANALYZER` clause and the canonical install default. Carries the dictionary
/// machinery (the same MPD container as id 2) AND the per-script layers (words whole in
/// every script, bigrams for CJK, Hangul and Thai-like scripts, stems for an index language).
pub const ANALYZER_MULTILINGUAL: u32 = 0;
/// Registered identity of the unicode-bigram pipeline (segmentation + NFKC + lowercase +
/// CJK bigrams). Registered identities are creation-fixed per index (plan 0331); ids stay
/// internal — DDL names resolve at admission.
pub const ANALYZER_UNICODE_BIGRAM: u32 = 1;
/// Registered identity of the MeCab-format ipadic lemma pipeline (plan 0330 decision B,
/// plan 0333 proof, plan 0334 landing). Requires the stable-resident MeCab-format
/// dictionary container to be finalized before any analyze-touching operation.
pub const ANALYZER_MECAB: u32 = 2;
/// Registered identity of the MeCab-format Korean lemma pipeline (plan 0341): the same
/// `analyzer_mecab` engine over the mecab-ko-dic container under the Korean
/// `DictionaryProfile` (lemma column 3, PREFIX drop set). DDL identifier: `korean`.
/// Requires the ko-dic container finalized, exactly like id 2 requires ipadic.
pub const ANALYZER_KOREAN: u32 = 3;

/// The bit of a segment analyzer's version that says the index drops its language's stop
/// words; the bits below it hold the language.
const STOP_WORDS_DROPPED: u32 = 1 << 16;

/// True for every analyzer id this canister registers. Open, backfill and DDL admission
/// share this predicate instead of spelling the id list at each gate.
#[must_use]
pub const fn is_registered(id: u32) -> bool {
    matches!(
        id,
        ANALYZER_MULTILINGUAL | ANALYZER_UNICODE_BIGRAM | ANALYZER_MECAB | ANALYZER_KOREAN
    )
}

/// The analysis an index pins at creation: the analyzer and, for the composite, what it does
/// with words (the language whose stems it adds, whether it drops that language's stop
/// words). Every analysis of a document or a query goes through it, so the two always agree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pipeline {
    id: u32,
    words: Words,
}

impl Pipeline {
    /// Analyzer `id` treating words as `words` says (only the composite does; the others
    /// ignore it, and admission refuses a language for them).
    #[must_use]
    pub const fn new(id: u32, words: Words) -> Self {
        Self { id, words }
    }

    /// Analyzer `id` with words as written.
    #[must_use]
    pub const fn of(id: u32) -> Self {
        Self::new(id, Words::plain())
    }

    /// The analyzer id.
    #[must_use]
    pub const fn id(self) -> u32 {
        self.id
    }

    /// The analyzer as segments record it: the id, and as its version the language (its slot
    /// in [`TextLanguage::NAMED`] plus one, 0 for none) with bit 16 set when its stop words
    /// are dropped, so segments analyzed differently never mix.
    #[must_use]
    pub fn segment_analyzer(self) -> concorde_segment::Analyzer {
        let language = TextLanguage::NAMED
            .iter()
            .position(|named| *named == self.words.language())
            .map_or(0, |slot| {
                u32::try_from(slot).unwrap_or(u32::MAX).saturating_add(1)
            });
        let stop_words = match self.words.stop_words() {
            TextStopWords::Kept => 0,
            TextStopWords::Dropped => STOP_WORDS_DROPPED,
        };
        concorde_segment::Analyzer::new(self.id, language | stop_words)
    }

    /// [`Self::analyze_positioned`] with each unit's bytes in `text`: what a highlighter marks.
    /// The units, slots and roles are the ones indexing produces.
    #[must_use]
    pub fn locate(self, text: &str) -> Positioned<Located> {
        match self.id {
            ANALYZER_MULTILINGUAL => crate::analyzer_multilingual::locate(text, self.words),
            ANALYZER_UNICODE_BIGRAM => {
                let mut out = Positioned::locating();
                analyze_into(text, &mut out);
                out.place_from(0, Placing::SlotEach);
                out
            }
            ANALYZER_MECAB | ANALYZER_KOREAN => crate::analyzer_mecab::locate(text),
            other => unreachable!(
                "unregistered analyzer id {other} passed open validation — broken invariant"
            ),
        }
    }

    /// Dispatches one analysis by pinned pipeline id (plan 0331, plan 0332 widening). Ids
    /// are open-validated at the open/admission boundaries, so an unknown id reaching here
    /// is a broken invariant: fail closed loudly instead of silently misanalyzing.
    #[must_use]
    pub fn analyze(self, text: &str) -> Vec<String> {
        match self.id {
            ANALYZER_MULTILINGUAL => crate::analyzer_multilingual::analyze(text, self.words),
            ANALYZER_UNICODE_BIGRAM => analyze(text),
            ANALYZER_MECAB | ANALYZER_KOREAN => crate::analyzer_mecab::analyze(text),
            other => unreachable!(
                "unregistered analyzer id {other} passed open validation — broken invariant"
            ),
        }
    }

    /// How common `unit`, of a query, may be before a search leaves it out, when it says
    /// little beside the other units this analysis emits over the same text: the composite's
    /// Chinese units (`analyzer_multilingual::weakness`). `None` always counts.
    #[must_use]
    pub fn weakness(self, unit: &str) -> Option<concorde_segment::Share> {
        if self.id == ANALYZER_MULTILINGUAL {
            crate::analyzer_multilingual::weakness(unit)
        } else {
            None
        }
    }

    /// The units of `text`, a query, that stand for its stop words alone: the composite's,
    /// when the index keeps the stop words of its language
    /// (`analyzer_multilingual::stop_units`). A search leaves them out unless nothing else
    /// remains.
    #[must_use]
    pub fn stop_units(self, text: &str) -> std::collections::BTreeSet<String> {
        if self.id == ANALYZER_MULTILINGUAL {
            crate::analyzer_multilingual::stop_units(text, self.words)
        } else {
            std::collections::BTreeSet::new()
        }
    }

    /// [`Self::analyze`] with each unit's position and role: what a positional index stores
    /// and what a phrase query matches.
    #[must_use]
    pub fn analyze_positioned(self, text: &str, kept: TextPositions) -> Positioned {
        match self.id {
            ANALYZER_MULTILINGUAL => {
                crate::analyzer_multilingual::analyze_positioned(text, self.words, kept)
            }
            // These pipelines emit one unit per slot, in order.
            ANALYZER_UNICODE_BIGRAM | ANALYZER_MECAB | ANALYZER_KOREAN => {
                Positioned::consecutive(self.analyze(text), kept)
            }
            other => unreachable!(
                "unregistered analyzer id {other} passed open validation — broken invariant"
            ),
        }
    }
}

/// What a unit is to its text, for phrase queries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// The text as written (a word, a CJK bigram, a lemma of a dictionary-segmented run):
    /// a phrase matches on these.
    Surface,
    /// Another form at a surface unit's position (a stem, a CJK run's lemma beside its
    /// bigrams), for recall only: the dictionary may segment a run differently in a query
    /// and in a document, so a phrase never requires one.
    Expansion,
}

/// How the units a layer just emitted stand: the layout of one run's slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Placing {
    /// One slot: the first unit is the surface, the rest expand it (word + stem).
    OneSlot,
    /// A slot each, every unit a surface (dictionary-segmented words).
    SlotEach,
    /// A CJK run: its first `lemmas` units expand the run at its first slot, the bigrams
    /// after them take a slot each.
    Cjk { lemmas: usize },
    /// A word left out (a dropped stop word): one slot, holding nothing.
    Empty,
}

/// Where analysis records each unit's bytes in the analyzed text: nowhere when indexing
/// ([`Unlocated`]), in a list when a highlighter asks ([`Located`]). A type, so indexing
/// compiles without any of the work.
pub trait Spans: Clone + Default + std::fmt::Debug + PartialEq + Eq {
    /// Whether the spans are kept: layers compute none when they are not.
    const KEPT: bool;

    /// Records the next unit's bytes.
    fn push(&mut self, span: Range<usize>);
}

/// No spans: what indexing and query analysis use.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Unlocated;

impl Spans for Unlocated {
    const KEPT: bool = false;

    fn push(&mut self, _: Range<usize>) {}
}

/// Each unit's bytes, in unit order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Located(Vec<Range<usize>>);

impl Spans for Located {
    const KEPT: bool = true;

    fn push(&mut self, span: Range<usize>) {
        self.0.push(span);
    }
}

/// Analyzed text: the units in order and, when its positions are kept, each one's position
/// (slot) and role; with [`Located`] spans, each one's bytes too. Several units may share a
/// slot; slots never go back.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Positioned<S: Spans = Unlocated> {
    units: Vec<String>,
    /// Whether `places` is kept: placing every unit costs the analysis an index without
    /// positions does not pay.
    kept: TextPositions,
    places: Vec<(u32, Role)>,
    /// The slot the next run starts at.
    next: u32,
    /// Each unit's bytes in the analyzed text, when `S` keeps them.
    spans: S,
}

impl Positioned {
    /// `units` at consecutive slots, every one a surface.
    #[must_use]
    pub fn consecutive(units: Vec<String>, kept: TextPositions) -> Self {
        let mut positioned = Self {
            units,
            ..Self::new(kept)
        };
        positioned.place_from(0, Placing::SlotEach);
        positioned
    }

    /// The units as the pending log carries them: with their positions when kept.
    #[must_use]
    pub fn stored(self) -> Analyzed {
        Analyzed {
            units: self.units,
            positions: self.places.iter().map(|(position, _)| *position).collect(),
            span: self.next,
        }
    }
}

impl Positioned<Located> {
    /// No units yet, each coming one placed and located: what a highlighter reads.
    #[must_use]
    pub(crate) fn locating() -> Self {
        Self::new(TextPositions::Kept)
    }

    /// Moves every span through `map` (from the analyzed text to its source).
    pub(crate) fn map_spans(&mut self, map: impl Fn(Range<usize>) -> Range<usize>) {
        for span in &mut self.spans.0 {
            *span = map(span.clone());
        }
    }

    /// Each unit with its slot, role and source bytes.
    pub fn located(&self) -> impl Iterator<Item = LocatedUnit<'_>> {
        self.units.iter().zip(&self.places).zip(&self.spans.0).map(
            |((unit, (slot, role)), span)| LocatedUnit {
                unit,
                slot: *slot,
                role: *role,
                span: span.clone(),
            },
        )
    }
}

impl<S: Spans> Positioned<S> {
    /// No units yet, placing the coming ones when `kept` says so.
    #[must_use]
    pub fn new(kept: TextPositions) -> Self {
        Self {
            kept,
            ..Self::default()
        }
    }

    /// Records where the next unit without a span came from: layers call it once per unit
    /// they emit, in order, when `S` keeps spans.
    pub(crate) fn locate(&mut self, span: Range<usize>) {
        self.spans.push(span);
    }

    /// Where a layer emits its units; [`Self::place_from`] places them after.
    pub(crate) fn units_mut(&mut self) -> &mut Vec<String> {
        &mut self.units
    }

    /// Places the units emitted since the first `from` as `placing` says, from the next
    /// free slot on.
    pub(crate) fn place_from(&mut self, from: usize, placing: Placing) {
        let emitted = self.units.len().saturating_sub(from);
        if self.kept == TextPositions::Omitted {
            return;
        }
        let at = self.next;
        let slot = |offset: usize| at.saturating_add(u32::try_from(offset).unwrap_or(u32::MAX));
        if placing == Placing::Empty {
            self.next = slot(1);
            return;
        }
        if emitted == 0 {
            return;
        }
        let used = match placing {
            Placing::OneSlot => {
                self.places.push((at, Role::Surface));
                self.places
                    .extend((1..emitted).map(|_| (at, Role::Expansion)));
                1
            }
            Placing::SlotEach => {
                self.places
                    .extend((0..emitted).map(|n| (slot(n), Role::Surface)));
                emitted
            }
            Placing::Cjk { lemmas } => {
                let lemmas = lemmas.min(emitted);
                let bigrams = emitted - lemmas;
                self.places
                    .extend((0..lemmas).map(|_| (at, Role::Expansion)));
                self.places
                    .extend((0..bigrams).map(|n| (slot(n), Role::Surface)));
                bigrams.max(1)
            }
            Placing::Empty => 1,
        };
        self.next = slot(used);
    }

    /// The units, in order.
    #[must_use]
    pub fn units(&self) -> &[String] {
        &self.units
    }

    /// The units, without their places.
    #[must_use]
    pub fn into_units(self) -> Vec<String> {
        self.units
    }

    /// The surface units and their positions: what a phrase query must find. Empty unless
    /// positions are kept.
    pub fn surface(&self) -> impl Iterator<Item = (u32, &str)> {
        self.units
            .iter()
            .zip(&self.places)
            .filter(|(_, (_, role))| *role == Role::Surface)
            .map(|(unit, (position, _))| (*position, unit.as_str()))
    }
}

/// One unit of a located analysis ([`Pipeline::locate`]): the unit, its slot and role, and the
/// bytes of the source text it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocatedUnit<'a> {
    unit: &'a str,
    slot: u32,
    role: Role,
    span: Range<usize>,
}

impl<'a> LocatedUnit<'a> {
    /// The unit, as the index holds it.
    #[must_use]
    pub const fn unit(&self) -> &'a str {
        self.unit
    }

    /// Its slot.
    #[must_use]
    pub const fn slot(&self) -> u32 {
        self.slot
    }

    /// Its role.
    #[must_use]
    pub const fn role(&self) -> Role {
        self.role
    }

    /// The bytes of the source text it came from.
    #[must_use]
    pub fn span(&self) -> Range<usize> {
        self.span.clone()
    }
}

/// A document's units as the pending log carries them to a seal: the units in order and,
/// for an index that keeps positions, each one's position (empty otherwise).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Analyzed {
    units: Vec<String>,
    positions: Vec<u32>,
    /// Slots the text took, trailing empty ones (dropped stop words) included: where the
    /// positions of a following part start. 0 when the index keeps no positions.
    span: u32,
}

impl Analyzed {
    /// Units at no positions: for an index that keeps none.
    #[must_use]
    pub fn without_positions(units: Vec<String>) -> Self {
        Self {
            units,
            positions: Vec::new(),
            span: 0,
        }
    }

    /// The units, in order.
    #[must_use]
    pub fn units(&self) -> &[String] {
        &self.units
    }

    /// Appends the units of the text that follows this one (the next part of a document),
    /// its positions continuing after this text's slots, as if the two had been analyzed as
    /// one text cut between two slots.
    pub fn append(&mut self, next: Self) {
        let start = self.span;
        self.units.extend(next.units);
        self.positions
            .extend(next.positions.into_iter().map(|p| p.saturating_add(start)));
        self.span = start.saturating_add(next.span);
    }

    /// Each unit with its position, or `None` when the index keeps no positions.
    #[must_use]
    pub fn positioned(&self) -> Option<impl Iterator<Item = (u32, &String)>> {
        (self.positions.len() == self.units.len() && !self.positions.is_empty())
            .then(|| self.positions.iter().copied().zip(&self.units))
    }
}

/// True for ids that carry the stable-resident MPD dictionary container. Drives the
/// dictionary upload / backfill-hold / open-rebind gates. SINGLE SOURCE OF TRUTH is the
/// shared kernel definition (plan 0335: both canisters agree on one predicate; the text
/// canister re-exports it rather than keeping a {0, 2} copy).
pub use gleaph_graph_kernel::provisioning::dictionary::dict_required;

/// True for characters eligible for CJK-run bigram expansion: Hiragana
/// U+3041..=U+3096, Katakana U+30A1..=U+30FF, and CJK Unified Ideographs
/// U+4E00..=U+9FFF — the same classes the `PoC` corpus fixtures model.
fn is_cjk_char(c: char) -> bool {
    matches!(
        c,
        '\u{3041}'..='\u{3096}' | '\u{30A1}'..='\u{30FF}' | '\u{4E00}'..='\u{9FFF}'
    )
}

/// True for characters kept inside a word token: alphanumeric characters plus the
/// connecting underscore (UAX #29 `ExtendNumLet`).
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Tokenizes `text` into indexable units. Order follows input order and duplicates are
/// preserved; callers count occurrences to derive term frequencies.
#[must_use]
pub fn analyze(text: &str) -> Vec<String> {
    let mut out: Positioned = Positioned::new(TextPositions::Omitted);
    analyze_into(text, &mut out);
    out.into_units()
}

/// [`analyze`] into `out`, locating each unit in `text` when `out` is locating.
fn analyze_into<S: Spans>(text: &str, out: &mut Positioned<S>) {
    // Contiguous CJK characters awaiting bigram expansion. UAX #29 splits Han/Kana runs
    // per character, so the run accumulates across adjacent segments; a gap (any
    // intervening separator bytes) ends it via the adjacency check below.
    let mut run = Pending::default();
    // Current non-CJK word; never crosses a word-boundary segment.
    let mut token = Pending::default();
    let mut prev_segment_end: Option<usize> = None;
    for (start, segment) in text.split_word_bound_indices() {
        // Shared pre-pass (plan 0339 SSOT). NFKC must see the whole segment: canonical
        // composition crosses characters (e.g. halfwidth ﾊ + ﾟ → パ, ㍿ → 株式会社).
        // Lowercasing after NFKC matches the documented pipeline order; the
        // variation-selector strip then removes IVS/FVS sequences that survive NFKC.
        // The kana counter-variant fold runs per segment BEFORE the CJK run
        // accumulates, so the run bigrams form over folded chars and non-CJK tokens
        // emit folded (emitted-unit fold — never applied to pre-mecab input).
        // An ASCII segment without a word character (a space, punctuation) normalizes to one
        // without any either: skip it before the pre-pass allocates.
        if segment.is_ascii()
            && !segment
                .bytes()
                .any(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            continue;
        }
        // Only a highlighter pays for the map back to the segment.
        let located = S::KEPT.then(|| morph_dict::normalize::prepass_located(segment));
        let mut normalized = located.as_ref().map_or_else(
            || morph_dict::normalize::prepass(segment),
            |located| located.text().to_owned(),
        );
        // The fold swaps one three-byte character for another: offsets stay put.
        morph_dict::normalize::fold_unit(&mut normalized);
        if !normalized.chars().any(is_word_char) {
            continue; // pure separator/symbol segment; the gap breaks CJK adjacency
        }
        if prev_segment_end != Some(start) {
            run.flush_run(out);
        }
        for (at, c) in normalized.char_indices() {
            let span = if S::KEPT {
                located.as_ref().map(|located| {
                    let span = located.source_span(at..at.saturating_add(c.len_utf8()));
                    start.saturating_add(span.start)..start.saturating_add(span.end)
                })
            } else {
                None
            };
            if is_cjk_char(c) {
                token.flush_token(out);
                run.push(c, span);
            } else {
                run.flush_run(out);
                token.push(c, span);
            }
        }
        token.flush_token(out);
        prev_segment_end = Some(start.saturating_add(segment.len()));
    }
    run.flush_run(out);
}

/// Characters awaiting emission (a word or a CJK run) and, when locating, each one's bytes in
/// the source.
#[derive(Default)]
struct Pending {
    text: String,
    spans: Vec<Range<usize>>,
}

impl Pending {
    fn push(&mut self, c: char, span: Option<Range<usize>>) {
        self.text.push(c);
        if let Some(span) = span {
            self.spans.push(span);
        }
    }

    /// Emits the assembled non-CJK word and clears it.
    fn flush_token<S: Spans>(&mut self, out: &mut Positioned<S>) {
        if self.text.is_empty() {
            return;
        }
        out.units_mut().push(std::mem::take(&mut self.text));
        if let (Some(first), Some(last)) = (self.spans.first(), self.spans.last()) {
            out.locate(first.start..last.end);
        }
        self.spans.clear();
    }

    /// Expands an accumulated contiguous CJK run: overlapping character bigrams, with a lone
    /// character staying a unigram, then clears it.
    fn flush_run<S: Spans>(&mut self, out: &mut Positioned<S>) {
        if self.text.is_empty() {
            return;
        }
        let chars: Vec<char> = self.text.chars().collect();
        match chars.as_slice() {
            [c] => out.units_mut().push(c.to_string()),
            _ => out
                .units_mut()
                .extend(chars.windows(2).map(|pair| pair.iter().collect())),
        }
        locate_pieces(out, &self.spans);
        self.text.clear();
        self.spans.clear();
    }
}

/// Locates the bigrams of pieces at `spans` (a lone piece being its own unit), as the layers
/// emit them. Nothing when `spans` is empty (not locating).
pub(crate) fn locate_pieces<S: Spans>(out: &mut Positioned<S>, spans: &[Range<usize>]) {
    match spans {
        [] => {}
        [only] => out.locate(only.clone()),
        _ => {
            for pair in spans.windows(2) {
                if let [first, second] = pair {
                    out.locate(first.start..second.end);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units(text: &str) -> Vec<String> {
        analyze(text)
    }

    #[test]
    fn ascii_words_are_lowercased_and_split_on_punctuation() {
        assert_eq!(units("Hello, World!"), vec!["hello", "world"]);
        assert_eq!(units("FULLTEXT v2"), vec!["fulltext", "v2"]);
    }

    #[test]
    fn nfkc_folds_compatibility_forms_to_ascii() {
        assert_eq!(units("Ｈｅｌｌｏ Ｗｏｒｌｄ"), vec!["hello", "world"]);
        assert_eq!(units("ﬁn"), vec!["fin"]);
    }

    #[test]
    fn cjk_runs_expand_to_overlapping_bigrams() {
        assert_eq!(units("東京都"), vec!["東京", "京都"]);
        assert_eq!(units("あいうえお"), vec!["あい", "いう", "うえ", "えお"]);
    }

    #[test]
    fn lone_cjk_characters_stay_unigrams() {
        assert_eq!(units("京"), vec!["京"]);
        assert_eq!(units("都 京都"), vec!["都", "京都"]);
    }

    #[test]
    fn mixed_script_document_fixture() {
        // Halfwidth katakana ﾊﾟﾈﾙ needs whole-word NFKC (composition crosses chars:
        // ﾊ + ﾟ → パ) before the Katakana run bigrams; the Han run spans three UAX #29
        // segments but stays one contiguous run.
        assert_eq!(
            units("GQL 東京都 FULLTEXT ﾊﾟﾈﾙ v2"),
            vec!["gql", "東京", "京都", "fulltext", "パネ", "ネル", "v2"]
        );
    }

    #[test]
    fn nfkc_expansion_of_one_symbol_becomes_a_cjk_run() {
        // ㍿ normalizes to four Han characters, which then bigram like any other run.
        assert_eq!(units("㍿"), vec!["株式", "式会", "会社"]);
    }

    #[test]
    fn re_analysis_is_idempotent() {
        let fixtures = [
            "",
            "Hello, World!",
            "東京都",
            "GQL 東京都 FULLTEXT ﾊﾟﾈﾙ v2",
            "Ｈｅｌｌｏ ①② 東 京都 visit",
            "red RED Red",
            "x3y 漢字a b漢字",
            // Plan 0339: folded/VS-stripped fixtures must re-analyze to themselves
            // (the fold target ケ and the stripped base form are both stable units).
            "3ヶ月",
            "１６ヵ所",
            "葛\u{E0100}飾区",
        ];
        for fixture in fixtures {
            let first = units(fixture);
            let second = units(&first.join(" "));
            assert_eq!(
                second, first,
                "re-analysis of {fixture:?} must be idempotent"
            );
        }
    }

    #[test]
    fn located_bigram_analysis_matches_indexing_and_points_at_its_source() {
        let text = "GQL 東京都 FULLTEXT ﾊﾟﾈﾙ v2 ㍿ x3y 漢字a";
        let located = Pipeline::of(ANALYZER_UNICODE_BIGRAM).locate(text);
        assert_eq!(located.units(), units(text));
        let sources: Vec<&str> = located
            .located()
            .map(|unit| text.get(unit.span()).unwrap())
            .collect();
        assert_eq!(
            sources,
            [
                "GQL",
                "東京",
                "京都",
                "FULLTEXT",
                "ﾊﾟﾈ",
                "ﾈﾙ",
                "v2",
                "㍿",
                "㍿",
                "㍿",
                "x3y",
                "漢字",
                "a"
            ]
        );
        let slots: Vec<u32> = located.located().map(|unit| unit.slot()).collect();
        assert_eq!(slots, (0..13).collect::<Vec<_>>());
    }

    #[test]
    fn symbol_only_and_empty_inputs_yield_no_units() {
        assert!(units("").is_empty());
        assert!(units("!!! ... ??? ---").is_empty());
    }

    #[test]
    fn duplicates_are_preserved_for_tf_counting() {
        assert_eq!(units("red red red"), vec!["red"; 3]);
        assert_eq!(units("東京都 東京都"), vec!["東京", "京都", "東京", "京都"]);
    }

    // -- Plan 0332 regression fixtures: ids 1 and 2 stay byte-unchanged -------------------

    /// The id-1 dispatch is byte-identical to the v1 direct call (contract frozen:
    /// the composite promotion must never change what id 1 emits).
    #[test]
    fn id1_dispatch_matches_v1_pipeline_exactly() {
        let fixtures = [
            "Hello, World!",
            "東京都",
            "GQL 東京都 FULLTEXT ﾊﾟﾈﾙ v2",
            "running 학교에서 数据库",
            "Ｈｅｌｌｏ ①② 東 京都 visit",
        ];
        for fixture in fixtures {
            assert_eq!(
                Pipeline::of(ANALYZER_UNICODE_BIGRAM).analyze(fixture),
                analyze(fixture),
                "id-1 dispatch must equal the v1 pipeline on {fixture:?}"
            );
        }
        // The id-1 units are pure bigram: NO rule layers (no Porter stem, no 조사
        // strip) leak into id 1.
        assert_eq!(
            Pipeline::of(ANALYZER_UNICODE_BIGRAM).analyze("running"),
            vec!["running"],
            "id 1 must NOT stem Latin words"
        );
        assert_eq!(
            Pipeline::of(ANALYZER_UNICODE_BIGRAM).analyze("학교에서"),
            vec!["학교에서"],
            "id 1 must NOT strip 조사"
        );
    }

    /// The id-2 dispatch is byte-identical to the whole-text mecab call (contract
    /// frozen). Requires the dictionary when present (skipped loudly otherwise);
    /// the dispatch wiring itself is checked with the dictionary-free fixtures.
    #[test]
    fn id2_dispatch_is_whole_text_mecab() {
        // Without the dictionary resident, id-2 dispatch panics fail-closed — the
        // same contract as before the composite landed.
        if !crate::analyzer_mecab::dictionary_loaded() {
            // dispatch wiring: id 2 routes to analyzer_mecab::analyze (panics); id 0
            // routes to the composite (Hangul works WITHOUT the dictionary, as syllable
            // bigrams — the distinguishing observable between the two dictionary-carrying ids).
            assert_eq!(
                Pipeline::of(ANALYZER_MULTILINGUAL).analyze("학교에서"),
                vec!["\u{1F}학교", "\u{1F}교에", "\u{1F}에서"],
                "id-0 Hangul works without the dictionary (syllable bigrams)"
            );
            let result =
                std::panic::catch_unwind(|| Pipeline::of(ANALYZER_MECAB).analyze("走った"));
            assert!(
                result.is_err(),
                "id-2 without the dictionary must fail closed"
            );
            // Id 3 shares the same resident: without a finalized dictionary it fails
            // closed identically (whichever container — ipadic or ko-dic — would be
            // resident, the profile is bound at load, not at dispatch).
            let result_ko =
                std::panic::catch_unwind(|| Pipeline::of(ANALYZER_KOREAN).analyze("학교에서"));
            assert!(
                result_ko.is_err(),
                "id-3 without the dictionary must fail closed"
            );
            return;
        }
        assert_eq!(
            Pipeline::of(ANALYZER_MECAB).analyze("走った"),
            crate::analyzer_mecab::analyze("走った"),
            "id-2 dispatch must equal the whole-text mecab call"
        );
    }

    // The dictionary-carrying id set lives in the shared kernel predicate
    // (`gleaph_graph_kernel::provisioning::dictionary::dict_required`), which carries its
    // own boundary tests; no local {0, 2} copy is kept (plan 0335 SSOT switch).

    // -- Plan 0339: variation-selector strip + kana counter-variant fold ----------------------

    /// The kana counter-variant fold applies per segment before the CJK run
    /// accumulates: 3ヶ月 → [3][ケ月], matching ３ケ月 after NFKC+fold composition.
    #[test]
    fn kana_counter_variants_fold_before_bigram_formation() {
        assert_eq!(units("3ヶ月"), vec!["3", "ケ月"]);
        // Fullwidth digit: NFKC folds ３→3, then the same emitted units.
        assert_eq!(units("３ケ月"), vec!["3", "ケ月"]);
        assert_eq!(units("１６ヵ所"), vec!["16", "ケ所"]);
        // The v1 boundary: the hiragana counter か is NOT folded to ケ.
        assert_eq!(units("3か月"), vec!["3", "か月"]);
        // A counter variant inside a longer run folds in place: the bigrams form
        // over the folded chars.
        assert_eq!(units("茅ヶ崎"), vec!["茅ケ", "ケ崎"]);
    }

    /// The IVS strip runs pre-tokenization (per segment): an IVS-bearing CJK run
    /// analyzes byte-identically to its bare-base form.
    #[test]
    fn ivs_strips_before_cjk_run_accumulation() {
        // 葛󠄀 = 葛 (U+845B) + VARIATION SELECTOR-17 (U+E0100) — the 人名/地名 hazard.
        assert_eq!(units("葛\u{E0100}飾区"), vec!["葛飾", "飾区"]);
        assert_eq!(units("葛\u{E0100}飾区"), units("葛飾区"), "IVS-free parity");
        // A lone base character with a trailing selector stays a unigram.
        assert_eq!(units("葛\u{E0100}"), vec!["葛"]);
        // Selector-only segments are dropped (strip → empty → no word chars).
        assert!(units("\u{FE0F}").is_empty());
        // Mongolian free variation selectors strip in the non-CJK token path
        // (U+1820 is a Mongolian letter → word char, not CJK).
        assert_eq!(units("\u{1820}\u{180B}"), vec!["\u{1820}"]);
    }
}
