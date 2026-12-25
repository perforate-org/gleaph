//! Labeled `NodeScan` cost on a graph where the scanned label is rare (16 of 10,000 vertices).
//!
//! A labeled scan of an unbound variable reads the label's postings (ADR 0123) and then each hit's
//! vertex row; these benches measure the full executor path for a rare and a common label, and
//! split out the posting read beside the per-vertex row read and label probe that a scan over every
//! vertex id would pay.

use super::{
    GraphStore, PhysicalPlan, PlanOp, Value, VertexId, black_box, execute_expand_plan, plan,
    run_canonical_segment,
};
use canbench_rs::bench;

const NODE_SCAN_TOTAL: u32 = 10_000;
const NODE_SCAN_RARE: u32 = 16;

/// `NODE_SCAN_RARE` `BenchRareLabel` vertices and the rest `BenchCommonLabel`, interleaved so the
/// rare label is spread across the id space like real seed data.
fn setup_rare_label_graph(store: &GraphStore) {
    let stride = NODE_SCAN_TOTAL / NODE_SCAN_RARE;
    for i in 0..NODE_SCAN_TOTAL {
        let label = if i % stride == 0 {
            "BenchRareLabel"
        } else {
            "BenchCommonLabel"
        };
        store
            .insert_vertex_named([label], [("name", Value::Text(format!("v{i}")))])
            .expect("insert node-scan bench vertex");
    }
}

/// Full executor path: `NodeScan(label=BenchRareLabel)` over 10,000 vertices.
#[bench(raw)]
fn bench_graph_node_scan_rare_label_10k() -> canbench_rs::BenchResult {
    let store = GraphStore::new();
    setup_rare_label_graph(&store);
    let plan = plan(vec![PlanOp::NodeScan {
        variable: "g".into(),
        label: Some("BenchRareLabel".into()),
        property_projection: None,
    }]);

    canbench_rs::bench_fn(|| {
        let _scope = canbench_rs::bench_scope("node_scan_rare_label_10k");
        let result = execute_expand_plan(black_box(&store), black_box(&plan));
        assert_eq!(result.rows.len(), NODE_SCAN_RARE as usize);
        black_box(result.rows.len())
    })
}

/// Full executor path for a label carried by almost every vertex: the posting read must not cost
/// more than the per-vertex scan it replaced.
#[bench(raw)]
fn bench_graph_node_scan_common_label_10k() -> canbench_rs::BenchResult {
    let store = GraphStore::new();
    setup_rare_label_graph(&store);
    let plan = plan(vec![PlanOp::NodeScan {
        variable: "g".into(),
        label: Some("BenchCommonLabel".into()),
        property_projection: None,
    }]);

    canbench_rs::bench_fn(|| {
        let _scope = canbench_rs::bench_scope("node_scan_common_label_10k");
        let result = execute_expand_plan(black_box(&store), black_box(&plan));
        assert_eq!(
            result.rows.len(),
            (NODE_SCAN_TOTAL - NODE_SCAN_RARE) as usize
        );
        black_box(result.rows.len())
    })
}

/// The scan's steps, each in its own scope: the rare label's posting read (what a labeled scan
/// does), and the per-vertex row read and label-set probe over every id (what it no longer does;
/// the probe remains the check for a scan of an already-bound variable).
#[bench(raw)]
fn bench_graph_node_scan_steps_10k() -> canbench_rs::BenchResult {
    let store = GraphStore::new();
    setup_rare_label_graph(&store);
    let label = crate::test_labels::vertex_label_id_for_name("BenchRareLabel");

    canbench_rs::bench_fn(|| {
        let posted = {
            let _scope = canbench_rs::bench_scope("label_postings");
            store
                .vertices_with_label(label, VertexId::default())
                .count()
        };
        assert_eq!(posted, NODE_SCAN_RARE as usize);
        let rows = {
            let _scope = canbench_rs::bench_scope("vertex_row_reads");
            (0..NODE_SCAN_TOTAL)
                .map(VertexId::from)
                .filter(|&id| store.vertex_exists(id))
                .collect::<Vec<_>>()
        };
        let matched = {
            let _scope = canbench_rs::bench_scope("label_checks");
            rows.iter()
                .filter(|&&id| store.vertex_has_label(id, label))
                .count()
        };
        assert_eq!(matched, NODE_SCAN_RARE as usize);
        black_box(matched)
    })
}

/// Plan one GQL DML statement the way the Router does before shipping it to the shard.
fn dml_plan(gql: &str) -> PhysicalPlan {
    let program = leaph_gql::parser::parse(gql).expect("parse node-scan bench DML");
    let block = program
        .transaction_activity
        .and_then(|tx| tx.body)
        .expect("node-scan bench DML has a statement block");
    leaph_gql_planner::build_statement_plan(&block.first, None).expect("plan node-scan bench DML")
}

/// One Router-shaped mutation through the shard's canonical segment, in its own scope.
fn bench_match_insert(gql: &'static str, scope: &'static str) -> canbench_rs::BenchResult {
    let store = GraphStore::new();
    setup_rare_label_graph(&store);
    let plan = dml_plan(gql);
    canbench_rs::bench_fn(|| {
        let _scope = canbench_rs::bench_scope(scope);
        run_canonical_segment(store, black_box(&plan));
    })
}

/// `MATCH` one rare-label vertex by an unindexed property, then insert one vertex.
#[bench(raw)]
fn bench_graph_match1_insert_10k() -> canbench_rs::BenchResult {
    bench_match_insert(
        "MATCH (g0:BenchRareLabel {name: 'v0'}) INSERT (f:BenchMutFilm {t: 'x'})",
        "match1_insert_10k",
    )
}

/// The same with two disconnected patterns (a leading `CartesianProduct`).
#[bench(raw)]
fn bench_graph_match2_insert_10k() -> canbench_rs::BenchResult {
    bench_match_insert(
        "MATCH (g0:BenchRareLabel {name: 'v0'}), (g1:BenchRareLabel {name: 'v625'}) \
         INSERT (f:BenchMutFilm {t: 'x'})",
        "match2_insert_10k",
    )
}

/// Vertices of `BenchAged` whose `age` filter keeps 100 of [`NODE_SCAN_TOTAL`].
const AGED_KEPT: i64 = 100;

/// [`NODE_SCAN_TOTAL`] `BenchAged` vertices with `age` = their index; with `column`, `age` is in
/// an INT64 vertex column, swept.
fn setup_aged_graph(store: &GraphStore, column: AgeHome) {
    for i in 0..i64::from(NODE_SCAN_TOTAL) {
        store
            .insert_vertex_named(["BenchAged"], [("age", Value::Int64(i))])
            .expect("insert aged bench vertex");
    }
    if column == AgeHome::Column {
        let age = store.get_or_insert_property_id("age").expect("age");
        let profile = gleaph_graph_kernel::entry::EdgeInlinePropertyProfile {
            byte_width: 8,
            encoding: gleaph_graph_kernel::entry::EdgeInlinePropertyEncoding::RawI64,
        };
        store.declare_vertex_column(age, profile).expect("column");
        store.run_timer_maintenance_tick().expect("sweep");
    }
}

/// Where the bench keeps `age`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AgeHome {
    Rows,
    Column,
}

/// `NodeScan(BenchAged)` then `PropertyFilter(5000 <= g.age < 5100)`.
fn aged_range_plan() -> PhysicalPlan {
    use leaph_gql::ast::{CmpOp, Expr, ExprKind};
    let compare = |op, n: i64| {
        Expr::new(ExprKind::Compare {
            left: Box::new(Expr::new(ExprKind::PropertyAccess {
                expr: Box::new(Expr::var("g")),
                property: "age".into(),
            })),
            op,
            right: Box::new(Expr::new(ExprKind::Literal(Value::Int64(n)))),
        })
    };
    plan(vec![
        PlanOp::NodeScan {
            variable: "g".into(),
            label: Some("BenchAged".into()),
            property_projection: None,
        },
        PlanOp::PropertyFilter {
            predicates: vec![
                compare(CmpOp::Ge, 5000),
                compare(CmpOp::Lt, 5000 + AGED_KEPT),
            ],
            stage: 0,
        },
    ])
}

fn run_aged_range(home: AgeHome, scope: &'static str) -> canbench_rs::BenchResult {
    let store = GraphStore::new();
    setup_aged_graph(&store, home);
    let plan = aged_range_plan();
    canbench_rs::bench_fn(|| {
        let _scope = canbench_rs::bench_scope(scope);
        let result = execute_expand_plan(black_box(&store), black_box(&plan));
        assert_eq!(result.rows.len(), AGED_KEPT as usize);
        black_box(result.rows.len())
    })
}

/// A 1% range filter on an `age` kept in the property rows: every vertex of the label is read.
#[bench(raw)]
fn bench_graph_node_scan_range_filter_rows_10k() -> canbench_rs::BenchResult {
    run_aged_range(AgeHome::Rows, "node_scan_range_filter_rows_10k")
}

/// The same filter on an `age` in an INT64 vertex column: the scan reads only the column's
/// values in range (skipping the other blocks of 512 ids) and their vertices.
#[bench(raw)]
fn bench_graph_node_scan_range_filter_column_10k() -> canbench_rs::BenchResult {
    run_aged_range(AgeHome::Column, "node_scan_range_filter_column_10k")
}

/// Rows of the multi-row edge insertion benches.
const INSERTED_ROWS: u32 = 1_024;

/// `INSERT` run once for each of [`INSERTED_ROWS`] matched rows, each adding one edge.
fn bench_insert_edge_per_row(gql: &'static str) -> canbench_rs::BenchResult {
    let store = GraphStore::new();
    store
        .insert_vertex_named(["BenchRowHub"], Vec::<(&str, Value)>::new())
        .expect("insert hub");
    for _ in 0..INSERTED_ROWS {
        store
            .insert_vertex_named(["BenchRowLeaf"], Vec::<(&str, Value)>::new())
            .expect("insert leaf");
    }
    let plan = dml_plan(gql);
    canbench_rs::bench_fn(|| run_canonical_segment(store, black_box(&plan)))
}

#[bench(raw)]
fn bench_graph_insert_edge_per_row_1024() -> canbench_rs::BenchResult {
    bench_insert_edge_per_row(
        "MATCH (h:BenchRowHub), (l:BenchRowLeaf) INSERT (h)-[:BenchRowEdge]->(l)",
    )
}
