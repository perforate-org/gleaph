//! Shared fixtures for [`super`] executor tests.

use std::any::Any;
use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::fmt;

use async_trait::async_trait;
use candid::Principal;
use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::index::PhysicalIndexId;
use leaph_gql::parser;
use leaph_gql::type_check::NoSchema;
use leaph_gql::value::{ExtensionSortableKey, ExtensionValue};
use leaph_gql_planner::plan::PhysicalPlan;
use leaph_gql_planner::{
    PlanBuildOptions, build_plan_with_schema_and_options, build_statement_plan_with_schema,
};

use super::context::QueryExprEvaluator;
use crate::facade::FederationRouting;
use crate::index::federation_routing;
use crate::index::lookup::PropertyIndexLookup;
use gleaph_gql_integration::path_extension::GLEAPH_PATH_EXTENSION_HANDLER;

pub use super::super::error::PlanQueryError;
pub use super::super::row::PlanRow;
pub use super::PlanBinding;
pub use super::PlanQueryExecutor;
pub use super::PlanQueryResult;
pub(crate) use super::bindings::EdgeBinding;
pub(crate) use super::context::ExecuteCtx;
pub(crate) use super::expand::{ExpandDst, execute_expand};
pub(crate) use super::join::merge_rows;
pub(crate) use super::{edge_binding_for_expand, execute_plan_query, execute_plan_query_bindings};
pub use crate::facade::EdgeHandle;
pub use crate::facade::GraphStore;
pub use crate::gql_execution_context::GqlExecutionContext;
pub use gleaph_graph_kernel::entry::EdgeSlotIndex;
pub use gleaph_graph_kernel::entry::VertexId;
pub use gleaph_graph_kernel::federation::{FederatedExpandNeighbor, ShardId};
pub use gleaph_graph_kernel::index::{
    EdgePostingHit, IndexIntersectionRequest, PostingHit, PostingRangeRequest,
};
pub use gleaph_graph_kernel::path::{GraphPathEdgeId, GraphPathVertexId};
pub use gleaph_graph_kernel::plan_exec::{ResolvedSearchVertexHitWire, ResolvedSearchWire};
pub use leaph_gql::ast::LetBinding;
pub use leaph_gql::ast::{
    AggregateFunc, CmpOp, Expr, ExprKind, NullOrder, OrderByClause, SortDirection, SortItem,
    Statement, WhenClause,
};
pub use leaph_gql::token::Span;
pub use leaph_gql::types::{EdgeDirection, LabelExpr};
pub use leaph_gql::{Value, value_to_index_key_bytes};
pub use leaph_gql_planner::plan::{
    AggregateSpec, ConditionalScanCandidate, IndexScanSpec, PlanOp, ProjectColumn, ScanValue,
    SearchOutputKind, SearchOutputPlan, SearchProviderPlan, ShortestMode, ShortestPathCost, Str,
    VarLenSpec,
};
pub use std::collections::{BTreeMap, BTreeSet};
pub use std::sync::Arc;

#[derive(Default)]
pub struct MockPropertyIndex {
    /// Manual-poll tests hold an equality lookup across a simulated callback boundary.
    pub pause_equal_lookup: std::cell::Cell<bool>,
    pub equal_hits: RefCell<Vec<PostingHit>>,
    /// Per `(property_id, encoded value)` hits; overrides [`Self::equal_hits`] when set.
    pub equal_hits_by_key: RefCell<BTreeMap<(u32, Vec<u8>), Vec<PostingHit>>>,
    pub range_hits: RefCell<Vec<PostingHit>>,
    pub equal_calls: RefCell<Vec<(u32, Vec<u8>)>>,
    pub range_calls: RefCell<Vec<(u32, PostingRangeRequest)>>,
    pub intersection_calls: RefCell<Vec<IndexIntersectionRequest>>,
    /// Recorded `(property_id, request, label_id)` edge range calls.
    pub edge_range_calls: RefCell<Vec<(u32, PostingRangeRequest, Option<u16>)>>,
    /// Hits returned by [`PropertyIndexLookup::lookup_edge_range`].
    pub edge_range_hits: RefCell<Vec<EdgePostingHit>>,
    /// Recorded `(order, limit)` of paged range calls, served from [`Self::range_hits`].
    pub range_page_calls: RefCell<Vec<(leaph_gql_planner::plan::KeyOrder, u32)>>,
}

impl MockPropertyIndex {
    pub fn set_equal_hits_for(
        &self,
        property_id: u32,
        value_bytes: Vec<u8>,
        hits: Vec<PostingHit>,
    ) {
        self.equal_hits_by_key
            .borrow_mut()
            .insert((property_id, value_bytes), hits);
    }

    fn equal_hits_for(&self, property_id: u32, value: &[u8]) -> Vec<PostingHit> {
        if let Some(hits) = self
            .equal_hits_by_key
            .borrow()
            .get(&(property_id, value.to_vec()))
        {
            return hits.clone();
        }
        self.equal_hits.borrow().clone()
    }

    fn intersect_hits(
        req: &IndexIntersectionRequest,
        lookup: impl Fn(u32, &[u8]) -> Vec<PostingHit>,
    ) -> Vec<PostingHit> {
        if req.specs.len() < 2 {
            return Vec::new();
        }
        let mut sets: Vec<std::collections::HashSet<u64>> = Vec::with_capacity(req.specs.len());
        for spec in &req.specs {
            let mut set = std::collections::HashSet::new();
            for hit in lookup(spec.property_id, &spec.value) {
                let packed = (u64::from(hit.shard_id.raw()) << 32) | u64::from(hit.vertex_id);
                set.insert(packed);
            }
            sets.push(set);
        }
        sets.sort_by_key(std::collections::HashSet::len);
        let mut intersection = sets[0].clone();
        for set in sets.iter().skip(1) {
            intersection = intersection.intersection(set).copied().collect();
            if intersection.is_empty() {
                return Vec::new();
            }
        }
        intersection
            .into_iter()
            .map(|packed| PostingHit {
                shard_id: ShardId::new((packed >> 32) as u32),
                vertex_id: (packed & 0xFFFF_FFFF) as u32,
            })
            .collect()
    }
}

#[async_trait(?Send)]
impl PropertyIndexLookup for MockPropertyIndex {
    async fn lookup_equal(
        &self,
        _physical_index_id: PhysicalIndexId,
        property_id: u32,
        value: Vec<u8>,
    ) -> Result<Vec<PostingHit>, PlanQueryError> {
        self.equal_calls
            .borrow_mut()
            .push((property_id, value.clone()));
        std::future::poll_fn(|_| {
            if self.pause_equal_lookup.get() {
                std::task::Poll::Pending
            } else {
                std::task::Poll::Ready(())
            }
        })
        .await;
        if let Some(hits) = self.equal_hits_by_key.borrow().get(&(property_id, value)) {
            return Ok(hits.clone());
        }
        Ok(self.equal_hits.borrow().clone())
    }

    async fn lookup_range(
        &self,
        _physical_index_id: PhysicalIndexId,
        property_id: u32,
        req: &PostingRangeRequest,
    ) -> Result<Vec<PostingHit>, PlanQueryError> {
        self.range_calls
            .borrow_mut()
            .push((property_id, req.clone()));
        Ok(self.range_hits.borrow().clone())
    }

    /// Pages [`Self::range_hits`] (ascending) in `order`; the cursor names the last hit's vertex.
    async fn lookup_range_page(
        &self,
        req: &gleaph_graph_kernel::index::LookupRangePageRequest,
        order: leaph_gql_planner::plan::KeyOrder,
    ) -> Result<gleaph_graph_kernel::index::PostingHitPage, PlanQueryError> {
        use gleaph_graph_kernel::index::{PostingHitPage, PropertyPostingCursor};
        self.range_page_calls.borrow_mut().push((order, req.limit));
        let mut hits = self.range_hits.borrow().clone();
        if order == leaph_gql_planner::plan::KeyOrder::Descending {
            hits.reverse();
        }
        let start = req.after.as_ref().map_or(0, |cursor| {
            hits.iter()
                .position(|hit| {
                    hit.shard_id == cursor.shard_id && hit.vertex_id == cursor.vertex_id
                })
                .map_or(hits.len(), |at| at + 1)
        });
        let rest = &hits[start..];
        let limit = req.limit as usize;
        if rest.len() <= limit {
            return Ok(PostingHitPage {
                hits: rest.to_vec(),
                next: None,
                done: true,
            });
        }
        let page = rest[..limit].to_vec();
        let last = page.last().expect("a page of at least one hit");
        Ok(PostingHitPage {
            next: Some(PropertyPostingCursor {
                value: Vec::new(),
                shard_id: last.shard_id,
                vertex_id: last.vertex_id,
            }),
            hits: page,
            done: false,
        })
    }

    async fn lookup_edge_range(
        &self,
        _physical_index_id: PhysicalIndexId,
        property_id: u32,
        req: &PostingRangeRequest,
        label_id: Option<u16>,
    ) -> Result<Vec<EdgePostingHit>, PlanQueryError> {
        self.edge_range_calls
            .borrow_mut()
            .push((property_id, req.clone(), label_id));
        Ok(self.edge_range_hits.borrow().clone())
    }

    async fn lookup_intersection(
        &self,
        req: &IndexIntersectionRequest,
    ) -> Result<gleaph_graph_kernel::index::IndexIntersectionResult, PlanQueryError> {
        self.intersection_calls.borrow_mut().push(req.clone());
        Ok(
            gleaph_graph_kernel::index::IndexIntersectionResult::Vertices(Self::intersect_hits(
                req,
                |pid, value| self.equal_hits_for(pid, value),
            )),
        )
    }

    fn local_shard_id(&self) -> ShardId {
        ShardId::new(0)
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

pub fn plan(ops: Vec<PlanOp>) -> PhysicalPlan {
    PhysicalPlan::from_ops(ops)
}

pub fn plan_statement_gql(input: &str) -> PhysicalPlan {
    let program = parser::parse(input).unwrap_or_else(|err| panic!("parse error: {err}"));
    let tx = program
        .transaction_activity
        .expect("expected transaction activity");
    let block = tx.body.expect("expected statement block");
    build_statement_plan_with_schema(&block.first, None, &NoSchema).expect("plan should build")
}

pub fn plan_gql(input: &str) -> PhysicalPlan {
    let program = parser::parse(input).unwrap_or_else(|err| panic!("parse error: {err}"));
    let tx = program
        .transaction_activity
        .expect("expected transaction activity");
    let block = tx.body.expect("expected statement block");
    let Statement::Query(composite) = &block.first else {
        return plan_statement_gql(input);
    };
    if composite.rest.is_empty() {
        build_plan_with_schema_and_options(
            &composite.left,
            PlanBuildOptions {
                stats: None,
                path_extensions: &GLEAPH_PATH_EXTENSION_HANDLER,
            },
            &NoSchema,
        )
        .expect("plan should build")
    } else {
        plan_statement_gql(input)
    }
}

pub fn prop(variable: &str, property: &str) -> Expr {
    Expr::new(ExprKind::PropertyAccess {
        expr: Box::new(Expr::new(ExprKind::Variable(variable.to_owned()))),
        property: property.to_owned(),
    })
}

pub fn var(variable: &str) -> Expr {
    Expr::new(ExprKind::Variable(variable.to_owned()))
}

pub fn order_by(items: Vec<SortItem>) -> OrderByClause {
    OrderByClause {
        span: Span::DUMMY,
        items,
    }
}

pub fn sort_item(
    expr: Expr,
    direction: Option<SortDirection>,
    null_order: Option<NullOrder>,
) -> SortItem {
    SortItem {
        span: Span::DUMMY,
        expr,
        direction,
        null_order,
    }
}

pub fn project(expr: Expr, alias: &str) -> ProjectColumn {
    ProjectColumn {
        expr,
        alias: Some(alias.into()),
    }
}

pub fn params() -> BTreeMap<String, Value> {
    BTreeMap::new()
}

pub fn reset_node_scan_visits() {
    super::scan::NODE_SCAN_VISITS.with(|visits| visits.set(0));
}

pub fn node_scan_visits() -> usize {
    super::scan::NODE_SCAN_VISITS.with(std::cell::Cell::get)
}

pub fn reset_edge_stream_visits() {
    super::scan::EDGE_STREAM_VISITS.with(|visits| visits.set(0));
}

pub fn edge_stream_visits() -> usize {
    super::scan::EDGE_STREAM_VISITS.with(std::cell::Cell::get)
}

#[derive(Clone, Debug)]
pub struct TestOrderableExt(u8);

impl fmt::Display for TestOrderableExt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TestOrderableExt({})", self.0)
    }
}

impl ExtensionValue for TestOrderableExt {
    fn type_name(&self) -> &'static str {
        "TestOrderableExt"
    }

    fn clone_box(&self) -> Box<dyn ExtensionValue> {
        Box::new(self.clone())
    }

    fn eq_ext(&self, other: &dyn ExtensionValue) -> bool {
        other
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|o| self.0 == o.0)
    }

    fn cmp_ext(&self, other: &dyn ExtensionValue) -> Option<Ordering> {
        other
            .as_any()
            .downcast_ref::<Self>()
            .map(|o| self.0.cmp(&o.0))
    }

    fn sortable_index_key(&self) -> Option<ExtensionSortableKey<'_>> {
        Some(ExtensionSortableKey {
            domain: Cow::Borrowed("test.orderable/v1"),
            bytes: Cow::Owned(vec![self.0]),
        })
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn short_blob(&self) -> Option<Cow<'_, [u8]>> {
        Some(Cow::Owned(vec![self.0]))
    }
}

#[derive(Clone, Debug)]
pub struct TestNonOrderableExt;

impl fmt::Display for TestNonOrderableExt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TestNonOrderableExt")
    }
}

impl ExtensionValue for TestNonOrderableExt {
    fn type_name(&self) -> &'static str {
        "TestNonOrderableExt"
    }

    fn clone_box(&self) -> Box<dyn ExtensionValue> {
        Box::new(self.clone())
    }

    fn eq_ext(&self, other: &dyn ExtensionValue) -> bool {
        other.as_any().downcast_ref::<Self>().is_some()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn short_blob(&self) -> Option<Cow<'_, [u8]>> {
        Some(Cow::Borrowed(&[0]))
    }
}

pub fn orderable_ext(value: u8) -> Value {
    Value::Extension(Box::new(TestOrderableExt(value)))
}

pub fn non_orderable_ext() -> Value {
    Value::Extension(Box::new(TestNonOrderableExt))
}

/// Minimal [`AggregateSpec`] for tests (no `expr2` / `filter` / `order_by`).
pub fn agg_spec(
    func: AggregateFunc,
    expr: Option<Expr>,
    distinct: bool,
    alias: Option<&str>,
) -> AggregateSpec {
    AggregateSpec {
        func,
        expr,
        expr2: None,
        distinct,
        filter: None,
        order_by: None,
        alias: alias.map(Into::into),
    }
}

pub fn text_column(result: &PlanQueryResult, column: &str) -> Vec<String> {
    result
        .rows
        .iter()
        .map(|row| match row.get(column) {
            Some(Value::Text(value)) => value.clone(),
            other => panic!("expected text column {column}, got {other:?}"),
        })
        .collect()
}

pub fn bytes_column<'a>(result: &'a PlanQueryResult, column: &str) -> &'a [u8] {
    match result.rows.first().and_then(|row| row.get(column)) {
        Some(Value::Bytes(value)) => value,
        other => panic!("expected bytes column {column}, got {other:?}"),
    }
}

pub fn configure_test_index(store: &GraphStore) {
    configure_test_index_on(store, ShardId::new(0));
}

/// Routes `store` as shard `shard` of a federated graph.
pub fn configure_test_index_on(store: &GraphStore, shard: ShardId) {
    store
        .set_federation_routing(Some(FederationRouting {
            router_canister: Principal::management_canister(),
            index_canister: Principal::management_canister(),
            shard_id: shard,
            vector_canister: None,
            text_targets: Default::default(),
        }))
        .expect("set index routing");
}

pub fn configure_test_federation(store: &GraphStore) {
    configure_test_federation_on(store, ShardId::new(0));
}

/// [`configure_test_federation`] for shard `shard`.
pub fn configure_test_federation_on(store: &GraphStore, shard: ShardId) {
    configure_test_index_on(store, shard);
    store
        .set_logical_graph_name(Some("tenant.main".into()))
        .expect("graph name");
    let graph_id = GraphId::from_raw(1);
    federation_routing::native_test_register_graph_name("tenant.main", graph_id);
    federation_routing::native_test_register_shard(
        gleaph_graph_kernel::federation::ShardRegistryEntry {
            shard_id: shard,
            graph_canister: Principal::management_canister(),
            index_canister: Principal::management_canister(),
            graph_id,
            registered_at_ns: 0,
            index_attached: true,
            vector_canister: None,
            vector_index_attached: false,
        },
    );
}

pub fn agg_count_star() -> Expr {
    Expr::new(ExprKind::Aggregate {
        func: AggregateFunc::CountStar,
        expr: None,
        expr2: None,
        distinct: false,
        order_by: None,
        filter: None,
    })
}

pub fn eval_test_expr(expr: Expr) -> Value {
    let store = GraphStore::new();
    let params = params();
    let evaluator = QueryExprEvaluator {
        store: &store,
        parameters: &params,
        aggregate_specs: None,
        caller: None,
        resolved_labels: None,
        resolved_properties: None,
        element_id_key: gleaph_graph_kernel::federation::ElementIdEncodingKey::host_test_fixture(),
    };
    evaluator
        .eval_expr(&PlanRow::new(), &expr)
        .expect("eval test expr")
}
