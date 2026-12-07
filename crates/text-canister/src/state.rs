//! Stable state and operations for the Text Index canister (ADR 0077 engine, plan 0294;
//! the index itself is immutable `concorde-segment` segments, see [`segments`]).
//!
//! ## Region map
//!
//! One `MemoryManager`; concrete numbering ratified at wiring time (plan 0294 slice 9) per
//! design/index/text-index.md ("Region map") and recorded here next to the manager:
//!
//! | `MemoryId` | Structure | Content |
//! |---|---|---|
//! | 0 | `Cell<TextMeta>` | magic/layout version, analyzer id and kinds, dictionary lifecycle |
//! | 1 | `BTreeMap<SegmentId, SegmentRow>` | segment registry: each live segment's pages, length, documents and deleted documents ([`segments`]) |
//! | 7 | `BTreeMap<(SegmentId, u32), DeletedBits>` | deleted docids per segment, 64 Ki docids per container ([`segments`]) |
//! | 9 | stable `VecDeque` of [`arena::BlobRef`] | durable pending ops FIFO (op payloads live in the arena): the documents not yet in a segment |
//! | 11 | `Cell<Principal>` | controller principal for admin guards |
//! | 12 | slot arena ([`arena::BlobArena`]) | pending op payloads; a blob of up to 15 bytes lives in its ref |
//! | 14 | `Cell<Option<backfill::BackfillRegistration>>` | text backfill build identity + lifecycle phase (`crate::backfill`) |
//! | 15 | `Cell<Option<backfill::BackfillCursor>>` | text backfill resumable pull cursor: next page sequence, opaque Graph cursor, done flag, ingested count |
//! | 16 | raw contiguous bytes | MPD container (MeCab-format ipadic 4-image set, plain appends during upload, see "Dictionary region") |
//! | 18 | `Cell<Principal>` | provision relay caller (plan 0335 §5-2: the Provision canister principal allowed on the two relay endpoints) |
//! | 19 | `BTreeMap<Principal, u32>` | attached Graph shard writers: shard canister → shard id, the callers `ingest_text` / `delete_docs` accept besides the controller (attached and detached by the Router through `admin_attach_shard_canister` / `admin_detach_shard_canister`) |
//! | 20 | raw 64 KiB pages | segment images; a page belongs to one segment or to the free list ([`segments`]) |
//! | 21 | stable `Vec<u32>` | free segment pages ([`segments`]) |
//! | 22 | `Cell<Option<MergeRow>>` | the running merge: its inputs and saved `concorde_segment::Merge` state ([`segments`]) |
//! | 23 | `BTreeMap<(u32, u32), u32>` | the running merge's spool: (stream, page index) → page of region 20 ([`segments`]) |
//! | 24 | `BTreeMap<(SegmentId, u32), ()>` | docids of merge inputs deleted after the merge started ([`segments`]) |
//!
//! Regions 2–6, 8, 10 and 13 (the mutable term dictionary, posting and impact blobs, docid ↔
//! key maps, live statistics, merge cursor and term strings of the single active segment) and 17
//! (plan 0335 compressed MPD staging, deleted by plan 0342) are gone: segments own those facts.
//! Layout version stays 1 (fresh-state policy; old state is disposable).
//!
//! ## Dictionary region (plan 0331, container swap plan 0334, plan 0332 widening to id 0)
//!
//! The dictionary-carrying (analyzer, kinds) pairs — the kernel `dict_required` set
//! (2+[Japanese], 3+[Korean], 0+any non-empty kinds subset) — keep their dictionary OUT
//! of the wasm: region 16 is a PLAIN
//! byte string carrying the MPD container (magic + layout version + entry table {name, offset,
//! len, sha256} + the four MeCab-format images: sys.dic + unk.dic + matrix.bin +
//! char.bin, 52,930,923 bytes for ipadic 2.7.0 utf8), appended in controller-supplied
//! chunks (`MAX_DICT_CHUNK_BYTES` per call, raw appends at the running offset). The
//! identity is a single `xxh3_128` over the container bytes, computed from a full region
//! re-read at `admin_finalize_dict_upload` (a ~53 MB transient copy at finalize ONLY)
//! and pinned in [`TextMeta`] with the declared length. States: `Absent` (fresh open),
//! `Uploading` (append-only, interrupted uploads fail the open loudly), `Finalized`.
//! With `dict_required(analyzer_id, &kinds)` true the open rebinds WITHOUT decode: structural container
//! validation + resident-set memcpy over batched stable reads (~21 MB: matrix.bin +
//! char.bin + unk.dic + sys.dic trie/word-params); the feature-string region stays lazy
//! over stable memory via the ic-morph-dict `StableImage` (eager rebind, NOT lazy
//! construction: the 5B query-call budget never pays dictionary construction). While
//! `Absent`, analyze-touching operations fail closed with a recorded message until
//! finalize lands. Id 1 (`unicode_bigram`) is dictionary-free and never touches region 16.
//!
//! ## Index lifecycle
//!
//! - **Pending log = the unsealed buffer.** `ingest_text`/`delete_docs` analyze and append
//!   durable pending ops; nothing searchable changes.
//! - **Flush seals.** A flush step takes a bounded FIFO prefix of the log, keeps the last op
//!   of each key, deletes every such key's live copy from the segments, and writes the
//!   prefix's upserts as one new immutable segment. Search sees exactly the sealed prefix (the
//!   "under-posted until flush completes" lag class).
//! - **Merge compacts.** Tiered merges join small segments and drop deleted documents
//!   ([`segments`], "Merge policy"); the canister's upkeep timer runs them after the log drains,
//!   and `admin_merge_step` runs them on demand. A merge spans as many messages as it needs,
//!   [`MERGE_STEP_INSTRUCTIONS`] each, and survives upgrades ([`segments`], "Resumable merges").
//! - **Arena slots are reused, not compacted.** An applied pending op's slot joins its class's
//!   free list; the arena never shrinks.
//!
//! ## Scoring: BM25
//!
//! Search ranks by BM25 (`concorde_rank`, k1 = 1.2, b = 0.75) in 16.16 fixed point
//! ([`gleaph_graph_kernel::text_wire::TEXT_SCORE_FRACTION_BITS`]) through
//! `concorde_segment::search`. Every fact it reads lives in the segment images: each document's
//! norm, each term's document frequency and impact table, and each segment's document count and
//! total length. Statistics are summed over the segments **including deleted documents** until a
//! merge drops them, so no counter changes on each write; scores can shift after a merge. Ties
//! break by key ascending.
//!
//! ## Determinism
//!
//! No hash-order iteration anywhere: semantic orders are explicitly chosen — FIFO for the
//! pending log, key order for docids within a segment and for tie-breaks, segment id order for
//! merge inputs and the merge policy's choices.

#![deny(clippy::wildcard_enum_match_arm, clippy::let_underscore_must_use)]

mod arena;
mod highlight;
mod operators;
mod parts;
mod quoted;
mod segments;

use std::collections::BTreeMap as HeapMap;

use crate::DictState;
use std::cell::RefCell;

use candid::Principal;
use concorde_segment::{Phrase, PhraseQuery, WordQuery};
use gleaph_graph_kernel::text_wire::TEXT_SCORE_FRACTION_BITS;
use ic_stable_memory_backend::DefaultMemoryImpl;
use ic_stable_structures::memory_manager::MemoryId;
use ic_stable_structures::{BTreeMap, Cell};
use ic_stable_variable_memory_manager::{MemoryManager, VirtualMemory};
use ic_stable_vec_deque::VecDeque as StableVecDeque;
use serde::{Deserialize, Serialize};
use std::io::Read as _;
use xxhash_rust::xxh3::xxh3_128;

use crate::analyzer::{ANALYZER_UNICODE_BIGRAM, Analyzed, Pipeline, dict_required};
use crate::analyzer_multilingual::Words;
use crate::{FlushReport, MergeStepReport, TextDoc, TextHit, TextIndexStats};
use gleaph_graph_kernel::provisioning::dictionary::{
    CompressedDictFinalize, CompressedDictUpload, DictKind, DictStatus,
    MAX_DICT_COMPRESSED_CHUNK_BYTES,
};
use gleaph_graph_kernel::provisioning::init_args::{TextDocumentLimit, TextPositions};
use gleaph_graph_kernel::text_wire::{
    CharSpan, MAX_SNIPPET_CALL_BYTES, MAX_SNIPPET_CHARS, TextPart, TextSnippet, TextWriteError,
    snippet_source,
};

use arena::{BlobArena, BlobRef};
pub(crate) use parts::Writer;
use parts::{Before, Completed, Content, Staging};
use quoted::Quoted;
#[cfg(any(test, feature = "canbench"))]
pub(crate) use segments::MERGE_FANOUT;
use segments::{MergeStep, SegmentIndex, SegmentMemories};

/// Whether a merge may go on in this message: under [`MERGE_STEP_INSTRUCTIONS`] on the IC. Off
/// the IC (unit tests, canbench's native runs) there is no counter, and a merge runs to its end.
fn within_merge_budget() -> impl FnMut() -> bool {
    #[cfg(target_family = "wasm")]
    {
        || ic_cdk::api::instruction_counter() < MERGE_STEP_INSTRUCTIONS
    }
    #[cfg(all(not(target_family = "wasm"), test))]
    {
        let mut left = MERGE_ANSWERS.with(std::cell::Cell::get);
        move || match left.as_mut() {
            None => true,
            Some(0) => false,
            Some(n) => {
                *n -= 1;
                true
            }
        }
    }
    #[cfg(all(not(target_family = "wasm"), not(test)))]
    {
        || true
    }
}

#[cfg(test)]
thread_local! {
    /// Tests stand in for the instruction counter: how many times a merge step may go on
    /// (`None`: always).
    pub(crate) static MERGE_ANSWERS: std::cell::Cell<Option<u32>> =
        const { std::cell::Cell::new(None) };
}

pub(crate) type Memory = VirtualMemory<DefaultMemoryImpl>;

// -- Guard rails: bounded loop budgets per call (fail-closed preflight checks). ----------

pub(crate) use gleaph_graph_kernel::text_wire::MAX_SEARCH_K;
/// Upper bound on UTF-8 query bytes; larger queries are rejected before any work.
pub(crate) const MAX_QUERY_BYTES: usize = 4_096;
pub(crate) use gleaph_graph_kernel::text_wire::{
    MAX_DOCS_PER_INGEST, MAX_KEYS_PER_DELETE, MAX_TEXT_PART_BYTES,
};
/// Upper bound on analyzed units per document (post-expansion, incl. CJK bigrams and stems),
/// over all its parts: what a document of [`TextDocumentLimit::MAX`] bytes holds at most as
/// one-letter words, one unit every two bytes. It guards the cost the byte limit bounds for
/// analyzers that emit more (a stem beside each surface form); a document over it is left out
/// like one over the byte limit.
pub(crate) const MAX_UNITS_PER_DOC: u64 = TextDocumentLimit::MAX.bytes() / 2;
pub(crate) use gleaph_graph_kernel::text_wire::MAX_CANDIDATE_KEYS;
/// Upper bound on bytes per `admin_upload_dict_chunk` call (ADR 0087 chunk analogy).
pub const MAX_DICT_CHUNK_BYTES: usize = 1024 * 1024;
/// Upper bound on the total dictionary blob length (fail-closed runaway guard; plan 0341
/// widens 64 MiB -> 128 MiB: the ko-dic container is 101,411,116 B raw while the 32 MiB
/// provision cap constrains the COMPRESSED frames, so the raw bomb gate must admit it).
pub(crate) const MAX_DICT_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
/// Pending ops applied per `admin_flush` call; repeat until [`FlushReport::done`].
pub(crate) const FLUSH_OPS_BUDGET: u64 = 512;
/// Analyzed units one flush step seals at most, unless its first op alone holds more (a step
/// always takes its first op, so a document of [`MAX_UNITS_PER_DOC`] units seals in a step of
/// its own): what bounds a step's work now that one op may hold a whole long document.
pub(crate) const FLUSH_UNITS_BUDGET: u64 = 1 << 21;
/// Merges published per `admin_merge_step` call at most (budget parameter clamps to this).
pub(crate) const MAX_MERGES_PER_STEP: u32 = 4;
/// Instructions one message spends on merging before it stops and saves the merge: well under
/// the 40B update ceiling, so the largest term a step handles whole still fits, and short
/// enough that ingest calls queued behind the timer wait seconds, not a whole long merge.
#[cfg_attr(
    not(target_family = "wasm"),
    expect(dead_code, reason = "the instruction counter exists on wasm only")
)]
pub(crate) const MERGE_STEP_INSTRUCTIONS: u64 = 4_000_000_000;
// The wire's score scale is the ranking layer's fixed point (module docs, "Scoring: BM25").
const _: () = assert!(concorde_rank::SCORE_SCALE == 1 << TEXT_SCORE_FRACTION_BITS);

const MAGIC: u64 = u64::from_le_bytes(*b"GLEAPHTX");
/// The analyzer-2 dictionary (plan 0331): durable region 16 (analyzer-2 dictionary blob) and the
/// dictionary fields of [`TextMeta`]. Layouts 1–4 fail loudly at open; fresh state is
/// required (pre-production rule).
// Layout version stays 1 while pre-production (states are disposable — structural changes
// do not bump; the number resumes meaning as an install-time guard at production).
const LAYOUT_VERSION: u32 = 1;

// -- Region map: MemoryId constants recorded next to the manager initialization. ---------

thread_local! {
    static MEMORY_MANAGER: RefCell<MemoryManager<DefaultMemoryImpl>> =
        RefCell::new(MemoryManager::init_with_policies(
            DefaultMemoryImpl::default(),
            TEXT_DEFAULT_BUCKET_PAGES,
            TEXT_BUCKET_POLICIES,
        ));
}

/// First extent, in pages, of regions [`TEXT_BUCKET_POLICIES`] does not list: the cells, the
/// registry and deletion containers, and the free page list.
const TEXT_DEFAULT_BUCKET_PAGES: u16 = 1;

/// Larger first extents for regions that grow with the corpus.
/// Persisted by the manager; must not change on reopen.
const TEXT_BUCKET_POLICIES: &[(MemoryId, u16)] = &[
    // Every pending op.
    (TEXT_BLOB_ARENA, 16),
    // The MeCab-format dictionary container: tens of MiB once uploaded.
    (TEXT_DICT_BLOB, 4),
    // Segment images.
    (TEXT_SEGMENT_PAGES, 16),
];

const TEXT_META: MemoryId = MemoryId::new(0);
const TEXT_SEGMENT_REGISTRY: MemoryId = MemoryId::new(1);
const TEXT_DELETED_DOCS: MemoryId = MemoryId::new(7);
const TEXT_PENDING_OPS: MemoryId = MemoryId::new(9);
const TEXT_CONTROLLER: MemoryId = MemoryId::new(11);
const TEXT_BLOB_ARENA: MemoryId = MemoryId::new(12);
/// Analyzer-2 dictionary blob (plan 0331); the backfill cells own 14/15 (see `backfill`).
const TEXT_DICT_BLOB: MemoryId = MemoryId::new(16);
/// Provision relay caller (plan 0335 §5-2): the Provision canister principal allowed on the
/// two relay endpoints (`admin_upload_dict_chunk`, `admin_finalize_dict_upload`) in addition
/// to the stored controller (Router). Anonymous sentinel = deny everyone.
const TEXT_DICT_RELAY_CALLER: MemoryId = MemoryId::new(18);
/// Attached Graph shard writers (text attach handshake): shard canister principal → shard id.
const TEXT_WRITER_SHARDS: MemoryId = MemoryId::new(19);
/// Segment images in 64 KiB pages ([`segments`]).
const TEXT_SEGMENT_PAGES: MemoryId = MemoryId::new(20);
/// Free segment pages ([`segments`]).
const TEXT_FREE_PAGES: MemoryId = MemoryId::new(21);
/// The running merge's inputs and saved state ([`segments`]).
const TEXT_MERGE: MemoryId = MemoryId::new(22);
/// The running merge's spool pages ([`segments`]).
const TEXT_MERGE_SPOOL: MemoryId = MemoryId::new(23);
/// Docids of merge inputs deleted after the merge started ([`segments`]).
const TEXT_MERGE_LATE_DELETES: MemoryId = MemoryId::new(24);
/// Documents whose last part has not arrived ([`parts`]).
const TEXT_STAGED_PARTS: MemoryId = MemoryId::new(25);

/// Binds one production region through the single `MemoryManager`; exposed so the
/// sibling [`crate::backfill`] module can bind its own cells on dedicated `MemoryIds`.
pub(crate) fn region(id: MemoryId) -> Memory {
    MEMORY_MANAGER.with(|manager| manager.borrow().get(id))
}

/// The canister's stable regions, bound from the production `MemoryManager` once per
/// process (first use) or supplied explicitly by tests on fresh memories.
#[cfg_attr(test, derive(Clone))]
pub(crate) struct TextMemories<M: ic_stable_structures::Memory> {
    meta: M,
    segments: SegmentMemories<M>,
    pending: M,
    controller: M,
    arena: M,
    dict_blob: M,
    /// Provision relay caller (plan 0335 §5-2): region 18, the Provision canister principal.
    dict_relay_caller: M,
    /// Attached Graph shard writers: region 19.
    writer_shards: M,
    /// Documents whose last part has not arrived: region 25.
    staged: M,
}

impl TextMemories<Memory> {
    /// Binds every production region through the single `MemoryManager`.
    pub(crate) fn production() -> Self {
        Self {
            meta: region(TEXT_META),
            segments: SegmentMemories {
                rows: region(TEXT_SEGMENT_REGISTRY),
                deleted: region(TEXT_DELETED_DOCS),
                pages: region(TEXT_SEGMENT_PAGES),
                free_pages: region(TEXT_FREE_PAGES),
                merge: region(TEXT_MERGE),
                spool: region(TEXT_MERGE_SPOOL),
                late: region(TEXT_MERGE_LATE_DELETES),
            },
            pending: region(TEXT_PENDING_OPS),
            controller: region(TEXT_CONTROLLER),
            arena: region(TEXT_BLOB_ARENA),
            dict_blob: region(TEXT_DICT_BLOB),
            dict_relay_caller: region(TEXT_DICT_RELAY_CALLER),
            writer_shards: region(TEXT_WRITER_SHARDS),
            staged: region(TEXT_STAGED_PARTS),
        }
    }
}

// -- Stable records -----------------------------------------------------------------------

/// Layout header, the pinned analyzer and the dictionary lifecycle; layout changes require
/// fresh state (pre-production simplicity: no migrations).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct TextMeta {
    magic: u64,
    layout_version: u32,
    analyzer_id: u32,
    /// Selected dictionary kinds pinned at creation (plan 0343): canonical sorted
    /// `DictKind` vec, empty = no dictionary (the default — koine falls back to bigram
    /// on CJK paths). Recorded alongside `analyzer_id`; every `dict_required` gate
    /// reads this pair. Layout changes require fresh state (pre-production).
    kinds: Vec<DictKind>,
    /// Whether the index keeps positions for phrase queries, pinned at creation like the
    /// analyzer.
    positions: TextPositions,
    /// What the composite does with words (the language whose stems it adds, whether it drops
    /// that language's stop words), pinned at creation like the analyzer.
    words: Words,
    /// Analyzer-2 dictionary identity: `xxh3_128` over the concatenated region-16 chunk
    /// bytes, pinned at finalize (0 while absent/uploading).
    dict_digest: u128,
    /// Dictionary blob byte length (0 while absent/uploading; pinned at finalize).
    dict_len: u64,
    /// Dictionary lifecycle (see the module "Analyzer-2 dictionary" section). The enum is the
    /// durable encoding: an unknown tag fails decoding instead of falling through to a
    /// "finalized" default.
    dict_state: DictState,
    /// Framed-mode progress (plan 0342): raw bytes appended to region 16 so far during the
    /// provision relay (0 in raw mode and after a compressed finalize).
    dict_raw_received_len: u64,
    /// The longest document the index takes, pinned at creation like the analyzer.
    document_limit: TextDocumentLimit,
    /// Documents left out of the index for being longer than it takes, counted as their last
    /// part arrives (a redelivery counts again).
    left_out_docs: u64,
}

impl Default for TextMeta {
    fn default() -> Self {
        Self {
            magic: MAGIC,
            layout_version: LAYOUT_VERSION,
            analyzer_id: ANALYZER_UNICODE_BIGRAM,
            kinds: Vec::new(),
            positions: TextPositions::Omitted,
            words: Words::plain(),
            dict_digest: 0,
            dict_len: 0,
            dict_state: DictState::Absent,
            dict_raw_received_len: 0,
            document_limit: TextDocumentLimit::MAX,
            left_out_docs: 0,
        }
    }
}

gleaph_graph_kernel::bincode_storable!(TextMeta, "TextMeta");

impl TextMeta {
    /// The analysis every document and query of the index goes through.
    const fn pipeline(&self) -> Pipeline {
        Pipeline::new(self.analyzer_id, self.words)
    }

    /// The options [`CreationOptions`] pins.
    const fn creation(&self) -> CreationOptions {
        CreationOptions {
            positions: self.positions,
            words: self.words,
            document_limit: self.document_limit,
        }
    }
}

/// What an index pins at creation besides its analyzer and dictionary kinds: whether it
/// keeps positions, and what it does with words. Install args carry them; a reopen must match
/// what the meta recorded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CreationOptions {
    /// `WITH POSITIONS`.
    pub positions: TextPositions,
    /// `LANGUAGE <name> [WITHOUT STOP WORDS]`.
    pub words: Words,
    /// `MAX DOCUMENT BYTES <n>`.
    pub document_limit: TextDocumentLimit,
}

/// Durable pending op. Units are carried verbatim so `admin_flush` applies exactly what
/// was ingested (the analyzer runs once, at enqueue time). Its `stable_record` bytes live in
/// the shared blob arena; the FIFO deque holds only the locator.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
enum PendingOp {
    Upsert { key: u64, units: Analyzed },
    Delete { key: u64 },
}

// -- Store ---------------------------------------------------------------------------------

/// All stable structures of the text index, generic over the memory backend so unit
/// tests run on fresh in-memory backends while production binds `DefaultMemoryImpl`.
pub struct TextStores<M: ic_stable_structures::Memory> {
    meta: Cell<TextMeta, M>,
    /// The searchable index: segments in stable memory and their deletions.
    index: SegmentIndex<M>,
    pending: StableVecDeque<arena::BlobRefSlot, M>,
    controller: Cell<Principal, M>,
    arena: BlobArena<M>,
    /// Raw region 16 memory (the MeCab-format dictionary container; plan 0334 keeps it
    /// a PLAIN byte string addressed by offset accessors — no framing).
    dict_region: M,
    /// Provision relay caller (plan 0335 §5-2): region 18, the Provision canister principal.
    dict_relay_caller: Cell<Principal, M>,
    /// Attached Graph shard writers (region 19): shard canister principal → shard id.
    writer_shards: BTreeMap<Principal, u32, M>,
    /// Documents whose last part has not arrived (region 25).
    staging: Staging<M>,
}

impl<M> TextStores<M>
where
    M: ic_stable_structures::Memory + Clone + 'static,
{
    /// Opens every region load-or-create and validates the layout header FIRST: foreign
    /// or incompatible meta bytes fail closed (assert) before any structure binds its
    /// region, matching pre-production simplicity — layout changes require fresh state,
    /// not migrations.
    ///
    /// `init_analyzer` (plan 0331) is the install-arg analyzer id: `None` = default
    /// unicode-bigram, `Some(id)` validated fail-closed against the registered set and
    /// recorded into fresh meta (a reopen with a mismatching arg fails loudly). With
    /// analyzer 2 the open enforces the dictionary lifecycle: an interrupted upload fails
    /// the open; a finalized dictionary eagerly decompresses + builds the pinned tokenizer.
    /// [`init_with_analyzer`](Self::init_with_analyzer) with the default unicode-bigram
    /// pipeline; production binds the install arg instead.
    #[cfg(any(test, feature = "canbench"))]
    pub fn init(memories: TextMemories<M>) -> Self {
        Self::init_with_analyzer(memories, None, Vec::new())
    }

    /// [`init`](Self::init) with the install-arg analyzer id (validated ∈ {0, 1, 2, 3};
    /// plan 0332 widens the registered set to include the multilingual composite
    /// `ANALYZER_ID=0` — the DEFAULT for any absent `ANALYZER` clause. The init default
    /// stays `ANALYZER_UNICODE_BIGRAM` for the bare-wasm-install path (canbench +
    /// diagnostics) — the production default is set by the Router's `register_provisioned_graph`
    /// install-arg, NOT by an open-time fallback here.
    ///
    /// `init_kinds` (plan 0343) is the install-arg kinds selection: normalized
    /// (sorted + deduped) defensively and recorded into fresh meta. A reopen with
    /// mismatching kinds fails loudly, like a mismatching analyzer id. More than one
    /// kind fails the open (multi-container layout undecided — plan 0343 answer B).
    #[cfg(any(test, feature = "canbench"))]
    pub fn init_with_analyzer(
        memories: TextMemories<M>,
        init_analyzer: Option<u32>,
        init_kinds: Vec<DictKind>,
    ) -> Self {
        Self::init_with_options(memories, init_analyzer, init_kinds, None)
    }

    /// Opens the stores with the install-arg analyzer id, kinds and
    /// [`CreationOptions`]: `None` keeps the persisted choice (a reopen), `Some` is recorded
    /// into fresh meta and must match it on a reopen, like the analyzer id.
    pub fn init_with_options(
        memories: TextMemories<M>,
        init_analyzer: Option<u32>,
        init_kinds: Vec<DictKind>,
        init_options: Option<CreationOptions>,
    ) -> Self {
        let mut kinds = init_kinds;
        kinds.sort();
        kinds.dedup();
        // Normalized once for both the fresh-meta record and the reopen match check.
        let init_kinds_normalized = kinds.clone();
        let meta = Cell::init(
            memories.meta,
            TextMeta {
                analyzer_id: init_analyzer.unwrap_or(ANALYZER_UNICODE_BIGRAM),
                kinds,
                positions: init_options.unwrap_or_default().positions,
                words: init_options.unwrap_or_default().words,
                document_limit: init_options.unwrap_or_default().document_limit,
                ..TextMeta::default()
            },
        );
        let header = meta.get();
        assert!(
            header.magic == MAGIC && header.layout_version == LAYOUT_VERSION,
            "incompatible text index layout: magic {:#x} version {}",
            header.magic,
            header.layout_version
        );
        assert!(
            crate::analyzer::is_registered(header.analyzer_id),
            "text index meta carries unregistered analyzer id {}",
            header.analyzer_id
        );
        if let Some(requested) = init_analyzer {
            assert!(
                requested == header.analyzer_id,
                "init analyzer {} does not match the persisted meta analyzer {}",
                requested,
                header.analyzer_id
            );
        }
        if let Some(requested) = init_options {
            assert!(
                requested == header.creation(),
                "init options {:?} do not match the persisted meta options {:?}",
                requested,
                header.creation()
            );
        }
        // Plan 0343: the pinned kinds are creation-fixed like the analyzer id — a
        // reopen with a different NON-EMPTY selection fails loudly (`kinds` is the
        // normalized init selection from the top of this function). An empty
        // selection skips the check: post-upgrade reopens leave the install-arg
        // statics `None` (heap statics do not survive upgrade, and `post_upgrade`
        // reads no args), so the persisted meta stays the kinds SSOT — mirroring
        // the analyzer's `if let Some(requested)` discipline. The skip direction is
        // fail-safe: kinds can never be silently shrunk, only kept.
        if !init_kinds_normalized.is_empty() {
            assert!(
                init_kinds_normalized == header.kinds,
                "init kinds {:?} do not match the persisted meta kinds {:?}",
                init_kinds_normalized,
                header.kinds
            );
        }
        // Plan 0343 answer B: more than one kind fails the open — two kinds need two
        // containers and the multi-container layout is undecided. Fail BEFORE any
        // dictionary effect (the eager rebind below).
        assert!(
            header.kinds.len() <= 1,
            "multi-kind dictionary selection {:?} needs the undecided multi-container layout — re-install with fresh state",
            header.kinds
        );
        if dict_required(header.analyzer_id, &header.kinds)
            && header.dict_state == DictState::Uploading
        {
            panic!(
                "analyzer-{} dictionary upload was interrupted (state Uploading); \
                 the canister cannot open — re-install with fresh state",
                header.analyzer_id
            );
        }

        let stores = Self {
            index: SegmentIndex::init(
                memories.segments,
                header.pipeline().segment_analyzer(),
                header.positions,
            ),
            meta,
            pending: StableVecDeque::init(memories.pending).expect("bind pending log"),
            controller: Cell::init(memories.controller, Principal::anonymous()),
            arena: BlobArena::init(memories.arena),
            dict_region: memories.dict_blob,
            dict_relay_caller: Cell::init(memories.dict_relay_caller, Principal::anonymous()),
            writer_shards: BTreeMap::init(memories.writer_shards),
            staging: Staging::init(memories.staged),
        };
        // Eager dictionary rebind (plan 0334, plan 0332 widening to id 0, plan 0343
        // kinds): a finalized region is validated structurally and the resident set
        // materialized NOW — the query budget never pays dictionary construction.
        // Corrupt bytes fail the open loudly — the canister cannot operate on a
        // broken dictionary. No decode, no full-container copy: the feature region
        // stays lazy over stable memory. The mecab analyzer is the SHARED resident
        // token surface for the selected kind (id 0 dispatches per language path on
        // the loaded kind via the composite; ids 2/3 dispatch the whole text).
        if dict_required(stores.meta.get().analyzer_id, &stores.meta.get().kinds)
            && stores.meta.get().dict_state == DictState::Finalized
        {
            let kind = crate::analyzer_mecab::dict_kind_for(
                stores.meta.get().analyzer_id,
                &stores.meta.get().kinds,
            )
            .unwrap_or_else(|error| panic!("{error}"));
            crate::analyzer_mecab::load_dictionary_from_image(kind, stores.dict_container_image())
                .unwrap_or_else(|error| panic!("dictionary open failed: {error}"));
        }
        stores
    }

    // -- Analyzer-2 dictionary upload / finalize (plan 0331) -----------------------------

    /// The durable container as a byte IMAGE over region 16 (zero-copy: offset
    /// accessors address stable memory directly; batched `stable64_read` syscalls).
    /// The `CanisterStableImage` wrapper is Send/Sync by fiat — sound because IC
    /// canister code executes on a single thread (the image never crosses threads).
    fn dict_container_image(&self) -> ic_morph_dict::CanisterStableImage<M> {
        ic_morph_dict::CanisterStableImage::new(self.dict_region.clone(), self.meta.get().dict_len)
    }

    /// Streaming `xxh3_128` over a stable region in bounded windows (no full materialization).
    /// The single streaming-hash helper (plan 0342): used by raw finalize (replacing the old
    /// full-container `dict_blob_bytes` heap copy) and by framed upload to accumulate the raw
    /// digest over the received region-16 prefix.
    fn stream_hash_region(&self, region: &M, len: u64) -> u128 {
        let mut hasher = xxhash_rust::xxh3::Xxh3::new();
        let mut buf = vec![0u8; MAX_DICT_CHUNK_BYTES];
        let mut pos = 0u64;
        while pos < len {
            let take = ((len - pos) as usize).min(MAX_DICT_CHUNK_BYTES);
            region.read(pos, &mut buf[..take]);
            hasher.update(&buf[..take]);
            pos += take as u64;
        }
        hasher.digest128()
    }

    /// Decodes ONE zstd frame from `bytes` (heap) and appends the raw output to `dst` at
    /// `dst_offset`, growing pages to cover. A FRESH ruzstd `StreamingDecoder` per call over
    /// the frame bytes — self-contained, no cross-call decoder state (the plan-0342 rejected
    /// alternative is binding). Bounded heap: one read window + ruzstd's internal decode
    /// window (no full materialization — the 0331 675 MB peak must NOT return). `max_total`
    /// bounds the cumulative raw length fail-closed (bomb overrun guard; the declared `raw_len`
    /// is only known at finalize, so the per-call guard is the runaway bound). Returns the
    /// number of raw bytes appended.
    fn decode_frame_append(
        &self,
        bytes: &[u8],
        dst: &M,
        dst_offset: u64,
        max_total: u64,
    ) -> Result<u64, String> {
        let mut decoder = ruzstd::StreamingDecoder::new(bytes)
            .map_err(|e| format!("compressed dictionary frame is corrupt or truncated: {e:?}"))?;
        let mut out = vec![0u8; MAX_DICT_CHUNK_BYTES];
        let mut raw_len: u64 = 0;
        loop {
            let n = decoder
                .read(&mut out)
                .map_err(|e| format!("compressed dictionary frame decode failed: {e:?}"))?;
            if n == 0 {
                break;
            }
            let end = dst_offset + raw_len + n as u64;
            if end > max_total {
                return Err(format!(
                    "decompressed dictionary exceeds the maximum raw length {max_total} (possible decompression bomb)"
                ));
            }
            let pages = end.div_ceil(65536);
            if dst.size() < pages {
                dst.grow(pages - dst.size());
            }
            dst.write(dst_offset + raw_len, &out[..n]);
            raw_len += n as u64;
        }
        Ok(raw_len)
    }

    /// Relay-guarded append of one dictionary chunk (plan 0335 wire: `(bytes, opt mode)`;
    /// `None` selects the RAW mode byte-identically, `Some` the framed mode). Shared
    /// fail-closed gates (analyzer in the `DICT_REQUIRED` set, not already finalized,
    /// non-empty chunk, runaway total) run before any mutation; the mode then selects the
    /// per-call cap: raw appends region 16 under the 1 MiB [`MAX_DICT_CHUNK_BYTES`] cap,
    /// framed decodes ONE zstd frame under the shared [`MAX_DICT_COMPRESSED_CHUNK_BYTES`]
    /// cap (~1.9 MiB, the cross-subnet 2 MiB payload limit minus Candid/envelope headroom)
    /// and appends the DECODED bytes to region 16 immediately (plan 0342 — compressed bytes
    /// are never persisted). Mixing modes within one upload session rejects. Returns the new
    /// TOTAL length of the selected staging region (raw bytes for framed mode).
    pub fn upload_dict_chunk(
        &mut self,
        bytes: Vec<u8>,
        mode: Option<CompressedDictUpload>,
    ) -> Result<u64, String> {
        let meta = self.meta.get();
        if !dict_required(meta.analyzer_id, &meta.kinds) {
            return Err(format!(
                "dictionary upload requires a dictionary-carrying analyzer (ids 0 or 2), this index pins analyzer {} kinds {:?}",
                meta.analyzer_id, meta.kinds
            ));
        }
        if meta.dict_state == DictState::Finalized {
            return Err("dictionary already finalized; re-upload requires fresh state".to_string());
        }
        if bytes.is_empty() {
            return Err("empty dictionary chunk".to_string());
        }
        let upload = match mode {
            None => {
                if meta.dict_raw_received_len > 0 {
                    return Err(
                        "dictionary upload started in framed mode; raw chunks are rejected"
                            .to_string(),
                    );
                }
                if bytes.len() > MAX_DICT_CHUNK_BYTES {
                    return Err(format!(
                        "dictionary chunk of {} bytes exceeds MAX_DICT_CHUNK_BYTES ({MAX_DICT_CHUNK_BYTES})",
                        bytes.len()
                    ));
                }
                let new_len = meta.dict_len + bytes.len() as u64;
                if new_len > MAX_DICT_TOTAL_BYTES {
                    return Err(format!(
                        "dictionary blob would exceed MAX_DICT_TOTAL_BYTES ({MAX_DICT_TOTAL_BYTES})"
                    ));
                }
                // Raw contiguous append at the running offset (plan 0334): region 16 is a
                // PLAIN byte string so the open path addresses it with offset accessors via
                // the ic-morph-dict `StableImage` — no framing, no decode. The raw region has
                // no auto-grow: grow to cover the new offset first.
                let pages = new_len.div_ceil(65536);
                if self.dict_region.size() < pages {
                    self.dict_region.grow(pages - self.dict_region.size());
                }
                self.dict_region.write(meta.dict_len, &bytes);
                let mut meta = meta.clone();
                meta.dict_state = DictState::Uploading;
                meta.dict_len = new_len;
                self.meta.set(meta);
                return Ok(new_len);
            }
            Some(upload) => upload,
        };
        // -- Framed mode: verify THIS frame's digest, decode it, append raw bytes to 16. --

        if meta.dict_len > 0 {
            return Err(
                "dictionary upload started in raw mode; framed chunks are rejected".to_string(),
            );
        }
        if bytes.len() > MAX_DICT_COMPRESSED_CHUNK_BYTES {
            return Err(format!(
                "compressed dictionary chunk of {} bytes exceeds MAX_DICT_COMPRESSED_CHUNK_BYTES ({MAX_DICT_COMPRESSED_CHUNK_BYTES})",
                bytes.len()
            ));
        }
        // Verify the frame digest FIRST (fail THAT call, no mutation — region 16 and meta
        // are untouched on a mismatch).
        let received_digest = xxh3_128(&bytes);
        if received_digest != upload.frame_digest {
            return Err(format!(
                "frame digest mismatch: received bytes hash {:#032x}, expected {:#032x}",
                received_digest, upload.frame_digest
            ));
        }
        // Decode THIS frame (a fresh ruzstd StreamingDecoder per call — self-contained, no
        // cross-call decoder state) and append the raw bytes to region 16 at the running raw
        // offset. The bomb-overrun gate bounds the cumulative raw length against the declared
        // raw_len (reject the call that exceeds it) AND the runaway guard (a maliciously large
        // raw_len must not let region 16 grow unboundedly).
        let raw_offset = meta.dict_raw_received_len;
        let max_total = upload.raw_len.min(MAX_DICT_TOTAL_BYTES);
        let decoded = self.decode_frame_append(&bytes, &self.dict_region, raw_offset, max_total)?;
        let new_raw_len = raw_offset + decoded;
        // Record the new raw offset only (案A: the per-call accumulated raw digest re-hash is
        // removed — the raw digest is verified ONCE at finalize via a one-pass streaming hash
        // over the whole region 16, avoiding the O(N) per-call re-hash that made the total
        // hash work O(N²/2)).
        let mut meta = meta.clone();
        meta.dict_state = DictState::Uploading;
        meta.dict_raw_received_len = new_raw_len;
        self.meta.set(meta);
        Ok(new_raw_len)
    }

    /// Relay-guarded finalize (plan 0335 wire: `(digest, opt mode)`; `None` selects the
    /// RAW mode byte-identically, `Some` the compressed mode). The leading digest argument
    /// keeps one uniform meaning in both modes: the expected RAW container identity.
    ///
    /// RAW mode: re-reads the full region, hashes the concatenated bytes (`xxh3_128`) and
    /// compares against `expected_digest`; idempotent no-op on an exact Finalized match;
    /// a mismatch rejects WITHOUT touching state.
    /// Relay-guarded finalize (plan 0335 wire: `(digest, opt mode)`; `None` selects the
    /// RAW mode byte-identically, `Some` the framed mode). The leading digest argument
    /// keeps one uniform meaning in both modes: the expected RAW container identity.
    ///
    /// RAW mode: streams one `xxh3_128` over region 16 (bounded windows — no full-container
    /// heap copy) and compares against `expected_digest`; idempotent no-op on an exact
    /// Finalized match; a mismatch rejects WITHOUT touching state.
    ///
    /// FRAMED mode (plan 0342): the frames were decoded into region 16 on arrival, so this
    /// call verifies the total raw length against the declared `raw_len` (the final truncation
    /// gate), then verifies the raw digest via a ONE-PASS streaming hash over the whole
    /// region 16 (案A: the per-call accumulated re-hash is removed), then runs the existing
    /// structural MPD validation + resident-set materialization. Every failure path leaves
    /// `TextMeta` non-Finalized and RESETS the framed progress (region 16 + frame counter) so
    /// a retry re-streams from frame 0. A Finalized exact replay (same raw digest) is an
    /// idempotent no-op in both modes. NO deactivate step — region 17 no longer exists.
    pub fn finalize_dict_upload(
        &mut self,
        expected_digest: u128,
        mode: Option<CompressedDictFinalize>,
    ) -> Result<DictStatus, String> {
        let meta = self.meta.get();
        if !dict_required(meta.analyzer_id, &meta.kinds) {
            return Err(format!(
                "dictionary finalize requires a dictionary-carrying analyzer (ids 0 or 2), this index pins analyzer {} kinds {:?}",
                meta.analyzer_id, meta.kinds
            ));
        }
        if meta.dict_state == DictState::Finalized {
            if meta.dict_digest == expected_digest {
                return Ok(self.dict_status());
            }
            return Err(format!(
                "dictionary already finalized with digest {:#032x}; expected {:#032x}",
                meta.dict_digest, expected_digest
            ));
        }
        if meta.dict_state == DictState::Absent {
            return Err("no dictionary chunks uploaded".to_string());
        }
        let expected = match mode {
            None => {
                if meta.dict_raw_received_len > 0 {
                    return Err(
                        "dictionary was staged in framed mode; finalize requires the framed record"
                            .to_string(),
                    );
                }
                // Digest: one streaming xxh3_128 over region 16 (bounded windows — no
                // full-container heap copy; the open/rebind path never copies the container).
                let digest = self.stream_hash_region(&self.dict_region, meta.dict_len);
                if digest != expected_digest {
                    return Err(format!(
                        "dictionary digest mismatch: region hashes {digest:#032x}, expected {expected_digest:#032x}"
                    ));
                }
                // Structural validation + resident-set materialization FIRST; a corrupt
                // artifact must not persist Finalized state.
                crate::analyzer_mecab::dict_kind_for(meta.analyzer_id, &meta.kinds).and_then(
                    |kind| {
                        crate::analyzer_mecab::load_dictionary_from_image(
                            kind,
                            self.dict_container_image(),
                        )
                    },
                )?;
                let mut meta = meta.clone();
                meta.dict_state = DictState::Finalized;
                meta.dict_digest = digest;
                self.meta.set(meta);
                return Ok(self.dict_status());
            }
            Some(expected) => expected,
        };
        // -- Framed mode: verify total length + one-pass raw digest → validate → pin. -----

        // Read the accumulated progress into a local so the reset calls below don't fight
        // the immutable `meta` borrow.
        let raw_received_len = meta.dict_raw_received_len;
        if raw_received_len == 0 {
            return Err("no framed dictionary chunks uploaded".to_string());
        }
        if expected.raw_digest != expected_digest {
            // The shared record carries both digests; a mismatch with the leading digest
            // argument (uniform raw-digest vocabulary in both modes) is a malformed relay
            // call, rejected before any mutation.
            return Err(format!(
                "framed finalize record contradicts the digest argument: record raw digest {:#032x}, argument {:#032x}",
                expected.raw_digest, expected_digest
            ));
        }
        if expected.raw_len > MAX_DICT_TOTAL_BYTES {
            return Err(format!(
                "declared raw dictionary length {} exceeds MAX_DICT_TOTAL_BYTES ({MAX_DICT_TOTAL_BYTES})",
                expected.raw_len
            ));
        }
        // Verify the total raw length == declared raw_len (the raw-length gate: a truncated
        // frame sequence — finalize with frames missing — rejects here as truncated; a
        // bomb overrun — total decoded size across frames exceeding raw_len — rejects as
        // exceeding the declared length). Checked BEFORE the digest so a truncated sequence
        // reports the length gate (the plan's truncation contract).
        if raw_received_len != expected.raw_len {
            self.reset_framed_progress();
            if raw_received_len < expected.raw_len {
                return Err(format!(
                    "framed dictionary is truncated: received {} raw bytes, expected {}",
                    raw_received_len, expected.raw_len
                ));
            }
            return Err(format!(
                "framed dictionary exceeds the declared raw length {} (possible decompression bomb)",
                expected.raw_len
            ));
        }
        // Verify the raw digest via a ONE-PASS streaming hash over the whole region 16 (案A:
        // the per-call accumulated re-hash is removed, so the digest is computed once here at
        // finalize — O(N) total hash work instead of O(N²/2)). A mismatch means a
        // corrupt-but-decodable frame slipped through the per-frame digest — the final raw
        // digest is the ultimate authority. Reject and reset so a retry re-streams from
        // frame 0.
        let digest = self.stream_hash_region(&self.dict_region, raw_received_len);
        if digest != expected_digest {
            self.reset_framed_progress();
            return Err(format!(
                "accumulated raw digest mismatch: region hashes {digest:#032x}, expected {expected_digest:#032x}"
            ));
        }
        // Structural validation + resident-set materialization over the durable region —
        // the exact open path the raw mode uses, so the end state is byte-identical.
        let image =
            ic_morph_dict::CanisterStableImage::new(self.dict_region.clone(), expected.raw_len);
        let kind = crate::analyzer_mecab::dict_kind_for(meta.analyzer_id, &meta.kinds)?;
        if let Err(e) = crate::analyzer_mecab::load_dictionary_from_image(kind, image) {
            self.reset_framed_progress();
            return Err(e);
        }
        let mut meta = meta.clone();
        meta.dict_state = DictState::Finalized;
        meta.dict_digest = expected_digest;
        meta.dict_len = expected.raw_len;
        // NO deactivate step (plan 0342): region 17 no longer exists. The framed progress
        // fields are simply superseded by the pinned Finalized state.
        self.meta.set(meta);
        Ok(self.dict_status())
    }

    /// Resets the framed-mode progress (plan 0342): region 16 + frame counter re-stream
    /// from frame 0 after a failed finalize. The recorded raw offset clears so the next
    /// upload appends at offset 0 (stale region-16 bytes beyond the new offset stay
    /// unreachable — the recorded length only pins on success).
    fn reset_framed_progress(&mut self) {
        let mut meta = self.meta.get().clone();
        meta.dict_raw_received_len = 0;
        self.meta.set(meta);
    }

    /// Backfill hold inputs (plan 0343): whether the dictionary is finalized plus the
    /// pinned kinds selection. The hold predicate is kinds-aware, and the LOCAL meta
    /// is the authority for both (the backfill scope carries the Router's analyzer
    /// claim, not the kinds).
    pub(crate) fn backfill_hold_inputs(&self) -> (bool, Vec<DictKind>) {
        let meta = self.meta.get();
        (meta.dict_state == DictState::Finalized, meta.kinds.clone())
    }

    /// Read-only dictionary status (state / raw digest+len). During `Uploading`, `len` is
    /// the cumulative raw offset (progress) in both modes — raw mode tracks it in `dict_len`,
    /// framed mode in `dict_raw_received_len`; mode mixing is rejected, so exactly one is
    /// non-zero. On `Finalized`, `len` is the pinned raw container length. There is no
    /// separate compressed progress field (region 17 is gone; the raw digest is computed
    /// once at finalize via a one-pass streaming hash over region 16).
    pub fn dict_status(&self) -> DictStatus {
        let meta = self.meta.get();
        let state = meta.dict_state;
        let len = if state == DictState::Uploading {
            meta.dict_raw_received_len.max(meta.dict_len)
        } else {
            meta.dict_len
        };
        DictStatus {
            state,
            digest: (state == DictState::Finalized).then_some(meta.dict_digest),
            len,
        }
    }

    // -- DML: durable pending appends (no searchable state changes here) ------------------

    /// Analyzes each document part and files it: a whole document (or the last part of one)
    /// becomes one durable upsert op, an earlier part waits in staging ([`parts`]). A document
    /// longer than the index takes is left out: it becomes a delete op (an earlier value of it
    /// leaves the index too), unanalyzed, and is counted. Preflight checks and analyzes every
    /// part before the first write, so a refused call leaves the log and staging untouched.
    pub fn enqueue_ingest(
        &mut self,
        writer: Writer,
        docs: Vec<TextDoc>,
    ) -> Result<(), TextWriteError> {
        if docs.len() > MAX_DOCS_PER_INGEST {
            return Err(TextWriteError::Invalid(format!(
                "batch of {} documents exceeds MAX_DOCS_PER_INGEST ({MAX_DOCS_PER_INGEST})",
                docs.len()
            )));
        }
        // Dictionary-carrying gate (plan 0331, plan 0332 widening to id 0):
        // ingestion analyzes every document, so it is fail-closed until the pinned
        // dictionary is finalized. The `DICT_REQUIRED` gate is the single source of
        // truth (ids {0, 2} both carry the dictionary; id 1 is dictionary-free).
        let meta = self.meta.get();
        if dict_required(meta.analyzer_id, &meta.kinds) && meta.dict_state != DictState::Finalized {
            return Err(TextWriteError::NotReady);
        }
        // Preflight: every part's place and content before the first write. `moved` is where
        // each key of this call stands after its parts so far.
        let mut moved: HeapMap<u64, (TextPart, Before)> = HeapMap::new();
        let mut filed = Vec::with_capacity(docs.len());
        for doc in docs {
            check_part(&doc)?;
            let part = doc.part;
            let before = self
                .staging
                .expect(writer, doc.key, part, moved.get(&doc.key).copied())
                .ok_or(TextWriteError::PartOutOfSequence { key: doc.key })?;
            let content = match before {
                Before::LeftOut => Content::LeftOut,
                Before::Start | Before::Collecting(_)
                    if !meta.document_limit.admits(part.document_bytes) =>
                {
                    Content::LeftOut
                }
                Before::Start | Before::Collecting(_) => {
                    let units = meta
                        .pipeline()
                        .analyze_positioned(&doc.text, meta.positions)
                        .stored();
                    let so_far = match before {
                        Before::Collecting(units) => units,
                        Before::Start | Before::LeftOut => 0,
                    };
                    let total = so_far
                        .saturating_add(u64::try_from(units.units().len()).unwrap_or(u64::MAX));
                    if total > MAX_UNITS_PER_DOC {
                        Content::LeftOut
                    } else {
                        Content::Units(units)
                    }
                }
            };
            let after = match &content {
                Content::LeftOut => Before::LeftOut,
                Content::Units(units) => {
                    let so_far = match before {
                        Before::Collecting(units) => units,
                        Before::Start | Before::LeftOut => 0,
                    };
                    Before::Collecting(
                        so_far
                            .saturating_add(u64::try_from(units.units().len()).unwrap_or(u64::MAX)),
                    )
                }
            };
            moved.insert(doc.key, (part, after));
            filed.push((doc.key, part, content));
        }
        for (key, part, content) in filed {
            match self
                .staging
                .accept(&mut self.arena, writer, key, part, content)
            {
                Completed::Pending => {}
                Completed::Document(units) => self.append_pending(PendingOp::Upsert { key, units }),
                Completed::LeftOut => {
                    self.append_pending(PendingOp::Delete { key });
                    let mut meta = self.meta.get().clone();
                    meta.left_out_docs = meta.left_out_docs.saturating_add(1);
                    self.meta.set(meta);
                }
            }
        }
        Ok(())
    }

    /// Appends durable delete ops. Unknown keys apply as deterministic no-ops at flush. A delete
    /// also drops what `writer` staged for the key: the value those parts belonged to is gone.
    pub fn enqueue_delete(&mut self, writer: Writer, keys: Vec<u64>) -> Result<(), TextWriteError> {
        if keys.len() > MAX_KEYS_PER_DELETE {
            return Err(TextWriteError::Invalid(format!(
                "batch of {} keys exceeds MAX_KEYS_PER_DELETE ({MAX_KEYS_PER_DELETE})",
                keys.len()
            )));
        }
        for key in keys {
            self.staging.discard(&mut self.arena, writer, key);
            self.append_pending(PendingOp::Delete { key });
        }
        Ok(())
    }

    /// Appends one op payload to the shared arena and its locator to the FIFO deque.
    fn append_pending(&mut self, op: PendingOp) {
        let bytes = gleaph_graph_kernel::stable_record::encode(&op, "PendingOp");
        let r = self.arena.put(&bytes);
        self.pending
            .push_back(&arena::BlobRefSlot::from(r))
            .expect("pending log grow");
    }

    // -- Flush: seal a bounded FIFO prefix of the pending log as one segment ----------------

    /// Takes up to `max_ops` pending ops in FIFO order (fewer once they hold
    /// [`FLUSH_UNITS_BUDGET`] units) and seals them as one segment: the last
    /// op of each key wins, every key's earlier live copy is deleted, and the upserts become a
    /// new segment. Repeat until [`FlushReport::done`]; the result is fully determined by
    /// enqueue order.
    pub fn flush_step(&mut self, max_ops: u64) -> FlushReport {
        self.flush_within(max_ops, FLUSH_UNITS_BUDGET)
    }

    /// [`Self::flush_step`] with `max_units` in place of [`FLUSH_UNITS_BUDGET`].
    fn flush_within(&mut self, max_ops: u64, max_units: u64) -> FlushReport {
        let mut drained = 0u64;
        let mut units = 0u64;
        let mut batch: HeapMap<u64, Option<Analyzed>> = HeapMap::new();
        while drained < max_ops {
            let Some(locator) = self.pending.get(0) else {
                break;
            };
            let locator: BlobRef = locator.into();
            let op = gleaph_graph_kernel::stable_record::decode::<PendingOp>(
                &self.arena.read(locator),
                "PendingOp",
            );
            let op_units = match &op {
                PendingOp::Upsert { units, .. } => {
                    u64::try_from(units.units().len()).unwrap_or(u64::MAX)
                }
                PendingOp::Delete { .. } => 0,
            };
            // A step takes its first op whatever its size, then only ops that keep it within
            // `max_units`: the next one waits for the next step.
            if drained > 0 && units.saturating_add(op_units) > max_units {
                break;
            }
            units = units.saturating_add(op_units);
            self.pending.pop_front();
            // Applied ops are gone from the log: their run goes back to the arena.
            self.arena.free(locator);
            match op {
                PendingOp::Upsert {
                    key,
                    units: analyzed,
                } => batch.insert(key, Some(analyzed)),
                PendingOp::Delete { key } => batch.insert(key, None),
            };
            drained += 1;
        }
        if !batch.is_empty() {
            self.index.seal(batch);
        }
        let remaining_ops = self.pending.len();
        FlushReport {
            drained_ops: drained,
            remaining_ops,
            done: remaining_ops == 0,
        }
    }

    /// One step of the canister's own upkeep: a flush while ops are pending, otherwise a merge
    /// when the policy has one. Returns whether more upkeep remains.
    #[cfg_attr(
        not(any(test, feature = "canbench", target_family = "wasm")),
        expect(dead_code, reason = "the upkeep timer runs on wasm only")
    )]
    pub(crate) fn background_step(&mut self) -> bool {
        if self.pending.is_empty() {
            self.index.merge_step(within_merge_budget());
        } else {
            self.flush_step(FLUSH_OPS_BUDGET);
        }
        self.has_background_work()
    }

    /// Whether ops are pending or the merge policy has work.
    pub(crate) fn has_background_work(&self) -> bool {
        !self.pending.is_empty() || self.index.wants_merge()
    }

    // -- Search ---------------------------------------------------------------------------

    /// Ranked BM25 search over the sealed segments minus deleted documents (`concorde-segment`
    /// [`search`](concorde_segment::search)): statistics are summed over every segment, deleted
    /// documents included, and hits order by score descending, then key ascending.
    ///
    /// Query terms analyze through the production analyzer; duplicates collapse (each
    /// matched term contributes once). Double-quoted runs are phrases (see [`Quoted`]): when
    /// the query has one, only documents holding every phrase match, and the words outside
    /// the quotes add to their scores. Without positions, quotes are punctuation. Unflushed
    /// documents are not yet searchable (the documented under-posted-until-flush lag).
    pub fn search(&self, query: &str, k: u32) -> Result<Vec<TextHit>, String> {
        check_query_len(query)?;
        let k = k.min(MAX_SEARCH_K);
        if k == 0 {
            return Ok(Vec::new());
        }
        self.hits(self.scored(query)?, k as usize, None)
    }

    /// The `k` live documents holding `query` as a phrase, ranked with BM25 over its terms
    /// (score descending, then key ascending). The phrase is the query's surface units at
    /// their positions (the analyzer's "Positions"): words and CJK bigrams, not stems or
    /// lemmas; quotes are punctuation here. Fails when the index keeps no positions.
    pub fn search_phrase(&self, query: &str, k: u32) -> Result<Vec<TextHit>, String> {
        check_query_len(query)?;
        let k = k.min(MAX_SEARCH_K);
        if k == 0 {
            return Ok(Vec::new());
        }
        self.hits(self.phrased(query)?, k as usize, None)
    }

    /// Candidate-scoped ranked retrieval (plan 0344): the exact [`Self::search`]
    /// analysis + scoring pipeline, but only the live documents whose key is in `keys` rank.
    ///
    /// Contract: `keys` must be strictly ascending (Router-canonical order) with at
    /// most [`MAX_CANDIDATE_KEYS`] entries; unknown keys are skipped because they cannot
    /// match, deleted candidates never surface, and unmatched candidates simply yield no hit
    /// (search-hit semantics — the caller drops those rows). Every returned hit's key is a
    /// member of `keys`. Scoring is unchanged by membership: BM25 over the whole
    /// collection's statistics, ordered `(score desc, key asc)`.
    pub fn search_candidates(&self, query: &str, keys: &[u64]) -> Result<Vec<TextHit>, String> {
        check_candidates(query, keys)?;
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        // Completeness: matches are a subset of `keys`, so ranking the top `keys.len()`
        // returns every match.
        self.hits(self.scored(query)?, keys.len(), Some(keys))
    }

    /// [`Self::search_candidates`] for a phrase: the [`Self::search_phrase`] matching and
    /// scoring over only the live documents whose key is in `keys`, under the same key
    /// contract. Fails when the index keeps no positions.
    pub fn search_phrase_candidates(
        &self,
        query: &str,
        keys: &[u64],
    ) -> Result<Vec<TextHit>, String> {
        check_candidates(query, keys)?;
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        // Completeness as in `search_candidates`.
        self.hits(self.phrased(query)?, keys.len(), Some(keys))
    }

    /// For each of `texts`, the window of at most `chars` characters (clamped to
    /// [`MAX_SNIPPET_CHARS`]) that best matches `query`, read as `text_score` reads it, with the
    /// matches marked (see [`highlight`]). Each text is read up to
    /// [`MAX_SNIPPET_SOURCE_BYTES`](gleaph_graph_kernel::text_wire::MAX_SNIPPET_SOURCE_BYTES); together they carry at most [`MAX_SNIPPET_CALL_BYTES`].
    pub fn snippets(
        &self,
        query: &str,
        texts: &[String],
        chars: u32,
    ) -> Result<Vec<TextSnippet>, String> {
        let length = concorde_highlight::Length::new(chars.min(MAX_SNIPPET_CHARS));
        self.marked(query, texts, |text, marks| {
            let (text, highlights) = concorde_highlight::snippet(text, marks, length).into_parts();
            TextSnippet {
                text,
                highlights: highlights.into_iter().map(char_span).collect(),
            }
        })
    }

    /// For each of `texts`, every match of `query` in it, under the bounds of
    /// [`Self::snippets`].
    pub fn highlights(&self, query: &str, texts: &[String]) -> Result<Vec<Vec<CharSpan>>, String> {
        self.marked(query, texts, |text, marks| {
            concorde_highlight::highlights(text, marks)
                .into_iter()
                .map(char_span)
                .collect()
        })
    }

    /// `each(source, marks)` for each of `texts`: its [`snippet_source`] and where `query`
    /// matched it.
    fn marked<T>(
        &self,
        query: &str,
        texts: &[String],
        each: impl Fn(&str, &[concorde_highlight::Mark]) -> T,
    ) -> Result<Vec<T>, String> {
        check_query_len(query)?;
        let bytes = texts
            .iter()
            .map(|text| snippet_source(text).len())
            .fold(0_usize, usize::saturating_add);
        if bytes > MAX_SNIPPET_CALL_BYTES {
            return Err(format!(
                "{bytes} bytes of text exceed MAX_SNIPPET_CALL_BYTES ({MAX_SNIPPET_CALL_BYTES})"
            ));
        }
        self.check_dictionary()?;
        let pipeline = self.meta.get().pipeline();
        let docs = self.index.collection().docs();
        let highlight = highlight::Highlight::new(pipeline, query, |unit| {
            highlight::idf_weight(docs, self.index.df(unit))
        });
        Ok(texts
            .iter()
            .map(|text| {
                let source = snippet_source(text);
                each(source, &highlight.marks(&pipeline.locate(source)))
            })
            .collect())
    }

    /// What `text_score` asks for `query`: its words, or, when a quoted run analyzes to
    /// something, its phrases with the words outside the quotes scoring. An index without
    /// positions reads quotes as punctuation: free text such as a question that quotes a
    /// name still ranks, by its words.
    fn scored(&self, query: &str) -> Result<Ask, String> {
        if self.meta.get().positions == TextPositions::Omitted {
            return Ok(Ask::Words(self.query_words(query)?));
        }
        let quoted = Quoted::parse(query);
        let phrases: Vec<Phrase> = quoted
            .phrases()
            .iter()
            .map(|phrase| self.phrase(phrase))
            .collect::<Result<_, _>>()?;
        if phrases.iter().all(Phrase::is_empty) {
            // Quotes around nothing are punctuation, as an unclosed one is.
            return Ok(Ask::Words(self.query_words(query)?));
        }
        let words = self.query_words(quoted.free())?;
        Ok(Ask::Phrases(PhraseQuery::with_words(phrases, words)))
    }

    /// What `text_phrase_score` asks for `query`: the whole of it as one phrase.
    fn phrased(&self, query: &str) -> Result<Ask, String> {
        Ok(Ask::Phrases(self.phrase(query)?.into()))
    }

    /// `text` as a phrase: its surface units at their positions. Fails closed while a
    /// required dictionary is not finalized.
    fn phrase(&self, text: &str) -> Result<Phrase, String> {
        self.check_dictionary()?;
        let analyzed = self
            .meta
            .get()
            .pipeline()
            .analyze_positioned(text, TextPositions::Kept);
        Ok(Phrase::new(analyzed.surface()))
    }

    /// The `k` best live documents for `ask`, among `candidates` when given.
    fn hits(&self, ask: Ask, k: usize, candidates: Option<&[u64]>) -> Result<Vec<TextHit>, String> {
        match ask {
            Ask::Words(words) => Ok(text_hits(self.index.search(&words, k, candidates))),
            Ask::Phrases(query) => self
                .index
                .search_phrase(&query, k, candidates)
                .map(text_hits)
                .ok_or_else(|| {
                    "the index keeps no positions; phrase queries need WITH POSITIONS".to_string()
                }),
        }
    }

    /// Exhaustive BM25 over every live posting, without the ranking driver or impact tables:
    /// the oracle [`Self::search`] must equal.
    #[cfg(any(test, feature = "canbench"))]
    pub(crate) fn exhaustive_search(&self, query: &str, k: usize) -> Vec<TextHit> {
        let terms = self
            .query_terms(query)
            .expect("oracle queries are servable");
        text_hits(self.index.exhaustive(&terms, k))
    }

    /// The keys of the first `limit` live documents holding the analyzed `term`, without
    /// scoring (the unscored half of the plan 0296 bench matrix).
    #[cfg(any(test, feature = "canbench"))]
    pub(crate) fn first_live_keys(&self, term: &str, limit: usize) -> Vec<u64> {
        self.index.first_live_keys(term, limit)
    }

    /// Dictionary-carrying gate (plan 0331, plan 0332 widening to id 0): no query analysis
    /// without a finalized dictionary. The `DICT_REQUIRED` gate is the single source of truth
    /// (ids {0, 2} both carry the dictionary).
    fn check_dictionary(&self) -> Result<(), String> {
        let meta = self.meta.get();
        if dict_required(meta.analyzer_id, &meta.kinds) && meta.dict_state != DictState::Finalized {
            return Err("dictionary is not finalized; the index cannot serve queries".to_string());
        }
        Ok(())
    }

    /// What the free text `query` asks for: its analyzed terms, each once, and the words its
    /// operators expand ([`operators`]). Fails closed while a required dictionary is not
    /// finalized.
    fn query_words(&self, query: &str) -> Result<WordQuery, String> {
        self.check_dictionary()?;
        Ok(operators::wanted(self.meta.get().pipeline(), query).query())
    }

    /// The distinct analyzed terms of `query`, for the exhaustive oracle.
    #[cfg(any(test, feature = "canbench"))]
    fn query_terms(&self, query: &str) -> Result<Vec<String>, String> {
        self.check_dictionary()?;
        let meta = self.meta.get();
        let terms: std::collections::BTreeSet<String> =
            meta.pipeline().analyze(query).into_iter().collect();
        Ok(terms.into_iter().collect())
    }

    // -- Merge ------------------------------------------------------------------------------

    /// Runs up to `min(budget, MAX_MERGES_PER_STEP)` merges the policy picks (see the
    /// [`segments`] module docs, "Merge policy"); [`MergeStepReport::done`] once it picks none.
    pub fn merge_step(&mut self, budget: u32) -> MergeStepReport {
        let mut report = MergeStepReport {
            segments_merged: 0,
            docs_dropped: 0,
            done: false,
        };
        let mut go_on = within_merge_budget();
        for _ in 0..budget.min(MAX_MERGES_PER_STEP) {
            match self.index.merge_step(&mut go_on) {
                MergeStep::Published(merged) => {
                    report.segments_merged += merged.inputs;
                    report.docs_dropped += merged.dropped;
                }
                MergeStep::Running | MergeStep::Idle => break,
            }
        }
        report.done = !self.index.wants_merge();
        report
    }

    // -- Introspection / admin ---------------------------------------------------------------

    pub fn get_stats(&self) -> TextIndexStats {
        let totals = self.index.totals();
        TextIndexStats {
            analyzer_id: self.meta.get().analyzer_id,
            ndocs: totals.docs - totals.deleted,
            total_units: totals.units,
            tombstoned_docs: totals.deleted,
            pending_ops: self.pending.len(),
            segments: u32::try_from(totals.segments).unwrap_or(u32::MAX),
            left_out_docs: self.meta.get().left_out_docs,
            staged_docs: self.staging.len(),
        }
    }

    pub fn set_controller(&mut self, controller: Option<Principal>) {
        // `None` stores the anonymous sentinel: on wasm the admin guard denies anonymous
        // callers outright, so an unset controller denies everyone rather than anyone.
        self.controller
            .set(controller.unwrap_or_else(Principal::anonymous));
    }

    /// Configured controller principal. The wasm admin guard reads it; native builds
    /// only reach it from tests, so the accessor stays allow-listed there.
    #[cfg_attr(
        not(any(target_family = "wasm", test)),
        expect(dead_code, reason = "only the wasm entry points and tests call it")
    )]
    pub fn controller(&self) -> Principal {
        *self.controller.get()
    }

    /// Sets the provision relay caller (plan 0335 §5-2): the Provision canister principal
    /// allowed on the two relay endpoints in addition to the stored controller (Router).
    /// `None` stores the anonymous sentinel so the relay guard denies everyone.
    pub fn set_dict_relay_caller(&mut self, relay_caller: Option<Principal>) {
        self.dict_relay_caller
            .set(relay_caller.unwrap_or_else(Principal::anonymous));
    }

    /// Configured provision relay caller. The wasm relay guard reads it; native builds
    /// only reach it from tests, so the accessor stays allow-listed there.
    #[cfg_attr(
        not(any(target_family = "wasm", test)),
        expect(dead_code, reason = "only the wasm entry points and tests call it")
    )]
    pub fn dict_relay_caller(&self) -> Principal {
        *self.dict_relay_caller.get()
    }

    /// Attaches one Graph shard canister as a document writer (text attach handshake). A shard
    /// has exactly one canister and a canister writes for exactly one shard: re-attaching a shard
    /// to a new canister replaces its previous writer, and a canister already attached for a
    /// different shard is rejected. Idempotent for an exact repeat.
    pub fn attach_writer_shard(&mut self, shard_id: u32, shard: Principal) -> Result<(), String> {
        if shard == Principal::anonymous() {
            return Err(
                "anonymous principal cannot be attached as a text writer shard".to_string(),
            );
        }
        match self.writer_shards.get(&shard) {
            Some(existing) if existing == shard_id => return Ok(()),
            Some(existing) => {
                return Err(format!(
                    "canister {shard} is already attached as text writer shard {existing}"
                ));
            }
            None => {}
        }
        self.detach_writer_shard(shard_id);
        self.writer_shards.insert(shard, shard_id);
        Ok(())
    }

    /// Removes the writer canister attached for `shard_id` (shard unregistration). Idempotent:
    /// a shard with no attached writer is a no-op. The removed canister's next `ingest_text` /
    /// `delete_docs` call is rejected by the writer guard.
    pub fn detach_writer_shard(&mut self, shard_id: u32) {
        let attached: Vec<Principal> = self
            .writer_shards
            .iter()
            .filter(|entry| entry.value() == shard_id)
            .map(|entry| *entry.key())
            .collect();
        for writer in attached {
            self.writer_shards.remove(&writer);
        }
    }

    /// `true` when `caller` is an attached Graph shard writer.
    #[cfg_attr(
        not(any(target_family = "wasm", test)),
        expect(dead_code, reason = "only the wasm entry points and tests call it")
    )]
    pub fn is_writer_shard(&self, caller: &Principal) -> bool {
        self.writer_shards.contains_key(caller)
    }
}

/// Projects ranked keys to wire hits.
fn text_hits(hits: Vec<segments::KeyScore>) -> Vec<TextHit> {
    hits.into_iter()
        .map(|(key, score)| TextHit { key, score })
        .collect()
}

/// Rejects a query longer than [`MAX_QUERY_BYTES`] before any work.
/// A highlight's characters on the wire.
const fn char_span(span: std::ops::Range<u32>) -> CharSpan {
    CharSpan {
        start: span.start,
        end: span.end,
    }
}

fn check_query_len(query: &str) -> Result<(), String> {
    if query.len() > MAX_QUERY_BYTES {
        return Err(format!(
            "query of {} bytes exceeds MAX_QUERY_BYTES ({MAX_QUERY_BYTES})",
            query.len()
        ));
    }
    Ok(())
}

/// What a query asks the index for.
enum Ask {
    /// Documents holding any of these words.
    Words(WordQuery),
    /// Documents holding every phrase, scored with the other terms too.
    Phrases(PhraseQuery),
}

/// The key contract of a candidate-scoped search: a bounded query and at most
/// [`MAX_CANDIDATE_KEYS`] strictly ascending keys.
fn check_candidates(query: &str, keys: &[u64]) -> Result<(), String> {
    check_query_len(query)?;
    if keys.len() > MAX_CANDIDATE_KEYS {
        return Err(format!(
            "{} candidate keys exceed MAX_CANDIDATE_KEYS ({MAX_CANDIDATE_KEYS})",
            keys.len()
        ));
    }
    if keys.windows(2).any(|w| w[0] >= w[1]) {
        return Err("candidate keys must be strictly ascending".to_string());
    }
    Ok(())
}

// -- Process-wide store binding ------------------------------------------------------------

thread_local! {
    static STORES: RefCell<Option<TextStores<Memory>>> = const { RefCell::new(None) };
    /// Install-arg analyzer id (plan 0331), captured by the init handler BEFORE the
    /// lazily-opened store reads it. `None` = default unicode-bigram; post-upgrade
    /// reopens leave it `None` (the persisted meta is the pinned analyzer SSOT).
    static INIT_ANALYZER: RefCell<Option<u32>> = const { RefCell::new(None) };
    /// Install-arg kinds selection recorded by the init handler alongside
    /// `INIT_ANALYZER` (plan 0343): `None` = no install args captured (reopen);
    /// `Some([])` = no dictionary.
    static INIT_KINDS: RefCell<Option<Vec<DictKind>>> = const { RefCell::new(None) };
    /// Install-arg creation options recorded by the init handler alongside
    /// `INIT_ANALYZER`: `None` = no install args captured (reopen).
    static INIT_OPTIONS: RefCell<Option<CreationOptions>> = const { RefCell::new(None) };
}

/// Records the install-arg analyzer id for the first open (the init handler must call
/// it before any `with_stores`).
pub(crate) fn set_init_analyzer(analyzer_id: Option<u32>) {
    INIT_ANALYZER.with(|slot| *slot.borrow_mut() = analyzer_id);
}

/// Records the install-arg kinds selection for the first open (the init handler must
/// call it before any `with_stores`; plan 0343).
pub(crate) fn set_init_kinds(kinds: Option<Vec<DictKind>>) {
    INIT_KINDS.with(|slot| *slot.borrow_mut() = kinds);
}

/// Records the install-arg creation options for the first open (the init handler must call
/// it before any `with_stores`).
pub(crate) fn set_init_options(options: Option<CreationOptions>) {
    INIT_OPTIONS.with(|slot| *slot.borrow_mut() = options);
}

/// Runs `f` against the lazily-opened production store. First use performs the one
/// `MemoryManager::init` and the layout validation; upgrade reopen reuses the same path
/// (the persisted meta stays the pinned analyzer SSOT on reopen).
pub(crate) fn with_stores<R>(f: impl FnOnce(&mut TextStores<Memory>) -> R) -> R {
    let init_analyzer = INIT_ANALYZER.with(|slot| *slot.borrow());
    let init_kinds = INIT_KINDS.with(|slot| slot.borrow().clone().unwrap_or_default());
    let init_options = INIT_OPTIONS.with(|slot| *slot.borrow());
    STORES.with(|slot| {
        let mut slot = slot.borrow_mut();
        let stores = slot.get_or_insert_with(|| {
            TextStores::init_with_options(
                TextMemories::production(),
                init_analyzer,
                init_kinds,
                init_options,
            )
        });
        f(stores)
    })
}

/// Checks one part's shape: its place within its document, and a length no part may exceed.
fn check_part(doc: &TextDoc) -> Result<(), TextWriteError> {
    let part = doc.part;
    let bytes = u64::try_from(doc.text.len()).unwrap_or(u64::MAX);
    if part.index >= part.count {
        return Err(TextWriteError::Invalid(format!(
            "doc key {} carries part {} of {}",
            doc.key, part.index, part.count
        )));
    }
    if doc.text.len() > MAX_TEXT_PART_BYTES || bytes > part.document_bytes {
        return Err(TextWriteError::Invalid(format!(
            "doc key {} carries a part of {bytes} bytes (at most {MAX_TEXT_PART_BYTES}, and \
             within its document of {})",
            doc.key, part.document_bytes
        )));
    }
    Ok(())
}

/// Fresh, independent in-memory regions for sibling-module tests (the struct
/// fields are private to this module, so construction is offered here instead).
#[cfg(any(test, feature = "canbench"))]
pub(crate) fn fresh_vector_memories() -> TextMemories<ic_stable_structures::VectorMemory> {
    use std::rc::Rc;

    TextMemories {
        meta: Rc::default(),
        segments: SegmentMemories {
            rows: Rc::default(),
            deleted: Rc::default(),
            pages: Rc::default(),
            free_pages: Rc::default(),
            merge: Rc::default(),
            spool: Rc::default(),
            late: Rc::default(),
        },
        pending: Rc::default(),
        controller: Rc::default(),
        arena: Rc::default(),
        dict_blob: Rc::default(),
        dict_relay_caller: Rc::default(),
        writer_shards: Rc::default(),
        staged: Rc::default(),
    }
}

#[cfg(test)]
mod positions_cost;
#[cfg(test)]
mod tests;
