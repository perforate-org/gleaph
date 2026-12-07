//! ADR 0158: `gql_query_page` returns a query's rows a page at a time, each page resuming the
//! vertex scan after the cursor the previous page returned, through the Router and a Graph shard.

#![expect(
    clippy::expect_used,
    reason = "test helpers report a failure by panicking, as the test itself would"
)]

use gleaph_gql_ic::GqlWireRows;
use gleaph_graph_kernel::federation::RouterError;
use gleaph_pocket_ic_tests::{
    FederationEnv, create_vertex_property_index, ensure_property, ensure_vertex_label,
    gql_mutate_as_admin, gql_query_page_as_admin, install_federation,
    install_single_shard_federation,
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

/// Every page of `query`, each page's `(rank, title)` rows.
fn index_pages(env: &FederationEnv, query: &str) -> Vec<Vec<(i64, String)>> {
    let mut after = None;
    let mut pages = Vec::new();
    loop {
        let page = gql_query_page_as_admin(env, query, no_params(), after).expect("page");
        let rows = page.rows_blob.map_or_else(Vec::new, |blob| {
            GqlWireRows::decode_blob(&blob)
                .expect("decode rows")
                .rows
                .into_iter()
                .map(|row| {
                    let row = row.try_into_value_row().expect("value row");
                    match (row.get("rank"), row.get("title")) {
                        (Some(Value::Int64(rank)), Some(Value::Text(title))) => {
                            (*rank, title.clone())
                        }
                        other => panic!("rank and title columns: {other:?}"),
                    }
                })
                .collect()
        });
        pages.push(rows);
        match page.next_page {
            Some(cursor) => after = Some(cursor),
            None => return pages,
        }
        assert!(pages.len() <= 64, "paging must end");
    }
}

#[test]
fn an_index_anchored_query_pages_in_index_order() {
    let env = install_single_shard_federation();
    create_vertex_property_index(&env, "adr0158_rank", "PagedIdxDoc", "rank", "adr0158-index");
    let ranks: Vec<i64> = (0..30).map(|n| n * 7 % 13).collect();
    for (n, rank) in ranks.iter().enumerate() {
        gql_mutate_as_admin(
            &env,
            &format!("INSERT (:PagedIdxDoc {{title: 'doc {n}', rank: {rank}}})"),
            &format!("adr0158-idx-{n}"),
        );
    }
    gql_mutate_as_admin(
        &env,
        "INSERT (:PagedIdxOther {title: 'other', rank: 5})",
        "adr0158-idx-other",
    );

    let at_least_4: fn(i64) -> bool = |rank| rank >= 4;
    let is_5: fn(i64) -> bool = |rank| rank == 5;
    for (query, keep) in [
        (
            "MATCH (d:PagedIdxDoc) WHERE d.rank >= 4 RETURN d.rank AS rank, d.title AS title LIMIT 4",
            at_least_4,
        ),
        (
            "MATCH (d:PagedIdxDoc) WHERE d.rank = 5 RETURN d.rank AS rank, d.title AS title LIMIT 2",
            is_5,
        ),
    ] {
        let pages = index_pages(&env, query);
        let rows = pages.concat();
        let expected = ranks.iter().filter(|rank| keep(**rank)).count();
        assert_eq!(
            rows.len(),
            expected,
            "{query}: every document once: {pages:?}"
        );
        let mut titles: Vec<&String> = rows.iter().map(|(_, title)| title).collect();
        titles.sort();
        titles.dedup();
        assert_eq!(
            titles.len(),
            expected,
            "{query}: no document twice: {pages:?}"
        );
        // The index walk, not the vertex scan, ordered the rows.
        assert!(
            rows.windows(2).all(|pair| pair[0].0 <= pair[1].0),
            "{query}: rows in rank order: {pages:?}"
        );
    }
}
