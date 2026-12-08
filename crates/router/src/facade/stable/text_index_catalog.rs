//! Row-oriented TEXT index definition catalog in stable memory (plan 0297).
//!
//! The Router is the sole SSOT for text-index definitions, mirroring the derived vector-index
//! catalog ([`super::vector_index_catalog`]). One record pins the indexed vertex label +
//! property (both Router-interned ids), the pinned analyzer pipeline id (v0 production
//! analyzer = 1, ADR 0077), an optional single canister target, and a fail-closed
//! [`TextIndexStatus`].
//!
//! - `ROUTER_TEXT_INDEXES`: `(graph_id, text_index_id) → TextIndexDefRecord`
//!
//! ## Status model (fail-closed)
//!
//! The stored status follows the backfill lifecycle: `Registered` (declared, no canister;
//! not planner-visible), `Backfilling` (provisioned; migration-driven backfill in flight;
//! NOT planner-visible), `Ready` (backfill converged and sealed — the ONLY
//! planner/query-visible state, see [`planning_visible_text_indexes`]), and `Dropping`
//! (`DROP TEXT INDEX` is deleting the canister, ADR 0138; invisible and never re-attached). A provisioned
//! definition is born `Backfilling` so an empty-but-visible index can never serve
//! false-negative reads (ADR 0059); the single exact
//! transition is [`complete_text_backfill`], which rejects every other state without
//! mutating the row.

use std::borrow::Cow;

use super::indexed_catalog::{PreparedCatalogEpoch, TopologyEpoch};
use std::ops::Bound;

use candid::{CandidType, Decode, Encode, Principal};
use gleaph_graph_kernel::entry::{GraphId, IndexNameId, PropertyId, VertexLabelId};
use gleaph_graph_kernel::index::PhysicalIndexId;
use gleaph_graph_kernel::provisioning::init_args::{
    TextDocumentLimit, TextLanguage, TextPositions, TextStopWords,
};
use ic_stable_structures::storable::{Bound as StorableBound, Storable};
use serde::{Deserialize, Serialize};

use crate::facade::stable::{ROUTER_NEXT_TEXT_INDEX_ID, ROUTER_TEXT_INDEXES};
use crate::state::RouterError;
use gleaph_graph_kernel::provisioning::dictionary::DictKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TextIndexKey {
    pub graph_id: GraphId,
    pub text_index_id: u32,
}

impl TextIndexKey {
    pub const fn new(graph_id: GraphId, text_index_id: u32) -> Self {
        Self {
            graph_id,
            text_index_id,
        }
    }
}

/// Lifecycle of a TEXT index definition. `Registered` = declared, backfill not started;
/// `Backfilling` = migration-driven backfill in flight; `Ready` = converged + sealed and
/// the only planner/query-visible state; `Dropping` = `DROP TEXT INDEX` started deleting the
/// definition's canister (ADR 0138): invisible, never attached again, and its logical name stays
/// taken until the drop finishes and removes the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub(crate) enum TextIndexStatus {
    Registered,
    Backfilling,
    Ready,
    Dropping,
}

/// One TEXT index definition row. Creation-fixed shape: label/property/analyzer changes are
/// drop + recreate, never in-place mutation.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub(crate) struct TextIndexDefRecord {
    pub text_index_id: u32,
    /// Graph-scoped logical index name (`CREATE TEXT INDEX <name>`), interned in the shared
    /// index-name catalog so cross-kind name collisions stay detectable in one place.
    pub index_name_id: IndexNameId,
    pub label_id: VertexLabelId,
    pub property_id: PropertyId,
    /// Analyzer pipeline identity pinned at creation (ADR 0077 v0 production pipeline = 1).
    pub analyzer_id: u32,
    /// Selected dictionary kinds pinned at creation (plan 0343): canonical sorted
    /// `DictKind` vec, empty = no dictionary (the default). Validated against the
    /// (analyzer, kinds) strict matrix at registration; replay equality covers it.
    pub kinds: Vec<DictKind>,
    /// Whether the index keeps term positions for phrase queries, pinned at creation
    /// (`WITH POSITIONS`); replay equality covers it.
    pub positions: TextPositions,
    /// The language whose stems the index adds, pinned at creation (`LANGUAGE <name>`);
    /// replay equality covers it.
    pub language: TextLanguage,
    /// Whether the index drops its language's stop words, pinned at creation
    /// (`WITHOUT STOP WORDS`); replay equality covers it.
    pub stop_words: TextStopWords,
    /// The longest value the index takes, pinned at creation (`MAX DOCUMENT BYTES <n>`);
    /// replay equality covers it.
    pub document_limit: TextDocumentLimit,
    /// `None` while `Registered`; always non-anonymous when set.
    pub target: Option<Principal>,
    pub status: TextIndexStatus,
}

/// Versioned stable envelope (ADR 0007). The current layout is `V1`; fresh-state installs only,
/// and an unknown variant fails closed at decode rather than being silently misdecoded.
#[derive(Clone, Debug, CandidType, Serialize, Deserialize)]
enum TextIndexDefStableRecord {
    V1(TextIndexDefRecord),
}

impl Storable for TextIndexKey {
    const BOUND: StorableBound = StorableBound::Bounded {
        max_size: 8,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.into_bytes())
    }

    fn into_bytes(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(8);
        out.extend_from_slice(&self.graph_id.to_le_bytes());
        out.extend_from_slice(&self.text_index_id.to_le_bytes());
        out
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let bytes = bytes.as_ref();
        let mut graph = [0; 4];
        let mut index = [0; 4];
        graph.copy_from_slice(&bytes[0..4]);
        index.copy_from_slice(&bytes[4..8]);
        Self {
            graph_id: GraphId::from_le_bytes(graph),
            text_index_id: u32::from_le_bytes(index),
        }
    }
}

impl Storable for TextIndexDefRecord {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.clone().into_bytes())
    }

    fn into_bytes(self) -> Vec<u8> {
        Encode!(&TextIndexDefStableRecord::V1(self)).expect("encode text index def")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        match Decode!(bytes.as_ref(), TextIndexDefStableRecord).expect("decode text index def") {
            TextIndexDefStableRecord::V1(record) => record,
        }
    }
}

/// Read-only allocator preflight. Allocation is monotonic and zero is permanently invalid.
pub(crate) fn preflight_allocate_text_index_id() -> Result<(), RouterError> {
    next_available_text_index_id().map(|_| ())
}

/// Allocate one opaque physical text-index id. IDs are never rewound or reused.
pub(crate) fn allocate_text_index_id() -> Result<u32, RouterError> {
    let raw = next_available_text_index_id()?;
    ROUTER_NEXT_TEXT_INDEX_ID.with_borrow_mut(|next_id| {
        next_id.set(raw + 1);
        Ok(raw)
    })
}

fn next_available_text_index_id() -> Result<u32, RouterError> {
    let mut raw = ROUTER_NEXT_TEXT_INDEX_ID.with_borrow(|next_id| *next_id.get());
    if raw == 0 {
        return Err(RouterError::Internal(
            "text index allocator stored zero".into(),
        ));
    }
    loop {
        let _next = raw
            .checked_add(1)
            .ok_or_else(|| RouterError::IdExhausted("text index id".into()))?;
        let occupied = ROUTER_TEXT_INDEXES
            .with_borrow(|map| map.iter().any(|entry| entry.key().text_index_id == raw));
        if !occupied {
            return Ok(raw);
        }
        raw += 1;
    }
}

/// Only the composite (id 0, `multilingual`) stems words, so only it takes a `LANGUAGE`; the
/// other analyzers refuse one instead of ignoring it. Stop words are dropped from a language's
/// list, so dropping them needs a language.
pub(crate) fn validate_analyzer_language(
    analyzer_id: u32,
    language: TextLanguage,
    stop_words: TextStopWords,
) -> Result<(), RouterError> {
    if language == TextLanguage::Unspecified && stop_words == TextStopWords::Dropped {
        return Err(RouterError::InvalidArgument(
            "WITHOUT STOP WORDS needs a LANGUAGE whose list says which words to drop".to_owned(),
        ));
    }
    match (analyzer_id, language) {
        (_, TextLanguage::Unspecified) | (0, _) => Ok(()),
        (other, language) => Err(RouterError::InvalidArgument(format!(
            "analyzer {other} does not take LANGUAGE {} (only multilingual stems words)",
            language.name().unwrap_or("unspecified")
        ))),
    }
}

/// Validates one (analyzer, kinds) pair against the plan-0343 strict matrix (the
/// admission mirror of the provision/kernel `dict_required` predicate):
///
/// - id 1 (unicode-bigram) is dictionary-free: any non-empty kinds rejects;
/// - id 2 (japanese) requires exactly kinds == [Japanese];
/// - id 3 (korean) requires exactly kinds == [Korean];
/// - id 0 (koine) takes any SUBSET of {Japanese, Korean, Thai, Chinese} (empty = dict-less koine).
///
/// Multi-kind selections PASS admission here (they are representable and
/// comparable); the relay preflight (provision) and the canister open reject the
/// actual multi-container load until the layout is decided.
pub(crate) fn validate_analyzer_kinds(
    analyzer_id: u32,
    kinds: &[DictKind],
) -> Result<(), RouterError> {
    use DictKind::{Chinese, Japanese, Korean, Thai};
    let valid = match analyzer_id {
        // 0 = ANALYZER_MULTILINGUAL (koine): any subset of {Japanese, Korean, Thai, Chinese}.
        0 => kinds
            .iter()
            .all(|kind| matches!(kind, Japanese | Korean | Thai | Chinese)),
        // 1 = ANALYZER_UNICODE_BIGRAM: dictionary-free.
        1 => kinds.is_empty(),
        // 2 = ANALYZER_MECAB (japanese): exactly [Japanese].
        2 => kinds == [Japanese],
        // 3 = ANALYZER_KOREAN (korean): exactly [Korean].
        3 => kinds == [Korean],
        // Unregistered ids are rejected by the caller before reaching here.
        _ => false,
    };
    if valid {
        return Ok(());
    }
    Err(RouterError::InvalidArgument(format!(
        "analyzer {analyzer_id} does not admit dictionary kinds {kinds:?} \
         (strict matrix: 1 takes none, 2 takes [Japanese], 3 takes [Korean], \
         0 takes any subset of {{Japanese, Korean, Thai, Chinese}})"
    )))
}

/// At most one TEXT index per (label, property) per graph (v1 contract, mirroring the vector
/// catalog's one-index-per-embedding rule): backfill/DML fan-out keys on the (label, property)
/// pair, so a second definition would receive duplicated writes. A row in any status claims its
/// pair, `Dropping` included, until the drop removes it.
///
/// Read-only. Admission calls it before interning a name, allocating an id or provisioning a
/// canister, and [`register_text_index`] calls it again at the write.
pub(crate) fn preflight_text_property_unclaimed(
    graph_id: GraphId,
    label_id: VertexLabelId,
    property_id: PropertyId,
) -> Result<(), RouterError> {
    let claimed = ROUTER_TEXT_INDEXES.with_borrow(|map| {
        map.range((
            Bound::Included(graph_lower(graph_id)),
            graph_upper(graph_id),
        ))
        .any(|entry| entry.value().label_id == label_id && entry.value().property_id == property_id)
    });
    if claimed {
        return Err(RouterError::Conflict(format!(
            "vertex label {} property {} already has a text index in this graph",
            label_id.raw(),
            property_id.raw()
        )));
    }
    Ok(())
}

/// The definition one TEXT-index registration writes, apart from the graph it belongs to and the idempotency flag.
///
/// `index_name_id`, `label_id` and `property_id` are three distinct id newtypes and `analyzer_id` a bare `u32`, so the positional form
/// let a call site pass the analyzer id where a label id belongs.
pub(crate) struct TextIndexDefinition {
    pub(crate) text_index_id: u32,
    pub(crate) index_name_id: IndexNameId,
    pub(crate) label_id: VertexLabelId,
    pub(crate) property_id: PropertyId,
    pub(crate) analyzer_id: u32,
    pub(crate) kinds: Vec<DictKind>,
    pub(crate) positions: TextPositions,
    pub(crate) language: TextLanguage,
    pub(crate) stop_words: TextStopWords,
    pub(crate) document_limit: TextDocumentLimit,
    pub(crate) target: Option<Principal>,
}

/// Register one TEXT index definition after full validation. The caller has already interned
/// `index_name_id` and resolved `label_id`/`property_id`; this function owns the durable insert
/// and every conflict check against existing definitions (cross-kind name reuse, id-key
/// conflicts, and duplicate property coverage through [`preflight_text_property_unclaimed`]).
///
/// Returns whether the definition was newly created; an exact duplicate of `(index_name_id)`
/// with `if_not_exists` returns `Ok(false)` without mutating anything.
pub(crate) fn register_text_index(
    graph_id: GraphId,
    definition: TextIndexDefinition,
    if_not_exists: bool,
) -> Result<bool, RouterError> {
    let TextIndexDefinition {
        text_index_id,
        index_name_id,
        label_id,
        property_id,
        analyzer_id,
        kinds,
        positions,
        language,
        stop_words,
        document_limit,
        target,
    } = definition;
    if target.is_some_and(|target| target == Principal::anonymous()) {
        return Err(RouterError::InvalidArgument(
            "text index target canister must not be the anonymous principal".to_owned(),
        ));
    }
    // Catalog pin lift (plan 0331, plan 0332 widening, plan 0341 id 3): the
    // creation-pinned analyzer must be one of the admitted set — ids mirror
    // text_canister::{ANALYZER_MULTILINGUAL, ANALYZER_UNICODE_BIGRAM, ANALYZER_MECAB,
    // ANALYZER_KOREAN}; id 0 is the DEFAULT (absent clause).
    if analyzer_id > 3 {
        return Err(RouterError::InvalidArgument(format!(
            "unregistered text analyzer id {analyzer_id} (admitted set: 0, 1, 2, 3)"
        )));
    }
    // Plan 0343: the (analyzer, kinds) strict matrix — the SAME predicate the
    // provision/kernel `dict_required` enforces, re-checked at the admission
    // boundary so an invalid pair fails before any durable or remote effect.
    // Canonical order for the durable row (DDL input order normalized here).
    let mut kinds = kinds;
    kinds.sort();
    kinds.dedup();
    validate_analyzer_kinds(analyzer_id, &kinds)?;
    validate_analyzer_language(analyzer_id, language, stop_words)?;

    let key = TextIndexKey::new(graph_id, text_index_id);
    if ROUTER_TEXT_INDEXES.with_borrow(|map| map.contains_key(&key)) {
        if if_not_exists {
            return Ok(false);
        }
        return Err(RouterError::Conflict(format!(
            "text index already exists: {text_index_id}"
        )));
    }

    if super::index_name_catalog::index_name(graph_id, index_name_id).is_none() {
        return Err(RouterError::InvalidArgument(format!(
            "logical text index name id {} is not registered in this graph",
            index_name_id.raw()
        )));
    }

    // Cross-kind logical-name exclusivity: a name already owned by a property or vector index
    // can never be claimed by a text index (and vice versa is enforced by those catalogs'
    // callers consulting this catalog).
    if get_text_index_by_name_id(graph_id, index_name_id).is_some() {
        if if_not_exists {
            return Ok(false);
        }
        return Err(RouterError::Conflict(format!(
            "logical index name id {} already has a text index in this graph",
            index_name_id.raw()
        )));
    }

    preflight_text_property_unclaimed(graph_id, label_id, property_id)?;

    let def = TextIndexDefRecord {
        text_index_id,
        index_name_id,
        label_id,
        property_id,
        analyzer_id,
        kinds,
        positions,
        language,
        stop_words,
        document_limit,
        target,
        status: resolve_status(target.is_some()),
    };
    ROUTER_TEXT_INDEXES.with_borrow_mut(|map| {
        map.insert(key, def);
    });
    Ok(true)
}

/// A provisioned definition is born `Backfilling`: it stays planner-INVISIBLE until its
/// backfill converges ([`complete_text_backfill`]), closing the false-negative window an
/// empty-but-visible index would open (ADR 0059).
fn resolve_status(has_target: bool) -> TextIndexStatus {
    if has_target {
        TextIndexStatus::Backfilling
    } else {
        TextIndexStatus::Registered
    }
}

/// Completes the backfill lifecycle `Backfilling → Ready` once the Router convergence
/// proof holds (text-canister scan done AND the Graph flushed watermark). This is the
/// only transition that makes a definition planner/query-visible. Any other current
/// state rejects without mutating the row.
pub(crate) fn complete_text_backfill(
    graph_id: GraphId,
    text_index_id: u32,
) -> Result<TextIndexDefRecord, RouterError> {
    transition_text_backfill_status(graph_id, text_index_id, |status| match status {
        TextIndexStatus::Backfilling => Some(TextIndexStatus::Ready),
        _ => None,
    })
}

/// Marks a provisioned definition `Dropping` (ADR 0138): the first durable step of
/// `DROP TEXT INDEX`, taken before any remote effect. A definition already `Dropping` is
/// returned unchanged so a repeated drop resumes. A targetless definition has no canister to
/// delete and is refused; its drop removes the row directly.
pub(crate) fn mark_text_index_dropping(
    graph_id: GraphId,
    text_index_id: u32,
) -> Result<TextIndexDefRecord, RouterError> {
    let key = TextIndexKey::new(graph_id, text_index_id);
    let existing = ROUTER_TEXT_INDEXES
        .with_borrow(|map| map.get(&key))
        .ok_or_else(|| RouterError::NotFound(format!("text index {text_index_id}")))?;
    if existing.target.is_none() {
        return Err(RouterError::InvalidState(format!(
            "text index {text_index_id} has no canister to delete"
        )));
    }
    let updated = TextIndexDefRecord {
        status: TextIndexStatus::Dropping,
        ..existing
    };
    ROUTER_TEXT_INDEXES.with_borrow_mut(|map| {
        map.insert(key, updated.clone());
    });
    Ok(updated)
}

/// Applies the single exact status move selected by `step`; `None` means the current
/// state forbids the transition and the row is left untouched (fail closed).
fn transition_text_backfill_status(
    graph_id: GraphId,
    text_index_id: u32,
    step: impl FnOnce(TextIndexStatus) -> Option<TextIndexStatus>,
) -> Result<TextIndexDefRecord, RouterError> {
    let key = TextIndexKey::new(graph_id, text_index_id);
    let existing = ROUTER_TEXT_INDEXES
        .with_borrow(|map| map.get(&key))
        .ok_or_else(|| RouterError::NotFound(format!("text index {text_index_id}")))?;
    let next = step(existing.status).ok_or_else(|| {
        RouterError::InvalidState(format!(
            "text index {text_index_id} status {:?} rejects the backfill transition",
            existing.status
        ))
    })?;
    let updated = TextIndexDefRecord {
        status: next,
        ..existing.clone()
    };
    ROUTER_TEXT_INDEXES.with_borrow_mut(|map| {
        map.insert(key, updated.clone());
    });
    Ok(updated)
}

/// Planner/query projection: ONLY `Ready` definitions with an attached canister are
/// visible to query planning; `Registered` and `Backfilling` rows stay invisible exactly
/// like non-Active property indexes (ADR 0059).
pub(crate) fn planning_visible_text_indexes(graph_id: GraphId) -> Vec<TextIndexDefRecord> {
    list_text_indexes(graph_id)
        .into_iter()
        .filter(|def| def.status == TextIndexStatus::Ready && def.target.is_some())
        .collect()
}

pub(crate) fn get_text_index(graph_id: GraphId, text_index_id: u32) -> Option<TextIndexDefRecord> {
    ROUTER_TEXT_INDEXES.with_borrow(|map| map.get(&TextIndexKey::new(graph_id, text_index_id)))
}

// -- Migration-driven backfill build records (plan 0297 backfill-pull) ----------------------

/// Lifecycle of one migration-driven TEXT backfill build. Mirrors the property lane's
/// Building → Sealing → Converged spine; there is no Active state because readiness is the
/// TEXT catalog row's own [`TextIndexStatus::Ready`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub(crate) enum TextBackfillBuildPhase {
    /// Registered with the text canister; bounded pull steps advance it.
    Building,
    /// Graph scope frozen at the fresh epoch; awaiting both convergence gates.
    Sealing,
    /// Both gates proven; the definition reached `Ready` and the sub-build is terminal.
    Converged,
}

/// Durable per-build identity for one migration-driven TEXT backfill (the text analogue of
/// the property `IndexDefRecord.build` metadata). Created once at migration prepare and
/// dropped when the build converges or its cleanup completes.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub(crate) struct TextBackfillBuildRecord {
    pub migration_id: String,
    pub topology_epoch: TopologyEpoch,
    pub prepared_catalog_epoch: PreparedCatalogEpoch,
    pub physical_index_id: PhysicalIndexId,
    pub home_shard_id: u32,
    pub home_graph_canister: Principal,
    /// One-shot registration guard for the Building phase.
    pub registered: bool,
    pub phase: TextBackfillBuildPhase,
}

/// Versioned stable envelope (ADR 0007). Fresh-state installs only.
#[derive(Clone, Debug, CandidType, Serialize, Deserialize)]
enum TextBackfillBuildStableRecord {
    V1(TextBackfillBuildRecord),
}

impl Storable for TextBackfillBuildRecord {
    const BOUND: StorableBound = StorableBound::Unbounded;

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(
            Encode!(&TextBackfillBuildStableRecord::V1(self.clone()))
                .expect("encode text backfill build"),
        )
    }

    fn into_bytes(self) -> Vec<u8> {
        Encode!(&TextBackfillBuildStableRecord::V1(self)).expect("encode text backfill build")
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        match Decode!(bytes.as_ref(), TextBackfillBuildStableRecord)
            .expect("decode text backfill build")
        {
            TextBackfillBuildStableRecord::V1(v1) => v1,
        }
    }
}

/// The one rule for whether a backfill build may start on `def`: not while `DROP TEXT INDEX`
/// is deleting the canister the build would register with. The migration checks it before its
/// first mutation, and [`prepare_text_backfill_build`] checks it again where it writes.
pub(crate) fn ensure_backfill_admissible(def: &TextIndexDefRecord) -> Result<(), RouterError> {
    if def.status == TextIndexStatus::Dropping {
        return Err(RouterError::Conflict(format!(
            "text index {} is being dropped; finish DROP TEXT INDEX first",
            def.text_index_id
        )));
    }
    Ok(())
}

/// Creates one durable build record after full validation. The caller has already resolved
/// the identity allocations (physical id + prepared epoch) inside the migration co-write;
/// this function rejects a conflicting live record for the same definition fail-closed.
pub(crate) fn prepare_text_backfill_build(
    graph_id: GraphId,
    text_index_id: u32,
    record: TextBackfillBuildRecord,
) -> Result<(), RouterError> {
    let key = TextIndexKey::new(graph_id, text_index_id);
    let def = ROUTER_TEXT_INDEXES
        .with_borrow(|map| map.get(&key))
        .ok_or_else(|| RouterError::NotFound(format!("text index {text_index_id}")))?;
    ensure_backfill_admissible(&def)?;
    if crate::facade::stable::ROUTER_TEXT_BACKFILL_BUILDS.with_borrow(|map| map.contains_key(&key))
    {
        return Err(RouterError::Conflict(format!(
            "text index {text_index_id} already has a pending backfill build"
        )));
    }
    crate::facade::stable::ROUTER_TEXT_BACKFILL_BUILDS.with_borrow_mut(|map| {
        map.insert(key, record);
    });
    Ok(())
}

pub(crate) fn get_text_backfill_build(
    graph_id: GraphId,
    text_index_id: u32,
) -> Option<TextBackfillBuildRecord> {
    crate::facade::stable::ROUTER_TEXT_BACKFILL_BUILDS
        .with_borrow(|map| map.get(&TextIndexKey::new(graph_id, text_index_id)))
}

/// Marks the one-shot text-canister registration complete. Rejecting an already-registered
/// build keeps the Register step exactly-once even across ambiguous retries.
pub(crate) fn mark_text_backfill_registered(
    graph_id: GraphId,
    text_index_id: u32,
) -> Result<(), RouterError> {
    let key = TextIndexKey::new(graph_id, text_index_id);
    let existing = crate::facade::stable::ROUTER_TEXT_BACKFILL_BUILDS
        .with_borrow(|map| map.get(&key))
        .ok_or_else(|| RouterError::NotFound(format!("text backfill build {text_index_id}")))?;
    if existing.registered {
        return Err(RouterError::Conflict(
            "text backfill already registered".into(),
        ));
    }
    let updated = TextBackfillBuildRecord {
        registered: true,
        ..existing.clone()
    };
    crate::facade::stable::ROUTER_TEXT_BACKFILL_BUILDS.with_borrow_mut(|map| {
        map.insert(key, updated);
    });
    Ok(())
}

/// Advances the durable phase after validating the exact state-machine edge.
pub(crate) fn transition_text_backfill_build(
    graph_id: GraphId,
    text_index_id: u32,
    next: TextBackfillBuildPhase,
) -> Result<TextBackfillBuildRecord, RouterError> {
    let key = TextIndexKey::new(graph_id, text_index_id);
    let existing = crate::facade::stable::ROUTER_TEXT_BACKFILL_BUILDS
        .with_borrow(|map| map.get(&key))
        .ok_or_else(|| RouterError::NotFound(format!("text backfill build {text_index_id}")))?;
    let valid = matches!(
        (existing.phase, next),
        (
            TextBackfillBuildPhase::Building,
            TextBackfillBuildPhase::Sealing
        ) | (
            TextBackfillBuildPhase::Sealing,
            TextBackfillBuildPhase::Converged
        )
    );
    if !valid || existing.phase == next {
        return Err(RouterError::InvalidState(format!(
            "text backfill build {text_index_id} phase {:?} rejects {:?}",
            existing.phase, next
        )));
    }
    let updated = TextBackfillBuildRecord {
        phase: next,
        ..existing.clone()
    };
    crate::facade::stable::ROUTER_TEXT_BACKFILL_BUILDS.with_borrow_mut(|map| {
        map.insert(key, updated.clone());
    });
    Ok(updated)
}

/// Drops the build record once it converged or its cleanup completed. The TEXT definition
/// row survives; only the migration-owned build identity is released.
pub(crate) fn drop_text_backfill_build(graph_id: GraphId, text_index_id: u32) {
    crate::facade::stable::ROUTER_TEXT_BACKFILL_BUILDS
        .with_borrow_mut(|map| map.remove(&TextIndexKey::new(graph_id, text_index_id)));
}

/// Resolves the migration-driven build record by logical name, if any.
pub(crate) fn get_text_backfill_build_by_name_id(
    graph_id: GraphId,
    index_name_id: IndexNameId,
) -> Option<(TextIndexDefRecord, TextBackfillBuildRecord)> {
    let def = get_text_index_by_name_id(graph_id, index_name_id)?;
    let build = get_text_backfill_build(graph_id, def.text_index_id)?;
    Some((def, build))
}

/// Resolve one TEXT definition by its graph-scoped logical name. Registration enforces
/// uniqueness at creation, so the bounded graph-local scan returns at most one record.
pub(crate) fn get_text_index_by_name_id(
    graph_id: GraphId,
    index_name_id: IndexNameId,
) -> Option<TextIndexDefRecord> {
    list_text_indexes(graph_id)
        .into_iter()
        .find(|def| def.index_name_id == index_name_id)
}

pub(crate) fn list_text_indexes(graph_id: GraphId) -> Vec<TextIndexDefRecord> {
    ROUTER_TEXT_INDEXES.with_borrow(|map| {
        map.range((
            Bound::Included(graph_lower(graph_id)),
            graph_upper(graph_id),
        ))
        .map(|entry| entry.value())
        .collect()
    })
}

/// Removes one TEXT definition row. The caller owns every precondition: the drop path
/// rejects while a migration-driven backfill build is live, so no build record can be
/// orphaned here. The interned logical name is shared catalog vocabulary and survives,
/// exactly like the property-index lane. Returns the removed record; `None` means the
/// key was already absent.
pub(crate) fn remove_text_index(
    graph_id: GraphId,
    text_index_id: u32,
) -> Option<TextIndexDefRecord> {
    ROUTER_TEXT_INDEXES
        .with_borrow_mut(|map| map.remove(&TextIndexKey::new(graph_id, text_index_id)))
}

/// Map a stored definition to its public wire view (plan 0297).
pub(crate) fn text_index_info(def: &TextIndexDefRecord) -> crate::types::TextIndexInfo {
    crate::types::TextIndexInfo {
        text_index_id: def.text_index_id,
        label_id: def.label_id.raw(),
        property_id: def.property_id.raw(),
        analyzer_id: def.analyzer_id,
        canister: def.target,
        status: match def.status {
            TextIndexStatus::Registered => crate::types::TextIndexStatusView::Registered,
            TextIndexStatus::Backfilling => crate::types::TextIndexStatusView::Backfilling,
            TextIndexStatus::Ready => crate::types::TextIndexStatusView::Ready,
            TextIndexStatus::Dropping => crate::types::TextIndexStatusView::Dropping,
        },
    }
}

fn graph_lower(graph_id: GraphId) -> TextIndexKey {
    TextIndexKey::new(graph_id, 0)
}

/// Exclusive upper bound of one graph's `TextIndexKey` range. `graph_id` is the most-significant
/// key component, so `[(graph_id, 0), (graph_id + 1, 0))` covers exactly that graph. At
/// `GraphId::MAX` there is no `graph_id + 1`; the bound must be `Unbounded`.
fn graph_upper(graph_id: GraphId) -> Bound<TextIndexKey> {
    match graph_id.raw().checked_add(1) {
        Some(next) => Bound::Excluded(TextIndexKey::new(GraphId::from_raw(next), 0)),
        None => Bound::Unbounded,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_index_name_id(graph: GraphId, ordinal: u32) -> IndexNameId {
        super::super::index_name_catalog::intern_index_name(
            graph,
            &format!("test_text_index_{ordinal}"),
        )
        .expect("intern test text index name")
    }

    fn register(
        graph: GraphId,
        id: u32,
        label: u16,
        property: u32,
        target: Option<Principal>,
    ) -> bool {
        register_text_index(
            graph,
            TextIndexDefinition {
                text_index_id: id,
                index_name_id: test_index_name_id(graph, id),
                label_id: VertexLabelId::from_raw(label),
                property_id: PropertyId::from_raw(property),
                analyzer_id: 1,
                kinds: Vec::new(),
                positions: TextPositions::Omitted,
                language: TextLanguage::Unspecified,
                stop_words: TextStopWords::Kept,
                document_limit: Default::default(),
                target,
            },
            false,
        )
        .expect("register text index")
    }

    #[test]
    fn key_and_record_storable_roundtrip() {
        let key = TextIndexKey::new(GraphId::from_raw(7), 42);
        assert_eq!(TextIndexKey::from_bytes(Cow::Owned(key.into_bytes())), key);

        let record = TextIndexDefRecord {
            text_index_id: 9,
            index_name_id: IndexNameId::from_raw(4),
            label_id: VertexLabelId::from_raw(2),
            property_id: PropertyId::from_raw(6),
            analyzer_id: 1,
            kinds: Vec::new(),
            positions: TextPositions::Omitted,
            language: TextLanguage::Unspecified,
            stop_words: TextStopWords::Kept,
            document_limit: Default::default(),
            target: Some(Principal::management_canister()),
            status: TextIndexStatus::Ready,
        };
        assert_eq!(
            TextIndexDefRecord::from_bytes(Cow::Owned(record.clone().into_bytes())),
            record
        );
    }

    #[test]
    fn record_encoder_is_symmetric_across_storable_paths() {
        let record = TextIndexDefRecord {
            text_index_id: 11,
            index_name_id: IndexNameId::from_raw(5),
            label_id: VertexLabelId::from_raw(3),
            property_id: PropertyId::from_raw(7),
            analyzer_id: 2,
            kinds: Vec::new(),
            positions: TextPositions::Omitted,
            language: TextLanguage::Unspecified,
            stop_words: TextStopWords::Kept,
            document_limit: Default::default(),
            target: None,
            status: TextIndexStatus::Registered,
        };
        let via_to_bytes = record.to_bytes().into_owned();
        let via_into_bytes = record.clone().into_bytes();
        assert_eq!(
            via_to_bytes, via_into_bytes,
            "to_bytes and into_bytes must share one encoder"
        );
        assert_eq!(
            TextIndexDefRecord::from_bytes(Cow::Owned(via_to_bytes)),
            record,
            "bytes written through to_bytes must decode with from_bytes"
        );
    }

    #[test]
    fn registration_without_target_is_registered_and_provisioned_starts_backfilling() {
        let graph = GraphId::from_raw(930_001);
        assert!(register(graph, 1, 1, 10, None));
        let def = get_text_index(graph, 1).expect("def");
        assert_eq!(def.status, TextIndexStatus::Registered);
        assert_eq!(def.analyzer_id, 1);

        // A provisioned definition is born Backfilling: invisible until its backfill
        // converges (ADR 0059).
        assert!(register(
            graph,
            2,
            1,
            11,
            Some(Principal::management_canister())
        ));
        let def = get_text_index(graph, 2).expect("def");
        assert_eq!(def.status, TextIndexStatus::Backfilling);
    }

    #[test]
    fn backfill_transitions_are_exact_and_fail_closed_elsewhere() {
        let graph = GraphId::from_raw(930_005);
        register(graph, 1, 1, 10, Some(Principal::management_canister()));
        assert_eq!(
            get_text_index(graph, 1).expect("row").status,
            TextIndexStatus::Backfilling,
            "provisioned rows are born backfilling"
        );

        // Registered rows (no canister) reject completion outright.
        register(graph, 3, 3, 30, None);
        assert!(matches!(
            complete_text_backfill(graph, 3),
            Err(RouterError::InvalidState(_))
        ));

        // Backfilling -> Ready, then terminal.
        let ready = complete_text_backfill(graph, 1).expect("complete");
        assert_eq!(ready.status, TextIndexStatus::Ready);
        assert!(matches!(
            complete_text_backfill(graph, 1),
            Err(RouterError::InvalidState(_))
        ));
        assert_eq!(
            get_text_index(graph, 1).expect("row survives").status,
            TextIndexStatus::Ready
        );

        // Unknown ids fail closed without inventing rows.
        assert!(matches!(
            complete_text_backfill(graph, 99),
            Err(RouterError::NotFound(_))
        ));
    }

    #[test]
    fn dropping_is_entered_once_from_a_provisioned_row_and_blocks_backfill_and_readiness() {
        let graph = GraphId::from_raw(930_017);
        let canister = Principal::from_slice(&[17; 29]);
        register(graph, 1, 1, 10, Some(canister));
        register(graph, 2, 2, 20, None);

        // A targetless row has no canister to delete; its drop removes the row instead.
        assert!(matches!(
            mark_text_index_dropping(graph, 2),
            Err(RouterError::InvalidState(_))
        ));
        assert_eq!(
            get_text_index(graph, 2).expect("row").status,
            TextIndexStatus::Registered
        );
        assert!(matches!(
            mark_text_index_dropping(graph, 9),
            Err(RouterError::NotFound(_))
        ));

        let dropping = mark_text_index_dropping(graph, 1).expect("mark dropping");
        assert_eq!(dropping.status, TextIndexStatus::Dropping);
        assert_eq!(dropping.target, Some(canister));
        assert_eq!(
            mark_text_index_dropping(graph, 1).expect("a repeated drop resumes"),
            dropping
        );

        let build = TextBackfillBuildRecord {
            migration_id: "mig-dropping".into(),
            topology_epoch: TopologyEpoch::from_raw(1),
            prepared_catalog_epoch: PreparedCatalogEpoch::from_raw(1),
            physical_index_id: PhysicalIndexId::new(5).expect("valid physical id"),
            home_shard_id: 0,
            home_graph_canister: Principal::management_canister(),
            registered: false,
            phase: TextBackfillBuildPhase::Building,
        };
        assert!(matches!(
            prepare_text_backfill_build(graph, 1, build),
            Err(RouterError::Conflict(_))
        ));
        assert!(get_text_backfill_build(graph, 1).is_none());
        assert!(matches!(
            complete_text_backfill(graph, 1),
            Err(RouterError::InvalidState(_))
        ));
        assert!(planning_visible_text_indexes(graph).is_empty());
        assert_eq!(
            text_index_info(&get_text_index(graph, 1).expect("row")).status,
            crate::types::TextIndexStatusView::Dropping
        );
    }

    #[test]
    fn planning_projection_exposes_only_ready_definitions() {
        let graph = GraphId::from_raw(930_006);
        assert!(planning_visible_text_indexes(graph).is_empty());

        // Registered without canister: declared but never visible.
        register(graph, 1, 1, 10, None);
        assert!(planning_visible_text_indexes(graph).is_empty());

        // Provisioned rows are born Backfilling: still invisible.
        let ready_id = test_index_name_id(graph, 2);
        assert!(
            register_text_index(
                graph,
                TextIndexDefinition {
                    text_index_id: 2,
                    index_name_id: ready_id,
                    label_id: VertexLabelId::from_raw(1),
                    property_id: PropertyId::from_raw(11),
                    analyzer_id: 1,
                    kinds: Vec::new(),
                    positions: TextPositions::Omitted,
                    language: TextLanguage::Unspecified,
                    stop_words: TextStopWords::Kept,
                    document_limit: Default::default(),
                    target: Some(Principal::management_canister()),
                },
                false
            )
            .expect("provisioned registration")
        );
        assert!(planning_visible_text_indexes(graph).is_empty());
        complete_text_backfill(graph, 2).expect("complete");
        assert_eq!(planning_visible_text_indexes(graph).len(), 1);

        // A second graph's definitions do not leak across the boundary.
        assert!(planning_visible_text_indexes(GraphId::from_raw(930_007)).is_empty());
    }

    #[test]
    fn anonymous_target_rejected_without_inserting() {
        let graph = GraphId::from_raw(930_002);
        let err = register_text_index(
            graph,
            TextIndexDefinition {
                text_index_id: 1,
                index_name_id: test_index_name_id(graph, 1),
                label_id: VertexLabelId::from_raw(1),
                property_id: PropertyId::from_raw(10),
                analyzer_id: 1,
                kinds: Vec::new(),
                positions: TextPositions::Omitted,
                language: TextLanguage::Unspecified,
                stop_words: TextStopWords::Kept,
                document_limit: Default::default(),
                target: Some(Principal::anonymous()),
            },
            false,
        )
        .expect_err("anonymous target must fail closed");
        assert!(matches!(err, RouterError::InvalidArgument(_)));
        assert!(get_text_index(graph, 1).is_none());
    }

    #[test]
    fn analyzer_id_3_korean_registers() {
        // Plan 0341: id 3 (korean) is admitted; the first unregistered id is now 4.
        let graph = GraphId::from_raw(930_009);
        assert!(
            register_text_index(
                graph,
                TextIndexDefinition {
                    text_index_id: 1,
                    index_name_id: test_index_name_id(graph, 101),
                    label_id: VertexLabelId::from_raw(1),
                    property_id: PropertyId::from_raw(10),
                    analyzer_id: 3,
                    kinds: vec![DictKind::Korean],
                    positions: TextPositions::Omitted,
                    language: TextLanguage::Unspecified,
                    stop_words: TextStopWords::Kept,
                    document_limit: Default::default(),
                    target: None,
                },
                false
            )
            .expect("analyzer id 3 must register"),
            "id 3 (korean) must be admitted"
        );
        assert_eq!(
            get_text_index(graph, 1).expect("row").analyzer_id,
            3,
            "pinned id must round-trip"
        );
        let err = register_text_index(
            graph,
            TextIndexDefinition {
                text_index_id: 2,
                index_name_id: test_index_name_id(graph, 102),
                label_id: VertexLabelId::from_raw(1),
                property_id: PropertyId::from_raw(11),
                analyzer_id: 4,
                kinds: Vec::new(),
                positions: TextPositions::Omitted,
                language: TextLanguage::Unspecified,
                stop_words: TextStopWords::Kept,
                document_limit: Default::default(),
                target: None,
            },
            false,
        )
        .expect_err("analyzer id 4 must reject");
        assert!(
            err.to_string().contains("unregistered text analyzer id 4"),
            "unexpected wording: {err}"
        );
    }

    #[test]
    fn duplicate_property_coverage_conflicts_across_ids() {
        let graph = GraphId::from_raw(930_003);
        assert!(register(graph, 1, 1, 10, None));
        let err = register_text_index(
            graph,
            TextIndexDefinition {
                text_index_id: 2,
                index_name_id: test_index_name_id(graph, 2),
                label_id: VertexLabelId::from_raw(1),
                property_id: PropertyId::from_raw(10),
                analyzer_id: 1,
                kinds: Vec::new(),
                positions: TextPositions::Omitted,
                language: TextLanguage::Unspecified,
                stop_words: TextStopWords::Kept,
                document_limit: Default::default(),
                target: None,
            },
            false,
        )
        .expect_err("second index on the same (label, property) must conflict");
        assert!(matches!(err, RouterError::Conflict(_)));
        assert!(get_text_index(graph, 2).is_none());

        // Same property under a different label is a distinct coverage domain.
        assert!(register(graph, 3, 2, 10, None));
    }

    #[test]
    fn duplicate_name_conflicts_unless_if_not_exists() {
        let graph = GraphId::from_raw(930_004);
        let name_id = test_index_name_id(graph, 1);
        assert!(
            register_text_index(
                graph,
                TextIndexDefinition {
                    text_index_id: 1,
                    index_name_id: name_id,
                    label_id: VertexLabelId::from_raw(1),
                    property_id: PropertyId::from_raw(10),
                    analyzer_id: 1,
                    kinds: Vec::new(),
                    positions: TextPositions::Omitted,
                    language: TextLanguage::Unspecified,
                    stop_words: TextStopWords::Kept,
                    document_limit: Default::default(),
                    target: None,
                },
                false
            )
            .expect("first registration succeeds")
        );
        assert!(matches!(
            register_text_index(
                graph,
                TextIndexDefinition {
                    text_index_id: 2,
                    index_name_id: name_id,
                    label_id: VertexLabelId::from_raw(1),
                    property_id: PropertyId::from_raw(11),
                    analyzer_id: 1,
                    kinds: Vec::new(),
                    positions: TextPositions::Omitted,
                    language: TextLanguage::Unspecified,
                    stop_words: TextStopWords::Kept,
                    document_limit: Default::default(),
                    target: None,
                },
                false
            ),
            Err(RouterError::Conflict(_))
        ));
        // IF NOT EXISTS replay reports "not newly created" and preserves the original row.
        assert!(
            !register_text_index(
                graph,
                TextIndexDefinition {
                    text_index_id: 2,
                    index_name_id: name_id,
                    label_id: VertexLabelId::from_raw(1),
                    property_id: PropertyId::from_raw(11),
                    analyzer_id: 1,
                    kinds: Vec::new(),
                    positions: TextPositions::Omitted,
                    language: TextLanguage::Unspecified,
                    stop_words: TextStopWords::Kept,
                    document_limit: Default::default(),
                    target: None,
                },
                true
            )
            .expect("if-not-exists replay"),
            "if-not-exists replay must report not-newly-created"
        );
        assert_eq!(
            get_text_index_by_name_id(graph, name_id)
                .unwrap()
                .text_index_id,
            1
        );
    }

    #[test]
    fn unmapped_index_name_rejected_without_inserting() {
        let graph = GraphId::from_raw(930_005);
        let err = register_text_index(
            graph,
            TextIndexDefinition {
                text_index_id: 1,
                index_name_id: IndexNameId::from_raw(999),
                label_id: VertexLabelId::from_raw(1),
                property_id: PropertyId::from_raw(10),
                analyzer_id: 1,
                kinds: Vec::new(),
                positions: TextPositions::Omitted,
                language: TextLanguage::Unspecified,
                stop_words: TextStopWords::Kept,
                document_limit: Default::default(),
                target: None,
            },
            false,
        )
        .expect_err("unmapped name id must fail closed");
        assert!(matches!(err, RouterError::InvalidArgument(_)));
        assert!(get_text_index(graph, 1).is_none());
    }

    /// Plan 0343: the (analyzer, kinds) strict matrix pins the whole truth table —
    /// the admission mirror of the kernel `dict_required` predicate.
    #[test]
    fn analyzer_kinds_strict_matrix() {
        use DictKind::{Chinese, Japanese, Korean, Thai};
        // (1, _) → false: the bigram pipeline is dictionary-free.
        assert!(validate_analyzer_language(0, TextLanguage::English, TextStopWords::Kept).is_ok());
        assert!(
            validate_analyzer_language(1, TextLanguage::Unspecified, TextStopWords::Kept).is_ok()
        );
        assert!(validate_analyzer_language(1, TextLanguage::English, TextStopWords::Kept).is_err());
        assert!(validate_analyzer_language(2, TextLanguage::German, TextStopWords::Kept).is_err());
        assert!(
            validate_analyzer_language(0, TextLanguage::English, TextStopWords::Dropped).is_ok()
        );
        assert!(
            validate_analyzer_language(0, TextLanguage::Unspecified, TextStopWords::Dropped)
                .is_err()
        );
        assert!(
            validate_analyzer_language(2, TextLanguage::German, TextStopWords::Dropped).is_err()
        );
        assert!(validate_analyzer_kinds(1, &[]).is_ok());
        assert!(validate_analyzer_kinds(1, &[Japanese]).is_err());
        // (2, [Japanese]) → true, everything else false.
        assert!(validate_analyzer_kinds(2, &[Japanese]).is_ok());
        assert!(validate_analyzer_kinds(2, &[]).is_err());
        assert!(validate_analyzer_kinds(2, &[Korean]).is_err());
        assert!(validate_analyzer_kinds(2, &[Japanese, Korean]).is_err());
        // (3, [Korean]) → true, everything else false.
        assert!(validate_analyzer_kinds(3, &[Korean]).is_ok());
        assert!(validate_analyzer_kinds(3, &[]).is_err());
        assert!(validate_analyzer_kinds(3, &[Japanese]).is_err());
        assert!(validate_analyzer_kinds(3, &[Japanese, Korean]).is_err());
        // (0, _) → any subset incl. empty (dict-less koine).
        assert!(validate_analyzer_kinds(0, &[]).is_ok());
        assert!(validate_analyzer_kinds(0, &[Japanese]).is_ok());
        assert!(validate_analyzer_kinds(0, &[Korean]).is_ok());
        assert!(validate_analyzer_kinds(0, &[Japanese, Korean]).is_ok());
        assert!(validate_analyzer_kinds(0, &[Thai]).is_ok());
        // Thai has no dedicated pipeline: only the composite takes it.
        assert!(validate_analyzer_kinds(1, &[Thai]).is_err());
        assert!(validate_analyzer_kinds(2, &[Thai]).is_err());
        assert!(validate_analyzer_kinds(3, &[Thai]).is_err());
        // Chinese likewise.
        assert!(validate_analyzer_kinds(0, &[Chinese]).is_ok());
        assert!(validate_analyzer_kinds(2, &[Chinese]).is_err());
        // Unregistered ids never validate.
        assert!(validate_analyzer_kinds(4, &[]).is_err());
    }

    #[test]
    fn allocation_is_monotonic_and_skips_used_ids() {
        let occupied = ROUTER_NEXT_TEXT_INDEX_ID.with_borrow(|cell| *cell.get());
        let graph = GraphId::from_raw(u32::MAX - 1);
        register_text_index(
            graph,
            TextIndexDefinition {
                text_index_id: occupied,
                index_name_id: test_index_name_id(graph, occupied),
                label_id: VertexLabelId::from_raw(1),
                property_id: PropertyId::from_raw(10),
                analyzer_id: 1,
                kinds: Vec::new(),
                positions: TextPositions::Omitted,
                language: TextLanguage::Unspecified,
                stop_words: TextStopWords::Kept,
                document_limit: Default::default(),
                target: None,
            },
            false,
        )
        .expect("legacy registration at allocator cursor");

        let allocated = allocate_text_index_id().expect("allocate after used id");
        assert_ne!(allocated, occupied);
        assert!(allocated > occupied);
    }

    #[test]
    fn list_is_graph_scoped() {
        let graph = GraphId::from_raw(930_006);
        let other = GraphId::from_raw(930_007);
        assert!(register(graph, 1, 1, 10, None));
        assert!(register(graph, 2, 1, 11, None));
        assert!(register(other, 3, 1, 12, None));

        let listed = list_text_indexes(graph);
        assert_eq!(listed.len(), 2);
        assert_eq!(list_text_indexes(other).len(), 1);
    }

    #[test]
    fn regions_reopen_from_stable_memory_roundtrip() {
        let graph = GraphId::from_raw(930_008);
        assert!(register(
            graph,
            5,
            3,
            30,
            Some(Principal::management_canister())
        ));
        let before = get_text_index(graph, 5).expect("def before reopen");
        let cursor_before = ROUTER_NEXT_TEXT_INDEX_ID.with_borrow(|cell| *cell.get());

        super::super::reopen_text_index_regions_for_test();

        let reopened = get_text_index(graph, 5).expect("def survives reopen");
        assert_eq!(reopened, before, "reopen must preserve the full record");
        assert_eq!(
            ROUTER_NEXT_TEXT_INDEX_ID.with_borrow(|cell| *cell.get()),
            cursor_before,
            "allocator cursor survives reopen"
        );
    }
}
