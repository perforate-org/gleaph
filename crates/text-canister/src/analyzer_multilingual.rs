//! `ANALYZER_ID=0` pipeline — the script-dispatched multilingual composite (plan 0332,
//! branded `koine`). DDL identifier: `multilingual`. Ids 1 (`unicode_bigram`) and 2
//! (`mecab`) are kept non-default; id 0 carries the dictionary and the script layers.
//!
//! ## Pipeline
//!
//! 1. Shared pre-pass: whole-text NFKC + Unicode lowercase + variation-selector strip
//!    (the shared [`morph_dict::normalize`] module — the same pre-pass the id-2 mecab
//!    analyzer runs; the strip is safe pre-tokenization because no ipadic surface
//!    contains a variation selector);
//! 2. UAX #29 segmentation (per-word boundaries, the v1 contract);
//! 3. Per-segment script-run classification (deterministic codepoint-range dispatch,
//!    NO statistical language detection — the determinism contract);
//! 4. Per-run layer dispatch:
//!    - Every CJK run (Han + Hiragana + Katakana, the v1 CJK classes) emits its
//!      character bigrams (a lone character stays a unigram) behind [`BIGRAM_FIELD`],
//!      so they are terms of their own, as if they lived in a second field whose
//!      scores add: a bigram never adds to the frequency of a lemma it happens to spell.
//!    - A CJK run that contains kana is Japanese: with the Japanese dictionary resident
//!      it ALSO goes whole to the mecab layer over the `morph-dict` engine with the
//!      Japanese `DictionaryProfile` (the 0334 module), which emits its lemmas. The
//!      bigrams find what the dictionary segments differently in a query and in a
//!      document (an unknown compound, a name split another way); measured on
//!      MIRACL-ja and MLDR-ja, lemmas plus bigrams beat either alone.
//!    - A run of ideographs alone is Chinese (or kanji, which the bigrams serve as well):
//!      with the Chinese dictionary resident it ALSO goes whole to the mecab layer, which
//!      emits its words, the bigrams following as for Japanese. On MLDR-zh, words plus
//!      bigrams beat the bigrams (nDCG@10 0.722 → 0.737) while the words alone lose
//!      (0.681). A query leaves out the units of such runs that are common ([`weakness`]):
//!      the words and bigrams cover the characters twice, and without that the queries ran
//!      at half the speed of the bigrams'.
//!    - A Hangul run goes to the mecab layer when the Korean dictionary is resident and
//!      emits its lemmas alone (the stem of an inflected word, particles and endings
//!      dropped); otherwise it emits its syllable bigrams behind [`BIGRAM_FIELD`], as
//!      Lucene's `CJKAnalyzer` does (measured on MIRACL-ko and MLDR-ko: as good as or
//!      better than stripping particles and endings by rule, and better than whole words).
//!      The dictionary beats the bigrams (nDCG@10 MIRACL-ko 0.51 → 0.59, MLDR-ko 0.59 →
//!      0.62) with a third fewer postings; bigrams beside the lemmas, as the Japanese layer
//!      has them, gain less on long documents (+0.01) than they lose on short ones (−0.04)
//!      at twice the postings and four to six times the query latency, so the Korean layer
//!      has none.
//!    - A Thai run goes to the mecab layer when the Thai dictionary is resident and emits its
//!      words, a slot each; otherwise it emits its grapheme-cluster bigrams behind
//!      [`BIGRAM_FIELD`]. The dictionary beats the bigrams (nDCG@10 MIRACL-th 0.557 → 0.562,
//!      MLDR-th 0.317 → 0.379) with a smaller index and faster queries; bigrams beside the
//!      words gain on short documents (+0.02) but undo the gain on long ones, so the Thai
//!      layer has none.
//!    - A run of Lao, Khmer or Myanmar, scripts written without spaces between words,
//!      emits its grapheme-cluster bigrams behind [`BIGRAM_FIELD`]: UAX #29 leaves their
//!      words to a dictionary and would give a word per character.
//!    - Every other word, in any script (Latin, Cyrillic, Arabic, Devanagari, ...) and
//!      numbers too, is one unit as written, an English possessive `'s` dropped. With an
//!      index [`TextLanguage`], the word's Snowball stem follows it behind [`STEM_FIELD`],
//!      a term of its own like the bigrams: measured on MIRACL, MLDR and BEIR, the stem
//!      beside the word gains in every language tried, while the stem alone, or a stem
//!      counted as the same term as the word, loses in several. French and Italian first
//!      drop an elided article (`l'homme` → `homme`, `dell'anno` → `anno`), which UAX #29
//!      keeps in the word: on MLDR-fr, MLDR-it and MIRACL-fr that gained 0.011 to 0.024
//!      nDCG@10 over the stem and surface alone (French had lost 0.005 to stemming without
//!      it) and shrank the index by 4 to 6%.
//!      An index that drops stop words ([`TextStopWords::Dropped`]) leaves out the words of
//!      its language's Snowball stop list, surface and stem alike. One that keeps them still
//!      leaves them out of a query unless nothing else remains ([`stop_units`]).
//!
//! ## Positions
//!
//! Each run takes slots in order ([`analyze_positioned`]): a word one slot, its stem
//! sharing it, a dropped stop word one slot holding nothing (so a phrase across it matches any
//! word there, as in Lucene); a dictionary-segmented Hangul run a slot per lemma; a bigram run a slot per
//! bigram, a Japanese run's lemmas sharing the first. A phrase matches on the surface units
//! only (words and bigrams), never on a stem or a CJK lemma: the dictionary may segment a run
//! differently in a query and in a document, while bigrams spell the run the same way in
//! both.
//!
//! Output order follows input order; duplicates are preserved.

use crate::analyzer::{Located, Placing, Positioned, Spans};
use crate::analyzer_mecab::Input;
use concorde_segment::Share;
use gleaph_graph_kernel::provisioning::dictionary::DictKind;
use gleaph_graph_kernel::provisioning::init_args::{TextLanguage, TextPositions, TextStopWords};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

/// The prefix of every bigram unit: a control character no other unit contains
/// (the pre-pass keeps it, but no layer emits it and the mecab layer drops it as a
/// symbol), so a bigram and a lemma with the same characters stay different terms.
pub const BIGRAM_FIELD: char = '\u{1F}';

/// The prefix of every stem unit, for the same reason: a stem that happens to spell a word
/// stays a different term from the word.
pub const STEM_FIELD: char = '\u{1E}';

// -- Script-run classification -------------------------------------------------------------

/// True for characters eligible for CJK-run bigram expansion (the v1 classes):
/// Hiragana U+3041..=U+3096, Katakana U+30A1..=U+30FF, and CJK Unified Ideographs
/// U+4E00..=U+9FFF.
fn is_cjk_char(c: char) -> bool {
    matches!(
        c,
        '\u{3041}'..='\u{3096}' | '\u{30A1}'..='\u{30FF}' | '\u{4E00}'..='\u{9FFF}'
    )
}

/// Whether `c` is a CJK Unified Ideograph (U+4E00..=U+9FFF), what the Chinese dictionary's
/// words are written in.
const fn is_ideograph(c: char) -> bool {
    matches!(c, '\u{4E00}'..='\u{9FFF}')
}

/// True for Hangul ranges (Syllables + Jamo + Compatibility Jamo).
fn is_hangul(c: char) -> bool {
    matches!(
        c,
        '\u{AC00}'..='\u{D7A3}' | '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}'
    )
}

/// True for the Thai block.
fn is_thai(c: char) -> bool {
    matches!(c, '\u{0E00}'..='\u{0E7F}')
}

/// True for Lao, Myanmar and Khmer: scripts written without spaces between words, like
/// Thai, for which Gleaph has no dictionary.
fn is_unspaced(c: char) -> bool {
    matches!(
        c,
        '\u{0E80}'..='\u{0EFF}' | '\u{1000}'..='\u{109F}' | '\u{1780}'..='\u{17FF}'
    )
}

/// True for characters that make a UAX #29 segment a word rather than a separator.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// True for a unit that is a word of a script written with spaces between words, whole:
/// neither a bigram nor a stem, and no character of a run the analyzer splits itself. A
/// prefix or a typo applies to such a word as written.
pub(crate) fn is_spaced_word(unit: &str) -> bool {
    !unit.starts_with([BIGRAM_FIELD, STEM_FIELD])
        && unit.chars().all(|c| classify(c) == ScriptClass::Word)
}

/// How common `unit`, of a query, may be before the search leaves it out
/// (`concorde_segment::Word::Weak`): with the Chinese dictionary resident, a run of
/// ideographs is its words and then its bigrams, which cover its characters twice, so each
/// unit written in ideographs alone is weak. A one-ideograph word (的, 是, 在: the longest
/// lists of a query, which keep the top-k floor from rising) counts while at most
/// [`ONE_IDEOGRAPH_WORDS`] of the documents hold it, any other unit [`IDEOGRAPH_UNITS`]. A
/// lone ideograph's own unit carries the bigram marker, so only the dictionary emits an
/// unmarked one.
pub(crate) fn weakness(unit: &str) -> Option<Share> {
    let marked = unit.strip_prefix(BIGRAM_FIELD);
    let body = marked.unwrap_or(unit);
    if body.is_empty()
        || !body.chars().all(is_ideograph)
        || crate::analyzer_mecab::loaded_kind() != Some(DictKind::Chinese)
    {
        return None;
    }
    let mut chars = body.chars();
    Some(match (marked, chars.next(), chars.next()) {
        (None, Some(_), None) => ONE_IDEOGRAPH_WORDS,
        _ => IDEOGRAPH_UNITS,
    })
}

/// The units of `text`, a query, that stand for its stop words alone, when the index keeps
/// them ([`TextStopWords::Kept`]) and its language has a stop list: a search leaves them out
/// unless nothing else remains ([`STOP_WORDS`]). A unit another word of the query shares (a
/// stem, or under [`Stem::Prefix`] a stop word's four characters starting a meant word)
/// still counts.
pub(crate) fn stop_units(text: &str, words: Words) -> BTreeSet<String> {
    let Some(list) = words.weak_stop_list() else {
        return BTreeSet::new();
    };
    let analyzed = analyze_positioned(text, words, TextPositions::Kept).stored();
    let mut slots: BTreeMap<u32, Vec<&String>> = BTreeMap::new();
    for (slot, unit) in analyzed.positioned().into_iter().flatten() {
        slots.entry(slot).or_default().push(unit);
    }
    let (mut stopped, mut meant) = (BTreeSet::new(), BTreeSet::new());
    for units in slots.into_values() {
        // A word's slot holds the word and its stem; only the word can be on the list.
        let side = if units
            .iter()
            .any(|unit| list.binary_search(&unit.as_str()).is_ok())
        {
            &mut stopped
        } else {
            &mut meant
        };
        side.extend(units);
    }
    stopped
        .difference(&meant)
        .map(|unit| (*unit).clone())
        .collect()
}

/// How common a query's stop word ([`stop_units`]) may be and still count: not at all, so it
/// counts only when the query is stop words alone (`The Who`). The index keeps them, so such a
/// query still finds its documents, while any other query runs as fast as with the stop words
/// dropped.
pub(crate) const STOP_WORDS: Share = Share::percent(0);

/// How common a one-ideograph Chinese word may be and still count. On MIRACL-zh and MLDR-zh
/// (concorde-eval), leaving these out past a tenth of the documents cost 0.001 and 0.002
/// nDCG@10 and made queries 1.6 and 1.3 times faster; leaving every one out cost up to 0.011.
const ONE_IDEOGRAPH_WORDS: Share = Share::percent(10);

/// How common any other unit of a Chinese run, a longer word or a bigram, may be and still
/// count. Past three tenths, beside [`ONE_IDEOGRAPH_WORDS`], MLDR-zh's queries were 1.2 times
/// faster again for 0.0005 nDCG@10; past a fifth they lost 0.007.
const IDEOGRAPH_UNITS: Share = Share::percent(30);

/// The dispatch unit of the composite: a maximal run of characters of one class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScriptClass {
    /// Han + Hiragana + Katakana, in a run that holds kana → bigrams, plus the mecab
    /// layer's lemmas (the Japanese layer). CJK is one class, so a Japanese word that mixes
    /// kanji and kana (走った, 東京都に) reaches the mecab layer whole.
    Japanese,
    /// A run of CJK Unified Ideographs only → bigrams, plus the Chinese dictionary's words.
    HanOnly,
    /// Hangul → the Korean dictionary, or syllable bigrams.
    Hangul,
    /// Thai → the Thai dictionary, or grapheme bigrams.
    Thai,
    /// Lao, Khmer, Myanmar → grapheme bigrams.
    Unspaced,
    /// Anything else in a word segment → the word whole (and its stem).
    Word,
}

fn classify(c: char) -> ScriptClass {
    if is_cjk_char(c) {
        // `classify_run` tells pure Han from Japanese by inspecting the whole run.
        ScriptClass::Japanese
    } else if is_hangul(c) {
        ScriptClass::Hangul
    } else if is_thai(c) {
        ScriptClass::Thai
    } else if is_unspaced(c) {
        ScriptClass::Unspaced
    } else {
        ScriptClass::Word
    }
}

/// A CJK run's class: `HanOnly` without kana, `Japanese` with.
fn classify_cjk_run(run: &str) -> ScriptClass {
    if run
        .chars()
        .any(|c| matches!(c, '\u{3041}'..='\u{3096}' | '\u{30A1}'..='\u{30FF}'))
    {
        ScriptClass::Japanese
    } else {
        ScriptClass::HanOnly
    }
}

// -- Layers ---------------------------------------------------------------------------------

/// Analyzes a maximal CJK run: when its dictionary is resident (Japanese for a run that
/// holds kana, Chinese for one of ideographs alone), the mecab layer's lemmas over the whole
/// run (one Viterbi call; the dictionary decides word boundaries); then, for every run, its
/// bigrams. Returns how many lemmas it emitted.
fn layer_cjk<S: Spans>(run: &str, base: usize, input: Input, out: &mut Positioned<S>) -> usize {
    let before = out.units().len();
    // Plan 0343: dict-less koine is a supported configuration, so without the Japanese
    // dictionary a Japanese run gets its bigrams alone (deterministic per the bigram
    // contract) instead of failing closed.
    let dictionary = if classify_cjk_run(run) == ScriptClass::Japanese {
        DictKind::Japanese
    } else {
        DictKind::Chinese
    };
    if crate::analyzer_mecab::loaded_kind() == Some(dictionary) {
        layer_dictionary(run, base, input, out);
    }
    let lemmas = out.units().len() - before;
    // The kana counter-variant fold (ヶ/ヵ → ケ) applies to the bigrams like id 1's, so
    // 3ヶ月 and 3ケ月 share them; it never reaches the mecab layer's input (dictionary
    // fidelity, plan 0339).
    let mut folded = run.to_owned();
    morph_dict::normalize::fold_unit(&mut folded);
    let chars: Vec<String> = folded.chars().map(String::from).collect();
    emit_bigrams(
        &chars.iter().map(String::as_str).collect::<Vec<_>>(),
        out.units_mut(),
    );
    if S::KEPT {
        let spans = piece_spans(base, run.char_indices().map(|(at, c)| (at, c.len_utf8())));
        crate::analyzer::locate_pieces(out, &spans);
    }
    lemmas
}

/// The dictionary's units of `run`, located when `out` is locating.
fn layer_dictionary<S: Spans>(run: &str, base: usize, input: Input, out: &mut Positioned<S>) {
    if S::KEPT {
        for (unit, span) in crate::analyzer_mecab::analyze_input_located(run, input) {
            out.units_mut().push(unit);
            out.locate(base.saturating_add(span.start)..base.saturating_add(span.end));
        }
    } else {
        out.units_mut()
            .extend(crate::analyzer_mecab::analyze_input(run, input));
    }
}

/// The bytes of each piece (its offset in the run and its length), the run starting at `base`.
fn piece_spans(base: usize, pieces: impl Iterator<Item = (usize, usize)>) -> Vec<Range<usize>> {
    pieces
        .map(|(at, len)| {
            let start = base.saturating_add(at);
            start..start.saturating_add(len)
        })
        .collect()
}

/// Overlapping bigrams of `pieces` (characters or grapheme clusters), a lone piece staying a
/// unigram, each behind [`BIGRAM_FIELD`].
fn emit_bigrams(pieces: &[&str], out: &mut Vec<String>) {
    match pieces {
        [] => {}
        [only] => out.push(format!("{BIGRAM_FIELD}{only}")),
        _ => out.extend(
            pieces
                .windows(2)
                .map(|pair| format!("{BIGRAM_FIELD}{}", pair.concat())),
        ),
    }
}

/// A Hangul or Thai run: the words of `kind`'s dictionary when it is resident (a slot
/// each), otherwise its grapheme-cluster bigrams (Hangul syllables are one cluster each).
fn layer_dictionary_or_bigrams<S: Spans>(
    kind: DictKind,
    run: &str,
    base: usize,
    input: Input,
    out: &mut Positioned<S>,
) -> Placing {
    if crate::analyzer_mecab::loaded_kind() == Some(kind) {
        layer_dictionary(run, base, input, out);
        return Placing::SlotEach;
    }
    layer_bigrams(run, base, out)
}

/// A run's grapheme-cluster bigrams.
fn layer_bigrams<S: Spans>(run: &str, base: usize, out: &mut Positioned<S>) -> Placing {
    emit_bigrams(&run.graphemes(true).collect::<Vec<_>>(), out.units_mut());
    if S::KEPT {
        let spans = piece_spans(
            base,
            run.grapheme_indices(true).map(|(at, g)| (at, g.len())),
        );
        crate::analyzer::locate_pieces(out, &spans);
    }
    Placing::Cjk { lemmas: 0 }
}

/// What the composite does with a word (not CJK, Hangul or an unspaced script) in the index
/// language: whether it adds the stem, and whether it drops the language's stop words.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Words {
    language: TextLanguage,
    stop_words: TextStopWords,
}

impl Words {
    /// Words as written: no stems, no stop words dropped.
    #[must_use]
    pub const fn plain() -> Self {
        Self::stemmed(TextLanguage::Unspecified)
    }

    /// The stems of `language` beside the words, every word kept.
    #[must_use]
    pub const fn stemmed(language: TextLanguage) -> Self {
        Self {
            language,
            stop_words: TextStopWords::Kept,
        }
    }

    /// The stems of `language`, its stop words dropped as `stop_words` says. `None` for stop
    /// words dropped without a language: no list says which.
    #[must_use]
    pub const fn new(language: TextLanguage, stop_words: TextStopWords) -> Option<Self> {
        match (language, stop_words) {
            (TextLanguage::Unspecified, TextStopWords::Dropped) => None,
            _ => Some(Self {
                language,
                stop_words,
            }),
        }
    }

    /// The language whose stems are added.
    #[must_use]
    pub const fn language(self) -> TextLanguage {
        self.language
    }

    /// Whether the language's stop words are dropped.
    #[must_use]
    pub const fn stop_words(self) -> TextStopWords {
        self.stop_words
    }

    /// The slot of the language in [`TextLanguage::NAMED`].
    fn slot(self) -> Option<usize> {
        TextLanguage::NAMED
            .iter()
            .position(|named| *named == self.language)
    }

    /// Emits `word`, then with a language its stem behind [`STEM_FIELD`]. Returns whether it
    /// emitted anything: a stop word of a dropping index emits nothing.
    fn layer(self, word: &str, out: &mut Vec<String>) -> Emitted {
        let word = self.unelided(word);
        let word = word
            .strip_suffix("'s")
            .or_else(|| word.strip_suffix("\u{2019}s"))
            .filter(|rest| !rest.is_empty())
            .unwrap_or(word);
        if self.is_stop_word(word) {
            return Emitted::Nothing;
        }
        out.push(word.to_owned());
        if let Some(stem) = self.stem(word) {
            out.push(format!("{STEM_FIELD}{stem}"));
        }
        Emitted::Units
    }

    /// `word` without the article its language elides in front of it (`l'homme` → `homme`,
    /// `dell'anno` → `anno`): what follows the first apostrophe (`'` or `’`) when what precedes
    /// it is one of [`elided`]'s words. UAX #29 keeps such a word whole, so without this
    /// `homme` would never find `l'homme`.
    fn unelided(self, word: &str) -> &str {
        word.split_once(['\'', '\u{2019}'])
            .filter(|(article, rest)| !rest.is_empty() && elided(self.language).contains(article))
            .map_or(word, |(_, rest)| rest)
    }

    /// True for a word of the language's stop list when the index drops them.
    fn is_stop_word(self, word: &str) -> bool {
        self.stop_words == TextStopWords::Dropped
            && self
                .stop_list()
                .is_some_and(|list| list.binary_search(&word).is_ok())
    }

    /// The stop list a query leaves out ([`stop_units`]): the language's, when the index keeps
    /// its words.
    fn weak_stop_list(self) -> Option<&'static [&'static str]> {
        match self.stop_words {
            TextStopWords::Kept => self.stop_list().filter(|list| !list.is_empty()),
            TextStopWords::Dropped => None,
        }
    }

    /// The language's Snowball stop list (as NLTK and PostgreSQL ship it), sorted once per
    /// language.
    fn stop_list(self) -> Option<&'static [&'static str]> {
        use std::sync::OnceLock;
        static LISTS: [OnceLock<Vec<&'static str>>; TextLanguage::NAMED.len()] =
            [const { OnceLock::new() }; TextLanguage::NAMED.len()];
        let (_, code) = stemming(self.language)?;
        let list = LISTS.get(self.slot()?)?.get_or_init(|| {
            let mut list = stop_words::lookup(code).unwrap_or_default().to_vec();
            list.sort_unstable();
            list
        });
        Some(list)
    }

    /// `word`'s stem: the language's Snowball stem, or its first characters for a language
    /// Snowball lacks; `None` without a language.
    fn stem(self, word: &str) -> Option<std::borrow::Cow<'_, str>> {
        use snowball_stemmers_rs::Stemmer;
        use std::sync::OnceLock;
        static STEMMERS: [OnceLock<Stemmer>; TextLanguage::NAMED.len()] =
            [const { OnceLock::new() }; TextLanguage::NAMED.len()];
        let (stem, _) = stemming(self.language)?;
        Some(match stem {
            Stem::Snowball(algorithm) => STEMMERS
                .get(self.slot()?)?
                .get_or_init(|| Stemmer::create(algorithm))
                .stem(word),
            Stem::Prefix => std::borrow::Cow::Borrowed(prefix(word)),
            Stem::Hebrew => concorde_stem::hebrew(word),
        })
    }
}

/// How a language stems a word.
#[derive(Clone, Copy)]
enum Stem {
    /// Snowball 3.2's stemmer (`snowball_stemmers_rs`).
    Snowball(snowball_stemmers_rs::Algorithm),
    /// The first [`PREFIX_CHARS`] characters, for a language Snowball lacks: on `WebFAQ` and
    /// MIRACL this beat lemma tables (simplemma) and Lucene's Bulgarian rules, and four beat
    /// five and six in all but Telugu (where five won by 0.001).
    Prefix,
    /// `concorde-stem`'s light Hebrew stemmer: up to three proclitic letters (ו ה ב ל מ ש כ)
    /// and a plural ending off while three letters remain. Snowball has none, and a prefix
    /// keeps the very letters that vary (+0.010 on `WebFAQ`, against +0.054 for this).
    Hebrew,
}

/// The characters a [`Stem::Prefix`] keeps.
const PREFIX_CHARS: usize = 4;

/// `word`'s first [`PREFIX_CHARS`] characters, or all of a shorter word.
fn prefix(word: &str) -> &str {
    word.char_indices()
        .nth(PREFIX_CHARS)
        .and_then(|(end, _)| word.get(..end))
        .unwrap_or(word)
}

/// How `language` stems, and the ISO 639-1 code its stop list goes by. `None` without a
/// language.
const fn stemming(language: TextLanguage) -> Option<(Stem, &'static str)> {
    use snowball_stemmers_rs::Algorithm;
    let (algorithm, code) = match language {
        TextLanguage::Unspecified => return None,
        TextLanguage::Arabic => (Algorithm::Arabic, "ar"),
        TextLanguage::Danish => (Algorithm::Danish, "da"),
        TextLanguage::Dutch => (Algorithm::Dutch, "nl"),
        TextLanguage::English => (Algorithm::English, "en"),
        TextLanguage::Finnish => (Algorithm::Finnish, "fi"),
        TextLanguage::French => (Algorithm::French, "fr"),
        TextLanguage::German => (Algorithm::German, "de"),
        TextLanguage::Greek => (Algorithm::Greek, "el"),
        TextLanguage::Hungarian => (Algorithm::Hungarian, "hu"),
        TextLanguage::Italian => (Algorithm::Italian, "it"),
        TextLanguage::Norwegian => (Algorithm::Norwegian, "no"),
        TextLanguage::Portuguese => (Algorithm::Portuguese, "pt"),
        TextLanguage::Romanian => (Algorithm::Romanian, "ro"),
        TextLanguage::Russian => (Algorithm::Russian, "ru"),
        TextLanguage::Spanish => (Algorithm::Spanish, "es"),
        TextLanguage::Swedish => (Algorithm::Swedish, "sv"),
        TextLanguage::Tamil => (Algorithm::Tamil, "ta"),
        TextLanguage::Turkish => (Algorithm::Turkish, "tr"),
        TextLanguage::Indonesian => (Algorithm::Indonesian, "id"),
        TextLanguage::Polish => (Algorithm::Polish, "pl"),
        TextLanguage::Czech => (Algorithm::Czech, "cs"),
        TextLanguage::Ukrainian => (Algorithm::Ukrainian, "uk"),
        TextLanguage::Serbian => (Algorithm::Serbian, "sr"),
        TextLanguage::Croatian => (Algorithm::Serbian, "hr"),
        TextLanguage::Lithuanian => (Algorithm::Lithuanian, "lt"),
        TextLanguage::Estonian => (Algorithm::Estonian, "et"),
        TextLanguage::Catalan => (Algorithm::Catalan, "ca"),
        TextLanguage::Hindi => (Algorithm::Hindi, "hi"),
        TextLanguage::Persian => (Algorithm::Persian, "fa"),
        TextLanguage::Slovak => return Some((Stem::Prefix, "sk")),
        TextLanguage::Slovenian => return Some((Stem::Prefix, "sl")),
        TextLanguage::Bulgarian => return Some((Stem::Prefix, "bg")),
        TextLanguage::Latvian => return Some((Stem::Prefix, "lv")),
        TextLanguage::Bengali => return Some((Stem::Prefix, "bn")),
        TextLanguage::Telugu => return Some((Stem::Prefix, "te")),
        TextLanguage::Marathi => return Some((Stem::Prefix, "mr")),
        TextLanguage::Georgian => return Some((Stem::Prefix, "ka")),
        TextLanguage::Albanian => return Some((Stem::Prefix, "sq")),
        TextLanguage::Icelandic => return Some((Stem::Prefix, "is")),
        TextLanguage::Kazakh => return Some((Stem::Prefix, "kk")),
        TextLanguage::Azerbaijani => return Some((Stem::Prefix, "az")),
        TextLanguage::Uzbek => return Some((Stem::Prefix, "uz")),
        TextLanguage::Hebrew => return Some((Stem::Hebrew, "he")),
    };
    Some((Stem::Snowball(algorithm), code))
}

/// The articles and other short words `language` elides before a vowel, as Lucene's French and
/// Italian analyzers strip them (its `ElisionFilter` lists); empty for a language without
/// elision. Stripping them is part of the language: measured on MLDR and MIRACL, see the module
/// documentation.
const fn elided(language: TextLanguage) -> &'static [&'static str] {
    match language {
        TextLanguage::French => &[
            "c", "d", "j", "jusqu", "l", "lorsqu", "m", "n", "puisqu", "qu", "quoiqu", "s", "t",
        ],
        TextLanguage::Italian => &[
            "agl", "all", "c", "coll", "d", "dagl", "dall", "degl", "dell", "gl", "l", "m", "negl",
            "nell", "pell", "s", "sugl", "sull", "t", "un", "v",
        ],
        _ => &[],
    }
}

/// Whether [`Words::layer`] emitted units for a word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Emitted {
    /// The word, and its stem with a language.
    Units,
    /// Nothing: a dropped stop word.
    Nothing,
}

// -- Top-level analyzer entry point --------------------------------------------------------

/// The composite analyzer. Walks the pre-passed text under UAX #29 segmentation,
/// accumulates maximal per-class script runs, and dispatches each run to its
/// layer. Output order follows input order; duplicates preserved.
pub fn analyze(text: &str, words: Words) -> Vec<String> {
    analyze_positioned(text, words, TextPositions::Omitted).into_units()
}

/// [`analyze`] with each unit's slot and role (the module's "Positions").
pub fn analyze_positioned(text: &str, words: Words, kept: TextPositions) -> Positioned {
    let pre = morph_dict::normalize::prepass(text);
    let mut out = Positioned::new(kept);
    analyze_prepassed(text, &pre, words, &mut out);
    out
}

/// [`analyze_positioned`] with each unit's bytes in `text`: what a highlighter marks.
pub fn locate(text: &str, words: Words) -> Positioned<Located> {
    let pre = morph_dict::normalize::prepass_located(text);
    let mut out = Positioned::locating();
    analyze_prepassed(text, pre.text(), words, &mut out);
    out.map_spans(|span| pre.source_span(span));
    out
}

/// Analyzes `pre`, the pre-pass of `text`, into `out`; spans are bytes of `pre`.
fn analyze_prepassed<S: Spans>(text: &str, pre: &str, words: Words, out: &mut Positioned<S>) {
    // The runs are cut from pre-passed text; without a variation selector to strip, the
    // dictionary layers need not pre-pass them again (see `Input::Prepassed`).
    let input = if text
        .chars()
        .any(morph_dict::normalize::is_variation_selector)
    {
        Input::Raw
    } else {
        Input::Prepassed
    };
    let mut run = Run::new(input);
    let mut prev_segment_end: Option<usize> = None;
    for (start, segment) in pre.split_word_bound_indices() {
        // A segment without a word character (a space, punctuation, an emoji) ends the run
        // and contributes nothing.
        if !segment.chars().any(is_word_char) {
            run.flush(words, out);
            continue;
        }
        // A gap between segments ends the run: UAX #29 splits CJK and Thai per character,
        // so their runs accumulate across adjacent segments, but never across a gap.
        if prev_segment_end != Some(start) {
            run.flush(words, out);
        }
        for (at, c) in segment.char_indices() {
            run.push(c, start.saturating_add(at), words, out);
        }
        // A word ends with its segment even when the next one is adjacent.
        if run.class == Some(ScriptClass::Word) {
            run.flush(words, out);
        }
        prev_segment_end = Some(start.saturating_add(segment.len()));
    }
    run.flush(words, out);
}

/// The run being accumulated and its class.
struct Run {
    text: String,
    /// Where the run starts in the analyzed text.
    start: usize,
    class: Option<ScriptClass>,
    /// What the dictionary layers receive.
    input: Input,
}

impl Run {
    const fn new(input: Input) -> Self {
        Self {
            text: String::new(),
            start: 0,
            class: None,
            input,
        }
    }

    /// Adds `c`, at `at` in the analyzed text, first flushing a run of another class.
    fn push<S: Spans>(&mut self, c: char, at: usize, words: Words, out: &mut Positioned<S>) {
        let class = classify(c);
        if self.class != Some(class) {
            self.flush(words, out);
            self.class = Some(class);
        }
        if self.text.is_empty() {
            self.start = at;
        }
        self.text.push(c);
    }

    /// Dispatches the run to its layer and starts an empty one.
    fn flush<S: Spans>(&mut self, words: Words, positioned: &mut Positioned<S>) {
        let Some(class) = self.class.take() else {
            return;
        };
        let run = std::mem::take(&mut self.text);
        let base = self.start;
        let from = positioned.units().len();
        let placing = match class {
            ScriptClass::Japanese | ScriptClass::HanOnly => Placing::Cjk {
                lemmas: layer_cjk(&run, base, self.input, positioned),
            },
            ScriptClass::Hangul => {
                layer_dictionary_or_bigrams(DictKind::Korean, &run, base, self.input, positioned)
            }
            ScriptClass::Thai => {
                layer_dictionary_or_bigrams(DictKind::Thai, &run, base, self.input, positioned)
            }
            ScriptClass::Unspaced => layer_bigrams(&run, base, positioned),
            ScriptClass::Word => {
                // Combining marks and joiners alone (no letter or digit) make no word.
                if !run.chars().any(is_word_char) {
                    return;
                }
                let emitted = words.layer(&run, positioned.units_mut());
                // A word and its stem both come from the whole word.
                if S::KEPT {
                    for _ in from..positioned.units().len() {
                        positioned.locate(base..base.saturating_add(run.len()));
                    }
                }
                match emitted {
                    Emitted::Units => Placing::OneSlot,
                    Emitted::Nothing => Placing::Empty,
                }
            }
        };
        positioned.place_from(from, placing);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const NONE: Words = Words::plain();
    const ENGLISH: Words = Words::stemmed(TextLanguage::English);

    /// `Input::Prepassed` holds: every dictionary-bound run cut from pre-passed text without
    /// a variation selector is its own pre-pass. The texts mix characters the pre-pass
    /// composes, reorders, folds or decomposes (conjoining jamo, Thai marks of different
    /// combining classes, sara am, voiced-sound marks, half-width and compatibility forms,
    /// cased letters) with the run classes.
    #[test]
    fn dictionary_runs_of_selector_free_text_are_prepassed() {
        const ALPHABET: &[char] = &[
            '\u{1100}', '\u{1161}', '\u{11A8}', '가', '각', 'ㄱ', 'ㅏ', '한', '\u{0E01}',
            '\u{0E33}', '\u{0E38}', '\u{0E48}', '\u{0E4D}', '\u{0E32}', 'か', '\u{3099}', 'ﾊ', 'ﾟ',
            'ｶ', '\u{F900}', '漢', '①', 'Ａ', 'İ', 'Σ', 'a', ' ', '\u{0301}', '\u{1F}',
        ];
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..20_000 {
            let len = usize::try_from(next() % 12).unwrap_or(0);
            let text: String = (0..len)
                .map(|_| ALPHABET[usize::try_from(next()).unwrap_or(0) % ALPHABET.len()])
                .collect();
            let pre = morph_dict::normalize::prepass(&text);
            let mut run = String::new();
            let mut class = None;
            for c in pre.chars().chain(['\u{0}']) {
                let here = classify(c);
                if Some(here) != class {
                    let dictionary_bound = matches!(
                        class,
                        Some(ScriptClass::Japanese | ScriptClass::Hangul | ScriptClass::Thai)
                    );
                    if dictionary_bound {
                        assert_eq!(morph_dict::normalize::prepass(&run), run, "in {text:?}");
                    }
                    run.clear();
                    class = Some(here);
                }
                run.push(c);
            }
        }
    }

    /// `units` as bigram-field units.
    fn bigrams<const N: usize>(units: [&str; N]) -> Vec<String> {
        units
            .iter()
            .map(|unit| format!("{BIGRAM_FIELD}{unit}"))
            .collect()
    }

    fn words<const N: usize>(units: [&str; N]) -> Vec<String> {
        units.map(str::to_owned).to_vec()
    }

    /// A word and its stem share a slot, each CJK bigram takes its own, and only the words and
    /// bigrams make up the phrase.
    #[test]
    fn positions_give_words_and_bigrams_a_slot_each() {
        let text = "Running dogs 全文検索 x";
        let positioned = analyze_positioned(text, ENGLISH, TextPositions::Kept);
        let [full, middle, search] = bigrams(["全文", "文検", "検索"]).try_into().expect("three");
        let surface: Vec<(u32, String)> = positioned
            .surface()
            .map(|(position, unit)| (position, unit.to_owned()))
            .collect();
        assert_eq!(
            surface,
            [
                (0, "running".to_owned()),
                (1, "dogs".to_owned()),
                (2, full),
                (3, middle),
                (4, search),
                (5, "x".to_owned()),
            ]
        );
        let stored = positioned.stored();
        let all: Vec<(u32, &str)> = stored
            .positioned()
            .expect("kept")
            .map(|(position, unit)| (position, unit.as_str()))
            .collect();
        assert!(all.contains(&(0, "\u{1E}run")) && all.contains(&(1, "\u{1E}dog")));
        let omitted = analyze_positioned(text, ENGLISH, TextPositions::Omitted);
        assert_eq!(omitted.surface().count(), 0);
        assert_eq!(omitted.units(), stored.units());
        assert!(omitted.stored().positioned().is_none());
        assert_eq!(analyze(text, ENGLISH), stored.units());
    }

    /// Loads the `kind` container built from the MeCab-format images under
    /// `pocket-ic-tests/resources/<dir>/` (gitignored; ipadic is fetched by the plan 0334
    /// E2E into `mecrab`, the Thai dictionary built by morph-dict's `just thai` into `thai`);
    /// `None` when they are absent, so the suite stays runnable without them.
    pub(crate) fn with_dictionary_if_present(kind: DictKind, dir: &str) -> Option<()> {
        let dir = std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../pocket-ic-tests/resources"
        ))
        .join(dir);
        let mut images: Vec<(String, Vec<u8>)> = Vec::new();
        for name in ["sys.dic", "unk.dic", "matrix.bin", "char.bin"] {
            images.push((name.to_string(), std::fs::read(dir.join(name)).ok()?));
        }
        let container = morph_dict::container::build(&images).ok()?;
        crate::analyzer_mecab::load_dictionary_bytes_for(kind, &container).ok()
    }

    fn with_ipadic_if_present() -> Option<()> {
        with_dictionary_if_present(DictKind::Japanese, "mecrab")
    }

    /// The source text each located unit came from.
    fn located(text: &str, words: Words) -> Vec<(String, u32, String)> {
        locate(text, words)
            .located()
            .map(|unit| {
                (
                    unit.unit().to_owned(),
                    unit.slot(),
                    text.get(unit.span()).unwrap().to_owned(),
                )
            })
            .collect()
    }

    /// Located analysis gives the units and slots indexing gives, each span on character
    /// boundaries of the source.
    #[test]
    fn located_analysis_matches_indexing() {
        let fixtures = [
            "",
            "Running in 2019: Москва, القاهرة, हिन्दी, covid19, don't",
            "GQL 東京都 FULLTEXT ﾊﾟﾈﾙ v2 ㍿ 3ヶ月",
            "葛\u{E0100}飾区の Ｈｅｌｌｏ",
            "학교에서 공부했다 ภาษาไทย ລາວ",
            "L'homme ΟΔΟΣ the cats' café",
        ];
        for words in [NONE, ENGLISH, english_without_stop_words()] {
            for text in fixtures {
                let indexed = analyze_positioned(text, words, TextPositions::Kept);
                let located = locate(text, words);
                assert_eq!(located.units(), indexed.units(), "{text:?}");
                assert_eq!(
                    located.located().map(|u| u.slot()).collect::<Vec<_>>(),
                    indexed
                        .clone()
                        .stored()
                        .positioned()
                        .map_or_else(Vec::new, |positioned| positioned
                            .map(|(p, _)| p)
                            .collect::<Vec<_>>()),
                    "{text:?}"
                );
                assert_eq!(located.located().count(), located.units().len(), "{text:?}");
                for unit in located.located() {
                    assert!(
                        text.get(unit.span()).is_some_and(|s| !s.is_empty()),
                        "{text:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn located_units_point_at_their_source() {
        assert_eq!(
            located("Ｈｅｌｌｏ 東京都 Running", ENGLISH),
            [
                ("hello".to_owned(), 0, "Ｈｅｌｌｏ".to_owned()),
                (format!("{STEM_FIELD}hello"), 0, "Ｈｅｌｌｏ".to_owned()),
                (format!("{BIGRAM_FIELD}東京"), 1, "東京".to_owned()),
                (format!("{BIGRAM_FIELD}京都"), 2, "京都".to_owned()),
                ("running".to_owned(), 3, "Running".to_owned()),
                (format!("{STEM_FIELD}run"), 3, "Running".to_owned()),
            ]
        );
        // Composition and expansion map back to what was written.
        let units = located("ﾊﾟﾈﾙ ㍿", NONE);
        let sources: Vec<&str> = units.iter().map(|(_, _, s)| s.as_str()).collect();
        assert_eq!(sources, ["ﾊﾟﾈ", "ﾈﾙ", "㍿", "㍿", "㍿"]);
        // Hangul bigrams without a dictionary.
        let units = located("학교에", NONE);
        let sources: Vec<&str> = units.iter().map(|(_, _, s)| s.as_str()).collect();
        assert_eq!(sources, ["학교", "교에"]);
    }

    /// Words stay whole in every script, numbers too: no script falls apart into characters.
    #[test]
    fn words_stay_whole_in_every_script() {
        assert_eq!(
            analyze(
                "Running in 2019: Москва, القاهرة, हिन्दी, covid19, don't",
                NONE
            ),
            words([
                "running",
                "in",
                "2019",
                "москва",
                "القاهرة",
                "हिन्दी",
                "covid19",
                "don't"
            ])
        );
        // A possessive 's goes.
        assert_eq!(analyze("Gleaph's index", NONE), words(["gleaph", "index"]));
    }

    /// Without a language nothing is stemmed; with one, the stem follows each word as a term
    /// of its own, even when it spells the word.
    /// Indonesian stems with Snowball's stemmer, affixes on both sides.
    #[test]
    fn indonesian_stems_affixes() {
        assert_eq!(
            analyze(
                "pembangunan bukunya",
                Words::stemmed(TextLanguage::Indonesian)
            ),
            words(["pembangunan", "\u{1E}bangun", "bukunya", "\u{1E}buku"])
        );
    }

    #[test]
    fn a_language_adds_stems_behind_their_prefix() {
        assert_eq!(analyze("running runs", NONE), words(["running", "runs"]));
        assert_eq!(
            analyze("running run", ENGLISH),
            words(["running", "\u{1E}run", "run", "\u{1E}run"])
        );
        assert_eq!(
            analyze("книги", Words::stemmed(TextLanguage::Russian)),
            words(["книги", "\u{1E}книг"])
        );
        // CJK runs take no stems.
        assert_eq!(analyze("数据", ENGLISH), bigrams(["数据"]));
    }

    /// French and Italian drop the elided article in front of a word, surface and stem alike;
    /// without a language, or in another one, the word stays whole.
    #[test]
    fn an_elided_article_goes_with_its_language() {
        let french = Words::stemmed(TextLanguage::French);
        assert_eq!(
            analyze("L'homme d\u{2019}eau jusqu'ici aujourd'hui", french),
            words([
                "homme",
                "\u{1E}homm",
                "eau",
                "\u{1E}eau",
                "ici",
                "\u{1E}ici",
                "aujourd'hui",
                "\u{1E}aujourd'hui",
            ])
        );
        let italian = Words::stemmed(TextLanguage::Italian);
        assert_eq!(analyze("dell'anno", italian), words(["anno", "\u{1E}anno"]));
        assert_eq!(analyze("l'homme", NONE), words(["l'homme"]));
        assert_eq!(
            analyze("l'homme", ENGLISH),
            words(["l'homme", "\u{1E}l'homm"])
        );
        // A bare article before the apostrophe is not a word with something elided.
        assert_eq!(
            analyze("l' homme", french),
            words(["l", "\u{1E}l", "homme", "\u{1E}homm"])
        );
        assert_eq!(french.unelided("l'"), "l'");
    }

    #[test]
    fn hangul_without_a_dictionary_becomes_syllable_bigrams() {
        crate::analyzer_mecab::reset();
        assert_eq!(analyze("학교에서", NONE), bigrams(["학교", "교에", "에서"]));
        assert_eq!(analyze("책", NONE), bigrams(["책"]));
    }

    #[test]
    fn thai_becomes_grapheme_bigrams() {
        crate::analyzer_mecab::reset();
        // Marks stay on their letters: บ้าน is three clusters (บ้, า, น).
        assert_eq!(analyze("บ้าน", NONE), bigrams(["บ้า", "าน"]));
        assert_eq!(
            analyze("ภาษา ok", NONE),
            [bigrams(["ภา", "าษ", "ษา"]), words(["ok"])].concat()
        );
    }

    /// With the Thai dictionary resident, a Thai run is its words, a slot each; Lao stays
    /// bigrams, and the Japanese layer does not engage (one dictionary per index).
    #[test]
    fn thai_runs_emit_dictionary_words() {
        if with_dictionary_if_present(DictKind::Thai, "thai").is_none() {
            eprintln!("Thai images absent under pocket-ic-tests/resources/thai: skipped");
            return;
        }
        assert_eq!(
            analyze("กรุงเทพมหานครเป็นเมืองหลวง ok", NONE),
            words(["กรุงเทพ", "มหานคร", "เป็น", "เมืองหลวง", "ok"])
        );
        // The repetition sign ๆ is dropped.
        assert_eq!(analyze("เด็กๆ", NONE), words(["เด็ก"]));
        assert_eq!(analyze("ລາວ", NONE), bigrams(["ລາ", "າວ"]));
        assert_eq!(analyze("走った", NONE), bigrams(["走っ", "った"]));
        let positioned = analyze_positioned("ไปโรงเรียน ok", NONE, TextPositions::Kept);
        let surface: Vec<_> = positioned.surface().collect();
        assert_eq!(surface, [(0, "ไป"), (1, "โรงเรียน"), (2, "ok")]);
        crate::analyzer_mecab::reset();
    }

    /// With the Chinese dictionary resident, a run of ideographs is its words, then its
    /// bigrams; a run with kana stays bigrams (one dictionary per index).
    #[test]
    fn chinese_runs_emit_words_and_bigrams() {
        if with_dictionary_if_present(DictKind::Chinese, "chinese").is_none() {
            eprintln!("Chinese images absent under pocket-ic-tests/resources/chinese: skipped");
            return;
        }
        assert_eq!(
            analyze("研究生命起源 ok", NONE),
            [
                words(["研究", "生命", "起源"]),
                bigrams(["研究", "究生", "生命", "命起", "起源"]),
                words(["ok"]),
            ]
            .concat()
        );
        assert_eq!(analyze("走った", NONE), bigrams(["走っ", "った"]));
        crate::analyzer_mecab::reset();
    }

    /// With the Chinese dictionary resident, every unit of a run of ideographs is weak: a
    /// one-ideograph word past a tenth of the documents, the rest past three tenths. Without
    /// it, or outside such runs, none is.
    #[test]
    fn chinese_units_are_weak() {
        crate::analyzer_mecab::reset();
        assert_eq!(weakness("的"), None, "no dictionary resident");
        if with_dictionary_if_present(DictKind::Chinese, "chinese").is_none() {
            eprintln!("Chinese images absent under pocket-ic-tests/resources/chinese: skipped");
            return;
        }
        let bigram = |text: &str| format!("{BIGRAM_FIELD}{text}");
        assert_eq!(weakness("的"), Some(Share::percent(10)));
        assert_eq!(weakness("研究"), Some(Share::percent(30)));
        assert_eq!(weakness(&bigram("研究")), Some(Share::percent(30)));
        assert_eq!(weakness(&bigram("的")), Some(Share::percent(30)));
        for unit in ["ok", "研a", "", &bigram("走っ"), &bigram("")] {
            assert_eq!(weakness(unit), None, "{unit:?}");
        }
        crate::analyzer_mecab::reset();
    }

    #[test]
    fn japanese_layer_falls_back_to_bigram_without_dictionary() {
        // Plan 0343: dict-less koine is a supported configuration. The Japanese
        // path needs the Japanese dictionary; without it kana-bearing runs fall
        // back to v1 bigram expansion (deterministic per the bigram contract).
        // Pure-Han text never needed the dictionary.
        crate::analyzer_mecab::reset();
        assert_eq!(analyze("数据库", NONE), bigrams(["数据", "据库"]));
        // Kana-bearing run without a loaded dictionary: bigrams alone. Kanji and kana
        // share one run, so the bigrams cross the script change (語は).
        assert_eq!(analyze("日本語は", NONE), bigrams(["日本", "本語", "語は"]));
    }

    #[test]
    fn japanese_runs_emit_lemmas_then_bigrams() {
        if with_ipadic_if_present().is_none() {
            eprintln!("ipadic images absent under pocket-ic-tests/resources/mecrab: skipped");
            return;
        }
        // The whole kanji+kana run reaches the dictionary: 走った lemmatizes to 走る
        // (the auxiliary た is dropped), and 東京都 segments as 東京 + 都.
        let mut expected: Vec<String> = ["走る"].map(str::to_owned).to_vec();
        expected.extend(bigrams(["走っ", "った"]));
        assert_eq!(analyze("走った", NONE), expected);
        let mut expected: Vec<String> = ["東京", "都", "住む", "いる"].map(str::to_owned).to_vec();
        expected.extend(bigrams([
            "東京", "京都", "都に", "に住", "住ん", "んで", "でい", "いる",
        ]));
        assert_eq!(analyze("東京都に住んでいる", NONE), expected);
        // A pure-Han run gets bigrams alone, dictionary or not.
        assert_eq!(analyze("東京都", NONE), bigrams(["東京", "京都"]));
        crate::analyzer_mecab::reset();
    }

    #[test]
    fn located_lemmas_point_at_their_morpheme() {
        if with_ipadic_if_present().is_none() {
            eprintln!("ipadic images absent under pocket-ic-tests/resources/mecrab: skipped");
            return;
        }
        let units = located("ＧＱＬで東京都に住んでいる。走った", NONE);
        let lemmas: Vec<(&str, &str)> = units
            .iter()
            .filter(|(unit, _, _)| !unit.starts_with(BIGRAM_FIELD))
            .map(|(unit, _, source)| (unit.as_str(), source.as_str()))
            .collect();
        assert_eq!(
            lemmas,
            [
                ("gql", "ＧＱＬ"),
                // A run that opens with a particle keeps it (the dictionary sees no context).
                ("で", "で"),
                ("東京", "東京"),
                ("都", "都"),
                ("住む", "住ん"),
                ("いる", "いる"),
                ("走る", "走っ"),
            ]
        );
        for text in ["東京都に住んでいる", "葛\u{E0100}飾区に住む", "ﾃｽﾄを走った"]
        {
            assert_eq!(locate(text, NONE).units(), analyze(text, NONE), "{text:?}");
        }
        // The whole-text dictionary pipelines (ids 2 and 3) locate the same way.
        let pipeline = crate::analyzer::Pipeline::of(crate::analyzer::ANALYZER_MECAB);
        let text = "昨日、公園を全力で走った。";
        let located = pipeline.locate(text);
        assert_eq!(located.units(), pipeline.analyze(text));
        let sources: Vec<&str> = located
            .located()
            .map(|unit| text.get(unit.span()).unwrap())
            .collect();
        assert_eq!(sources, ["昨日", "公園", "全力", "走っ"]);
        crate::analyzer_mecab::reset();
    }

    #[test]
    fn pure_han_falls_back_to_bigram() {
        assert_eq!(analyze("数据库", NONE), bigrams(["数据", "据库"]));
        assert_eq!(analyze("你好世界", NONE), bigrams(["你好", "好世", "世界"]));
        assert_eq!(analyze("数", NONE), bigrams(["数"]));
    }

    #[test]
    fn mixed_script_composite_document() {
        crate::analyzer_mecab::reset();
        assert_eq!(
            analyze("running 학교 数据 2026年", ENGLISH),
            [
                words(["running", "\u{1E}run"]),
                bigrams(["학교", "数据"]),
                words(["2026", "\u{1E}2026"]),
                bigrams(["年"]),
            ]
            .concat()
        );
    }

    #[test]
    fn composite_is_deterministic() {
        let fixtures = [
            "",
            "running",
            "학교에서",
            "数据库",
            "running 학교에서 数据 ภาษา",
        ];
        for fixture in fixtures {
            for words in [NONE, ENGLISH] {
                assert_eq!(
                    analyze(fixture, words),
                    analyze(fixture, words),
                    "deterministic on {fixture:?}"
                );
            }
        }
    }

    /// English with its stop words dropped.
    fn english_without_stop_words() -> Words {
        Words::new(TextLanguage::English, TextStopWords::Dropped).expect("a language")
    }

    /// A dropping index leaves out the language's stop words, surface and stem alike, and
    /// keeps every other word; an index that keeps them, or has no language, drops none.
    #[test]
    fn stop_words_go_only_when_the_index_drops_them() {
        let dropping = english_without_stop_words();
        assert_eq!(
            analyze("The Theory of Everything", dropping),
            words(["theory", "\u{1E}theori", "everything", "\u{1E}everyth"])
        );
        // The possessive goes before the list is consulted; numbers, other scripts and CJK
        // stay.
        assert_eq!(
            analyze("it's 2019 Москва 数据", dropping),
            [
                words(["2019", "\u{1E}2019", "москва", "\u{1E}москва"]),
                bigrams(["数据"])
            ]
            .concat()
        );
        assert_eq!(
            analyze("the theory", ENGLISH),
            words(["the", "\u{1E}the", "theory", "\u{1E}theori"])
        );
        assert_eq!(analyze("the theory", NONE), words(["the", "theory"]));
        // Each language drops its own list.
        let german = Words::new(TextLanguage::German, TextStopWords::Dropped).expect("a language");
        assert_eq!(
            analyze("die Katze und der Hund", german),
            words(["katze", "\u{1E}katz", "hund", "\u{1E}hund"])
        );
        assert_eq!(
            analyze("the dog", german),
            words(["the", "\u{1E}the", "dog", "\u{1E}dog"])
        );
        // A text of stop words alone has no units, so a query of them finds nothing.
        assert!(analyze("to be or not to be", dropping).is_empty());
    }

    /// Without a language no list says which words to drop.
    #[test]
    fn stop_words_need_a_language() {
        assert_eq!(
            Words::new(TextLanguage::Unspecified, TextStopWords::Dropped),
            None
        );
        assert_eq!(
            Words::new(TextLanguage::Unspecified, TextStopWords::Kept),
            Some(NONE)
        );
        assert_eq!(
            Words::new(TextLanguage::English, TextStopWords::Kept),
            Some(ENGLISH)
        );
    }

    /// A dropped word keeps its slot empty: the words around it stay as far apart as they
    /// were written, so a phrase across it matches any word in its place.
    #[test]
    fn a_dropped_stop_word_keeps_its_slot() {
        let positioned = analyze_positioned(
            "Out of the Memory",
            english_without_stop_words(),
            TextPositions::Kept,
        );
        let surface: Vec<(u32, &str)> = positioned.surface().collect();
        assert_eq!(surface, [(3, "memory")]);
        let positioned = analyze_positioned(
            "theory of everything",
            english_without_stop_words(),
            TextPositions::Kept,
        );
        let surface: Vec<(u32, &str)> = positioned.surface().collect();
        assert_eq!(surface, [(0, "theory"), (2, "everything")]);
        // Without positions nothing is placed.
        let omitted = analyze_positioned(
            "theory of everything",
            english_without_stop_words(),
            TextPositions::Omitted,
        );
        assert_eq!(omitted.surface().count(), 0);
        assert!(omitted.stored().positioned().is_none());
    }

    /// A named language has a stop list exactly when it says so (the DDL refuses
    /// `WITHOUT STOP WORDS` for one without).
    #[test]
    fn stop_lists_match_what_the_languages_say() {
        for language in TextLanguage::NAMED {
            let words = Words::new(language, TextStopWords::Dropped).expect("a language");
            assert_eq!(
                words.stop_list().is_some_and(|list| !list.is_empty()),
                language.has_stop_words(),
                "{language:?}"
            );
        }
    }

    /// A language Snowball lacks keeps a word's first four characters as its stem.
    #[test]
    fn prefix_languages_keep_four_characters() {
        let slovak = Words::stemmed(TextLanguage::Slovak);
        assert_eq!(slovak.stem("knihami").as_deref(), Some("knih"));
        assert_eq!(slovak.stem("dom").as_deref(), Some("dom"));
        let bulgarian = Words::stemmed(TextLanguage::Bulgarian);
        assert_eq!(bulgarian.stem("книгата").as_deref(), Some("книг"));
        assert_eq!(analyze("knihami", slovak), words(["knihami", "\u{1E}knih"]));
    }

    /// Hebrew sheds the proclitic letters in front of a word and its plural ending, and has a
    /// stop list.
    #[test]
    fn hebrew_sheds_proclitics_and_plurals() {
        let hebrew = Words::stemmed(TextLanguage::Hebrew);
        assert_eq!(hebrew.stem("והספרים").as_deref(), Some("ספר"));
        assert_eq!(hebrew.stem("בבית").as_deref(), Some("בית"));
        assert_eq!(hebrew.stem("בית").as_deref(), Some("בית"));
        assert_eq!(analyze("בבית", hebrew), words(["בבית", "\u{1E}בית"]));
        assert!(TextLanguage::Hebrew.has_stop_words());
    }

    /// The languages Snowball 3 added conflate a word's inflections: the instrumental plural
    /// shares the nominative's stem.
    #[test]
    fn snowball3_languages_conflate_inflections() {
        for (language, plural, singular) in [
            (TextLanguage::Polish, "książkami", "książka"),
            (TextLanguage::Czech, "knihami", "kniha"),
            (TextLanguage::Ukrainian, "книгами", "книга"),
            (TextLanguage::Serbian, "knjigama", "knjiga"),
            (TextLanguage::Croatian, "knjigama", "knjiga"),
            (TextLanguage::Lithuanian, "knygomis", "knyga"),
            (TextLanguage::Estonian, "raamatutega", "raamat"),
        ] {
            let words = Words::stemmed(language);
            assert_eq!(
                words.stem(plural),
                words.stem(singular),
                "{language:?}: {plural} / {singular}"
            );
        }
    }

    #[test]
    fn script_class_classifier_matches_expected_ranges() {
        assert_eq!(classify('あ'), ScriptClass::Japanese);
        assert_eq!(classify('ア'), ScriptClass::Japanese);
        assert_eq!(classify('東'), ScriptClass::Japanese);
        assert_eq!(classify('학'), ScriptClass::Hangul);
        assert_eq!(classify('ภ'), ScriptClass::Thai);
        assert_eq!(classify('ກ'), ScriptClass::Unspaced);
        assert_eq!(classify('a'), ScriptClass::Word);
        assert_eq!(classify('7'), ScriptClass::Word);
        assert_eq!(classify('ж'), ScriptClass::Word);
    }

    #[test]
    fn run_classification_decides_kana_presence() {
        assert_eq!(classify_cjk_run("数据库"), ScriptClass::HanOnly);
        assert_eq!(classify_cjk_run("走る"), ScriptClass::Japanese);
        assert_eq!(classify_cjk_run("走った"), ScriptClass::Japanese);
    }
}
