//! Hops whose destination is already bound: the closing edge of a triangle and an expansion
//! between two bound vertices, from a vertex of growing degree. The rows stay the same, so the
//! cost past the smallest degree is what the hop pays for the edges it does not want.

use std::hint::black_box;

use canbench_rs::bench;
use gleaph_graph_kernel::entry::VertexId;
use leaph_gql::Value;
use leaph_gql::types::EdgeDirection;
use leaph_gql_planner::PhysicalPlan;
use leaph_gql_planner::plan::{PlanOp, WcojEdge};

use super::{execute_expand_plan, insert_bench_vertex_named, plan, project, var};
use crate::facade::GraphStore;

const EDGE: &str = "BenchBoundEdge";

/// How many paths reach the closing vertex, each asking it for its edge to the anchor.
const PATHS: u32 = 16;

/// `a -> b(i) -> c` for each of [`PATHS`], and `c -> a` among `degree` edges leaving `c`.
fn setup(store: &GraphStore, degree: u32) {
    let link = |from: VertexId, to: VertexId| {
        store
            .insert_directed_edge_named(from, to, Some(EDGE), Vec::<(&str, Value)>::new())
            .expect("edge");
    };
    let closing = insert_bench_vertex_named(store, &["BenchBoundClosing"]);
    for _ in 0..degree / 2 {
        link(
            closing,
            insert_bench_vertex_named(store, &["BenchBoundFar"]),
        );
    }
    // The anchor's id falls in the middle of the closing vertex's far ends.
    let anchor = insert_bench_vertex_named(store, &["BenchBoundAnchor"]);
    link(closing, anchor);
    for _ in degree / 2 + 1..degree {
        link(
            closing,
            insert_bench_vertex_named(store, &["BenchBoundFar"]),
        );
    }
    for _ in 0..PATHS {
        let middle = insert_bench_vertex_named(store, &["BenchBoundMiddle"]);
        link(anchor, middle);
        link(middle, closing);
    }
}

fn scan(variable: &str, label: &str) -> PlanOp {
    PlanOp::NodeScan {
        variable: variable.into(),
        label: Some(label.into()),
        property_projection: None,
    }
}

fn triangle_plan() -> PhysicalPlan {
    let hop = |src: &str, dst: &str, variable: &str| WcojEdge {
        src: src.into(),
        dst: dst.into(),
        variable: variable.into(),
        label: Some(EDGE.into()),
        label_expr: None,
        direction: EdgeDirection::PointingRight,
        var_len: None,
        indexed_edge_equality: None,
        dst_filter: Vec::new(),
        hop_aux_binding: None,
    };
    plan(vec![
        scan("a", "BenchBoundAnchor"),
        PlanOp::WorstCaseOptimalJoin {
            variables: vec!["a".into(), "b".into(), "c".into()],
            edges: vec![
                hop("a", "b", "e1"),
                hop("b", "c", "e2"),
                hop("c", "a", "e3"),
            ],
        },
        PlanOp::Project {
            columns: vec![project(var("b"), "b")],
            distinct: false,
        },
    ])
}

fn bound_expand_plan() -> PhysicalPlan {
    plan(vec![
        scan("c", "BenchBoundClosing"),
        scan("a", "BenchBoundAnchor"),
        PlanOp::Expand {
            ordered_by: None,
            src: "c".into(),
            edge: "e".into(),
            dst: "a".into(),
            direction: EdgeDirection::PointingRight,
            label: Some(EDGE.into()),
            label_expr: None,
            var_len: None,
            indexed_edge_equality: None,
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            edge_property_projection: None,
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: false,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        },
        PlanOp::Project {
            columns: vec![project(var("a"), "a")],
            distinct: false,
        },
    ])
}

fn run(degree: u32, plan: &PhysicalPlan, rows: usize) -> canbench_rs::BenchResult {
    let store = GraphStore::new();
    setup(&store, degree);
    canbench_rs::bench_fn(|| {
        let result = execute_expand_plan(black_box(&store), black_box(plan));
        assert_eq!(result.rows.len(), rows);
        black_box(result.rows.len())
    })
}

#[bench(raw)]
fn bench_graph_triangle_close_from_degree_16() -> canbench_rs::BenchResult {
    run(16, &triangle_plan(), PATHS as usize)
}

#[bench(raw)]
fn bench_graph_triangle_close_from_degree_256() -> canbench_rs::BenchResult {
    run(256, &triangle_plan(), PATHS as usize)
}

#[bench(raw)]
fn bench_graph_triangle_close_from_degree_4096() -> canbench_rs::BenchResult {
    run(4096, &triangle_plan(), PATHS as usize)
}

#[bench(raw)]
fn bench_graph_expand_to_bound_dst_from_degree_256() -> canbench_rs::BenchResult {
    run(256, &bound_expand_plan(), 1)
}
