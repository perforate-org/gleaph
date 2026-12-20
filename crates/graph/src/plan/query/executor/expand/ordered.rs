//! Expansion that reads each source's edges from a per-vertex edge index (ADR 0173), in the
//! order a later `TopK` sorts by, and stops once the rows that source can contribute are read.
//!
//! The planner marks the `Expand` (`ordered_by`) only when the operators between it and the
//! `TopK` keep or drop rows one at a time. A source's rows past the first `offset + k` that
//! pass them, in the sort order, cannot reach the `TopK`: at least `offset + k` of its rows sort
//! no later. Edges posted under `NULL` (no value, or one with no index key) are read whole and
//! not counted, so their place in the sort is left to the `TopK`, whichever end it puts `NULL`.

use gleaph_graph_kernel::entry::{EdgeDirectedness, EdgeLabelId, VertexId, VertexRef};
use gleaph_graph_kernel::index::PhysicalIndexId;
use leaph_gql::types::EdgeDirection;
use leaph_gql_planner::ordered_delivery::{
    expand_ordered_delivery_active, op_preserves_leading_row_order,
};
use leaph_gql_planner::plan::{KeyOrder, PlanOp};

use super::execute::ExpandEmitter;
use super::{ExpandDst, ForeignDsts, edge_binding_for_scanned_expand, expand_common};
use crate::facade::stable::per_vertex_edges::{PostedEdge, PostedValue};
use crate::facade::{EdgeHandle, GraphStore};
use crate::federation::{TraversalExpandSource, resolve_traversal_expand_source};
use crate::plan::query::error::PlanQueryError;
use crate::plan::query::executor::bindings::EdgeBinding;
use crate::plan::query::executor::context::ExecuteCtx;
use crate::plan::query::executor::ops::{execute_ops_from, top_k_wanted};
use crate::plan::query::row::PlanRow;

/// The fewest edges one page of a source's index range holds.
const MIN_PAGE_EDGES: usize = 16;
/// The most edges one page holds; pages double up to it.
const MAX_PAGE_EDGES: usize = 1024;

/// An `Expand` at `at` whose rows a `TopK` at `top` sorts, with the built per-vertex edge index
/// on this shard that delivers each source's edges in that sort's order.
pub(crate) struct OrderedExpandTop {
    at: usize,
    top: usize,
    index: PhysicalIndexId,
    label: EdgeLabelId,
    order: KeyOrder,
}

impl OrderedExpandTop {
    /// The ordered read for the `Expand` or `ExpandFilter` at `at` in `ops`, or `None` when the
    /// plan did not mark it, its edges are chosen by more than one label and the index key, or
    /// this shard has no built index for them; the expansion then runs as usual.
    pub(crate) fn find(ctx: &ExecuteCtx<'_>, ops: &[PlanOp], at: usize) -> Option<Self> {
        let op = ops.get(at)?;
        let (PlanOp::Expand {
            ordered_by: Some(_),
            direction: EdgeDirection::PointingRight,
            label: Some(label),
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            ..
        }
        | PlanOp::ExpandFilter {
            ordered_by: Some(_),
            direction: EdgeDirection::PointingRight,
            label: Some(label),
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            ..
        }) = op
        else {
            return None;
        };
        let top = at
            + 1
            + ops
                .get(at + 1..)?
                .iter()
                .position(|op| !op_preserves_leading_row_order(op))?;
        let PlanOp::TopK { order_by, .. } = ops.get(top)? else {
            return None;
        };
        let (0, delivery) = expand_ordered_delivery_active(ops.get(at..top)?, order_by)? else {
            return None;
        };
        let label = ctx.execution.resolved_edge_label_id(label)?;
        let property = ctx.execution.resolved_property_id(&delivery.property)?;
        let wire = label.pack(EdgeDirectedness::Directed).raw();
        let index = crate::index::catalog_context::per_vertex_edge_memberships(wire)
            .into_iter()
            .find(|(membership, indexed)| *indexed == property && membership.phase.is_active())
            .map(|(membership, _)| membership.physical_index_id)
            .filter(|index| GraphStore::per_vertex_index_built(*index))?;
        Some(Self {
            at,
            top,
            index,
            label,
            order: delivery.order,
        })
    }

    /// Where the plan goes on: the `TopK`, which sorts what [`Self::execute`] returns.
    pub(crate) fn top(&self) -> usize {
        self.top
    }

    /// Expands `rows` and runs the row-local operators up to the `TopK` on them, reading each
    /// source's edges a page at a time until its rows fill the `TopK`'s offset and limit.
    pub(crate) async fn execute(
        &self,
        ctx: &ExecuteCtx<'_>,
        rows: Vec<PlanRow>,
        ops: &[PlanOp],
    ) -> Result<Vec<PlanRow>, PlanQueryError> {
        let (Some(op), Some(PlanOp::TopK { k, offset, .. }), Some(following)) = (
            ops.get(self.at),
            ops.get(self.top),
            ops.get(self.at + 1..self.top),
        ) else {
            return Err(PlanQueryError::UnsupportedOp(
                "ordered expansion out of its plan",
            ));
        };
        let wanted = top_k_wanted(ctx, k, offset.as_ref())?;
        let dst_filter = match op {
            PlanOp::ExpandFilter { dst_filter, .. } => dst_filter.as_slice(),
            _ => &[],
        };
        let emitter = ExpandEmitter::new(op, ctx, dst_filter);
        let src = expand_common(op).src;
        let mut kept = Vec::new();
        if wanted == 0 {
            return Ok(kept);
        }
        for row in rows {
            let Some(TraversalExpandSource::LocalCsr(source)) = resolve_traversal_expand_source(
                ctx.store,
                row.get(src.as_ref()),
                EdgeDirection::PointingRight,
            )
            .await?
            else {
                continue;
            };
            let mut source = SourceRead {
                read: self,
                ctx,
                emitter: &emitter,
                following,
                row: &row,
                source,
                kept: &mut kept,
            };
            #[cfg(test)]
            ORDERED_SOURCES.set(ORDERED_SOURCES.get() + 1);
            source.read(wanted).await?;
        }
        Ok(kept)
    }
}

/// One source row's read of its index range.
struct SourceRead<'r, 'a> {
    read: &'r OrderedExpandTop,
    ctx: &'r ExecuteCtx<'a>,
    emitter: &'r ExpandEmitter<'r>,
    following: &'r [PlanOp],
    row: &'r PlanRow,
    source: VertexId,
    kept: &'r mut Vec<PlanRow>,
}

impl SourceRead<'_, '_> {
    /// Keeps every row of the source's `NULL` postings, then rows of its valued postings in the
    /// sort order until `wanted` of them pass the operators up to the `TopK`.
    async fn read(&mut self, wanted: usize) -> Result<(), PlanQueryError> {
        // `NULL` orders above every value: the top of the range, read from the top down.
        let mut nulls = Vec::new();
        let mut first_value = None;
        let mut after: Option<PostedEdge> = None;
        let mut limit = MIN_PAGE_EDGES;
        'nulls: loop {
            let page = self.page(KeyOrder::Descending, after.as_ref(), limit);
            let full = page.len() == limit;
            for edge in page {
                if matches!(edge.value, PostedValue::Value(_)) {
                    first_value = Some(edge);
                    break 'nulls;
                }
                after = Some(edge.clone());
                nulls.push(edge);
            }
            if !full {
                break;
            }
            limit = (limit * 2).min(MAX_PAGE_EDGES);
        }
        let last_null = nulls.last().cloned();
        self.keep(nulls).await?;
        if first_value.is_none() {
            return Ok(());
        }

        let mut passed = 0;
        let mut after = match self.read.order {
            KeyOrder::Descending => last_null,
            KeyOrder::Ascending => None,
        };
        let mut limit = wanted.clamp(MIN_PAGE_EDGES, MAX_PAGE_EDGES);
        loop {
            let page = self.page(self.read.order, after.as_ref(), limit);
            let (read, full) = (page.len(), page.len() == limit);
            after = page.last().cloned();
            // Read ascending, the range ends in the `NULL` postings, kept already.
            let valued: Vec<PostedEdge> = page
                .into_iter()
                .take_while(|edge| matches!(edge.value, PostedValue::Value(_)))
                .collect();
            let reached_nulls = valued.len() < read;
            passed += self.keep(valued).await?;
            if passed >= wanted || !full || reached_nulls {
                return Ok(());
            }
            // A filter few rows pass leaves the rows short: read on in growing pages.
            limit = (limit * 2).min(MAX_PAGE_EDGES);
        }
    }

    fn page(&self, order: KeyOrder, after: Option<&PostedEdge>, limit: usize) -> Vec<PostedEdge> {
        GraphStore::per_vertex_edge_page(self.read.index, self.source, order, after, limit)
    }

    /// Expands the source row through `edges`, runs the operators up to the `TopK` on the rows,
    /// keeps them, and returns how many it kept.
    async fn keep(&mut self, edges: Vec<PostedEdge>) -> Result<usize, PlanQueryError> {
        if edges.is_empty() {
            return Ok(0);
        }
        let mut candidates = Vec::with_capacity(edges.len());
        for edge in edges {
            if let Some(candidate) = self.candidate(&edge)? {
                candidates.push(candidate);
            }
        }
        let mut expanded = Vec::with_capacity(candidates.len());
        self.emitter
            .emit(self.row, candidates, &mut ForeignDsts::Here, &mut expanded)?;
        let rows = execute_ops_from(self.ctx, self.following, expanded).await?;
        let kept = rows.len();
        self.kept.extend(rows);
        Ok(kept)
    }

    /// The expansion candidate of one posted edge: the edge as the source's bucket holds it.
    fn candidate(
        &self,
        edge: &PostedEdge,
    ) -> Result<Option<(ExpandDst, EdgeBinding)>, PlanQueryError> {
        let store = self.ctx.store;
        let handle = EdgeHandle::at_slot(
            self.source,
            self.read.label.pack(EdgeDirectedness::Directed),
            VertexRef::from_raw(edge.target),
            edge.rank,
        );
        let Some(record) = store.find_outgoing_edge_record(handle)? else {
            return Ok(None);
        };
        let Some(dst) = ExpandDst::from_edge(&record)? else {
            return Ok(None);
        };
        let binding = edge_binding_for_scanned_expand(
            store,
            self.source,
            EdgeDirection::PointingRight,
            record,
        )?;
        Ok(Some((dst, binding)))
    }
}

#[cfg(test)]
thread_local! {
    /// Sources read through a per-vertex edge index, so a test can tell the ordered read ran.
    static ORDERED_SOURCES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gql_execution_context::GqlExecutionContext;
    use crate::plan::query::executor::PlanQueryExecutor;
    use crate::plan::query::executor::test_support::{params, plan_gql};
    use crate::test_labels::{edge_label_id_for_name, property_id_for_name};
    use gleaph_graph_kernel::federation::{
        PerVertexEdgeIndexAction, PerVertexEdgeIndexProgress, PerVertexEdgeIndexStep,
    };
    use gleaph_graph_kernel::index::{
        EdgeIndexDirection, EdgeIndexPlacement, IndexMaintenancePhase, IndexedEdgeMembership,
        IndexedPropertyCatalog,
    };
    use leaph_gql::Value;

    const LABEL: &str = "OrderedTopPosted";

    fn index() -> PhysicalIndexId {
        PhysicalIndexId::new(9_301).expect("index id")
    }

    fn catalog() -> crate::index::catalog_context::CatalogGuard {
        crate::index::catalog_context::enter(IndexedPropertyCatalog {
            edge_indexes: vec![IndexedEdgeMembership {
                physical_index_id: index(),
                catalog_epoch: 1,
                phase: IndexMaintenancePhase::Active,
                label_id: edge_label_id_for_name(LABEL).raw(),
                property_id: property_id_for_name("at").raw(),
                direction: EdgeIndexDirection::Outgoing,
                field_path: String::new(),
                placement: EdgeIndexPlacement::PerVertex,
            }],
            ..Default::default()
        })
    }

    fn build(store: &GraphStore) {
        let step = PerVertexEdgeIndexStep {
            physical_index_id: index(),
            label: edge_label_id_for_name(LABEL),
            property: property_id_for_name("at"),
            action: PerVertexEdgeIndexAction::Build { max_edges: 64 },
        };
        while store.per_vertex_edge_index_step(&step).expect("build step")
            != PerVertexEdgeIndexProgress::Finished
        {}
    }

    /// The plan without the `Expand`'s mark, which runs as a plain expansion and full sort.
    fn unmarked(
        plan: &leaph_gql_planner::plan::PhysicalPlan,
    ) -> leaph_gql_planner::plan::PhysicalPlan {
        let mut plan = plan.clone();
        for op in plan.ops_mut() {
            if let PlanOp::Expand { ordered_by, .. } | PlanOp::ExpandFilter { ordered_by, .. } = op
            {
                *ordered_by = None;
            }
        }
        plan
    }

    fn column(result: &crate::plan::query::PlanQueryResult, name: &str) -> Vec<Value> {
        result
            .rows
            .iter()
            .map(|row| row.get(name).cloned().unwrap_or(Value::Null))
            .collect()
    }

    /// Random graphs with values, missing values and mixed numeric types, read through the
    /// index and through a full sort: the kept rows sort the same, for both orders, with and
    /// without a filter between the expansion and the `TopK`.
    #[test]
    fn ordered_reads_keep_what_a_full_sort_keeps() {
        let mut state = 0x2545_F491_4F6C_DD1D_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for round in 0..12 {
            let store = GraphStore::new();
            let _catalog = catalog();
            let users: Vec<VertexId> = (0..3)
                .map(|_| {
                    store
                        .insert_vertex_named(["OrderedTopUser"], Vec::<(&str, Value)>::new())
                        .expect("user")
                })
                .collect();
            let posts: Vec<VertexId> = (0..40_i64)
                .map(|n| {
                    store
                        .insert_vertex_named(
                            [if n % 4 == 0 {
                                "OrderedTopDraft"
                            } else {
                                "OrderedTopPost"
                            }],
                            [("n", Value::Int64(n))],
                        )
                        .expect("post")
                })
                .collect();
            let edges = 40 + next() % 100;
            for _ in 0..edges {
                let user = users[usize::try_from(next() % 3).expect("small")];
                let post = posts[usize::try_from(next() % 40).expect("small")];
                let at = match next() % 8 {
                    0 => None,
                    1 => Some(Value::Float64(-1.5)),
                    2 => Some(Value::Float64(
                        f64::from(u32::try_from(next() % 30).expect("small")) + 0.5,
                    )),
                    _ => Some(Value::Int64(i64::try_from(next() % 30).expect("small"))),
                };
                store
                    .insert_directed_edge_named(user, post, Some(LABEL), at.map(|at| ("at", at)))
                    .expect("edge");
            }
            if round % 2 == 0 {
                build(&store);
            } else {
                // Built after the edges, from what the shard holds.
                crate::facade::stable::PER_VERTEX_EDGE_POSTINGS
                    .with_borrow_mut(|postings| while !postings.purge(index(), 1_000) {});
                crate::facade::stable::PER_VERTEX_EDGE_BUILDS
                    .with_borrow_mut(|builds| builds.forget(index()));
                build(&store);
            }
            for (far, order, filter) in [
                ("(p)", "DESC", ""),
                ("(p)", "ASC", ""),
                ("(p)", "DESC", "WHERE p.n > 12 "),
                ("(p)", "ASC", "WHERE p.n > 12 "),
                // Few rows pass: the read goes on past its first page.
                ("(p)", "DESC", "WHERE p.n > 35 "),
                ("(p)", "ASC", "WHERE p.n > 35 "),
                // A label on the far end plans an `ExpandFilter`.
                ("(p:OrderedTopPost)", "DESC", ""),
                ("(p:OrderedTopPost)", "ASC", "WHERE p.n > 30 "),
            ] {
                let limit = 1 + next() % 6;
                let offset = next() % 3;
                let query = format!(
                    "MATCH (u:OrderedTopUser)-[r:{LABEL}]->{far} {filter}\
                     RETURN r.at AS at ORDER BY r.at {order} OFFSET {offset} LIMIT {limit}"
                );
                let plan = plan_gql(&query);
                assert!(
                    plan.ops().iter().any(|op| matches!(
                        op,
                        PlanOp::Expand {
                            ordered_by: Some(_),
                            ..
                        } | PlanOp::ExpandFilter {
                            ordered_by: Some(_),
                            ..
                        }
                    )),
                    "the planner marks the expansion: {query}"
                );
                let before = ORDERED_SOURCES.get();
                let ordered = store
                    .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
                    .expect("ordered read");
                assert!(
                    ORDERED_SOURCES.get() > before,
                    "the index was read: {query}"
                );
                let full = store
                    .execute_plan_query(&unmarked(&plan), &params(), GqlExecutionContext::default())
                    .expect("full sort");
                let key = |values: Vec<Value>| -> Vec<String> {
                    values.iter().map(|value| format!("{value:?}")).collect()
                };
                assert_eq!(
                    key(column(&ordered, "at")),
                    key(column(&full, "at")),
                    "{query}"
                );
            }
        }
    }
}
