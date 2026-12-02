# Text index

Last updated: 2026-12-02 (immutable `concorde-segment` segments in stable memory, ADR 0077 amendment; phrase queries)
Status: **Implemented (v1)** — engine accepted ([ADR 0077](../adr/0077-text-index-engine.md));
canister wired and lifecycle-verified on PocketIC (plan 0294, 2026-08-24); density-matched hot
stores + whole-path term-search bench (plan 0295); driver economics closed (plan 0296). Plan
0297 (landed 2026-08-26) wired the end-to-end surface: `CREATE TEXT INDEX` provisioning +
Router catalog/admission, migration-driven backfill (cursor-resumable across Router upgrades;
seal gates on scan-done AND flushed watermark; PocketIC-proven), graph-shard DML pending sync
(≤2 MiB acked batches), planner `TextScan` lowering (top-k and threshold modes) executed through
same-subnet composite queries. Recorded v1 limitations are listed under implementation notes
below; fuzzy/trigram stay in Non-goals. Phrase queries (`text_phrase_score`, and quoted
phrases inside `text_score`, over an index created `WITH POSITIONS`, 2026-12-02) are
implemented; see
[extension syntax](../gql/extension-syntax.md#text_phrase_score-and-with-positions-2026-12-02). Since 2026-12-02 the index is a set of immutable
segment images in the shared `concorde-segment` format (perforate-org/concorde, also used by
Oleaph), stored in stable-memory pages and read a range at a time. The physical kernels inside
them (freq-varint posting lists with the bi-level skip trailer, docid blocks, the DAAT/block-max
top-k driver) live in the external `concorde-index` crate (perforate-org/concorde, extracted from `ic-stable-text-postings`
with the wire layout unchanged); `ic-stable-text-postings` stays the encoding PoC and benchmark
corpus. The Japanese/Korean analyzer engine is the external `morph-dict` crate
(perforate-org/morph-dict).

Implementation status notes (deviations from the original sketch, all recorded at plan 0294
docs-sync unless noted):

- Pending ops are an `ic-stable-vec-deque` FIFO of arena locators (plan 0295); op payloads are
  candid-encoded in the shared blob arena. The former `StableBTreeMap<u64 seq, Op>` is gone
  (`StableLog` had no bounded drain; the deque makes bounded drain natural).
- Segments (2026-12-02, ADR 0077 amendment): a flush step seals a bounded FIFO prefix of the
  pending log into one immutable `concorde-segment` image. The last op of each key in the prefix
  wins, and every such key's live copy in an older segment is marked deleted first, so a key is
  live in at most one segment. Images live in 64 KiB stable pages with a free list; the heap
  keeps only each segment's term and key indexes and norms, and a query reads the dictionary
  blocks, posting lists and key blocks it needs. Docids are per segment, in key order.
- Merges (2026-12-02): segments fall in size tiers by live documents (powers of 8). Eight
  segments of one tier merge into one; otherwise a segment more than a quarter deleted is
  rewritten alone, without its deleted documents. One merge runs at a time, over as many
  messages as it needs (4B instructions each, `MERGE_STEP_INSTRUCTIONS`), and resumes after an
  upgrade from its saved state (region 22); its inputs are not capped. The upkeep timer armed
  by `ingest_text`/`delete_docs` flushes while ops are pending and then runs the merges the
  policy picks; `admin_merge_step(budget)` runs up to `min(budget, 4)` of them on demand.
- Scoring is BM25 (`concorde-rank`, k1 = 1.2, b = 0.75) in 16.16 fixed point; the Router divides
  by `TEXT_SCORE_FRACTION_BITS` (`graph-kernel::text_wire`) so GQL sees fractional scores. Every
  fact a query reads lives in the images: one-byte norms, per-block impacts (max tf, min norm,
  stored for lists over 128 postings and built at query time for shorter ones), document
  frequencies, document counts and total lengths. Statistics are summed over the segments
  **including deleted documents** until a merge drops them, so no counter changes on each write
  and a merge can shift scores; hits never include deleted docs, and ties break by key
  ascending. Real-data evaluation (concorde-eval, 2026-12-01): mean nDCG@10 0.463 vs 0.116 for
  the former tf-sum. Per-field k1/b and other models wait for the definition catalog.
- Production target is wasm32 (root `.cargo/config.toml`; SIMD enabled), matching canbench.
- E2E cycle observations (PocketIC, single calls, measured on the former single mutable segment;
  to be remeasured on segments): ingest of 1 doc ≈ 8.3 M cycles (fixed overhead dominated — do
  not extrapolate linearly), flush-to-done ≈ 9.0 M, merge-to-done ≈ 26 M on the M=242 lifecycle
  fixture.
- (plan 0297 backfill-pull): adds durable regions 14/15 — the backfill
  registration cell + resumable cursor cell, bound by the backfill module through the shared
  `state::region()` accessor.
- Multi-index routing (2026-11-10): a graph may host several TEXT indexes (the knowledge demo
  indexes `Document.body` and `Document.title`). Each definition is provisioned its own text
  canister; the Router attach handshake writes `(label, property) -> canister` entries into the
  shard's `FederationRouting.text_targets`, pending ops carry that definition identity, and flush
  batches never mix two indexes' doc-key spaces. A definition without a target defers only its own
  queued ops. Backfill advances arm the same self-flush timer as direct ingest, so an index created
  after the canonical data already exists converges without unrelated DML.
- Cross-index score fusion (`@text-fusion`, 2026-11-10): a prepared query may declare
  `/// @text-fusion body,title` in its leading doc comment. The Router executes the plan's leading
  `TextScan` against each listed property's own TEXT index with the same query, sums the per-index
  identity scores per document key (saturating u32), re-sorts `(score DESC, key ASC)` and then
  applies the scan's top-k/threshold mode. The first listed property must be the scanned one;
  a missing index or a non-leading `TextScan` fails closed. Fusion is execution metadata, not GQL
  syntax, stripped from generated operation prose, and validated at `prepared apply` time (leading
  scan match, property interning, and Ready+attached coverage per fused property). The demo's
  canonical `document-text-search` uses it, so its body scan is fused with the title index.
- Writer authorization (2026-11-15): `ingest_text`/`delete_docs` accept the stored controller
  (Router) or an attached Graph shard writer (MemoryId 19); `search`, `search_candidates` and the
  other `admin_*` endpoints stay controller-only. The Router attach handshake attaches each live
  shard in one owner (`text_sync::attach_shard_to_text_canister`): the text canister authorizes the
  shard canister through the controller-guarded `admin_attach_shard_canister(shard_id, canister)`
  first, and only then is the target written into the shard's `text_targets`, so a shard never
  holds a target that rejects its delivery. A shard maps to exactly one writer canister:
  re-attaching a shard replaces its previous writer, and a canister already attached for another
  shard is rejected.
- Writer set follows the shard registry (2026-11-16): `admin_register_shard` attaches a shard
  registered after `CREATE TEXT INDEX` to every targeted TEXT definition of its graph through the
  same handshake (`text_sync::attach_shard_to_graph_text_indexes`); an exact replay of the
  registration converges that leg again. `admin_unregister_shard` detaches the shard from each
  distinct targeted text canister through the controller-guarded, idempotent
  `admin_detach_shard_canister(shard_id)` before it deletes the registry row. The e2e Router
  build leaves the attach legs to the PocketIC harness; the detach runs there too, like the
  vector detach. A `Dropping` definition (see the drop bullet below) is skipped by both legs:
  a new shard never becomes its writer, and its canister may already be deleted.
- DML sync (plan 0297 dml-pending-flush; durable since 2026-11-21): DML stages catalog-gated
  ops in heap memory only while the mutation runs. When the mutation commits, and before a
  read inside the same program, the staged ops become `TextDocument` rows of the durable
  derived-index outbox (graph MemoryId 46; `crates/graph/src/index/text_pending.rs`). Delivery
  reads only those rows and ships deterministic ≤2 MiB batches to `ingest_text`/`delete_docs`;
  a row is removed only after its call returns `Ok`, so unconfirmed ops survive traps,
  retries, and Graph canister upgrades, and are replayed by idempotent key-based delivery.
  Text rows are outbox-only and ordered per definition: they never enter the failure-only
  repair journal (MemoryId 41) or the mutation-linked index pending floor, and a text row left
  behind never holds up property, vector, or other text rows. A definition's first failure in
  a drain stops its later batches for that drain. A writer-guard rejection (`CANISTER_REJECT`
  on `ingest_text`/`delete_docs`) is permanent until re-attachment, so it parks that
  definition instead: its rows stay durable, later drains skip it without a call and it no
  longer keeps the maintenance timer armed; other definitions keep delivering. The graph leg of
  the attach handshake (`admin_set_text_canister`) releases the parked definition and arms the
  timer. The parked set itself is heap state, so after an upgrade a parked definition is tried
  once more and parks again if still refused.
- `DROP TEXT INDEX` (ADR 0037 §Resource deletion, 2026-11-22): fails closed while a backfill
  build is active. A targetless (dev-mode) definition's row is removed directly. A provisioned
  definition is first marked `Dropping`: planner-invisible, DML-inert, never attached again,
  refused by a backfill migration, and its logical name and (label, property) stay taken. Every live shard then retires the
  definition (`admin_retire_text_target`): its `text_targets` entry becomes `Retired`, and the
  drain discards that definition's outbox rows without a call — including rows a mutation still
  in flight persists later — and a parked definition is released so the discard runs. Then
  Provision stops and deletes the canister (`delete_resource`), and only after it confirms does
  the Router clear its issuance record and remove the row. A failure leaves the row `Dropping`;
  repeating the drop resumes, and every step is idempotent.
- Known v1 limitations: multi-shard fan-out is deferred (single home shard).
- Candidate endpoint (plan 0344): `search_candidates(query, keys)` (stored-controller
  guard only, never the provision relay guard) accepts a strictly ascending key slice of
  at most 256 entries and returns **all** matching scores — a top-`keys.len()` search in which
  each segment treats every docid outside the candidates' docids as deleted — ordered
  `(score DESC, key ASC)`, deleted documents excluded, unknown keys skipped, scoring
  unchanged. Focused canbench arm `bench_query_term_candidates_capped` (same dense
  fixture as the top-100 arm, first 256 live keys); its 2.79M-instruction baseline was measured
  on the former single mutable segment and is re-persisted with the segment engine.
- Compound lowering (plan 0329): a combined `WHERE text_score(v.prop, $q) cmp t` +
  `ORDER BY text_score(v.prop, $q) DESC LIMIT k` predicate fuses into ONE
  `TextScan { mode: ThresholdTopK }` when both halves reference the same
  (variable, property, query); the Router retains the threshold on the score-ranked canister
  window first, then truncates to the literal limit (top-k of the threshold-filtered set).
  A mismatch on any of (variable, property, query) never fuses and fails closed downstream.
  Literal-LIMIT parity with the top-k mode holds; the threshold bound may be a literal or a
  parameter. Canister-side `min_score` pushdown (shrinking the Router window for highly
  selective thresholds) is recorded as a later optimization — Router-side filtering is
  already correct.

## Purpose

Define the contract for the Text Index canister: an optional derived search service over labeled
vertex properties (edges later), provisioned by `CREATE TEXT INDEX` and queried through the
`text_score(prop, query)` scalar ([extension-syntax.md](../gql/extension-syntax.md)). Engine
decision, alternatives, and measured
evidence live in [ADR 0077](../adr/0077-text-index-engine.md) and
[the research investigation](../investigations/2026-08-23-text-index-design-research.md); this
document records the steady-state contract those imply.

## Ownership boundaries

| Concern | Owner |
|---|---|
| Index definitions, analyzer identity, activation/readiness | Router (catalog), mirroring Property/Vector patterns |
| Canonical property values | Graph shards (unchanged; text index is derived state) |
| Tokenization + normalization (analyzer) | Text canister (analyzer module; pluggable identity registered in the definition) |
| Segments, deletions, merges | Text canister |
| Scoring formula + weights | Text canister ranks by BM25 with default parameters; per-index parameters move to the definition catalog when it owns them |
| Fan-out orchestration and result merge | Router (same-subnet composite queries; cross-subnet falls back to parallel updates) |

`gleaph-gql` / `gleaph-gql-planner` never contain engine or analyzer logic.

## Engine shape (fixed by ADR 0077, amended 2026-12-02)

- Immutable **segments** in the shared `concorde-segment` format: header, field table, sections
  and an xxh3 footer; front-coded term blocks (about 4 KiB) and key blocks (256 keys); docids in
  key order; per-document one-byte norms; impact tables (max tf + min norm) aligned to 128-doc
  blocks for lists longer than 128 postings. Flushes write them; merges replace them.
- Images live in raw 64 KiB stable pages (a page belongs to one segment or to the free list)
  and are read by range through the `Source` trait; only term and key indexes and norms stay on
  the heap.
- Deletions: per-segment bitset containers (64 Ki docids each). A document update is a delete
  of its live copy plus an insert in the new segment; merges drop deleted documents.
- Statistics: summed over the segments as written, deleted documents included until a merge
  drops them; no global stats record.
- Query execution: DAAT disjunctive top-k with whole-total block-max skipping per segment,
  allocation-free driver, integer fixed-point scores, deterministic tie-break (score desc, key
  asc). Pruning structure reference-ported from RISE (MIT; see investigation D1 note ²).
- All replicated paths (flushes, merges) are fully deterministic: no hash-order iteration, sort
  keys include ids; a replica given the same op sequence writes byte-identical images; timers
  are consensus-executed.

## Analyzers

Four registered pipelines (creation-fixed per index definition; plan 0330 spike + 0331/0334
landings + plan 0332 default promotion + plan 0341 korean + plan 0343 per-index opt-in):

- **`multilingual` (id 0, DEFAULT — plan 0332, branded koine)** — the script-dispatched
  composite: whole-text NFKC + lowercase pre-pass → UAX #29 segmentation → deterministic
  codepoint-range script classification (NO statistical language detection) → per-run layers:
  {kanji∪kana} runs through the mecab engine when kind `Japanese` is loaded (else bigram
  fallback — plan 0343), pure-Han runs through v1 bigram (zh/ja ambiguity: bigram is
  correct for both), Hangul runs through the mecab engine when kind `Korean` is loaded
  (else the 조사/어미 closed-class suffix strip — plan 0343), with 받침
  allomorphy, surface+stem dual emission), Latin words through surface+Porter stem (non-English
  Latin over-stem accepted and recorded). Its {kanji∪kana} layer delegates to the id-2 mecab
  analyzer, so it inherits the plan 0339 variation-selector strip and the kana counter-variant
  fold (ヶ/ヵ → ケ) on Japanese content; the composite's own whole-text pre-pass copy remains
  (plan 0339 wired ids 1/2; pure-Han/Hangul/Latin runs carry no kana counter variants, so the
  fold is a no-op there). Deterministic and idempotent (monotone: re-analysis
  of the joined units preserves every unit). Module: `analyzer_multilingual.rs`; DDL identifier
  stays `multilingual` (the Meilisearch precedent: crate charabia, config field descriptive).
  The ABSENT `ANALYZER` clause, the provision default, and the DDL admission default all
  resolve to 0 with NO kinds selection (plan 0343) — the default index path is dict-less
  koine and requires no dictionary; the Provision canister supplies a dictionary
  automatically only when the definition pins kinds through `WITH DICTIONARY` — a newly
  provisioned dictionary-carrying index reaches Ready with ZERO manual dictionary steps. Per-doc analysis
  cycles (canbench, ASCII fixture): composite 131.3K vs bigram 113.2K instructions (~16%
  Latin-layer overhead; the Japanese mecab layer rides the id-2 engine cost).
- **`unicode_bigram` (id 1, non-default)** — Unicode segmentation + per-segment shared
  pre-pass (NFKC + lowercase + variation-selector strip) + the kana counter-variant fold
  (ヶ/ヵ → ケ) applied per segment BEFORE the CJK run accumulates, so the run bigrams form
  over folded chars and non-CJK tokens emit folded; CJK character runs expand to overlapping
  bigrams (lone characters stay unigrams); ASCII words whole; NO rule layers (no Porter
  stem, no 조사 strip). Trigram indexing is a separate future index kind, not part of v1.
- **`japanese` (ANALYZER_ID=2, plan 0334; renamed from `mecab` in plan 0343, id unchanged)**: MeCab-format ipadic 2.7.0 Viterbi lemma units over the
  `morph-dict` byte-image engine (derived from MeCrab, MIT OR Apache-2.0) — whole-text shared
  pre-pass (NFKC + lowercase + variation-selector strip), per-line bounded common-prefix search + Viterbi, ipadic base-form
  (基本形, feature column 6) for content words with particles/auxiliaries/symbols dropped, all
  parameterized by the Japanese `DictionaryProfile`, then the kana counter-variant fold
  (ヶ/ヵ → ケ) applied to the EMITTED units only. Deterministic and strict-idempotent;
  100% unit-sequence parity with the previous vibrato engine (plan 0333 gate). The dictionary is
  NOT in the wasm (1,790,448 B after plan 0342 removed region 17 and added the framed path,
  −6,686 B): stable region 16 carries the MPD container
  (52,931,159 bytes total — the four images sum to 52,930,923: sys.dic 49,199,027 + unk.dic
  5,684 + matrix.bin 3,463,716 + char.bin 262,496 — plus the 8-byte MPD header and the
  228-byte entry table; about $0.058/month), uploaded via relay-guarded `admin_upload_dict_chunk` in two
  transport modes (plan 0335; framed mode per plan 0342): RAW (≤ 1 MiB/call, raw contiguous appends into region 16;
  the manual path for directly-installed canisters — unreachable from provisioning targets,
  whose relay auto-finalizes — byte-identical to the pre-0335 shape) and FRAMED (plan 0342:
  the catalog artifact is N INDEPENDENT zstd frames, each ≤ `MAX_DICT_COMPRESSED_CHUNK_BYTES = 1,945,600`
  compressed — the cross-subnet 2 MiB inter-canister payload limit minus Candid/envelope
  headroom; the relay sends ONE FRAME PER CALL (~8 calls for the 11.0 MB zstd-19 framed
  artifact, +0.56% vs single-frame), the text canister verifies THAT frame's digest
  (xxh3_128 over the received bytes == the record's `frame_digest`) and decompresses IT
  immediately into region 16 — compressed bytes are NEVER persisted, region 17 is deleted).
  `admin_finalize_dict_upload` accepts the same trailing mode: RAW verifies one streaming
  xxh3_128 over region 16 (bounded windows — no full-container copy; exact replay
  idempotent); FRAMED verifies the total raw length against the declared record (the final
  truncation/bomb gate) then the raw digest via a ONE-PASS streaming hash over the whole
  region 16 (案A: the per-call accumulated re-hash is removed — O(N) once at finalize, not
  O(N²/2) across upload calls), then runs the same structural validation + resident-set
  materialization — the end state is byte-identical to the raw path. Decompression is spread
  across the relay calls (each frame decoded on its own call), so the single-finalize
  decompression budget gate is gone; the finalize is an O(N) one-pass hash + validation. The provision relay caller is a SECOND authorized
  principal on exactly these two endpoints (plan 0335 §5-2: init arg `dict_relay_caller`,
  durable region 18; all other `admin_*` endpoints keep controller-only guards;
  `admin_get_dict_status` is an unguarded read-only query). Shared wire shapes and the
  `dict_required` predicate live in `gleaph_graph_kernel::provisioning::dictionary` (single
  source of truth; the text canister re-exports, no copies). Upgrade rebind = structural
  container validation + resident-set memcpy over batched stable reads — NO decode, NO
  full-container copy: the resident set is ~21 MB (matrix.bin + char.bin + unk.dic + sys.dic
  trie/word-params), the feature-string region stays lazy over stable memory (measured hot set
  ~472 KiB of pages per MB of text). Measured rebind delta 59,900,850 cycles (plan 0335 gate 6, same-run bare-canister baseline;
  matching the 0334 measurement 59,900,562 within 288 cycles) vs the
  4,752,264,345-cycle eager-decode baseline (79x). Native throughput 0.5-0.6x vibrato
  (bounded-lookup engine); the DDL clause contract lives in
  [extension-syntax.md](../gql/extension-syntax.md).
- **`korean` (id 3, plan 0341)**: the same `analyzer_mecab` engine over the mecab-ko-dic
  2.1.1-20180720 container under the Korean `DictionaryProfile` (lemma = feature column 3;
  PREFIX drop set over the first `+`-separated subtag of column 0 — ko-dic compound tags
  like `VV+EC`/`ETM+NNG+JC` make exact-match unusable; SL/SH kept as content-bearing).
  The profile binds once at load (`profile_for`); dispatch shares the id-2 entry point.
  Region 16 carries the ko-dic MPD container (101,411,116 B → zstd-19 20,268,014 B, ~19.3
  MiB, within the 32 MiB provision cap); resident set ~64.3 MB (sys.dic prefix 43.5 +
  matrix 20.6 + char 262 KiB + unk 4 KiB; feature region lazy). Headline recall:
  학교에서 → [학교] (MeCab-CLI parity). `dict_required` = {0, 2, 3} (kernel SSOT).
  Engine fix exposed by the asymmetric ko-dic matrix (3822x2693): the connection-cost
  bounds check followed the index formula's stride dimension (was invisible for square
  ipadic 1316x1316). DDL `ANALYZER korean` admission + provision analyzer→catalog
  mapping are provision/Router-owned (pH); the text side only widens its open gate and
  dispatch. Raw bomb gate widened 64 → 128 MiB (text-owned `MAX_DICT_TOTAL_BYTES`):
  the 32 MiB provision cap constrains COMPRESSED frames, so the raw gate must admit
  the 101.4 MB container. Todo-3 relay leg (E2E, `text_score_query`): korean catalog
  entry seeded via framed ingress (13 frames, 20,296,693 B total), `ANALYZER korean`
  DDL → relay auto-supplies ko-dic → Ready with zero manual dict steps → GQL recall
  (학교 → 2 docs, 공부 → 1, zebra discriminates); unseeded analyzer-3 DDL fails closed
  with no definition row; re-provision replays idempotently. Budget (redefined,
  post-0342): max per-frame upload 4.87B (< 10B), finalize one-pass hash 0.56B
  (< 5B); relay provision-side delta ~1.53T cycles; relayed canister memory_size
  ~381 MB (stable ~235 MB incl. buckets); stable $/month ~$0.111 at the $0.058-per-
  52.9 MB rate.

### Per-index dictionary opt-in (plan 0343)

Dictionaries are opt-in PER INDEX, not per canister-fleet: `CREATE TEXT INDEX ...
[ANALYZER <name>] [WITH DICTIONARY <japanese|korean> [, ...]]`. The kinds selection
is creation-fixed like the analyzer (the migration statement must pin the same kinds
or fail closed). Topology is per-index: one `TextIndex` definition issues one
`TextCanister` with a singleton `TextMeta{analyzer_id, kinds}` and an isolated
region-16 container — no cross-canister dictionary sharing, so no multi-index layout
decision was needed.

- **Wire**: `TextCanisterInitArgs.kinds: Option<Vec<DictKind>>` (`None` = empty =
  no-dict default; Candid fills only missing-optional, keeping old senders decodable).
  `DictKind{Japanese, Korean}` is kernel-owned (`graph-kernel/.../dictionary.rs`);
  canonical kind strings `japanese`/`korean` are locked; kinds ride to the canister
  through the provision kinds→init-args packing (provision-stream owned).
- **Strict matrix** (kernel `dict_required(analyzer, kinds)` SSOT, mirrored at Router
  admission): 1 takes none; 2 takes exactly `[Japanese]`; 3 takes exactly `[Korean]`;
  0 takes any SUBSET of `{Japanese, Korean}` (empty = dict-less koine). The Router
  definition row pins the validated kinds (`TextIndexDefRecord.kinds`, V2 envelope —
  V1 bytes panic fresh-reinstall, pre-production no-migration rule).
- **Kind-driven load**: the single global `(Analyzer, DictKind)` slot resolves the
  profile once at open/finalize from the KIND (`profile_for_kind`), not the id — the
  old id-driven dispatch is gone. Multi-kind selections pass admission (representable)
  but fail closed at the relay preflight (before the first upload) and at the canister
  open (`len > 1`) until the single-container layout for two dictionaries is decided.
- **Koine per-path fallback**: `loaded_kind()` drives each script path — Japanese
  runs need `Japanese` loaded (else bigram fallback), Hangul runs need `Korean`
  loaded (else the legacy 조사/어미 strip); dict-less koine (id 0, no kinds) analyzes
  without any dictionary and no longer panics.
- **E2E status**: kinds ride the provision args into `TextCanisterInitArgs.kinds`
  (`ProvisionGraphArgs.text_kinds: Option<Vec<DictKind>>` — `Option` because Candid
  only fills missing optional fields, per the kernel `init_args.rs:107` precedent;
  empty/`None` keeps the pre-0343 init wire and relays zero calls). Relay E2E is green
  on the strict surface: `ANALYZER japanese WITH DICTIONARY japanese`,
  `ANALYZER korean WITH DICTIONARY korean`, and the single-kind composite
  `ANALYZER multilingual WITH DICTIONARY japanese` (Korean recall runs the legacy
  strip path; the multi-kind composite awaits the undecided multi-container layout).
  Post-upgrade reopens carry no install-arg selection, so the persisted meta stays
  the kinds SSOT (empty selection skips the match — fail-safe direction).

### Shared normalization + Japanese folding (plan 0339, ported to morph-dict in plan 0340)

A single normalization module, `morph_dict::normalize` (the external `morph-dict` crate),
is the choke point for the wired pipelines (ids 1 and 2; koine's Japanese layer inherits it
through the id-2 delegation). Two pure, deterministic steps apply at different stages:

- **Pre-pass (before tokenization): NFKC → Unicode lowercase → variation-selector strip.**
  The strip removes U+FE00–FE0F, U+180B–180D, U+180F, and U+E0100–E01EF. It is safe
  pre-tokenization because no ipadic surface (entry text) contains a variation selector —
  verified at test time by byte-scanning every valid-UTF-8 field of the four dictionary
  images (sys.dic's binary table regions carry two coincidental 4-byte collisions that
  decode as nothing, so the predicate is a selector inside a valid-UTF-8 field, not a raw
  byte scan). Without the strip, 葛󠄀-style sequences (base + U+E0100) survive NFKC, ride into
  analysis, break dictionary/token identity, and drop recall for 人名/地名/official text.
- **Emitted-unit fold: ヶ/ヵ → ケ.** Applied to EMITTED UNITS ONLY, never to pre-mecab
  input. ipadic surfaces contain ヶ (茅ヶ崎, 関ヶ原), so folding pre-tokenization would
  rewrite the input away from the dictionary and damage Viterbi matching; folding the
  emitted lemma/surface units instead preserves dictionary fidelity while unifying the
  index/query space (3ヶ月 ⇄ ３ケ月 recall). The fold is idempotent and adds no error paths.

Index/query parity is structural: both sides run the same `analyze` entry points, so both
fold identically through the same functions. Known limitations (recorded, not silently
ignored): the hiragana counter 3か月 is NOT folded (unconditional か→ケ would merge the
particle か; context-dependent folding deferred), 箇/個所-style context variants are deferred,
々/〆 and 異体字 equivalence-class folding are out of scope (the latter needs a character-
variant table and belongs to the future dictionary-profile architecture), and Korean/Chinese
variant folding is out of scope (the ko-dic profile landed in plan 0341 without a variant
fold; a UniDic profile is future work).

Selection evidence (plan 0330 spike, measured): vibrato 228 KB engine / 8.0 MB zstd dictionary (0330 baseline; superseded by the morph-dict engine 0334) /
51.8 MB heap / ~400k chars/s vs lindera 48 MB wasm (path-only dictionary API, wasm-embedded-only),
sudachi absent from crates.io + 117 MB dictionary, rule-stemmer smallest but coarse (kanji stems,
no lemmas). Recorded in `plans/0330-text-analyzer-spike.md`.

**Language coverage (measured, plan 0330/0331 cross-language fixtures):**

- `unicode_bigram` is the multilingual baseline: Han runs bigram (Chinese works — standard CJK
  strategy), Latin words whole (no stemming: `running` never matches `run`), kana bigrams.
- `japanese` (id 2, formerly `mecab`; the ipadic Viterbi engine; vibrato-era measurements
  transfer — parity-proven, plan 0333) is **Japanese-only in practice**: its ipadic lexicon
  fragments Chinese mid-word (知识图谱 → 知/识图; query 数据库 misses) and Korean emits ZERO units
  (ipadic has no Hangul category; tokens are dropped). Measured in
  `crates/text-analyzer-spike/tests/cross_language.rs` — `ANALYZER japanese` must not be
  selected for Chinese or Korean content.
- Korean: `unicode_bigram` keeps whole eojeol tokens with particles attached (학교에서 never
  matches a 학교 query) and the ipadic engine drops Hangul entirely. Both recorded fixes have
  since landed: the dictionary-free 조사/어미 suffix strip inside `multilingual` (id 0, plan
  0332; the Hangul fallback when kind `Korean` is not loaded, plan 0343) and the `korean`
  analyzer (id 3, plan 0341) over the `mecab-ko-dic` container through the morph-dict pipeline
  (학교에서 → [학교]). Korean content should select `korean` or `multilingual`, not
  `unicode_bigram` or `japanese`.

**Tier-0 rule analyzer family (superseded 0332 — landed as the dictionary-integrated composite):** the remaining
recall gaps (Korean 조사, English stemming, Japanese inflection) are all
rule-closable without dictionaries. They compose into ONE script-dispatched composite analyzer
(candidate `ANALYZER_ID=3`, name `rule_multilingual` — strategy-named like id 1, no dictionary):
UAX #29 segmentation, deterministic Unicode-script classification per run (no statistical
language detection), then per-script rule layers — Han runs: v1 bigram expansion; kana-tailed
runs: the 0330-measured Japanese stem FSA (走った → +走); Hangul runs: 조사/어미 suffix strip
(closed-class tables with 받침 allomorphy, enumerated irregulars) emitting surface+stem;
Latin words: surface + Porter stem. Surface+stem dual emission keeps precision while adding
recall; postings grow ~1 unit per inflected/Latin word. Deterministic and idempotent by
construction (pure text functions). It does NOT deliver dictionary-grade lemmas (Japanese
走る-grade recall remains ANALYZER_ID=2's role), Chinese word boundaries (bigram remains the
Chinese strategy), or Korean irregular-verb completeness beyond enumerated tables. Korean
조사 stripping + English Porter + Japanese stem FSA are small enough to land as one plan
(working title 0332); the quality upgrade path for Korean stays a morph-dict × mecab-ko-dic
spike (reusing the 0331 region-16 dictionary machinery if a dictionary-based analyzer is
ever adopted).

**Dictionary-integrated composite (LANDED plan 0332 as id 0 — production-precedented):** the composite
carries a DICTIONARY-BACKED layer — the charabia pattern (Meilisearch's production
tokenizer) dispatches per detected script/language to specialized segmenters including
dictionary-backed ones (Japanese = lindera + IPA-dict, Korean = lindera KO-dict, Chinese =
jieba; see the charabia README language table). The Gleaph shape: script-run chunking over
the NFKC pre-pass, then {kanji∪kana} chunks → the mecab engine (ipadic lemma, the 0334 dictionary
machinery), Hangul chunks → 조사 strip layer, Latin chunks → Porter, pure-Han chunks → bigram
(fundamental zh/ja ambiguity: bigram is safe for both). Since 2026-12 every CJK chunk also
emits its bigrams as a separate term space (a `\u{1F}` prefix, `BIGRAM_FIELD`), so a
{kanji∪kana} chunk yields lemmas plus bigrams: measured with concorde-eval (BM25,
nDCG@10), lemma+bigram scores 0.571 on MIRACL-ja and 0.651 on MLDR-ja against 0.543 / 0.597
for lemmas alone and 0.546 / 0.643 for bigrams alone, at about 2.9× the lemma-only index
(0.85× the raw text on MIRACL-ja). A kanji+kana word is one chunk (the per-character run
split once cut 走った into 走 + った before the dictionary saw it). Consistency holds because index-time and
query-time run the same composite; per-chunk dispatch loses sentence context across script
boundaries (accepted, same as charabia). Implementation deltas vs the pure-rule composite:
generalize the region-16 dictionary machinery from id-2-specific to the shared `DICT_REQUIRED`
gate ({0, 2, 3} since plan 0341) and include the morph-dict engine (getrandom-free — verified). The
id-2 pure-Japanese analyzer coexists: the composite is the multilingual single-index answer;
per-language indexes remain the precision-maximal shape (the ES multi-fields pattern is the
N-index equivalent).

**Performance roadmap (morph-dict engine — opportunistic, recorded 2026-09-05):** measured
native throughput is 0.47–0.62× the vibrato engine (plan 0334 gate ≥0.5×); per-doc analyze
is ~40K instructions of the ~8.3 M ingest/doc baseline, so closing the gap moves ingest cost
by only a few percent — implement only on a trigger below. Levers, with vibrato-author
evidence (Kanda, "MeCab互換な形態素解析器Vibratoの高速化技法", LegalOn Technologies
Engineering Blog 2022-09-20; all numbers native, mecab-ipadic 2.7.0):

- **Codepoint-unit trie** (Crawdad-style: patterns as codepoint sequences, not UTF-8 bytes —
  3 transitions/char → 1): −12.3% analysis time on ipadic. COST: sys.dic's trie section
  becomes a morph-dict-owned layout (MeCab-format compat is dropped) + a builder is needed;
  `sys_dic::from_parts` already owns the parser. Second IC payoff: the DMT page-charge model
  (5,000 instr/4 KiB page, uniform heap/stable) rewards any hot-structure shrink.
- **Persistent scratch arena** (lattice nodes/edge/slot vectors, single-threaded pinned
  analyzer): kills per-sentence allocation churn (the recorded 0334 residual). Cheapest
  lever; estimate 5–15% pending profile.
- **Feature-read short-circuit** (bounded POS-prefix read for the drop decision before the
  full feature string): the feature region is only ~5% of bytes read — minor.
- **Frequency-ordered context-ID mapping** (reorder matrix IDs by training-corpus usage
  frequency): −3.4% on ipadic (3.3 MiB matrix fits in L3) but −35.6% on unidic-cwj's
  459 MiB matrix — implement ONLY with a UniDic-class dictionary (pairs with the
  vibrato-rkyv/compact-matrix reconsideration trigger).
- **IC-specific**: DMT page charges make compact hot structures (bitset connector,
  vibrato 0.5.x dual-connector pattern; codepoint trie) reduce BOTH instructions and
  touched pages; wasm SIMD is available on IC but vibrato's simd is nightly AVX2 — a wasm
  port is a long-shot research item.
- Triggers: mass backfill where analyze dominates ingest cost; UniDic-class dictionary
  adoption; measured query-latency complaints (queries are short — unlikely).

## Lifecycle and lag semantics (mapping onto derived-state contracts)

| Phase | Behavior | Lag class |
|---|---|---|
| DML on indexed text property | Op staged during the mutation (catalog-gated) and persisted as a durable outbox row (MemoryId 46) at commit; drains ship deterministic ≤2 MiB batches to `ingest_text`/`delete_docs`; a row is removed only after confirmed delivery; key-based idempotent replay; survives Graph upgrades | Under-posted until delivery completes |
| Backfill (`CREATE TEXT INDEX` on existing data) | Migration-driven bounded Register/Build steps over frozen canonical export scopes per [ADR 0059 §Text build kind](../adr/0059-create-index-migration-backfill.md) (implemented 2026-08-26, plan 0297); cursor-resumable across Router upgrades; seal gates on scan-done AND flushed watermark; readiness flips exactly once | Invisible to queries (`Backfilling`) until convergence |
| Merge | Tiered merges run over bounded messages and resume after upgrades; a query sees the inputs until the output is published, then the output; deletions made during the merge are applied to the output at publish | No lag: results are unchanged except through the statistics |
| Delete/update | Deletion bit on the live copy, set when the op is sealed; the document leaves the statistics when a merge drops it | Hidden from results at flush; statistics over-count until merge |
| `DROP TEXT INDEX` | Definition `Dropping` (invisible) → shards retire the definition and discard its rows → Provision deletes the canister → row removed | Invisible from the first step; no query reaches the canister |

Reads are query calls (free, 5 B instructions, 1 GiB stable reads) and therefore eventually
consistent, matching the Property-postings rows in
[derived-state-query-semantics.md](derived-state-query-semantics.md), where the `ReadMode`/lag
rows for TEXT are recorded.

## Region map (MemoryId plan, ratified at wiring time)

One `MemoryManager` in the text canister; ≤255 ids; one structure per id. The numbering lives in
`crates/text-canister/src/state.rs` next to the manager:

| MemoryId | Content |
|---|---|
| 0 | meta cell: layout header, analyzer id and kinds, dictionary lifecycle |
| 1 | segment registry `BTreeMap<SegmentId, SegmentRow>`: each live segment's pages, byte length, documents and deleted documents |
| 7 | deletions `BTreeMap<(SegmentId, u32), DeletedBits>`: 64 Ki docids per container |
| 9 | pending-ops FIFO deque (payloads in the shared blob arena) |
| 11 | controller cell |
| 12 | shared slot blob arena (pending op payloads) |
| 14, 15 | backfill registration cell and resumable cursor cell (plan 0297, bound by the backfill module through `state::region()`) |
| 16 | analyzer-2 dictionary blob (RAW contiguous appends or FRAMED per-frame decode — plan 0342; upload/finalize contract in the analyzer section) |
| 18 | provision relay caller cell (`Cell<Principal>`; the second authorized principal on the two relay endpoints) |
| 19 | attached Graph shard writers (`BTreeMap<Principal, u32>` shard canister → shard id; written by `admin_attach_shard_canister` and `admin_detach_shard_canister`) |
| 20 | segment image pages (raw 64 KiB pages) |
| 21 | free page list (stable `Vec<u32>`) |
| 22 | running merge: inputs and saved `concorde_segment::Merge` state (`Cell`) |
| 23 | running merge's spool: (stream, page index) → page of region 20 |
| 24 | docids of merge inputs deleted after the merge started |

Regions 2–6, 8, 10 and 13 held the former single mutable segment (term dictionary, posting and
impact blobs, docid ↔ key maps, live statistics, merge cursor, term strings) and are unused since
2026-12-02. Region 17 (plan 0335 compressed MPD staging) was deleted by plan 0342: compressed
bytes are never persisted; each relay frame is decoded immediately into region 16.

## Budgets and capacity

Measured @M=2000 docs (seed 20260823 fixture family): build 188.80 M instructions (~94 k/doc),
m3/top-10 query 15.78 M (tf-scored 17.25 M), storage 141–193 KB logical bytes. Formula model,
worked examples, and the soft/hard split thresholds (350/400/450 GiB) carry over from
[capacity-planning.md](capacity-planning.md); TEXT region growth rows are recorded there.

Analyzer-2 landing costs (plan 0331, measured): text-canister wasm 1,790,448 B (pocket-ic build,
plan 0342 + 案A) — inside the ~2 MB gate with NO dictionary bytes embedded; the OLD
single-finalize zstd decode + tokenizer build measured 4,752,264,345 cycles on PocketIC (plan
0331), but plan 0342 removes the single-call decompression spike by decoding each frame on its
own relay call; the finalize is now an O(N) one-pass region-16 hash (案A) + structural
validation + resident-set materialization. Heap-resident dictionary after load ~52 MB; the per-frame decode transient is bounded
(one frame's ruzstd window, ≪ the 0331 675 MB eager-decode peak).

## Non-goals (v1)

Proximity (slop) operators, highlighting/snippets, fuzzy matching
(SplitFstReader), trigram substring indexes, multi-shard text fan-out (the Router's
single-home-shard `TextScan` path is wired; a graph with more than one live shard fails
closed), edge-property text indexes.
Each has a recorded trigger in the investigation's staging notes.

## Cross-links

- [ADR 0077](../adr/0077-text-index-engine.md) — engine decision and evidence.
- [ADR 0054](../adr/0054-provisioned-logical-graph-topology-and-resource-activation.md) — resource
  topology and remaining partition-strategy open item.
- [ADR 0059](../adr/0059-create-index-migration-backfill.md) — migration-driven backfill to
  extend with a Text kind.
- [capacity-planning.md](capacity-planning.md) — platform limits and threshold framework.
- [property-index.md](property-index.md) / [vector-index.md](vector-index.md) — sibling derived
  services sharing lifecycle vocabulary.
