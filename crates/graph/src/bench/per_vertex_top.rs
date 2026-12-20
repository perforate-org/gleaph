//! Per-vertex edge index benchmarks (ADR 0173): one vertex's latest edges by an edge property,
//! read from the index versus expanded whole and sorted.
//!
//! Both arms plan `MATCH (u:BenchPerVertexUser)-[r:BenchPerVertexPosted]->(p) RETURN p ORDER BY
//! r.at DESC LIMIT 10` over one vertex with 4096 such edges; one strips the `Expand`'s
//! `ordered_by` mark, so it expands every edge and the `TopK` sorts them.

use std::collections::BTreeMap;
use std::hint::black_box;

use canbench_rs::bench;
use gleaph_graph_kernel::federation::{
    PerVertexEdgeIndexAction, PerVertexEdgeIndexProgress, PerVertexEdgeIndexStep,
};
use gleaph_graph_kernel::index::{
    EdgeIndexDirection, EdgeIndexPlacement, IndexMaintenancePhase, IndexedEdgeMembership,
    IndexedPropertyCatalog, PhysicalIndexId,
};
use leaph_gql::Value;
use leaph_gql::parser;
use leaph_gql::type_check::NoSchema;
use leaph_gql_planner::plan::PlanOp;
use leaph_gql_planner::{PhysicalPlan, PlanBuildOptions, build_plan_with_schema_and_options};

use crate::facade::GraphStore;
use crate::gql_execution_context::GqlExecutionContext;
use crate::plan::query::execute_plan_query;
use crate::test_labels::{edge_label_id_for_name, property_id_for_name};

const LABEL: &str = "BenchPerVertexPosted";
const EDGES: i64 = 4096;
const LIMIT: usize = 10;

fn index() -> PhysicalIndexId {
    PhysicalIndexId::new(7_001).expect("index id")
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

fn plan() -> PhysicalPlan {
    let query = format!(
        "MATCH (u:BenchPerVertexUser)-[r:{LABEL}]->(p) RETURN p ORDER BY r.at DESC LIMIT {LIMIT}"
    );
    let program = parser::parse(&query).expect("parse");
    let block = program
        .transaction_activity
        .expect("tx activity")
        .body
        .expect("block");
    let leaph_gql::ast::Statement::Query(composite) = &block.first else {
        panic!("expected query statement");
    };
    let plan = build_plan_with_schema_and_options(
        &composite.left,
        PlanBuildOptions {
            stats: None,
            path_extensions: &gleaph_gql_integration::path_extension::GLEAPH_PATH_EXTENSION_HANDLER,
        },
        &NoSchema,
    )
    .expect("plan should build");
    assert!(
        plan.ops().iter().any(|op| matches!(
            op,
            PlanOp::Expand {
                ordered_by: Some(_),
                ..
            }
        )),
        "the planner marks the expansion"
    );
    plan
}

fn unmarked(mut plan: PhysicalPlan) -> PhysicalPlan {
    for op in plan.ops_mut() {
        if let PlanOp::Expand { ordered_by, .. } | PlanOp::ExpandFilter { ordered_by, .. } = op {
            *ordered_by = None;
        }
    }
    plan
}

/// One user with `EDGES` posts, their `at` values shuffled, and the index built.
fn fixture() -> GraphStore {
    let store = GraphStore::new();
    let _catalog = catalog();
    let user = store
        .insert_vertex_named(["BenchPerVertexUser"], Vec::<(&str, Value)>::new())
        .expect("user");
    for n in 0..EDGES {
        let post = store
            .insert_vertex_named(["BenchPerVertexPost"], Vec::<(&str, Value)>::new())
            .expect("post");
        // A permutation of 0..EDGES, so the newest posts are not the last inserted.
        let at = (n * 1_597) % EDGES;
        store
            .insert_directed_edge_named(user, post, Some(LABEL), [("at", Value::Int64(at))])
            .expect("edge");
    }
    let step = PerVertexEdgeIndexStep {
        physical_index_id: index(),
        label: edge_label_id_for_name(LABEL),
        property: property_id_for_name("at"),
        action: PerVertexEdgeIndexAction::Build { max_edges: 8_192 },
    };
    while store.per_vertex_edge_index_step(&step).expect("build step")
        != PerVertexEdgeIndexProgress::Finished
    {}
    store
}

fn execute(store: &GraphStore, plan: &PhysicalPlan) -> usize {
    let _catalog = catalog();
    let parameters: BTreeMap<String, Value> = BTreeMap::new();
    let result = pollster::block_on(execute_plan_query(
        store,
        plan,
        &parameters,
        None,
        GqlExecutionContext::default(),
    ))
    .expect("per-vertex top execution");
    assert_eq!(result.rows.len(), LIMIT);
    result.rows.len()
}

/// The latest ten of one vertex's 4096 edges, read from the per-vertex edge index.
#[bench(raw)]
fn bench_graph_per_vertex_edge_index_latest_10_of_4096() -> canbench_rs::BenchResult {
    let store = fixture();
    let plan = plan();
    canbench_rs::bench_fn(|| {
        let _scope = canbench_rs::bench_scope("per_vertex_edge_index_latest");
        black_box(execute(black_box(&store), black_box(&plan)))
    })
}

/// The same ten, by expanding all 4096 edges and sorting them.
#[bench(raw)]
fn bench_graph_per_vertex_edge_index_latest_10_of_4096_full_sort() -> canbench_rs::BenchResult {
    let store = fixture();
    let plan = unmarked(plan());
    canbench_rs::bench_fn(|| {
        let _scope = canbench_rs::bench_scope("per_vertex_edge_index_full_sort");
        black_box(execute(black_box(&store), black_box(&plan)))
    })
}
