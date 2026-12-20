//! Stable-memory-backed index fragments (router, shard/canister catalog, postings).

use std::cell::RefCell;

pub(crate) mod build_state;
pub(crate) mod layout;
pub(crate) mod list_keys;
pub(crate) mod memory;

thread_local! {
    pub(crate) static INDEX_ROUTER: RefCell<memory::StableIndexRouterCell> =
        RefCell::new(memory::init_index_router());

    pub(crate) static INDEX_SHARD_CANISTER_CATALOG: RefCell<memory::ShardCanisterCatalog> =
        RefCell::new(memory::init_index_shard_canister_catalog());

    pub(crate) static INDEX_OWNERSHIP_CONFIG: RefCell<memory::StableIndexOwnershipConfigCell> =
        RefCell::new(memory::init_index_ownership_config());

    pub(crate) static INDEX_VERTEX_POSTINGS: RefCell<memory::StableIndexVertexPostingSet> =
        RefCell::new(memory::init_index_vertex_postings());

    pub(crate) static INDEX_VERTEX_LABEL_POSTINGS: RefCell<memory::StableIndexVertexLabelPostingSet> =
        RefCell::new(memory::init_index_vertex_label_postings());

    pub(crate) static INDEX_EDGE_POSTINGS: RefCell<memory::StableIndexEdgePostingSet> =
        RefCell::new(memory::init_index_edge_postings());

    pub(crate) static INDEX_BUILD_STATES: RefCell<memory::StableIndexBuildStateMap> =
        RefCell::new(memory::init_index_build_states());

    pub(crate) static INDEX_BUILD_TOUCHED_SUBJECTS: RefCell<memory::StableIndexBuildTouchedSet> =
        RefCell::new(memory::init_index_build_touched_subjects());
}
