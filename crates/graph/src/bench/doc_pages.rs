//! Pages of a 100k-vertex document scan, read the way `gleaph embed text --query` reads them:
//! with `LIMIT 64 OFFSET m`, which skips the earlier pages' rows again on every page, and as
//! paged reads (ADR 0158), which resume the scan where the previous page ended, and over one batch
//! of index postings the Router seeds (`index_batch`), as an index-anchored page does.

use super::{
    Expr, ExprKind, GqlExecutionContext, GraphStore, PhysicalPlan, PlanOp, Value, VertexId,
    black_box, execute_plan_query, params, plan, project, var,
};
use crate::gql_execution_context::{PageStart, ScanPosition};
use canbench_rs::bench;

const DOCS: u32 = 100_000;
const PAGE_ROWS: i64 = 64;
/// Postings the Router reads per index batch and seeds a page with.
const INDEX_BATCH: usize = 256;

fn lit_i64(value: i64) -> Expr {
    Expr::new(ExprKind::Literal(Value::Int64(value)))
}

/// `MATCH (d:BenchDocPage) RETURN ELEMENT_ID(d) AS id, d.body AS body LIMIT 64 [OFFSET m]`, as
/// the planner lays it out: the limit sits between the scan and the projection.
fn doc_page_plan(offset: Option<i64>) -> PhysicalPlan {
    plan(vec![
        PlanOp::NodeScan {
            variable: "d".into(),
            label: Some("BenchDocPage".into()),
            property_projection: None,
        },
        PlanOp::Limit {
            count: Some(lit_i64(PAGE_ROWS)),
            offset: offset.map(lit_i64),
        },
        PlanOp::Project {
            columns: vec![
                project(Expr::new(ExprKind::ElementId(Box::new(var("d")))), "id"),
                project(
                    Expr::new(ExprKind::PropertyAccess {
                        expr: Box::new(var("d")),
                        property: "body".into(),
                    }),
                    "body",
                ),
            ],
            distinct: false,
        },
    ])
}

/// [`doc_page_plan`] with a filter no document passes: a page ends at its vertex budget.
fn sparse_doc_page_plan() -> PhysicalPlan {
    let mut ops = doc_page_plan(None).ops().to_vec();
    ops.insert(
        1,
        PlanOp::PropertyFilter {
            predicates: vec![Expr::new(ExprKind::Compare {
                left: Box::new(Expr::new(ExprKind::PropertyAccess {
                    expr: Box::new(var("d")),
                    property: "body".into(),
                })),
                op: leaph_gql::ast::CmpOp::Eq,
                right: Box::new(Expr::new(ExprKind::Literal(Value::Text("none".into())))),
            })],
            stage: 0,
        },
    );
    plan(ops)
}

fn run(store: &GraphStore, plan: &PhysicalPlan, page: Option<PageStart>) {
    let result = pollster::block_on(execute_plan_query(
        store,
        plan,
        &params(),
        None,
        GqlExecutionContext {
            page,
            ..GqlExecutionContext::default()
        },
    ))
    .expect("doc page");
    assert_eq!(result.rows.len(), PAGE_ROWS as usize);
}

/// The first, middle and last page by `OFFSET` and by cursor: a cursor page costs the same
/// wherever it starts, an `OFFSET` page grows with the rows it skips.
#[bench(raw)]
fn bench_graph_doc_pages_100k() -> canbench_rs::BenchResult {
    let store = GraphStore::new();
    let mut docs: Vec<VertexId> = Vec::with_capacity(DOCS as usize);
    for i in 0..DOCS {
        docs.push(
            store
                .insert_vertex_named(
                    ["BenchDocPage"],
                    [("body", Value::Text(format!("document {i} body text")))],
                )
                .expect("doc"),
        );
    }
    let middle = DOCS as usize / 2;
    let last = DOCS as usize - PAGE_ROWS as usize;
    let offsets = [
        ("doc_page_offset_0", doc_page_plan(Some(0))),
        ("doc_page_offset_50k", doc_page_plan(Some(middle as i64))),
        ("doc_page_offset_99936", doc_page_plan(Some(last as i64))),
    ];
    let cursor_plan = doc_page_plan(None);
    // The page after `n` rows resumes after the `n`-th document's one row.
    let after = |n: usize| {
        PageStart::After(ScanPosition {
            anchor: docs[n - 1],
            rows: 1,
        })
    };
    let cursors = [
        ("doc_page_cursor_first", PageStart::First),
        ("doc_page_cursor_50k", after(middle)),
        ("doc_page_cursor_99936", after(last)),
    ];

    // An index page is seeded from the posting it ended on; the plan's anchor is the seeds.
    let index_batch = |n: usize| -> Vec<crate::plan::query::PlanRow> {
        docs[n.saturating_sub(1)..(n + INDEX_BATCH).min(docs.len())]
            .iter()
            .map(|doc| {
                crate::plan::query::PlanRow::single("d", crate::plan::PlanBinding::Vertex(*doc))
            })
            .collect()
    };
    let index_pages = [
        ("doc_page_index_batch_first", 1, PageStart::First),
        ("doc_page_index_batch_50k", middle, after(middle)),
        ("doc_page_index_batch_99936", last, after(last)),
    ];

    let sparse_plan = sparse_doc_page_plan();

    canbench_rs::bench_fn(|| {
        for (scope, plan) in &offsets {
            let _scope = canbench_rs::bench_scope(scope);
            run(black_box(&store), black_box(plan), None);
        }
        for (scope, start) in cursors {
            let _scope = canbench_rs::bench_scope(scope);
            run(black_box(&store), black_box(&cursor_plan), Some(start));
        }
        {
            // A page whose filter nothing passes scans its vertex budget and ends empty.
            let _scope = canbench_rs::bench_scope("doc_page_sparse_budget");
            let outcome =
                pollster::block_on(crate::plan::execute_plan_query_bindings_with_outcome(
                    black_box(&store),
                    crate::plan::seed_anchor::SeededPlan::plain(
                        sparse_plan.ops(),
                        vec![crate::plan::empty_row_for_plan(&sparse_plan)],
                    ),
                    &params(),
                    None,
                    GqlExecutionContext {
                        page: Some(PageStart::First),
                        ..GqlExecutionContext::default()
                    },
                ))
                .expect("sparse page");
            assert!(outcome.rows.is_empty() && outcome.next_page.is_some());
        }
        for (scope, n, start) in &index_pages {
            let seeds = index_batch(*n);
            let _scope = canbench_rs::bench_scope(scope);
            let outcome =
                pollster::block_on(crate::plan::execute_plan_query_bindings_with_outcome(
                    black_box(&store),
                    crate::plan::seed_anchor::SeededPlan::router_seed(cursor_plan.ops(), seeds),
                    &params(),
                    None,
                    GqlExecutionContext {
                        page: Some(*start),
                        ..GqlExecutionContext::default()
                    },
                ))
                .expect("index page");
            assert_eq!(outcome.rows.len(), PAGE_ROWS as usize);
        }
    })
}
