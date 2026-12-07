//! Unit tests for stable-state lifecycle, search parity, and guard rails. Everything
//! runs on fresh in-memory regions (`VectorMemory`) — no PocketIC involvement.

use std::collections::BTreeMap as HeapMap;
use std::sync::atomic::Ordering;

use candid::Principal;
use ic_stable_structures::Memory as _;
use ic_stable_structures::VectorMemory;

use super::*;
use crate::analyzer::{
    ANALYZER_KOREAN, ANALYZER_MECAB, ANALYZER_MULTILINGUAL, ANALYZER_UNICODE_BIGRAM,
};
use gleaph_graph_kernel::provisioning::init_args::{TextLanguage, TextStopWords};
use gleaph_graph_kernel::text_wire::MAX_SNIPPET_SOURCE_BYTES;

type TestStores = TextStores<VectorMemory>;
type TestMemories = TextMemories<VectorMemory>;

/// Fresh, independent regions (stable structures never share memories).
fn fresh_regions() -> TestMemories {
    fresh_vector_memories()
}

/// Reopens a store over clones of previously used regions (shared backing bytes).
fn reopen(regions: &TestMemories) -> TestStores {
    TestStores::init(regions.clone())
}

/// `text` as one whole document (short enough to travel in one part).
fn doc(key: u64, text: &str) -> TextDoc {
    let mut parts = TextDoc::parts(key, 0, text);
    assert_eq!(parts.len(), 1, "a test document travels whole");
    parts.remove(0)
}

/// Applies the whole pending log in one call.
fn flush_all(stores: &mut TestStores) -> FlushReport {
    let mut report = stores.flush_step(u64::MAX);
    while !report.done {
        report = stores.flush_step(u64::MAX);
    }
    report
}

/// Runs the upkeep the canister's timer would run until none remains.
fn upkeep(stores: &mut TestStores) {
    for _ in 0..10_000 {
        if !stores.background_step() {
            return;
        }
    }
    panic!("upkeep did not converge");
}

/// Exhaustive BM25 over every live posting, ordered (score desc, key asc) and truncated
/// to k — the brute-force oracle.
fn brute_force(stores: &TestStores, query: &str, k: u32) -> Vec<TextHit> {
    stores.exhaustive_search(query, k as usize)
}

fn assert_search_parity(stores: &TestStores, query: &str, k: u32) {
    let got = stores.search(query, k).expect("search ok");
    let want = brute_force(stores, query, k.min(MAX_SEARCH_K));
    assert_eq!(got, want, "parity failed for {query:?} (k={k})");
}

fn keys_of(hits: &[TextHit]) -> Vec<u64> {
    hits.iter().map(|hit| hit.key).collect()
}

/// Mixed-script corpus engineered for score ties, NFKC folding, CJK bigrams, and
/// duplicate-key updates. Fixture is built by the production analyzer only.
fn seed_corpus(stores: &mut TestStores) {
    stores
        .enqueue_ingest(
            Writer::Backfill,
            vec![
                doc(101, "the red fox"),
                doc(102, "the blue fox"),
                doc(103, "red red fox"),
                doc(104, "fox"),
                doc(105, "東京都"),
                doc(106, "東京都"),
                doc(107, "ＦＵＬＬＴＥＸＴ fulltext"),
                doc(108, "東京 tower"),
                doc(109, "ｆｏｘ"),
                doc(110, "unrelated words entirely"),
            ],
        )
        .expect("seed ingest");
    flush_all(stores);
}

#[test]
fn bm25_prefers_rare_terms_and_short_documents() {
    let mut stores = TextStores::init(fresh_regions());
    stores
        .enqueue_ingest(
            Writer::Backfill,
            vec![
                doc(1, "apple pie recipe with extra words padding the text"),
                doc(2, "apple pie"),
                doc(3, "apple cider"),
                doc(4, "apple tart"),
                doc(5, "quince jam"),
            ],
        )
        .expect("ingest");
    flush_all(&mut stores);
    // Same tf: the shorter document wins.
    let pie = stores.search("pie", 10).expect("search");
    assert_eq!(keys_of(&pie), [2, 1]);
    // One rare match outweighs one common match in documents of equal length.
    let hits = stores.search("apple quince", 10).expect("search");
    assert_eq!(hits[0].key, 5, "the rare term carries more weight");
    assert_search_parity(&stores, "apple quince pie", 10);
}

#[test]
fn search_matches_the_oracle_across_query_classes() {
    let mut stores = TextStores::init(fresh_regions());
    seed_corpus(&mut stores);

    // Pure-tie class: every "fox" posting carries tf 1 ⇒ ordering collapses to key asc.
    assert_search_parity(&stores, "fox", 10);
    // Mixed scores: doc 103's double "red" outranks the tf-1 crowd.
    assert_search_parity(&stores, "red fox", 10);
    // CJK bigrams: identical docs 105/106 tie at key asc, partial bigram doc 108 lower.
    assert_search_parity(&stores, "東京都", 10);
    assert_search_parity(&stores, "京都", 10);
    // NFKC-folded duplicates inside one document (tf 2).
    assert_search_parity(&stores, "fulltext", 10);
    // Truncation, clamping, dedupe, and misses.
    assert_search_parity(&stores, "fox", 3);
    assert_search_parity(&stores, "fox", u32::MAX);
    assert_search_parity(&stores, "fox fox FOX", 10);
    assert_search_parity(&stores, "zzz-not-present", 10);
    assert!(stores.search("", 10).expect("empty query").is_empty());
    assert!(stores.search("fox", 0).expect("k=0").is_empty());
    // Ties order by key ascending.
    let fox = stores.search("fox", 10).expect("search");
    assert!(
        fox.windows(2)
            .all(|w| (w[1].score, w[0].key) < (w[0].score, w[1].key))
    );
}

#[test]
fn unflushed_ingest_is_under_posted_until_flush_steps_apply_it() {
    let mut stores = TextStores::init(fresh_regions());
    stores
        .enqueue_ingest(
            Writer::Backfill,
            vec![doc(1, "alpha beta"), doc(2, "beta gamma")],
        )
        .expect("enqueue");

    // Lag contract: durable log holds both ops, search sees nothing yet.
    assert_eq!(stores.get_stats().pending_ops, 2);
    assert!(stores.search("beta", 10).expect("search").is_empty());
    assert!(stores.has_background_work(), "pending ops are upkeep work");

    let mut steps = 0;
    loop {
        let report = stores.flush_step(1);
        steps += 1;
        if report.done {
            break;
        }
    }
    assert_eq!(steps, 2, "one op per bounded step, closing report included");
    assert_eq!(stores.search("beta", 10).expect("search").len(), 2);
    assert_eq!(
        stores.get_stats().segments,
        2,
        "each step seals one segment"
    );
}

#[test]
fn pending_ops_seal_in_fifo_order_and_the_last_op_per_key_wins() {
    let mut stores = TextStores::init(fresh_regions());
    stores
        .enqueue_ingest(Writer::Backfill, vec![doc(1, "apple")])
        .expect("op0");
    stores
        .enqueue_ingest(Writer::Backfill, vec![doc(2, "bread")])
        .expect("op1");
    stores
        .enqueue_delete(Writer::Backfill, vec![1])
        .expect("op2");
    stores
        .enqueue_ingest(Writer::Backfill, vec![doc(3, "cherry")])
        .expect("op3");
    assert_eq!(stores.get_stats().pending_ops, 4);

    // One op per step exposes the exact application order.
    let report = stores.flush_step(1);
    assert_eq!((report.drained_ops, report.done), (1, false));
    assert_eq!(stores.search("apple", 10).unwrap().len(), 1, "op0 first");
    stores.flush_step(1);
    assert_eq!(stores.search("bread", 10).unwrap().len(), 1);
    stores.flush_step(1);
    assert!(
        stores.search("apple", 10).unwrap().is_empty(),
        "op2 deletes k1 exactly when reached"
    );
    let stats = stores.get_stats();
    assert_eq!(
        (stats.segments, stats.tombstoned_docs),
        (2, 1),
        "a delete-only step seals no segment"
    );
    let report = stores.flush_step(u64::MAX);
    assert_eq!((report.drained_ops, report.done), (1, true));
    assert_eq!(stores.search("cherry", 10).unwrap().len(), 1);

    // Within one step, the last op of each key decides what is sealed.
    stores
        .enqueue_ingest(Writer::Backfill, vec![doc(5, "first"), doc(6, "kept")])
        .expect("ingest");
    stores
        .enqueue_ingest(Writer::Backfill, vec![doc(5, "second")])
        .expect("update");
    stores
        .enqueue_delete(Writer::Backfill, vec![6, 3])
        .expect("delete");
    flush_all(&mut stores);
    assert!(stores.search("first", 10).unwrap().is_empty());
    assert_eq!(keys_of(&stores.search("second", 10).unwrap()), [5]);
    assert!(stores.search("kept cherry", 10).unwrap().is_empty());
    let stats = stores.get_stats();
    assert_eq!(
        (stats.segments, stats.ndocs),
        (4, 2),
        "keys 2 and 5 are live"
    );
}

#[test]
fn updates_and_deletes_hide_old_copies_and_merges_drop_them() {
    let mut stores = TextStores::init(fresh_regions());
    stores
        .enqueue_ingest(
            Writer::Backfill,
            vec![doc(200, "alpha beta"), doc(201, "beta")],
        )
        .expect("v1");
    flush_all(&mut stores);
    stores
        .enqueue_ingest(Writer::Backfill, vec![doc(200, "gamma")])
        .expect("v2 update");
    stores
        .enqueue_delete(Writer::Backfill, vec![201])
        .expect("delete");
    flush_all(&mut stores);

    let stats = stores.get_stats();
    assert_eq!(stats.ndocs, 1, "update keeps one live doc");
    assert_eq!(
        stats.tombstoned_docs, 2,
        "old copy and deleted doc stay until merge"
    );
    assert!(stores.search("alpha beta", 10).expect("search").is_empty());
    assert_eq!(keys_of(&stores.search("gamma", 10).unwrap()), [200]);

    // Every document of the first segment is deleted: upkeep rewrites it away.
    upkeep(&mut stores);
    let stats = stores.get_stats();
    assert_eq!(
        (stats.ndocs, stats.tombstoned_docs, stats.segments),
        (1, 0, 1)
    );
    assert_eq!(stores.index.df("beta"), 0, "merged away, not just hidden");
    assert_search_parity(&stores, "alpha beta gamma", 10);
}

#[test]
fn statistics_count_deleted_documents_until_a_merge_drops_them() {
    let mut stores = TextStores::init(fresh_regions());
    stores
        .enqueue_ingest(
            Writer::Backfill,
            vec![doc(1, "one two three"), doc(2, "four five")],
        )
        .expect("ingest");
    flush_all(&mut stores);
    let stats = stores.get_stats();
    assert_eq!((stats.ndocs, stats.total_units), (2, 5));
    // An update adds the new copy's length; the old copy's stays until a merge.
    stores
        .enqueue_ingest(Writer::Backfill, vec![doc(1, "one")])
        .expect("update");
    flush_all(&mut stores);
    let stats = stores.get_stats();
    assert_eq!(
        (stats.ndocs, stats.total_units, stats.tombstoned_docs),
        (2, 6, 1)
    );
    stores
        .enqueue_delete(Writer::Backfill, vec![2])
        .expect("delete");
    flush_all(&mut stores);
    let stats = stores.get_stats();
    assert_eq!(
        (stats.ndocs, stats.total_units, stats.tombstoned_docs),
        (1, 6, 2)
    );
    assert_search_parity(&stores, "one two four", 10);
    // The merge drops the deleted copies, and their lengths with them.
    let report = stores.merge_step(MAX_MERGES_PER_STEP);
    assert_eq!(
        (report.segments_merged, report.docs_dropped, report.done),
        (1, 2, true)
    );
    let stats = stores.get_stats();
    assert_eq!(
        (stats.ndocs, stats.total_units, stats.tombstoned_docs),
        (1, 1, 0)
    );
    assert_search_parity(&stores, "one two four", 10);
}

#[test]
fn a_full_tier_merges_into_one_segment_with_the_same_results() {
    let mut stores = TextStores::init(fresh_regions());
    for key in 0..MERGE_FANOUT as u64 {
        stores
            .enqueue_ingest(
                Writer::Backfill,
                vec![doc(key, &format!("shared word{key} tail{}", key % 3))],
            )
            .expect("ingest");
        flush_all(&mut stores);
    }
    let queries = ["shared", "word3 tail1", "tail0 tail2", "shared word7"];
    let before: Vec<Vec<TextHit>> = queries
        .iter()
        .map(|query| stores.search(query, 10).expect("search"))
        .collect();
    assert_eq!(stores.get_stats().segments, MERGE_FANOUT as u32);
    assert!(stores.has_background_work(), "a full tier is upkeep work");

    let report = stores.merge_step(1);
    assert_eq!(
        (report.segments_merged, report.docs_dropped, report.done),
        (MERGE_FANOUT as u64, 0, true)
    );
    assert_eq!(stores.get_stats().segments, 1);
    for (query, want) in queries.iter().zip(&before) {
        assert_eq!(&stores.search(query, 10).unwrap(), want, "{query:?}");
        assert_search_parity(&stores, query, 10);
    }
    assert!(!stores.has_background_work());
}

#[test]
fn segments_deletions_and_pending_ops_survive_reopen() {
    let regions = fresh_regions();
    let before = {
        let mut stores = reopen(&regions);
        stores
            .enqueue_ingest(
                Writer::Backfill,
                vec![doc(1, "red fox"), doc(2, "blue fox")],
            )
            .expect("ingest");
        stores
            .enqueue_ingest(Writer::Backfill, vec![doc(3, "red fish")])
            .expect("ingest");
        stores.flush_step(2);
        stores
            .enqueue_delete(Writer::Backfill, vec![2])
            .expect("delete");
        stores.flush_step(2);
        // An unflushed op stays in the durable log.
        stores
            .enqueue_ingest(Writer::Backfill, vec![doc(4, "blue whale")])
            .expect("pending");
        (
            stores.get_stats(),
            stores.search("red fox fish", 10).unwrap(),
        )
    };
    let (stats, hits) = before;
    assert_eq!(
        (stats.segments, stats.tombstoned_docs, stats.pending_ops),
        (2, 1, 1)
    );

    {
        let mut stores = reopen(&regions);
        assert_eq!(stores.get_stats(), stats, "registry and deletions survive");
        assert_eq!(stores.search("red fox fish", 10).unwrap(), hits);
        assert!(stores.search("blue", 10).unwrap().is_empty());
        flush_all(&mut stores);
        assert_eq!(keys_of(&stores.search("whale", 10).unwrap()), [4]);
        upkeep(&mut stores);
    }

    // The converged state reopens identically.
    let stores = reopen(&regions);
    let stats = stores.get_stats();
    assert_eq!(
        (stats.ndocs, stats.tombstoned_docs, stats.pending_ops),
        (3, 0, 0)
    );
    assert_eq!(keys_of(&stores.search("blue", 10).unwrap()), [4]);
    assert_search_parity(&stores, "red fox fish whale", 10);
}

#[test]
fn rewritten_segments_return_their_pages_for_reuse() {
    let regions = fresh_regions();
    let mut stores = reopen(&regions);
    let cycle = |stores: &mut TestStores, round: u64| {
        let docs = (0..40)
            .map(|key| {
                doc(
                    key,
                    &format!("round{} filler text for key {key}", round % 2),
                )
            })
            .collect();
        stores
            .enqueue_ingest(Writer::Backfill, docs)
            .expect("ingest");
        upkeep(stores);
    };
    for round in 0..4 {
        cycle(&mut stores, round);
    }
    let grown = regions.segments.pages.size();
    for round in 4..20 {
        cycle(&mut stores, round);
    }
    assert_eq!(
        regions.segments.pages.size(),
        grown,
        "steady rewrites reuse freed pages instead of growing the region"
    );
    assert_eq!(stores.get_stats().ndocs, 40);
}

/// A deterministic linear congruential generator, so failures reproduce.
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % bound
    }
}

/// Random ingests, deletes, bounded flushes, merges and reopens, checked after every step
/// against a model of which text each key holds.
#[test]
fn random_operations_match_a_model() {
    const WORDS: [&str; 8] = [
        "amber", "birch", "cedar", "delta", "ember", "fjord", "grove", "heath",
    ];
    let regions = fresh_regions();
    let mut stores = reopen(&regions);
    let mut rng = Lcg(0x5eed);
    // What search sees, and the ops still pending in order (`None` deletes).
    let mut applied: HeapMap<u64, String> = HeapMap::new();
    let mut pending: std::collections::VecDeque<(u64, Option<String>)> =
        std::collections::VecDeque::new();

    for step in 0..400 {
        match rng.below(10) {
            0..=3 => {
                let docs: Vec<TextDoc> = (0..=rng.below(6))
                    .map(|_| {
                        let key = rng.below(48);
                        let text: Vec<&str> = (0..=rng.below(5))
                            .map(|_| WORDS[rng.below(WORDS.len() as u64) as usize])
                            .collect();
                        doc(key, &text.join(" "))
                    })
                    .collect();
                pending.extend(docs.iter().map(|d| (d.key, Some(d.text.clone()))));
                stores
                    .enqueue_ingest(Writer::Backfill, docs)
                    .expect("ingest");
            }
            4 | 5 => {
                let keys: Vec<u64> = (0..=rng.below(4)).map(|_| rng.below(48)).collect();
                pending.extend(keys.iter().map(|&key| (key, None)));
                stores
                    .enqueue_delete(Writer::Backfill, keys)
                    .expect("delete");
            }
            6 | 7 => {
                let max_ops = 1 + rng.below(4);
                let report = stores.flush_step(max_ops);
                for _ in 0..report.drained_ops {
                    match pending.pop_front().expect("model has the op") {
                        (key, Some(text)) => applied.insert(key, text),
                        (key, None) => applied.remove(&key),
                    };
                }
            }
            8 => {
                // A merge stops after a few pieces of work and goes on in later steps, across
                // reopens, ingests and deletes.
                let answers = rng.below(4) as u32;
                MERGE_ANSWERS.with(|left| left.set(Some(answers)));
                stores.merge_step(1 + rng.below(3) as u32);
                MERGE_ANSWERS.with(|left| left.set(None));
            }
            _ => stores = reopen(&regions),
        }

        let stats = stores.get_stats();
        assert_eq!(stats.ndocs, applied.len() as u64, "step {step}");
        assert_eq!(stats.pending_ops, pending.len() as u64, "step {step}");
        for word in WORDS {
            let all = brute_force(&stores, word, u32::MAX);
            let mut found = keys_of(&all);
            found.sort_unstable();
            let want: Vec<u64> = applied
                .iter()
                .filter(|(_, text)| text.split(' ').any(|w| w == word))
                .map(|(&key, _)| key)
                .collect();
            assert_eq!(found, want, "step {step}, {word:?}");
            let mut walked = stores.first_live_keys(word, usize::MAX);
            walked.sort_unstable();
            assert_eq!(walked, want, "unscored walk, step {step}, {word:?}");
            assert_eq!(
                stores.first_live_keys(word, 2).len(),
                want.len().min(2),
                "the walk stops at its limit"
            );
        }
        let query = format!(
            "{} {}",
            WORDS[rng.below(WORDS.len() as u64) as usize],
            WORDS[rng.below(WORDS.len() as u64) as usize]
        );
        assert_search_parity(&stores, &query, 1 + rng.below(12) as u32);
        let candidates: Vec<u64> = (0..48).filter(|_| rng.below(3) == 0).collect();
        assert_eq!(
            stores.search_candidates(&query, &candidates).unwrap(),
            brute_force_candidates(&stores, &query, &candidates),
            "step {step}, {query:?}"
        );
    }

    flush_all(&mut stores);
    upkeep(&mut stores);
    assert_eq!(
        stores.get_stats().tombstoned_docs,
        0,
        "upkeep drops what it can"
    );
}

#[test]
fn preflight_rejections_leave_the_pending_log_untouched() {
    let mut stores = TextStores::init(fresh_regions());
    stores
        .enqueue_ingest(Writer::Backfill, vec![doc(1, "kept")])
        .expect("baseline append");

    let mut oversized = doc(3, "fine");
    oversized.text = "x".repeat(MAX_TEXT_PART_BYTES + 1);
    oversized.part.document_bytes = oversized.text.len() as u64;
    let err = stores
        .enqueue_ingest(Writer::Backfill, vec![doc(2, "fine"), oversized])
        .expect_err("a part over MAX_TEXT_PART_BYTES must reject the whole batch");
    assert!(matches!(err, TextWriteError::Invalid(_)), "{err}");

    let mut misplaced = doc(4, "fine");
    misplaced.part.index = 1;
    let err = stores
        .enqueue_ingest(Writer::Backfill, vec![doc(2, "fine"), misplaced])
        .expect_err("a part past its count must reject the whole batch");
    assert!(matches!(err, TextWriteError::Invalid(_)), "{err}");

    let big_batch: Vec<TextDoc> = (0..=MAX_DOCS_PER_INGEST)
        .map(|i| doc(i as u64, "tiny"))
        .collect();
    let err = stores
        .enqueue_ingest(Writer::Backfill, big_batch)
        .expect_err("oversized batch must reject");
    assert!(err.to_string().contains("MAX_DOCS_PER_INGEST"), "{err}");

    // The baseline op survives untouched; no partial appends occurred.
    assert_eq!(stores.get_stats().pending_ops, 1);
    flush_all(&mut stores);
    assert_search_parity(&stores, "kept", 10);

    let err = stores
        .enqueue_delete(Writer::Backfill, (0..=MAX_KEYS_PER_DELETE as u64).collect())
        .expect_err("oversized delete batch must reject");
    assert!(err.to_string().contains("MAX_KEYS_PER_DELETE"), "{err}");
    assert_eq!(stores.get_stats().pending_ops, 0);
}

/// Space-separated words `w0 w1 ...` past one part, ending in `last`: no word straddles a cut,
/// so its parts analyze to exactly what the whole text would.
fn words_past_one_part(last: &str) -> (String, usize) {
    let mut words: Vec<String> = (0..).map(|i| format!("w{i}")).take(60_000).collect();
    words.push(last.to_owned());
    let text = words.join(" ");
    assert!(
        text.len() > MAX_TEXT_PART_BYTES,
        "the text needs several parts"
    );
    (text, words.len())
}

fn positional_stores() -> TestStores {
    TextStores::init_with_options(
        fresh_regions(),
        Some(ANALYZER_UNICODE_BIGRAM),
        Vec::new(),
        Some(CreationOptions {
            positions: TextPositions::Kept,
            ..Default::default()
        }),
    )
}

/// The words around the first cut of `text`: a phrase that spans two parts.
fn phrase_across_the_first_cut(text: &str) -> String {
    let first = gleaph_graph_kernel::text_wire::split_document(text)
        .next()
        .expect("a first part");
    let before = first
        .split_whitespace()
        .last()
        .expect("a word before the cut");
    let after = text[first.len()..]
        .split_whitespace()
        .next()
        .expect("a word after the cut");
    format!("{before} {after}")
}

#[test]
fn a_document_in_parts_is_indexed_whole_once_its_last_part_arrives() {
    let mut stores = positional_stores();
    let (text, words) = words_past_one_part("quokka");
    let parts = TextDoc::parts(7, 42, &text);
    assert!(parts.len() > 1);
    let last = parts.len() - 1;
    for (at, part) in parts.into_iter().enumerate() {
        stores
            .enqueue_ingest(Writer::Backfill, vec![part])
            .expect("a part in sequence");
        let stats = stores.get_stats();
        if at < last {
            assert_eq!(stats.pending_ops, 0, "earlier parts only stage");
            assert_eq!(stats.staged_docs, 1);
        } else {
            assert_eq!(stats.pending_ops, 1, "the last part completes the document");
            assert_eq!(stats.staged_docs, 0);
        }
    }
    flush_all(&mut stores);
    let stats = stores.get_stats();
    assert_eq!(stats.ndocs, 1);
    assert_eq!(
        stats.total_units, words as u64,
        "its length is the whole length"
    );
    assert_eq!(stores.search("quokka", 10).expect("search")[0].key, 7);
    // Positions continue across the cut: a phrase spanning two parts matches.
    let phrase = phrase_across_the_first_cut(&text);
    let hits = stores.search_phrase(&phrase, 10).expect("phrase");
    assert_eq!(
        hits.iter().map(|hit| hit.key).collect::<Vec<_>>(),
        [7],
        "{phrase}"
    );
    let unordered: String = phrase.split(' ').rev().collect::<Vec<_>>().join(" ");
    assert!(
        stores
            .search_phrase(&unordered, 10)
            .expect("phrase")
            .is_empty()
    );
}

#[test]
fn parts_in_one_call_and_parts_across_calls_index_alike() {
    let (text, _) = words_past_one_part("numbat");
    let mut one_call = positional_stores();
    one_call
        .enqueue_ingest(Writer::Backfill, TextDoc::parts(7, 1, &text))
        .expect("every part in one call");
    let mut across = positional_stores();
    for part in TextDoc::parts(7, 1, &text) {
        across
            .enqueue_ingest(Writer::Backfill, vec![part])
            .expect("a part per call");
    }
    flush_all(&mut one_call);
    flush_all(&mut across);
    assert_eq!(one_call.get_stats(), across.get_stats());
    assert_eq!(
        one_call.search("numbat w5", 10).expect("search"),
        across.search("numbat w5", 10).expect("search")
    );
}

#[test]
fn a_part_out_of_sequence_is_refused_and_part_0_starts_afresh() {
    let mut stores = positional_stores();
    let (text, _) = words_past_one_part("quokka");
    let parts = TextDoc::parts(7, 1, &text);
    let other_value = TextDoc::parts(7, 2, &text);

    // A later part with nothing before it.
    let err = stores
        .enqueue_ingest(Writer::Backfill, vec![parts[1].clone()])
        .expect_err("part 1 needs part 0");
    assert_eq!(err, TextWriteError::PartOutOfSequence { key: 7 });

    stores
        .enqueue_ingest(Writer::Backfill, vec![parts[0].clone()])
        .expect("part 0");
    // Another value's part does not follow this value's part 0, and the refusal changes nothing.
    let err = stores
        .enqueue_ingest(
            Writer::Backfill,
            vec![doc(8, "fine"), other_value[1].clone()],
        )
        .expect_err("another value's part");
    assert_eq!(err, TextWriteError::PartOutOfSequence { key: 7 });
    assert_eq!(stores.get_stats().pending_ops, 0);
    // Another writer's parts of the same key are staged apart.
    let err = stores
        .enqueue_ingest(
            Writer::Caller(Principal::management_canister()),
            vec![parts[1].clone()],
        )
        .expect_err("another writer's part 1 needs its own part 0");
    assert_eq!(err, TextWriteError::PartOutOfSequence { key: 7 });

    // Sending the document again from part 0 succeeds, and the abandoned part is dropped.
    stores
        .enqueue_ingest(Writer::Backfill, other_value)
        .expect("the whole value again");
    let stats = stores.get_stats();
    assert_eq!((stats.pending_ops, stats.staged_docs), (1, 0));

    // A delete drops a staged value too.
    stores
        .enqueue_ingest(Writer::Backfill, vec![parts[0].clone()])
        .expect("part 0");
    stores
        .enqueue_delete(Writer::Backfill, vec![7])
        .expect("delete");
    assert_eq!(stores.get_stats().staged_docs, 0);
}

#[test]
fn a_document_longer_than_the_index_takes_is_left_out_and_counted() {
    let mut stores = TextStores::init_with_options(
        fresh_regions(),
        None,
        Vec::new(),
        Some(CreationOptions {
            document_limit: TextDocumentLimit::new(64).expect("in range"),
            ..Default::default()
        }),
    );
    stores
        .enqueue_ingest(Writer::Backfill, vec![doc(1, "wombat"), doc(2, "platypus")])
        .expect("short values");
    flush_all(&mut stores);
    // A longer value of key 1 leaves the index, earlier value and all; key 2 is untouched.
    let long = format!("wombat {}", "x ".repeat(64));
    stores
        .enqueue_ingest(Writer::Backfill, vec![doc(1, &long), doc(3, "numbat")])
        .expect("a long value is left out, not refused");
    flush_all(&mut stores);
    assert!(stores.search("wombat", 10).expect("search").is_empty());
    assert_eq!(stores.search("platypus", 10).expect("search").len(), 1);
    assert_eq!(stores.search("numbat", 10).expect("search").len(), 1);
    let stats = stores.get_stats();
    assert_eq!(stats.left_out_docs, 1);
    assert_eq!(stats.ndocs, 2);

    // A document too long for any index travels as its length alone, and is left out too.
    let over = "x".repeat(TextDocumentLimit::MAX.bytes() as usize + 1);
    stores
        .enqueue_ingest(Writer::Backfill, TextDoc::parts(2, 0, &over))
        .expect("left out");
    flush_all(&mut stores);
    assert!(stores.search("platypus", 10).expect("search").is_empty());
    assert_eq!(stores.get_stats().left_out_docs, 2);
}

#[test]
fn a_flush_step_stops_at_its_units_budget() {
    let mut stores = TextStores::init(fresh_regions());
    stores
        .enqueue_ingest(
            Writer::Backfill,
            vec![
                doc(1, "a b c"),
                doc(2, "d e f"),
                doc(3, "g h i"),
                doc(4, "j"),
            ],
        )
        .expect("ingest");
    // The first op is always taken, even past the budget.
    let first = stores.flush_within(u64::MAX, 1);
    assert_eq!((first.drained_ops, first.done), (1, false));
    // Three units and three more would pass five: the second op waits for the next step.
    let second = stores.flush_within(u64::MAX, 5);
    assert_eq!((second.drained_ops, second.done), (1, false));
    let rest = stores.flush_within(u64::MAX, 4);
    assert_eq!((rest.drained_ops, rest.done), (2, true));
    assert_eq!(stores.get_stats().ndocs, 4);
}

#[test]
fn search_guards_fail_closed() {
    let mut stores = TextStores::init(fresh_regions());
    seed_corpus(&mut stores);

    let long_query = " ".repeat(MAX_QUERY_BYTES + 1);
    let err = stores.search(&long_query, 10).expect_err("oversized query");
    assert!(err.contains("MAX_QUERY_BYTES"), "{err}");

    // k clamps instead of erroring; results stay driver-canonical.
    let hits = stores.search("fox", u32::MAX).expect("clamped search");
    assert!(hits.len() <= MAX_SEARCH_K as usize);
    assert_search_parity(&stores, "fox", MAX_SEARCH_K);
}

#[test]
fn phrase_search_needs_positions_and_survives_reopen() {
    let regions = fresh_regions();
    let mut stores = TextStores::init_with_options(
        regions.clone(),
        Some(ANALYZER_MULTILINGUAL),
        Vec::new(),
        Some(CreationOptions {
            positions: TextPositions::Kept,
            ..Default::default()
        }),
    );
    stores
        .enqueue_ingest(
            Writer::Backfill,
            vec![
                doc(1, "the quick brown fox"),
                doc(2, "brown quick the fox"),
                doc(3, "全文検索の位置情報"),
                doc(4, "位置情報の全文検索"),
            ],
        )
        .expect("ingest");
    flush_all(&mut stores);
    let phrase = |stores: &TestStores, query: &str| {
        let mut keys = keys_of(&stores.search_phrase(query, 10).expect("phrase search"));
        keys.sort_unstable();
        keys
    };
    assert_eq!(phrase(&stores, "Quick brown"), [1]);
    assert_eq!(phrase(&stores, "検索の位置"), [3]);
    assert_eq!(phrase(&stores, "全文検索"), [3, 4]);
    assert_eq!(phrase(&stores, "fox brown"), Vec::<u64>::new());
    assert_eq!(stores.search_phrase("quick", 0), Ok(Vec::new()));

    let reopened = TextStores::init_with_options(regions, None, Vec::new(), None);
    assert_eq!(phrase(&reopened, "Quick brown"), [1]);

    // Candidates restrict which documents rank, under the same key contract as terms.
    let candidates = |keys: &[u64]| {
        let mut keys = keys_of(
            &stores
                .search_phrase_candidates("全文検索", keys)
                .expect("candidate phrase search"),
        );
        keys.sort_unstable();
        keys
    };
    assert_eq!(candidates(&[1, 4, 9]), [4]);
    assert_eq!(candidates(&[]), Vec::<u64>::new());
    assert!(
        stores
            .search_phrase_candidates("全文検索", &[4, 3])
            .is_err()
    );

    let mut plain = TextStores::init(fresh_regions());
    seed_corpus(&mut plain);
    let err = plain
        .search_phrase("quick brown", 10)
        .expect_err("no positions");
    assert!(err.contains("WITH POSITIONS"), "{err}");
    let err = plain
        .search_phrase_candidates("quick brown", &[1])
        .expect_err("no positions");
    assert!(err.contains("WITH POSITIONS"), "{err}");
}

/// An index language adds stems: a query word finds its inflections, a phrase still matches
/// the words as written, and the language is pinned like the analyzer.
#[test]
fn a_language_matches_inflections_and_is_pinned() {
    let english = CreationOptions {
        positions: TextPositions::Kept,
        words: Words::stemmed(TextLanguage::English),
        ..Default::default()
    };
    let regions = fresh_regions();
    let mut stores = TextStores::init_with_options(
        regions.clone(),
        Some(ANALYZER_MULTILINGUAL),
        Vec::new(),
        Some(english),
    );
    stores
        .enqueue_ingest(
            Writer::Backfill,
            vec![
                doc(1, "running dogs"),
                doc(2, "a dog runs"),
                doc(3, "cats sleep"),
            ],
        )
        .expect("ingest");
    flush_all(&mut stores);
    let mut keys = keys_of(&stores.search("run", 10).expect("search"));
    keys.sort_unstable();
    assert_eq!(keys, [1, 2]);
    assert_eq!(
        keys_of(&stores.search_phrase("running dogs", 10).expect("phrase")),
        [1]
    );
    assert_eq!(
        keys_of(&stores.search_phrase("run dog", 10).expect("phrase")),
        Vec::<u64>::new()
    );

    let reopened = TextStores::init_with_options(regions.clone(), None, Vec::new(), None);
    assert_eq!(
        keys_of(&reopened.search("dog", 10).expect("search")).len(),
        2
    );
    let mismatch = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        TextStores::init_with_options(
            regions,
            None,
            Vec::new(),
            Some(CreationOptions {
                words: Words::stemmed(TextLanguage::German),
                ..english
            }),
        )
    }));
    assert!(
        mismatch.is_err(),
        "a different language must not reopen the index"
    );

    // Without a language, words match only as written.
    let mut plain =
        TextStores::init_with_analyzer(fresh_regions(), Some(ANALYZER_MULTILINGUAL), Vec::new());
    plain
        .enqueue_ingest(Writer::Backfill, vec![doc(1, "running dogs")])
        .expect("ingest");
    flush_all(&mut plain);
    assert_eq!(plain.search("run", 10), Ok(Vec::new()));
}

/// An index without its language's stop words neither stores nor searches them: a query of
/// them alone finds nothing, a phrase across one matches any word in its place, and the
/// choice is pinned like the language.
#[test]
fn dropped_stop_words_are_left_out_of_documents_and_queries() {
    let dropping = CreationOptions {
        positions: TextPositions::Kept,
        words: Words::new(TextLanguage::English, TextStopWords::Dropped).expect("a language"),
        ..Default::default()
    };
    let regions = fresh_regions();
    let mut stores = TextStores::init_with_options(
        regions.clone(),
        Some(ANALYZER_MULTILINGUAL),
        Vec::new(),
        Some(dropping),
    );
    stores
        .enqueue_ingest(
            Writer::Backfill,
            vec![
                doc(1, "the theory of everything"),
                doc(2, "a theory for everything"),
                doc(3, "theory everything"),
                doc(4, "the cat"),
            ],
        )
        .expect("ingest");
    flush_all(&mut stores);
    assert_eq!(stores.search("the", 10), Ok(Vec::new()));
    assert_eq!(keys_of(&stores.search("the cat", 10).expect("search")), [4]);
    let mut keys = keys_of(
        &stores
            .search_phrase("theory of everything", 10)
            .expect("phrase"),
    );
    keys.sort_unstable();
    assert_eq!(keys, [1, 2]);
    assert_eq!(
        keys_of(
            &stores
                .search_phrase("theory everything", 10)
                .expect("phrase")
        ),
        [3]
    );

    let mismatch = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        TextStores::init_with_options(
            regions,
            None,
            Vec::new(),
            Some(CreationOptions {
                words: Words::stemmed(TextLanguage::English),
                ..dropping
            }),
        )
    }));
    assert!(
        mismatch.is_err(),
        "keeping stop words must not reopen an index that drops them"
    );
}

#[test]
fn quoted_runs_in_a_term_query_are_required_phrases() {
    let mut stores = TextStores::init_with_options(
        fresh_regions(),
        Some(ANALYZER_MULTILINGUAL),
        Vec::new(),
        Some(CreationOptions {
            positions: TextPositions::Kept,
            ..Default::default()
        }),
    );
    stores
        .enqueue_ingest(
            Writer::Backfill,
            vec![
                doc(1, "the quick brown fox"),
                doc(2, "brown quick the fox"),
                doc(3, "quick brown dogs and a lazy cat"),
                doc(4, "全文検索の位置情報"),
            ],
        )
        .expect("ingest");
    flush_all(&mut stores);
    let ranked = |query: &str| keys_of(&stores.search(query, 10).expect("search"));
    // Unquoted words match any of them; a quoted run must hold in order.
    assert_eq!(ranked("quick brown").len(), 3);
    let mut phrase = ranked("\"quick brown\"");
    phrase.sort_unstable();
    assert_eq!(phrase, [1, 3]);
    // Words outside the quotes only rank: `fox` lifts 1 above 3 and admits nothing.
    assert_eq!(ranked("\"quick brown\" fox"), [1, 3]);
    assert_eq!(ranked("\"quick brown\" cat"), [3, 1]);
    // Every phrase must hold.
    assert_eq!(ranked("\"quick brown\" \"lazy cat\""), [3]);
    assert_eq!(ranked("\"検索の位置\""), [4]);
    // Empty quotes and an unclosed quote are punctuation.
    assert_eq!(ranked("\"\" quick brown").len(), 3);
    assert_eq!(ranked("quick \"brown").len(), 3);
    // The candidate form filters the same way.
    let candidates = keys_of(
        &stores
            .search_candidates("\"quick brown\" fox", &[1, 2, 4])
            .expect("candidates"),
    );
    assert_eq!(candidates, [1]);

    // Without positions, quotes are punctuation: a quoted run ranks by its words.
    let mut plain = TextStores::init(fresh_regions());
    seed_corpus(&mut plain);
    assert_eq!(
        plain.search("\"quick brown\"", 10).expect("words"),
        plain.search("quick brown", 10).expect("words")
    );
    assert_eq!(
        keys_of(
            &plain
                .search_candidates("\"quick brown\" fox", &[1, 2, 4])
                .expect("words")
        ),
        keys_of(
            &plain
                .search_candidates("quick brown fox", &[1, 2, 4])
                .expect("words")
        )
    );
    assert!(plain.search("\"\" fox", 10).is_ok());
    assert!(plain.search("fox \"", 10).is_ok());
}

#[test]
fn star_and_tilde_expand_words_across_segments() {
    let mut stores = TextStores::init_with_options(
        fresh_regions(),
        Some(ANALYZER_MULTILINGUAL),
        Vec::new(),
        Some(CreationOptions {
            positions: TextPositions::Kept,
            ..Default::default()
        }),
    );
    stores
        .enqueue_ingest(
            Writer::Backfill,
            vec![doc(1, "a graph database"), doc(2, "datasets of graphs")],
        )
        .expect("ingest");
    flush_all(&mut stores);
    stores
        .enqueue_ingest(
            Writer::Backfill,
            vec![doc(3, "東京タワーの夜景"), doc(4, "data")],
        )
        .expect("ingest");
    flush_all(&mut stores);
    let ranked = |query: &str| {
        let mut keys = keys_of(&stores.search(query, 10).expect("search"));
        keys.sort_unstable();
        keys
    };
    // A prefix reaches every segment's words that start with it, and no other.
    assert_eq!(ranked("data*"), [1, 2, 4]);
    assert_eq!(ranked("databa*"), [1]);
    assert_eq!(ranked("databa"), [] as [u64; 0]);
    // A typo finds the nearest words; `~0` forgives none.
    assert_eq!(ranked("databse~"), [1]);
    assert_eq!(ranked("grahp~1"), [1]);
    assert_eq!(ranked("databse~0"), [] as [u64; 0]);
    // A CJK run continues from its last character.
    assert_eq!(ranked("東京タ*"), [3]);
    // Operators outside quotes add to a phrase query's score; inside they are punctuation.
    assert_eq!(ranked("\"graph database\" datase~"), [1]);
    assert_eq!(ranked("\"data*\""), [4]);
    // The candidate form expands the same way.
    let candidates = keys_of(
        &stores
            .search_candidates("data*", &[2, 3])
            .expect("candidates"),
    );
    assert_eq!(candidates, [2]);
}

#[test]
fn applied_pending_ops_return_their_runs_to_the_arena() {
    // Each enqueued op takes an arena run; once applied it is freed and the next op reuses it,
    // so a log that keeps cycling leaves the arena where the first cycle took it.
    let mut stores = TextStores::init(fresh_regions());
    seed_corpus(&mut stores);
    let cycle = |stores: &mut TestStores| {
        stores
            .enqueue_delete(Writer::Backfill, (1_000..1_100).collect())
            .expect("delete batch");
        flush_all(stores);
    };
    cycle(&mut stores);
    let high_water = stores.arena.high_water();
    for _ in 0..5 {
        cycle(&mut stores);
    }
    assert_eq!(stores.arena.high_water(), high_water);
}

#[test]
fn layout_validation_rejects_foreign_bytes_fail_closed() {
    let regions = fresh_regions();

    // Foreign-but-decodable meta (wrong magic/version) must trap on open.
    {
        let mut foreign = Cell::init(regions.meta.clone(), TextMeta::default());
        foreign.set(TextMeta {
            magic: MAGIC ^ 1,
            ..TextMeta::default()
        });
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reopen(&regions)));
    assert!(result.is_err(), "foreign layout bytes must fail closed");

    // An unknown layout version must also trap loudly rather than misread region bytes.
    {
        let mut stale = Cell::init(regions.meta.clone(), TextMeta::default());
        stale.set(TextMeta {
            layout_version: LAYOUT_VERSION - 1,
            ..TextMeta::default()
        });
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reopen(&regions)));
    assert!(result.is_err(), "stale layout version must fail closed");
}

#[test]
fn controller_round_trip_and_anonymous_sentinel() {
    let regions = fresh_regions();
    let controller = Principal::from_slice(&[7, 7, 7]);
    {
        let mut stores = reopen(&regions);
        assert_eq!(
            stores.controller(),
            Principal::anonymous(),
            "unset controller defaults to the deny-all sentinel"
        );
        stores.set_controller(Some(controller));
    }
    // The configured principal survives reopen.
    assert_eq!(reopen(&regions).controller(), controller);
}

#[test]
fn writer_shard_attach_repoints_rejects_conflicts_and_survives_reopen() {
    let regions = fresh_regions();
    let shard_a = Principal::from_slice(&[1, 1, 1]);
    let shard_b = Principal::from_slice(&[2, 2, 2]);
    let shard_a_moved = Principal::from_slice(&[3, 3, 3]);
    {
        let mut stores = reopen(&regions);
        assert!(
            !stores.is_writer_shard(&shard_a),
            "no writer is attached on a fresh canister"
        );
        assert!(
            stores
                .attach_writer_shard(0, Principal::anonymous())
                .is_err(),
            "anonymous is never a writer"
        );

        stores
            .attach_writer_shard(0, shard_a)
            .expect("attach shard 0");
        stores
            .attach_writer_shard(0, shard_a)
            .expect("exact repeat is idempotent");
        stores
            .attach_writer_shard(1, shard_b)
            .expect("attach shard 1");
        assert!(stores.is_writer_shard(&shard_a) && stores.is_writer_shard(&shard_b));

        // One canister writes for exactly one shard; the rejection leaves both rows intact.
        assert!(stores.attach_writer_shard(1, shard_a).is_err());
        assert!(stores.is_writer_shard(&shard_a) && stores.is_writer_shard(&shard_b));

        // Re-attaching shard 0 to a new canister replaces its previous writer only.
        stores
            .attach_writer_shard(0, shard_a_moved)
            .expect("re-point shard 0");
        assert!(!stores.is_writer_shard(&shard_a));
        assert!(stores.is_writer_shard(&shard_a_moved) && stores.is_writer_shard(&shard_b));
    }
    // The writer set is durable (region 19).
    let reopened = reopen(&regions);
    assert!(reopened.is_writer_shard(&shard_a_moved) && reopened.is_writer_shard(&shard_b));
    assert!(!reopened.is_writer_shard(&shard_a));
}

#[test]
fn writer_shard_detach_removes_only_that_shard_and_survives_reopen() {
    let regions = fresh_regions();
    let shard_a = Principal::from_slice(&[1, 1, 1]);
    let shard_b = Principal::from_slice(&[2, 2, 2]);
    {
        let mut stores = reopen(&regions);
        stores
            .attach_writer_shard(0, shard_a)
            .expect("attach shard 0");
        stores
            .attach_writer_shard(1, shard_b)
            .expect("attach shard 1");

        stores.detach_writer_shard(0);
        assert!(
            !stores.is_writer_shard(&shard_a),
            "detached shard is rejected"
        );
        assert!(
            stores.is_writer_shard(&shard_b),
            "sibling shard keeps writing"
        );

        // Idempotent: a shard with no attached writer, and an unknown shard, are no-ops.
        stores.detach_writer_shard(0);
        stores.detach_writer_shard(7);
        assert!(stores.is_writer_shard(&shard_b));
    }
    // The removal is durable (region 19), and the freed canister can be attached again.
    let mut reopened = reopen(&regions);
    assert!(!reopened.is_writer_shard(&shard_a));
    assert!(reopened.is_writer_shard(&shard_b));
    reopened
        .attach_writer_shard(0, shard_a)
        .expect("re-registered shard re-attaches");
    assert!(reopened.is_writer_shard(&shard_a));
}

#[test]
fn dict_relay_caller_round_trip_and_anonymous_sentinel() {
    let regions = fresh_regions();
    let provision = Principal::from_slice(&[9, 9, 9]);
    {
        let mut stores = reopen(&regions);
        assert_eq!(
            stores.dict_relay_caller(),
            Principal::anonymous(),
            "unset relay caller defaults to the deny-all sentinel (plan 0335 §5-2 fail-closed)"
        );
        stores.set_dict_relay_caller(Some(provision));
    }
    // The configured relay caller survives reopen (durable cell, region 18).
    assert_eq!(reopen(&regions).dict_relay_caller(), provision);
    // None resets to the deny-all sentinel.
    let mut stores = reopen(&regions);
    stores.set_dict_relay_caller(None);
    assert_eq!(stores.dict_relay_caller(), Principal::anonymous());
}

// -- Analyzer-2 dictionary lifecycle (plan 0331) ---------------------------------------------

/// The MPD container bytes (the region-16 payload; the digest is over THESE
/// bytes), built from the four MeCab-format images under the gitignored
/// `pocket-ic-tests/resources/mecrab/`, or `None` when the fetch hasn't run — tests
/// needing the dictionary SKIP loudly; the E2E fetch helper is fail-closed.
fn mecab_container() -> Option<Vec<u8>> {
    let dir = std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../pocket-ic-tests/resources/mecrab"
    ));
    let names = ["sys.dic", "unk.dic", "matrix.bin", "char.bin"];
    let mut images: Vec<(String, Vec<u8>)> = Vec::new();
    for n in names {
        images.push((n.to_string(), std::fs::read(dir.join(n)).ok()?));
    }
    morph_dict::container::build(&images).ok()
}

fn upload_all(stores: &mut TestStores, bytes: &[u8]) -> u64 {
    for chunk in bytes.chunks(MAX_DICT_CHUNK_BYTES) {
        stores
            .upload_dict_chunk(chunk.to_vec(), None)
            .expect("chunk");
    }
    bytes.len() as u64
}

#[test]
fn analyzer2_dict_upload_finalize_and_gates() {
    let Some(raw) = mecab_container() else {
        eprintln!("SKIPPED (ipadic dictionary not fetched; see pocket-ic-tests resources)");
        return;
    };
    let regions = fresh_regions();
    let clone_regions = || regions.clone();
    let mut stores = TextStores::init_with_analyzer(
        clone_regions(),
        Some(ANALYZER_MECAB),
        vec![DictKind::Japanese],
    );

    // Plan 0343 follow-up: a post-upgrade reopen carries NO install-arg selection
    // (heap statics do not survive upgrade, `post_upgrade` reads no args), so the
    // empty selection must reopen against the persisted kinds instead of trapping.
    let _reopened = TextStores::init_with_analyzer(clone_regions(), None, Vec::new());

    // Pre-finalize fail-closed gates.
    assert!(
        stores
            .enqueue_ingest(Writer::Backfill, vec![doc(1, "走った")])
            .is_err(),
        "ingest must hold until finalize"
    );
    assert!(
        stores.search("走る", 10).is_err(),
        "search must hold until finalize"
    );
    let status = stores.dict_status();
    assert_eq!(status.state, DictState::Absent);
    assert_eq!(status.digest, None);
    assert_eq!(status.len, 0);

    // Finalize without any chunks rejects.
    assert!(stores.finalize_dict_upload(1, None).is_err());

    // Oversized chunk rejects without mutation.
    assert!(
        stores
            .upload_dict_chunk(vec![0u8; MAX_DICT_CHUNK_BYTES + 1], None)
            .is_err()
    );
    assert_eq!(stores.dict_status().state, DictState::Absent);

    // Upload + wrong digest rejects WITHOUT touching state.
    upload_all(&mut stores, &raw);
    let uploading = stores.dict_status();
    assert_eq!(uploading.state, DictState::Uploading);
    assert_eq!(uploading.len, raw.len() as u64);
    assert_eq!(uploading.digest, None, "digest pins only at finalize");
    let expected = xxh3_128(&raw);
    assert!(stores.finalize_dict_upload(expected ^ 1, None).is_err());
    assert_eq!(stores.dict_status().state, DictState::Uploading);

    // Correct digest finalizes idempotently.
    let first = stores
        .finalize_dict_upload(expected, None)
        .expect("finalize");
    assert_eq!(first.state, DictState::Finalized);
    assert_eq!(first.digest, Some(expected));
    assert_eq!(first.len, raw.len() as u64);
    let replay = stores.finalize_dict_upload(expected, None).expect("replay");
    assert_eq!(first, replay, "exact finalize replay is a no-op");

    // Post-finalize upload and post-finalize re-finalize (other digest) reject.
    assert!(stores.upload_dict_chunk(vec![1; 16], None).is_err());

    // The pinned tokenizer is resident: recall works engine-side.
    let units = Pipeline::of(ANALYZER_MECAB).analyze("昨日、公園を全力で走った。");
    assert!(
        units.contains(&"走る".to_string()),
        "lemma recall: {units:?}"
    );

    // Reopen rebuilds the tokenizer eagerly from the finalized region.
    let mut reopened =
        TextStores::init_with_analyzer(regions, Some(ANALYZER_MECAB), vec![DictKind::Japanese]);
    assert!(crate::analyzer_mecab::dictionary_loaded());
    let hits = reopened.search("走った", 10).expect("post-reopen search");
    // (no documents ingested — the assertion is that analysis did not trap)
    assert!(hits.is_empty());
    assert!(
        reopened
            .enqueue_ingest(Writer::Backfill, vec![doc(1, "走った")])
            .is_ok()
    );
    flush_all(&mut reopened);
    let hits = reopened.search("走る", 10).expect("recall search");
    assert_eq!(hits.len(), 1, "走った doc recalls under query 走る");
    assert_eq!(hits[0].key, 1);
}

#[test]
fn analyzer1_rejects_dict_upload_and_search_serves_without_dictionary() {
    let mut stores = TextStores::init(fresh_regions());
    assert!(
        stores.upload_dict_chunk(vec![1; 16], None).is_err(),
        "analyzer-1 index rejects dictionary upload"
    );
    assert!(stores.finalize_dict_upload(1, None).is_err());
    // Analyzer 1 never needs the dictionary.
    stores
        .enqueue_ingest(Writer::Backfill, vec![doc(1, "hello")])
        .expect("ingest");
    assert!(stores.search("hello", 10).is_ok());
}

// -- Plan 0332: the multilingual composite (id 0) shares the dictionary machinery -------

#[test]
fn init_rejects_unregistered_analyzer_id() {
    // Plan 0341 registers id 3 (ANALYZER_KOREAN); the first unregistered id is now 4.
    let result = std::panic::catch_unwind(|| {
        TextStores::init_with_analyzer(fresh_regions(), Some(ANALYZER_KOREAN + 1), Vec::new())
    });
    assert!(
        result.is_err(),
        "analyzer id 4 is unregistered and must fail the open"
    );
    // Id 3 opens (fresh regions carry no dictionary, so no rebind is attempted).
    TextStores::init_with_analyzer(fresh_regions(), Some(ANALYZER_KOREAN), Vec::new());
}

#[test]
fn analyzer0_dict_gates_and_composite_recall() {
    let Some(raw) = mecab_container() else {
        eprintln!("SKIPPED (ipadic dictionary not fetched; see pocket-ic-tests resources)");
        return;
    };
    let regions = fresh_regions();
    let clone_regions = || regions.clone();
    let mut stores = TextStores::init_with_analyzer(
        clone_regions(),
        Some(ANALYZER_MULTILINGUAL),
        vec![DictKind::Japanese],
    );

    // Pre-finalize fail-closed gates (the DICT_REQUIRED gate covers id 0).
    assert!(
        stores
            .enqueue_ingest(Writer::Backfill, vec![doc(1, "학교에서")])
            .is_err(),
        "id-0 ingest must hold until finalize"
    );
    assert!(
        stores.search("학교", 10).is_err(),
        "id-0 search must hold until finalize"
    );
    // Dictionary upload accepted for id 0 (the plan 0332 widening).
    upload_all(&mut stores, &raw);
    let expected = xxh3_128(&raw);
    let finalized = stores
        .finalize_dict_upload(expected, None)
        .expect("finalize");
    assert_eq!(finalized.state, DictState::Finalized);

    // Post-finalize: composite recall across the layers through the engine search.
    stores
        .enqueue_ingest(Writer::Backfill, vec![doc(1, "running fast")])
        .expect("latin ingest");
    stores
        .enqueue_ingest(Writer::Backfill, vec![doc(2, "학교에서 공부")])
        .expect("hangul ingest");
    stores
        .enqueue_ingest(Writer::Backfill, vec![doc(3, "数据库 应用")])
        .expect("han ingest");
    flush_all(&mut stores);
    // Latin word recall: without an index language a word matches as written.
    let hits = stores.search("running", 10).expect("word recall");
    assert_eq!(hits.len(), 1, "running doc recalls under running");
    assert_eq!(hits[0].key, 1);
    // Hangul 조사 recall.
    let hits = stores.search("학교", 10).expect("josa recall");
    assert_eq!(hits.len(), 1, "학교에서 doc recalls under 학교 (조사 stem)");
    assert_eq!(hits[0].key, 2);
    // Pure-Han bigram recall.
    let hits = stores.search("数据", 10).expect("bigram recall");
    assert_eq!(hits.len(), 1, "数据库 doc recalls under the bigram 数据");
    assert_eq!(hits[0].key, 3);

    // Reopen rebuilds the resident dictionary eagerly for id 0 (the plan 0332
    // open-rebind widening) and the composite analysis works post-reopen.
    let mut reopened = TextStores::init_with_analyzer(
        regions,
        Some(ANALYZER_MULTILINGUAL),
        vec![DictKind::Japanese],
    );
    assert!(crate::analyzer_mecab::dictionary_loaded());
    assert!(
        reopened
            .enqueue_ingest(Writer::Backfill, vec![doc(4, "走った")])
            .is_ok()
    );
    flush_all(&mut reopened);
    let hits = reopened.search("走る", 10).expect("mecab-layer recall");
    assert_eq!(
        hits.len(),
        1,
        "composite mecab layer: 走った doc recalls under 走る"
    );
    assert_eq!(hits[0].key, 4);
}

// -- Plan 0342: framed streaming decode (per-frame immediate decode, no region 17) --------

/// Reads `len` bytes from a region at offset 0 (mirrors the raw upload append).
fn read_region(region: &VectorMemory, len: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(len as usize);
    let mut buf = vec![0u8; MAX_DICT_CHUNK_BYTES];
    let mut pos = 0u64;
    while pos < len {
        let take = ((len - pos) as usize).min(MAX_DICT_CHUNK_BYTES);
        region.read(pos, &mut buf[..take]);
        out.extend_from_slice(&buf[..take]);
        pos += take as u64;
    }
    out
}

/// Splits `raw` into N INDEPENDENT zstd frames (level 19, the catalog artifact level), each
/// ≤ [`MAX_DICT_COMPRESSED_CHUNK_BYTES`] compressed, using the plan's ADAPTIVE slice-to-cap
/// recipe (grow a raw window until the frame's compressed size would exceed the cap, then emit
/// the largest window that fit). Returns the frames. `None` when the dictionary resources
/// haven't been fetched (skip-loudly, like `mecab_container`).
fn framed_container(raw: &[u8]) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    let mut start = 0usize;
    while start < raw.len() {
        // Grow the raw window (doubling) until the frame's compressed size would exceed the
        // cap, then emit the largest window that fit. Resets per frame so each frame is as
        // large as the local compressibility allows (minimizes cross-slice context loss).
        let mut window = 1usize;
        let mut best_end = start;
        let mut best_frame = None;
        loop {
            let end = (start + window).min(raw.len());
            let frame =
                zstd::stream::encode_all(&raw[start..end], 19).expect("zstd level-19 encode");
            if frame.len() > MAX_DICT_COMPRESSED_CHUNK_BYTES {
                break;
            }
            best_end = end;
            best_frame = Some(frame);
            if end == raw.len() {
                break;
            }
            window *= 2;
        }
        let frame = best_frame.expect("at least one window fits");
        frames.push(frame);
        start = best_end;
    }
    frames
}

/// Uploads `frames` (each an independent zstd frame) through the framed path, returning the
/// final raw offset. Each frame's digest is computed as `xxh3_128` over its bytes.
fn upload_frames(stores: &mut TestStores, frames: &[Vec<u8>], raw_len: u64) -> u64 {
    let mut received = 0u64;
    for frame in frames {
        received = stores
            .upload_dict_chunk(
                frame.clone(),
                Some(CompressedDictUpload {
                    frame_digest: xxh3_128(frame),
                    raw_len,
                }),
            )
            .expect("framed chunk");
    }
    received
}

/// Cached `(raw container, framed container)` fixture type.
type DictFixture = (Vec<u8>, Vec<Vec<u8>>);

static DICT_FIXTURE: std::sync::OnceLock<Option<DictFixture>> = std::sync::OnceLock::new();

/// Cached `(raw container, framed container)` fixture, or `None` when the dictionary
/// resources haven't been fetched (skip-loudly). Cached so the expensive level-19 frame
/// split runs once per process, not once per test.
fn dict_fixture() -> Option<&'static DictFixture> {
    DICT_FIXTURE
        .get_or_init(|| {
            let raw = mecab_container()?;
            let frames = framed_container(&raw);
            Some((raw, frames))
        })
        .as_ref()
}

/// Store-level framed round trip (plan 0342 headline): relay frames → per-frame immediate
/// decode into region 16 → framed finalize → the region-16 end state is byte-equal to the
/// raw-upload path AND the pinned analyzer recalls. Uses the plan's per-frame record shape.
#[test]
fn framed_round_trip_matches_raw_end_state() {
    let Some((raw, frames)) = dict_fixture() else {
        eprintln!("SKIPPED (ipadic dictionary not fetched; see pocket-ic-tests resources)");
        return;
    };
    assert!(
        frames.len() >= 2,
        "framed container must split into multiple independent frames, got {}",
        frames.len()
    );
    let raw_digest = xxh3_128(raw);
    let regions = fresh_regions();
    let mut stores =
        TextStores::init_with_analyzer(regions, Some(ANALYZER_MECAB), vec![DictKind::Japanese]);

    // Framed relay: one frame per call, each with its own digest.
    let received = upload_frames(&mut stores, frames, raw.len() as u64);
    assert_eq!(
        received,
        raw.len() as u64,
        "raw offset accumulates to the container length"
    );
    let status = stores.dict_status();
    assert_eq!(status.state, DictState::Uploading);
    assert_eq!(
        status.len,
        raw.len() as u64,
        "len is the cumulative raw offset during Uploading"
    );

    // Framed finalize: the accumulated raw digest + the declared raw length.
    let finalized = stores
        .finalize_dict_upload(
            raw_digest,
            Some(CompressedDictFinalize {
                raw_digest,
                raw_len: raw.len() as u64,
            }),
        )
        .expect("framed finalize");
    assert_eq!(finalized.state, DictState::Finalized);
    assert_eq!(finalized.digest, Some(raw_digest));
    assert_eq!(finalized.len, raw.len() as u64);

    // Region-16 end state is byte-equal to the raw path's (the headline assertion).
    let region16 = read_region(&stores.dict_region, raw.len() as u64);
    assert_eq!(
        region16.as_slice(),
        raw.as_slice(),
        "framed end state equals the raw container"
    );

    // The pinned analyzer recalls: the end state is engine-identical to raw upload.
    let units = Pipeline::of(ANALYZER_MECAB).analyze("昨日、公園を全力で走った。");
    assert!(
        units.contains(&"走る".to_string()),
        "lemma recall: {units:?}"
    );

    // Exact replay is an idempotent no-op (same raw digest).
    let replay = stores
        .finalize_dict_upload(
            raw_digest,
            Some(CompressedDictFinalize {
                raw_digest,
                raw_len: raw.len() as u64,
            }),
        )
        .expect("replay");
    assert_eq!(replay, finalized, "exact framed re-finalize is a no-op");

    // Post-finalize uploads reject in both modes.
    assert!(stores.upload_dict_chunk(vec![1; 16], None).is_err());
    assert!(
        stores
            .upload_dict_chunk(
                vec![1; 16],
                Some(CompressedDictUpload {
                    frame_digest: 16,
                    raw_len: raw.len() as u64
                }),
            )
            .is_err()
    );
}

/// A frame whose digest does not match its received bytes rejects THAT call with NO
/// mutation — region 16 and meta are untouched (the plan-0342 fail-closed posture).
#[test]
fn frame_digest_mismatch_rejects_without_state_change() {
    let Some((raw, frames)) = dict_fixture() else {
        eprintln!("SKIPPED (ipadic dictionary not fetched; see pocket-ic-tests resources)");
        return;
    };
    let regions = fresh_regions();
    let mut stores =
        TextStores::init_with_analyzer(regions, Some(ANALYZER_MECAB), vec![DictKind::Japanese]);
    // Upload the first frame validly, then a frame with a WRONG digest.
    upload_frames(&mut stores, &frames[..1], raw.len() as u64);
    let before = stores.dict_status();
    let before_region_size = stores.dict_region.size();
    let err = stores
        .upload_dict_chunk(
            frames[1].clone(),
            Some(CompressedDictUpload {
                frame_digest: xxh3_128(&frames[1]) ^ 1,
                raw_len: raw.len() as u64,
            }),
        )
        .expect_err("frame digest mismatch must reject");
    assert!(err.contains("frame digest mismatch"), "unexpected: {err}");
    let after = stores.dict_status();
    assert_eq!(after.state, DictState::Uploading);
    assert_eq!(
        after.len, before.len,
        "meta untouched by the rejected frame (cumulative raw offset unchanged)"
    );
    assert_eq!(
        stores.dict_region.size(),
        before_region_size,
        "region 16 untouched by the rejected frame"
    );
}

/// A corrupt-but-decodable frame (its digest matches the received bytes, so the per-frame
/// check passes) decodes to WRONG bytes — caught fail-closed at finalize by the final raw
/// digest pin (zstd frames carry no content checksum).
#[test]
fn corrupt_but_decodable_frame_caught_by_final_raw_digest() {
    let Some((raw, frames)) = dict_fixture() else {
        eprintln!("SKIPPED (ipadic dictionary not fetched; see pocket-ic-tests resources)");
        return;
    };
    // Build a corrupt-but-decodable frame deterministically: decode frame 2, flip one raw
    // byte, re-encode as a NEW valid frame (level 19). It decodes to the SAME length but
    // WRONG bytes, and its digest differs from the original — so the per-frame check passes
    // (the new digest matches the received bytes) and the finalize's accumulated raw digest
    // over region 16 catches the wrong bytes.
    let mut decoder = ruzstd::StreamingDecoder::new(&frames[2][..]).expect("decode frame 2");
    let mut raw2 = Vec::new();
    let mut buf = vec![0u8; MAX_DICT_CHUNK_BYTES];
    loop {
        let n = decoder.read(&mut buf).expect("frame 2 decode read");
        if n == 0 {
            break;
        }
        raw2.extend_from_slice(&buf[..n]);
    }
    let flip = raw2.len() / 2;
    raw2[flip] ^= 0xFF;
    let corrupt = zstd::stream::encode_all(&raw2[..], 19).expect("re-encode corrupt frame");
    let corrupt_digest = xxh3_128(&corrupt);
    let regions = fresh_regions();
    let mut stores =
        TextStores::init_with_analyzer(regions, Some(ANALYZER_MECAB), vec![DictKind::Japanese]);
    // Upload ALL frames except frame 2, then the corrupt frame 2, so the accumulated raw
    // offset reaches raw.len() and the finalize reaches the digest check (the corrupt frame
    // decodes to the same length, so the length gate passes).
    for (i, frame) in frames.iter().enumerate() {
        if i == 2 {
            continue;
        }
        stores
            .upload_dict_chunk(
                frame.clone(),
                Some(CompressedDictUpload {
                    frame_digest: xxh3_128(frame),
                    raw_len: raw.len() as u64,
                }),
            )
            .expect("frame upload");
    }
    let received = stores
        .upload_dict_chunk(
            corrupt.clone(),
            Some(CompressedDictUpload {
                frame_digest: corrupt_digest,
                raw_len: raw.len() as u64,
            }),
        )
        .expect("corrupt frame decodes and appends");
    assert_eq!(
        received,
        raw.len() as u64,
        "all frames (incl. the corrupt one) reach raw.len()"
    );
    // Finalize with the TRUE raw digest: the accumulated raw digest over region 16 (with the
    // corrupt frame's wrong bytes) differs → reject.
    let err = stores
        .finalize_dict_upload(
            xxh3_128(raw),
            Some(CompressedDictFinalize {
                raw_digest: xxh3_128(raw),
                raw_len: raw.len() as u64,
            }),
        )
        .expect_err("corrupt-but-decodable frame must fail the final raw digest");
    assert!(
        err.contains("accumulated raw digest mismatch"),
        "unexpected: {err}"
    );
    assert_eq!(
        stores.dict_status().state,
        DictState::Uploading,
        "TextMeta stays non-Finalized"
    );
}

/// A truncated frame sequence (finalize with the last frame missing) is rejected at finalize
/// by the raw-length gate (the final truncation gate).
#[test]
fn truncated_frame_sequence_rejected_at_finalize() {
    let Some((raw, frames)) = dict_fixture() else {
        eprintln!("SKIPPED (ipadic dictionary not fetched; see pocket-ic-tests resources)");
        return;
    };
    let regions = fresh_regions();
    let mut stores =
        TextStores::init_with_analyzer(regions, Some(ANALYZER_MECAB), vec![DictKind::Japanese]);
    // Upload all but the last frame.
    upload_frames(&mut stores, &frames[..frames.len() - 1], raw.len() as u64);
    let err = stores
        .finalize_dict_upload(
            xxh3_128(raw),
            Some(CompressedDictFinalize {
                raw_digest: xxh3_128(raw),
                raw_len: raw.len() as u64,
            }),
        )
        .expect_err("truncated frame sequence must fail the raw-length gate");
    assert!(err.contains("truncated"), "unexpected: {err}");
    assert_eq!(
        stores.dict_status().state,
        DictState::Uploading,
        "TextMeta stays non-Finalized"
    );
}

/// A bomb overrun ACROSS frames: the total decoded size across all frames exceeds the
/// declared `raw_len`, rejected at finalize by the raw-length gate.
#[test]
fn bomb_overrun_across_frames_rejected() {
    let Some((raw, frames)) = dict_fixture() else {
        eprintln!("SKIPPED (ipadic dictionary not fetched; see pocket-ic-tests resources)");
        return;
    };
    let regions = fresh_regions();
    let mut stores =
        TextStores::init_with_analyzer(regions, Some(ANALYZER_MECAB), vec![DictKind::Japanese]);
    upload_frames(&mut stores, frames, raw.len() as u64);
    // Declare a raw_len SMALLER than the actual total: the cumulative raw offset exceeds it.
    let too_small = raw.len() as u64 - 1;
    let err = stores
        .finalize_dict_upload(
            xxh3_128(raw),
            Some(CompressedDictFinalize {
                raw_digest: xxh3_128(raw),
                raw_len: too_small,
            }),
        )
        .expect_err("bomb overrun across frames must fail the raw-length gate");
    assert!(
        err.contains("exceeds the declared raw length"),
        "unexpected: {err}"
    );
    assert_eq!(
        stores.dict_status().state,
        DictState::Uploading,
        "TextMeta stays non-Finalized"
    );
}

/// Retry semantics (plan 0342): after a failed finalize the framed progress resets (region
/// 16 + frame counter), so a re-stream from frame 0 reaches Finalized. An exact finalize
/// replay is a no-op.
#[test]
fn retry_after_failed_finalize_re_streams_from_frame_0() {
    let Some((raw, frames)) = dict_fixture() else {
        eprintln!("SKIPPED (ipadic dictionary not fetched; see pocket-ic-tests resources)");
        return;
    };
    let raw_digest = xxh3_128(raw);
    let regions = fresh_regions();
    let mut stores =
        TextStores::init_with_analyzer(regions, Some(ANALYZER_MECAB), vec![DictKind::Japanese]);
    upload_frames(&mut stores, frames, raw.len() as u64);
    // Finalize with a WRONG raw digest → reject AND reset the framed progress.
    let err = stores
        .finalize_dict_upload(
            raw_digest ^ 1,
            Some(CompressedDictFinalize {
                raw_digest: raw_digest ^ 1,
                raw_len: raw.len() as u64,
            }),
        )
        .expect_err("wrong raw digest must reject");
    assert!(
        err.contains("accumulated raw digest mismatch"),
        "unexpected: {err}"
    );
    let reset = stores.dict_status();
    assert_eq!(reset.state, DictState::Uploading);
    assert_eq!(
        reset.len, 0,
        "framed progress resets (cumulative raw offset 0) so a retry re-streams from frame 0"
    );
    // Re-stream from frame 0 → Finalized.
    upload_frames(&mut stores, frames, raw.len() as u64);
    let finalized = stores
        .finalize_dict_upload(
            raw_digest,
            Some(CompressedDictFinalize {
                raw_digest,
                raw_len: raw.len() as u64,
            }),
        )
        .expect("re-stream finalize");
    assert_eq!(finalized.state, DictState::Finalized);
    // Exact replay is a no-op.
    let replay = stores
        .finalize_dict_upload(
            raw_digest,
            Some(CompressedDictFinalize {
                raw_digest,
                raw_len: raw.len() as u64,
            }),
        )
        .expect("replay");
    assert_eq!(replay, finalized);
}

/// Framed-mode gates: oversized frame rejects without mutation; a frame at the shared cap
/// is accepted; mode mixing (raw after framed, framed after raw) rejects symmetrically.
#[test]
fn framed_mode_gates() {
    let Some((raw, frames)) = dict_fixture() else {
        eprintln!("SKIPPED (ipadic dictionary not fetched; see pocket-ic-tests resources)");
        return;
    };
    // Oversized frame rejects without mutation.
    {
        let regions = fresh_regions();
        let mut stores =
            TextStores::init_with_analyzer(regions, Some(ANALYZER_MECAB), vec![DictKind::Japanese]);
        let oversized = vec![0u8; MAX_DICT_COMPRESSED_CHUNK_BYTES + 1];
        assert!(
            stores
                .upload_dict_chunk(
                    oversized,
                    Some(CompressedDictUpload {
                        frame_digest: 0,
                        raw_len: raw.len() as u64
                    }),
                )
                .is_err()
        );
        assert_eq!(stores.dict_status().state, DictState::Absent);
        // A valid frame is accepted (decode is a per-call concern).
        let len = stores
            .upload_dict_chunk(
                frames[0].clone(),
                Some(CompressedDictUpload {
                    frame_digest: xxh3_128(&frames[0]),
                    raw_len: raw.len() as u64,
                }),
            )
            .expect("valid frame accepted");
        assert!(len > 0, "a real frame decodes to non-empty raw bytes");
        // Mode mixing: a raw chunk after framed staging rejects.
        assert!(stores.upload_dict_chunk(vec![1; 16], None).is_err());
    }
    // Raw-then-framed mixing rejects symmetrically.
    {
        let regions = fresh_regions();
        let mut stores =
            TextStores::init_with_analyzer(regions, Some(ANALYZER_MECAB), vec![DictKind::Japanese]);
        stores
            .upload_dict_chunk(vec![1; 16], None)
            .expect("raw chunk");
        assert!(
            stores
                .upload_dict_chunk(
                    frames[0].clone(),
                    Some(CompressedDictUpload {
                        frame_digest: xxh3_128(&frames[0]),
                        raw_len: raw.len() as u64,
                    }),
                )
                .is_err()
        );
        // Raw finalize over a raw-staged dictionary is still fine (regression).
        // (No full raw upload here — the raw path is covered by the 0331/0332 tests.)
    }
}

// -- Plan 0342: transient-heap peak measurement (per-frame decode) -----------------------

static MEASURE_ALLOCATED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static MEASURE_PEAK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

struct Counting;

unsafe impl std::alloc::GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        let ptr = unsafe { std::alloc::System.alloc(layout) };
        if !ptr.is_null() {
            let cur = MEASURE_ALLOCATED.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            MEASURE_PEAK.fetch_max(cur, Ordering::Relaxed);
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        unsafe { std::alloc::System.dealloc(ptr, layout) };
        MEASURE_ALLOCATED.fetch_sub(layout.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static MEASURE_GLOBAL: Counting = Counting;

/// Transient-heap peak of ONE framed upload call (decode of a single frame) against the
/// real container (plan 0342 gate: the per-call decode transient is bounded — one frame's
/// ruzstd decode window + one read window — NOT the full container; the single-call
/// decompression budget spike is dissolved). Runs under the process-global counting
/// allocator, so it must run in isolation for a clean measurement:
///
/// ```sh
/// cargo test -p text-canister --lib -- --ignored --test-threads=1 \
///   framed_upload_decode_heap_peak --nocapture
/// ```
///
/// The printed decomposition separates the PRODUCTION-relevant transient (one frame's
/// decode window + the received frame arg) from the test-harness region backing
/// (`VectorMemory` keeps regions on the heap; production region 16 is stable memory).
#[test]
#[ignore = "heap-peak measurement: run alone via --ignored --test-threads=1 (global counting allocator)"]
fn framed_upload_decode_heap_peak() {
    let Some((raw, frames)) = dict_fixture() else {
        eprintln!("SKIPPED (ipadic dictionary not fetched; see pocket-ic-tests resources)");
        return;
    };
    let regions = fresh_regions();
    let mut stores =
        TextStores::init_with_analyzer(regions, Some(ANALYZER_MECAB), vec![DictKind::Japanese]);
    // Upload all but the last frame so the measured call is the LAST frame's decode (the
    // largest raw offset, exercising the region-16 grow path).
    upload_frames(&mut stores, &frames[..frames.len() - 1], raw.len() as u64);
    let last = frames.last().expect("at least one frame");
    let last_digest = xxh3_128(last);

    // Measured window: the last upload call alone (baseline = live bytes at entry; the
    // held `raw` and `frames` vectors are excluded by the delta).
    let baseline = MEASURE_ALLOCATED.load(Ordering::Relaxed);
    MEASURE_PEAK.store(baseline, Ordering::Relaxed);
    let received = stores
        .upload_dict_chunk(
            last.clone(),
            Some(CompressedDictUpload {
                frame_digest: last_digest,
                raw_len: raw.len() as u64,
            }),
        )
        .expect("last frame upload");
    assert_eq!(received, raw.len() as u64);
    let peak = MEASURE_PEAK.load(Ordering::Relaxed);
    let transient = peak - baseline;

    // Region 16 grows by the last frame's raw slice inside the measured window; production
    // backs it with stable memory, so the production-relevant transient excludes it.
    let region16_backing = last.len();
    let decode_transient = transient.saturating_sub(region16_backing);

    let mb = |b: usize| b as f64 / (1024.0 * 1024.0);
    println!(
        "plan-0342 framed upload decode: frame={:.1}MB compressed raw-slice={:.1}MB \
         upload_transient_total={:.1}MB (test region-16 heap backing {:.1}MB) \
         production_relevant_transient={:.1}MB (one frame's ruzstd decode window + the \
         received frame arg)",
        mb(last.len()),
        mb(region16_backing),
        mb(transient),
        mb(region16_backing),
        mb(decode_transient),
    );
    // The gate: the per-call decode transient is bounded (one frame's window), far below
    // the 0331 675 MB eager-decode peak and the old single-finalize spike.
    assert!(
        decode_transient < 32 * 1024 * 1024,
        "per-frame decode transient {decode_transient} bytes must stay bounded"
    );

    // Post-measurement sanity: the end state still byte-equals the raw container.
    let region16 = read_region(&stores.dict_region, raw.len() as u64);
    assert_eq!(
        region16.as_slice(),
        raw.as_slice(),
        "region-16 end state equals the raw container"
    );
}

/// Plan 0342 gate: artifact size delta on the REAL container basis. The framed artifact
/// (N independent zstd frames, level 19, adaptive slice-to-cap) is slightly larger than a
/// single-frame encode of the same raw container (cross-slice context loss). The plan
/// expects +0.62% (10,968,491 B vs 10,900,552 B); record the actual. Prints the per-frame
/// sizes and the delta; asserts the delta is small (< 2%) so the framing stays cheap.
#[test]
fn framed_artifact_size_delta_on_real_container() {
    let Some((raw, frames)) = dict_fixture() else {
        eprintln!("SKIPPED (ipadic dictionary not fetched; see pocket-ic-tests resources)");
        return;
    };
    let framed_total: usize = frames.iter().map(Vec::len).sum();
    let single = zstd::stream::encode_all(&raw[..], 19).expect("zstd level-19 single-frame encode");
    let delta = framed_total as f64 / single.len() as f64 - 1.0;
    println!(
        "plan-0342 artifact size delta: raw={} B, single-frame={} B, framed_total={} B ({} frames: {:?}), delta=+{:.2}%",
        raw.len(),
        single.len(),
        framed_total,
        frames.len(),
        frames.iter().map(Vec::len).collect::<Vec<_>>(),
        delta * 100.0,
    );
    assert!(
        delta < 0.02,
        "framed artifact is {:.2}% larger than single-frame — exceeds the expected small delta",
        delta * 100.0
    );
}

/// Plan 0342 gate: per-frame DECOMPRESSION cost, measured natively (pure ruzstd decode of
/// one frame — no region append, no re-hash). The plan expects ~1/6 of the old 4.81B
/// single-finalize spike ≈ 850M wasm cycles/call; the PocketIC first-frame upload call
/// (which adds the small first-frame re-hash) is the wasm-cycle proxy, this is the pure
/// decode. Prints the decode time per frame; asserts the decode is bounded (a single frame
/// decodes in well under a second natively).
#[test]
fn framed_decode_cycles_per_frame() {
    let Some((_raw, frames)) = dict_fixture() else {
        eprintln!("SKIPPED (ipadic dictionary not fetched; see pocket-ic-tests resources)");
        return;
    };
    let mut total = std::time::Duration::ZERO;
    let mut max = std::time::Duration::ZERO;
    for frame in frames {
        let start = std::time::Instant::now();
        let mut decoder =
            ruzstd::StreamingDecoder::new(&frame[..]).expect("frame decodes as a valid zstd frame");
        let mut buf = vec![0u8; MAX_DICT_CHUNK_BYTES];
        loop {
            let n = decoder.read(&mut buf).expect("frame decode read");
            if n == 0 {
                break;
            }
        }
        let elapsed = start.elapsed();
        total += elapsed;
        max = max.max(elapsed);
    }
    println!(
        "plan-0342 per-frame decode (native, pure ruzstd): {} frames, total {:.1} ms, max {:.1} ms, avg {:.1} ms",
        frames.len(),
        total.as_secs_f64() * 1000.0,
        max.as_secs_f64() * 1000.0,
        (total / frames.len() as u32).as_secs_f64() * 1000.0,
    );
    assert!(
        max < std::time::Duration::from_secs(1),
        "a single frame decode took {max:?} natively — unexpectedly slow"
    );
}

// ════════════════════════════════════════════════════════════════════════════════
// Candidate-scoped retrieval (plan 0344)
// ════════════════════════════════════════════════════════════════════════════════

/// Restricted oracle: brute-force scores over live docs, then keep only hits whose
/// key is in the candidate set. `search_candidates` must equal this exactly.
fn brute_force_candidates(stores: &TestStores, query: &str, keys: &[u64]) -> Vec<TextHit> {
    let full = brute_force(stores, query, u32::MAX);
    full.into_iter()
        .filter(|hit| keys.contains(&hit.key))
        .collect()
}

#[test]
fn search_candidates_matches_restricted_oracle() {
    let mut stores = TestStores::init(fresh_regions());
    seed_corpus(&mut stores);
    for (query, keys) in [
        ("fox", vec![101, 102, 103, 104]),
        ("fox", vec![101, 104]),
        ("fox", vec![110]),
        ("fox", vec![101, 102, 999]),
        ("red fox", vec![101, 102, 103]),
        ("東京都", vec![105, 106, 108]),
        ("fulltext", vec![107]),
        ("nomatchterm", vec![101, 102]),
        ("fox", vec![]),
        ("fox", vec![999]),
    ] {
        let got = stores
            .search_candidates(query, &keys)
            .expect("candidates ok");
        let want = brute_force_candidates(&stores, query, &keys);
        assert_eq!(
            got, want,
            "candidate parity failed for {query:?} keys={keys:?}"
        );
        assert!(
            got.iter().all(|hit| keys.contains(&hit.key)),
            "every hit must be a requested key"
        );
    }
}

#[test]
fn search_candidates_excludes_tombstoned_candidates() {
    let mut stores = TestStores::init(fresh_regions());
    seed_corpus(&mut stores);
    stores
        .enqueue_delete(Writer::Backfill, vec![101])
        .expect("delete");
    flush_all(&mut stores);
    let got = stores
        .search_candidates("fox", &[101, 102, 103])
        .expect("candidates ok");
    assert!(
        got.iter().all(|hit| hit.key != 101),
        "tombstoned candidate must not surface, got: {got:?}"
    );
    assert_eq!(
        got,
        brute_force_candidates(&stores, "fox", &[101, 102, 103])
    );
}

#[test]
fn search_candidates_rejects_bad_bounds() {
    let mut stores = TestStores::init(fresh_regions());
    seed_corpus(&mut stores);
    assert!(stores.search_candidates("fox", &[102, 101]).is_err());
    assert!(stores.search_candidates("fox", &[101, 101]).is_err());
    assert!(
        stores
            .search_candidates(&"q".repeat(MAX_QUERY_BYTES + 1), &[101])
            .is_err()
    );
    let too_many: Vec<u64> = (0..=MAX_CANDIDATE_KEYS as u64).collect();
    assert!(stores.search_candidates("fox", &too_many).is_err());
    // Boundary: exactly MAX_CANDIDATE_KEYS ascending keys are admitted; corpus keys
    // inside the range still score (parity with the restricted oracle).
    let at_cap: Vec<u64> = (0..MAX_CANDIDATE_KEYS as u64).collect();
    let got = stores.search_candidates("fox", &at_cap).expect("cap ok");
    assert_eq!(got, brute_force_candidates(&stores, "fox", &at_cap));
}

#[test]
fn snippets_mark_the_rare_words_of_the_query_and_highlights_mark_them_all() {
    let mut stores = TextStores::init_with_options(
        fresh_regions(),
        Some(ANALYZER_MULTILINGUAL),
        Vec::new(),
        None,
    );
    let common = "the search engine ranks documents. ".repeat(4);
    let docs: Vec<TextDoc> = (1..=20)
        .map(|key| doc(key, &format!("{common}rust {key}")))
        .chain([doc(21, "zebras are rare")])
        .collect();
    stores
        .enqueue_ingest(Writer::Backfill, docs)
        .expect("ingest");
    flush_all(&mut stores);
    let value = format!("{common}A zebra grazes. Zebras run with the engine.");
    // `zebras` is in one document, `engine` in twenty: the window goes to the zebras.
    let snippets = stores
        .snippets("engine zebras", std::slice::from_ref(&value), 40)
        .expect("snippets");
    let [snippet] = snippets.as_slice() else {
        panic!("one snippet per value");
    };
    assert!(snippet.text.contains("Zebras"), "{}", snippet.text);
    let marked: Vec<String> = snippet
        .highlights
        .iter()
        .map(|span| {
            snippet
                .text
                .chars()
                .skip(span.start as usize)
                .take((span.end - span.start) as usize)
                .collect()
        })
        .collect();
    assert!(marked.contains(&"Zebras".to_owned()), "{marked:?}");
    let all = stores
        .highlights("engine zebras", &[value.clone(), "nothing here".to_owned()])
        .expect("highlights");
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].len(), 6, "five engines and one zebras");
    assert!(all[1].is_empty());
    // The bounds fail closed before any analysis.
    let too_long = "x".repeat(MAX_QUERY_BYTES + 1);
    assert!(
        stores
            .snippets(&too_long, std::slice::from_ref(&value), 40)
            .is_err()
    );
    let many = vec![
        "y".repeat(MAX_SNIPPET_SOURCE_BYTES);
        MAX_SNIPPET_CALL_BYTES / MAX_SNIPPET_SOURCE_BYTES + 1
    ];
    assert!(stores.highlights("y", &many).is_err());
    // A long value is read up to its first MAX_SNIPPET_SOURCE_BYTES.
    let long = format!("{}zebras", "a ".repeat(MAX_SNIPPET_SOURCE_BYTES));
    assert!(stores.highlights("zebras", &[long]).expect("long")[0].is_empty());
}
