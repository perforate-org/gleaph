//! PocketIC: router `gql_query` composite path (parse → plan → graph dispatch).
//!
//! Covers single-shard `NodeScan`, index-seeded property equality, `ELEMENT_ID` rows, and
//! multi-shard router index lookup with per-shard `seed_bindings_blob` fan-out.

#![expect(
    clippy::expect_used,
    reason = "test helpers report a failure by panicking, as the test itself would"
)]
#![cfg_attr(
    test,
    expect(
        clippy::items_after_statements,
        clippy::too_many_lines,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

use gleaph_gql_ic::GqlWireRows;
use gleaph_graph_kernel::federation::{ElementIdEncodingKey, GlobalVertexId};
use gleaph_graph_kernel::path::{GraphPathEdgeId, GraphPathVertexId};
use gleaph_pocket_ic_tests::{
    DEST_SHARD, SOURCE_SHARD, create_directed_edge_property_index, create_edge_property_index,
    create_undirected_edge_property_index, create_vertex_property_index,
    drop_vertex_property_index, e2e_insert_directed_edge_with_property,
    e2e_insert_undirected_edge_with_property, e2e_insert_vertex, e2e_insert_vertex_with_label,
    e2e_insert_vertex_with_label_and_property, e2e_insert_vertex_with_label_and_text_property,
    e2e_insert_vertex_with_property, e2e_insert_vertex_with_two_properties, ensure_edge_label,
    ensure_property, ensure_vertex_label, gql_mutate_as_admin, gql_mutate_as_admin_expect_err,
    gql_mutate_result_as_admin, gql_query_as_admin, gql_query_as_admin_expect_err,
    gql_query_as_admin_with_read_mode, graph_index_pending_min_mutation_id, install_federation,
    install_single_shard_federation, mutation_status_as_admin, run_router_recovery_timer,
    start_graph_shard, stop_graph_shard, test_inject_projection_pending_saga,
};
use leaph_gql::Value;

const INDEX_VERTEX_LABEL: &str = "Person";
const INDEX_AGE_NAME: &str = "pocket_ic_vertex_age";
const INDEX_SCORE_NAME: &str = "pocket_ic_vertex_score";
const INDEX_EDGE_LABEL: &str = "KNOWS";
// Federated vertex-index lifecycle fixtures (plan 0032).
const FEDERATED_VERTEX_LIFECYCLE_LABEL: &str = "Person";
const FEDERATED_VERTEX_LIFECYCLE_AGE: &str = "pocket_ic_federated_lifecycle_vertex_age";
const FEDERATED_VERTEX_LIFECYCLE_SCORE: &str = "pocket_ic_federated_lifecycle_vertex_score";
const FEDERATED_VERTEX_LIFECYCLE_HIT_AGE: i64 = 3000;
const FEDERATED_VERTEX_LIFECYCLE_MERGE_AGE: i64 = 500;
const FEDERATED_VERTEX_LIFECYCLE_INTERSECTION_AGE: i64 = 600;
const FEDERATED_VERTEX_LIFECYCLE_INTERSECTION_SCORE: i64 = 7000;

// Federated edge-index lifecycle fixtures (plan 0032).
const FEDERATED_EDGE_LIFECYCLE_LABEL_UNDIR: &str = "FederatedLifecycleKnowsUndir";
const FEDERATED_EDGE_LIFECYCLE_LABEL_RIGHT: &str = "FederatedLifecycleKnowsRight";
const FEDERATED_EDGE_LIFECYCLE_LABEL_DROP: &str = "FederatedLifecycleKnowsDrop";
const FEDERATED_EDGE_LIFECYCLE_WEIGHT_UNDIR: &str =
    "pocket_ic_federated_lifecycle_edge_weight_undir";
const FEDERATED_EDGE_LIFECYCLE_WEIGHT_RIGHT: &str =
    "pocket_ic_federated_lifecycle_edge_weight_right";
const FEDERATED_EDGE_LIFECYCLE_WEIGHT_DROP: &str = "pocket_ic_federated_lifecycle_edge_weight_drop";
const FEDERATED_EDGE_LIFECYCLE_WEIGHT_VALUE_UNDIR: i64 = 500;
const FEDERATED_EDGE_LIFECYCLE_WEIGHT_VALUE_RIGHT: i64 = 600;
const FEDERATED_EDGE_LIFECYCLE_WEIGHT_VALUE_DROP: i64 = 700;
const LIFECYCLE_EDGE_LABEL_GENERIC: &str = "LifecycleKnowsGeneric";
const LIFECYCLE_EDGE_LABEL_RIGHT: &str = "LifecycleKnowsRight";
const LIFECYCLE_EDGE_LABEL_UNDIR: &str = "LifecycleKnowsUndir";
const LIFECYCLE_EDGE_WEIGHT_NAME: &str = "pocket_ic_lifecycle_edge_weight";
const LIFECYCLE_EDGE_WEIGHT_RIGHT_NAME: &str = "pocket_ic_lifecycle_edge_weight_right";
const LIFECYCLE_EDGE_WEIGHT_UNDIR_NAME: &str = "pocket_ic_lifecycle_edge_weight_undir";

/// Consolidated lifecycle for the three former single-shard identity contracts:
///
/// 1. `router_gql_query_node_scan_on_single_shard`
/// 2. `standalone_e2e_insert_assigns_global_id`
/// 3. `standalone_gql_query_returns_element_id_bytes`
///
/// One fresh PocketIC federation, one inserted vertex, and three exact assertions:
/// `NodeScan` returns one row; `GlobalVertexId` matches `(SOURCE_SHARD, local_vertex_id)`;
/// `ELEMENT_ID(n)` bytes decode through the Router graph encoding key to that exact global id.
#[test]
fn single_shard_identity_lifecycle() {
    let env = install_single_shard_federation();
    let inserted = e2e_insert_vertex(&env, env.graph_source);

    let scan = gql_query_as_admin(&env, "MATCH (n) RETURN n");
    assert_eq!(
        scan.row_count, 1,
        "NodeScan over the one-vertex fixture should return exactly one row"
    );

    assert_eq!(inserted.global_vertex_id.shard_id, SOURCE_SHARD);
    assert_eq!(
        inserted.global_vertex_id.local_vertex_id,
        inserted.local_vertex_id
    );
    let expected_id = GlobalVertexId::new(SOURCE_SHARD, inserted.local_vertex_id.into());
    assert_eq!(inserted.global_vertex_id, expected_id);

    let element_id = gql_query_as_admin(&env, "MATCH (n) RETURN ELEMENT_ID(n) AS id");
    assert_eq!(
        element_id.row_count, 1,
        "ELEMENT_ID projection should return one row"
    );
    let encoding_key = gleaph_pocket_ic_tests::graph_element_id_encoding_key(
        &env.pic,
        env.admin,
        env.router,
        gleaph_pocket_ic_tests::GRAPH_NAME,
    );
    let id_bytes = gleaph_pocket_ic_tests::element_id_bytes_from_gql_result(&element_id, "id");
    let decoded = GraphPathVertexId::try_from_slice(id_bytes.as_ref())
        .expect("decode vertex ELEMENT_ID bytes")
        .decode_global(&encoding_key);
    assert_eq!(
        decoded, inserted.global_vertex_id,
        "ELEMENT_ID bytes should decode to the inserted vertex's global id"
    );
}

/// Consolidated lifecycle for the five former standalone vertex-index contracts:
///
/// 1. `standalone_gql_query_index_seeded_property_eq`
/// 2. `standalone_gql_query_index_intersection_two_properties`
/// 3. `standalone_drop_index_property_eq_still_queries_via_scan`
/// 4. `drop_index_if_exists_is_idempotent`
/// 5. `drop_index_without_if_exists_errors_when_missing`
///
/// State machine: absent -> created -> indexed equality -> two-index intersection ->
/// dropped -> scan fallback -> idempotent IF EXISTS drop -> missing DROP error.
#[test]
fn single_shard_vertex_index_lifecycle() {
    let env = install_single_shard_federation();
    let age = ensure_property(&env, "age");
    let score = ensure_property(&env, "score");

    // Unique seed values isolate each contract within the shared environment.
    const EQUALITY_AGE: i64 = 1000;
    const INTERSECTION_AGE: i64 = 500;
    const INTERSECTION_SCORE: i64 = 6000;

    // Create both indexes up front so every later insert is posted.
    create_vertex_property_index(
        &env,
        INDEX_AGE_NAME,
        INDEX_VERTEX_LABEL,
        "age",
        "lifecycle_create_age",
    );
    create_vertex_property_index(
        &env,
        INDEX_SCORE_NAME,
        INDEX_VERTEX_LABEL,
        "score",
        "lifecycle_create_score",
    );

    let _ = e2e_insert_vertex_with_property(&env, env.graph_source, age.raw(), EQUALITY_AGE);
    assert_indexed_equality_lookup(
        &env,
        "age",
        EQUALITY_AGE,
        "former: standalone_gql_query_index_seeded_property_eq",
    );

    let _ = e2e_insert_vertex_with_two_properties(
        &env,
        env.graph_source,
        age.raw(),
        INTERSECTION_AGE,
        score.raw(),
        INTERSECTION_SCORE,
    );
    let _ = e2e_insert_vertex_with_property(&env, env.graph_source, age.raw(), INTERSECTION_AGE);

    assert_indexed_intersection(
        &env,
        "age",
        INTERSECTION_AGE,
        "score",
        INTERSECTION_SCORE,
        "former: standalone_gql_query_index_intersection_two_properties",
    );

    // Drop the age index; canonical data must survive and scan fallback must answer.
    drop_vertex_property_index(&env, INDEX_AGE_NAME, true, "lifecycle_drop_age");

    assert_scan_fallback_after_drop(
        &env,
        "age",
        EQUALITY_AGE,
        3,
        "former: standalone_drop_index_property_eq_still_queries_via_scan",
    );

    // Idempotent DROP ... IF EXISTS on an already absent index succeeds.
    drop_vertex_property_index(
        &env,
        INDEX_AGE_NAME,
        true,
        "lifecycle_drop_age_if_exists_again",
    );

    // Bare DROP on a missing index returns NotFound.
    assert_missing_index_drop_error(&env);
}

/// Normal `MATCH` planning must select the active vertex range index for one-sided
/// and two-sided range predicates (GAP-2026-07-29-002). Exact per-age membership
/// proves index-backed range execution end to end; the residual filter is what keeps
/// any cross-type overscan harmless.
#[test]
fn single_shard_vertex_index_match_range() {
    let env = install_single_shard_federation();
    let age = ensure_property(&env, "age");

    // Create before inserts so every vertex is posted into the range index.
    create_vertex_property_index(
        &env,
        INDEX_AGE_NAME,
        INDEX_VERTEX_LABEL,
        "age",
        "match_range_create_age",
    );

    const AGE_A: i64 = 10;
    const AGE_B: i64 = 20;
    const AGE_C: i64 = 30;
    const AGE_D: i64 = 40;
    let mut id_by_age = std::collections::BTreeMap::<i64, GlobalVertexId>::new();
    for value in [AGE_A, AGE_B, AGE_C, AGE_D] {
        let inserted = e2e_insert_vertex_with_property(&env, env.graph_source, age.raw(), value);
        id_by_age.insert(value, inserted.global_vertex_id);
    }

    let encoding_key = gleaph_pocket_ic_tests::graph_element_id_encoding_key(
        &env.pic,
        env.admin,
        env.router,
        gleaph_pocket_ic_tests::GRAPH_NAME,
    );
    let assert_range_matches = |query: String, expected_ages: &[i64], context: &str| {
        let result = gql_query_as_admin(&env, &query);
        let got: std::collections::BTreeSet<GlobalVertexId> =
            vertex_ids_from_result(&result, "id", &encoding_key)
                .into_iter()
                .collect();
        let expected: std::collections::BTreeSet<GlobalVertexId> =
            expected_ages.iter().map(|age| id_by_age[age]).collect();
        assert_eq!(got.len(), expected.len(), "{context}: row count");
        assert_eq!(got, expected, "{context}: exact membership");
    };

    // One-sided bounds in both directions.
    assert_range_matches(
        format!("MATCH (n) WHERE n.age >= {AGE_C} RETURN ELEMENT_ID(n) AS id"),
        &[AGE_C, AGE_D],
        "Ge one-sided range",
    );
    assert_range_matches(
        format!("MATCH (n) WHERE n.age > {AGE_C} RETURN ELEMENT_ID(n) AS id"),
        &[AGE_D],
        "Gt one-sided range",
    );
    assert_range_matches(
        format!("MATCH (n) WHERE n.age <= {AGE_B} RETURN ELEMENT_ID(n) AS id"),
        &[AGE_A, AGE_B],
        "Le one-sided range",
    );
    assert_range_matches(
        format!("MATCH (n) WHERE n.age < {AGE_B} RETURN ELEMENT_ID(n) AS id"),
        &[AGE_A],
        "Lt one-sided range",
    );

    // Two-sided AND form.
    assert_range_matches(
        format!("MATCH (n) WHERE n.age >= {AGE_B} AND n.age <= {AGE_C} RETURN ELEMENT_ID(n) AS id"),
        &[AGE_B, AGE_C],
        "two-sided range conjunction",
    );
}

/// Decode every result row into its value columns for direct membership assertions.
fn value_rows_from_result(
    result: &gleaph_graph_kernel::plan_exec::GqlQueryResult,
) -> Vec<std::collections::BTreeMap<String, Value>> {
    let rows_blob = result
        .rows_blob
        .as_ref()
        .expect("router gql_query should return rows_blob");
    let wire = GqlWireRows::decode_blob(rows_blob).expect("decode rows_blob");
    wire.rows
        .into_iter()
        .map(|row| row.try_into_value_row().expect("wire row to value row"))
        .collect()
}

/// Router `gql_mutate` with a typed parameter blob (the shared helper passes none, and the
/// mutation expression evaluator does not accept temporal literal syntax, so `DateTime` values
/// are inserted through `$param` bindings).
fn gql_mutate_with_params_as_admin(
    env: &gleaph_pocket_ic_tests::FederationEnv,
    query: &str,
    params: Vec<(String, Value)>,
    client_mutation_key: &str,
) {
    use candid::{Decode, Encode};
    use gleaph_gql_ic::wire::encode_gql_params_blob;
    use gleaph_graph_kernel::federation::RouterError;

    let params_blob = encode_gql_params_blob(params).expect("encode mutation params");
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "gql_mutate",
            candid::Encode!(
                &query.to_string(),
                &params_blob,
                &gleaph_pocket_ic_tests::mutation_request_as(env, env.admin, client_mutation_key)
            )
            .expect("encode gql_mutate"),
        )
        .unwrap_or_else(|e| panic!("gql_mutate on router: {e:?}"));
    match candid::Decode!(&bytes, Result<gleaph_graph_kernel::plan_exec::GqlQueryResult, RouterError>)
    {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => panic!("gql_mutate rejected for '{client_mutation_key}': {err:?}"),
        Err(err) => panic!("decode gql_mutate for '{client_mutation_key}': {err}"),
    }
}

/// TEXT and `DateTime` one-sided ranges exercise comparison-domain pushdown end to end, and the
/// mixed-type property proves a one-sided range never returns rows whose stored value lies
/// outside the literal's comparison domain even when the same property holds Int64 and Text
/// values.
#[test]
fn single_shard_vertex_index_match_domain_ranges() {
    let env = install_single_shard_federation();

    create_vertex_property_index(
        &env,
        "pocket_ic_domain_range_name",
        INDEX_VERTEX_LABEL,
        "domain_range_name",
        "domain_range_create_name",
    );
    create_vertex_property_index(
        &env,
        "pocket_ic_domain_range_seen_at",
        INDEX_VERTEX_LABEL,
        "domain_range_seen_at",
        "domain_range_create_seen_at",
    );
    create_vertex_property_index(
        &env,
        "pocket_ic_domain_range_mixed",
        INDEX_VERTEX_LABEL,
        "domain_range_mixed",
        "domain_range_create_mixed",
    );

    let mut mutation_key = 0usize;
    let mut next_key = || {
        mutation_key += 1;
        format!("domain_range_insert_{mutation_key}")
    };
    for name in ["apple", "banana", "cherry"] {
        gql_mutate_as_admin(
            &env,
            &format!("INSERT (:Person {{ domain_range_name: '{name}' }})"),
            &next_key(),
        );
    }
    for at in [
        "2024-01-02T03:04:05Z",
        "2024-06-01T00:00:00Z",
        "2025-01-01T00:00:00Z",
    ] {
        let (seconds, nanos) = leaph_gql::temporal::parse_datetime(at).expect("parse datetime");
        gql_mutate_with_params_as_admin(
            &env,
            "INSERT (:Person { domain_range_seen_at: $ts })",
            vec![("ts".to_owned(), Value::DateTime(seconds, nanos))],
            &next_key(),
        );
    }
    for mixed in ["10", "20", "30"] {
        gql_mutate_as_admin(
            &env,
            &format!("INSERT (:Person {{ domain_range_mixed: {mixed} }})"),
            &next_key(),
        );
    }
    for text in ["alpha", "zeta"] {
        gql_mutate_as_admin(
            &env,
            &format!("INSERT (:Person {{ domain_range_mixed: '{text}' }})"),
            &next_key(),
        );
    }

    let assert_text_column = |query: &str, expected: &[&str], context: &str| {
        let result = gql_query_as_admin(&env, query);
        let mut got: Vec<String> = value_rows_from_result(&result)
            .into_iter()
            .map(|row| match row.get("v") {
                Some(Value::Text(text)) => text.clone(),
                other => panic!("{context}: expected text column, got {other:?}"),
            })
            .collect();
        got.sort();
        assert_eq!(&got, expected, "{context}");
    };

    // TEXT domain: only TEXT postings participate; the interval is clamped to [tag TEXT).
    assert_text_column(
        "MATCH (n) WHERE n.domain_range_name >= 'banana' RETURN n.domain_range_name AS v",
        &["banana", "cherry"],
        "text Ge one-sided range",
    );
    assert_text_column(
        "MATCH (n) WHERE n.domain_range_name < 'banana' RETURN n.domain_range_name AS v",
        &["apple"],
        "text Lt one-sided range",
    );

    // DateTime subtype pinning: Date/Time postings never satisfy DateTime comparisons.
    let assert_datetime_column = |query: &str, expected_seconds: &[i64], context: &str| {
        let result = gql_query_as_admin(&env, query);
        let mut got: Vec<i64> = value_rows_from_result(&result)
            .into_iter()
            .map(|row| match row.get("v") {
                Some(Value::DateTime(seconds, _)) => *seconds,
                other => panic!("{context}: expected datetime column, got {other:?}"),
            })
            .collect();
        got.sort_unstable();
        assert_eq!(&got, expected_seconds, "{context}");
    };
    let jan = leaph_gql::temporal::parse_datetime("2024-01-02T03:04:05Z")
        .expect("parse jan value")
        .0;
    let jun = leaph_gql::temporal::parse_datetime("2024-06-01T00:00:00Z")
        .expect("parse jun bound")
        .0;
    let jan_next = leaph_gql::temporal::parse_datetime("2025-01-01T00:00:00Z")
        .expect("parse 2025 value")
        .0;
    assert_datetime_column(
        "MATCH (n) WHERE n.domain_range_seen_at >= DATETIME '2024-06-01T00:00:00Z' \
         RETURN n.domain_range_seen_at AS v",
        &[jun, jan_next],
        "datetime Ge one-sided range",
    );
    assert_datetime_column(
        "MATCH (n) WHERE n.domain_range_seen_at < DATETIME '2024-06-01T00:00:00Z' \
         RETURN n.domain_range_seen_at AS v",
        &[jan],
        "datetime Lt one-sided range",
    );

    // Mixed-type leak regression: `mixed` holds Int64(10..30) AND Text('alpha','zeta') rows.
    // A numeric literal must return exactly the numeric-domain rows, a text literal exactly
    // the text-domain rows — never a union across domains.
    let assert_mixed_column = |query: &str, expected: &[Value], context: &str| {
        let result = gql_query_as_admin(&env, query);
        let mut got: Vec<Value> = value_rows_from_result(&result)
            .into_iter()
            .map(|row| row.get("v").expect("mixed column").clone())
            .collect();
        got.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        let mut expected = expected.to_vec();
        expected.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        assert_eq!(got, expected, "{context}");
    };
    assert_mixed_column(
        "MATCH (n) WHERE n.domain_range_mixed >= 20 RETURN n.domain_range_mixed AS v",
        &[Value::Int64(20), Value::Int64(30)],
        "mixed property numeric literal excludes text rows",
    );
    assert_mixed_column(
        "MATCH (n) WHERE n.domain_range_mixed < 'zeta' RETURN n.domain_range_mixed AS v",
        &[Value::Text("alpha".into())],
        "mixed property text literal excludes int rows",
    );
}

fn assert_indexed_equality_lookup(
    env: &gleaph_pocket_ic_tests::FederationEnv,
    property_name: &str,
    value: i64,
    context: &str,
) {
    let result = gql_query_as_admin(
        env,
        &format!("MATCH (n {{{property_name}: {value}}}) RETURN n"),
    );
    assert_eq!(
        result.row_count, 1,
        "indexed equality lookup should return exactly one match ({context})"
    );
}
/// Two indexed equality predicates on one variable produce a `PlanOp::IndexIntersection`,
/// served by the streaming `lookup_equal_page` + `filter_hits_by_equal` path on graph-index.
fn assert_indexed_intersection(
    env: &gleaph_pocket_ic_tests::FederationEnv,
    property_a_name: &str,
    value_a: i64,
    property_b_name: &str,
    value_b: i64,
    context: &str,
) {
    let result = gql_query_as_admin(
        env,
        &format!(
            "MATCH (n {{{property_a_name}: {value_a}, {property_b_name}: {value_b}}}) RETURN n"
        ),
    );
    assert_eq!(
        result.row_count, 1,
        "two-property index intersection should return only the vertex matching both arms ({context})"
    );
}

fn assert_scan_fallback_after_drop(
    env: &gleaph_pocket_ic_tests::FederationEnv,
    property_name: &str,
    value: i64,
    expected_total: u64,
    context: &str,
) {
    let by_scan = gql_query_as_admin(
        env,
        &format!("MATCH (n {{{property_name}: {value}}}) RETURN n"),
    );
    assert_eq!(
        by_scan.row_count, 1,
        "single-shard scan path should still match after DROP INDEX ({context})"
    );

    let all_nodes = gql_query_as_admin(env, "MATCH (n) RETURN n");
    assert_eq!(
        all_nodes.row_count, expected_total,
        "canonical vertices must remain after DROP INDEX ({context})"
    );
}

fn assert_missing_index_drop_error(env: &gleaph_pocket_ic_tests::FederationEnv) {
    let err = gql_mutate_as_admin_expect_err(
        env,
        &format!("DROP INDEX {INDEX_AGE_NAME}"),
        "lifecycle_drop_missing_age",
    );
    assert!(
        matches!(
            err,
            gleaph_graph_kernel::federation::RouterError::NotFound(_)
        ),
        "expected NotFound for missing index, got: {err:?}"
    );
}

/// Helper-seeded `KNOWS {weight: 5}` edge: exact source, edge, target, and property columns.
/// Kept in a fresh fixture because its exact row membership (`row_count == 1`) is incompatible
/// with the GQL-insert path.
#[test]
fn single_shard_relationship_rows() {
    let env = install_single_shard_federation();
    let weight = ensure_property(&env, "weight");
    let edge_label = ensure_edge_label(&env, INDEX_EDGE_LABEL);
    let source = e2e_insert_vertex(&env, env.graph_source);
    let target = e2e_insert_vertex(&env, env.graph_source);
    e2e_insert_directed_edge_with_property(
        &env,
        env.graph_source,
        source.local_vertex_id,
        target.local_vertex_id,
        edge_label.raw(),
        weight.raw(),
        5,
    );

    let result = gql_query_as_admin(
        &env,
        "MATCH (a)-[e:KNOWS {weight: 5}]->(b) \
         RETURN ELEMENT_ID(a) AS source_id, ELEMENT_ID(e) AS edge_id, \
                ELEMENT_ID(b) AS target_id, e.weight AS edge_weight",
    );

    assert_eq!(result.row_count, 1);
    let encoding_key = gleaph_pocket_ic_tests::graph_element_id_encoding_key(
        &env.pic,
        env.admin,
        env.router,
        gleaph_pocket_ic_tests::GRAPH_NAME,
    );
    let row = decode_single_value_row(&result);
    assert_eq!(
        vertex_id_column(&row, "source_id", &encoding_key),
        source.global_vertex_id,
        "source ELEMENT_ID should identify the seeded source vertex"
    );
    assert_eq!(
        vertex_id_column(&row, "target_id", &encoding_key),
        target.global_vertex_id,
        "target ELEMENT_ID should identify the seeded target vertex"
    );
    let Value::Bytes(edge_id) = row.get("edge_id").expect("edge_id column") else {
        panic!("expected edge_id bytes, got {:?}", row.get("edge_id"));
    };
    GraphPathEdgeId::try_from_slice(edge_id.as_ref()).expect("edge ELEMENT_ID bytes");
    assert_eq!(
        row.get("edge_weight"),
        Some(&Value::Int64(5)),
        "edge property should be projected for adapter row metadata"
    );
}

#[test]
fn router_rejects_federated_match_based_multi_dml_bundle_before_dispatch() {
    // ADR 0029: a MATCH-based (non-pure-insert) bundle of more than one top-level DML
    // statement on a federated (multi-shard) graph has no defined cross-shard partial-application
    // contract, so the Router rejects it before any shard dispatch with `UnsupportedMultiDmlBundle`
    // — no canonical or projection state changes. Completely-new INSERT-only bundles are exempt
    // (contract 1, see `router_places_completely_new_insert_bundle_on_latest_shard`).
    use gleaph_graph_kernel::federation::RouterError;

    let env = install_federation();

    let err = gql_mutate_as_admin_expect_err(
        &env,
        "MATCH (n:Person) SET n.x = 1 NEXT MATCH (m:Project) SET m.y = 2",
        "router_rejects_federated_match_based_multi_dml_bundle_before_dispatch",
    );
    assert!(
        matches!(
            err,
            RouterError::UnsupportedMultiDmlBundle {
                dml_statements: 2,
                shard_count: 2,
            }
        ),
        "expected UnsupportedMultiDmlBundle for a 2-statement MATCH bundle on a 2-shard graph, got {err:?}"
    );
}

#[test]
fn router_allows_multi_dml_bundle_on_single_shard() {
    // ADR 0029: multi-DML stays shard-local atomic on a single-shard graph,
    // so the federated multi-DML gate must not reject it. Both inserts apply in one canonical
    // segment on the one shard.
    let env = install_single_shard_federation();

    let result = gql_mutate_result_as_admin(
        &env,
        "INSERT (:Person) NEXT INSERT (:Project)",
        "router_allows_multi_dml_bundle_on_single_shard",
    );
    assert!(
        result.token.is_some(),
        "single-shard multi-DML executes and issues a mutation token"
    );
}

/// Consolidated lifecycle for the two former latest-shard placement contracts:
///
/// 1. `router_places_completely_new_single_insert_on_latest_shard`
/// 2. `router_places_completely_new_insert_bundle_on_latest_shard`
///
/// One fresh multi-shard federation, distinct labels and client mutation keys, and exact
/// assertions that both the single INSERT and the pure INSERT bundle land on `DEST_SHARD`.
#[test]
fn federated_pure_insert_placement_lifecycle() {
    let env = install_federation();

    // Single completely-new INSERT: no index anchor, placed on the graph's latest shard.
    let single = gql_mutate_result_as_admin(
        &env,
        "INSERT (:Person)",
        "federated_pure_insert_placement_single",
    );
    let single_token = single
        .token
        .expect("a completely-new federated INSERT issues a mutation token");
    assert_eq!(
        single_token.shards.len(),
        1,
        "a pure single INSERT is placed on exactly one shard"
    );
    assert_eq!(
        single_token.shards[0].shard_id, DEST_SHARD,
        "the single INSERT lands on the graph's latest shard"
    );

    // Completely-new INSERT-only bundle: still co-placed on the latest shard atomically.
    let bundle = gql_mutate_result_as_admin(
        &env,
        "INSERT (:Project) NEXT INSERT (:Thing)",
        "federated_pure_insert_placement_bundle",
    );
    let bundle_token = bundle
        .token
        .expect("a completely-new federated INSERT bundle issues a mutation token");
    assert_eq!(
        bundle_token.shards.len(),
        1,
        "the whole bundle is co-placed on one shard"
    );
    assert_eq!(
        bundle_token.shards[0].shard_id, DEST_SHARD,
        "the bundle lands on the graph's latest shard"
    );
}

#[test]
fn router_runs_anchored_multi_dml_bundle_when_anchor_resolves_to_one_shard() {
    // ADR 0029 (anchored single-shard): a multi-DML bundle whose single
    // leading anchor resolves to exactly one shard performs no cross-shard reads, so the whole
    // bundle runs atomically on that shard. Here the `age = 5` anchor exists only on SOURCE_SHARD,
    // so the SET + threaded INSERT bundle is admitted and the token names exactly that one shard.
    let env = install_federation();
    let age = ensure_property(&env, "age");
    create_vertex_property_index(
        &env,
        INDEX_AGE_NAME,
        INDEX_VERTEX_LABEL,
        "age",
        "router_runs_anchored_multi_dml_bundle_when_anchor_resolves_to_one_shard",
    );
    let source = e2e_insert_vertex_with_property(&env, env.graph_source, age.raw(), 5);
    assert_eq!(source.global_vertex_id.shard_id, SOURCE_SHARD);

    let result = gql_mutate_result_as_admin(
        &env,
        "MATCH (n {age: 5}) SET n.age = 6 NEXT INSERT (n)-[:KNOWS]->(:Project)",
        "router_runs_anchored_multi_dml_bundle_when_anchor_resolves_to_one_shard",
    );
    let token = result
        .token
        .expect("an admitted anchored multi-DML bundle issues a mutation token");
    assert_eq!(
        token.shards.len(),
        1,
        "the anchor resolves to a single shard, so the bundle touches one shard"
    );
    assert_eq!(
        token.shards[0].shard_id, SOURCE_SHARD,
        "the bundle runs on the shard the anchor resolved to"
    );
}

#[test]
fn router_runs_anchored_multi_dml_bundle_across_shards_as_roll_forward_saga() {
    // ADR 0029 (roll-forward bundle): a single-anchor threaded multi-DML bundle
    // whose leading anchor fans out to more than one shard is dispatched per shard as a roll-forward
    // saga. It performs no cross-shard read, so each shard runs the whole bundle over its own anchor
    // rows atomically (shard-local), and cross-shard convergence is roll-forward. Here `age = 5`
    // exists on both shards, so the SET + threaded INSERT bundle applies on both; the happy path
    // (both shards reachable) converges to `Completed` and updates both shards' vertices.
    use gleaph_graph_kernel::plan_exec::MutationLifecyclePhase;

    let env = install_federation();
    let age = ensure_property(&env, "age");
    create_vertex_property_index(
        &env,
        INDEX_AGE_NAME,
        INDEX_VERTEX_LABEL,
        "age",
        "router_runs_anchored_multi_dml_bundle_across_shards_as_roll_forward_saga",
    );
    let source = e2e_insert_vertex_with_property(&env, env.graph_source, age.raw(), 5);
    let dest = e2e_insert_vertex_with_property(&env, env.graph_dest, age.raw(), 5);
    assert_eq!(source.global_vertex_id.shard_id, SOURCE_SHARD);
    assert_eq!(dest.global_vertex_id.shard_id, DEST_SHARD);

    let result = gql_mutate_result_as_admin(
        &env,
        "MATCH (n {age: 5}) SET n.age = 6 NEXT INSERT (n)-[:KNOWS]->(:Project)",
        "router_runs_anchored_multi_dml_bundle_across_shards_as_roll_forward_saga",
    );
    let token = result
        .token
        .expect("an admitted anchored multi-DML bundle issues a mutation token");
    assert_eq!(
        token.shards.len(),
        2,
        "the anchor fans out to both shards, so the bundle touches two shards"
    );
    assert_eq!(
        result.phase,
        Some(MutationLifecyclePhase::Completed),
        "with both shards reachable the roll-forward saga converges immediately"
    );

    // The age = 6 read anchors on the age index and fans out to both shards; it confirms the SET
    // applied on each. The threaded `INSERT (n)-[:KNOWS]->(:Project)` runs in the same shard-local
    // atomic segment as the SET, so a `Completed` phase plus this read is sufficient evidence that
    // the whole bundle committed on both shards.
    let updated = gql_query_as_admin(&env, "MATCH (n {age: 6}) RETURN n");
    assert_eq!(
        updated.row_count, 2,
        "both shards' anchor vertices were updated by the bundle"
    );
}

/// Focused GAP-2026-08-21-001 regression: the labeled-insert variant of the anchored SET bundle
/// must converge like the unlabeled one. Its fixture previously posted into a fabricated
/// physical namespace, so the Router anchor never saw the rows and the bundle was not admitted.
/// Kept separate from the restored saga bodies above.
#[test]
fn router_labeled_insert_set_repost_converges_across_shards() {
    use gleaph_graph_kernel::plan_exec::MutationLifecyclePhase;

    let env = install_federation();
    let age = ensure_property(&env, "age");
    let person = ensure_vertex_label(&env, INDEX_VERTEX_LABEL);
    create_vertex_property_index(
        &env,
        INDEX_AGE_NAME,
        INDEX_VERTEX_LABEL,
        "age",
        "router_labeled_insert_set_repost_converges_across_shards",
    );
    let source = e2e_insert_vertex_with_label_and_property(
        &env,
        env.graph_source,
        person.raw(),
        age.raw(),
        5,
    );
    let dest =
        e2e_insert_vertex_with_label_and_property(&env, env.graph_dest, person.raw(), age.raw(), 5);
    assert_eq!(source.global_vertex_id.shard_id, SOURCE_SHARD);
    assert_eq!(dest.global_vertex_id.shard_id, DEST_SHARD);

    let pre = gql_query_as_admin(&env, "MATCH (n {age: 5}) RETURN n");
    assert_eq!(
        pre.row_count, 2,
        "labeled inserts must be visible through the label-less anchor lookup before the bundle"
    );

    let result = gql_mutate_result_as_admin(
        &env,
        "MATCH (n {age: 5}) SET n.age = 6 NEXT INSERT (n)-[:KNOWS]->(:Project)",
        "router_labeled_insert_set_repost_converges_across_shards",
    );
    let token = result
        .token
        .expect("an admitted anchored multi-DML bundle issues a mutation token");
    assert_eq!(
        token.shards.len(),
        2,
        "the labeled anchor fans out to both shards"
    );
    assert_eq!(
        result.phase,
        Some(MutationLifecyclePhase::Completed),
        "the roll-forward saga converges immediately with both shards reachable"
    );

    let updated = gql_query_as_admin(&env, "MATCH (n {age: 6}) RETURN n");
    assert_eq!(
        updated.row_count, 2,
        "SET must repost add-new for labeled vertices on both shards"
    );
    let stale = gql_query_as_admin(&env, "MATCH (n {age: 5}) RETURN n");
    assert_eq!(
        stale.row_count, 0,
        "SET must remove the old-value posting for labeled vertices"
    );
}

#[test]
fn router_recovers_anchored_multi_dml_roll_forward_saga_via_idempotent_retry() {
    // ADR 0029 (roll-forward bundle): the multi-DML fan-out is a saga, so a
    // shard crashed mid-bundle leaves the mutation non-terminal (`CanonicalPending`) rather than
    // corrupting state. The autonomous timer never re-applies canonical DML, so the saga stays
    // pending while the shard is down; after it restarts, an idempotent retry on the same
    // `client_mutation_key` resumes only the outstanding shard (the committed shard is deduplicated
    // by `mutation_id`) and converges the bundle to `Completed`.
    use gleaph_graph_kernel::federation::RouterError;
    use gleaph_graph_kernel::plan_exec::MutationLifecyclePhase;

    let env = install_federation();
    let age = ensure_property(&env, "age");
    create_vertex_property_index(
        &env,
        INDEX_AGE_NAME,
        INDEX_VERTEX_LABEL,
        "age",
        "router_recovers_anchored_multi_dml_roll_forward_saga_via_idempotent_retry",
    );
    let source = e2e_insert_vertex_with_property(&env, env.graph_source, age.raw(), 5);
    let dest = e2e_insert_vertex_with_property(&env, env.graph_dest, age.raw(), 5);
    assert_eq!(source.global_vertex_id.shard_id, SOURCE_SHARD);
    assert_eq!(dest.global_vertex_id.shard_id, DEST_SHARD);

    let key = "router_recovers_anchored_multi_dml_roll_forward_saga";
    let bundle = "MATCH (n {age: 5}) SET n.age = 6 NEXT INSERT (n)-[:KNOWS]->(:Project)";

    stop_graph_shard(&env, env.graph_dest);
    let err = gql_mutate_as_admin_expect_err(&env, bundle, key);
    assert!(
        matches!(err, RouterError::InvalidArgument(_)),
        "a crashed shard fails the federated bundle, got {err:?}"
    );

    let pending = mutation_status_as_admin(&env, gleaph_pocket_ic_tests::GRAPH_NAME, key)
        .expect("status for the in-flight bundle saga");
    assert_eq!(
        pending.phase,
        MutationLifecyclePhase::CanonicalPending,
        "an outstanding canonical shard write leaves the bundle saga CanonicalPending"
    );

    run_router_recovery_timer(&env);
    let still_pending = mutation_status_as_admin(&env, gleaph_pocket_ic_tests::GRAPH_NAME, key)
        .expect("status after a recovery tick with the shard still down");
    assert_eq!(
        still_pending.phase,
        MutationLifecyclePhase::CanonicalPending,
        "the timer leaves an unavailable canonical shard pending (no double-apply)"
    );

    start_graph_shard(&env, env.graph_dest);
    let resumed = gql_mutate_result_as_admin(&env, bundle, key);
    assert_eq!(
        resumed.phase,
        Some(MutationLifecyclePhase::Completed),
        "the idempotent retry resumes the outstanding shard and converges the bundle"
    );

    let updated = gql_query_as_admin(&env, "MATCH (n {age: 6}) RETURN n");
    assert_eq!(
        updated.row_count, 2,
        "both shards' anchor vertices converged to the updated value"
    );
}

/// Consolidated lifecycle for the three former single-shard mutation consistency contracts:
///
/// 1. `router_idempotent_dml_issues_mutation_token_and_exposes_index_watermark`
/// 2. `router_atleast_read_barrier_serves_when_satisfied_and_lags_when_unmet`
/// 3. `router_mutation_status_reports_completed_and_recovery_timer_is_safe_noop`
///
/// One fresh single-shard federation, one idempotent INSERT that creates edge and property
/// posting work, and sequential assertions: the issued token carries a mutation id and shard
/// watermarks; the graph-index watermark is clear after inline flush; the same token satisfies an
/// `AtLeast` read-your-writes barrier for the `Person` label; an artificially lagging watermark
/// returns retryable `ProjectionLag`; `Eventual` remains non-blocking;
/// `mutation_status` reports `Completed`; the recovery timer leaves the terminal saga untouched;
/// and an unknown key returns `NotFound` with the missing key.
#[test]
fn single_shard_mutation_token_barrier_status_lifecycle() {
    use gleaph_graph_kernel::federation::RouterError;
    use gleaph_graph_kernel::plan_exec::{MutationLifecyclePhase, MutationTokenShard, ReadMode};

    let env = install_single_shard_federation();
    let key = "single_shard_mutation_token_barrier_status_lifecycle";

    // A non-vacuous mutation that creates both a vertex and an edge with a property. Edge/property
    // postings give the graph-index pending watermark something real to track, so the
    // `graph_index_pending_min_mutation_id == None` assertion below verifies inline flush rather
    // than a no-work path.
    let result = gql_mutate_result_as_admin(
        &env,
        "INSERT (:Person)-[:KNOWS {weight: 5}]->(:Project)",
        key,
    );

    let token = result
        .token
        .expect("idempotent DML must issue a mutation token");
    assert_ne!(token.mutation_id, 0, "token carries a real mutation id");
    assert!(
        !token.shards.is_empty(),
        "token names the shards that participated in the mutation"
    );
    assert!(
        result.phase.is_some(),
        "idempotent DML reports a lifecycle phase"
    );

    // Happy-path flush applies edge/property postings inline; no tracked mutation is left pending.
    assert_eq!(
        graph_index_pending_min_mutation_id(&env, env.graph_source),
        None,
        "a successfully flushed edge/property mutation leaves no pending index work"
    );

    // Watermarks satisfied -> the barrier serves the read-your-writes result.
    let served = gql_query_as_admin_with_read_mode(
        &env,
        "MATCH (n:Person) RETURN n",
        ReadMode::AtLeast(token.clone()),
    )
    .expect("satisfied AtLeast(token) is served");
    assert_eq!(
        served.row_count, 1,
        "AtLeast(token) observes the just-written Person vertex"
    );

    // Force one shard's label-stats watermark past the projection cursor -> retryable lag.
    let mut lagging = token.clone();
    lagging.shards = lagging
        .shards
        .iter()
        .map(|shard| MutationTokenShard {
            shard_id: shard.shard_id,
            label_stats_seq: Some(u64::MAX.into()),
        })
        .collect();
    let err = gql_query_as_admin_with_read_mode(
        &env,
        "MATCH (n:Person) RETURN n",
        ReadMode::AtLeast(lagging),
    )
    .expect_err("unmet watermark is a retryable projection lag");
    assert!(
        matches!(err, RouterError::ProjectionLag { .. }),
        "unmet watermark returns ProjectionLag, got {err:?}"
    );

    // Eventual remains non-blocking and serves the same data.
    let eventual =
        gql_query_as_admin_with_read_mode(&env, "MATCH (n:Person) RETURN n", ReadMode::Eventual)
            .expect("Eventual never blocks");
    assert_eq!(eventual.row_count, 1);

    // Phase 4 status contract for the completed saga.
    let status = mutation_status_as_admin(&env, gleaph_pocket_ic_tests::GRAPH_NAME, key)
        .expect("status for a known client_mutation_key");
    assert_eq!(status.phase, MutationLifecyclePhase::Completed);
    assert_eq!(status.target_shard, None);
    assert_eq!(status.next_action, "none");
    assert!(status.last_error.is_none());

    // The autonomous recovery timer must not disturb a completed saga.
    run_router_recovery_timer(&env);

    let after = mutation_status_as_admin(&env, gleaph_pocket_ic_tests::GRAPH_NAME, key)
        .expect("status after a recovery tick");
    assert_eq!(
        after.phase,
        MutationLifecyclePhase::Completed,
        "recovery timer must not disturb a completed saga"
    );

    // A request the session never sent returns the exact missing-request error.
    let unsent = gleaph_pocket_ic_tests::mutation_request(&env, "no-such-key");
    let missing = mutation_status_as_admin(&env, gleaph_pocket_ic_tests::GRAPH_NAME, "no-such-key");
    assert_eq!(
        missing,
        Err(RouterError::NotFound(format!(
            "mutation request {}:{}",
            unsent.session, unsent.seq
        ))),
        "an unknown mutation request returns NotFound naming it"
    );
}

#[test]
fn router_recovers_non_terminal_federated_saga_via_idempotent_retry() {
    // ADR 0029: a federated DML whose fan-out spans two shards, with one shard crashed
    // mid-saga, leaves the mutation non-terminal (`CanonicalPending`) instead of corrupting state.
    // The autonomous recovery timer never re-applies canonical DML, so while the shard is down the
    // saga stays pending (no double-apply). After the shard restarts, an idempotent retry on the
    // same `client_mutation_key` resumes only the outstanding shard (the already-committed shard is
    // deduplicated by `mutation_id`) and converges the saga to `Completed`.
    use gleaph_graph_kernel::federation::RouterError;
    use gleaph_graph_kernel::plan_exec::MutationLifecyclePhase;

    let env = install_federation();
    let age = ensure_property(&env, "age");
    create_vertex_property_index(
        &env,
        INDEX_AGE_NAME,
        INDEX_VERTEX_LABEL,
        "age",
        "router_recovers_non_terminal_federated_saga_via_idempotent_retry",
    );
    let source = e2e_insert_vertex_with_property(&env, env.graph_source, age.raw(), 5);
    let dest = e2e_insert_vertex_with_property(&env, env.graph_dest, age.raw(), 5);
    assert_eq!(source.global_vertex_id.shard_id, SOURCE_SHARD);
    assert_eq!(dest.global_vertex_id.shard_id, DEST_SHARD);

    let key = "router_recovers_non_terminal_federated_saga";

    // Crash the dest shard, then run a federated DML whose `age = 5` anchor fans out to both
    // shards. The dest write cannot commit, so the router returns an error and persists a
    // non-terminal saga (the dispatch envelope, with both shards' seeds, is recorded before any
    // shard executes).
    stop_graph_shard(&env, env.graph_dest);
    let err = gql_mutate_as_admin_expect_err(&env, "MATCH (n {age: 5}) SET n.age = 6", key);
    assert!(
        matches!(err, RouterError::InvalidArgument(_)),
        "a crashed shard fails the federated DML, got {err:?}"
    );

    let pending = mutation_status_as_admin(&env, gleaph_pocket_ic_tests::GRAPH_NAME, key)
        .expect("status for the in-flight saga");
    assert_eq!(
        pending.phase,
        MutationLifecyclePhase::CanonicalPending,
        "an outstanding canonical shard write leaves the saga CanonicalPending"
    );
    assert!(
        pending.target_shard.is_some(),
        "status names the outstanding shard"
    );
    assert!(
        pending
            .next_action
            .contains("retry the idempotent mutation"),
        "CanonicalPending asks the caller to retry, got {:?}",
        pending.next_action
    );

    // The autonomous recovery timer must not converge or corrupt the saga while the shard is down:
    // it never re-dispatches canonical DML, and the unavailable shard cannot be projected.
    run_router_recovery_timer(&env);
    let still_pending = mutation_status_as_admin(&env, gleaph_pocket_ic_tests::GRAPH_NAME, key)
        .expect("status after a recovery tick with the shard still down");
    assert_eq!(
        still_pending.phase,
        MutationLifecyclePhase::CanonicalPending,
        "recovery timer leaves an unavailable canonical shard pending (no double-apply)"
    );

    // Restart the shard and retry the same idempotent mutation. The already-committed shard is a
    // no-op (deduplicated by mutation_id); the recovered shard applies and the saga finalizes.
    start_graph_shard(&env, env.graph_dest);
    let resumed = gql_mutate_result_as_admin(&env, "MATCH (n {age: 5}) SET n.age = 6", key);
    assert_eq!(
        resumed.phase,
        Some(MutationLifecyclePhase::Completed),
        "the idempotent retry converges the saga to Completed"
    );

    let completed = mutation_status_as_admin(&env, gleaph_pocket_ic_tests::GRAPH_NAME, key)
        .expect("status after convergence");
    assert_eq!(completed.phase, MutationLifecyclePhase::Completed);
    assert_eq!(completed.target_shard, None);
    assert_eq!(completed.next_action, "none");

    // The mutation landed on both shards: both vertices now read back at the new value.
    let after = gql_query_as_admin(&env, "MATCH (n {age: 6}) RETURN n");
    assert_eq!(
        after.row_count, 2,
        "both shards' vertices converged to the updated value"
    );
}

#[test]
fn router_recovery_timer_converges_projection_pending_saga_autonomously() {
    // ADR 0029: the autonomous recovery driver converges a projection-lagging federated
    // saga to `Completed` with no client in the loop. `ProjectionPending` (canonical durable on all
    // shards, projection advanced on some) is unreachable through the black-box DML path, which
    // advances every shard's projection inline before returning, so a test-only seam injects that
    // exact persisted state referencing a real prior mutation. The timer then advances the lagging
    // shard's projection and finalizes the record.
    use gleaph_graph_kernel::plan_exec::MutationLifecyclePhase;

    let env = install_federation();
    let age = ensure_property(&env, "age");
    create_vertex_property_index(
        &env,
        INDEX_AGE_NAME,
        INDEX_VERTEX_LABEL,
        "age",
        "router_recovery_timer_converges_projection_pending_saga_autonomously",
    );
    let source = e2e_insert_vertex_with_property(&env, env.graph_source, age.raw(), 5);
    let dest = e2e_insert_vertex_with_property(&env, env.graph_dest, age.raw(), 5);
    assert_eq!(source.global_vertex_id.shard_id, SOURCE_SHARD);
    assert_eq!(dest.global_vertex_id.shard_id, DEST_SHARD);

    // A real federated DML commits a mutation on both shards and advances both projections inline.
    let real = gql_mutate_result_as_admin(
        &env,
        "MATCH (n {age: 5}) SET n.age = 6",
        "projection_pending_seed_mutation",
    );
    let mutation_id = real
        .token
        .expect("federated DML returns a mutation token")
        .mutation_id;

    // Inject a record for that mutation with the dest shard's projection left lagging.
    // The count must mirror the Graph journal's captured scalar outcome: this PlanExecution
    // SET reports row_count 0, so the synthetic shard envelope must do the same.
    let key = "router_recovery_timer_converges_projection_pending_saga";
    test_inject_projection_pending_saga(
        &env,
        gleaph_pocket_ic_tests::GRAPH_NAME,
        key,
        mutation_id.raw(),
        0,
    );

    let pending = mutation_status_as_admin(&env, gleaph_pocket_ic_tests::GRAPH_NAME, key)
        .expect("status for the injected saga");
    assert_eq!(
        pending.phase,
        MutationLifecyclePhase::ProjectionPending,
        "canonical-complete with a lagging shard projection is ProjectionPending"
    );
    assert!(
        pending.next_action.contains("automatic"),
        "ProjectionPending recovery is automatic, got {:?}",
        pending.next_action
    );

    // The autonomous timer converges the saga without any client retry.
    run_router_recovery_timer(&env);

    let completed = mutation_status_as_admin(&env, gleaph_pocket_ic_tests::GRAPH_NAME, key)
        .expect("status after autonomous recovery");
    assert_eq!(
        completed.phase,
        MutationLifecyclePhase::Completed,
        "the recovery timer advances the lagging projection and finalizes the saga"
    );
    assert_eq!(completed.target_shard, None);
    assert_eq!(completed.next_action, "none");
}

/// A GQL `INSERT` creates a single `KNOWS {weight: 5}` relationship, then a second query
/// proves the GQL-created row is observable through the relationship-row adapter projection.
/// Kept separate from the helper-seeded relationship test to preserve independent creation-path
/// diagnosability: both paths must produce valid source/edge/target bytes and the projected weight.
#[test]
fn single_shard_relationship_rows_from_insert() {
    let env = install_single_shard_federation();

    let row_count = gql_mutate_as_admin(
        &env,
        "INSERT (:Person)-[:KNOWS {weight: 5}]->(:Project)",
        "single_shard_relationship_rows_from_insert",
    );
    assert_eq!(row_count, 0);

    let result = gql_query_as_admin(
        &env,
        "MATCH (a)-[e:KNOWS {weight: 5}]->(b) \
         RETURN ELEMENT_ID(a) AS source_id, ELEMENT_ID(e) AS edge_id, \
                ELEMENT_ID(b) AS target_id, e.weight AS edge_weight",
    );

    assert_eq!(result.row_count, 1);
    let row = decode_single_value_row(&result);
    let Value::Bytes(source_id) = row.get("source_id").expect("source_id column") else {
        panic!("expected source_id bytes, got {:?}", row.get("source_id"));
    };
    GraphPathVertexId::try_from_slice(source_id.as_ref()).expect("decode source ELEMENT_ID bytes");
    let Value::Bytes(target_id) = row.get("target_id").expect("target_id column") else {
        panic!("expected target_id bytes, got {:?}", row.get("target_id"));
    };
    GraphPathVertexId::try_from_slice(target_id.as_ref()).expect("decode target ELEMENT_ID bytes");
    let Value::Bytes(edge_id) = row.get("edge_id").expect("edge_id column") else {
        panic!("expected edge_id bytes, got {:?}", row.get("edge_id"));
    };
    GraphPathEdgeId::try_from_slice(edge_id.as_ref()).expect("decode edge ELEMENT_ID bytes");
    assert_eq!(row.get("edge_weight"), Some(&Value::Int64(5)));
}

fn decode_single_value_row(
    result: &gleaph_graph_kernel::plan_exec::GqlQueryResult,
) -> std::collections::BTreeMap<String, Value> {
    let rows_blob = result
        .rows_blob
        .as_ref()
        .expect("router gql_query should return rows_blob");
    let wire = GqlWireRows::decode_blob(rows_blob).expect("decode rows_blob");
    assert_eq!(wire.rows.len(), 1);
    wire.rows
        .into_iter()
        .next()
        .expect("one row")
        .try_into_value_row()
        .expect("wire row to value row")
}

fn vertex_id_column(
    row: &std::collections::BTreeMap<String, Value>,
    column: &str,
    encoding_key: &ElementIdEncodingKey,
) -> GlobalVertexId {
    let Value::Bytes(id_bytes) = row.get(column).unwrap_or_else(|| panic!("{column} column"))
    else {
        panic!("expected {column} bytes, got {:?}", row.get(column));
    };
    GraphPathVertexId::try_from_slice(id_bytes.as_ref())
        .expect("decode vertex id")
        .decode_global(encoding_key)
}

/// Decode every row of a multi-row `ELEMENT_ID(n)` result into `GlobalVertexId`s.
fn vertex_ids_from_result(
    result: &gleaph_graph_kernel::plan_exec::GqlQueryResult,
    column: &str,
    encoding_key: &ElementIdEncodingKey,
) -> Vec<GlobalVertexId> {
    let rows_blob = result
        .rows_blob
        .as_ref()
        .expect("router gql_query should return rows_blob");
    let wire = GqlWireRows::decode_blob(rows_blob).expect("decode rows_blob");
    wire.rows
        .into_iter()
        .map(|row| {
            let value_row = row.try_into_value_row().expect("wire row to value row");
            vertex_id_column(&value_row, column, encoding_key)
        })
        .collect()
}

/// Decode the bound endpoint `ELEMENT_ID(b)` column from every row of an edge-index result.
fn edge_bound_endpoint_ids_from_result(
    result: &gleaph_graph_kernel::plan_exec::GqlQueryResult,
    encoding_key: &ElementIdEncodingKey,
) -> Vec<GlobalVertexId> {
    let rows_blob = result
        .rows_blob
        .as_ref()
        .expect("router gql_query should return rows_blob");
    let wire = GqlWireRows::decode_blob(rows_blob).expect("decode rows_blob");
    wire.rows
        .into_iter()
        .map(|row| {
            let value_row = row.try_into_value_row().expect("wire row to value row");
            vertex_id_column(&value_row, "b_id", encoding_key)
        })
        .collect()
}

/// Assert an edge-index result spans both shards by inspecting the decoded bound endpoints.
fn assert_edge_result_spans_both_shards(
    result: &gleaph_graph_kernel::plan_exec::GqlQueryResult,
    encoding_key: &ElementIdEncodingKey,
    context: &str,
) {
    let endpoint_ids = edge_bound_endpoint_ids_from_result(result, encoding_key);
    assert_eq!(
        endpoint_ids.len(),
        2,
        "{context}: expected exactly two rows, one per shard"
    );
    let shard_ids: std::collections::BTreeSet<_> =
        endpoint_ids.iter().map(|id| id.shard_id).collect();
    assert!(
        shard_ids.contains(&SOURCE_SHARD) && shard_ids.contains(&DEST_SHARD),
        "{context}: expected bound endpoints from both shards, got {shard_ids:?}"
    );
}

/// An aggregate over all rows gives its one row even when an index says that nothing matches.
#[test]
fn an_aggregate_of_no_matches_is_one_row() {
    for env in [install_single_shard_federation(), install_federation()] {
        let person = ensure_vertex_label(&env, INDEX_VERTEX_LABEL);
        let age = ensure_property(&env, "age");
        create_vertex_property_index(
            &env,
            INDEX_AGE_NAME,
            INDEX_VERTEX_LABEL,
            "age",
            "aggregate_of_none_create_age",
        );
        e2e_insert_vertex_with_label_and_property(
            &env,
            env.graph_source,
            person.raw(),
            age.raw(),
            1,
        );
        let result = gql_query_as_admin(
            &env,
            "MATCH (n:Person {age: 2}) RETURN COUNT(*) AS n, SUM(n.age) AS total",
        );
        let row = decode_single_value_row(&result);
        assert_eq!(row.get("n"), Some(&Value::Int64(0)));
        assert_eq!(row.get("total"), Some(&Value::Null));

        let grouped = gql_query_as_admin(
            &env,
            "MATCH (n:Person {age: 2}) RETURN n.age AS age, COUNT(*) AS n GROUP BY n.age",
        );
        assert_eq!(grouped.row_count, 0);
    }
}

/// A grouped count that the index could answer keeps the group of the vertices without the
/// property, of which the index has no posting, and every condition of the query.
#[test]
fn an_indexed_group_count_answers_as_a_scan_does() {
    let env = install_single_shard_federation();
    let person = ensure_vertex_label(&env, INDEX_VERTEX_LABEL);
    let city = ensure_property(&env, "city");
    ensure_property(&env, "age");
    create_vertex_property_index(
        &env,
        "pocket_ic_vertex_city",
        INDEX_VERTEX_LABEL,
        "city",
        "group_of_no_value_create_city",
    );
    for _ in 0..2 {
        e2e_insert_vertex_with_label_and_text_property(
            &env,
            env.graph_source,
            person.raw(),
            city.raw(),
            "Kyoto".to_string(),
        );
    }
    e2e_insert_vertex_with_label(&env, env.graph_source, person.raw());

    let groups = |clause: &str, having: &str| {
        let result = gql_query_as_admin(
            &env,
            &format!(
                "MATCH (n:Person) {clause} \
                 RETURN n.city AS city, COUNT(*) AS n GROUP BY n.city {having}"
            ),
        );
        if result.row_count == 0 {
            return Vec::new();
        }
        let mut groups: Vec<_> = value_rows_from_result(&result)
            .iter()
            .map(|row| format!("{:?} {:?}", row["city"], row["n"]))
            .collect();
        groups.sort();
        groups
    };
    let (none, kyoto) = ("Null Int64(1)", "Text(\"Kyoto\") Int64(2)");
    assert_eq!(groups("", ""), [none, kyoto]);
    assert_eq!(groups("", "HAVING COUNT(*) > 1"), [kyoto]);
    assert_eq!(groups("", "HAVING COUNT(*) < 2"), [none]);
    assert_eq!(groups("WHERE n.city = 'Kyoto'", ""), [kyoto]);
    assert_eq!(groups("WHERE n.city = 'Osaka'", ""), [""; 0]);
    assert_eq!(groups("WHERE n.age > 5", ""), [""; 0]);
}

/// A decimal of 34 digits keeps every one of them through the parameters, the property store, the
/// sum across shards and the rows; and a number is found by its value, whatever its type.
#[test]
fn federated_decimals_are_exact() {
    let env = install_federation();
    let person = ensure_vertex_label(&env, INDEX_VERTEX_LABEL);
    let age = ensure_property(&env, "age");
    ensure_property(&env, "price");
    create_vertex_property_index(
        &env,
        FEDERATED_VERTEX_LIFECYCLE_AGE,
        FEDERATED_VERTEX_LIFECYCLE_LABEL,
        "age",
        "federated_decimals_create_age",
    );
    let decimal = |text: &str| Value::Decimal(text.parse().expect("a decimal"));
    let prices = [
        (
            env.graph_source,
            1,
            decimal("99999999999999999999999999999999.10"),
        ),
        (env.graph_dest, 2, decimal("0.25")),
        (env.graph_dest, 3, Value::Float64(0.1)),
    ];
    for (graph, number, price) in prices {
        e2e_insert_vertex_with_label_and_property(&env, graph, person.raw(), age.raw(), number);
        gql_mutate_with_params_as_admin(
            &env,
            &format!("MATCH (n:Person {{age: {number}}}) SET n.price = $price"),
            vec![("price".to_string(), price)],
            &format!("federated_decimals_set_{number}"),
        );
    }

    let sum = gql_query_as_admin(
        &env,
        "MATCH (n:Person) WHERE n.age < 3 RETURN SUM(n.price) AS total",
    );
    assert_eq!(
        decode_single_value_row(&sum).get("total"),
        Some(&decimal("99999999999999999999999999999999.35")),
    );

    let found = gql_query_as_admin(
        &env,
        "MATCH (n:Person) WHERE n.price = CAST('0.10' AS DECIMAL) RETURN n.age AS age",
    );
    assert_eq!(
        decode_single_value_row(&found).get("age"),
        Some(&Value::Int64(3)),
    );
}

/// Consolidated federated vertex-index lifecycle for the four former contracts:
///
/// 1. `federated_gql_query_index_seeded_routes_to_hit_shard_only`
/// 2. `federated_gql_query_index_intersection_merges_matching_shards`
/// 3. `federated_gql_query_index_seeded_merges_across_shards`
/// 4. `federated_drop_index_property_eq_loses_federated_anchor`
///
/// One fresh multi-shard federation, unique lifecycle index names/values, and DROP last.
#[test]
fn federated_vertex_index_lifecycle() {
    let env = install_federation();
    let age = ensure_property(&env, "age");
    let score = ensure_property(&env, "score");

    create_vertex_property_index(
        &env,
        FEDERATED_VERTEX_LIFECYCLE_AGE,
        FEDERATED_VERTEX_LIFECYCLE_LABEL,
        "age",
        "federated_vertex_index_lifecycle_create_age",
    );
    create_vertex_property_index(
        &env,
        FEDERATED_VERTEX_LIFECYCLE_SCORE,
        FEDERATED_VERTEX_LIFECYCLE_LABEL,
        "score",
        "federated_vertex_index_lifecycle_create_score",
    );

    // Hit-shard-only routing: a value present on only one shard routes there.
    let hit_only = e2e_insert_vertex_with_property(
        &env,
        env.graph_source,
        age.raw(),
        FEDERATED_VERTEX_LIFECYCLE_HIT_AGE,
    );
    assert_eq!(hit_only.global_vertex_id.shard_id, SOURCE_SHARD);

    // Cross-shard merge: equal values on both shards fan out and merge both rows.
    let source_merge = e2e_insert_vertex_with_property(
        &env,
        env.graph_source,
        age.raw(),
        FEDERATED_VERTEX_LIFECYCLE_MERGE_AGE,
    );
    let dest_merge = e2e_insert_vertex_with_property(
        &env,
        env.graph_dest,
        age.raw(),
        FEDERATED_VERTEX_LIFECYCLE_MERGE_AGE,
    );
    assert_eq!(source_merge.global_vertex_id.shard_id, SOURCE_SHARD);
    assert_eq!(dest_merge.global_vertex_id.shard_id, DEST_SHARD);

    // Intersection: full matches on both shards merge; partial match on dest is sieved out.
    let _ = e2e_insert_vertex_with_two_properties(
        &env,
        env.graph_source,
        age.raw(),
        FEDERATED_VERTEX_LIFECYCLE_INTERSECTION_AGE,
        score.raw(),
        FEDERATED_VERTEX_LIFECYCLE_INTERSECTION_SCORE,
    );
    let _ = e2e_insert_vertex_with_two_properties(
        &env,
        env.graph_dest,
        age.raw(),
        FEDERATED_VERTEX_LIFECYCLE_INTERSECTION_AGE,
        score.raw(),
        FEDERATED_VERTEX_LIFECYCLE_INTERSECTION_SCORE,
    );
    let _ = e2e_insert_vertex_with_property(
        &env,
        env.graph_dest,
        age.raw(),
        FEDERATED_VERTEX_LIFECYCLE_INTERSECTION_AGE,
    );

    let encoding_key = gleaph_pocket_ic_tests::graph_element_id_encoding_key(
        &env.pic,
        env.admin,
        env.router,
        gleaph_pocket_ic_tests::GRAPH_NAME,
    );

    let hit_result = gql_query_as_admin(
        &env,
        &format!(
            "MATCH (n {{age: {FEDERATED_VERTEX_LIFECYCLE_HIT_AGE}}}) RETURN ELEMENT_ID(n) AS id"
        ),
    );
    assert_eq!(
        hit_result.row_count, 1,
        "unique age value routes to exactly one row"
    );
    let hit_ids = vertex_ids_from_result(&hit_result, "id", &encoding_key);
    assert_eq!(
        hit_ids[0].shard_id, SOURCE_SHARD,
        "hit-shard-only value landed on source shard"
    );

    let merge_result = gql_query_as_admin(
        &env,
        &format!(
            "MATCH (n {{age: {FEDERATED_VERTEX_LIFECYCLE_MERGE_AGE}}}) RETURN ELEMENT_ID(n) AS id"
        ),
    );
    assert_eq!(
        merge_result.row_count, 2,
        "equal age value merges rows from both shards"
    );
    let merge_shard_ids: std::collections::BTreeSet<_> =
        vertex_ids_from_result(&merge_result, "id", &encoding_key)
            .iter()
            .map(|id| id.shard_id)
            .collect();
    assert!(
        merge_shard_ids.contains(&SOURCE_SHARD) && merge_shard_ids.contains(&DEST_SHARD),
        "merge result must include both shards, got {merge_shard_ids:?}"
    );

    let intersection_result = gql_query_as_admin(
        &env,
        &format!(
            "MATCH (n {{age: {FEDERATED_VERTEX_LIFECYCLE_INTERSECTION_AGE}, score: {FEDERATED_VERTEX_LIFECYCLE_INTERSECTION_SCORE}}}) RETURN ELEMENT_ID(n) AS id"
        ),
    );
    assert_eq!(
        intersection_result.row_count, 2,
        "intersection merges only full matches across both shards"
    );
    let intersection_shard_ids: std::collections::BTreeSet<_> =
        vertex_ids_from_result(&intersection_result, "id", &encoding_key)
            .iter()
            .map(|id| id.shard_id)
            .collect();
    assert!(
        intersection_shard_ids.contains(&SOURCE_SHARD)
            && intersection_shard_ids.contains(&DEST_SHARD),
        "intersection result must include both shards, got {intersection_shard_ids:?}"
    );

    // Sieve check: the partial dest match is returned by a single-property lookup but excluded
    // from the intersection.
    let sieve_result = gql_query_as_admin(
        &env,
        &format!("MATCH (n {{age: {FEDERATED_VERTEX_LIFECYCLE_INTERSECTION_AGE}}}) RETURN n"),
    );
    assert_eq!(
        sieve_result.row_count, 3,
        "age-only lookup must include the partial match on the destination shard"
    );

    // DROP occurs last: removing the age index removes the only federated anchor for age
    // equality, so the federated merge query fails closed with an explicit no-index-anchor error.
    drop_vertex_property_index(
        &env,
        FEDERATED_VERTEX_LIFECYCLE_AGE,
        true,
        "federated_vertex_index_lifecycle_drop_age",
    );

    let err = gql_query_as_admin_expect_err(
        &env,
        &format!("MATCH (n {{age: {FEDERATED_VERTEX_LIFECYCLE_MERGE_AGE}}}) RETURN n"),
    );
    assert!(
        err.to_string().contains("no index anchor"),
        "expected federated dispatch without index anchor to fail, got: {err:?}"
    );
}

/// Consolidated lifecycle for the two former generic directed edge-index contracts:
///
/// 1. `standalone_gql_query_edge_index_seeded_property_eq`
/// 2. `standalone_drop_edge_index_property_eq_still_queries_via_scan` (generic edge index half)
///
/// Uses a unique edge label so the fixture cannot be contaminated by other lifecycle tests.
#[test]
fn single_shard_generic_edge_index_lifecycle() {
    let env = install_single_shard_federation();
    let weight = ensure_property(&env, "weight");
    let label = ensure_edge_label(&env, LIFECYCLE_EDGE_LABEL_GENERIC);

    create_edge_property_index(
        &env,
        LIFECYCLE_EDGE_WEIGHT_NAME,
        LIFECYCLE_EDGE_LABEL_GENERIC,
        "weight",
        "lifecycle_generic_create",
    );

    let source = e2e_insert_vertex(&env, env.graph_source);
    let target = e2e_insert_vertex(&env, env.graph_source);
    e2e_insert_directed_edge_with_property(
        &env,
        env.graph_source,
        source.local_vertex_id,
        target.local_vertex_id,
        label.raw(),
        weight.raw(),
        5,
    );

    let indexed = gql_query_as_admin(
        &env,
        "MATCH ()-[e:LifecycleKnowsGeneric {weight: 5}]->(b) RETURN e, b",
    );
    assert_eq!(
        indexed.row_count, 1,
        "generic edge index must seed directed equality lookup"
    );

    drop_vertex_property_index(
        &env,
        LIFECYCLE_EDGE_WEIGHT_NAME,
        true,
        "lifecycle_generic_drop",
    );

    let after_drop = gql_query_as_admin(
        &env,
        "MATCH ()-[e:LifecycleKnowsGeneric {weight: 5}]->(b) RETURN e, b",
    );
    assert_eq!(
        after_drop.row_count, 1,
        "scan fallback must still answer after DROP INDEX"
    );
}

/// Consolidated lifecycle for the former pointing-right directed edge-index contract
/// `standalone_gql_query_edge_index_pointing_right_ddl`, with new strengthened DROP coverage.
/// The post-DROP scan fallback assertion is not inherited from a former test; it was added here
/// to verify that dropping a pointing-right edge index leaves canonical edge data queryable.
///
/// Uses a unique edge label so the fixture cannot be contaminated by other lifecycle tests.
#[test]
fn single_shard_pointing_right_edge_index_lifecycle() {
    let env = install_single_shard_federation();
    let weight = ensure_property(&env, "weight");
    let label = ensure_edge_label(&env, LIFECYCLE_EDGE_LABEL_RIGHT);

    create_directed_edge_property_index(
        &env,
        LIFECYCLE_EDGE_WEIGHT_RIGHT_NAME,
        LIFECYCLE_EDGE_LABEL_RIGHT,
        "weight",
        "lifecycle_right_create",
    );

    let source = e2e_insert_vertex(&env, env.graph_source);
    let target = e2e_insert_vertex(&env, env.graph_source);
    e2e_insert_directed_edge_with_property(
        &env,
        env.graph_source,
        source.local_vertex_id,
        target.local_vertex_id,
        label.raw(),
        weight.raw(),
        5,
    );

    let indexed = gql_query_as_admin(
        &env,
        "MATCH ()-[e:LifecycleKnowsRight {weight: 5}]->(b) RETURN e, b",
    );
    assert_eq!(
        indexed.row_count, 1,
        "pointing-right edge index must seed directed equality lookup"
    );

    drop_vertex_property_index(
        &env,
        LIFECYCLE_EDGE_WEIGHT_RIGHT_NAME,
        true,
        "lifecycle_right_drop",
    );

    let after_drop = gql_query_as_admin(
        &env,
        "MATCH ()-[e:LifecycleKnowsRight {weight: 5}]->(b) RETURN e, b",
    );
    assert_eq!(
        after_drop.row_count, 1,
        "scan fallback must still answer after DROP INDEX"
    );
}

/// Consolidated lifecycle for the three former undirected edge-index contracts:
///
/// 1. `standalone_gql_query_edge_index_undirected_ddl`
/// 2. `standalone_gql_query_undirected_index_does_not_seed_directed_edge`
/// 3. `standalone_gql_query_undirected_symmetric_anonymous_endpoints`
///
/// The post-DROP scan fallback assertion is new strengthened coverage; the former standalone
/// DROP test only covered a generic (directed) edge index. Lifecycle ordering isolates the
/// no-index symmetric expansion, the indexed undirected expansion, the directed-insert subset
/// exclusion, and the post-DROP scan fallback, all with a unique edge label.
#[test]
fn single_shard_undirected_edge_index_lifecycle() {
    let env = install_single_shard_federation();
    let weight = ensure_property(&env, "weight");
    let label = ensure_edge_label(&env, LIFECYCLE_EDGE_LABEL_UNDIR);

    let a = e2e_insert_vertex(&env, env.graph_source);
    let b = e2e_insert_vertex(&env, env.graph_source);
    e2e_insert_undirected_edge_with_property(
        &env,
        env.graph_source,
        a.local_vertex_id,
        b.local_vertex_id,
        label.raw(),
        weight.raw(),
        5,
    );

    // Phase 1: anonymous endpoints on both sides expand the edge once per endpoint,
    // and the standalone scan path does not require a leading edge-index anchor.
    let anonymous = gql_query_as_admin(
        &env,
        "MATCH ()~[e:LifecycleKnowsUndir]~() WHERE e.weight = 5 RETURN e",
    );
    assert_eq!(
        anonymous.row_count, 2,
        "anonymous undirected expansion must return one row per endpoint without an index anchor"
    );

    // Phase 2: a post-CREATE Router GQL insert carries the active catalog and seeds
    // an undirected equality query without relying on a pre-index fixture posting.
    create_undirected_edge_property_index(
        &env,
        LIFECYCLE_EDGE_WEIGHT_UNDIR_NAME,
        LIFECYCLE_EDGE_LABEL_UNDIR,
        "weight",
        "lifecycle_undir_create",
    );

    let indexed_insert = gql_mutate_as_admin(
        &env,
        "INSERT (:Person)~[:LifecycleKnowsUndir {weight: 7}]~(:Project)",
        "lifecycle_undir_indexed_insert",
    );
    assert_eq!(
        indexed_insert, 0,
        "post-CREATE undirected GQL INSERT should return no rows"
    );

    let seeded = gql_query_as_admin(
        &env,
        "MATCH ()~[e:LifecycleKnowsUndir {weight: 7}]~() RETURN e",
    );
    assert_eq!(
        seeded.row_count, 1,
        "undirected-only index must seed undirected equality lookup"
    );

    // Directed inserts must not seed an undirected-only index (ADR 0012 subset rule).
    let directed_insert = gql_mutate_as_admin(
        &env,
        "INSERT (:Person)-[:LifecycleKnowsUndir {weight: 6}]->(:Project)",
        "lifecycle_undir_directed_insert",
    );
    assert_eq!(
        directed_insert, 0,
        "post-CREATE directed GQL INSERT should return no rows"
    );

    let undirected_after_directed = gql_query_as_admin(
        &env,
        "MATCH ()~[e:LifecycleKnowsUndir {weight: 6}]~() RETURN e",
    );
    assert_eq!(
        undirected_after_directed.row_count, 0,
        "directed insert must not seed an undirected-only edge index"
    );

    // Phase 4: dropping the index removes only derived routing state; canonical data
    // remains queryable by the standalone scan path.
    drop_vertex_property_index(
        &env,
        LIFECYCLE_EDGE_WEIGHT_UNDIR_NAME,
        true,
        "lifecycle_undir_drop",
    );

    let after_drop = gql_query_as_admin(
        &env,
        "MATCH ()~[e:LifecycleKnowsUndir {weight: 5}]~() RETURN e",
    );
    assert_eq!(
        after_drop.row_count, 2,
        "scan fallback must still answer after DROP INDEX (one row per anonymous endpoint)"
    );
}

/// Consolidated federated edge-index lifecycle for the three former contracts:
///
/// 1. `federated_gql_query_edge_index_undirected_ddl`
/// 2. `federated_gql_query_edge_index_pointing_right_ddl`
/// 3. `federated_drop_edge_index_property_eq_loses_federated_anchor`
///
/// One fresh multi-shard federation, separate labels/directions/values per contract,
/// all indexed assertions before DROP, and DROP last.
#[test]
fn federated_edge_index_lifecycle() {
    let env = install_federation();
    let weight = ensure_property(&env, "weight");
    let knows_undir = ensure_edge_label(&env, FEDERATED_EDGE_LIFECYCLE_LABEL_UNDIR);
    let knows_right = ensure_edge_label(&env, FEDERATED_EDGE_LIFECYCLE_LABEL_RIGHT);
    let knows_drop = ensure_edge_label(&env, FEDERATED_EDGE_LIFECYCLE_LABEL_DROP);

    create_undirected_edge_property_index(
        &env,
        FEDERATED_EDGE_LIFECYCLE_WEIGHT_UNDIR,
        FEDERATED_EDGE_LIFECYCLE_LABEL_UNDIR,
        "weight",
        "federated_edge_index_lifecycle_undir_create",
    );
    create_directed_edge_property_index(
        &env,
        FEDERATED_EDGE_LIFECYCLE_WEIGHT_RIGHT,
        FEDERATED_EDGE_LIFECYCLE_LABEL_RIGHT,
        "weight",
        "federated_edge_index_lifecycle_right_create",
    );
    create_edge_property_index(
        &env,
        FEDERATED_EDGE_LIFECYCLE_WEIGHT_DROP,
        FEDERATED_EDGE_LIFECYCLE_LABEL_DROP,
        "weight",
        "federated_edge_index_lifecycle_drop_create",
    );

    // Undirected DDL: one undirected edge per shard, indexed undirected expansion.
    let undir_source_a = e2e_insert_vertex(&env, env.graph_source);
    let undir_target_a = e2e_insert_vertex(&env, env.graph_source);
    e2e_insert_undirected_edge_with_property(
        &env,
        env.graph_source,
        undir_source_a.local_vertex_id,
        undir_target_a.local_vertex_id,
        knows_undir.raw(),
        weight.raw(),
        FEDERATED_EDGE_LIFECYCLE_WEIGHT_VALUE_UNDIR,
    );
    let undir_source_b = e2e_insert_vertex(&env, env.graph_dest);
    let undir_target_b = e2e_insert_vertex(&env, env.graph_dest);
    e2e_insert_undirected_edge_with_property(
        &env,
        env.graph_dest,
        undir_source_b.local_vertex_id,
        undir_target_b.local_vertex_id,
        knows_undir.raw(),
        weight.raw(),
        FEDERATED_EDGE_LIFECYCLE_WEIGHT_VALUE_UNDIR,
    );

    // Pointing-right DDL: one directed edge per shard, indexed directed expansion.
    let right_source_a = e2e_insert_vertex(&env, env.graph_source);
    let right_target_a = e2e_insert_vertex(&env, env.graph_source);
    e2e_insert_directed_edge_with_property(
        &env,
        env.graph_source,
        right_source_a.local_vertex_id,
        right_target_a.local_vertex_id,
        knows_right.raw(),
        weight.raw(),
        FEDERATED_EDGE_LIFECYCLE_WEIGHT_VALUE_RIGHT,
    );
    let right_source_b = e2e_insert_vertex(&env, env.graph_dest);
    let right_target_b = e2e_insert_vertex(&env, env.graph_dest);
    e2e_insert_directed_edge_with_property(
        &env,
        env.graph_dest,
        right_source_b.local_vertex_id,
        right_target_b.local_vertex_id,
        knows_right.raw(),
        weight.raw(),
        FEDERATED_EDGE_LIFECYCLE_WEIGHT_VALUE_RIGHT,
    );

    // Drop-anchor DDL: one directed edge per shard, indexed directed expansion, then drop.
    let drop_source_a = e2e_insert_vertex(&env, env.graph_source);
    let drop_target_a = e2e_insert_vertex(&env, env.graph_source);
    e2e_insert_directed_edge_with_property(
        &env,
        env.graph_source,
        drop_source_a.local_vertex_id,
        drop_target_a.local_vertex_id,
        knows_drop.raw(),
        weight.raw(),
        FEDERATED_EDGE_LIFECYCLE_WEIGHT_VALUE_DROP,
    );
    let drop_source_b = e2e_insert_vertex(&env, env.graph_dest);
    let drop_target_b = e2e_insert_vertex(&env, env.graph_dest);
    e2e_insert_directed_edge_with_property(
        &env,
        env.graph_dest,
        drop_source_b.local_vertex_id,
        drop_target_b.local_vertex_id,
        knows_drop.raw(),
        weight.raw(),
        FEDERATED_EDGE_LIFECYCLE_WEIGHT_VALUE_DROP,
    );

    let encoding_key = gleaph_pocket_ic_tests::graph_element_id_encoding_key(
        &env.pic,
        env.admin,
        env.router,
        gleaph_pocket_ic_tests::GRAPH_NAME,
    );

    // Indexed assertions before any DROP: each query returns one row per shard, and the
    // decoded bound endpoint `b` must originate from both shards.
    let undir_query = format!(
        "MATCH ()~[e:{FEDERATED_EDGE_LIFECYCLE_LABEL_UNDIR} {{weight: {FEDERATED_EDGE_LIFECYCLE_WEIGHT_VALUE_UNDIR}}}]~(b) RETURN e, ELEMENT_ID(b) AS b_id"
    );
    let undir_result = gql_query_as_admin(&env, &undir_query);
    assert_eq!(
        undir_result.row_count, 2,
        "undirected DDL must return one indexed row per edge across shards"
    );
    assert_edge_result_spans_both_shards(&undir_result, &encoding_key, "undirected DDL");

    let right_query = format!(
        "MATCH ()-[e:{FEDERATED_EDGE_LIFECYCLE_LABEL_RIGHT} {{weight: {FEDERATED_EDGE_LIFECYCLE_WEIGHT_VALUE_RIGHT}}}]->(b) RETURN e, ELEMENT_ID(b) AS b_id"
    );
    let right_result = gql_query_as_admin(&env, &right_query);
    assert_eq!(
        right_result.row_count, 2,
        "pointing-right DDL must return one indexed row per edge across shards"
    );
    assert_edge_result_spans_both_shards(&right_result, &encoding_key, "pointing-right DDL");

    let drop_query = format!(
        "MATCH ()-[e:{FEDERATED_EDGE_LIFECYCLE_LABEL_DROP} {{weight: {FEDERATED_EDGE_LIFECYCLE_WEIGHT_VALUE_DROP}}}]->(b) RETURN e, ELEMENT_ID(b) AS b_id"
    );
    let drop_indexed = gql_query_as_admin(&env, &drop_query);
    assert_eq!(
        drop_indexed.row_count, 2,
        "generic directed edge DDL must return one indexed row per edge across shards before DROP"
    );
    assert_edge_result_spans_both_shards(
        &drop_indexed,
        &encoding_key,
        "generic directed edge DDL before DROP",
    );

    // DROP occurs last: the generic directed edge index is the only anchor for the drop query.
    drop_vertex_property_index(
        &env,
        FEDERATED_EDGE_LIFECYCLE_WEIGHT_DROP,
        true,
        "federated_edge_index_lifecycle_drop",
    );

    let err = gql_query_as_admin_expect_err(&env, &drop_query);
    assert!(
        err.to_string().contains("no index anchor"),
        "expected federated edge dispatch without index anchor to fail, got: {err:?}"
    );
}

/// Cypher dialect E2E through the router: `labels(n)`, `label(n)`, and `type(e)` reach the graph
/// shard's executor (enabled by default since cypher is part of the canister build).
#[test]
fn single_shard_cypher_label_and_type_projections() {
    let env = install_single_shard_federation();

    gql_mutate_as_admin(
        &env,
        "INSERT (:Person {name: 'alice'})-[:KNOWS]->(:Person {name: 'bob'})",
        "single_shard_cypher_label_and_type_projections_insert",
    );

    let labels = gql_query_as_admin(
        &env,
        "MATCH (n:Person) WHERE n.name = 'alice' RETURN labels(n) AS labels",
    );
    assert_eq!(labels.row_count, 1);
    let labels_row = decode_single_value_row(&labels);
    assert_eq!(
        labels_row.get("labels"),
        Some(&Value::List(vec![Value::Text("Person".to_string())]))
    );

    let single = gql_query_as_admin(
        &env,
        "MATCH (n:Person) WHERE n.name = 'alice' RETURN label(n) AS label",
    );
    assert_eq!(single.row_count, 1);
    let single_row = decode_single_value_row(&single);
    assert_eq!(
        single_row.get("label"),
        Some(&Value::Text("Person".to_string()))
    );

    let typ = gql_query_as_admin(&env, "MATCH (a)-[e:KNOWS]->(b) RETURN type(e) AS typ");
    assert_eq!(typ.row_count, 1);
    let typ_row = decode_single_value_row(&typ);
    assert_eq!(typ_row.get("typ"), Some(&Value::Text("KNOWS".to_string())));
}

/// One-sided and two-sided range predicates on an indexed edge property must return the exact
/// expected edge sets through the seeded single-shard path (GAP-2026-07-29-003).
#[test]
fn single_shard_edge_index_match_range() {
    const EDGE_RANGE_LABEL: &str = "RangeKnowsSingle";
    let env = install_single_shard_federation();
    let weight = ensure_property(&env, "weight");
    let label = ensure_edge_label(&env, EDGE_RANGE_LABEL);

    // Create before inserts so every edge is posted into the ordered edge index.
    create_edge_property_index(
        &env,
        "pocket_ic_edge_range_weight",
        EDGE_RANGE_LABEL,
        "weight",
        "edge_range_create_weight",
    );

    const WEIGHT_A: i64 = 10;
    const WEIGHT_B: i64 = 20;
    const WEIGHT_C: i64 = 30;
    const WEIGHT_D: i64 = 40;
    for value in [WEIGHT_A, WEIGHT_B, WEIGHT_C, WEIGHT_D] {
        let source = e2e_insert_vertex(&env, env.graph_source);
        let target = e2e_insert_vertex(&env, env.graph_source);
        e2e_insert_directed_edge_with_property(
            &env,
            env.graph_source,
            source.local_vertex_id,
            target.local_vertex_id,
            label.raw(),
            weight.raw(),
            value,
        );
    }

    let assert_range_matches = |query: String, expected_weights: &[i64], context: &str| {
        let result = gql_query_as_admin(&env, &query);
        let mut got: Vec<i64> = value_rows_from_result(&result)
            .into_iter()
            .map(|row| match row.get("w") {
                Some(Value::Int64(value)) => *value,
                other => panic!("{context}: expected int column, got {other:?}"),
            })
            .collect();
        got.sort_unstable();
        let mut expected = expected_weights.to_vec();
        expected.sort_unstable();
        assert_eq!(got, expected, "{context}");
    };

    // One-sided bounds in both directions.
    assert_range_matches(
        format!(
            "MATCH ()-[e:{EDGE_RANGE_LABEL}]->() WHERE e.weight >= {WEIGHT_C} RETURN e.weight AS w"
        ),
        &[WEIGHT_C, WEIGHT_D],
        "edge Ge one-sided range",
    );
    assert_range_matches(
        format!(
            "MATCH ()-[e:{EDGE_RANGE_LABEL}]->() WHERE e.weight > {WEIGHT_C} RETURN e.weight AS w"
        ),
        &[WEIGHT_D],
        "edge Gt one-sided range",
    );
    assert_range_matches(
        format!(
            "MATCH ()-[e:{EDGE_RANGE_LABEL}]->() WHERE e.weight <= {WEIGHT_B} RETURN e.weight AS w"
        ),
        &[WEIGHT_A, WEIGHT_B],
        "edge Le one-sided range",
    );
    assert_range_matches(
        format!(
            "MATCH ()-[e:{EDGE_RANGE_LABEL}]->() WHERE e.weight < {WEIGHT_B} RETURN e.weight AS w"
        ),
        &[WEIGHT_A],
        "edge Lt one-sided range",
    );

    // Two-sided AND form.
    assert_range_matches(
        format!(
            "MATCH ()-[e:{EDGE_RANGE_LABEL}]->() WHERE e.weight >= {WEIGHT_B} AND e.weight <= {WEIGHT_C} \
             RETURN e.weight AS w"
        ),
        &[WEIGHT_B, WEIGHT_C],
        "edge two-sided range conjunction",
    );
}

/// Federated edge range: one indexed directed edge per shard must both satisfy the seeded
/// domain-clamped range, and a same-property Text posting must never leak into a numeric
/// literal's result set (0270 comparison-domain clamp reused across shards).
#[test]
fn federated_edge_index_match_range_with_domain_clamp() {
    const FED_RANGE_LABEL: &str = "FederatedRangeKnows";
    let env = install_federation();
    let weight = ensure_property(&env, "weight");
    let label = ensure_edge_label(&env, FED_RANGE_LABEL);

    create_edge_property_index(
        &env,
        "pocket_ic_federated_edge_range_weight",
        FED_RANGE_LABEL,
        "weight",
        "federated_edge_range_create_weight",
    );

    // One numeric edge per shard.
    for (shard, value) in [(env.graph_source, 100i64), (env.graph_dest, 200i64)] {
        let source = e2e_insert_vertex(&env, shard);
        let target = e2e_insert_vertex(&env, shard);
        e2e_insert_directed_edge_with_property(
            &env,
            shard,
            source.local_vertex_id,
            target.local_vertex_id,
            label.raw(),
            weight.raw(),
            value,
        );
    }

    // Mixed-domain leakage reuse: TEXT postings under the same property on both shards.
    let mut text_mutation_key = 0usize;
    for _shard in [env.graph_source, env.graph_dest] {
        text_mutation_key += 1;
        gql_mutate_as_admin(
            &env,
            &format!("INSERT (:Person)-[:{FED_RANGE_LABEL} {{weight: 'alpha'}}]->(:Project)"),
            &format!("federated_edge_range_text_insert_{text_mutation_key}"),
        );
    }
    let assert_weights = |query: String, expected: &[i64], context: &str| {
        let result = gql_query_as_admin(&env, &query);
        let mut got: Vec<i64> = Vec::new();
        for row in value_rows_from_result(&result) {
            match row.get("w") {
                // Any non-numeric row inside a numeric literal's result set is exactly the
                // mixed-domain leakage this assertion exists to catch.
                Some(Value::Int64(value)) => got.push(*value),
                other => panic!("{context}: wrong-domain row leaked: {other:?}"),
            }
        }
        got.sort_unstable();
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(got, expected, "{context}");
    };

    assert_weights(
        format!("MATCH ()-[e:{FED_RANGE_LABEL}]->() WHERE e.weight >= 150 RETURN e.weight AS w"),
        &[200],
        "federated edge Ge across shards excludes text rows",
    );
    assert_weights(
        format!("MATCH ()-[e:{FED_RANGE_LABEL}]->() WHERE e.weight < 150 RETURN e.weight AS w"),
        &[100],
        "federated edge Lt across shards excludes text rows",
    );

    // The text literal's own domain returns exactly the text rows (one per shard), proving
    // the clamp is per-literal rather than property-global.
    let text_result = gql_query_as_admin(
        &env,
        &format!(
            "MATCH ()-[e:{FED_RANGE_LABEL}]->() WHERE e.weight >= 'alpha' RETURN e.weight AS w"
        ),
    );
    let mut got_text: Vec<String> = Vec::new();
    for row in value_rows_from_result(&text_result) {
        match row.get("w") {
            Some(Value::Text(text)) => got_text.push(text.clone()),
            other => panic!("text range leaked a wrong-domain row: {other:?}"),
        }
    }
    got_text.sort();
    assert_eq!(
        got_text,
        vec!["alpha".to_string(), "alpha".to_string()],
        "text literal range returns exactly the two text rows (one per shard)"
    );
}

/// ADR 0073 (planner anchors): a nested-record leaf index serves MATCH equality
/// and range anchors across a multi-shard federation. Success itself proves the anchor
/// path — the engine rejects unseeded leading index scans on graph shards, so these rows
/// can only be returned when the Router extracted a dotted-leaf seed probe from the plan,
/// and each seeded row is revalidated by the residual nested predicate.
#[test]
fn federated_vertex_nested_leaf_index_match_equality_and_range() {
    const NESTED_LEAF: &str = "nested_stats.score";
    let env = install_federation();

    create_vertex_property_index(
        &env,
        "pocket_ic_nested_leaf_score",
        INDEX_VERTEX_LABEL,
        NESTED_LEAF,
        "nested_leaf_create_score",
    );

    let mut key = 0usize;
    let mut next_key = || {
        key += 1;
        format!("nested_leaf_insert_{key}")
    };
    for score in [10_i64, 30, 200] {
        gql_mutate_as_admin(
            &env,
            &format!("INSERT (:{INDEX_VERTEX_LABEL} {{ nested_stats: {{score: {score}}} }})"),
            &next_key(),
        );
    }
    // Absence shape: a vertex without the root record must never match the leaf.
    gql_mutate_as_admin(
        &env,
        &format!("INSERT (:{INDEX_VERTEX_LABEL})"),
        &next_key(),
    );

    let assert_scores = |query: String, expected: &[i64], context: &str| {
        let result = gql_query_as_admin(&env, &query);
        let mut got: Vec<i64> = Vec::new();
        for row in value_rows_from_result(&result) {
            match row.get("v") {
                Some(Value::Int64(value)) => got.push(*value),
                other => panic!("{context}: expected int64 column, got {other:?}"),
            }
        }
        got.sort_unstable();
        let mut expected = expected.to_vec();
        expected.sort_unstable();
        assert_eq!(got, expected, "{context}");
    };

    assert_scores(
        format!("MATCH (n) WHERE n.{NESTED_LEAF} = 30 RETURN n.{NESTED_LEAF} AS v"),
        &[30],
        "nested equality anchor returns exactly the matching record",
    );
    assert_scores(
        format!("MATCH (n) WHERE n.{NESTED_LEAF} >= 30 RETURN n.{NESTED_LEAF} AS v"),
        &[30, 200],
        "nested range anchor covers both shards",
    );
    assert_scores(
        format!("MATCH (n) WHERE n.{NESTED_LEAF} < 30 RETURN n.{NESTED_LEAF} AS v"),
        &[10],
        "nested range anchor excludes the absence shape",
    );
}
