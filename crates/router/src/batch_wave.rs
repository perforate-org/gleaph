//! Batch ingress data types and budget constants for Router GQL mutations.
//!
//! Mutations are prepared in [`crate::gql::prepare_mutation_for_batch`] and, if they require
//! Graph execution, handed off as [`PreparedMutation`] values.

use std::collections::BTreeMap;

use candid::Principal;

/// One mutation prepared through the classification phase.
///
/// All async prefetch (journal, anchors) is already resolved; the executor only needs to run
/// the Graph dispatch and post-processing phases.
#[derive(Clone)]
pub(crate) struct PreparedMutation {
    /// Whether the program contains DML.
    pub has_dml: bool,
    /// Merge mode for federated results.
    pub merge_mode: crate::federation::FederatedMergeMode,
    /// What the Router does to the merged rows of a read across shards (ADR 0169).
    pub finish: Option<Box<crate::federation::Finish>>,
    /// Shards this mutation was dispatched to.
    pub dispatches: Vec<crate::federation::ShardDispatch>,
    /// Mutation id if this mutation reserved one.
    pub mutation_id: Option<gleaph_graph_kernel::plan_exec::MutationId>,
    /// Unique claims to confirm after dispatch.
    pub unique_claims: Option<Vec<gleaph_graph_kernel::plan_exec::UniqueClaimDispatch>>,
    /// Graph canisters carrying unique proofs.
    pub unique_proof_targets: Vec<Principal>,
    /// Constrained properties to release after dispatch.
    pub constrained_properties:
        Option<Vec<gleaph_graph_kernel::plan_exec::ConstrainedPropertyDispatch>>,
    /// Graph canisters carrying release effects.
    pub unique_release_targets: Vec<Principal>,
    /// Local unique claims for `ShardLocalGlobal` fast path.
    pub local_unique_claims: Option<Vec<gleaph_graph_kernel::plan_exec::UniqueClaimDispatch>>,
    /// Local constrained properties.
    pub local_constrained_properties:
        Option<Vec<gleaph_graph_kernel::plan_exec::ConstrainedPropertyDispatch>>,
    /// Indexed property catalog supplied to Graph.
    pub indexed_properties: gleaph_graph_kernel::index::IndexedPropertyCatalog,
    /// Indexed embedding catalog supplied to Graph.
    pub indexed_embeddings: gleaph_graph_kernel::vector_index::IndexedEmbeddingCatalog,
    /// Element id encoding key for this graph.
    pub element_id_encoding_key: gleaph_graph_kernel::federation::ElementIdEncodingKey,
    /// Resolved labels.
    pub resolved_labels: gleaph_graph_kernel::plan_exec::ResolvedLabelTable,
    /// Resolved properties.
    pub resolved_properties: gleaph_graph_kernel::plan_exec::ResolvedPropertyTable,
    /// [`gleaph_graph_kernel::plan_exec::ExecutePlanArgs::vertex_columns_blob`] for every shard.
    pub vertex_columns_blob: Option<Vec<u8>>,
    /// Encoded plan blob ready for Graph.
    pub plan_blob: Vec<u8>,
    /// Decoded parameter map.
    pub pmap: BTreeMap<String, leaph_gql::Value>,
    /// Raw params blob.
    pub params: Vec<u8>,
    /// Execution mode.
    pub mode: gleaph_graph_kernel::plan_exec::GqlExecutionMode,
    /// Physical plans (needed for post-dispatch hot-vertex finalization).
    pub plans: Vec<leaph_gql_planner::PhysicalPlan>,
    /// Run the read as one page (ADR 0158); `None` runs it whole.
    pub page: Option<gleaph_graph_kernel::page::PageRequest>,
    /// The index batch an index-anchored page runs over (ADR 0158): it turns where the shard
    /// ended into the page's cursor.
    pub index_page: Option<crate::index_page::IndexPage>,
}
