//! Unit tests for stable-state lifecycle, search parity, and guard rails. Everything
//! runs on fresh in-memory regions (`VectorMemory`) — no PocketIC involvement.

use std::sync::atomic::Ordering;

use candid::Principal;
use ic_stable_structures::Memory as _;
use ic_stable_structures::VectorMemory;

use super::*;
use concorde_index::{Scorer as _, docid_block};

type TestStores = TextStores<VectorMemory>;
type TestMemories = TextMemories<VectorMemory>;

/// Fresh, independent regions (stable structures never share memories).
fn fresh_regions() -> TestMemories {
    TestMemories {
        meta: VectorMemory::default(),
        segments: VectorMemory::default(),
        dict: VectorMemory::default(),
        postings: VectorMemory::default(),
        impacts: VectorMemory::default(),
        key_by_docid: VectorMemory::default(),
        docid_by_key: VectorMemory::default(),
        tombstones: VectorMemory::default(),
        stats: VectorMemory::default(),
        pending: VectorMemory::default(),
        merge_cursor: VectorMemory::default(),
        controller: VectorMemory::default(),
        arena: VectorMemory::default(),
        term_entries: VectorMemory::default(),
        dict_blob: VectorMemory::default(),
        dict_relay_caller: VectorMemory::default(),
        writer_shards: VectorMemory::default(),
    }
}

/// Reopens a store over clones of previously used regions (shared backing bytes).
fn reopen(regions: &TestMemories) -> TestStores {
    let clone_all = || TestMemories {
        meta: regions.meta.clone(),
        segments: regions.segments.clone(),
        dict: regions.dict.clone(),
        postings: regions.postings.clone(),
        impacts: regions.impacts.clone(),
        key_by_docid: regions.key_by_docid.clone(),
        docid_by_key: regions.docid_by_key.clone(),
        tombstones: regions.tombstones.clone(),
        stats: regions.stats.clone(),
        pending: regions.pending.clone(),
        merge_cursor: regions.merge_cursor.clone(),
        controller: regions.controller.clone(),
        arena: regions.arena.clone(),
        term_entries: regions.term_entries.clone(),
        dict_blob: regions.dict_blob.clone(),
        dict_relay_caller: regions.dict_relay_caller.clone(),
        writer_shards: regions.writer_shards.clone(),
    };
    TestStores::init(clone_all())
}

fn doc(key: u64, text: &str) -> TextDoc {
    TextDoc {
        key,
        text: text.to_string(),
    }
}

fn doc_keys(keys: &[u64]) -> Vec<u64> {
    keys.to_vec()
}

/// Applies the whole pending log in one call.
fn flush_all(stores: &mut TestStores) -> FlushReport {
    let mut report = stores.flush_step(u64::MAX);
    while !report.done {
        report = stores.flush_step(u64::MAX);
    }
    report
}

/// Exhaustive BM25 over every live posting, ordered (score desc, docid asc) and truncated
/// to k — the brute-force oracle.
fn brute_force(stores: &TestStores, query: &str, k: u32) -> Vec<TextHit> {
    stores.exhaustive_search(query, k as usize)
}

fn assert_search_parity(stores: &TestStores, query: &str, k: u32) {
    let got = stores.search(query, k).expect("search ok");
    let want = brute_force(stores, query, k);
    assert_eq!(got, want, "parity failed for {query:?} (k={k})");
}

/// Mixed-script corpus engineered for score ties, NFKC folding, CJK bigrams, and
/// duplicate-key updates. Fixture is built by the production analyzer only.
fn seed_corpus(stores: &mut TestStores) {
    stores
        .enqueue_ingest(vec![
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
        ])
        .expect("seed ingest");
    flush_all(stores);
}

#[test]
fn install_seed_reaches_both_hash_maps_and_survives_reopen() {
    let regions = fresh_regions();
    let clone_regions = || {
        let mut fresh = fresh_regions();
        fresh.dict = regions.dict.clone();
        fresh.docid_by_key = regions.docid_by_key.clone();
        fresh
    };
    let mut stores = TextStores::init_with_seed(clone_regions(), None, Vec::new(), Some(0x5eed));
    stores
        .enqueue_ingest(vec![doc(7, "alpha beta")])
        .expect("ingest");
    flush_all(&mut stores);
    assert_eq!(stores.dict.hash_seed(), Ok(0x5eed));
    assert_eq!(stores.docid_by_key.hash_seed(), Ok(0x5eed));
    drop(stores);
    // A reopen keeps each map's persisted seed whatever the open passes.
    let dict = StableLinearHashMap::<u128, u32, _>::init(regions.dict.clone()).expect("dict");
    let docs =
        StableLinearHashMap::<u64, u32, _>::init(regions.docid_by_key.clone()).expect("docs");
    assert_eq!(dict.hash_seed(), Ok(0x5eed));
    assert_eq!(docs.hash_seed(), Ok(0x5eed));
    assert!(docs.get(&7).expect("read").is_some());
}

#[test]
fn search_survives_whole_total_skip_when_heap_fills_below_block_max() {
    // Regression (plan 0294 slice 10): with UNSCALED block-max bounds, a heap filled by
    // ten score-2 hits made required=3 exceed total_bound=max-tf=2, and the whole-total
    // skip jumped every cursor past docid 128 — silently dropping higher-scored docs
    // inside the first logical block. The driver contract needs contribution-scaled
    // bounds (weight + max part), which `search` must supply.
    let mut stores = TextStores::init(fresh_regions());
    // As long as the double doc, so its tf decides the ranking under BM25.
    let mut docs = vec![doc(1, "東京 first entry text")];
    for i in 1..=12 {
        docs.push(doc(i as u64 + 10, &format!("filler {i} 東京")));
    }
    // The tf-2 doc lands AFTER the heap has already filled with score-2 hits.
    docs.push(doc(999, "double 東京 東京 hit"));
    stores.enqueue_ingest(docs).expect("ingest");
    flush_all(&mut stores);

    let hits = stores.search("東京", 10).expect("search");
    assert_eq!(
        hits.first().expect("tf-2 doc must rank first").key,
        999,
        "whole-total skip must not drop the in-block high scorer"
    );
    assert_search_parity(&stores, "東京", 10);
}

#[test]
fn search_block_bounds_align_to_docid_blocks_on_sparse_lists() {
    // Regression (plan 0294 slice 10): tables built over POSITIONAL posting windows
    // misalign with the driver's docid-indexed bound lookups once posting lists are
    // sparse relative to the docid space — the lookup `docid / 128` can exceed the
    // table length and trap, or read a wrong block maximum. Docids 5 / 150 / 300 give
    // the rare term three postings across three docid blocks.
    let mut stores = TextStores::init(fresh_regions());
    let mut docs: Vec<TextDoc> = Vec::new();
    for i in 0..300u64 {
        let text = match i + 1 {
            5 => "rare token".to_string(),
            150 => "another rare".to_string(),
            300 => "third rare rare".to_string(),
            _ => format!("common filler {i}"),
        };
        docs.push(doc(i + 1, &text));
    }
    stores.enqueue_ingest(docs).expect("ingest");
    flush_all(&mut stores);

    let hits = stores.search("rare", 10).expect("sparse search");
    // Doc 300 carries tf 2 and ranks first; the two tf-1 docs of equal length tie and
    // order by ascending docid.
    let docids: Vec<u32> = hits.iter().map(|hit| hit.docid).collect();
    assert_eq!(docids, vec![300, 5, 150], "all three blocks must be served");
    assert_eq!(
        hits[1].score, hits[2].score,
        "equal tf and length score equally"
    );
    assert_search_parity(&stores, "rare", 10);
}

#[test]
fn bm25_prefers_rare_terms_and_short_documents() {
    let mut stores = TextStores::init(fresh_regions());
    stores
        .enqueue_ingest(vec![
            doc(1, "apple pie recipe with extra words padding the text"),
            doc(2, "apple pie"),
            doc(3, "apple cider"),
            doc(4, "apple tart"),
            doc(5, "quince jam"),
        ])
        .expect("ingest");
    flush_all(&mut stores);
    // Same tf: the shorter document wins.
    let pie = stores.search("pie", 10).expect("search");
    assert_eq!(pie.iter().map(|hit| hit.key).collect::<Vec<_>>(), [2, 1]);
    // One rare match outweighs one common match in documents of equal length.
    let hits = stores.search("apple quince", 10).expect("search");
    assert_eq!(hits[0].key, 5, "the rare term carries more weight");
    assert_search_parity(&stores, "apple quince pie", 10);
}

#[test]
fn collection_statistics_follow_updates_and_deletes() {
    let mut stores = TextStores::init(fresh_regions());
    stores
        .enqueue_ingest(vec![doc(1, "one two three"), doc(2, "four five")])
        .expect("ingest");
    flush_all(&mut stores);
    let stats = stores.get_stats();
    assert_eq!((stats.ndocs, stats.total_units), (2, 5));
    // An update replaces the earlier incarnation's length; a delete removes its own.
    stores.enqueue_ingest(vec![doc(1, "one")]).expect("update");
    flush_all(&mut stores);
    let stats = stores.get_stats();
    assert_eq!((stats.ndocs, stats.total_units), (2, 3));
    stores.enqueue_delete(doc_keys(&[2])).expect("delete");
    flush_all(&mut stores);
    let stats = stores.get_stats();
    assert_eq!((stats.ndocs, stats.total_units), (1, 1));
    // Merge reclaims postings and leaves the live statistics alone.
    while !stores.merge_step(MAX_MERGE_TERMS_PER_STEP).done {}
    let stats = stores.get_stats();
    assert_eq!((stats.ndocs, stats.total_units), (1, 1));
    assert_search_parity(&stores, "one two four", 10);
}

#[test]
fn search_matches_brute_force_across_query_classes() {
    let mut stores = TextStores::init(fresh_regions());
    seed_corpus(&mut stores);

    // Pure-tie class: every "fox" posting carries tf 1 ⇒ ordering collapses to docid asc.
    assert_search_parity(&stores, "fox", 10);
    // Mixed scores: doc 103's double "red" outranks the tf-1 crowd.
    assert_search_parity(&stores, "red fox", 10);
    // CJK bigrams: identical docs 105/106 tie at docid asc, partial bigram doc 108 lower.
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
}

#[test]
fn unflushed_ingest_is_under_posted_until_flush_steps_apply_it() {
    let mut stores = TextStores::init(fresh_regions());
    stores
        .enqueue_ingest(vec![doc(1, "alpha beta"), doc(2, "beta gamma")])
        .expect("enqueue");

    // Lag contract: durable log holds both ops, search sees nothing yet.
    assert_eq!(stores.get_stats().pending_ops, 2);
    assert!(stores.search("beta", 10).expect("search").is_empty());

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

    // FIFO application order fixes term-id assignment by arrival, not sorted insertion.
    let term_of = |unit: &str| stores.dict_term_id(unit).expect("dict entry");
    assert_eq!(term_of("alpha"), 0, "first applied op assigns term id 0");
    assert_eq!(term_of("gamma"), 2, "later applied ops assign higher ids");
}

/// True when `docid` is physically posted under `term_id` (regardless of tombstones).
fn list_contains(stores: &TestStores, term_id: u32, docid: u32) -> bool {
    let Some(blob) = stores.postings_blob(term_id) else {
        return false;
    };
    stored_postings(&blob)
        .iter()
        .any(|posting| posting.docid() == docid)
}

#[test]
fn delete_is_over_posted_until_merge_and_exact_after_reclaim() {
    let mut stores = TextStores::init(fresh_regions());
    seed_corpus(&mut stores);
    let fox_term_id = stores.dict_term_id("fox").expect("fox in dict");
    let doc_104_docid = stores.docid_of_key(104).expect("doc 104 mapped");

    // Before delete: five live "fox" docs.
    assert_eq!(stores.search("fox", 10).expect("search").len(), 5);

    stores.enqueue_delete(doc_keys(&[104])).expect("delete");
    flush_all(&mut stores);

    // Logically excluded immediately...
    assert!(
        !stores
            .search("fox", 10)
            .expect("search")
            .iter()
            .any(|hit| hit.key == 104)
    );
    // ...but physically still posted (over-posted until merge).
    assert!(stores.is_tombstoned(doc_104_docid));
    assert_eq!(stores.get_stats().tombstoned_docs, 1);
    assert!(
        list_contains(&stores, fox_term_id, doc_104_docid),
        "tombstoned docid must remain physically posted before merge"
    );

    // Merge reclaims physically: bit cleared, blob shrunk, stats reconciled.
    let report = stores.merge_step(MAX_MERGE_TERMS_PER_STEP);
    assert!(report.done, "single call covers every term at this scale");
    assert_eq!(report.units_reclaimed, 1);
    assert_eq!(stores.get_stats().tombstoned_docs, 0);
    assert_eq!(stores.get_stats().ndocs, 9);
    assert!(
        !list_contains(&stores, fox_term_id, doc_104_docid),
        "reclaim must drop the tombstoned posting"
    );
    let fox_blob_len = stores
        .postings_blob(fox_term_id)
        .map(|blob| blob.len())
        .expect("fox postings survive with four live docs");
    // Exact physical shape: u32 count header + four postings × (single-byte docid delta
    // + single-byte tf) — all deltas and tfs fit in one byte here — plus the layout-3
    // bi-level skip trailer for a one-block list (one level-0 entry 12 B + one level-1
    // entry 12 B + trailing count word 4 B).
    assert_eq!(fox_blob_len, 4 + 4 * 2 + 12 + 12 + 4);

    // Results unchanged by physical reclaim.
    assert_search_parity(&stores, "fox", 10);
    assert_eq!(stores.search("fox", 10).expect("search").len(), 4);
}

/// Adversarial gate for plan 0296 bulk dead-range skipping: clustered tombstone runs
/// straddle logical-block boundaries (128-doc edges at 128/256/384/512/640/768) while
/// the filtered driver must expose EXACTLY the alive subsequence the brute-force filter
/// produces. The hot-path counters prove the bulk path actually engaged and that no
/// stored posting is classified more than once (the pre-plan-0296 wrapper re-tested the
/// live frontier through its alive closure on every accessor — up to three times per
/// posting on the consume path alone).
#[test]
fn search_matches_filtering_oracle_on_block_straddling_tombstone_clusters() {
    let mut stores = TextStores::init(fresh_regions());
    // Keys arrive ascending and docids are sequential, so docid == key here.
    let docs: Vec<TextDoc> = (1..=900u64)
        .map(|i| doc(i, &format!("x filler {i}")))
        .collect();
    stores.enqueue_ingest(docs).expect("ingest");
    flush_all(&mut stores);

    // Dead runs: a 171-wide cluster crossing the 128 edge, a 201-wide cluster crossing
    // the 256 AND 384 edges — both starting inside the first ~80 live candidates so the
    // heap-fill walk enters each AT ITS HEAD and must bulk-jump — plus a two-doc sliver
    // ON the 768 edge and a tail run ending past the last posting. The sliver and the
    // tail are met mid-run by whole-total sweep landings, exercising the short-run
    // linear arm on sub-block residuals (by design: linear wins inside one block).
    let deleted: Vec<u64> = (20..=190)
        .chain(250..=450)
        .chain(767..=768)
        .chain(800..=900)
        .collect();
    stores.enqueue_delete(doc_keys(&deleted)).expect("delete");
    flush_all(&mut stores);
    let live = 900 - deleted.len();
    assert_eq!(live, 425);

    // Equivalence with the filtering oracle across truncation widths (search clamps k
    // at MAX_SEARCH_K=100, so parity runs at that width too).
    assert_search_parity(&stores, "x", 10);
    assert_search_parity(&stores, "x", 100);
    assert_eq!(
        stores.search("x", u32::MAX).expect("search").len(),
        100,
        "live postings must still fill the clamped top-100"
    );

    // Stored-list baseline for the decomposition report: a bare (unfiltered) fused
    // sweep visits exactly one posting per stored entry.
    let term_id = stores.dict_term_id("x").expect("dict");
    let blob = stores.postings_blob(term_id).expect("postings");
    let stored_df = stored_reader(&blob).len();
    let mut bare = stored_reader(&blob);
    let bare_steps =
        std::iter::from_fn(|| bare.next_step().expect("stored list decodes")).count() as u32;
    assert_eq!(
        bare_steps, stored_df,
        "bare sweep visits every stored posting"
    );

    driver_counters::reset();
    let _ = stores.search("x", u32::MAX).expect("search");
    let snap = driver_counters::snapshot();
    println!(
        "decomposition: bare_steps={stored_df} visible={} dead_linear={} jumps={} filter_tests={}",
        snap.visible_steps, snap.dead_linear_steps, snap.block_jumps, snap.filter_tests
    );
    // Uniform scores (tf=1 everywhere) fill the heap after exactly 100 evaluated
    // candidates; whole-total pruning sweeps the rest without consuming further ones.
    assert_eq!(
        snap.visible_steps, 100,
        "heap-fill candidates are the only consumed postings"
    );
    assert!(
        snap.block_jumps >= 2,
        "both block-straddling clusters must jump via the skip trailer"
    );
    assert!(
        snap.dead_linear_steps > 0 && snap.dead_linear_steps <= 103,
        "edge sliver + reachable tail-run suffix consumed linearly, never the wide clusters"
    );
    assert!(
        u64::from(stored_df) >= snap.filter_tests,
        "each stored posting may be classified at most once (verdict memoization)"
    );

    // Physical reclaim collapses the runs; parity must hold through the merge too.
    while !stores.merge_step(MAX_MERGE_TERMS_PER_STEP).done {}
    assert_search_parity(&stores, "x", 100);
}

/// The `next_alive: None` verdict (every remaining docid of a container tombstoned)
/// must drain the reader to exhaustion instead of looping or resurfacing dead postings.
#[test]
fn fully_tombstoned_container_exhausts_without_resurfacing_dead_postings() {
    let mut stores = TextStores::init(fresh_regions());
    stores
        .enqueue_ingest(vec![doc(1, "z"), doc(2, "z z"), doc(3, "z")])
        .expect("ingest");
    flush_all(&mut stores);

    // Mark EVERY docid of container 0 tombstoned — a superset of the posted docids.
    let mut container = Tombstone::default();
    for docid in 0..65_536u32 {
        container.set(docid);
    }
    if stores.tombstones.is_empty() {
        stores.tombstones.push(&container);
    } else {
        stores.tombstones.set(0, &container);
    }

    assert!(stores.search("z", 10).expect("search").is_empty());
    assert_search_parity(&stores, "z", 10);
}

/// The unscored traversal window (plan 0296 fair-pair bench primitive): first `limit`
/// live docids with keys, tombstones excluded, unknown terms empty, over-truncation safe.
#[test]
fn first_live_docids_matches_first_live_prefix_and_handles_limits() {
    let mut stores = TextStores::init(fresh_regions());
    seed_corpus(&mut stores);

    // "fox" posts in five docs; the first three live docids ascend with their keys.
    let fox = stores.first_live_docids("fox", 3);
    assert_eq!(
        fox,
        vec![(1, 101), (2, 102), (3, 103)],
        "docid==key here: sequential ingest"
    );
    // Over-wide limit truncates at exhaustion; unknown term is empty.
    assert_eq!(stores.first_live_docids("fox", u32::MAX).len(), 5);
    assert!(stores.first_live_docids("zzz-not-present", 10).is_empty());

    // Delete two fox docs: they leave the window immediately (tombstone filter), and
    // the next-live docids slide up without any physical reclaim.
    stores.enqueue_delete(doc_keys(&[102, 104])).expect("del");
    flush_all(&mut stores);
    assert_eq!(
        stores.first_live_docids("fox", 3),
        vec![(1, 101), (3, 103), (9, 109)]
    );
}

#[test]
fn first_clear_bit_scans_past_runs_and_reports_container_end() {
    let mut bits = [0u8; TOMBSTONE_CONTAINER_BYTES];
    bits[0] = 0b0001_0000; // only bit 4 set
    assert_eq!(first_clear_bit(&bits, 4), Some(5));
    // A run of set bits crossing a byte boundary clears right after its end.
    for b in 6..=12u32 {
        bits[(b / 8) as usize] |= 1 << (b % 8);
    }
    assert_eq!(first_clear_bit(&bits, 6), Some(13));
    assert_eq!(first_clear_bit(&bits, 12), Some(13));
    assert!(bits[0] & (1 << 5) == 0, "bit 5 stays clear for the scan");

    // Fully-set container: no live docid remains in range.
    let full = [0xFFu8; TOMBSTONE_CONTAINER_BYTES];
    assert_eq!(first_clear_bit(&full, 0), None);
    assert_eq!(first_clear_bit(&full, 65_535), None);
    // Clear bit just before the container end is found from any earlier position.
    let mut almost_full = [0xFFu8; TOMBSTONE_CONTAINER_BYTES];
    almost_full[TOMBSTONE_CONTAINER_BYTES - 1] = 0b0111_1111; // bit 65535 clear
    assert_eq!(first_clear_bit(&almost_full, 0), Some(65_535));
    assert_eq!(first_clear_bit(&almost_full, 65_534), Some(65_535));
}

#[test]
fn reingesting_a_key_tombstones_the_previous_incarnation() {
    let mut stores = TextStores::init(fresh_regions());
    stores
        .enqueue_ingest(vec![doc(200, "alpha beta")])
        .expect("v1");
    flush_all(&mut stores);
    stores
        .enqueue_ingest(vec![doc(200, "gamma")])
        .expect("v2 update");
    flush_all(&mut stores);

    let stats = stores.get_stats();
    assert_eq!(stats.ndocs, 1, "update keeps one live doc");
    assert_eq!(stats.next_docid, 2, "update allocated a fresh docid");
    assert_eq!(stats.tombstoned_docs, 1, "old incarnation tombstoned");

    assert!(stores.search("alpha", 10).expect("search").is_empty());
    assert!(stores.search("beta", 10).expect("search").is_empty());
    let hits = stores.search("gamma", 10).expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].key, 200);
}

#[test]
fn state_survives_reopen_round_trip_mid_log_and_post_merge() {
    let regions = fresh_regions();

    // Phase 1: ingest, flush partially, delete, leave a merge mid-pass.
    {
        let mut stores = reopen(&regions);
        stores
            .enqueue_ingest(vec![doc(1, "red fox"), doc(2, "blue fox")])
            .expect("ingest");
        stores.flush_step(1); // apply only the first op — reopen mid-log below
        stores
            .enqueue_delete(doc_keys(&[2]))
            .expect("delete enqueued");
        stores
            .enqueue_ingest(vec![doc(3, "red fish")])
            .expect("third");
        flush_all(&mut stores);
        stores.merge_step(1); // partial pass: cursor must persist
    }

    // Phase 2: finish the lifecycle over reopened bytes.
    {
        let mut stores = reopen(&regions);
        assert_eq!(
            stores.get_stats().pending_ops,
            0,
            "flush_all drained everything before the partial merge"
        );
        assert_eq!(
            stores.get_stats().next_docid,
            3,
            "monotonic counters survive reopen"
        );

        let mut report = stores.merge_step(1);
        while !report.done {
            report = stores.merge_step(1);
        }
        assert_search_parity(&stores, "red", 10);
        assert_search_parity(&stores, "fox fish", 10);
        let after = stores.get_stats();
        assert_eq!(after.tombstoned_docs, 0);
        assert_eq!(after.ndocs, 2, "doc 2 deleted, docs 1 and 3 live");
    }

    // Phase 3: byte-for-byte observable stability after the completed pass.
    {
        let stores = reopen(&regions);
        let stats = stores.get_stats();
        assert_eq!(stats.ndocs, 2);
        assert_eq!(
            stats.total_units, 4,
            "red+fox (2) and red+fish (2) are the live documents"
        );
        assert_search_parity(&stores, "red fox fish", 10);
    }
}

#[test]
fn resumable_merge_converges_to_the_single_pass_result() {
    let build = |regions: &TestMemories| {
        let mut stores = reopen(regions);
        stores
            .enqueue_ingest(vec![
                doc(1, "shared alpha"),
                doc(2, "shared beta"),
                doc(3, "shared gamma"),
                doc(4, "shared delta"),
                doc(5, "shared epsilon"),
                doc(6, "solo"),
            ])
            .expect("ingest");
        flush_all(&mut stores);
        stores.enqueue_delete(doc_keys(&[1, 3])).expect("delete");
        flush_all(&mut stores);
        stores
    };

    let stepped_regions = fresh_regions();
    {
        let mut stores = build(&stepped_regions);
        let mut report = stores.merge_step(1);
        while !report.done {
            report = stores.merge_step(1);
        }
    }

    let single_regions = fresh_regions();
    {
        let mut stores = build(&single_regions);
        let report = stores.merge_step(MAX_MERGE_TERMS_PER_STEP);
        assert!(report.done);
    }

    let stepped = reopen(&stepped_regions);
    let single = reopen(&single_regions);
    assert_eq!(stepped.get_stats(), single.get_stats());
    for query in ["shared", "shared solo", "alpha beta gamma"] {
        assert_eq!(
            stepped.search(query, 10).expect("stepped search"),
            single.search(query, 10).expect("single-pass search"),
            "resume must converge: {query}"
        );
    }
}

#[test]
fn preflight_rejections_leave_the_pending_log_untouched() {
    let mut stores = TextStores::init(fresh_regions());
    stores
        .enqueue_ingest(vec![doc(1, "kept")])
        .expect("baseline append");

    let long_text = "x".repeat(MAX_TEXT_BYTES_PER_DOC + 1);
    let err = stores
        .enqueue_ingest(vec![doc(2, "fine"), doc(3, &long_text)])
        .expect_err("oversized doc must reject the whole batch");
    assert!(err.contains("MAX_TEXT_BYTES_PER_DOC"), "{err}");

    let big_batch: Vec<TextDoc> = (0..=MAX_DOCS_PER_INGEST)
        .map(|i| doc(i as u64, "tiny"))
        .collect();
    let err = stores
        .enqueue_ingest(big_batch)
        .expect_err("oversized batch must reject");
    assert!(err.contains("MAX_DOCS_PER_INGEST"), "{err}");

    // The baseline op survives untouched; no partial appends occurred.
    assert_eq!(stores.get_stats().pending_ops, 1);
    flush_all(&mut stores);
    assert_search_parity(&stores, "kept", 10);

    let err = stores
        .enqueue_delete((0..=MAX_KEYS_PER_DELETE as u64).collect())
        .expect_err("oversized delete batch must reject");
    assert!(err.contains("MAX_KEYS_PER_DELETE"), "{err}");
    assert_eq!(stores.get_stats().pending_ops, 0);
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
fn impact_bounds_bound_every_lazy_contribution() {
    // Lazy-scoring consistency gate (plan 0295): each docid block's bound, scored from its
    // impact with the query's statistics, must bound every posting's BM25 contribution in
    // that block — tombstone filtering can only lower realized contributions, so the
    // stored-posting level is the tightest check.
    let mut stores = TextStores::init(fresh_regions());
    seed_corpus(&mut stores);
    let bm25 = stores.bm25();

    for term_id in 0..stores.meta.get().next_term_id {
        let Some(blob) = stores.postings_blob(term_id) else {
            continue;
        };
        let table = stores.load_impacts(term_id);
        let df = stored_postings(&blob).len() as u64;
        let mut scorer = bm25.term(
            df,
            Norms::new(&stores.norms),
            Impacts::new(&table).expect("whole blocks"),
        );
        for posting in stored_postings(&blob) {
            let realized = scorer.score(posting);
            let bound = scorer.block_bound(docid_block(posting.docid()));
            assert!(
                bound >= realized,
                "term {term_id}: bound {bound} < realized {realized} at docid {}",
                posting.docid()
            );
        }
    }
}

#[test]
fn applied_pending_ops_return_their_runs_to_the_arena() {
    // Each enqueued op takes an arena run; once applied it is freed and the next op reuses it,
    // so a log that keeps cycling leaves the arena where the first cycle took it.
    let mut stores = TextStores::init(fresh_regions());
    seed_corpus(&mut stores);
    let cycle = |stores: &mut TestStores| {
        stores
            .enqueue_delete((1_000..1_100).collect())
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
fn appended_impact_tables_equal_a_full_rebuild() {
    // Appends widen the last entry or add one after it; the table must stay exactly the one a
    // rebuild over the stored postings gives: one entry per docid block holding the term,
    // each the block's largest tf and smallest norm.
    let mut stores = TextStores::init(fresh_regions());
    seed_corpus(&mut stores);
    // A falling tf and a shorter document inside one block (the impact must keep the larger
    // tf and the smaller norm), then postings blocks later (the table must skip the empty
    // blocks between).
    let mut docs = vec![
        doc(201, "kiwi kiwi kiwi"),
        doc(202, "kiwi pad pad pad pad pad pad"),
        doc(203, "kiwi"),
    ];
    docs.extend((0..300).map(|i| doc(300 + i, "pad")));
    docs.extend([doc(700, "kiwi kiwi"), doc(701, "kiwi")]);
    stores.enqueue_ingest(docs).expect("block-spanning ingest");
    flush_all(&mut stores);
    for term_id in 0..stores.meta.get().next_term_id {
        let Some(blob) = stores.postings_blob(term_id) else {
            continue;
        };
        let mut rebuilt = ImpactsBuf::new();
        for posting in stored_postings(&blob) {
            let slot = stores
                .key_by_docid
                .get(TestStores::doc_key_index(posting.docid()))
                .expect("posted docid has a slot");
            rebuilt.record(posting.docid(), posting.tf(), slot.norm());
        }
        assert_eq!(
            stores.load_impacts(term_id),
            rebuilt.as_bytes(),
            "term {term_id}"
        );
    }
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

// -- Slice 11a (plan 0295 `structures-swap`): swapped-structure contracts ------------------

#[test]
fn dictionary_verification_rejects_forced_digest_collisions() {
    let mut stores = TextStores::init(fresh_regions());
    let shared_digest = 42u128;

    // Intern "alpha" through a forced digest pair; it occupies the first probe slot.
    let alpha_id = stores.dict_intern_digests("alpha", &[shared_digest, 7]);
    assert_eq!(alpha_id, 0, "interning allocates dense ids in order");

    // A verified probe hit matches by canonical string, not digest alone.
    assert_eq!(
        stores
            .dict_lookup_digests("alpha", &[shared_digest, 7])
            .map(|(term_id, _)| term_id),
        Some(0)
    );
    // Same primary digest, different string ⇒ digest collision degrades to a miss
    // (no false accept).
    assert_eq!(
        stores.dict_lookup_digests("beta", &[shared_digest, 7]),
        None,
        "hash-hit verification must reject foreign canonical strings"
    );

    // "beta" interns through its second probe because the first is occupied.
    let beta_id = stores.dict_intern_digests("beta", &[shared_digest, 9]);
    assert_eq!(beta_id, 1, "collision probing places at the absent digest");

    // A third term colliding on BOTH of beta's probes fails closed.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        stores.dict_intern_digests("gamma", &[shared_digest, 9]);
    }));
    assert!(result.is_err(), "exhausted probe space must fail closed");

    // Forced-digest placements stay resolvable through THOSE digests (the natural
    // digests of these terms were never used, so they must miss).
    assert_eq!(
        stores
            .dict_lookup_digests("alpha", &[shared_digest, 7])
            .map(|(term_id, _)| term_id),
        Some(0)
    );
    assert_eq!(stores.dict_term_id("alpha"), None);
    assert_eq!(stores.dict_term_id("beta"), None);
}

#[test]
fn pending_log_drains_in_strict_fifo_order() {
    let mut stores = TextStores::init(fresh_regions());
    stores.enqueue_ingest(vec![doc(1, "apple")]).expect("op0");
    stores.enqueue_ingest(vec![doc(2, "bread")]).expect("op1");
    stores.enqueue_delete(doc_keys(&[1])).expect("op2");
    stores.enqueue_ingest(vec![doc(3, "cherry")]).expect("op3");
    assert_eq!(stores.get_stats().pending_ops, 4);

    // One op per step exposes the exact application order.
    let report = stores.flush_step(1);
    assert_eq!((report.drained_ops, report.done), (1, false));
    assert_eq!(stores.search("apple", 10).unwrap().len(), 1, "op0 first");
    assert_eq!(stores.get_stats().next_docid, 1);

    stores.flush_step(1);
    assert_eq!(stores.search("bread", 10).unwrap().len(), 1);
    assert_eq!(stores.get_stats().next_docid, 2);

    stores.flush_step(1);
    assert!(
        stores.search("apple", 10).unwrap().is_empty(),
        "op2 deletes k1 exactly when reached"
    );
    assert_eq!(
        stores.get_stats().next_docid,
        2,
        "delete allocates no docid"
    );

    let report = stores.flush_step(u64::MAX);
    assert!(report.done);
    assert_eq!(report.drained_ops, 1, "only op3 remained");
    assert_eq!(stores.search("cherry", 10).unwrap().len(), 1);
    assert_eq!(stores.get_stats().next_docid, 3);

    // Term ids follow application order across the deque, not sorted insertion.
    assert_eq!(stores.dict_term_id("apple"), Some(0));
    assert_eq!(stores.dict_term_id("bread"), Some(1));
    assert_eq!(stores.dict_term_id("cherry"), Some(2));
}

#[test]
fn multi_chunk_posting_lists_stay_exact_across_growth_and_reclaim() {
    let mut stores = TextStores::init(fresh_regions());
    // Three capped batches put "dense" into 3000 docs: its posting list (~6 KiB of
    // varints) spans multiple arena chunks, forcing growth relocations along the way.
    for batch in 0..3u64 {
        let docs: Vec<TextDoc> = (0..MAX_DOCS_PER_INGEST as u64)
            .map(|i| {
                let n = batch * MAX_DOCS_PER_INGEST as u64 + i;
                doc(n + 1, &format!("dense filler{n} dense"))
            })
            .collect();
        stores.enqueue_ingest(docs).expect("batch ingest");
        flush_all(&mut stores);
    }
    let dense_tid = stores.dict_term_id("dense").expect("interned");
    let blob_len = stores.postings_blob(dense_tid).expect("posted").len();
    assert!(
        blob_len > 256,
        "fixture must take a large slot (len {blob_len})"
    );
    assert_search_parity(&stores, "dense", 10);
    assert_search_parity(&stores, "dense filler5", 10);

    // Deleting every other doc forces reclaim-time shrink relocation of the big list.
    let victims: Vec<u64> = (1..=3 * MAX_DOCS_PER_INGEST as u64)
        .filter(|key| key % 2 == 0)
        .collect();
    stores
        .enqueue_delete(victims[..victims.len() / 2].to_vec())
        .expect("delete batch a");
    stores
        .enqueue_delete(victims[victims.len() / 2..].to_vec())
        .expect("delete batch b");
    flush_all(&mut stores);
    // ~3 k unique terms ⇒ several budgeted steps (MAX_MERGE_TERMS_PER_STEP per call).
    let mut report = stores.merge_step(MAX_MERGE_TERMS_PER_STEP);
    while !report.done {
        report = stores.merge_step(MAX_MERGE_TERMS_PER_STEP);
    }
    assert_eq!(stores.get_stats().ndocs, 1500, "half the corpus survives");

    let shrunk_len = stores.postings_blob(dense_tid).expect("still posted").len();
    assert!(
        shrunk_len < blob_len && shrunk_len > 0,
        "reclaim must shrink the list ({blob_len} -> {shrunk_len})"
    );
    assert_search_parity(&stores, "dense", 10);
    // All top-10 slots serve live survivors; the full count was asserted via stats.
    assert_eq!(stores.search("dense", 10).unwrap().len(), 10);
}

#[test]
fn dense_index_bounds_behave() {
    let mut stores = TextStores::init(fresh_regions());

    // Empty-state bounds: absent containers/refs/slots read as clean misses, never traps.
    assert!(
        !stores.is_tombstoned((1 << 16) + 5),
        "container ordinal beyond extent means no tombstones"
    );
    assert_eq!(
        stores.postings_blob(999),
        None,
        "term id beyond ref extent has no blob"
    );
    assert_eq!(stores.dict_term_id("ghost"), None);
    assert_eq!(stores.key_of_docid(3), None, "absent doc key slot");
    assert_eq!(stores.load_impacts(77), Vec::<u8>::new());

    seed_corpus(&mut stores);
    let doc_104_docid = stores.docid_of_key(104).expect("mapped");
    stores.enqueue_delete(doc_keys(&[104])).expect("delete");
    flush_all(&mut stores);

    // Cleared slots stay cleared: projections and reverse addressing agree.
    assert_eq!(stores.key_of_docid(doc_104_docid), None, "cleared slot");
    assert_eq!(stores.docid_of_key(104), None, "reverse map dropped too");
    assert!(stores.is_tombstoned(doc_104_docid));
    assert!(
        stores
            .search("fox", 10)
            .expect("search")
            .iter()
            .all(|hit| hit.key != 104),
        "projection serves live slots only"
    );
}

#[test]
fn every_swapped_structure_survives_reopen_round_trip() {
    let regions = fresh_regions();
    let (red_tid_pre, red_blob_pre, red_bounds_pre) = {
        let mut stores = reopen(&regions);
        stores
            .enqueue_ingest(vec![
                doc(1, "red fox"),
                doc(2, "blue fox"),
                doc(3, "red fish"),
            ])
            .expect("ingest");
        stores.flush_step(2); // op3 ("red fish") stays pending for now
        stores.enqueue_delete(doc_keys(&[2])).expect("real delete");
        flush_all(&mut stores); // applies red fish, then tombstones doc 2
        let partial = stores.merge_step(1); // reclaims fox@doc2; cursor persists
        assert_eq!((partial.terms_processed, partial.done), (1, false));

        // Enqueue an unflushed op so region 9's deque continuity is exercised too.
        stores
            .enqueue_ingest(vec![doc(4, "blue whale")])
            .expect("op pending");

        let red_tid = stores.dict_term_id("red").expect("interned");
        (
            red_tid,
            stores.postings_blob(red_tid),
            stores.load_impacts(red_tid),
        )
    };

    {
        let mut stores = reopen(&regions);

        // Region 2/13 dictionary: verified probes resolve identically post-reopen.
        assert_eq!(stores.dict_term_id("red"), Some(red_tid_pre));
        assert_eq!(stores.dict_term_id("missing-term"), None);
        assert_eq!(
            stores.get_stats().total_units,
            4,
            "docs 1 and 3 stay live with two units each; doc 2 left with its delete"
        );

        // Regions 3/4 blobs are byte-identical across the reopen.
        assert_eq!(
            stores.postings_blob(red_tid_pre),
            red_blob_pre,
            "posting blob bytes survive"
        );
        assert_eq!(
            stores.load_impacts(red_tid_pre),
            red_bounds_pre,
            "block-max table survives"
        );

        // Region 6/5 key addressing works in both directions for live docs.
        let red_docid = stores.docid_of_key(1).expect("doc 1 mapped");
        assert_eq!(stores.key_of_docid(red_docid), Some(1));

        // Region 7 tombstone bit set before the pass completed survives…
        assert_eq!(stores.docid_of_key(2), None, "deleted key left the map");
        assert!(stores.is_tombstoned(2), "bit persists across reopen");

        // …and the resumed pass finishes over reopened state, removing the emptied term.
        let report = stores.merge_step(MAX_MERGE_TERMS_PER_STEP);
        assert!(report.done, "resumed pass completes within one budget");
        assert_eq!(
            report.units_reclaimed, 1,
            "only 'blue's remaining posting was still tombstoned"
        );
        assert!(!stores.is_tombstoned(2), "pass completion clears bits");
        assert_eq!(
            stores.dict_term_id("blue"),
            None,
            "emptied term left the dictionary"
        );
        assert_eq!(stores.get_stats().tombstoned_docs, 0);

        // Region 9 deque continues FIFO application after reopen.
        assert_eq!(stores.get_stats().pending_ops, 1, "op4 still pending");
        flush_all(&mut stores);
        let hits = stores.search("whale", 10).expect("search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].key, 4, "post-reopen op applied last, in order");
        assert_eq!(stores.get_stats().next_docid, 4);

        assert_search_parity(&stores, "red fox fish whale", 10);
    }

    // Final reopen sees the converged state.
    let stores = reopen(&regions);
    let stats = stores.get_stats();
    assert_eq!(stats.ndocs, 3);
    assert_eq!(stats.tombstoned_docs, 0);
    assert_eq!(
        stats.total_units, 6,
        "fox + red×2 + fish + blue (re-interned by whale) + whale = 2+2+2"
    );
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
    let clone_regions = || TestMemories {
        meta: regions.meta.clone(),
        segments: regions.segments.clone(),
        dict: regions.dict.clone(),
        postings: regions.postings.clone(),
        impacts: regions.impacts.clone(),
        key_by_docid: regions.key_by_docid.clone(),
        docid_by_key: regions.docid_by_key.clone(),
        tombstones: regions.tombstones.clone(),
        stats: regions.stats.clone(),
        pending: regions.pending.clone(),
        merge_cursor: regions.merge_cursor.clone(),
        controller: regions.controller.clone(),
        arena: regions.arena.clone(),
        term_entries: regions.term_entries.clone(),
        dict_blob: regions.dict_blob.clone(),
        dict_relay_caller: regions.dict_relay_caller.clone(),
        writer_shards: regions.writer_shards.clone(),
    };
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
        stores.enqueue_ingest(vec![doc(1, "走った")]).is_err(),
        "ingest must hold until finalize"
    );
    assert!(
        stores.search("走る", 10).is_err(),
        "search must hold until finalize"
    );
    let status = stores.dict_status();
    assert_eq!(status.state, crate::DictState::Absent);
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
    assert_eq!(stores.dict_status().state, crate::DictState::Absent);

    // Upload + wrong digest rejects WITHOUT touching state.
    upload_all(&mut stores, &raw);
    let uploading = stores.dict_status();
    assert_eq!(uploading.state, crate::DictState::Uploading);
    assert_eq!(uploading.len, raw.len() as u64);
    assert_eq!(uploading.digest, None, "digest pins only at finalize");
    let expected = xxhash_rust::xxh3::xxh3_128(&raw);
    assert!(stores.finalize_dict_upload(expected ^ 1, None).is_err());
    assert_eq!(stores.dict_status().state, crate::DictState::Uploading);

    // Correct digest finalizes idempotently.
    let first = stores
        .finalize_dict_upload(expected, None)
        .expect("finalize");
    assert_eq!(first.state, crate::DictState::Finalized);
    assert_eq!(first.digest, Some(expected));
    assert_eq!(first.len, raw.len() as u64);
    let replay = stores.finalize_dict_upload(expected, None).expect("replay");
    assert_eq!(first, replay, "exact finalize replay is a no-op");

    // Post-finalize upload and post-finalize re-finalize (other digest) reject.
    assert!(stores.upload_dict_chunk(vec![1; 16], None).is_err());

    // The pinned tokenizer is resident: recall works engine-side.
    let units = crate::analyzer::analyze_pinned(ANALYZER_MECAB, "昨日、公園を全力で走った。");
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
    assert!(reopened.enqueue_ingest(vec![doc(1, "走った")]).is_ok());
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
        .enqueue_ingest(vec![doc(1, "hello")])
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
    let clone_regions = || TestMemories {
        meta: regions.meta.clone(),
        segments: regions.segments.clone(),
        dict: regions.dict.clone(),
        postings: regions.postings.clone(),
        impacts: regions.impacts.clone(),
        key_by_docid: regions.key_by_docid.clone(),
        docid_by_key: regions.docid_by_key.clone(),
        tombstones: regions.tombstones.clone(),
        stats: regions.stats.clone(),
        pending: regions.pending.clone(),
        merge_cursor: regions.merge_cursor.clone(),
        controller: regions.controller.clone(),
        arena: regions.arena.clone(),
        term_entries: regions.term_entries.clone(),
        dict_blob: regions.dict_blob.clone(),
        dict_relay_caller: regions.dict_relay_caller.clone(),
        writer_shards: regions.writer_shards.clone(),
    };
    let mut stores = TextStores::init_with_analyzer(
        clone_regions(),
        Some(ANALYZER_MULTILINGUAL),
        vec![DictKind::Japanese],
    );

    // Pre-finalize fail-closed gates (the DICT_REQUIRED gate covers id 0).
    assert!(
        stores.enqueue_ingest(vec![doc(1, "학교에서")]).is_err(),
        "id-0 ingest must hold until finalize"
    );
    assert!(
        stores.search("학교", 10).is_err(),
        "id-0 search must hold until finalize"
    );
    // Dictionary upload accepted for id 0 (the plan 0332 widening).
    upload_all(&mut stores, &raw);
    let expected = xxhash_rust::xxh3::xxh3_128(&raw);
    let finalized = stores
        .finalize_dict_upload(expected, None)
        .expect("finalize");
    assert_eq!(finalized.state, crate::DictState::Finalized);

    // Post-finalize: composite recall across the layers through the engine search.
    stores
        .enqueue_ingest(vec![doc(1, "running fast")])
        .expect("latin ingest");
    stores
        .enqueue_ingest(vec![doc(2, "학교에서 공부")])
        .expect("hangul ingest");
    stores
        .enqueue_ingest(vec![doc(3, "数据库 应用")])
        .expect("han ingest");
    flush_all(&mut stores);
    // Latin Porter stem recall.
    let hits = stores.search("run", 10).expect("porter recall");
    assert_eq!(hits.len(), 1, "running doc recalls under run (Porter stem)");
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
    assert!(reopened.enqueue_ingest(vec![doc(4, "走った")]).is_ok());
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
/// final raw offset. Each frame's digest is computed as xxh3_128 over its bytes.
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
    assert_eq!(status.state, crate::DictState::Uploading);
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
    assert_eq!(finalized.state, crate::DictState::Finalized);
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
    let units = crate::analyzer::analyze_pinned(ANALYZER_MECAB, "昨日、公園を全力で走った。");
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
    assert_eq!(after.state, crate::DictState::Uploading);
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
        crate::DictState::Uploading,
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
        crate::DictState::Uploading,
        "TextMeta stays non-Finalized"
    );
}

/// A bomb overrun ACROSS frames: the total decoded size across all frames exceeds the
/// declared raw_len, rejected at finalize by the raw-length gate.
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
        crate::DictState::Uploading,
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
    assert_eq!(reset.state, crate::DictState::Uploading);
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
    assert_eq!(finalized.state, crate::DictState::Finalized);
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
        assert_eq!(stores.dict_status().state, crate::DictState::Absent);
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
/// (VectorMemory keeps regions on the heap; production region 16 is stable memory).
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
        "per-frame decode transient {} bytes must stay bounded",
        decode_transient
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
    let framed_total: usize = frames.iter().map(|f| f.len()).sum();
    let single = zstd::stream::encode_all(&raw[..], 19).expect("zstd level-19 single-frame encode");
    let delta = framed_total as f64 / single.len() as f64 - 1.0;
    println!(
        "plan-0342 artifact size delta: raw={} B, single-frame={} B, framed_total={} B ({} frames: {:?}), delta=+{:.2}%",
        raw.len(),
        single.len(),
        framed_total,
        frames.len(),
        frames.iter().map(|f| f.len()).collect::<Vec<_>>(),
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
    stores.enqueue_delete(vec![101]).expect("delete");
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
