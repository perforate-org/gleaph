//! ADR 0158: `gql_query_page` returns a query's rows a page at a time, each page resuming the
//! vertex scan after the cursor the previous page returned, through the Router and a Graph shard.

#![expect(
    clippy::expect_used,
    reason = "test helpers report a failure by panicking, as the test itself would"
)]

use gleaph_gql_ic::GqlWireRows;
use gleaph_graph_kernel::federation::RouterError;
use gleaph_pocket_ic_tests::{
    ensure_property, ensure_vertex_label, gql_mutate_as_admin, gql_query_page_as_admin,
    install_federation, install_single_shard_federation,
};
use leaph_gql::Value;

const DOCS: usize = 7;

fn no_params() -> Vec<u8> {
    gleaph_gql_ic::encode_gql_params_blob(Vec::new()).expect("no params")
}

fn titles(blob: Option<Vec<u8>>) -> Vec<String> {
    let Some(blob) = blob else {
        return Vec::new();
    };
    GqlWireRows::decode_blob(&blob)
        .expect("decode rows")
        .rows
        .into_iter()
        .map(|row| {
            match row
                .try_into_value_row()
                .expect("value row")
                .get("title")
                .cloned()
            {
                Some(Value::Text(title)) => title,
                other => panic!("title column: {other:?}"),
            }
        })
        .collect()
}

#[test]
fn pages_return_every_row_once_and_stop() {
    let env = install_single_shard_federation();
    for n in 0..DOCS {
        gql_mutate_as_admin(
            &env,
            &format!("INSERT (:PagedDoc {{title: 'doc {n}'}})"),
            &format!("adr0158-insert-{n}"),
        );
    }
    gql_mutate_as_admin(
        &env,
        "INSERT (:PagedOther {title: 'other'})",
        "adr0158-other",
    );

    let query = "MATCH (d:PagedDoc) RETURN d.title AS title LIMIT 3";
    let mut after = None;
    let mut pages = Vec::new();
    loop {
        let page = gql_query_page_as_admin(&env, query, no_params(), after).expect("page");
        pages.push(titles(page.rows_blob));
        match page.next_page {
            Some(cursor) => after = Some(cursor),
            None => break,
        }
        assert!(pages.len() <= DOCS, "paging must end");
    }
    let mut seen: Vec<String> = pages.concat();
    assert_eq!(seen.len(), DOCS, "every document once: {pages:?}");
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), DOCS, "no document twice: {pages:?}");
    assert_eq!(pages.first().map(Vec::len), Some(3));

    let refused = gql_query_page_as_admin(
        &env,
        "MATCH (d:PagedDoc) RETURN d.title AS title ORDER BY title LIMIT 3",
        no_params(),
        None,
    );
    assert!(
        matches!(&refused, Err(RouterError::NotImplemented(reason)) if reason.contains("cannot be paged")),
        "{refused:?}"
    );
}

#[test]
fn a_graph_on_several_shards_is_refused() {
    let env = install_federation();
    ensure_vertex_label(&env, "PagedDoc");
    ensure_property(&env, "title");
    let refused = gql_query_page_as_admin(
        &env,
        "MATCH (d:PagedDoc) RETURN d.title AS title LIMIT 3",
        no_params(),
        None,
    );
    assert!(
        matches!(&refused, Err(RouterError::NotImplemented(reason)) if reason.contains("one shard")),
        "{refused:?}"
    );
}
