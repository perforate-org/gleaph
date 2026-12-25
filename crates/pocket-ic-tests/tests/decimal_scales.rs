//! `PocketIC` coverage for the digits that a result's columns of decimals are written with: the
//! Router reads them from the graph type and names them beside the rows, for ad-hoc GQL and SQL
//! and for prepared queries.

#![expect(
    clippy::expect_used,
    reason = "test helpers report a failure by panicking, as the test itself would"
)]

use candid::{Decode, Encode};
use gleaph_gql_ic::GqlWireRows;
use gleaph_gql_ic::wire::encode_gql_params_blob;
use gleaph_gql_ic_wire::DecimalScale;
use gleaph_graph_kernel::federation::RouterError;
use gleaph_graph_kernel::plan_exec::{GqlQueryResult, ReadMode};
use gleaph_pocket_ic_tests::{
    FederationEnv, gql_mutate_as_admin, gql_query_as_admin, install_single_shard_federation,
    prepare_as_admin, prepared_query_with_params_as,
};

/// Each value of the one row of `result` as its column writes it: `name=value`, by the name.
fn texts(result: &GqlQueryResult) -> Vec<String> {
    let blob = result.rows_blob.as_deref().expect("rows blob");
    let wire = GqlWireRows::decode_blob(blob).expect("decode rows");
    let scales = result.decimal_scales.as_deref().unwrap_or_default();
    let [row] = <[_; 1]>::try_from(wire.rows).expect("one row");
    let mut texts: Vec<String> = row
        .columns
        .into_iter()
        .map(|(column, value)| {
            let text = DecimalScale::shown(scales, &column, &value)
                .unwrap_or_else(|| value.try_into_gql_value().expect("a GQL value").to_string());
            format!("{column}={text}")
        })
        .collect();
    texts.sort();
    texts
}

fn sql_query_as_admin(env: &FederationEnv, query: &str) -> GqlQueryResult {
    let arguments = Encode!(&query.to_owned(), &Vec::<u8>::new(), &ReadMode::Eventual)
        .expect("encode sql_query");
    let bytes = env
        .pic
        .query_call(env.router, env.admin, "sql_query", arguments)
        .expect("sql_query");
    Decode!(&bytes, Result<GqlQueryResult, RouterError>)
        .expect("decode sql_query")
        .expect("sql_query answers")
}

#[test]
fn declared_columns_and_what_is_reckoned_from_them_name_their_digits() {
    let env = install_single_shard_federation();
    gql_mutate_as_admin(
        &env,
        "CREATE GRAPH TYPE IF NOT EXISTS shop_type { NODE Item LABEL Item \
         { name STRING, price DECIMAL(10, 2), qty INT64, loose DECIMAL } } \
         NEXT CREATE GRAPH IF NOT EXISTS gleaph.pocket_ic TYPED shop_type",
        "decimal_scales_schema",
    );
    gql_mutate_as_admin(
        &env,
        "INSERT (:Item {name: 'pen', price: 2.50M, qty: 3, loose: 1.50M})",
        "decimal_scales_item",
    );

    // A column without a name of its own has one in the rows, too, and it is the same.
    let plain = gql_query_as_admin(
        &env,
        "MATCH (i:Item) RETURN i.price, i.price * i.qty AS total, i.loose AS loose, i.qty AS qty",
    );
    assert_eq!(
        texts(&plain),
        ["i.price=2.50", "loose=1.5", "qty=3", "total=7.50"]
    );

    let sum = "MATCH (i:Item) RETURN SUM(i.price) AS total, i.price / 2 AS half";
    let sum = gql_query_as_admin(&env, &format!("{sum} GROUP BY i.price"));
    assert_eq!(texts(&sum), ["half=1.25", "total=2.50"]);

    let sql = sql_query_as_admin(
        &env,
        "SELECT i.price, SUM(i.qty) AS n FROM Item i GROUP BY i.price",
    );
    assert_eq!(texts(&sql), ["n=3", "price=2.50"]);

    prepare_as_admin(&env, "item-price", "MATCH (i:Item) RETURN i.price AS price");
    let no_parameters = encode_gql_params_blob(Vec::new()).expect("params");
    let prepared = prepared_query_with_params_as(&env, env.admin, "item-price", no_parameters);
    assert_eq!(texts(&prepared), ["price=2.50"]);

    // Nothing to name, nothing on the wire.
    let count = gql_query_as_admin(&env, "MATCH (i:Item) RETURN i.qty AS qty");
    assert_eq!(count.decimal_scales, None);
}

/// The literal `2.50` is a float: the declared type makes it a decimal, however it is written.
#[test]
fn a_write_keeps_its_numbers_as_the_declared_type() {
    let env = install_single_shard_federation();
    gql_mutate_as_admin(
        &env,
        "CREATE GRAPH TYPE IF NOT EXISTS shop_type { NODE Item LABEL Item \
         { name STRING, price DECIMAL(10, 2) }, \
         DIRECTED EDGE Sold LABEL Sold { price DECIMAL(10, 2) } CONNECTING (Item -> Item) } \
         NEXT CREATE GRAPH IF NOT EXISTS gleaph.pocket_ic TYPED shop_type",
        "kept_numbers_schema",
    );
    let price = || {
        let read = "MATCH (i:Item)-[s:Sold]->(i) RETURN i.price, s.price AS sold";
        texts(&gql_query_as_admin(&env, read))
    };
    let write = |gql: &str, id: &str| {
        gql_mutate_as_admin(&env, gql, id);
    };

    write(
        "INSERT (i:Item {name: 'pen', price: 2.50})-[:Sold {price: 0.1}]->(i)",
        "kept_numbers_insert",
    );
    assert_eq!(price(), ["i.price=2.50", "sold=0.10"]);

    // No label is named, so only the shard knows what the vertex declares.
    write(
        "MATCH (i {name: 'pen'})-[s]->() SET i.price = 3, s.price = 1.005",
        "kept_numbers_set",
    );
    assert_eq!(price(), ["i.price=3.00", "sold=1.01"]);

    write(
        "MATCH (i:Item) SET i = {name: 'pen', price: 4.5}",
        "kept_numbers_replace",
    );
    assert_eq!(price(), ["i.price=4.50", "sold=1.01"]);
}
