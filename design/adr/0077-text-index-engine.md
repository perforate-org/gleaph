# The Text Index is a custom immutable-segment inverted index, not SQLite FTS5

`FULLTEXT INDEX` needed an engine that fits the IC's per-message instruction and stable-I/O limits, plugs into Gleaph's derived-index lifecycle (pending log, backfill, attach and detach), and keeps the analyzer, scoring and determinism under Gleaph's control. The Text Index canister (`crates/text-canister`) uses its own segmented inverted index. Documents are analyzed into a durable pending log. A bounded flush seals a prefix of the log into one immutable `concorde-segment` image (format shared with Oleaph) written once into raw stable pages. Tiered merges run across as many messages as they need and resume after an upgrade. Ranked queries are block-max top-k over the segments. In measurements on the same corpus it beat SQLite FTS5 on ingest, storage and ranked-query cost.

## Considered Options
- SQLite FTS5 over `ic-sqlite-vfs`: about 2x slower on ranked queries and 2-2.7x larger, WAL unsupported, CJK runs indexed as one token, and analyzer and scoring set through SQLite configuration.
- Adopt RISE wholesale: needs nightly Rust, has heavy dependencies and is unreleased; its block-max pruning was ported instead.
- PISA or DS2I through FFI: their SIMD cores assume SSE/AVX, which wasm32 lacks, and they add a C toolchain.
- Graph-index postings: equality and range keys over values; tokenization, ranking statistics and segment merges do not belong there.

## Consequences
- Gleaph owns merge, deletion and crash-resume engineering that SQLite would have provided.
- BM25 statistics are summed over segments as written, deleted documents included until a merge drops them, so no per-write statistics update is needed and every replica computes the same scores.
- The analyzer is part of the index definition and never enters the GQL crates. The default is a script-dispatched multilingual pipeline whose dispatch is a pure codepoint-range function. Dictionary-backed analyzers keep the dictionary in stable memory, relayed by Provision, not in the wasm.
- Fuzzy and phrase search are not supported.
