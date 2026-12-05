//! SQL lowered by `leaph-sql` runs on the graph executor: subqueries become inline calls
//! (`DELETE` is tested in `gql_run`, which runs a statement's reads and writes together).

use super::test_support::*;
use leaph_gql::Value;
use leaph_gql_planner::plan::PhysicalPlan;

fn sql_plan(sql: &str) -> PhysicalPlan {
    leaph_sql::plan(sql, &leaph_gql::type_check::NoSchema, None)
        .unwrap_or_else(|err| panic!("{sql}: {err}"))
}

/// The `name` column of every row `sql` returns, sorted.
fn names(store: &GraphStore, sql: &str) -> Vec<String> {
    let result = store
        .execute_plan_query(&sql_plan(sql), &params(), GqlExecutionContext::default())
        .unwrap_or_else(|err| panic!("{sql}: {err:?}"));
    let mut names: Vec<String> = result
        .rows
        .iter()
        .map(|row| match row.get("name") {
            Some(Value::Text(name)) => name.clone(),
            other => panic!("{sql}: name is {other:?}"),
        })
        .collect();
    names.sort();
    names
}

/// People in cities; only Tokyo is big.
fn people() -> GraphStore {
    let store = GraphStore::new();
    for (name, city) in [("ann", "Tokyo"), ("bob", "Osaka"), ("cid", "Nara")] {
        store
            .insert_vertex_named(
                ["SqlPerson"],
                [
                    ("name", Value::Text(name.into())),
                    ("city", Value::Text(city.into())),
                ],
            )
            .expect("insert person");
    }
    for (name, big) in [("Tokyo", true), ("Osaka", false)] {
        store
            .insert_vertex_named(
                ["SqlCity"],
                [
                    ("name", Value::Text(name.into())),
                    ("big", Value::Bool(big)),
                ],
            )
            .expect("insert city");
    }
    store
}

#[test]
fn exists_and_in_subqueries_filter_rows() {
    let store = people();
    assert_eq!(
        names(
            &store,
            "SELECT p.name FROM \"SqlPerson\" AS p \
             WHERE EXISTS (SELECT 1 FROM \"SqlCity\" AS c WHERE c.name = p.city)",
        ),
        ["ann", "bob"]
    );
    assert_eq!(
        names(
            &store,
            "SELECT p.name FROM \"SqlPerson\" AS p \
             WHERE p.city IN (SELECT c.name FROM \"SqlCity\" AS c WHERE c.big)",
        ),
        ["ann"]
    );
    assert_eq!(
        names(
            &store,
            "SELECT p.name FROM \"SqlPerson\" AS p \
             WHERE p.city NOT IN (SELECT c.name FROM \"SqlCity\" AS c)",
        ),
        ["cid"]
    );
}

#[test]
fn scalar_subquery_is_null_without_a_row() {
    let store = people();
    let sql = "SELECT p.name, \
               (SELECT count(*) FROM \"SqlCity\" AS c WHERE c.name = p.city) AS cities, \
               (SELECT c.big FROM \"SqlCity\" AS c WHERE c.name = p.city LIMIT 1) AS big \
               FROM \"SqlPerson\" AS p";
    let result = store
        .execute_plan_query(&sql_plan(sql), &params(), GqlExecutionContext::default())
        .expect("scalar subqueries");
    let mut rows: Vec<(String, Option<Value>, Option<Value>)> = result
        .rows
        .iter()
        .map(|row| {
            let Some(Value::Text(name)) = row.get("name") else {
                panic!("name: {row:?}");
            };
            (
                name.clone(),
                row.get("cities").cloned(),
                row.get("big").cloned(),
            )
        })
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let count = |value: i64| Some(Value::Int64(value));
    assert_eq!(rows[0], ("ann".into(), count(1), Some(Value::Bool(true))));
    assert_eq!(rows[1], ("bob".into(), count(1), Some(Value::Bool(false))));
    assert_eq!(rows[2], ("cid".into(), count(0), Some(Value::Null)));
}
