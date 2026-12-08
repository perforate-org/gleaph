//! The word operators of `text_score`: a trailing `*` asks for the words that start with
//! what it ends, a trailing `~` for the words within a few typos of it.
//!
//! `data*` matches `data`, `database`, `dataset`; `databse~` matches `database`. The number
//! of typos `~` forgives follows the word's length, as Lucene's and Elasticsearch's `AUTO`:
//! none up to 2 characters, 1 up to 5, 2 beyond. `~0`, `~1` and `~2` set it, and a larger
//! number means 2. A word with an operator is analyzed alone, and the operator applies to
//! the last word it analyzes to (`e-mail*` asks for `e` and for the words starting with
//! `mail`). Text without operators analyzes as it always has.
//!
//! Only words of scripts written with spaces between words carry a prefix or typos whole.
//! For a CJK, Hangul or Thai run, analyzed into bigrams or dictionary words, `*` asks for
//! the units that start with its last character (`東京タ*` matches `東京タワー`), and `~`
//! asks for nothing more than the run itself.
//!
//! The operators never fail to parse: a `*` or `~` with nothing before it, inside a word or
//! after other characters is punctuation, as it was before.

use std::collections::BTreeSet;

use concorde_segment::{Edits, Fuzzy, Share, Word, WordQuery};

use crate::analyzer::{Pipeline, Positioned};
use crate::analyzer_multilingual::{BIGRAM_FIELD, STOP_WORDS, is_spaced_word};
use gleaph_graph_kernel::provisioning::init_args::TextPositions;

/// What a word with an operator asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operator {
    /// `word*`: the words that start with it.
    Prefix,
    /// `word~`, `word~N`: the words within that many typos of it.
    Fuzzy(Typos),
}

/// How many typos `~` forgives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Typos {
    /// `~`: by the word's length.
    Auto,
    /// `~N`: `N` (none for `~0`), at most 2.
    Fixed(Option<Forgiven>),
}

/// A number of typos a fuzzy word forgives, at least one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Forgiven {
    One,
    Two,
}

impl Forgiven {
    const fn edits(self) -> Edits {
        match self {
            Self::One => Edits::One,
            Self::Two => Edits::Two,
        }
    }
}

impl Typos {
    /// The typos forgiven in `word`, `None` for none.
    fn in_word(self, word: &str) -> Option<Forgiven> {
        match self {
            Self::Fixed(forgiven) => forgiven,
            Self::Auto => match word.chars().count() {
                0..=2 => None,
                3..=5 => Some(Forgiven::One),
                _ => Some(Forgiven::Two),
            },
        }
    }

    /// The typos `~digits` forgives, or `None` when `digits` is not a number.
    fn parse(digits: &str) -> Option<Self> {
        if digits.is_empty() {
            return Some(Self::Auto);
        }
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let forgiven = match digits.trim_start_matches('0') {
            "" => None,
            "1" => Some(Forgiven::One),
            _ => Some(Forgiven::Two),
        };
        Some(Self::Fixed(forgiven))
    }
}

/// A query's free text split into the words without operators, joined by spaces, and the
/// words with one.
#[derive(Debug, PartialEq, Eq)]
struct Operated<'q> {
    plain: String,
    operated: Vec<(&'q str, Operator)>,
}

impl<'q> Operated<'q> {
    /// Splits `text` at whitespace and reads each piece's trailing operator.
    fn parse(text: &'q str) -> Self {
        let mut plain: Vec<&str> = Vec::new();
        let mut operated = Vec::new();
        for piece in text.split_whitespace() {
            match operator_of(piece) {
                Some(found) => operated.push(found),
                None => plain.push(piece),
            }
        }
        let plain = if operated.is_empty() {
            text.to_owned()
        } else {
            plain.join(" ")
        };
        Self { plain, operated }
    }

    /// The text of the words without operators.
    fn plain(&self) -> &str {
        &self.plain
    }

    /// The words with operators, without them, each with what `analyze` makes of it, beside
    /// `plain_units`, those `weakness` gives a share asked for as weak.
    fn into_wanted(
        self,
        plain_units: Vec<String>,
        weakness: impl Fn(&str) -> Option<Share>,
        analyze: impl Fn(&str) -> Positioned,
    ) -> Wanted {
        let mut wanted: BTreeSet<Want> = plain_units
            .into_iter()
            .map(|unit| match weakness(&unit) {
                Some(share) => Want::Weak(unit, share),
                None => Want::Exact(unit),
            })
            .collect();
        for (word, operator) in self.operated {
            wanted.extend(wants_of(&analyze(word), operator));
        }
        Wanted(wanted)
    }
}

/// Everything `text`, a query's free text, asks for under `pipeline`.
pub(crate) fn wanted(pipeline: Pipeline, text: &str) -> Wanted {
    let operated = Operated::parse(text);
    let plain = pipeline.analyze(operated.plain());
    let stops = pipeline.stop_units(operated.plain());
    operated.into_wanted(
        plain,
        |unit| {
            stops
                .contains(unit)
                .then_some(STOP_WORDS)
                .or_else(|| pipeline.weakness(unit))
        },
        |word| pipeline.analyze_positioned(word, TextPositions::Kept),
    )
}

/// `piece` split into its word and its trailing operator, when it has one.
fn operator_of(piece: &str) -> Option<(&str, Operator)> {
    let starred = piece.trim_end_matches('*');
    if starred.len() < piece.len() {
        return (!starred.is_empty()).then_some((starred, Operator::Prefix));
    }
    let (word, digits) = piece.rsplit_once('~')?;
    let typos = Typos::parse(digits)?;
    (!word.is_empty()).then_some((word, Operator::Fuzzy(typos)))
}

/// What one analyzed word with `operator` asks for: its units as they are, but its last
/// surface unit with the operator applied.
fn wants_of(analyzed: &Positioned, operator: Operator) -> Vec<Want> {
    let mut wants: Vec<Want> = analyzed.units().iter().cloned().map(Want::Exact).collect();
    let Some((_, last)) = analyzed.surface().last() else {
        return wants;
    };
    let spaced = is_spaced_word(last);
    match operator {
        Operator::Prefix if spaced => {
            wants.retain(|want| *want != Want::Exact(last.to_owned()));
            wants.push(Want::Prefix(last.to_owned()));
        }
        Operator::Prefix => wants.extend(run_prefix(last).map(Want::Prefix)),
        Operator::Fuzzy(typos) if spaced => {
            if let Some(forgiven) = typos.in_word(last) {
                wants.retain(|want| *want != Want::Exact(last.to_owned()));
                wants.push(Want::Fuzzy(last.to_owned(), forgiven));
            }
        }
        Operator::Fuzzy(_) => {}
    }
    wants
}

/// The prefix a run's last unit continues into: its last character, behind the bigram
/// marker when the unit carries one.
fn run_prefix(unit: &str) -> Option<String> {
    let last = unit.chars().next_back()?;
    let mut prefix = String::new();
    if unit.starts_with(BIGRAM_FIELD) {
        prefix.push(BIGRAM_FIELD);
    }
    prefix.push(last);
    Some(prefix)
}

/// One thing a query asks for.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Want {
    /// The term itself.
    Exact(String),
    /// The term itself while at most the share of the documents hold it
    /// ([`Pipeline::weakness`]).
    Weak(String, Share),
    /// The terms that start with it.
    Prefix(String),
    /// The nearest terms within the typos of it.
    Fuzzy(String, Forgiven),
}

/// Where a fuzzy walk over a field's words starts: after every bigram and stem, whose
/// markers sort below a space, so typos never reach them.
const WORDS_FROM: &[u8] = b" ";

/// Where it ends: U+2E80, the first CJK code point. Kana, ideographs and Hangul syllables sort
/// after it, as dictionary words or the unmarked bigrams of the unicode-bigram analyzer, and
/// a walk over them visits every distinct first character (any one may stand in for a letter
/// of the word) without one being a typo of it.
const WORDS_BEFORE: &[u8] = "\u{2E80}".as_bytes();

impl Want {
    /// The word as the query wrote it, without its operator.
    fn term(&self) -> &str {
        match self {
            Self::Exact(term) | Self::Weak(term, _) | Self::Prefix(term) | Self::Fuzzy(term, _) => {
                term
            }
        }
    }

    fn word(&self) -> Word<'_> {
        match self {
            Self::Exact(term) => Word::Exact(term.as_bytes()),
            Self::Weak(term, share) => Word::Weak(term.as_bytes(), *share),
            Self::Prefix(prefix) => Word::Prefix(prefix.as_bytes()),
            Self::Fuzzy(word, forgiven) => Word::Fuzzy(
                Fuzzy::new(word, forgiven.edits())
                    .from_term(WORDS_FROM)
                    .before_term(WORDS_BEFORE),
            ),
        }
    }
}

/// Everything a query's free text asks for, each once.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Wanted(BTreeSet<Want>);

impl Wanted {
    /// The query concorde runs.
    pub(crate) fn query(&self) -> WordQuery {
        WordQuery::new(self.0.iter().map(Want::word))
    }

    /// Each thing asked for: the word as written, and what it matches.
    pub(crate) fn words(&self) -> impl Iterator<Item = (&str, Word<'_>)> {
        self.0.iter().map(|want| (want.term(), want.word()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyzer::Pipeline;

    fn wanted(query: &str) -> Vec<Want> {
        super::wanted(Pipeline::of(crate::analyzer::ANALYZER_MULTILINGUAL), query)
            .0
            .into_iter()
            .collect()
    }

    fn exact(term: &str) -> Want {
        Want::Exact(term.to_owned())
    }

    fn prefix(term: &str) -> Want {
        Want::Prefix(term.to_owned())
    }

    fn fuzzy(term: &str, forgiven: Forgiven) -> Want {
        Want::Fuzzy(term.to_owned(), forgiven)
    }

    /// With the Chinese dictionary resident, the composite asks for a Chinese run's units as
    /// weak; another pipeline over the same text does not.
    #[test]
    fn chinese_units_are_asked_for_as_weak() {
        use gleaph_graph_kernel::provisioning::dictionary::DictKind;
        if crate::analyzer_multilingual::tests::with_dictionary_if_present(
            DictKind::Chinese,
            "chinese",
        )
        .is_none()
        {
            eprintln!("Chinese images absent under pocket-ic-tests/resources/chinese: skipped");
            return;
        }
        let weak = |term: &str, percent: u8| Want::Weak(term.to_owned(), Share::percent(percent));
        let bigram = |text: &str| format!("{BIGRAM_FIELD}{text}");
        assert_eq!(
            wanted("研究的 ok"),
            vec![
                exact("ok"),
                weak(&bigram("研究"), 30),
                weak(&bigram("究的"), 30),
                weak("的", 10),
                weak("研究", 30),
            ]
        );
        let lone = super::wanted(Pipeline::of(crate::analyzer::ANALYZER_UNICODE_BIGRAM), "的");
        assert_eq!(lone.0.into_iter().collect::<Vec<_>>(), vec![exact("的")]);
        crate::analyzer_mecab::reset();
    }

    /// Under a language whose stop words the index keeps, a query asks for them as weak (left
    /// out beside other words), but not a unit a meant word shares; an index that drops
    /// them, or one without a language, asks for every unit as it is.
    #[test]
    fn stop_words_are_asked_for_as_weak_when_the_index_keeps_them() {
        use crate::analyzer::ANALYZER_MULTILINGUAL;
        use crate::analyzer_multilingual::{STEM_FIELD, Words};
        use gleaph_graph_kernel::provisioning::init_args::{TextLanguage, TextStopWords};
        let stem = |text: &str| format!("{STEM_FIELD}{text}");
        let weak = |term: &str| Want::Weak(term.to_owned(), STOP_WORDS);
        let english = |stop_words| {
            Pipeline::new(
                ANALYZER_MULTILINGUAL,
                Words::new(TextLanguage::English, stop_words).unwrap(),
            )
        };
        let asked = |pipeline, query| {
            super::wanted(pipeline, query)
                .0
                .into_iter()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            asked(english(TextStopWords::Kept), "The having graphs"),
            vec![
                exact(&stem("graph")),
                exact("graphs"),
                weak(&stem("have")),
                weak(&stem("the")),
                weak("having"),
                weak("the"),
            ]
        );
        // `haves` shares the stem of `having`.
        assert_eq!(
            asked(english(TextStopWords::Kept), "having haves"),
            vec![exact(&stem("have")), exact("haves"), weak("having")]
        );
        assert_eq!(
            asked(english(TextStopWords::Dropped), "the graph"),
            vec![exact(&stem("graph")), exact("graph")]
        );
        assert_eq!(wanted("the graph"), vec![exact("graph"), exact("the")]);
    }

    #[test]
    fn text_without_operators_is_unchanged() {
        let operated = Operated::parse("  quick, brown  fox ");
        assert_eq!(operated.plain(), "  quick, brown  fox ");
        assert_eq!(
            wanted("quick brown quick"),
            vec![exact("brown"), exact("quick")]
        );
    }

    #[test]
    fn a_trailing_star_asks_for_a_prefix() {
        assert_eq!(wanted("Data*"), vec![prefix("data")]);
        assert_eq!(wanted("fast data**"), vec![exact("fast"), prefix("data")]);
        assert_eq!(wanted("e-mail*"), vec![exact("e"), prefix("mail")]);
        assert_eq!(wanted("data* data"), vec![exact("data"), prefix("data")]);
    }

    #[test]
    fn a_trailing_tilde_forgives_typos_by_length_or_as_told() {
        assert_eq!(wanted("ab~"), vec![exact("ab")]);
        assert_eq!(wanted("graf~"), vec![fuzzy("graf", Forgiven::One)]);
        assert_eq!(wanted("databse~"), vec![fuzzy("databse", Forgiven::Two)]);
        assert_eq!(wanted("databse~1"), vec![fuzzy("databse", Forgiven::One)]);
        assert_eq!(wanted("ab~2"), vec![fuzzy("ab", Forgiven::Two)]);
        assert_eq!(wanted("ab~07"), vec![fuzzy("ab", Forgiven::Two)]);
        assert_eq!(wanted("databse~0"), vec![exact("databse")]);
    }

    #[test]
    fn stray_operators_are_punctuation() {
        assert_eq!(wanted("* ~"), Vec::<Want>::new());
        assert_eq!(wanted("~1"), vec![exact("1")]);
        assert_eq!(wanted("a*b c~d x~1y"), {
            let mut all = vec![
                exact("a"),
                exact("b"),
                exact("c"),
                exact("d"),
                exact("x"),
                exact("1y"),
            ];
            all.sort();
            all
        });
    }

    #[test]
    fn runs_continue_from_their_last_character_and_forgive_no_typos() {
        let bigram = |text: &str| format!("{BIGRAM_FIELD}{text}");
        assert_eq!(
            wanted("東京タ*"),
            vec![
                exact(&bigram("京タ")),
                exact(&bigram("東京")),
                prefix(&bigram("タ")),
            ]
        );
        assert_eq!(
            wanted("東*"),
            vec![exact(&bigram("東")), prefix(&bigram("東"))]
        );
        assert_eq!(wanted("東京~"), vec![exact(&bigram("東京"))]);
    }
}
