//! What keeping positions costs on a real corpus: image bytes, build time, and the time of
//! term and phrase queries, with and without `WITH POSITIONS`.
//!
//! Ignored by default; it needs a corpus and the `MeCab` dictionary images. Run from the
//! workspace root:
//!
//! ```sh
//! MECRAB=crates/pocket-ic-tests/resources/mecrab DATA=<dir> DS=miracl-ja \
//!   cargo test --release -p text-canister --lib positions_cost -- --ignored --nocapture
//! ```
//!
//! `<dir>/<DS>.docs` holds one document per line, `<DS>.queries` one query per line, and
//! `<DS>.phrases` one phrase per line (spans sampled from the documents). Records of runs
//! live in `design/evidence/text-positions-cost-2026-12-02.md`.

use std::time::Instant;

use ic_stable_structures::VectorMemory;

use super::*;
use crate::analyzer::ANALYZER_MULTILINGUAL;

const K: u32 = 10;

fn env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name}"))
}

fn lines(path: &str) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("{path}: {e}"))
        .lines()
        .map(str::to_owned)
        .collect()
}

fn dictionary() -> Vec<u8> {
    let dir = env("MECRAB");
    let images: Vec<(String, Vec<u8>)> = ["sys.dic", "unk.dic", "matrix.bin", "char.bin"]
        .into_iter()
        .map(|name| {
            let bytes = std::fs::read(format!("{dir}/{name}")).expect("dictionary image");
            (name.to_owned(), bytes)
        })
        .collect();
    morph_dict::container::build(&images).expect("dictionary container")
}

/// The default analyzer over `docs`, sealed and merged as the upkeep timer would.
fn build(docs: &[String], dictionary: &[u8], positions: TextPositions) -> TextStores<VectorMemory> {
    let mut stores = TextStores::init_with_options(
        fresh_vector_memories(),
        Some(ANALYZER_MULTILINGUAL),
        vec![DictKind::Japanese],
        Some(super::CreationOptions {
            positions,
            ..Default::default()
        }),
    );
    for chunk in dictionary.chunks(MAX_DICT_CHUNK_BYTES) {
        stores
            .upload_dict_chunk(chunk.to_vec(), None)
            .expect("chunk");
    }
    stores
        .finalize_dict_upload(xxh3_128(dictionary), None)
        .expect("finalize");
    let mut key = 0;
    for chunk in docs.chunks(MAX_DOCS_PER_INGEST) {
        let batch = chunk
            .iter()
            .map(|text| {
                key += 1;
                TextDoc {
                    key,
                    text: text.clone(),
                }
            })
            .collect();
        stores.enqueue_ingest(batch).expect("ingest");
        while !stores.flush_step(u64::MAX).done {}
    }
    while stores.background_step() {}
    stores
}

/// Milliseconds per query, and how many queries found anything.
fn time(queries: &[String], search: impl Fn(&str) -> Result<Vec<TextHit>, String>) -> (f64, usize) {
    let start = Instant::now();
    let found = queries
        .iter()
        .filter(|query| !search(query).expect("search").is_empty())
        .count();
    let ms = start.elapsed().as_secs_f64() * 1e3 / queries.len() as f64;
    (ms, found)
}

#[test]
#[ignore = "needs a corpus and the dictionary; see the module docs"]
fn positions_cost() {
    let (dir, ds) = (env("DATA"), env("DS"));
    let docs = lines(&format!("{dir}/{ds}.docs"));
    let queries = lines(&format!("{dir}/{ds}.queries"));
    let phrases = lines(&format!("{dir}/{ds}.phrases"));
    let raw: usize = docs.iter().map(String::len).sum();
    let dictionary = dictionary();
    println!("{ds}: {} documents, {raw} bytes", docs.len());
    for positions in [TextPositions::Omitted, TextPositions::Kept] {
        let start = Instant::now();
        let stores = build(&docs, &dictionary, positions);
        let secs = start.elapsed().as_secs_f64();
        let bytes = stores.index.image_bytes();
        println!(
            "{positions:?}: images {bytes} B ({:.2}x raw), build {secs:.1} s",
            bytes as f64 / raw as f64
        );
        let (ms, found) = time(&queries, |q| stores.search(q, K));
        println!(
            "  text_score, queries: {ms:.3} ms, {found}/{} found",
            queries.len()
        );
        let (ms, found) = time(&phrases, |q| stores.search(q, K));
        println!(
            "  text_score, phrases: {ms:.3} ms, {found}/{} found",
            phrases.len()
        );
        if positions == TextPositions::Kept {
            let (ms, found) = time(&phrases, |q| stores.search_phrase(q, K));
            println!(
                "  text_phrase_score, phrases: {ms:.3} ms, {found}/{} found",
                phrases.len()
            );
            let (ms, found) = time(&queries, |q| stores.search_phrase(q, K));
            println!(
                "  text_phrase_score, queries: {ms:.3} ms, {found}/{} found",
                queries.len()
            );
        }
    }
}
