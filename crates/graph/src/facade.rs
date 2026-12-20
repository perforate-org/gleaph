//! Public coordination layer over stable storage.

pub(crate) mod canonical_segment;
mod ic_budget;
mod ic_gql_extensions;
pub(crate) mod maintenance_timer;
pub(crate) mod stable;
pub(crate) mod topology;

mod store;
mod store_edge_insert;

mod batch_placement;
pub(crate) mod batch_write;

/// Mutation entry points that pair a canonical vertex or edge insert with its labels and properties.
pub mod mutation_executor;

pub use canonical_segment::{
    CanonicalSegmentGuard, assert_no_canonical_segment, canonical_segment_depth,
};
pub use stable::property_catalog::PropertyCatalogError;
pub use stable::vertex_labels::VertexLabelStoreError;
pub use stable::vertex_properties::VertexPropertyStoreError;

pub(crate) use ic_budget::delete_maintenance_budget;
pub use ic_budget::{bulk_ingest_finalize_maintenance_budget, timer_lara_maintenance_budget};
pub use ic_gql_extensions::{ic_extension_type_names, init_ic_gql_extensions};
pub(crate) use store::remote_edge::RemoteEdgeEnds;
pub(crate) use store::vertex_hidden_by_pending_purge;
pub use store::{
    BulkIngestFinalizeReport, BulkIngestFinalizeSpec, EdgeHandle, GraphStore, GraphStoreError,
    canonical_undirected_owner, catalog_edge_label_from_wire,
};
pub(crate) use store::{
    ColumnRange, Comparison, FencedTransition, JournalDelta, PerVertexPosting,
    PlannedBuildEnvelope, PropertyNames,
};

#[expect(
    unused_imports,
    reason = "batch placement types are re-exported for canbench and test callers"
)]
pub(crate) use batch_placement::{
    BatchEdgeInput, BatchEdgeIntent, BatchEdgeIntentRole, BatchEdgeTarget, BatchPlacementError,
    BatchPlacementKey,
};

pub(crate) use stable::memory::stable_memory_stats;
pub use stable::metadata::{FederationRouting, GraphMetadata, GraphMetadataError};
pub(crate) use stable::repair_journal::RepairPostingOp;
pub(crate) use stable::{ensure_graph_initialized, persist_graph_before_upgrade};

/// Edge-profile read benches (ADR 0007).
#[cfg(feature = "canbench")]
pub mod bench_stable_layout {
    use gleaph_graph_kernel::entry::{
        EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile, EdgeLabelId,
    };
    use std::hint::black_box;

    use super::GraphStore;
    use crate::test_labels::install_test_edge_inline_property_profile;

    /// The edge label the benches install an inline property profile on.
    #[must_use]
    pub fn edge_profile_label() -> EdgeLabelId {
        EdgeLabelId::from_raw(1)
    }

    /// Installs a two-byte raw `u16` inline property profile on [`edge_profile_label`].
    pub fn install_edge_profile_fixtures() {
        let label = edge_profile_label();
        install_test_edge_inline_property_profile(
            label,
            EdgeInlinePropertyProfile {
                byte_width: 2,
                encoding: EdgeInlinePropertyEncoding::RawU16,
            },
        );
    }

    /// Reads `label`'s inline property profile through the store, as the read path does.
    #[must_use]
    pub fn read_inline_property_profile_via_store(
        label: EdgeLabelId,
    ) -> Option<EdgeInlinePropertyProfile> {
        black_box(GraphStore::new().edge_label_inline_property_profile(label))
    }
}

/// Re-initializes all graph stable stores on the persisted memory manager (canbench / ADR 0007).
#[cfg(feature = "canbench")]
pub fn bench_stable_reopen_touch() {
    use stable::memory;
    topology::reopen_for_bench();
    std::hint::black_box(memory::init_vertex_property_store());
    std::hint::black_box(memory::init_edge_property_store());
    std::hint::black_box(memory::init_metadata());
    std::hint::black_box(memory::init_label_stats_delta_seq());
    std::hint::black_box(memory::init_label_stats_delta_log());
    std::hint::black_box(memory::init_graph_mutation_journal());
    std::hint::black_box(memory::init_index_pending_floor());
}
