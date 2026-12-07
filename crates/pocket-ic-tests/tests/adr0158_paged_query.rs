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
    gql_mutate_as_admin, gql_query_as_admin, gql_query_page_as_admin, install_federation,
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

/// Which documents a case returns, from each one's rank and whether its kind is 'a'.
type Keep = fn(&(i64, bool)) -> bool;
/// The key the rows of a case come in, from a `(rank, title)` row.
type OrderKey = fn(&(i64, String)) -> i64;

#[test]
fn an_index_anchored_query_pages_in_index_order() {
    let env = install_single_shard_federation();
    create_vertex_property_index(&env, "adr0158_rank", "PagedIdxDoc", "rank", "adr0158-index");
    create_vertex_property_index(&env, "adr0158_kind", "PagedIdxDoc", "kind", "adr0158-kind");
    // Each document's rank, and whether its kind is 'a' (the others are 'b').
    let docs: Vec<(i64, bool)> = (0..30).map(|n| (n * 7 % 13, n % 3 == 0)).collect();
    for (n, (rank, kind_a)) in docs.iter().enumerate() {
        let kind = if *kind_a { "a" } else { "b" };
        gql_mutate_as_admin(
            &env,
            &format!("INSERT (:PagedIdxDoc {{title: 'doc {n}', rank: {rank}, kind: '{kind}'}})"),
            &format!("adr0158-idx-{n}"),
        );
    }
    gql_mutate_as_admin(
        &env,
        "INSERT (:PagedIdxOther {title: 'other', rank: 5, kind: 'a'})",
        "adr0158-idx-other",
    );

    // What the walk the Router follows orders the rows by: the rank index's key, or vertex order
    // within one indexed value (`doc N` was inserted N-th).
    let by_rank: OrderKey = |(rank, _)| *rank;
    let by_insertion: OrderKey = |(_, title)| {
        title
            .trim_start_matches("doc ")
            .parse()
            .expect("doc number")
    };
    // An OR walks each arm in turn and skips what an earlier arm read: a vertex both arms match
    // comes in the first arm's walk.
    let rank_or_insertion: OrderKey = |(rank, title)| {
        if *rank >= 10 {
            *rank
        } else {
            100 + title
                .trim_start_matches("doc ")
                .parse::<i64>()
                .expect("doc number")
        }
    };
    let cases: [(&str, Keep, OrderKey); 8] = [
        (
            "MATCH (d:PagedIdxDoc) WHERE d.rank >= 4 RETURN d.rank AS rank, d.title AS title LIMIT 4",
            |(rank, _)| *rank >= 4,
            by_rank,
        ),
        (
            "MATCH (d:PagedIdxDoc) WHERE d.rank = 5 RETURN d.rank AS rank, d.title AS title LIMIT 2",
            |(rank, _)| *rank == 5,
            by_insertion,
        ),
        (
            "MATCH (d:PagedIdxDoc) WHERE d.rank IN [9, 1, 5] RETURN d.rank AS rank, d.title AS title LIMIT 2",
            |(rank, _)| [1, 5, 9].contains(rank),
            by_rank,
        ),
        (
            "MATCH (d:PagedIdxDoc) WHERE d.rank = 5 AND d.kind = 'a' RETURN d.rank AS rank, d.title AS title LIMIT 1",
            |(rank, kind_a)| *rank == 5 && *kind_a,
            by_insertion,
        ),
        (
            "MATCH (d:PagedIdxDoc) WHERE d.rank >= 4 AND d.kind = 'a' RETURN d.rank AS rank, d.title AS title LIMIT 3",
            |(rank, kind_a)| *rank >= 4 && *kind_a,
            // The planner walks the equality and filters the range.
            by_insertion,
        ),
        (
            "MATCH (d:PagedIdxDoc) WHERE d.rank >= 10 OR d.rank >= 8 RETURN d.rank AS rank, d.title AS title LIMIT 3",
            |(rank, _)| *rank >= 8,
            |(rank, _)| if *rank >= 10 { *rank } else { 100 + *rank },
        ),
        (
            "MATCH (d:PagedIdxDoc) WHERE d.rank >= 10 OR d.kind = 'a' RETURN d.rank AS rank, d.title AS title LIMIT 2",
            |(rank, kind_a)| *rank >= 10 || *kind_a,
            rank_or_insertion,
        ),
        (
            "MATCH (d:PagedIdxDoc) WHERE d.rank = 99 OR (d.kind = 'a' AND d.rank < 3) RETURN d.rank AS rank, d.title AS title LIMIT 2",
            |(rank, kind_a)| *kind_a && *rank < 3,
            // The first arm finds nothing; the second walks the kind index.
            by_insertion,
        ),
    ];
    for (query, keep, order_key) in cases {
        assert_pages_every_document_once(&env, &docs, query, keep, order_key);
    }
}

/// `query` pages every document `keep` selects once, in the walk order `order_key` gives, and
/// returns the same number of documents read whole.
fn assert_pages_every_document_once(
    env: &FederationEnv,
    docs: &[(i64, bool)],
    query: &str,
    keep: Keep,
    order_key: OrderKey,
) {
    let expected = docs.iter().filter(|doc| keep(doc)).count();
    let pages = index_pages(env, query);
    let rows = pages.concat();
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
    // The index walk ordered the rows.
    assert!(
        rows.windows(2)
            .all(|pair| matches!(pair, [a, b] if order_key(a) <= order_key(b))),
        "{query}: rows in walk order: {pages:?}"
    );
    // Read whole, the query returns the same documents once each.
    let whole = query
        .trim_end_matches(char::is_numeric)
        .trim_end_matches(" LIMIT ");
    let result = gql_query_as_admin(env, whole);
    let whole_rows = result.rows_blob.map_or(0, |blob| {
        GqlWireRows::decode_blob(&blob)
            .expect("decode rows")
            .rows
            .len()
    });
    assert_eq!(whole_rows, expected, "{whole}");
}
