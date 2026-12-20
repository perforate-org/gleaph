//! Stable-memory-backed graph fragments (catalogs, property stores, id allocator, init).
//!
//! Module visibility is `pub(in crate::facade)` (see `facade.rs`): only code under `facade`
//! (notably [`super::store`]) may reference this module directly. Stable-backed
//! error types are re-exported at the `facade` root for public `GraphStore` signatures.
//!
//! # Wire-ordering conventions
//!
//! Facade stable regions follow one of three ordering conventions. New facade
//! stores must pick BE-for-order or explicit-`Ord` (or a fixed LE layout for
//! opaque payloads) and state the choice at the key type:
//!
//! - **BE composite map keys** — byte order must equal numeric/prefix order:
//!   `VertexPropertyKey` (8 B) and `EdgePropertyKey` (14 B) in regions 33/34
//!   (prefix-range scans per owner), and `IndexPendingFloorKey` (17 B) in
//!   region 52 (mutation-major barrier); plus library-provided integer keys in
//!   regions 32/38/39/41/46.
//! - **LE payload integers inside manual codecs** — a fixed layout, not map
//!   order, governs: label-stats delta events (region 38) and mutation journal
//!   records (region 39).
//! - **Struct-`Ord`-governed LE keys** — byte order is deliberately not the
//!   ordering source; ordering comes from derived `Ord`, documented at each
//!   type: `EffectKey` (12 B, region 42) and `PhysicalIndexId` (8 B,
//!   region 51).

use std::cell::RefCell;

pub(crate) mod layout;
pub(crate) mod memory;

pub(crate) mod canonical_export;
pub(crate) mod default_fills;
pub(crate) mod derived_index_outbox;
pub(crate) mod edge_properties;
pub(crate) mod index_pending_floor;
pub(crate) mod label_stats_delta;
pub(crate) mod local_unique;
pub(crate) mod metadata;
pub(crate) mod per_vertex_edges;
pub(crate) mod property_arena;
pub(crate) mod property_buckets;
pub(crate) mod property_catalog;
pub(crate) mod remote_copies;
pub(crate) mod repair_journal;
pub(crate) mod unique_effect_outbox;
pub(crate) mod vertex_columns;

/// The next sequence of a stable FIFO keyed by a monotonic `u64` sequence: one past the last
/// key, or `0` when the map is empty; `None` once the last key is `u64::MAX`.
///
/// Reads only the last key. `StableBTreeMap::last_key_value` would also decode the last row's
/// value, which for a Candid-encoded row costs more than the rest of an append.
pub(crate) fn next_fifo_sequence<
    V: ic_stable_structures::Storable,
    M: ic_stable_structures::Memory,
>(
    map: &ic_stable_structures::StableBTreeMap<u64, V, M>,
) -> Option<u64> {
    map.keys()
        .next_back()
        .map_or(Some(0), |last| last.checked_add(1))
}
pub(crate) mod vertex_labels;
pub(crate) mod vertex_properties;

// Isolated comparison uses the private storage codecs, without production dispatch or globals.
#[cfg(all(test, not(target_arch = "wasm32")))]
mod property_store_probe;

pub(crate) use memory::GRAPH_DEFAULT_EDGE_LABEL;

thread_local! {

    pub(crate) static VERTEX_PROPERTIES: RefCell<memory::StableVertexPropertyStore> = RefCell::new(
        memory::init_vertex_property_store()
    );

    pub(crate) static EDGE_PROPERTIES: RefCell<memory::StableEdgePropertyStore> = RefCell::new(
        memory::init_edge_property_store()
    );

    pub(crate) static METADATA: RefCell<memory::StableMetadata> = RefCell::new(
        memory::init_metadata()
    );

    pub(crate) static LABEL_STATS_DELTA_SEQ: RefCell<memory::StableLabelStatsDeltaSeq> =
        RefCell::new(memory::init_label_stats_delta_seq());

    pub(crate) static LABEL_STATS_DELTA_LOG: RefCell<memory::StableLabelStatsDeltaLog> =
        RefCell::new(memory::init_label_stats_delta_log());

    pub(crate) static GRAPH_MUTATION_JOURNAL: RefCell<memory::StableGraphMutationJournal> =
        RefCell::new(memory::init_graph_mutation_journal());

    /// The Router's retired watermark (`RETIRED_WATERMARK`): mutation ids below it are settled for
    /// good, so the journal drops them and refuses requests for them.
    pub(crate) static GRAPH_RETIRED_WATERMARK: RefCell<memory::StableLabelStatsDeltaSeq> =
        RefCell::new(memory::init_retired_watermark());

    pub(crate) static INDEX_REPAIR_JOURNAL: RefCell<memory::StableRepairJournal> =
        RefCell::new(memory::init_index_repair_journal());

    pub(crate) static UNIQUE_EFFECT_OUTBOX: RefCell<memory::StableUniqueEffectOutbox> =
        RefCell::new(memory::init_unique_effect_outbox());

    /// The remote-edge copies this shard owes others and has received (ADR 0161).
    pub(crate) static REMOTE_COPIES: RefCell<memory::StableRemoteCopies> =
        RefCell::new(memory::init_remote_copies());

    pub(crate) static GRAPH_LOCAL_UNIQUE_VALUES: RefCell<memory::StableGraphLocalUniqueTable> =
        RefCell::new(memory::init_graph_local_unique_table());

    pub(crate) static DERIVED_INDEX_OUTBOX: RefCell<memory::StableDerivedIndexOutbox> =
        RefCell::new(memory::init_derived_index_outbox());

    pub(crate) static CANONICAL_EXPORT_SCOPES: RefCell<memory::StableCanonicalExportScopes> =
        RefCell::new(memory::init_canonical_export_scopes());

    pub(crate) static INDEX_PENDING_FLOOR: RefCell<memory::StableIndexPendingFloor> =
        RefCell::new(memory::init_index_pending_floor());

    /// Default fills on this shard (ADR 0149).
    pub(crate) static DEFAULT_FILLS: RefCell<memory::StableDefaultFills> =
        RefCell::new(memory::init_default_fills());

    /// Each vertex's outgoing edges of a label, ordered by an edge property (ADR 0173).
    pub(crate) static PER_VERTEX_EDGE_POSTINGS: RefCell<
        per_vertex_edges::PerVertexEdgePostings<memory::Memory>,
    > = RefCell::new(per_vertex_edges::PerVertexEdgePostings::init(
        memory::per_vertex_edge_postings_memory(),
    ));

    /// How far each per-vertex edge index has posted this shard's edges (ADR 0173).
    pub(crate) static PER_VERTEX_EDGE_BUILDS: RefCell<
        per_vertex_edges::PerVertexBuilds<memory::Memory>,
    > = RefCell::new(per_vertex_edges::PerVertexBuilds::init(
        memory::per_vertex_edge_builds_memory(),
    ));

    /// The properties kept in vertex columns.
    pub(crate) static VERTEX_COLUMNS: RefCell<memory::StableVertexColumns> =
        RefCell::new(memory::init_vertex_columns());
}

/// Forces the stable graph to initialize now. Called from `post_upgrade` so a
/// layout/version skew (LARA magic/version/stride mismatch) traps at the upgrade
/// boundary with an actionable message, instead of lazily on the first query.
pub(crate) fn ensure_graph_initialized() {
    crate::facade::topology::initialize();
    // Every vertex property read asks the column catalog; load it here rather than in the first.
    VERTEX_COLUMNS.with_borrow(|_| ());
}

/// Writes what the stable graph keeps on the heap back to stable memory. Called from
/// `pre_upgrade`, so that the store opened after the upgrade need not recount its edges.
pub(crate) fn persist_graph_before_upgrade() {
    crate::facade::topology::flush();
}

#[cfg(test)]
mod next_fifo_sequence_tests {
    use super::next_fifo_sequence;
    use ic_stable_structures::{StableBTreeMap, VectorMemory};

    #[test]
    fn next_sequence_follows_the_last_key_and_reports_exhaustion() {
        let mut map: StableBTreeMap<u64, u64, _> = StableBTreeMap::init(VectorMemory::default());
        assert_eq!(
            next_fifo_sequence(&map),
            Some(0),
            "an empty FIFO starts at 0"
        );
        map.insert(3, 30);
        map.insert(7, 70);
        assert_eq!(
            next_fifo_sequence(&map),
            Some(8),
            "one past the last key, not the length"
        );
        map.remove(&7);
        assert_eq!(next_fifo_sequence(&map), Some(4));
        map.insert(u64::MAX, 0);
        assert_eq!(next_fifo_sequence(&map), None);
    }
}
