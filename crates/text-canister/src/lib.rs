//! Text Index canister (`text-canister`) — v0 Candid surface over the ADR 0077 engine.
//!
//! Owns the production analyzer ([`analyzer`]) and all stable index state
//! ([`state`]): segments, dictionary, postings, impact tables, document lengths, tombstones,
//! stats, the pending ops log, and the resumable merge cursor. Physical kernels — the posting
//! codec, docid blocks, and the DAAT/block-max top-k driver — come from `concorde-index`;
//! search ranks by BM25 from `concorde-rank` over the norms, statistics and impacts this
//! canister keeps.
//!
//! ## Surface (v0)
//!
//! - `ingest_text(docs)` / `delete_docs(keys)`: durable pending-log appends; searchable
//!   after bounded `admin_flush` steps apply them (under-posted-until-flush lag).
//! - `search(query, k)`: promoted driver over live postings minus tombstones;
//!   deterministic (score desc, docid asc).
//! - `admin_flush()` / `admin_merge_step(budget)`: controller-guarded bounded steps.
//! - `get_stats()`: O(1)-ish counters from the meta/stats cells and log length.
//!
//! Per-call loop budgets are documented constants in [`state`]; violations reject the
//! whole call before any mutation. Router fan-out wiring is a later slice: DML/read
//! endpoints are intentionally unguarded at this stage.

#![cfg_attr(
    test,
    expect(
        clippy::cast_precision_loss,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]
#![expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::fn_params_excessive_bools,
    clippy::indexing_slicing,
    clippy::manual_let_else,
    clippy::needless_pass_by_value,
    clippy::struct_excessive_bools,
    clippy::unnecessary_wraps,
    clippy::unused_self,
    clippy::wildcard_enum_match_arm,
    unreachable_pub,
    unsafe_code,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![cfg_attr(all(feature = "canbench", target_family = "wasm"), no_main)]

pub mod analyzer;
mod analyzer_mecab;
mod analyzer_multilingual;
mod backfill;
mod guards;
mod init;
mod state;

#[cfg(feature = "canbench")]
mod bench;

use candid::{CandidType, Principal};
use ic_cdk_macros::{init, post_upgrade, query, update};
use serde::{Deserialize, Serialize};

pub use analyzer::{
    ANALYZER_KOREAN, ANALYZER_MECAB, ANALYZER_MULTILINGUAL, ANALYZER_UNICODE_BIGRAM,
};
pub use backfill::{
    RegisterTextBackfillRequest, TextBackfillControl, TextBackfillPhase, TextBackfillScope,
    TextBackfillSealProof, TextBackfillStatus,
};
/// Dictionary-relay protocol types (plans 0335/0342). SINGLE SOURCE OF TRUTH is the shared
/// kernel module (`gleaph_graph_kernel::provisioning::dictionary`) — re-exported here for the
/// canister's Candid surface.
pub use gleaph_graph_kernel::provisioning::dictionary::{
    CompressedDictFinalize, CompressedDictUpload, DictState, DictStatus,
    MAX_DICT_COMPRESSED_CHUNK_BYTES,
};
pub use init::TextCanisterInitArgs;
pub use state::MAX_DICT_CHUNK_BYTES;

/// One part of a document to index (most documents travel whole, as part 0 of 1). Keys are
/// caller-owned u64 identities (vertex ids); re-ingesting a key updates it (delete + insert
/// semantics) once its last part arrives.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TextDoc {
    /// Caller-owned document identity.
    pub key: u64,
    /// Raw text of this part; analyzed by the production analyzer at enqueue time.
    pub text: String,
    /// Which part of the document `text` is.
    pub part: TextPart,
}

impl TextDoc {
    /// The parts `text` travels in as the document `key`
    /// ([`document_parts`](gleaph_graph_kernel::text_wire::document_parts)).
    #[must_use]
    pub fn parts(key: u64, version: u64, text: &str) -> Vec<Self> {
        gleaph_graph_kernel::text_wire::document_parts(version, text)
            .into_iter()
            .map(|(part, piece)| Self {
                key,
                text: piece.to_owned(),
                part,
            })
            .collect()
    }
}

pub use gleaph_graph_kernel::text_wire::{CharSpan, TextPart, TextSnippet, TextWriteError};

/// One ranked hit. Ordering of the returned vector is the deterministic contract:
/// score descending, then key ascending among equal scores.
#[derive(CandidType, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextHit {
    /// Caller-owned key the document was ingested under.
    pub key: u64,
    /// BM25 score in fixed point with
    /// [`TEXT_SCORE_FRACTION_BITS`](gleaph_graph_kernel::text_wire::TEXT_SCORE_FRACTION_BITS)
    /// fractional bits.
    pub score: u32,
}

pub use gleaph_graph_kernel::text_wire::FlushReport;

/// Bounded merge-step outcome; repeat until `done`.
#[derive(CandidType, Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct MergeStepReport {
    /// Segments merged this step (the inputs of every merge run).
    pub segments_merged: u64,
    /// Deleted documents the merges dropped from the index.
    pub docs_dropped: u64,
    /// True when the merge policy has nothing left to merge.
    pub done: bool,
}

/// Index totals over every segment and the pending log.
#[derive(CandidType, Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TextIndexStats {
    /// Registered analyzer pipeline id (see the `ANALYZER_*` constants).
    pub analyzer_id: u32,
    /// Live (not deleted) documents.
    pub ndocs: u64,
    /// Analyzed units of every document in the segments, deleted ones included until a merge
    /// drops them: BM25's collection length.
    pub total_units: u64,
    /// Deleted documents a merge has not dropped yet.
    pub tombstoned_docs: u64,
    /// Pending ops not yet sealed by a flush.
    pub pending_ops: u64,
    /// Live segments.
    pub segments: u32,
    /// Documents left out of the index for being longer than it takes (each delivery of one
    /// counts).
    pub left_out_docs: u64,
    /// Documents whose last part has not arrived.
    pub staged_docs: u64,
}

/// Init accepts the candid-encoded [`TextCanisterInitArgs`]; EMPTY argument bytes (as
/// sent by bare wasm installs such as canbench) fall back to defaults instead of
/// trapping, leaving the deny-all controller sentinel.
#[init]
fn init() {
    let raw = ic_cdk::api::msg_arg_data();
    let args: Option<TextCanisterInitArgs> = if raw.is_empty() {
        None
    } else {
        Some(
            candid::decode_args::<(TextCanisterInitArgs,)>(&raw)
                .expect("decode init args")
                .0,
        )
    };
    // Plan 0331: the pinned analyzer id rides the init args, validated fail-closed at
    // the open (∈ {1, 2}); an unset/omitted field defaults to the unicode-bigram
    // pipeline (bare wasm installs such as canbench keep working unchanged).
    // Plan 0343: the kinds selection rides alongside; empty = no dictionary.
    state::set_init_analyzer(args.as_ref().and_then(|a| a.analyzer_id));
    state::set_init_kinds(args.as_ref().map(|a| a.kinds.clone()));
    state::set_init_options(args.as_ref().map(|a| {
        state::CreationOptions {
            positions: a.positions,
            // Admission refuses stop words without a language; install args that carry them
            // anyway fail the install instead of indexing every word.
            words: analyzer_multilingual::Words::new(a.language, a.stop_words)
                .expect("STOP WORDS needs a LANGUAGE whose list says which"),
            document_limit: a.document_limit,
        }
    }));
    state::with_stores(|stores| {
        stores.set_controller(args.as_ref().and_then(|a| a.controller));
        // Plan 0335 §5-2: the Provision relay caller rides the init args; `None`/anonymous
        // denies everyone on the two relay endpoints (fail-closed).
        stores.set_dict_relay_caller(args.as_ref().and_then(|a| a.dict_relay_caller));
    });
}

/// Upgrade reopen: rebinds the store through the same validated open path as first use;
/// incompatible layout bytes trap here instead of serving wrong state.
#[post_upgrade]
fn post_upgrade() {
    state::with_stores(|_| {});
    // Timers do not survive upgrades; re-arm when a flush or merge is still owed.
    if state::with_stores(|stores| stores.has_background_work()) {
        arm_flush_timer();
    }
}

// -- Self-driven upkeep timer ------------------------------------------------------------
//
// The canister owns its pending log and its segments, so it also owns convergence: enqueueing
// arms a one-shot timer whose bounded steps seal the log into segments and then run the merges
// the policy picks, re-arming until neither is owed. This keeps the index fresh and compact in
// the background without a Router-side timer or per-tick controller calls, and costs nothing
// while idle. Timers do not survive upgrades, so `post_upgrade` re-arms if work remains.

#[cfg(target_family = "wasm")]
thread_local! {
    static FLUSH_TIMER_ARMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(target_family = "wasm")]
fn arm_flush_timer() {
    FLUSH_TIMER_ARMED.with(|armed| {
        if armed.get() {
            return;
        }
        armed.set(true);
        ic_cdk_timers::set_timer(std::time::Duration::ZERO, flush_tick());
    });
}

#[cfg(not(target_family = "wasm"))]
fn arm_flush_timer() {}

#[cfg(target_family = "wasm")]
#[expect(
    clippy::unused_async,
    reason = "ic-cdk-timers schedules a future, so the tick is async without awaiting"
)]
async fn flush_tick() {
    if !state::with_stores(state::TextStores::background_step) {
        FLUSH_TIMER_ARMED.with(|armed| armed.set(false));
        return;
    }
    ic_cdk_timers::set_timer(std::time::Duration::ZERO, flush_tick());
}

/// Analyzes each document part and durably logs one upsert op per completed document; a
/// document longer than the index takes is left out (and counted), not refused. A whole call is
/// refused, before the first append, only as [`TextWriteError`] says. Callable by the controller
/// (Router) or an attached Graph shard writer.
#[update(guard = "guards::guard_controller_or_writer_shard")]
fn ingest_text(docs: Vec<TextDoc>) -> Result<(), TextWriteError> {
    let writer = state::Writer::Caller(ic_cdk::api::msg_caller());
    let result = state::with_stores(|stores| stores.enqueue_ingest(writer, docs));
    if result.is_ok() {
        arm_flush_timer();
    }
    result
}

/// Durably logs delete ops (update = delete + insert on re-ingest). Bounded by
/// `MAX_KEYS_PER_DELETE`. Unknown keys are deterministic no-ops at flush. Callable by the
/// controller (Router) or an attached Graph shard writer.
#[update(guard = "guards::guard_controller_or_writer_shard")]
fn delete_docs(keys: Vec<u64>) -> Result<(), TextWriteError> {
    let writer = state::Writer::Caller(ic_cdk::api::msg_caller());
    let result = state::with_stores(|stores| stores.enqueue_delete(writer, keys));
    if result.is_ok() {
        arm_flush_timer();
    }
    result
}

/// Read-only ranked search over the sealed segments minus deleted documents. `k` clamps to
/// `MAX_SEARCH_K`; an empty/unknown-term query returns an empty result rather than an
/// error.
#[query(guard = "guards::guard_controller")]
fn search(query: String, k: u32) -> Result<Vec<TextHit>, String> {
    state::with_stores(|stores| stores.search(&query, k))
}

/// Read-only snippets: for each of `texts` (values of the indexed property, in the Router's row
/// order), the window of at most `chars` characters that best matches `query`, read as `search`
/// reads it, with its matches marked in characters. Bounds in
/// [`gleaph_graph_kernel::text_wire`].
#[query(guard = "guards::guard_controller")]
fn snippets(query: String, texts: Vec<String>, chars: u32) -> Result<Vec<TextSnippet>, String> {
    state::with_stores(|stores| stores.snippets(&query, &texts, chars))
}

/// Read-only highlights: for each of `texts`, every match of `query`, in characters, under the
/// bounds of [`snippets`].
#[query(guard = "guards::guard_controller")]
fn highlights(query: String, texts: Vec<String>) -> Result<Vec<Vec<CharSpan>>, String> {
    state::with_stores(|stores| stores.highlights(&query, &texts))
}

/// Read-only phrase search: the live documents holding `query`'s words (and CJK bigrams) at
/// their relative positions, ranked like [`search`]. `k` clamps to `MAX_SEARCH_K`. Rejects an
/// index created without `WITH POSITIONS`.
#[query(guard = "guards::guard_controller")]
fn search_phrase(query: String, k: u32) -> Result<Vec<TextHit>, String> {
    state::with_stores(|stores| stores.search_phrase(&query, k))
}

/// Candidate-scoped ranked retrieval (plan 0344): scores only the caller-supplied
/// document keys and returns every match ordered `(score desc, key asc)`. Wasm
/// enforces the stored-controller guard; unmatched or unknown keys yield no hit.
/// Rejects oversized queries, oversized or non-ascending key sets before any work.
#[query(guard = "guards::guard_controller")]
fn search_candidates(query: String, keys: Vec<u64>) -> Result<Vec<TextHit>, String> {
    state::with_stores(|stores| stores.search_candidates(&query, &keys))
}

/// Candidate-scoped phrase search: [`search_candidates`] matching `query` as a phrase, as
/// [`search_phrase`] does. Rejects an index created without `WITH POSITIONS`.
#[query(guard = "guards::guard_controller")]
fn search_phrase_candidates(query: String, keys: Vec<u64>) -> Result<Vec<TextHit>, String> {
    state::with_stores(|stores| stores.search_phrase_candidates(&query, &keys))
}

/// Controller-guarded merge step: runs up to `budget` merges the merge policy picks (the
/// upkeep timer runs them too), dropping deleted documents. `budget = 0` is rejected
/// fail-closed; larger budgets clamp to `MAX_MERGES_PER_STEP`. Repeat until `done`.
#[update(guard = "guards::guard_controller")]
fn admin_merge_step(budget: u32) -> Result<MergeStepReport, String> {
    if budget == 0 {
        return Err("merge budget must be >= 1".to_string());
    }
    Ok(state::with_stores(|stores| stores.merge_step(budget)))
}

/// Controller-guarded text attach handshake leg: authorizes one Graph shard canister to deliver
/// its pending document log through `ingest_text` / `delete_docs`. The Router calls this before
/// it points the shard at this canister, so the shard's first delivery is already authorized.
#[update(guard = "guards::guard_controller")]
fn admin_attach_shard_canister(shard_id: u32, shard: Principal) -> Result<(), String> {
    state::with_stores(|stores| stores.attach_writer_shard(shard_id, shard))
}

/// Controller-guarded inverse of [`admin_attach_shard_canister`]: the Router calls this when it
/// unregisters the shard, so the departed shard canister can no longer write documents.
/// Idempotent: detaching a shard with no attached writer succeeds.
#[update(guard = "guards::guard_controller")]
fn admin_detach_shard_canister(shard_id: u32) -> Result<(), String> {
    state::with_stores(|stores| stores.detach_writer_shard(shard_id));
    Ok(())
}

// -- Analyzer-2 dictionary upload (plan 0331, ADR 0087 chunk analogy) -----------------------

/// Relay-guarded append of one dictionary chunk (≤ [`MAX_DICT_CHUNK_BYTES`] raw / [`MAX_DICT_COMPRESSED_CHUNK_BYTES`] framed).
/// Accepts the stored controller (Router) OR the provision relay caller (plan 0335 §5-2).
/// Wire (plan 0353): trailing `opt` mode — `None` = raw (byte-identical behavior), `Some`
/// = framed (plan 0342: verify THIS frame's digest, decode it immediately, append the raw
/// bytes to region 16 — compressed bytes are never persisted). Fail-closed unless this
/// index pins a dictionary-carrying analyzer (id 0 or id 2) and the dictionary is not yet
/// finalized; returns the new TOTAL raw length of region 16.
#[update(guard = "guards::guard_controller_or_relay_caller")]
fn admin_upload_dict_chunk(
    bytes: Vec<u8>,
    compressed: Option<CompressedDictUpload>,
) -> Result<u64, String> {
    state::with_stores(|stores| stores.upload_dict_chunk(bytes, compressed))
}

/// Relay-guarded dictionary finalize (trailing `opt` mode per plan 0335). RAW mode:
/// verifies the streaming identity (`xxh3_128` over the concatenated region) against
/// `expected_digest`, then structurally validates + materializes the resident set
/// (plan 0334 rebind: validate + resident memcpy, NO decode). FRAMED mode (plan 0342):
/// verifies the ACCUMULATED raw digest (streamed over region 16 during upload) + the total
/// raw length against the declared record, then runs the same validation. Accepts the
/// stored controller (Router) OR the provision relay caller (plan 0335 §5-2). Idempotent
/// on an exact Finalized replay in both modes; any failure rejects WITHOUT recording
/// Finalized state (framed failures reset region 16 + frame counter so a retry re-streams
/// from frame 0).
#[update(guard = "guards::guard_controller_or_relay_caller")]
fn admin_finalize_dict_upload(
    expected_digest: u128,
    compressed: Option<CompressedDictFinalize>,
) -> Result<DictStatus, String> {
    state::with_stores(|stores| stores.finalize_dict_upload(expected_digest, compressed))
}

/// Read-only dictionary status (state / digest / len).
#[query]
fn admin_get_dict_status() -> DictStatus {
    state::with_stores(|stores| stores.dict_status())
}

/// Controller-guarded bounded flush step: seals a FIFO prefix of the pending ops as one new
/// segment. Repeat until `done` to make ingested documents searchable.
#[update(guard = "guards::guard_controller")]
fn admin_flush() -> FlushReport {
    state::with_stores(|stores| stores.flush_step(state::FLUSH_OPS_BUDGET))
}

/// O(1)-ish counters from the meta cell, stats cell, and pending log length.
#[query]
fn get_stats() -> TextIndexStats {
    state::with_stores(|stores| stores.get_stats())
}

// -- Text backfill pull worker (ADR 0059) --------------------------------------------------

/// Controller-guarded registration of one immutable text backfill identity. Fail-closed
/// validation precedes any effect; an exact replay returns the durable status, a
/// conflicting identity is rejected without touching the registered build.
#[update(guard = "guards::guard_controller")]
fn admin_register_text_backfill(
    registration: RegisterTextBackfillRequest,
) -> Result<TextBackfillStatus, String> {
    backfill::with_cells(|cells| {
        // Plan 0331: analyzer-2 registrations hold until the dictionary is finalized.
        // Plan 0343: the hold predicate is kinds-aware — the LOCAL meta kinds are the
        // authority (the scope carries the Router's analyzer claim, not the kinds).
        let (dict_finalized, kinds) = state::with_stores(|stores| stores.backfill_hold_inputs());
        backfill::register_text_backfill(cells, registration, dict_finalized, &kinds)
    })
}

/// Controller-guarded bounded pull step: up to `min(budget, MAX_INDEX_BUILD_ADVANCE_PAGES)`
/// iterations of prepare → fetch one raw-text canonical export page from the home Graph
/// shard → analyze + ingest + cursor advance. No stable mutation happens before a fully
/// decoded successful reply; repeat until [`TextBackfillStatus::done`].
#[update(guard = "guards::guard_controller")]
async fn admin_advance_text_backfill(
    control: TextBackfillControl,
    budget: u32,
) -> Result<TextBackfillStatus, String> {
    let result =
        backfill::advance_text_backfill_with(control, budget, backfill::fetch_index_export_page)
            .await;
    // Backfill enqueues documents into the same pending log as `ingest_text`; convergence is the
    // canister's own job, so an advance that produced work must arm the flush timer exactly like
    // a direct ingest. Without this, an index created after the data already exists (backfill
    // path) would stay pending until unrelated DML happens to arm the timer.
    if result.is_ok() {
        arm_flush_timer();
    }
    result
}

/// Controller-guarded seal fence: captures the Router proof epoch after the base scan
/// converged. An identical proof replays exactly; anything else fails closed.
#[update(guard = "guards::guard_controller")]
fn admin_seal_text_backfill(
    control: TextBackfillControl,
    proof: TextBackfillSealProof,
) -> Result<TextBackfillStatus, String> {
    backfill::with_cells(|cells| backfill::seal_text_backfill(cells, &control, proof))
}

/// Controller-guarded terminal abort: clears the resumable pull state; ingested documents
/// remain replay-safe. Idempotent; the aborted identity is never reusable.
#[update(guard = "guards::guard_controller")]
fn admin_abort_text_backfill(control: TextBackfillControl) -> Result<TextBackfillStatus, String> {
    backfill::with_cells(|cells| backfill::abort_text_backfill(cells, &control))
}

/// Read-only status for the Router convergence poll (`None` before any registration).
#[query]
fn get_text_backfill_status() -> Result<Option<TextBackfillStatus>, String> {
    Ok(backfill::with_cells(|cells| {
        backfill::text_backfill_status(cells)
    }))
}

#[cfg(test)]
mod wire_contract_tests {
    use candid::{decode_args, encode_args};
    use gleaph_graph_kernel::provisioning::dictionary::MAX_DICT_COMPRESSED_CHUNK_BYTES;

    use crate::{CompressedDictFinalize, CompressedDictUpload};

    /// Sender/receiver encoding match (the agreed plan-0335 completion condition): the
    /// relay endpoints gained a trailing `opt` mode argument, so OLD single-arg raw
    /// senders must decode under the NEW receivers with the mode filled as `None`
    /// (Candid optional-field evolution), and the framed sender shape must round-trip.
    #[test]
    fn old_raw_single_arg_sender_decodes_as_none_mode() {
        // Old upload sender `(blob)` under the new receiver `(blob, opt CompressedDictUpload)`.
        let raw = encode_args((vec![1u8, 2, 3],)).unwrap();
        let decoded: (Vec<u8>, Option<CompressedDictUpload>) = decode_args(&raw).unwrap();
        assert_eq!(decoded, (vec![1, 2, 3], None));

        // Old finalize sender `(nat)` under the new receiver `(nat, opt CompressedDictFinalize)`.
        let raw = encode_args((u128::MAX,)).unwrap();
        let decoded: (u128, Option<CompressedDictFinalize>) = decode_args(&raw).unwrap();
        assert_eq!(decoded, (u128::MAX, None));
    }

    #[test]
    fn framed_sender_shapes_roundtrip_against_receivers() {
        let upload = CompressedDictUpload {
            frame_digest: 0xDEAD_BEEF,
            raw_len: 52_931_159,
        };
        let bytes = encode_args((vec![7u8; 16], Some(upload.clone()))).unwrap();
        let decoded: (Vec<u8>, Option<CompressedDictUpload>) = decode_args(&bytes).unwrap();
        assert_eq!(decoded, (vec![7; 16], Some(upload)));

        let finalize = CompressedDictFinalize {
            raw_digest: 0xCCDD,
            raw_len: 52_931_159,
        };
        let bytes = encode_args((finalize.raw_digest, Some(finalize.clone()))).unwrap();
        let decoded: (u128, Option<CompressedDictFinalize>) = decode_args(&bytes).unwrap();
        assert_eq!(decoded, (finalize.raw_digest, Some(finalize)));
    }

    #[test]
    fn max_compressed_chunk_call_fits_the_2mib_cross_subnet_limit() {
        // A full-size compressed chunk call plus its Candid metadata (the receiver's arg
        // tuple) must stay under the 2 MiB cross-subnet inter-canister payload limit.
        let args = (
            vec![0u8; MAX_DICT_COMPRESSED_CHUNK_BYTES],
            Some(CompressedDictUpload {
                frame_digest: 0xABCD,
                raw_len: 52_931_159,
            }),
        );
        let bytes = encode_args(args).unwrap();
        assert!(
            bytes.len() <= 2 * 1024 * 1024,
            "max compressed chunk call encoded to {} bytes, exceeding 2 MiB",
            bytes.len()
        );
    }
}

/// The Candid service, kept in a private module so the `get_candid_pointer` export the macro
/// writes (`#[no_mangle]`, so still exported from the wasm) is not part of this crate's API.
mod candid_export {
    use super::{
        CharSpan, CompressedDictFinalize, CompressedDictUpload, DictStatus, FlushReport,
        MergeStepReport, Principal, RegisterTextBackfillRequest, TextBackfillControl,
        TextBackfillSealProof, TextBackfillStatus, TextDoc, TextHit, TextIndexStats, TextSnippet,
        TextWriteError,
    };

    ic_cdk::export_candid!();
}
