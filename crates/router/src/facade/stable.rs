//! Stable-memory-backed router fragments.

use std::cell::RefCell;

pub(crate) mod bulk_load;
pub(crate) mod constraint_catalog;
pub(crate) mod constraint_name_catalog;
pub(crate) mod default_fills;
pub(crate) mod edge_inline_property_profiles;
pub(crate) mod embedding_name_catalog;
pub(crate) mod graph_catalog;
pub(crate) mod graph_type_catalog;
pub(crate) mod graph_type_change;
pub(crate) mod graph_type_name_catalog;
pub(crate) mod index_name_catalog;
pub(crate) mod index_retirement;
pub(crate) mod indexed_catalog;
pub(crate) mod label_stats;
pub(crate) mod layout;
pub(crate) mod memory;
pub(crate) mod mutation_journal;
pub(crate) mod per_vertex_edge_index_jobs;
pub(crate) mod prepared_catalog;
pub(crate) mod reservation_catalog;
pub(crate) mod router_config;
pub(crate) mod schema_migration;
pub(crate) mod text_index_catalog;
pub(crate) mod unique_effect_pending;
pub(crate) mod vector_activation;
pub(crate) mod vector_index_catalog;
pub(crate) mod vector_ingest_outbox;

thread_local! {
    // --- auth ---
    pub(crate) static ROUTER_AUTH_STATE: RefCell<memory::StableAuthState> =
        RefCell::new(memory::init_auth_state());

    /// Data-plane grant rows `(principal | PUBLIC) × privilege` (ADR 0074).
    pub(crate) static ROUTER_AUTH_GRANTS: RefCell<memory::StableGrantState> =
        RefCell::new(memory::init_grant_state());

    // --- registry ---
    pub(crate) static ROUTER_GRAPHS: RefCell<memory::StableGraphRegistry> =
        RefCell::new(memory::init_graphs());

    pub(crate) static ROUTER_SHARDS: RefCell<memory::StableShardRegistry> =
        RefCell::new(memory::init_shards());

    pub(crate) static ROUTER_SHARD_BY_GRAPH: RefCell<memory::StableShardByGraph> =
        RefCell::new(memory::init_shard_by_graph());

    pub(crate) static ROUTER_SHARDS_BY_GRAPH_ID: RefCell<memory::StableShardsByGraphId> =
        RefCell::new(memory::init_shards_by_graph_id());

    pub(crate) static ROUTER_GRAPH_RUNTIME_CONFIG: RefCell<memory::StableGraphRuntimeConfigMap> =
        RefCell::new(memory::init_graph_runtime_config());

    // --- idempotency / prepared queries ---
    pub(crate) static ROUTER_MUTATION_COUNTER: RefCell<memory::StableMutationCounter> =
        RefCell::new(memory::init_mutation_counter());

    pub(crate) static ROUTER_MUTATION_BY_CLIENT_KEY: RefCell<memory::StableMutationByClientKey> =
        RefCell::new(memory::init_mutation_by_client_key());

    pub(crate) static ROUTER_MUTATION_SESSIONS: RefCell<memory::StableMutationSessions> =
        RefCell::new(memory::init_mutation_sessions());

    pub(crate) static ROUTER_PREPARED_PLANS: RefCell<memory::StablePreparedPlanMap> =
        RefCell::new(memory::init_prepared_plans());

    // --- catalog ---
    pub(crate) static ROUTER_VERTEX_LABEL_CATALOG: RefCell<memory::StableVertexLabelCatalog> =
        RefCell::new(memory::init_vertex_label_catalog());

    pub(crate) static ROUTER_EDGE_LABEL_CATALOG: RefCell<memory::StableEdgeLabelCatalog> =
        RefCell::new(memory::init_edge_label_catalog());

    pub(crate) static ROUTER_PROPERTY_CATALOG: RefCell<memory::StablePropertyCatalog> =
        RefCell::new(memory::init_property_catalog());

    pub(crate) static ROUTER_GRAPH_CATALOG: RefCell<memory::StableGraphCatalog> =
        RefCell::new(memory::init_graph_catalog());

    pub(crate) static ROUTER_INDEX_NAME_CATALOG: RefCell<memory::StableIndexNameCatalog> =
        RefCell::new(memory::init_index_name_catalog());

    /// `(graph, index_name) → index definition` (ADR 0009 DDL metadata).
    pub(crate) static ROUTER_NAMED_INDEXES: RefCell<memory::StableNamedIndexMap> =
        RefCell::new(memory::init_named_indexes());

    /// Next never-issued physical posting namespace (ADR 0059). Zero is invalid; allocations are
    /// monotonic and are not reclaimed by DROP or abort cleanup.
    pub(crate) static ROUTER_NEXT_PHYSICAL_INDEX_ID:
        RefCell<memory::StablePhysicalIndexIdAllocator> =
        RefCell::new(memory::init_next_physical_index_id());

    /// Next never-issued opaque vector-index id (ADR 0065). Zero is invalid and ids are not reused.
    pub(crate) static ROUTER_NEXT_VECTOR_INDEX_ID:
        RefCell<memory::StableVectorIndexIdAllocator> =
        RefCell::new(memory::init_next_vector_index_id());

    /// Monotonic stale-request fence for physical-index catalog changes (ADR 0059).
    pub(crate) static ROUTER_INDEX_CATALOG_EPOCH: RefCell<memory::StableIndexCatalogEpoch> =
        RefCell::new(memory::init_index_catalog_epoch());

    pub(crate) static ROUTER_EDGE_INLINE_PROPERTY_PROFILES: RefCell<memory::StableEdgeInlinePropertyProfileStore> =
        RefCell::new(memory::init_edge_inline_property_profiles());

    pub(crate) static ROUTER_GQL_GRAPH_CATALOG: RefCell<memory::StableGqlGraphCatalog> =
        RefCell::new(memory::init_gql_graph_catalog());

    pub(crate) static ROUTER_GRAPH_TYPE_CATALOG: RefCell<memory::StableGraphTypeNameCatalog> =
        RefCell::new(memory::init_graph_type_name_catalog());

    /// `graph-scoped constraint name → ConstraintNameId` catalog (ADR 0030).
    pub(crate) static ROUTER_CONSTRAINT_NAME_CATALOG: RefCell<memory::StableConstraintNameCatalog> =
        RefCell::new(memory::init_constraint_name_catalog());

    /// `(graph, constraint_name_id) → unique constraint definition` (ADR 0030).
    pub(crate) static ROUTER_UNIQUE_CONSTRAINTS: RefCell<memory::StableUniqueConstraintMap> =
        RefCell::new(memory::init_unique_constraints());

    /// `(graph, constraint_id, encoded_value) → reservation` — cross-shard uniqueness TCC table
    /// (ADR 0030).
    pub(crate) static ROUTER_UNIQUE_RESERVATIONS: RefCell<memory::StableUniqueReservationMap> =
        RefCell::new(memory::init_unique_reservations());

    /// `mutation_id → (ClientMutationKey, nonterminal reservation count)` reverse index — resolves a
    /// reservation's claim to its owning mutation record and GC-pins that record while non-terminal
    /// reservations remain (ADR 0030).
    pub(crate) static ROUTER_MUTATION_RESERVATION_INDEX:
        RefCell<memory::StableMutationReservationIndex> =
        RefCell::new(memory::init_mutation_reservation_index());

    /// `(graph_id, mutation_id, shard_id) → pinned graph canister` — durable discovery rows for the
    /// slice-6 unified effect recovery (Driver 2), registered before the first dispatch await for any
    /// dispatch that may emit a unique Acquire/Release effect (ADR 0030).
    pub(crate) static ROUTER_UNIQUE_EFFECT_PENDING: RefCell<memory::StableUniqueEffectPendingMap> =
        RefCell::new(memory::init_unique_effect_pending());

    /// `graph-scoped embedding name → EmbeddingNameId` catalog. The Router is the sole
    /// allocator of `EmbeddingNameId`s; the graph consumes them on canonical writes via
    /// `vector_dispatch`.
    pub(crate) static ROUTER_EMBEDDING_NAME_CATALOG: RefCell<memory::StableEmbeddingNameCatalog> =
        RefCell::new(memory::init_embedding_name_catalog());

    /// `(graph_id, index_id) → vector index definition`.
    pub(crate) static ROUTER_VECTOR_INDEXES: RefCell<memory::StableVectorIndexMap> =
        RefCell::new(memory::init_vector_indexes());

    pub(crate) static ROUTER_VECTOR_DISPATCH_ACTIVATION:
        RefCell<memory::StableVectorDispatchActivation> =
        RefCell::new(memory::init_vector_dispatch_activation());

    /// `compact (mutation_id, vector_target, shard_id, phase) key → canonical direct-ingestion
    /// inputs`. The sole `MemoryId` 53 owner persists `AwaitingGraph | AwaitingVector |
    /// AwaitingFrontier`; recovery retries unresolved work, publishes exact lane frontiers, and
    /// retires only the captured marker snapshot after an observed Vector acknowledgement.
    pub(crate) static ROUTER_VECTOR_INGEST_OUTBOX:
        RefCell<memory::StableVectorIngestOutboxMap> =
        RefCell::new(memory::init_vector_ingest_outbox());

    /// `(graph_id, text_index_id) → TEXT index definition` (plan 0297). Router-owned SSOT for
    /// text-index definitions and their provisioned canister targets.
    pub(crate) static ROUTER_TEXT_INDEXES: RefCell<memory::StableTextIndexMap> =
        RefCell::new(memory::init_text_indexes());

    /// Next never-issued opaque text-index id (plan 0297). Zero is invalid; ids are not reused.
    pub(crate) static ROUTER_NEXT_TEXT_INDEX_ID:
        RefCell<memory::StableTextIndexIdAllocator> =
        RefCell::new(memory::init_next_text_index_id());

    /// `(graph_id, text_index_id) → migration-driven TEXT backfill build identity`
    /// (plan 0297 backfill-pull / ADR 0059).
    pub(crate) static ROUTER_TEXT_BACKFILL_BUILDS:
        RefCell<memory::StableTextBackfillBuildMap> =
        RefCell::new(memory::init_text_backfill_builds());

    /// `PhysicalIndexId → pending posting-purge obligation` (ADR 0023). The sole durable
    /// identity of a dropped index's purge work: the catalog row is already gone, so this
    /// record — not the caller's stack — owns resumable drain progress until every frozen
    /// target confirms completion.
    pub(crate) static ROUTER_INDEX_RETIRED: RefCell<memory::StableIndexRetiredMap> =
        RefCell::new(memory::init_index_retired());

    /// `DefaultFillId → DefaultFillJob` (ADR 0149): a declared default owed to the vertices a
    /// label had when the property was added, until every frozen shard reports it done.
    pub(crate) static ROUTER_DEFAULT_FILLS: RefCell<memory::StableDefaultFillMap> =
        RefCell::new(memory::init_default_fills());

    /// Next never-issued default-fill id (ADR 0149).
    pub(crate) static ROUTER_NEXT_DEFAULT_FILL_ID: RefCell<memory::StableDefaultFillIdAllocator> =
        RefCell::new(memory::init_next_default_fill_id());

    /// `PhysicalIndexId → PerVertexEdgeIndexJob` (ADR 0173): a per-vertex edge index being built
    /// from the edges its shards already held, or being dropped.
    pub(crate) static ROUTER_PER_VERTEX_EDGE_INDEX_JOBS: RefCell<memory::StablePerVertexEdgeIndexJobMap> =
        RefCell::new(memory::init_per_vertex_edge_index_jobs());

    /// `(request_id, deployment_id) → RouterProvisioningRequest` (ADR 0035). Canonical
    /// Router-owned issuance intent before any canister id exists.
    pub(crate) static ROUTER_PROVISIONING_REQUESTS: RefCell<memory::StableProvisioningRequestMap> =
        RefCell::new(memory::init_provisioning_requests());

    /// `(deployment_id, graph_name, request_id) → ProvisioningRequestKey` (ADR 0035).
    /// Derived graph-scoped secondary index; commit-synced with the canonical request catalog.
    pub(crate) static ROUTER_PROVISIONING_BY_GRAPH: RefCell<memory::StableProvisioningByGraphMap> =
        RefCell::new(memory::init_provisioning_by_graph());

    /// `(deployment_id, resource_kind, logical_resource_key) → IntentLockMarker` (ADR 0035).
    /// Canonical intent lock held while a request targeting this intent is non-terminal.
    pub(crate) static ROUTER_PROVISIONING_INTENT_LOCK:
        RefCell<memory::StableProvisioningIntentLockMap> =
        RefCell::new(memory::init_provisioning_intent_locks());

    /// `RouterRuntimeConfig` durable bootstrap config (ADR 0035).
    /// Mirrors the in-heap `PROVISION_CANISTER` `thread_local` and re-seeds it on `post_upgrade`.
    pub(crate) static ROUTER_RUNTIME_CONFIG: RefCell<memory::StableRouterConfig> =
        RefCell::new(memory::init_router_config());

    /// `(bulk_job_mutation_id, chunk_index) → immutable Graph/public receipt and progress` (ADR
    /// 0057). The parent mutation record remains the lifecycle/aggregate source of truth.
    pub(crate) static ROUTER_BULK_LOAD_CHUNK_RECEIPTS:
        RefCell<memory::StableBulkLoadChunkReceiptMap> =
        RefCell::new(memory::init_bulk_load_chunk_receipts());

    /// `migration_id → immutable schema migration record` (ADR 0058). The parent link is the
    /// canonical chain relation; head/order are derived on read and are not duplicated here.
    pub(crate) static ROUTER_SCHEMA_MIGRATIONS: RefCell<memory::StableSchemaMigrationMap> =
        RefCell::new(memory::init_schema_migrations());

    // --- telemetry ---
    pub(crate) static ROUTER_VERTEX_LABEL_STATS: RefCell<memory::StableLabelStatsMap> =
        RefCell::new(memory::init_vertex_label_stats());

    pub(crate) static ROUTER_EDGE_LABEL_STATS: RefCell<memory::StableLabelStatsMap> =
        RefCell::new(memory::init_edge_label_stats());

    pub(crate) static ROUTER_VERTEX_LABEL_LIVE_BY_SHARD: RefCell<memory::StableLabelShardLiveMap> =
        RefCell::new(memory::init_vertex_label_live_by_shard());

    pub(crate) static ROUTER_EDGE_LABEL_LIVE_BY_SHARD: RefCell<memory::StableLabelShardLiveMap> =
        RefCell::new(memory::init_edge_label_live_by_shard());

    pub(crate) static ROUTER_LABEL_STATS_PROJECTION: RefCell<memory::StableLabelStatsProjectionMap> =
        RefCell::new(memory::init_label_stats_projection());

    // --- maintenance ---
    pub(crate) static ROUTER_LABEL_BACKFILL_STATE: RefCell<memory::StableLabelBackfillStateMap> =
        RefCell::new(memory::init_label_backfill_state());

    pub(crate) static ROUTER_VERTEX_PROPERTY_BACKFILL_STATE: RefCell<
        memory::StableVertexPropertyBackfillStateMap,
    > = RefCell::new(memory::init_vertex_property_backfill_state());

    pub(crate) static ROUTER_EDGE_BACKFILL_STATE: RefCell<memory::StableEdgeBackfillStateMap> =
        RefCell::new(memory::init_edge_backfill_state());
}

#[cfg(test)]
pub(crate) fn reopen_provisioning_regions_for_test() {
    ROUTER_PROVISIONING_REQUESTS.with(|slot| slot.replace(memory::init_provisioning_requests()));
    ROUTER_PROVISIONING_BY_GRAPH.with(|slot| slot.replace(memory::init_provisioning_by_graph()));
    ROUTER_PROVISIONING_INTENT_LOCK
        .with(|slot| slot.replace(memory::init_provisioning_intent_locks()));
}

#[cfg(test)]
pub(crate) fn reopen_text_index_regions_for_test() {
    ROUTER_TEXT_INDEXES.with(|slot| slot.replace(memory::init_text_indexes()));
    ROUTER_NEXT_TEXT_INDEX_ID.with(|slot| slot.replace(memory::init_next_text_index_id()));
}
