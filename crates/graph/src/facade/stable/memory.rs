//! Graph canister stable-memory layout — see `facade/stable/layout.rs` and the typed registry
//! `gleaph_graph_kernel::stable_layout` (ADR 0007).

use super::canonical_export::CanonicalExportScopeStore;
use super::edge_properties::EdgePropertyStore;
use super::metadata::{GraphMetadata, StableGraphMetadata};
use super::vertex_properties::VertexPropertyStore;
use gleaph_graph_kernel::entry::TaggedEdgeLabelId;
use ic_stable_memory_backend::{DefaultMemoryImpl, default_memory_impl};
use ic_stable_structures::memory_manager::MemoryId;
#[cfg(feature = "canbench_standard_manager")]
use ic_stable_structures::memory_manager::{MemoryManager, VirtualMemory};
use ic_stable_structures::{Memory as StableMemory, StableCell};
#[cfg(not(feature = "canbench_standard_manager"))]
use ic_stable_variable_memory_manager::{MemoryManager, VirtualMemory};
use std::cell::RefCell;

// --- Graph facade core (6 memories) ---
const VERTEX_PROPERTIES: MemoryId = MemoryId::new(0);
const EDGE_PROPERTIES: MemoryId = MemoryId::new(1);
const GRAPH_METADATA: MemoryId = MemoryId::new(2);
const LABEL_STATS_DELTA_SEQ: MemoryId = MemoryId::new(3);
const LABEL_STATS_DELTA_LOG: MemoryId = MemoryId::new(4);
const GRAPH_MUTATION_JOURNAL: MemoryId = MemoryId::new(5);

// --- Federated index repair journal (ADR 0023) (1 memory) ---
const INDEX_REPAIR_JOURNAL: MemoryId = MemoryId::new(6);

// --- Cross-shard uniqueness: pinned unique-effect outbox (ADR 0030) (1 memory) ---
const UNIQUE_EFFECT_OUTBOX: MemoryId = MemoryId::new(7);

// --- ShardLocalGlobal fast path: graph-shard-local unique value table (ADR 0030) (1 memory) ---
const GRAPH_LOCAL_UNIQUE_VALUES: MemoryId = MemoryId::new(8);

// --- Durable derived-index outbox (0088) (1 memory) ---
const DERIVED_INDEX_OUTBOX: MemoryId = MemoryId::new(9);

// --- ADR 0059 canonical export scopes (1 memory) ---
const CANONICAL_EXPORT_SCOPES: MemoryId = MemoryId::new(10);

// --- Exact ordinary derived-index pending floor (1 memory) ---
const INDEX_PENDING_FLOOR: MemoryId = MemoryId::new(11);

// --- Topology store: lara-graph's one memory (ADR 0160) ---
const TOPOLOGY: MemoryId = MemoryId::new(12);

// --- Topology maintenance work list (ADR 0160) (1 memory) ---
const TOPOLOGY_WORK_LIST: MemoryId = MemoryId::new(13);

// --- Property bucket bodies: the slots `VERTEX_PROPERTIES` / `EDGE_PROPERTIES` point into (2) ---
const VERTEX_PROPERTY_BODIES: MemoryId = MemoryId::new(14);
const EDGE_PROPERTY_BODIES: MemoryId = MemoryId::new(15);

// --- Router retirement watermark (1 memory) ---
/// The Router's retired watermark: every mutation id below it is settled for good, so the
/// journal (`GRAPH_MUTATION_JOURNAL`) holds none of them and refuses any request for them.
const RETIRED_WATERMARK: MemoryId = MemoryId::new(16);

// --- Default fills (ADR 0149) (1 memory) ---
/// Each property whose declared default is being written into the vertices that existed when it
/// was added, and the vertices a write touched meanwhile.
const DEFAULT_FILLS: MemoryId = MemoryId::new(17);

// --- Vertex columns (2 memories) ---
/// The properties kept in the topology store's node columns, and their scalars.
const VERTEX_COLUMNS: MemoryId = MemoryId::new(18);
/// The vertices whose value of a property with a column stays in the rows.
const VERTEX_COLUMN_STRAYS: MemoryId = MemoryId::new(19);

// --- Proxies (ADR 0161) (3 memories: 20, 21, 25) ---
/// Remote vertex to the proxy node that stands for it on this shard.
const PROXY_NODES: MemoryId = MemoryId::new(20);
/// Proxy node to the remote vertex it stands for.
const PROXY_TARGETS: MemoryId = MemoryId::new(21);

// --- Remote-edge copies (ADR 0161) (3 memories) ---
/// The mirror copies this shard's home copies leave for other shards, until the Router acks them.
const REMOTE_COPIES_PINNED: MemoryId = MemoryId::new(22);
/// The next remote copy number.
const REMOTE_COPIES_NEXT: MemoryId = MemoryId::new(23);
/// The copies other shards sent that this shard wrote.
const REMOTE_COPIES_APPLIED: MemoryId = MemoryId::new(24);
/// The vertices of other shards that are gone (`DETACH DELETE`), so no late copy names them.
const GONE_REMOTE_VERTICES: MemoryId = MemoryId::new(25);

// --- Per-vertex edge index (ADR 0173) (1 memory) ---
/// Each vertex's outgoing edges of a label, ordered by an edge property.
const PER_VERTEX_EDGE_POSTINGS: MemoryId = MemoryId::new(26);
/// How far each per-vertex edge index has posted the edges it was created over.
const PER_VERTEX_EDGE_BUILDS: MemoryId = MemoryId::new(27);

pub(crate) const GRAPH_DEFAULT_EDGE_LABEL: TaggedEdgeLabelId =
    TaggedEdgeLabelId::UNLABELED_DIRECTED;
/// First extent, in pages, of every graph region. A page each: the variable manager doubles a
/// region's extents every eight, so a region that grows large takes few extents and keeps its
/// slack under a fifth of what it holds, while one holding a few cells takes a page.
#[cfg(all(
    any(feature = "canbench_uniform_4", feature = "canbench_standard_manager"),
    not(any(
        feature = "canbench_uniform_8",
        feature = "canbench_uniform_16",
        feature = "canbench_uniform_32",
    )),
))]
const GRAPH_MEMORY_MANAGER_DEFAULT_BUCKET_SIZE_PAGES: u16 = 4;
#[cfg(all(
    feature = "canbench_uniform_8",
    not(any(feature = "canbench_uniform_16", feature = "canbench_uniform_32")),
))]
const GRAPH_MEMORY_MANAGER_DEFAULT_BUCKET_SIZE_PAGES: u16 = 8;
#[cfg(all(feature = "canbench_uniform_16", not(feature = "canbench_uniform_32")))]
const GRAPH_MEMORY_MANAGER_DEFAULT_BUCKET_SIZE_PAGES: u16 = 16;
#[cfg(feature = "canbench_uniform_32")]
const GRAPH_MEMORY_MANAGER_DEFAULT_BUCKET_SIZE_PAGES: u16 = 32;
#[cfg(not(any(
    feature = "canbench_uniform_4",
    feature = "canbench_uniform_8",
    feature = "canbench_uniform_16",
    feature = "canbench_uniform_32",
    feature = "canbench_standard_manager",
)))]
const GRAPH_MEMORY_MANAGER_DEFAULT_BUCKET_SIZE_PAGES: u16 = 1;

pub(crate) type Memory = VirtualMemory<DefaultMemoryImpl>;

pub(crate) type StableVertexPropertyStore = VertexPropertyStore<Memory>;
pub(crate) type StableEdgePropertyStore = EdgePropertyStore<Memory>;
pub(crate) type StableMetadata = StableGraphMetadata<Memory>;
pub(crate) type StableLabelStatsDeltaSeq = StableCell<u64, Memory>;
pub(crate) type StableLabelStatsDeltaLog = super::label_stats_delta::LabelStatsDeltaLog<Memory>;
pub(crate) type StableGraphMutationJournal = super::label_stats_delta::GraphMutationJournal<Memory>;
/// Durable failed-flush index postings awaiting re-application (ADR 0023).
pub(crate) type StableRepairJournal = super::repair_journal::RepairJournal<Memory>;
/// Pinned unique-effect receipts awaiting Router ack (ADR 0030).
pub(crate) type StableUniqueEffectOutbox = super::unique_effect_outbox::UniqueEffectOutbox<Memory>;
/// Graph-shard-local unique values for `ShardLocalGlobal` constraints (ADR 0030).
pub(crate) type StableGraphLocalUniqueTable = super::local_unique::GraphLocalUniqueTable<Memory>;
/// Durable derived-index operations awaiting their first delivery attempt (0088).
pub(crate) type StableDerivedIndexOutbox = super::derived_index_outbox::DerivedIndexOutbox<Memory>;
/// Frozen Graph-owned canonical export scope per physical posting namespace (ADR 0059).
pub(crate) type StableCanonicalExportScopes = CanonicalExportScopeStore<Memory>;
/// Exact owner-tagged floor for ordinary work in `MemoryIds` 41 and 46.
pub(crate) type StableIndexPendingFloor = super::index_pending_floor::IndexPendingFloor<Memory>;
/// Default fills and the vertices written during them (ADR 0149).
pub(crate) type StableDefaultFills = super::default_fills::DefaultFills<Memory>;
/// The remote-edge copies owed and received (ADR 0161).
pub(crate) type StableRemoteCopies = super::remote_copies::RemoteCopies<Memory>;
/// The properties kept in vertex columns.
pub(crate) type StableVertexColumns = super::vertex_columns::VertexColumns<Memory>;

#[cfg(feature = "canbench_standard_manager")]
fn init_memory_manager() -> MemoryManager<DefaultMemoryImpl> {
    MemoryManager::init_with_bucket_size(
        default_memory_impl(),
        GRAPH_MEMORY_MANAGER_DEFAULT_BUCKET_SIZE_PAGES,
    )
}

#[cfg(not(feature = "canbench_standard_manager"))]
fn init_memory_manager() -> MemoryManager<DefaultMemoryImpl> {
    MemoryManager::init_with_default_first_extent(
        default_memory_impl(),
        GRAPH_MEMORY_MANAGER_DEFAULT_BUCKET_SIZE_PAGES,
    )
}

thread_local! {
    static MEMORY_MANAGER: RefCell<MemoryManager<DefaultMemoryImpl>> =
        RefCell::new(init_memory_manager());
}

/// The topology store's memory.
pub(crate) fn topology_memory() -> Memory {
    MEMORY_MANAGER.with(|m| m.borrow().get(TOPOLOGY))
}

/// The memory of the map from remote vertices to their proxies.
pub(crate) fn proxy_nodes_memory() -> Memory {
    MEMORY_MANAGER.with(|m| m.borrow().get(PROXY_NODES))
}

/// The memory of the map from proxies to the remote vertices they stand for.
pub(crate) fn proxy_targets_memory() -> Memory {
    MEMORY_MANAGER.with(|m| m.borrow().get(PROXY_TARGETS))
}

/// The memory of the set of vertices of other shards that are gone.
pub(crate) fn gone_remote_vertices_memory() -> Memory {
    MEMORY_MANAGER.with(|m| m.borrow().get(GONE_REMOTE_VERTICES))
}

/// The memory of the per-vertex edge postings (ADR 0173).
pub(crate) fn per_vertex_edge_postings_memory() -> Memory {
    MEMORY_MANAGER.with(|m| m.borrow().get(PER_VERTEX_EDGE_POSTINGS))
}

/// The memory of the per-vertex edge index builds (ADR 0173).
pub(crate) fn per_vertex_edge_builds_memory() -> Memory {
    MEMORY_MANAGER.with(|m| m.borrow().get(PER_VERTEX_EDGE_BUILDS))
}

/// The topology store's maintenance work list memory.
pub(crate) fn work_list_memory() -> Memory {
    MEMORY_MANAGER.with(|m| m.borrow().get(TOPOLOGY_WORK_LIST))
}

/// Reports the logical size of every graph-owned virtual stable-memory region and the pages its
/// extents take, `bucket_pages` being the region's first extent.
///
/// `VirtualMemory::size()` excludes the pages past a region's end in its last extent. The
/// canister's total physical stable-memory usage remains observable through the
/// management API / `icp canister status`.
pub(crate) fn stable_memory_stats() -> gleaph_graph_kernel::stable_memory::StableMemoryStats {
    const WASM_PAGE_SIZE: u64 = 65_536;
    const REGIONS: &[(&str, u8, MemoryId)] = &[
        ("vertex_properties", 0, VERTEX_PROPERTIES),
        ("edge_properties", 1, EDGE_PROPERTIES),
        ("graph_metadata", 2, GRAPH_METADATA),
        ("label_stats_delta_seq", 3, LABEL_STATS_DELTA_SEQ),
        ("label_stats_delta_log", 4, LABEL_STATS_DELTA_LOG),
        ("graph_mutation_journal", 5, GRAPH_MUTATION_JOURNAL),
        ("index_repair_journal", 6, INDEX_REPAIR_JOURNAL),
        ("unique_effect_outbox", 7, UNIQUE_EFFECT_OUTBOX),
        ("graph_local_unique_values", 8, GRAPH_LOCAL_UNIQUE_VALUES),
        ("derived_index_outbox", 9, DERIVED_INDEX_OUTBOX),
        ("canonical_export_scopes", 10, CANONICAL_EXPORT_SCOPES),
        ("index_pending_floor", 11, INDEX_PENDING_FLOOR),
        ("topology", 12, TOPOLOGY),
        ("topology_work_list", 13, TOPOLOGY_WORK_LIST),
        ("vertex_property_bodies", 14, VERTEX_PROPERTY_BODIES),
        ("edge_property_bodies", 15, EDGE_PROPERTY_BODIES),
        ("retired_watermark", 16, RETIRED_WATERMARK),
        ("default_fills", 17, DEFAULT_FILLS),
        ("vertex_columns", 18, VERTEX_COLUMNS),
        ("vertex_column_strays", 19, VERTEX_COLUMN_STRAYS),
        ("proxy_nodes", 20, PROXY_NODES),
        ("proxy_targets", 21, PROXY_TARGETS),
        ("remote_copies_pinned", 22, REMOTE_COPIES_PINNED),
        ("remote_copies_next", 23, REMOTE_COPIES_NEXT),
        ("remote_copies_applied", 24, REMOTE_COPIES_APPLIED),
        ("gone_remote_vertices", 25, GONE_REMOTE_VERTICES),
        ("per_vertex_edge_postings", 26, PER_VERTEX_EDGE_POSTINGS),
        ("per_vertex_edge_builds", 27, PER_VERTEX_EDGE_BUILDS),
    ];

    let regions: Vec<_> = REGIONS
        .iter()
        .map(|(name, memory_id, id)| {
            let logical_pages = MEMORY_MANAGER.with(|manager| manager.borrow().get(*id).size());
            let bucket_pages = GRAPH_MEMORY_MANAGER_DEFAULT_BUCKET_SIZE_PAGES;
            let allocated_pages =
                ic_stable_variable_memory_manager::allocated_pages(bucket_pages, logical_pages);
            gleaph_graph_kernel::stable_memory::StableMemoryRegionStats {
                name: (*name).to_string(),
                memory_id: *memory_id,
                bucket_pages,
                logical_pages,
                logical_bytes: logical_pages.saturating_mul(WASM_PAGE_SIZE),
                allocated_pages,
                slack_pages: allocated_pages.saturating_sub(logical_pages),
            }
        })
        .collect();
    let logical_total_pages = regions
        .iter()
        .map(|region| region.logical_pages)
        .fold(0, u64::saturating_add);
    let allocated_region_pages = regions
        .iter()
        .map(|region| region.allocated_pages)
        .fold(0, u64::saturating_add);
    let estimated_allocated_pages = 2u64.saturating_add(allocated_region_pages);
    gleaph_graph_kernel::stable_memory::StableMemoryStats {
        bucket_pages: GRAPH_MEMORY_MANAGER_DEFAULT_BUCKET_SIZE_PAGES,
        logical_total_pages,
        logical_total_bytes: logical_total_pages.saturating_mul(WASM_PAGE_SIZE),
        estimated_allocated_pages,
        estimated_allocated_bytes: estimated_allocated_pages.saturating_mul(WASM_PAGE_SIZE),
        regions,
    }
}

pub(crate) fn init_vertex_property_store() -> StableVertexPropertyStore {
    MEMORY_MANAGER.with(|m| {
        let m = m.borrow();
        VertexPropertyStore::init(m.get(VERTEX_PROPERTIES), m.get(VERTEX_PROPERTY_BODIES))
    })
}

pub(crate) fn init_edge_property_store() -> StableEdgePropertyStore {
    MEMORY_MANAGER.with(|m| {
        let m = m.borrow();
        EdgePropertyStore::init(m.get(EDGE_PROPERTIES), m.get(EDGE_PROPERTY_BODIES))
    })
}

pub(crate) fn init_metadata() -> StableMetadata {
    StableGraphMetadata::init(
        MEMORY_MANAGER.with(|m| m.borrow().get(GRAPH_METADATA)),
        GraphMetadata::default(),
    )
}

pub(crate) fn init_retired_watermark() -> StableLabelStatsDeltaSeq {
    StableCell::init(
        MEMORY_MANAGER.with(|m| m.borrow().get(RETIRED_WATERMARK)),
        0u64,
    )
}

pub(crate) fn init_label_stats_delta_seq() -> StableLabelStatsDeltaSeq {
    StableCell::init(
        MEMORY_MANAGER.with(|m| m.borrow().get(LABEL_STATS_DELTA_SEQ)),
        0u64,
    )
}

pub(crate) fn init_label_stats_delta_log() -> StableLabelStatsDeltaLog {
    super::label_stats_delta::LabelStatsDeltaLog::init(
        MEMORY_MANAGER.with(|m| m.borrow().get(LABEL_STATS_DELTA_LOG)),
    )
}

pub(crate) fn init_graph_mutation_journal() -> StableGraphMutationJournal {
    super::label_stats_delta::GraphMutationJournal::init(
        MEMORY_MANAGER.with(|m| m.borrow().get(GRAPH_MUTATION_JOURNAL)),
    )
}

pub(crate) fn init_index_repair_journal() -> StableRepairJournal {
    super::repair_journal::RepairJournal::init(
        MEMORY_MANAGER.with(|m| m.borrow().get(INDEX_REPAIR_JOURNAL)),
    )
}

pub(crate) fn init_unique_effect_outbox() -> StableUniqueEffectOutbox {
    super::unique_effect_outbox::UniqueEffectOutbox::init(
        MEMORY_MANAGER.with(|m| m.borrow().get(UNIQUE_EFFECT_OUTBOX)),
    )
}

pub(crate) fn init_graph_local_unique_table() -> StableGraphLocalUniqueTable {
    super::local_unique::GraphLocalUniqueTable::init(
        MEMORY_MANAGER.with(|m| m.borrow().get(GRAPH_LOCAL_UNIQUE_VALUES)),
    )
}

pub(crate) fn init_derived_index_outbox() -> StableDerivedIndexOutbox {
    super::derived_index_outbox::DerivedIndexOutbox::init(
        MEMORY_MANAGER.with(|m| m.borrow().get(DERIVED_INDEX_OUTBOX)),
    )
}

pub(crate) fn init_canonical_export_scopes() -> StableCanonicalExportScopes {
    CanonicalExportScopeStore::init(
        MEMORY_MANAGER.with(|m| m.borrow().get(CANONICAL_EXPORT_SCOPES)),
    )
}

pub(crate) fn init_default_fills() -> StableDefaultFills {
    super::default_fills::DefaultFills::init(MEMORY_MANAGER.with(|m| m.borrow().get(DEFAULT_FILLS)))
}

pub(crate) fn init_vertex_columns() -> StableVertexColumns {
    super::vertex_columns::VertexColumns::init(
        MEMORY_MANAGER.with(|m| m.borrow().get(VERTEX_COLUMNS)),
        MEMORY_MANAGER.with(|m| m.borrow().get(VERTEX_COLUMN_STRAYS)),
    )
}

pub(crate) fn init_remote_copies() -> StableRemoteCopies {
    super::remote_copies::RemoteCopies::init(
        MEMORY_MANAGER.with(|m| m.borrow().get(REMOTE_COPIES_PINNED)),
        MEMORY_MANAGER.with(|m| m.borrow().get(REMOTE_COPIES_NEXT)),
        MEMORY_MANAGER.with(|m| m.borrow().get(REMOTE_COPIES_APPLIED)),
    )
}

pub(crate) fn init_index_pending_floor() -> StableIndexPendingFloor {
    super::index_pending_floor::IndexPendingFloor::init(
        MEMORY_MANAGER.with(|m| m.borrow().get(INDEX_PENDING_FLOOR)),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        MEMORY_MANAGER, init_canonical_export_scopes, init_derived_index_outbox,
        init_index_pending_floor, init_index_repair_journal, init_memory_manager,
        stable_memory_stats,
    };
    use crate::facade::stable::layout::GRAPH_STABLE_LAYOUT;
    use crate::facade::stable::repair_journal;
    use gleaph_graph_kernel::canonical_export::{
        CanonicalExportPhase, CanonicalExportRecord, CanonicalExportScope, CanonicalExportTarget,
        CanonicalRecordSource,
    };
    use gleaph_graph_kernel::entry::{GraphId, IndexNameId, PropertyId};
    use gleaph_graph_kernel::index::PhysicalIndexId;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    fn sentinel_op(label_id: u32, vertex_id: u32) -> repair_journal::RepairPostingOp {
        repair_journal::RepairPostingOp::Label {
            remove: false,
            label_id,
            vertex_id,
        }
    }

    #[test]
    fn current_layout_regions_remain_separate_across_reopen() {
        let previous_manager =
            MEMORY_MANAGER.with(|manager| manager.replace(init_memory_manager()));
        let result = catch_unwind(AssertUnwindSafe(|| {
            let (repair_sequence, outbox_sequence, floor_key) = {
                let mut repair = init_index_repair_journal();
                let mut outbox = init_derived_index_outbox();
                let mut floor = init_index_pending_floor();

                let repair_rows = repair
                    .prepare_append_all(6_006, [sentinel_op(6, 1)])
                    .expect("prepare repair sentinel");
                let repair_sequence = repair_rows[0].0;
                repair.append_prepared(repair_rows);

                let outbox_rows = outbox
                    .prepare_append_all(9_009, [sentinel_op(9, 2)])
                    .expect("prepare outbox sentinel");
                let outbox_sequence = outbox_rows[0].0;
                outbox.append_prepared(outbox_rows);

                let floor_key = super::super::index_pending_floor::IndexPendingFloorKey::new(
                    11_011,
                    super::super::index_pending_floor::IndexPendingFloorOwner::DerivedIndexOutbox,
                    52,
                )
                .expect("prepare floor sentinel");
                floor.insert(floor_key);

                assert_eq!(
                    repair.get(repair_sequence).map(|row| row.mutation_id),
                    Some(6_006)
                );
                assert_eq!(
                    outbox.get(outbox_sequence).map(|row| row.mutation_id),
                    Some(9_009)
                );
                assert_eq!(floor.min_mutation_id(), Some(11_011));

                (repair_sequence, outbox_sequence, floor_key)
            };

            let repair = init_index_repair_journal();
            let outbox = init_derived_index_outbox();
            let floor = init_index_pending_floor();

            assert_eq!(repair.len(), 1);
            assert_eq!(outbox.len(), 1);
            assert_eq!(
                repair.get(repair_sequence).map(|row| row.mutation_id),
                Some(6_006)
            );
            assert_eq!(
                outbox.get(outbox_sequence).map(|row| row.mutation_id),
                Some(9_009)
            );
            assert!(floor.contains(&floor_key));
            assert_eq!(floor.min_mutation_id(), Some(11_011));
        }));
        MEMORY_MANAGER.with(|manager| manager.replace(previous_manager));
        result.expect("current layout stable regions must remain independent");
    }

    #[test]
    fn nested_canonical_export_scope_reopens_on_its_region() {
        // The region binding itself is part of the contract: the canonical-export scope store
        // owns exactly `CANONICAL_EXPORT_SCOPES` and no other Graph region may claim it.
        assert_eq!(
            GRAPH_STABLE_LAYOUT.regions[10].symbol,
            "CANONICAL_EXPORT_SCOPES"
        );
        let previous_manager =
            MEMORY_MANAGER.with(|manager| manager.replace(init_memory_manager()));
        let result = catch_unwind(AssertUnwindSafe(|| {
            let physical = PhysicalIndexId::new(10_010).expect("non-zero physical id");
            let record = CanonicalExportRecord {
                scope: CanonicalExportScope {
                    graph_id: GraphId::from_raw(3),
                    index_name_id: IndexNameId::from_raw(5),
                    catalog_epoch: 11,
                    target: CanonicalExportTarget::Vertex {
                        label_id: 7,
                        property_id: PropertyId::from_raw(9),
                        record_source: Some(CanonicalRecordSource {
                            ancestor_property_id: PropertyId::from_raw(8),
                            field_tail: "meta.deep".to_owned(),
                        }),
                    },
                    inline: None,
                },
                phase: CanonicalExportPhase::Building,
                epoch: 11,
                admitted_through: 4,
                drained_through: 2,
                authorized_puller: candid::Principal::from_slice(&[0x5E, 0x11]),
            };
            init_canonical_export_scopes().insert(physical, record.clone());

            // Reopen the same stable memory through the `CANONICAL_EXPORT_SCOPES` binding and
            // require the exact nested `record_source` plus lifecycle watermarks — a kernel-only
            // byte round trip does not satisfy this persistence gate.
            let reopened = init_canonical_export_scopes()
                .get(physical)
                .expect("canonical export record survives reopen on CANONICAL_EXPORT_SCOPES");
            assert_eq!(reopened, record);
            assert_eq!(
                reopened.scope.target,
                CanonicalExportTarget::Vertex {
                    label_id: 7,
                    property_id: PropertyId::from_raw(9),
                    record_source: Some(CanonicalRecordSource {
                        ancestor_property_id: PropertyId::from_raw(8),
                        field_tail: "meta.deep".to_owned(),
                    }),
                }
            );
        }));
        MEMORY_MANAGER.with(|manager| manager.replace(previous_manager));
        result.expect("nested canonical export scope must reopen on CANONICAL_EXPORT_SCOPES");
    }

    #[test]
    fn stable_memory_stats_covers_every_graph_region() {
        let stats = stable_memory_stats();

        assert_eq!(stats.regions.len(), GRAPH_STABLE_LAYOUT.regions.len());
        assert_eq!(
            stats.logical_total_pages,
            stats
                .regions
                .iter()
                .map(|region| region.logical_pages)
                .sum::<u64>()
        );
        assert_eq!(stats.bucket_pages, 1);
        assert!(stats.regions.iter().all(|region| region.bucket_pages == 1));
        assert_eq!(
            stats.estimated_allocated_pages,
            2 + stats
                .regions
                .iter()
                .map(|region| region.allocated_pages)
                .sum::<u64>()
        );
        assert_eq!(
            stats
                .regions
                .iter()
                .map(|region| region.slack_pages)
                .sum::<u64>(),
            stats.estimated_allocated_pages - 2 - stats.logical_total_pages
        );
        assert_eq!(
            stats.regions.first().map(|region| region.memory_id),
            Some(0)
        );
        assert_eq!(
            stats.regions.last().map(|region| region.memory_id),
            GRAPH_STABLE_LAYOUT
                .regions
                .iter()
                .map(|region| region.memory_id)
                .max()
        );
        assert_eq!(stats.regions.len(), 28);
        assert_eq!(
            stats
                .regions
                .last()
                .map(|region| (region.memory_id, region.name.as_str())),
            Some((27, "per_vertex_edge_builds"))
        );
    }
}
