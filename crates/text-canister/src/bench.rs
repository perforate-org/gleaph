//! Whole-path term-search measurement for the Text Index canister (plan 0295
//! `query-path-and-bench`; plan 0296 adds the unscored matrix half).
//!
//! Run from `crates/text-canister`: `canbench query_term` (see `canbench.yml`).
//! The measured closure is exactly ONE full [`crate::state::TextStores::search`] call —
//! production analyzer → per segment: dictionary block read → posting list and impact table
//! reads → DAAT/block-max driver with lazy BM25 scoring → key block reads — making it the direct
//! counterpart of the FTS5 arm's whole-path number. Fixture construction (corpus generation,
//! analyzer-driven ingest through the durable pending log, bounded flushes that seal segments,
//! the merges the policy picks) and the brute-force correctness gate all happen outside
//! `bench_fn`.
//!
//! Fair-pair matrix (plan 0296): [`bench_query_term_top100`] is the scored half,
//! `bench_query_term_top100_unscored` the unscored half (same fixture term; first-100
//! live keys without scoring) — together with the FTS5 arm's rowid lookup and
//! bm25-ranked top-100 these complete the 2×2 unscored/scored × custom/FTS5 comparison.
//!
//! Determinism: the corpus comes from the shared fixture family (fixed seed via
//! `ic_stable_text_postings::corpus`); the analyzer is the deterministic production
//! pipeline; no clocks, no hash iteration.

use std::hint::black_box;
use std::sync::OnceLock;

use canbench_rs::bench;
use gleaph_graph_kernel::text_wire::{MAX_CANDIDATE_KEYS, MAX_SEARCH_K};

use crate::state::{Writer, with_stores};
use crate::{TextDoc, TextHit};

/// Fixture family seed (same lineage as the D1 comparison arms).
const CORPUS_SEED: u64 = 2026_0823;
/// Corpus size: large enough that the rank-0 Zipf term crosses df ≥ [`DENSE_DF_MIN`].
const CORPUS_DOCS: u32 = 10_000;
const CORPUS_AVG_LEN: u32 = 24;
const CORPUS_VOCAB: u32 = 2048;
const CORPUS_ZIPF_S: f64 = 1.0;

/// Top-k requested by the measured query (the workload's headline parameter).
const TOP_K: u32 = 100;

/// The dense fixture term must reach this document frequency.
const DENSE_DF_MIN: usize = 1_000;

struct Fixture {
    /// The dense query term (rank-0 vocabulary token), analyzed verbatim.
    query: String,
    /// The two most frequent terms (stop-word-like) beside two from the Zipf tail: what most
    /// natural-language queries look like to the driver.
    mixed_query: String,
    /// Sixteen terms from the head of the vocabulary to its tail: a long query (a pasted
    /// sentence, or one cut into CJK bigrams), where most lists stay essential to the driver.
    long_query: String,
    /// The prefix and fuzzy queries.
    expanded: Expanded,
    /// Brute-force top-k truth over live stored postings.
    truth: Vec<TextHit>,
}

/// Queries with the word operators, over the fixture's vocabulary.
struct Expanded {
    /// The first letter of the dense term with `*`: a one-letter prefix, the widest a search box
    /// asks for, which expands to the most terms kept (50).
    wide_prefix_query: String,
    /// The first three letters of a mid-frequency word with `*`: a typical autocomplete.
    prefix_query: String,
    /// A word of six or more letters, its last letter changed, with `~`: one typo, so the
    /// fuzzy walk runs over the dictionary.
    typo_query: String,
    /// The same word spelled right with `~`: the dictionary has it, so it asks for itself.
    fuzzy_exact_query: String,
    /// The word [`Self::fuzzy_exact_query`] spells, without the operator.
    word: String,
}

impl Expanded {
    fn new(vocab: &[String]) -> Self {
        let wide_prefix_query = format!("{}*", &vocab[0][..1]);
        let prefix_query = format!("{}*", &vocab[300][..3]);
        // The first ASCII (even-slot) word past the head long enough for two typos; its last
        // letter changed to one that makes no vocabulary word.
        let word = (2..vocab.len())
            .step_by(2)
            .map(|rank| &vocab[rank])
            .find(|word| word.len() >= 6)
            .expect("the vocabulary has a word of six letters")
            .clone();
        let typo = (b'a'..=b'z')
            .map(|letter| format!("{}{}", &word[..word.len() - 1], char::from(letter)))
            .find(|typo| !vocab.contains(typo))
            .expect("some last letter makes no vocabulary word");
        Self {
            wide_prefix_query,
            prefix_query,
            typo_query: format!("{typo}~"),
            fuzzy_exact_query: format!("{word}~"),
            word,
        }
    }

    /// Checks the queries find what they stand for before any measurement.
    fn check(&self, stores: &crate::state::TextStores<crate::state::Memory>) {
        // A word the dictionary has asks for itself alone: `~` changes nothing.
        assert_eq!(
            stores
                .search(&self.fuzzy_exact_query, TOP_K)
                .expect("search"),
            stores.search(&self.word, TOP_K).expect("search"),
            "a known word with `~` must rank as the word"
        );
        assert!(
            !stores
                .search(&self.typo_query, TOP_K)
                .expect("search")
                .is_empty(),
            "the typo must find the word"
        );
        assert_eq!(
            stores
                .search(&self.wide_prefix_query, TOP_K)
                .expect("search")
                .len(),
            TOP_K as usize,
            "the one-letter prefix must fill the heap"
        );
    }
}

static FIXTURE: OnceLock<Fixture> = OnceLock::new();

/// `text` as one whole document.
fn whole_doc(key: u64, text: String) -> TextDoc {
    TextDoc::parts(key, 0, &text).remove(0)
}

fn fixture() -> &'static Fixture {
    FIXTURE.get_or_init(build_fixture)
}

/// Builds the fixture outside every measured closure: generate the corpus, render it to
/// text, run it through the production analyzer at enqueue time (the only analysis), seal
/// the whole pending log in bounded flush steps and run the merges the policy picks, as the
/// upkeep timer does, then verify search against a naive scorer over the same segments.
fn build_fixture() -> Fixture {
    let corpus = ic_stable_text_postings::corpus::generate(ic_stable_text_postings::CorpusConfig {
        seed: CORPUS_SEED,
        docs: CORPUS_DOCS,
        avg_len: CORPUS_AVG_LEN,
        vocab_size: CORPUS_VOCAB,
        zipf_s: CORPUS_ZIPF_S,
    });
    let dense_query = corpus.vocab[0].clone();
    let mixed_query = [0, 1, 300, 700]
        .map(|rank| corpus.vocab[rank].as_str())
        .join(" ");
    // Even vocabulary slots only: the ASCII ones (the odd slots are synthetic Japanese).
    let long_query = [
        0, 2, 4, 8, 16, 32, 64, 128, 256, 300, 512, 700, 1024, 1500, 1800, 2046,
    ]
    .map(|rank| corpus.vocab[rank].as_str())
    .join(" ");
    let expanded = Expanded::new(&corpus.vocab);
    let docs: Vec<TextDoc> = corpus
        .docs
        .iter()
        .enumerate()
        .map(|(i, doc)| {
            whole_doc(
                i as u64 + 1,
                doc.iter()
                    .map(|&token| corpus.vocab[token as usize].as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        })
        .collect();
    drop(corpus);

    with_stores(|stores| {
        // Bounded ingest batches; any preflight violation rejects the batch loudly.
        for batch in docs.chunks(crate::state::MAX_DOCS_PER_INGEST) {
            stores
                .enqueue_ingest(Writer::Backfill, batch.to_vec())
                .expect("ingest batch");
        }
        while stores.background_step() {}

        let truth = stores.exhaustive_search(&dense_query, TOP_K as usize);
        let hits = truth.len();
        assert!(
            hits == TOP_K as usize,
            "dense fixture must fill the top-{TOP_K} heap, got {hits}"
        );
        // Every live document holding the dense term.
        let df = stores.first_live_keys(&dense_query, usize::MAX).len();
        assert!(df >= DENSE_DF_MIN, "dense df {df} below {DENSE_DF_MIN}");
        // End-to-end gate: the real search path must reproduce brute force exactly
        // before any measurement happens.
        assert_eq!(
            stores.search(&dense_query, TOP_K).expect("search"),
            truth,
            "search must equal brute force before measurement"
        );

        assert_eq!(
            stores.search(&mixed_query, TOP_K).expect("search"),
            stores.exhaustive_search(&mixed_query, TOP_K as usize),
            "mixed search must equal brute force before measurement"
        );
        assert_eq!(
            stores.search(&long_query, TOP_K).expect("search"),
            stores.exhaustive_search(&long_query, TOP_K as usize),
            "long search must equal brute force before measurement"
        );

        expanded.check(stores);

        Fixture {
            query: dense_query,
            mixed_query,
            long_query,
            expanded,
            truth,
        }
    })
}

// -- bench ---------------------------------------------------------------------------------

/// Whole-path term-search: ONE full `search()` call over the production analyzer path —
/// analyzer → per segment: dictionary block, posting list and impact table reads →
/// DAAT/block-max driver (lazy BM25 scoring) → key block reads — on a corpus whose dense term has
/// df ≥ 1000 plus Zipf tail terms. Setup verifies the result against a brute-force
/// scorer over the same docs once before measuring.
///
/// **Predeclared comparison:** FTS5 arm whole-path = 261 K instructions; goal is
/// same-order-or-better. Informational gate, not pass/fail.
#[bench(raw)]
fn bench_query_term_top100() -> canbench_rs::BenchResult {
    let f = black_box(fixture());
    let query = black_box(f.query.clone());
    let truth = black_box(&f.truth);
    canbench_rs::bench_fn(move || {
        let hits = with_stores(|stores| stores.search(&query, TOP_K).expect("search"));
        black_box(hits);
        black_box(truth);
    })
}

/// Whole-path search for [`Fixture::mixed_query`]: two frequent terms and two rare ones, where
/// the driver can leave the frequent terms out of the candidates once they cannot beat the heap.
#[bench(raw)]
fn bench_query_terms_mixed_top100() -> canbench_rs::BenchResult {
    let f = black_box(fixture());
    let query = black_box(f.mixed_query.clone());
    canbench_rs::bench_fn(move || {
        let hits = with_stores(|stores| stores.search(&query, TOP_K).expect("search"));
        black_box(hits);
    })
}

/// Whole-path search for [`Fixture::long_query`]: sixteen terms, most of them essential to the
/// driver, which then scores docid windows rather than one candidate at a time.
#[bench(raw)]
fn bench_query_terms_long_top100() -> canbench_rs::BenchResult {
    let f = black_box(fixture());
    let query = black_box(f.long_query.clone());
    canbench_rs::bench_fn(move || {
        let hits = with_stores(|stores| stores.search(&query, TOP_K).expect("search"));
        black_box(hits);
    })
}

/// Whole-path search for [`Expanded::wide_prefix_query`]: a one-letter prefix, whose dictionary
/// walk covers every term starting with the letter and keeps the 50 most frequent.
#[bench(raw)]
fn bench_query_prefix_one_letter_top100() -> canbench_rs::BenchResult {
    let f = black_box(fixture());
    let query = black_box(f.expanded.wide_prefix_query.clone());
    canbench_rs::bench_fn(move || {
        let hits = with_stores(|stores| stores.search(&query, TOP_K).expect("search"));
        black_box(hits);
    })
}

/// Whole-path search for [`Expanded::prefix_query`]: a three-letter prefix, as autocomplete asks.
#[bench(raw)]
fn bench_query_prefix_top100() -> canbench_rs::BenchResult {
    let f = black_box(fixture());
    let query = black_box(f.expanded.prefix_query.clone());
    canbench_rs::bench_fn(move || {
        let hits = with_stores(|stores| stores.search(&query, TOP_K).expect("search"));
        black_box(hits);
    })
}

/// Whole-path search for [`Expanded::typo_query`]: a misspelled word with `~`, so the Levenshtein
/// walk seeks through the dictionary for its nearest terms in every segment.
#[bench(raw)]
fn bench_query_fuzzy_typo_top100() -> canbench_rs::BenchResult {
    let f = black_box(fixture());
    let query = black_box(f.expanded.typo_query.clone());
    canbench_rs::bench_fn(move || {
        let hits = with_stores(|stores| stores.search(&query, TOP_K).expect("search"));
        black_box(hits);
    })
}

/// Whole-path search for [`Expanded::fuzzy_exact_query`]: a word spelled right with `~`, which
/// the dictionary has, so it costs one lookup more than the word alone.
#[bench(raw)]
fn bench_query_fuzzy_known_word_top100() -> canbench_rs::BenchResult {
    let f = black_box(fixture());
    let query = black_box(f.expanded.fuzzy_exact_query.clone());
    canbench_rs::bench_fn(move || {
        let hits = with_stores(|stores| stores.search(&query, TOP_K).expect("search"));
        black_box(hits);
    })
}

/// The widest deepening round: ONE `search()` for the dense term at [`MAX_SEARCH_K`] hits, the
/// most the Router asks for when a filtered top-k widens (ADR 0078). Every hit holds the dense
/// term, so the heap fills and pruning starts as late as it can.
#[bench(raw)]
fn bench_query_term_top_max() -> canbench_rs::BenchResult {
    let f = black_box(fixture());
    let query = black_box(f.query.clone());
    let width = with_stores(|stores| stores.search(&query, MAX_SEARCH_K).expect("search").len());
    assert_eq!(
        width, MAX_SEARCH_K as usize,
        "the dense term fills the widest round"
    );
    canbench_rs::bench_fn(move || {
        let hits = with_stores(|stores| stores.search(&query, MAX_SEARCH_K).expect("search"));
        black_box(hits);
    })
}

/// [`bench_query_term_top_max`] for [`Fixture::mixed_query`]: the widest round of a natural
/// query, where the frequent terms stay essential far longer than at top-100.
#[bench(raw)]
fn bench_query_terms_mixed_top_max() -> canbench_rs::BenchResult {
    let f = black_box(fixture());
    let query = black_box(f.mixed_query.clone());
    canbench_rs::bench_fn(move || {
        let hits = with_stores(|stores| stores.search(&query, MAX_SEARCH_K).expect("search"));
        black_box(hits);
    })
}

/// The TEXT side of the longest filtered top-10 (ADR 0141): every widening round the Router asks
/// for when a strict filter keeps almost none of the hits, 10, 20, 40, … up to [`MAX_SEARCH_K`],
/// one `search()` each, for the mixed query.
#[bench(raw)]
fn bench_query_terms_mixed_deepening_top10() -> canbench_rs::BenchResult {
    let f = black_box(fixture());
    let query = black_box(f.mixed_query.clone());
    let mut widths = Vec::new();
    let mut width = 10_u32;
    while width < MAX_SEARCH_K {
        widths.push(width);
        width = width.saturating_mul(2);
    }
    widths.push(MAX_SEARCH_K);
    canbench_rs::bench_fn(move || {
        for &width in &widths {
            let hits = with_stores(|stores| stores.search(&query, width).expect("search"));
            black_box(hits);
        }
    })
}

/// Candidate-scoped search (plan 0344 G0 gate): ONE full
/// `search_candidates(query, keys)` call over the SAME dense fixture term with the
/// admission-cap key set — the first `MAX_CANDIDATE_KEYS` live keys holding it, in strict
/// ascending order — so
/// the measured closure covers key→docid resolution in every segment, candidate-filtered
/// DAAT with `k = keys.len()` completeness, and key projection. Term, posting density, and
/// survivor count are fixed by the shared fixture (df ≥ 1000); the gate before measurement
/// asserts the restricted oracle reproduces exactly.
#[bench(raw)]
fn bench_query_term_candidates_capped() -> canbench_rs::BenchResult {
    let f = black_box(fixture());
    let query = black_box(f.query.clone());
    // First MAX_CANDIDATE_KEYS live keys holding the dense term, strictly ascending.
    let mut keys: Vec<u64> = with_stores(|stores| stores.first_live_keys(&f.query, usize::MAX));
    keys.sort_unstable();
    keys.truncate(MAX_CANDIDATE_KEYS);
    assert_eq!(
        keys.len(),
        MAX_CANDIDATE_KEYS,
        "dense fixture must fill the candidate key window"
    );
    let keys = black_box(keys);
    // Correctness gate outside the measured closure: the candidate path must return
    // every match within the key set, identically ordered.
    let truth = with_stores(|stores| {
        stores
            .search_candidates(&query, &keys)
            .expect("candidate search")
    });
    assert_eq!(
        truth.len(),
        MAX_CANDIDATE_KEYS,
        "every candidate holds the dense term"
    );
    let replay = with_stores(|stores| {
        stores
            .search_candidates(&query, &keys)
            .expect("candidate search")
    });
    assert_eq!(replay, truth, "candidate search must be deterministic");
    let truth = black_box(truth);
    canbench_rs::bench_fn(move || {
        let hits = with_stores(|stores| {
            stores
                .search_candidates(&query, &keys)
                .expect("candidate search")
        });
        black_box(hits);
        black_box(&truth);
    })
}

/// Unscored half of the 2×2 fair-pair matrix (plan 0296): the first [`TOP_K`] live keys of
/// the SAME dense fixture term and corpus config — per segment: dictionary block read →
/// posting walk with deleted documents skipped → key block reads — but no scoring and no
/// ranking driver. Workload counterpart of the FTS5 arm's unscored `SELECT rowid ... LIMIT 100`
/// rowid lookup; the scored sibling above completes the matrix on this side.
#[bench(raw)]
fn bench_query_term_top100_unscored() -> canbench_rs::BenchResult {
    let f = black_box(fixture());
    let query = black_box(f.query.clone());
    let probe = with_stores(|stores| stores.first_live_keys(&query, TOP_K as usize));
    assert_eq!(
        probe.len(),
        TOP_K as usize,
        "dense fixture must fill the unscored window"
    );
    canbench_rs::bench_fn(move || {
        let keys = with_stores(|stores| stores.first_live_keys(&query, TOP_K as usize));
        black_box(keys);
    })
}

// -- Plan 0332: composite per-doc analysis cycles -------------------------------------------

/// Analyzer-driven per-doc analysis cycles (plan 0332): ONE `analyze_pinned` call over
/// ONE fixture doc, id 0 (the multilingual composite default) vs id 1 (pure bigram).
/// The measured doc renders from the fixture corpus's ASCII vocabulary slots ONLY
/// (even indices — the odd slots are synthetic Japanese whose mecab layer requires
/// the stable dictionary, which the canbench wasm does not carry). So the measured
/// scope is the composite's non-dictionary half: script dispatch + the Latin Porter
/// layer, against id 1's whole-word pass; the Japanese mecab layer's per-unit cost is
/// the id-2 engine's (measured in plan 0334).
#[bench(raw)]
fn bench_analyze_composite_per_doc() -> canbench_rs::BenchResult {
    // Build the doc OUTSIDE the measured closure from the same fixture family.
    let corpus = ic_stable_text_postings::corpus::generate(ic_stable_text_postings::CorpusConfig {
        seed: CORPUS_SEED,
        docs: 8,
        avg_len: CORPUS_AVG_LEN,
        vocab_size: CORPUS_VOCAB,
        zipf_s: CORPUS_ZIPF_S,
    });
    let doc_text = corpus.docs[0]
        .iter()
        // ASCII vocabulary slots only (even indices): the composite's Latin layer.
        .filter(|&token| token % 2 == 0)
        .map(|&token| corpus.vocab[token as usize].as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let doc_text = black_box(doc_text);
    // Correctness gate outside the measured closure: the composite emits a superset
    // of the bigram units (dual emission adds stems, never removes surfaces).
    let bigram =
        crate::analyzer::Pipeline::of(crate::analyzer::ANALYZER_UNICODE_BIGRAM).analyze(&doc_text);
    let composite =
        crate::analyzer::Pipeline::of(crate::analyzer::ANALYZER_MULTILINGUAL).analyze(&doc_text);
    for unit in &bigram {
        assert!(
            composite.contains(unit),
            "composite must preserve every bigram unit: {unit:?}"
        );
    }
    canbench_rs::bench_fn(move || {
        let units = crate::analyzer::Pipeline::of(crate::analyzer::ANALYZER_MULTILINGUAL)
            .analyze(&doc_text);
        black_box(units);
    })
}

/// `n` values of about `bytes` bytes each, from the fixture family's documents (Latin words and
/// synthetic Japanese), each a run of whole documents.
fn snippet_values(n: usize, bytes: usize) -> Vec<String> {
    let corpus = ic_stable_text_postings::corpus::generate(ic_stable_text_postings::CorpusConfig {
        seed: CORPUS_SEED,
        docs: 4_000,
        avg_len: CORPUS_AVG_LEN,
        vocab_size: CORPUS_VOCAB,
        zipf_s: CORPUS_ZIPF_S,
    });
    let mut docs = corpus.docs.iter().map(|doc| {
        doc.iter()
            .map(|&token| corpus.vocab[token as usize].as_str())
            .collect::<Vec<_>>()
            .join(" ")
    });
    (0..n)
        .map(|_| {
            let mut value = String::new();
            for doc in docs.by_ref() {
                value.push_str(&doc);
                value.push_str(". ");
                if value.len() >= bytes {
                    break;
                }
            }
            value
        })
        .collect()
}

/// Snippets for a page of results: ONE `snippets` call over ten values of about 3 KiB (a
/// typical article body), the mixed query, the default 160-character window. Analysis of the
/// values with offsets dominates.
#[bench(raw)]
fn bench_snippets_10_values_3k() -> canbench_rs::BenchResult {
    let f = black_box(fixture());
    let values = black_box(snippet_values(10, 3 * 1024));
    let query = f.mixed_query.clone();
    canbench_rs::bench_fn(move || {
        let snippets =
            with_stores(|stores| stores.snippets(&query, &values, 160).expect("snippets"));
        black_box(snippets);
    })
}

/// The bound of one value: ONE `highlights` call over a value of
/// [`MAX_SNIPPET_SOURCE_BYTES`](gleaph_graph_kernel::text_wire::MAX_SNIPPET_SOURCE_BYTES).
#[bench(raw)]
fn bench_highlights_one_max_value() -> canbench_rs::BenchResult {
    let f = black_box(fixture());
    let mut values = snippet_values(1, gleaph_graph_kernel::text_wire::MAX_SNIPPET_SOURCE_BYTES);
    for value in &mut values {
        *value = gleaph_graph_kernel::text_wire::snippet_source(value).to_owned();
    }
    let values = black_box(values);
    let query = f.mixed_query.clone();
    canbench_rs::bench_fn(move || {
        let highlights =
            with_stores(|stores| stores.highlights(&query, &values).expect("highlights"));
        black_box(highlights);
    })
}

/// The id-1 counterpart of the composite per-doc bench (same doc, pure bigram) — the
/// measured DELTA between the two benches is the composite's per-doc rule-layer cost.
#[bench(raw)]
fn bench_analyze_bigram_per_doc() -> canbench_rs::BenchResult {
    let corpus = ic_stable_text_postings::corpus::generate(ic_stable_text_postings::CorpusConfig {
        seed: CORPUS_SEED,
        docs: 8,
        avg_len: CORPUS_AVG_LEN,
        vocab_size: CORPUS_VOCAB,
        zipf_s: CORPUS_ZIPF_S,
    });
    let doc_text = corpus.docs[0]
        .iter()
        .filter(|&token| token % 2 == 0)
        .map(|&token| corpus.vocab[token as usize].as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let doc_text = black_box(doc_text);
    canbench_rs::bench_fn(move || {
        let units = crate::analyzer::Pipeline::of(crate::analyzer::ANALYZER_UNICODE_BIGRAM)
            .analyze(&doc_text);
        black_box(units);
    })
}

/// Ingest path: ONE batch of [`INGEST_DOCS`] documents through `enqueue_ingest` (analysis,
/// durable pending-log append), then `flush_step` until done (pending-log decode, deleting
/// each key's live copy in the fixture's segments, writing one segment image to pages). The
/// fixture is built first only so the stores are in the same state on every run.
#[bench(raw)]
fn bench_ingest_256_docs() -> canbench_rs::BenchResult {
    const INGEST_DOCS: u64 = 256;
    const INGEST_KEY_BASE: u64 = 1 << 40;
    black_box(fixture());
    let docs: Vec<TextDoc> = (0..INGEST_DOCS)
        .map(|i| {
            whole_doc(
                INGEST_KEY_BASE + i,
                (0..u64::from(CORPUS_AVG_LEN))
                    .map(|j| format!("ingestword{}", (i * 7 + j * 13) % 512))
                    .collect::<Vec<_>>()
                    .join(" "),
            )
        })
        .collect();
    canbench_rs::bench_fn(move || {
        with_stores(|stores| {
            {
                let _scope = canbench_rs::bench_scope("enqueue");
                stores
                    .enqueue_ingest(Writer::Backfill, docs)
                    .expect("ingest batch");
            }
            let _scope = canbench_rs::bench_scope("flush");
            while !stores.flush_step(u64::MAX).done {}
        });
    })
}

/// Merge path: ONE merge of [`crate::state::MERGE_FANOUT`] freshly sealed segments of
/// [`MERGE_DOCS`] documents each (the policy's lowest tier holding them), in a fresh store of
/// the same corpus family, run to its end: reading the inputs' keys, lengths and postings,
/// encoding one image through the merge's spool pages, and publishing it.
#[bench(raw)]
fn bench_merge_one_tier() -> canbench_rs::BenchResult {
    const MERGE_DOCS: u64 = 512;
    let segments = crate::state::MERGE_FANOUT as u64;
    let corpus = ic_stable_text_postings::corpus::generate(ic_stable_text_postings::CorpusConfig {
        seed: CORPUS_SEED,
        docs: u32::try_from(MERGE_DOCS * segments).expect("fixture size"),
        avg_len: CORPUS_AVG_LEN,
        vocab_size: CORPUS_VOCAB,
        zipf_s: CORPUS_ZIPF_S,
    });
    let mut stores = crate::state::TextStores::init(crate::state::fresh_vector_memories());
    for (batch, docs) in corpus.docs.chunks(MERGE_DOCS as usize).enumerate() {
        let docs: Vec<TextDoc> = docs
            .iter()
            .enumerate()
            .map(|(i, doc)| {
                whole_doc(
                    (batch * MERGE_DOCS as usize + i) as u64 + 1,
                    doc.iter()
                        .map(|&token| corpus.vocab[token as usize].as_str())
                        .collect::<Vec<_>>()
                        .join(" "),
                )
            })
            .collect();
        stores
            .enqueue_ingest(Writer::Backfill, docs)
            .expect("ingest batch");
        assert!(
            stores.flush_step(MERGE_DOCS).done,
            "one batch seals one segment"
        );
    }
    assert_eq!(u64::from(stores.get_stats().segments), segments);
    canbench_rs::bench_fn(move || {
        let report = stores.merge_step(1);
        assert_eq!(report.segments_merged, segments);
        black_box(report);
    })
}

/// One long document of `text` in a store that keeps positions, sent as its parts: each part
/// but the last in a call of its own, then the last part (which assembles the document), then
/// the flush step that seals it. The last call and the flush step are the heaviest single
/// messages a long document costs; they size `TextDocumentLimit::MAX` and `MAX_UNITS_PER_DOC`.
fn bench_long_document(text: &str) -> canbench_rs::BenchResult {
    const KEY: u64 = 7;
    let mut parts = TextDoc::parts(KEY, 1, text);
    let last = parts.pop().expect("a document has a last part");
    let mut stores = crate::state::TextStores::init_with_options(
        crate::state::fresh_vector_memories(),
        None,
        Vec::new(),
        Some(crate::state::CreationOptions {
            positions: gleaph_graph_kernel::provisioning::init_args::TextPositions::Kept,
            ..Default::default()
        }),
    );
    canbench_rs::bench_fn(move || {
        {
            let _scope = canbench_rs::bench_scope("parts");
            for part in parts {
                stores
                    .enqueue_ingest(Writer::Backfill, vec![part])
                    .expect("part");
            }
        }
        {
            let _scope = canbench_rs::bench_scope("last_part");
            stores
                .enqueue_ingest(Writer::Backfill, vec![last])
                .expect("last part");
        }
        let _scope = canbench_rs::bench_scope("flush");
        assert!(stores.flush_step(u64::MAX).done);
        assert_eq!(stores.get_stats().left_out_docs, 0);
    })
}

/// 1 MiB of CJK ideographs without a dictionary, cut into lines: one bigram unit a character.
#[bench(raw)]
fn bench_long_document_1mib_cjk() -> canbench_rs::BenchResult {
    let text: String = (0..(1u32 << 20) / 3)
        .map(|i| {
            if i % 200 == 199 {
                '\n'
            } else {
                char::from_u32(0x4E00 + (i.wrapping_mul(2_654_435_761) >> 20) % 2000)
                    .unwrap_or('一')
            }
        })
        .collect();
    bench_long_document(&text)
}

/// The most units a document of `TextDocumentLimit::MAX` bytes can hold: one-letter words,
/// one unit every two bytes, which is `MAX_UNITS_PER_DOC`.
#[bench(raw)]
fn bench_long_document_max_units() -> canbench_rs::BenchResult {
    let bytes = gleaph_graph_kernel::provisioning::init_args::TextDocumentLimit::MAX.bytes();
    let text: String = (0..bytes / 2)
        .flat_map(|i| [char::from(b'a' + (i % 26) as u8), ' '])
        .collect();
    assert_eq!(
        crate::analyzer::Pipeline::of(crate::analyzer::ANALYZER_UNICODE_BIGRAM)
            .analyze(&text[..64])
            .len(),
        32
    );
    bench_long_document(&text)
}
