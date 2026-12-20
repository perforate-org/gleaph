//! Async client trait for `gleaph-graph-index` (lookup + posting maintenance).

use crate::plan::PlanQueryError;
use async_trait::async_trait;
use gleaph_graph_kernel::federation::ShardId;
use gleaph_graph_kernel::index::{
    EdgePostingHit, IndexBuildDmlRequest, IndexIntersectionRequest, IndexIntersectionResult,
    IndexPostingBatchProgress, IndexPostingMutation, LookupRangePageRequest, PhysicalIndexId,
    PostingHit, PostingHitPage, PostingRangeRequest,
};
use leaph_gql_planner::plan::KeyOrder;

#[async_trait(?Send)]
#[allow(
    clippy::double_must_use,
    reason = "async_trait stamps a redundant #[must_use] on each generated method; the method already returns a #[must_use] Result"
)]
// The desugared methods carry the trait's whole argument list plus the `'life0` receiver, which the
// macro adds - there is no signature here to narrow. Reported once per generated method, hence the
// two reports at this location.
#[expect(
    clippy::too_many_arguments,
    reason = "async_trait desugaring adds the receiver lifetimes; the trait's own arity is the contract"
)]
pub trait PropertyIndexLookup {
    /// Deliver one exact namespace-scoped Building/Sealing DML envelope.
    ///
    /// The default keeps native/test clients fail-closed. Production graph-index clients
    /// override this with the idempotent `apply_index_build_dml` wire call; callers retain the
    /// envelope until this method returns success (including an exact replay success).
    async fn apply_index_build_dml(
        &self,
        _request: IndexBuildDmlRequest,
    ) -> Result<(), PlanQueryError> {
        Err(PlanQueryError::UnsupportedOp(
            "index build DML is unavailable on this property-index client",
        ))
    }

    fn supports_posting_batch(&self) -> bool {
        false
    }

    async fn posting_batch_at(
        &self,
        shard_id: ShardId,
        operations: Vec<IndexPostingMutation>,
    ) -> Result<IndexPostingBatchProgress, PlanQueryError> {
        let mut applied = 0u32;
        for operation in operations {
            match operation {
                IndexPostingMutation::VertexProperty {
                    physical_index_id,
                    remove,
                    property_id,
                    value,
                    vertex_id,
                } => {
                    if remove {
                        self.posting_remove_at(
                            shard_id,
                            physical_index_id,
                            property_id.raw(),
                            value,
                            vertex_id.raw(),
                        )
                        .await?;
                    } else {
                        self.posting_insert_at(
                            shard_id,
                            physical_index_id,
                            property_id.raw(),
                            value,
                            vertex_id.raw(),
                        )
                        .await?;
                    }
                }
                IndexPostingMutation::EdgeProperty {
                    physical_index_id,
                    remove,
                    property_id,
                    value,
                    label_id,
                    owner_vertex_id,
                    target,
                    slot_index,
                } => {
                    if remove {
                        self.edge_posting_remove_at(
                            shard_id,
                            physical_index_id,
                            property_id.raw(),
                            value,
                            label_id.raw(),
                            owner_vertex_id.raw(),
                            target,
                            slot_index,
                        )
                        .await?;
                    } else {
                        self.edge_posting_insert_at(
                            shard_id,
                            physical_index_id,
                            property_id.raw(),
                            value,
                            label_id.raw(),
                            owner_vertex_id.raw(),
                            target,
                            slot_index,
                        )
                        .await?;
                    }
                }
                IndexPostingMutation::EdgePropertyMove {
                    physical_index_id,
                    property_id,
                    value,
                    label_id,
                    owner_vertex_id,
                    target,
                    from_slot,
                    to_slot,
                } => {
                    self.edge_posting_remove_at(
                        shard_id,
                        physical_index_id,
                        property_id.raw(),
                        value.clone(),
                        label_id.raw(),
                        owner_vertex_id.raw(),
                        target,
                        from_slot,
                    )
                    .await?;
                    self.edge_posting_insert_at(
                        shard_id,
                        physical_index_id,
                        property_id.raw(),
                        value,
                        label_id.raw(),
                        owner_vertex_id.raw(),
                        target,
                        to_slot,
                    )
                    .await?;
                }
                IndexPostingMutation::Label {
                    remove,
                    label_id,
                    vertex_id,
                } => {
                    if remove {
                        self.label_posting_remove_at(shard_id, label_id.raw(), vertex_id.raw())
                            .await?;
                    } else {
                        self.label_posting_insert_at(shard_id, label_id.raw(), vertex_id.raw())
                            .await?;
                    }
                }
            }
            applied = applied.saturating_add(1);
        }
        Ok(IndexPostingBatchProgress {
            applied,
            next_index: None,
            instruction_budget_exhausted: false,
        })
    }

    async fn lookup_equal(
        &self,
        physical_index_id: PhysicalIndexId,
        property_id: u32,
        value: Vec<u8>,
    ) -> Result<Vec<PostingHit>, PlanQueryError>;

    async fn lookup_range(
        &self,
        physical_index_id: PhysicalIndexId,
        property_id: u32,
        req: &PostingRangeRequest,
    ) -> Result<Vec<PostingHit>, PlanQueryError>;

    /// One page of `req`'s range walked in `order`: at most `req.limit` hits, resuming past
    /// `req.after`.
    ///
    /// The default reads the whole range with [`Self::lookup_range`] as one last page, so a client
    /// without paged reads still answers in order; production clients read one page per call.
    async fn lookup_range_page(
        &self,
        req: &LookupRangePageRequest,
        order: KeyOrder,
    ) -> Result<PostingHitPage, PlanQueryError> {
        let mut hits = self
            .lookup_range(req.physical_index_id, req.property_id, &req.range)
            .await?;
        if order == KeyOrder::Descending {
            hits.reverse();
        }
        Ok(PostingHitPage {
            hits,
            next: None,
            done: true,
        })
    }

    async fn lookup_intersection(
        &self,
        req: &IndexIntersectionRequest,
    ) -> Result<IndexIntersectionResult, PlanQueryError>;

    async fn lookup_edge_equal(
        &self,
        physical_index_id: PhysicalIndexId,
        property_id: u32,
        value: Vec<u8>,
        label_id: Option<u16>,
    ) -> Result<Vec<EdgePostingHit>, PlanQueryError> {
        let _ = (physical_index_id, property_id, value, label_id);
        Ok(vec![])
    }

    /// Ordered edge posting range over a domain-clamped `PostingRangeRequest::Between` interval.
    /// The default keeps native/test clients fail-closed; production clients override it with
    /// the paginated `lookup_edge_range_page` wire call.
    async fn lookup_edge_range(
        &self,
        _physical_index_id: PhysicalIndexId,
        _property_id: u32,
        _req: &PostingRangeRequest,
        _label_id: Option<u16>,
    ) -> Result<Vec<EdgePostingHit>, PlanQueryError> {
        Err(PlanQueryError::UnsupportedOp(
            "edge range lookup is unavailable on this property-index client",
        ))
    }

    async fn posting_insert(
        &self,
        physical_index_id: PhysicalIndexId,
        property_id: u32,
        value: Vec<u8>,
        vertex_id: u32,
    ) -> Result<(), PlanQueryError> {
        self.posting_insert_at(
            self.local_shard_id(),
            physical_index_id,
            property_id,
            value,
            vertex_id,
        )
        .await
    }

    async fn posting_remove(
        &self,
        physical_index_id: PhysicalIndexId,
        property_id: u32,
        value: Vec<u8>,
        vertex_id: u32,
    ) -> Result<(), PlanQueryError> {
        self.posting_remove_at(
            self.local_shard_id(),
            physical_index_id,
            property_id,
            value,
            vertex_id,
        )
        .await
    }

    /// Shard that owns `vertex_id` in [`posting_insert`] / [`posting_remove`].
    fn local_shard_id(&self) -> ShardId;

    async fn posting_insert_at(
        &self,
        shard_id: ShardId,
        physical_index_id: PhysicalIndexId,
        property_id: u32,
        value: Vec<u8>,
        vertex_id: u32,
    ) -> Result<(), PlanQueryError>;

    async fn posting_remove_at(
        &self,
        shard_id: ShardId,
        physical_index_id: PhysicalIndexId,
        property_id: u32,
        value: Vec<u8>,
        vertex_id: u32,
    ) -> Result<(), PlanQueryError>;

    async fn label_posting_insert(
        &self,
        label_id: u32,
        vertex_id: u32,
    ) -> Result<(), PlanQueryError> {
        self.label_posting_insert_at(self.local_shard_id(), label_id, vertex_id)
            .await
    }

    async fn label_posting_remove(
        &self,
        label_id: u32,
        vertex_id: u32,
    ) -> Result<(), PlanQueryError> {
        self.label_posting_remove_at(self.local_shard_id(), label_id, vertex_id)
            .await
    }

    async fn label_posting_insert_at(
        &self,
        shard_id: ShardId,
        label_id: u32,
        vertex_id: u32,
    ) -> Result<(), PlanQueryError>;

    async fn label_posting_remove_at(
        &self,
        shard_id: ShardId,
        label_id: u32,
        vertex_id: u32,
    ) -> Result<(), PlanQueryError>;

    async fn edge_posting_insert_at(
        &self,
        _shard_id: ShardId,
        _physical_index_id: PhysicalIndexId,
        _property_id: u32,
        _value: Vec<u8>,
        _label_id: u16,
        _owner_vertex_id: u32,
        _target: u32,
        _slot_index: u32,
    ) -> Result<(), PlanQueryError> {
        Ok(())
    }

    async fn edge_posting_remove_at(
        &self,
        _shard_id: ShardId,
        _physical_index_id: PhysicalIndexId,
        _property_id: u32,
        _value: Vec<u8>,
        _label_id: u16,
        _owner_vertex_id: u32,
        _target: u32,
        _slot_index: u32,
    ) -> Result<(), PlanQueryError> {
        Ok(())
    }
}

/// Used when no index canister is wired; mutations ignore postings and scans fail at runtime.
pub struct NoPropertyIndex;

/// Deliver a finite backfill posting batch, continuing only when the index canister reports a
/// valid non-terminal prefix. The index canister owns the instruction budget; Graph only validates
/// progress and retains the unacknowledged suffix by returning an error to the Router on failure.
pub(crate) async fn dispatch_posting_batch(
    index: &dyn PropertyIndexLookup,
    shard_id: ShardId,
    operations: Vec<IndexPostingMutation>,
) -> Result<(), PlanQueryError> {
    let mut offset = 0usize;
    while offset < operations.len() {
        let progress = index
            .posting_batch_at(shard_id, operations[offset..].to_vec())
            .await?;
        let applied = usize::try_from(progress.applied).map_err(|_| {
            PlanQueryError::UnsupportedOp("invalid property backfill batch progress")
        })?;
        let remaining = operations.len().saturating_sub(offset);
        if applied == 0 || applied > remaining {
            return Err(PlanQueryError::UnsupportedOp(
                "invalid property backfill batch progress",
            ));
        }
        offset += applied;
        if progress.next_index.is_none() {
            if offset == operations.len() {
                return Ok(());
            }
            return Err(PlanQueryError::UnsupportedOp(
                "property backfill batch returned invalid terminal progress",
            ));
        }
    }
    Ok(())
}

#[async_trait(?Send)]
impl PropertyIndexLookup for NoPropertyIndex {
    fn local_shard_id(&self) -> ShardId {
        ShardId::new(0)
    }

    async fn lookup_equal(
        &self,
        _physical_index_id: PhysicalIndexId,
        _property_id: u32,
        _value: Vec<u8>,
    ) -> Result<Vec<PostingHit>, PlanQueryError> {
        Err(PlanQueryError::UnsupportedOp("IndexScan(no index client)"))
    }

    async fn lookup_range(
        &self,
        _physical_index_id: PhysicalIndexId,
        _property_id: u32,
        _req: &PostingRangeRequest,
    ) -> Result<Vec<PostingHit>, PlanQueryError> {
        Err(PlanQueryError::UnsupportedOp("IndexScan(no index client)"))
    }

    async fn lookup_intersection(
        &self,
        _req: &IndexIntersectionRequest,
    ) -> Result<IndexIntersectionResult, PlanQueryError> {
        Err(PlanQueryError::UnsupportedOp(
            "IndexIntersection(no index client)",
        ))
    }

    async fn posting_insert_at(
        &self,
        _shard_id: ShardId,
        _physical_index_id: PhysicalIndexId,
        _property_id: u32,
        _value: Vec<u8>,
        _vertex_id: u32,
    ) -> Result<(), PlanQueryError> {
        Ok(())
    }

    async fn posting_remove_at(
        &self,
        _shard_id: ShardId,
        _physical_index_id: PhysicalIndexId,
        _property_id: u32,
        _value: Vec<u8>,
        _vertex_id: u32,
    ) -> Result<(), PlanQueryError> {
        Ok(())
    }

    async fn label_posting_insert_at(
        &self,
        _shard_id: ShardId,
        _label_id: u32,
        _vertex_id: u32,
    ) -> Result<(), PlanQueryError> {
        Ok(())
    }

    async fn label_posting_remove_at(
        &self,
        _shard_id: ShardId,
        _label_id: u32,
        _vertex_id: u32,
    ) -> Result<(), PlanQueryError> {
        Ok(())
    }
}
