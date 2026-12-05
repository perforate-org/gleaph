//! Lightweight PocketIC smoke checks for the local developer loop.
//!
//! Keep this target intentionally small: one PocketIC server, one two-shard
//! federation install, and a representative Router -> Index -> Graph query.
//! Detailed failure-mode, upgrade, timer, recovery, and vector coverage stays
//! in the full integration suite.

use gleaph_pocket_ic_tests::{
    check_registry_invariants, create_vertex_property_index,
    e2e_insert_vertex_with_label_and_property, ensure_property, ensure_vertex_label,
    gql_query_as_admin, install_federation,
};

#[test]
fn smoke_router_registry_index_and_gql_dispatch() {
    let env = install_federation();

    check_registry_invariants(&env).expect("fresh two-shard registry must be consistent");

    let person = ensure_vertex_label(&env, "Person");
    let age = ensure_property(&env, "age");
    create_vertex_property_index(
        &env,
        "smoke_vertex_age",
        "Person",
        "age",
        "smoke_router_registry_index_and_gql_dispatch_create_index",
    );
    // The pattern names `:Person`, so the seed carries that label: the property index answers
    // every label and the planner keeps the label as a filter on the anchor.
    let _ = e2e_insert_vertex_with_label_and_property(
        &env,
        env.graph_source,
        person.raw(),
        age.raw(),
        5,
    );

    let result = gql_query_as_admin(&env, "MATCH (n:Person {age: 5}) RETURN n");
    assert_eq!(
        result.row_count, 1,
        "indexed GQL dispatch should find the seeded vertex"
    );
}
