use gleaph_gql_ic_wire::GqlWireRow;
use leaph_gql::type_check::NoSchema;

use super::*;

fn plan(query: &str) -> PhysicalPlan {
    let program = leaph_gql::parser::parse(query).expect("parse");
    let block = program
        .transaction_activity
        .as_ref()
        .and_then(|tx| tx.body.clone())
        .expect("block");
    let stats = crate::index_catalog::graph_stats_for(GraphId::from_raw(0));
    crate::gql::build_router_block_plan(&block, &NoSchema, &stats).expect("plan")
}

fn final_columns(plan: &PhysicalPlan) -> Vec<ProjectColumn> {
    plan.ops()
        .iter()
        .rev()
        .find_map(|op| match op {
            PlanOp::Project { columns, .. } => Some(columns.clone()),
            _ => None,
        })
        .expect("a projection")
}

#[test]
fn strip_projects_the_property_under_the_call_alias() {
    let planned = plan(
        "MATCH (d:Doc) RETURN d.title AS title, text_snippet(d.body, $q, 80) AS s, \
         text_highlights(d.body, 'rust') AS h LIMIT 10",
    );
    let (stripped, marked) = Marked::strip(&planned).expect("strip");
    assert_eq!(
        marked.columns,
        vec![
            MarkedColumn {
                alias: "s".into(),
                variable: "d".into(),
                property: "body".into(),
                query: match &final_columns(&planned)[1].expr.kind {
                    ExprKind::FunctionCall { args, .. } => args[1].clone(),
                    other => panic!("not a call: {other:?}"),
                },
                shape: Shape::Snippet { chars: 80 },
            },
            MarkedColumn {
                alias: "h".into(),
                variable: "d".into(),
                property: "body".into(),
                query: match &final_columns(&planned)[2].expr.kind {
                    ExprKind::FunctionCall { args, .. } => args[1].clone(),
                    other => panic!("not a call: {other:?}"),
                },
                shape: Shape::Highlights,
            },
        ]
    );
    let columns = final_columns(&stripped);
    assert_eq!(
        columns[0].expr,
        final_columns(&planned)[0].expr,
        "other columns stay"
    );
    for column in &columns[1..] {
        assert!(
            matches!(&column.expr.kind, ExprKind::PropertyAccess { property, .. } if property == "body"),
            "{column:?}"
        );
    }
    assert_eq!(
        variable_label(&stripped, "d").as_deref(),
        Some("Doc"),
        "the label names the TEXT index"
    );
}

#[test]
fn strip_leaves_a_plan_without_calls_as_it_was() {
    let planned = plan("MATCH (d:Doc) RETURN d.body AS b");
    let (stripped, marked) = Marked::strip(&planned).expect("strip");
    assert!(marked.is_empty());
    assert_eq!(
        format!("{:?}", stripped.ops()),
        format!("{:?}", planned.ops())
    );
}

#[test]
fn strip_defaults_and_clamps_the_snippet_length() {
    let (_, marked) =
        Marked::strip(&plan("MATCH (d:Doc) RETURN text_snippet(d.body, 'x') AS s")).expect("strip");
    assert_eq!(marked.columns[0].shape, Shape::Snippet { chars: 160 });
    let (_, marked) = Marked::strip(&plan(
        "MATCH (d:Doc) RETURN text_snippet(d.body, 'x', 100000) AS s",
    ))
    .expect("strip");
    assert_eq!(
        marked.columns[0].shape,
        Shape::Snippet {
            chars: MAX_SNIPPET_CHARS
        }
    );
}

#[test]
fn strip_refuses_calls_it_cannot_answer() {
    for (query, why) in [
        (
            "MATCH (d:Doc) RETURN text_snippet(d.body, 'x')",
            "needs an alias",
        ),
        (
            "MATCH (d:Doc) RETURN upper(text_snippet(d.body, 'x')) AS s",
            "whole projected expression",
        ),
        (
            "MATCH (d:Doc) RETURN text_snippet('literal', 'x') AS s",
            "`<variable>.<property>`",
        ),
        (
            "MATCH (d:Doc) RETURN text_snippet(d.body, d.title) AS s",
            "string literal or parameter",
        ),
        (
            "MATCH (d:Doc) RETURN text_snippet(d.body, 'x', 0) AS s",
            "positive integer literal",
        ),
        (
            "MATCH (d:Doc) RETURN text_highlights(d.body, 'x', 3) AS h",
            "expects (v.property, query)",
        ),
        (
            "MATCH (d:Doc) RETURN d, text_snippet(d.body, 'x') AS s NEXT RETURN s",
            "final RETURN",
        ),
    ] {
        let error = Marked::strip(&plan(query)).expect_err(query);
        assert!(error.to_string().contains(why), "{query}: {error}");
    }
}

#[test]
fn queries_resolve_from_literals_and_parameters() {
    let params = BTreeMap::from([
        ("q".to_owned(), leaph_gql::Value::Text("rust".into())),
        ("n".to_owned(), leaph_gql::Value::Int64(1)),
    ]);
    let literal = Expr::new(ExprKind::Literal(leaph_gql::Value::Text("graph".into())));
    assert_eq!(resolve_query(&literal, &params).expect("literal"), "graph");
    let named = |name: &str| Expr::new(ExprKind::Parameter(name.to_owned()));
    assert_eq!(resolve_query(&named("q"), &params).expect("param"), "rust");
    assert!(resolve_query(&named("n"), &params).is_err());
    assert!(resolve_query(&named("missing"), &params).is_err());
}

#[test]
fn answers_replace_text_values_and_null_the_rest() {
    let mut rows = GqlWireRows {
        rows: vec![
            GqlWireRow {
                columns: vec![("s".into(), GqlWireValue::Text("hello".into()))],
            },
            GqlWireRow {
                columns: vec![("s".into(), GqlWireValue::Int64(3))],
            },
        ],
    };
    assert_eq!(
        column_values(&rows, "s"),
        vec![Some("hello".to_owned()), None]
    );
    let snippet = snippet_value(TextSnippet {
        text: "hello".into(),
        highlights: vec![CharSpan { start: 0, end: 5 }],
    });
    put_answers(&mut rows, "s", vec![snippet.clone(), GqlWireValue::Null]);
    assert_eq!(rows.rows[0].columns[0].1, snippet);
    assert_eq!(rows.rows[1].columns[0].1, GqlWireValue::Null);
    assert_eq!(
        snippet,
        GqlWireValue::Record(vec![
            ("text".into(), GqlWireValue::Text("hello".into())),
            (
                "highlights".into(),
                GqlWireValue::List(vec![GqlWireValue::List(vec![
                    GqlWireValue::Int64(0),
                    GqlWireValue::Int64(5)
                ])])
            ),
        ])
    );
}

#[test]
fn batches_stay_under_the_call_limit() {
    let half = "a".repeat(MAX_SNIPPET_CALL_BYTES / 2);
    let small = "b".to_owned();
    let texts = vec![&half, &half, &small, &half];
    let cut = batches(&texts);
    assert_eq!(
        cut.iter().map(|batch| batch.len()).collect::<Vec<_>>(),
        vec![2, 2]
    );
    assert!(batches(&[]).is_empty());
}
