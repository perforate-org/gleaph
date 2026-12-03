//! PocketIC coverage for ADR 0034: `SEARCH ... WHERE` equality conjunction.
//!
//! Semantics under test:
//!   `C_i` = `property_index_equal(Document, property_i, value_i)`
//!   C   = `INTERSECT_i` `C_i`  (bounded by `MAX_EQUALITY_INTERSECTION_ARMS`)
//!   result = `vector_top_k(document_embedding, subjects = C, limit)`
//!
//! - Candidate membership is the exact label-scoped Property Index intersection before vector ranking.
//! - A vertex matching only one arm cannot consume a top-k position, even if it is globally nearer.
//! - Slice 13 extends pure equality conjunctions from two to up to eight arms.

#![expect(
    clippy::expect_used,
    reason = "test helpers report a failure by panicking, as the test itself would"
)]
#![cfg_attr(
    test,
    expect(
        clippy::as_conversions,
        clippy::cast_precision_loss,
        clippy::fn_params_excessive_bools,
        clippy::indexing_slicing,
        clippy::needless_pass_by_value,
        clippy::wildcard_enum_match_arm,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

use candid::{Decode, Encode, Principal};
use gleaph_gql::Value;
use gleaph_gql_ic::GqlWireRows;
use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::federation::{RouterError, ShardId};
use gleaph_graph_kernel::plan_exec::GqlQueryResult;
use gleaph_graph_kernel::plan_exec::ReadMode;
use gleaph_graph_kernel::vector_index::{
    VectorEmbeddingSyncOp, VectorEncoding, VectorMetric, VectorSubject,
};
use gleaph_pocket_ic_tests::{
    FederationEnv, GRAPH_NAME, create_vertex_property_index, e2e_insert_edge_with_label,
    e2e_insert_vertex_with_label, e2e_insert_vertex_with_label_and_two_properties,
    e2e_set_vertex_property, ensure_edge_label, ensure_property, ensure_vertex_label,
    gql_query_with_params_as_admin, install_federation, install_vector_canister,
};
use gleaph_router::types::{AdminAttachVectorIndexShardArgs, RegisterVectorIndexArgs};

const EMBEDDING_NAME: &str = "adr0034_doc_vec";
const INDEX_ID: u32 = 1;
const DIMS: u16 = 16;

fn vec_bytes(value: f32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(DIMS as usize * 4);
    for _ in 0..DIMS {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn register_vector_index(env: &FederationEnv, metric: VectorMetric, target: Principal) {
    let args = RegisterVectorIndexArgs {
        logical_graph_name: GRAPH_NAME.to_string(),
        embedding_name: EMBEDDING_NAME.to_string(),
        index_id: INDEX_ID,
        dims: DIMS,
        labels: vec!["Document".to_string()],
        metric: Some(metric),
        encoding: None,
        target: Some(target),
        if_not_exists: false,
    };
    // The router resolves registration labels fail-closed against interned names, so intern the
    // fixture's labels before registering (ensure is idempotent; later test code re-ensures the
    // same names and observes the same VertexLabelId).
    for label in &args.labels {
        ensure_vertex_label(env, label);
    }
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "admin_register_vector_index",
            Encode!(&args).expect("encode register"),
        )
        .expect("admin_register_vector_index call");
    let _: bool = Decode!(&bytes, Result<bool, RouterError>)
        .expect("decode register result")
        .expect("register vector index");
}

fn set_dispatch_activation(env: &FederationEnv, enabled: bool) {
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "set_vector_dispatch_enabled",
            Encode!(&enabled).expect("encode activation"),
        )
        .expect("admin_set_vector_dispatch_activation call");
    let _: () = Decode!(&bytes, Result<(), RouterError>)
        .expect("decode activation result")
        .expect("set activation");
}

fn set_graph_vector_routing(env: &FederationEnv, graph: Principal, vector: Principal) {
    let bytes = env
        .pic
        .update_call(
            graph,
            env.router,
            "admin_set_vector_canister",
            Encode!(&vector).expect("encode set vector routing"),
        )
        .expect("admin_set_vector_canister call");
    let _: () = Decode!(&bytes, Result<(), String>)
        .expect("decode set vector routing")
        .expect("graph accepts vector routing");
}

fn attach_shard_to_vector(
    env: &FederationEnv,
    vector: Principal,
    graph_id: GraphId,
    shard_id: ShardId,
    shard_canister: Principal,
) {
    let bytes = env
        .pic
        .update_call(
            vector,
            env.router,
            "admin_attach_shard_canister",
            Encode!(&graph_id, &shard_id, &shard_canister).expect("encode vector attach"),
        )
        .expect("vector admin_attach_shard_canister call");
    let _: () = Decode!(&bytes, Result<(), String>)
        .expect("decode vector attach")
        .expect("vector accepts shard");
}

fn attach_shard(env: &FederationEnv, shard_id: ShardId, vector: Principal) {
    let args = AdminAttachVectorIndexShardArgs {
        logical_graph_name: GRAPH_NAME.to_string(),
        shard_id,
        vector_canister: vector,
    };
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "attach_vector_shard",
            Encode!(&args).expect("encode attach"),
        )
        .expect("admin_attach_vector_index_shard call");
    let _: () = Decode!(&bytes, Result<(), RouterError>)
        .expect("decode attach result")
        .expect("attach shard");
}

fn router_graph_id(env: &FederationEnv) -> GraphId {
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "get_graph_id",
            Encode!(&GRAPH_NAME.to_string()).expect("encode lookup"),
        )
        .expect("lookup_graph_id call");
    Decode!(&bytes, Result<GraphId, RouterError>)
        .expect("decode lookup_graph_id")
        .expect("graph id")
}

fn enable_vector_dispatch(env: &FederationEnv, vector: Principal) {
    let graph_id = router_graph_id(env);
    set_dispatch_activation(env, true);
    set_graph_vector_routing(env, env.graph_source, vector);
    set_graph_vector_routing(env, env.graph_dest, vector);
    attach_shard_to_vector(env, vector, graph_id, ShardId::new(0), env.graph_source);
    attach_shard_to_vector(env, vector, graph_id, ShardId::new(1), env.graph_dest);
    attach_shard(env, ShardId::new(0), vector);
    attach_shard(env, ShardId::new(1), vector);
}

fn seed_embedding(
    env: &FederationEnv,
    vector: Principal,
    shard_canister: Principal,
    vertex_id: u32,
    value: f32,
) {
    let op = VectorEmbeddingSyncOp {
        index_id: INDEX_ID,
        embedding_name_id: 0,
        subject: VectorSubject::Vertex {
            shard_id: ShardId::new(0),
            vertex_id,
        },
        mutation_id: 1,
        encoding: VectorEncoding::F32,
        dims: DIMS,
        metric: VectorMetric::L2Squared,
        bytes: vec_bytes(value),
        remove: false,
    };
    let bytes = env
        .pic
        .update_call(
            vector,
            shard_canister,
            "vector_upsert",
            Encode!(&op).expect("encode upsert"),
        )
        .expect("vector_upsert call");
    let _: () = Decode!(
        &bytes,
        Result<(), gleaph_graph_kernel::vector_index::VectorCanisterError>
    )
    .expect("decode upsert result")
    .expect("seed embedding");
}

fn extract_rows(
    result: GqlQueryResult,
) -> Vec<std::collections::BTreeMap<String, gleaph_gql_ic::GqlWireValue>> {
    let rows_blob = result.rows_blob.expect("rows blob");
    let wire = GqlWireRows::decode_blob(&rows_blob).expect("decode rows");
    wire.rows
        .into_iter()
        .map(|row| row.columns.into_iter().collect())
        .collect()
}

fn gql_query_with_params_as_admin_result(
    env: &FederationEnv,
    query: &str,
    params: Vec<u8>,
) -> Result<GqlQueryResult, RouterError> {
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "gql_query",
            Encode!(&query.to_string(), &params, &ReadMode::Eventual).expect("encode gql_query"),
        )
        .expect("gql_query call");
    Decode!(&bytes, Result<GqlQueryResult, RouterError>).expect("decode gql_query result")
}

fn encode_query_param(value: f32) -> Vec<u8> {
    gleaph_gql_ic::wire::encode_gql_params_blob(vec![(
        "query".to_string(),
        Value::Bytes(vec_bytes(value)),
    )])
    .expect("encode params")
}

// ---------------------------------------------------------------------------
// Fixture family: common two-arm equality conjunction
// ---------------------------------------------------------------------------

/// Immutable state for `d.cat_id = 1 AND d.tenant_id = 1` scenarios.
///
/// Former tests mapped to methods:
/// - `search_where_conjunction_excludes_globally_nearer_one_arm_vertices`
/// - `search_where_conjunction_parameter_predicates`
/// - `search_where_conjunction_empty_result_aggregate`
struct CommonConjunctionFixture<'a> {
    env: &'a FederationEnv,
}

impl<'a> CommonConjunctionFixture<'a> {
    fn new(env: &'a FederationEnv, vector: Principal) -> Self {
        register_vector_index(env, VectorMetric::L2Squared, vector);
        enable_vector_dispatch(env, vector);

        let doc_label_id = ensure_vertex_label(env, "Document");
        let cat_id = ensure_property(env, "cat_id");
        let tenant_id = ensure_property(env, "tenant_id");
        create_vertex_property_index(
            env,
            "document_cat_id_idx",
            "Document",
            "cat_id",
            "create_document_cat_id_idx",
        );
        create_vertex_property_index(
            env,
            "document_tenant_id_idx",
            "Document",
            "tenant_id",
            "create_document_tenant_id_idx",
        );

        // Insert three documents:
        // - doc_match:  cat=1, tenant=1, vector 2.0 (distance 64 from query 0.0)
        // - doc_one:    cat=1, tenant=2, vector 0.0 (distance 0) — matches only one arm
        // - doc_other:  cat=2, tenant=1, vector 0.0 (distance 0) — matches only one arm
        let doc_match = e2e_insert_vertex_with_label_and_two_properties(
            env,
            env.graph_source,
            doc_label_id.raw(),
            cat_id.raw(),
            1,
            tenant_id.raw(),
            1,
        );
        let doc_one = e2e_insert_vertex_with_label_and_two_properties(
            env,
            env.graph_source,
            doc_label_id.raw(),
            cat_id.raw(),
            1,
            tenant_id.raw(),
            2,
        );
        let doc_other = e2e_insert_vertex_with_label_and_two_properties(
            env,
            env.graph_source,
            doc_label_id.raw(),
            cat_id.raw(),
            2,
            tenant_id.raw(),
            1,
        );

        seed_embedding(
            env,
            vector,
            env.graph_source,
            doc_match.local_vertex_id,
            2.0,
        );
        seed_embedding(env, vector, env.graph_source, doc_one.local_vertex_id, 0.0);
        seed_embedding(
            env,
            vector,
            env.graph_source,
            doc_other.local_vertex_id,
            0.0,
        );

        Self { env }
    }

    /// Former: `search_where_conjunction_excludes_globally_nearer_one_arm_vertices`.
    fn two_arm_membership_excludes_nearer_one_arm_vertices(&self) {
        let query = format!(
            "MATCH (d:Document) \
             SEARCH d IN ( \
               VECTOR INDEX {EMBEDDING_NAME} FOR $query \
               WHERE d.cat_id = 1 AND d.tenant_id = 1 \
               LIMIT 1 \
             ) DISTANCE AS distance \
             RETURN ELEMENT_ID(d), distance \
             ORDER BY distance ASC"
        );

        let result = gql_query_with_params_as_admin(self.env, &query, encode_query_param(0.0));
        assert_eq!(
            result.row_count, 1,
            "only the document matching both arms should survive intersection"
        );

        let rows = extract_rows(result);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get("distance"),
            Some(&gleaph_gql_ic::GqlWireValue::Float64(
                2.0_f64.powi(2) * 16.0_f64
            )),
            "doc_match at 2.0 must win, not the nearer one-arm vertices at 0.0"
        );
    }

    /// Former: `search_where_conjunction_parameter_predicates`.
    fn parameter_predicates(&self) {
        let query = format!(
            "MATCH (d:Document) \
             SEARCH d IN ( \
               VECTOR INDEX {EMBEDDING_NAME} FOR $query \
               WHERE d.cat_id = $cat AND d.tenant_id = $tenant \
               LIMIT 10 \
             ) DISTANCE AS distance \
             RETURN ELEMENT_ID(d), distance \
             ORDER BY distance ASC"
        );
        let params = gleaph_gql_ic::wire::encode_gql_params_blob(vec![
            ("query".to_string(), Value::Bytes(vec_bytes(0.0))),
            ("cat".to_string(), Value::Int64(1)),
            ("tenant".to_string(), Value::Int64(1)),
        ])
        .expect("encode params");

        let result = gql_query_with_params_as_admin(self.env, &query, params);
        assert_eq!(result.row_count, 1, "expected one intersection match");

        let rows = extract_rows(result);
        assert_eq!(rows.len(), 1);
    }

    /// Former: `search_where_conjunction_empty_result_aggregate`.
    fn empty_result_aggregate(&self) {
        let query = format!(
            "MATCH (d:Document) \
             SEARCH d IN ( \
               VECTOR INDEX {EMBEDDING_NAME} FOR $query \
               WHERE d.cat_id = 999 AND d.tenant_id = 1 \
               LIMIT 10 \
             ) DISTANCE AS distance \
             RETURN count(*) AS n"
        );

        let result = gql_query_with_params_as_admin(self.env, &query, encode_query_param(0.0));
        assert_eq!(
            result.row_count, 1,
            "empty candidate set must still produce one aggregate row"
        );

        let rows = extract_rows(result);
        assert_eq!(rows.len(), 1);
        match rows[0].get("n").expect("count column") {
            gleaph_gql_ic::GqlWireValue::Int64(v) => assert_eq!(*v, 0, "count must be zero"),
            other => panic!("count must be Int64 0, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Fixture family: eight-way equality conjunction boundary
// ---------------------------------------------------------------------------

/// Immutable state for up-to-eight-arm equality intersection.
///
/// Former tests mapped to methods:
/// - `search_where_eight_way_conjunction_excludes_globally_nearer_partial_match`
/// - `search_where_nine_arm_equality_conjunction_is_rejected` (now seventeen arms, past the
///   16-arm bound)
struct EightWayConjunctionFixture<'a> {
    env: &'a FederationEnv,
}

impl<'a> EightWayConjunctionFixture<'a> {
    fn new(env: &'a FederationEnv, vector: Principal) -> Self {
        register_vector_index(env, VectorMetric::L2Squared, vector);
        enable_vector_dispatch(env, vector);

        let doc_label_id = ensure_vertex_label(env, "Document");
        let property_ids: Vec<_> = (0..8)
            .map(|i| ensure_property(env, &format!("filter_p{i}")))
            .collect();
        for i in 0..8 {
            create_vertex_property_index(
                env,
                &format!("document_filter_p{i}_idx"),
                "Document",
                &format!("filter_p{i}"),
                &format!("create_document_filter_p{i}_idx"),
            );
        }

        // doc_match shares the target value 1 across all eight filter properties.
        let doc_match = e2e_insert_vertex_with_label(env, env.graph_source, doc_label_id.raw());
        for pid in &property_ids {
            e2e_set_vertex_property(
                env,
                env.graph_source,
                doc_match.local_vertex_id.into(),
                pid.raw(),
                1,
            );
        }

        // Create one partial-match adversary per arm, each missing a different property.
        // Every one is globally nearer than doc_match so the test fails if any arm's sieve is skipped.
        for omitted in 0..8 {
            let doc_partial =
                e2e_insert_vertex_with_label(env, env.graph_source, doc_label_id.raw());
            for (i, pid) in property_ids.iter().enumerate() {
                if i == omitted {
                    continue;
                }
                e2e_set_vertex_property(
                    env,
                    env.graph_source,
                    doc_partial.local_vertex_id.into(),
                    pid.raw(),
                    1,
                );
            }
            seed_embedding(
                env,
                vector,
                env.graph_source,
                doc_partial.local_vertex_id,
                0.0f32 + (omitted as f32) * 0.01f32,
            );
        }

        seed_embedding(
            env,
            vector,
            env.graph_source,
            doc_match.local_vertex_id,
            2.0,
        );

        Self { env }
    }

    /// Former: `search_where_eight_way_conjunction_excludes_globally_nearer_partial_match`.
    fn eight_way_excludes_globally_nearer_partial_match(&self) {
        let arms: Vec<String> = (0..8).map(|i| format!("d.filter_p{i} = 1")).collect();
        let where_clause = arms.join(" AND ");
        let query = format!(
            "MATCH (d:Document) \
             SEARCH d IN ( \
               VECTOR INDEX {EMBEDDING_NAME} FOR $query \
               WHERE {where_clause} \
               LIMIT 1 \
             ) DISTANCE AS distance \
             RETURN ELEMENT_ID(d), distance \
             ORDER BY distance ASC"
        );

        let result = gql_query_with_params_as_admin(self.env, &query, encode_query_param(0.0));
        assert_eq!(
            result.row_count, 1,
            "only the document matching all eight arms should survive intersection"
        );

        let rows = extract_rows(result);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get("distance"),
            Some(&gleaph_gql_ic::GqlWireValue::Float64(
                2.0_f64.powi(2) * 16.0_f64
            )),
            "doc_match at 2.0 must win, not the nearer partial match at 0.0"
        );
    }

    /// Former: `search_where_nine_arm_equality_conjunction_is_rejected`. The bound is
    /// `MAX_EQUALITY_INTERSECTION_ARMS` (16), so one arm past it is rejected before any index
    /// lookup.
    fn seventeen_arm_rejected(&self) {
        let arms: Vec<String> = (0..17).map(|i| format!("d.filter_p{i} = 1")).collect();
        let where_clause = arms.join(" AND ");
        let query = format!(
            "MATCH (d:Document) \
             SEARCH d IN ( \
               VECTOR INDEX {EMBEDDING_NAME} FOR $query \
               WHERE {where_clause} \
               LIMIT 1 \
             ) DISTANCE AS distance \
             RETURN ELEMENT_ID(d), distance \
             ORDER BY distance ASC"
        );

        let err = gql_query_with_params_as_admin_result(self.env, &query, encode_query_param(0.0))
            .expect_err("seventeen equality arms must be rejected");
        assert!(
            err.to_string().contains("at most 16 equality"),
            "seventeen arms must fail with an explicit arm-count error, got {err}"
        );
    }
}

// ---------------------------------------------------------------------------
// Fixture family: missing exact index coverage
// ---------------------------------------------------------------------------

/// Former test: `search_where_conjunction_rejects_missing_second_exact_index`.
struct MissingIndexFixture<'a> {
    env: &'a FederationEnv,
}

impl<'a> MissingIndexFixture<'a> {
    fn new(env: &'a FederationEnv, vector: Principal) -> Self {
        register_vector_index(env, VectorMetric::L2Squared, vector);
        enable_vector_dispatch(env, vector);

        let doc_label_id = ensure_vertex_label(env, "Document");
        let cat_id = ensure_property(env, "cat_id");
        let tenant_id = ensure_property(env, "tenant_id");
        // Only cat_id has an active index for Document; tenant_id does not.
        create_vertex_property_index(
            env,
            "document_cat_id_idx",
            "Document",
            "cat_id",
            "create_document_cat_id_idx",
        );

        let vertex = e2e_insert_vertex_with_label_and_two_properties(
            env,
            env.graph_source,
            doc_label_id.raw(),
            cat_id.raw(),
            1,
            tenant_id.raw(),
            1,
        );
        seed_embedding(env, vector, env.graph_source, vertex.local_vertex_id, 1.0);

        Self { env }
    }

    fn rejects_missing_second_exact_index(&self) {
        let query = format!(
            "MATCH (d:Document) \
             SEARCH d IN ( \
               VECTOR INDEX {EMBEDDING_NAME} FOR $query \
               WHERE d.cat_id = 1 AND d.tenant_id = 1 \
               LIMIT 10 \
             ) DISTANCE AS distance \
             RETURN ELEMENT_ID(d), distance"
        );

        let err = gql_query_with_params_as_admin_result(self.env, &query, encode_query_param(0.0))
            .expect_err("missing second exact index must fail");
        assert!(
            err.to_string().contains("active vertex property index"),
            "missing second exact index must fail with a coverage error, got {err}"
        );
    }
}

// ---------------------------------------------------------------------------
// Fixture family: non-leading equality conjunction join
// ---------------------------------------------------------------------------

/// Immutable state for conjunctions applied to a non-leading `MATCH` variable.
///
/// Former tests mapped to methods:
/// - `non_leading_search_where_conjunction_excludes_globally_nearer_one_arm_vertices`
/// - `non_leading_search_where_conjunction_empty_result_aggregate`
struct NonLeadingConjunctionFixture<'a> {
    env: &'a FederationEnv,
}

impl<'a> NonLeadingConjunctionFixture<'a> {
    fn new(env: &'a FederationEnv, vector: Principal) -> Self {
        register_vector_index(env, VectorMetric::L2Squared, vector);
        enable_vector_dispatch(env, vector);

        let author_label_id = ensure_vertex_label(env, "Author").raw();
        let doc_label_id = ensure_vertex_label(env, "Document").raw();
        let wrote_label_id = ensure_edge_label(env, "WROTE").raw();
        let cat_id = ensure_property(env, "cat_id");
        let tenant_id = ensure_property(env, "tenant_id");

        create_vertex_property_index(
            env,
            "document_cat_id_idx",
            "Document",
            "cat_id",
            "create_document_cat_id_idx",
        );
        create_vertex_property_index(
            env,
            "document_tenant_id_idx",
            "Document",
            "tenant_id",
            "create_document_tenant_id_idx",
        );

        // Two authors, both connected to the same two documents.
        let a1 = e2e_insert_vertex_with_label(env, env.graph_source, author_label_id);
        let a2 = e2e_insert_vertex_with_label(env, env.graph_source, author_label_id);

        // d_match matches both filter arms with vector 6.0 (distance 16 from query 5.0).
        let d_match = e2e_insert_vertex_with_label_and_two_properties(
            env,
            env.graph_source,
            doc_label_id,
            cat_id.raw(),
            1,
            tenant_id.raw(),
            1,
        );
        // d_one matches only the cat_id arm and is globally nearer (vector 5.0 vs query 5.0,
        // distance 0 vs d_match distance 16). If the implementation incorrectly used a union or
        // unrestricted top-k, d_one would win; the correct intersection keeps it out.
        let d_one = e2e_insert_vertex_with_label_and_two_properties(
            env,
            env.graph_source,
            doc_label_id,
            cat_id.raw(),
            1,
            tenant_id.raw(),
            2,
        );

        for a in [a1.local_vertex_id, a2.local_vertex_id] {
            e2e_insert_edge_with_label(
                env,
                env.graph_source,
                a,
                d_match.local_vertex_id,
                wrote_label_id,
            );
            e2e_insert_edge_with_label(
                env,
                env.graph_source,
                a,
                d_one.local_vertex_id,
                wrote_label_id,
            );
        }

        seed_embedding(env, vector, env.graph_source, d_match.local_vertex_id, 6.0);
        seed_embedding(env, vector, env.graph_source, d_one.local_vertex_id, 5.0);

        Self { env }
    }

    /// Former: `non_leading_search_where_conjunction_excludes_globally_nearer_one_arm_vertices`.
    fn excludes_globally_nearer_one_arm_vertices(&self) {
        // LIMIT 1 global top-k, restricted to the intersection, must contain only d_match.
        // Both author rows pointing to d_match survive the inner join.
        let query = format!(
            "MATCH (a:Author)-[:WROTE]->(d:Document) \
             SEARCH d IN ( \
               VECTOR INDEX {EMBEDDING_NAME} FOR $query \
               WHERE d.cat_id = 1 AND d.tenant_id = 1 \
               LIMIT 1 \
             ) DISTANCE AS distance \
             RETURN a, d, distance ORDER BY distance ASC"
        );

        let result = gql_query_with_params_as_admin(self.env, &query, encode_query_param(5.0));
        assert_eq!(
            result.row_count, 2,
            "LIMIT 1 global top-k joins to the surviving document's two author rows"
        );

        let rows = extract_rows(result);
        assert_eq!(rows.len(), 2);
        for row in &rows {
            match row.get("distance").expect("distance column") {
                gleaph_gql_ic::GqlWireValue::Float64(d) => {
                    assert!(
                        (d - 16.0f64).abs() < 1e-6,
                        "only the exact-match intersection document survives global top-k"
                    );
                }
                other => panic!("distance must be Float64, got {other:?}"),
            }
        }
    }

    /// Former: `non_leading_search_where_conjunction_empty_result_aggregate`.
    fn empty_result_aggregate(&self) {
        let query = format!(
            "MATCH (a:Author)-[:WROTE]->(d:Document) \
             SEARCH d IN ( \
               VECTOR INDEX {EMBEDDING_NAME} FOR $query \
               WHERE d.cat_id = 999 AND d.tenant_id = 1 \
               LIMIT 10 \
             ) DISTANCE AS distance \
             RETURN count(*) AS n"
        );

        let result = gql_query_with_params_as_admin(self.env, &query, encode_query_param(0.0));
        assert_eq!(
            result.row_count, 1,
            "empty filtered non-leading search must still produce one aggregate row"
        );

        let rows = extract_rows(result);
        assert_eq!(rows.len(), 1);
        match rows[0].get("n").expect("count column") {
            gleaph_gql_ic::GqlWireValue::Int64(v) => assert_eq!(*v, 0, "count must be zero"),
            other => panic!("count must be Int64 0, got {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Consolidated test-local scenarios
// ---------------------------------------------------------------------------

#[test]
fn common_search_where_conjunction_scenarios() {
    let env = install_federation();
    let vector = install_vector_canister(&env.pic, env.router);
    let fixture = CommonConjunctionFixture::new(&env, vector);
    fixture.two_arm_membership_excludes_nearer_one_arm_vertices();
    fixture.parameter_predicates();
    fixture.empty_result_aggregate();
}

#[test]
fn eight_way_search_where_conjunction_scenarios() {
    let env = install_federation();
    let vector = install_vector_canister(&env.pic, env.router);
    let fixture = EightWayConjunctionFixture::new(&env, vector);
    fixture.eight_way_excludes_globally_nearer_partial_match();
    fixture.seventeen_arm_rejected();
}

#[test]
fn missing_exact_index_rejects_unindexed_conjunction_arm() {
    let env = install_federation();
    let vector = install_vector_canister(&env.pic, env.router);
    let fixture = MissingIndexFixture::new(&env, vector);
    fixture.rejects_missing_second_exact_index();
}

#[test]
fn non_leading_search_where_conjunction_scenarios() {
    let env = install_federation();
    let vector = install_vector_canister(&env.pic, env.router);
    let fixture = NonLeadingConjunctionFixture::new(&env, vector);
    fixture.excludes_globally_nearer_one_arm_vertices();
    fixture.empty_result_aggregate();
}
