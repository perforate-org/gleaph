//! PocketIC coverage for the Router vector-index catalog, target resolution, and the fail-closed
//! activation gate; plus ADR 0034 vector search through Router and GQL.
//!
//! This file consolidates ten former PocketIC bootstraps into five isolated lifecycle fixtures.
//! Former-test to scenario mapping:
//! - `register_resolve_and_backfill_stay_fail_closed` + `anonymous_target_is_rejected`
//!   -> `catalog_lifecycle_keeps_activation_fail_closed_and_rejects_anonymous_target`
//! - `activation_is_fenced_on_flag_and_shard_attach`
//!   + `vector_search_on_activated_empty_index_returns_empty`
//!   + `gql_search_empty_hits_runs_aggregate_and_returns_one_zero_row`
//!     -> `activation_flag_and_shard_attach_gate_empty_search_and_aggregate`
//! - `vector_search_returns_seeded_hit` + `gql_search_distance_as_executes_through_router_vector_index`
//!   -> `seeded_l2_search_orders_exact_subject_and_returns_element_id_distance`
//! - `gql_search_score_as_executes_through_router_vector_index_for_cosine`
//!   + `gql_search_distance_as_rejected_for_cosine_index`
//!     -> `cosine_score_as_is_exact_and_distance_as_rejected_without_poisoning`

#![expect(
    clippy::expect_used,
    reason = "test helpers report a failure by panicking, as the test itself would"
)]
#![cfg_attr(
    test,
    expect(
        clippy::as_conversions,
        clippy::fn_params_excessive_bools,
        clippy::wildcard_enum_match_arm,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

use candid::{Decode, Encode, Principal};
use gleaph_gql_ic::GqlWireRows;
use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::federation::{RouterError, ShardId, VectorActivationBlockReason};
use gleaph_graph_kernel::plan_exec::{GqlQueryResult, ReadMode};
use gleaph_graph_kernel::vector_index::{
    MAX_VECTOR_SEARCH_TOP_K, VectorCanisterError, VectorEmbeddingSyncOp, VectorEncoding,
    VectorMetric, VectorSearchRequest, VectorSearchResult, VectorSubject,
};
use gleaph_pocket_ic_tests::{
    FederationEnv, GRAPH_NAME, e2e_insert_vertex, ensure_user_graph_type, gql_mutate_as_admin,
    gql_mutate_as_admin_expect_err, gql_query_as_admin, gql_query_as_admin_expect_err,
    gql_query_with_params_as_admin, install_federation, install_single_shard_federation,
    install_vector_canister,
};
use gleaph_router::types::{
    AdminAttachVectorIndexShardArgs, SetVectorIndexTargetArgs, VectorIndexActivationStateView,
    VectorIndexActivationStatus, VectorIndexInfo,
};
use leaph_gql::Value;
use std::collections::BTreeMap;

const EMBEDDING_NAME: &str = "adr0031_title_vec";
const INDEX_ID: u32 = 1;
const DIMS: u16 = 16;

const TARGETLESS_INDEX_ID: u32 = 1;
/// The targeted index of the catalog lifecycle, created after the targetless one.
const TARGETED_INDEX_ID: u32 = 2;
const TARGETLESS_EMBEDDING_NAME: &str = "adr0031_targetless_vec";

const GQL_LOGICAL_INDEX_NAME: &str = "adr0065_document_embedding_idx";
const GQL_EMBEDDING_FIELD: &str = "document_embedding_field";
const GQL_CONFLICTING_EMBEDDING_FIELD: &str = "summary_embedding_field";

fn gql_vector_index_ddl(embedding_field: &str) -> String {
    format!(
        "CREATE VECTOR INDEX {GQL_LOGICAL_INDEX_NAME} IF NOT EXISTS \
         FOR (n:User) ON n.{embedding_field} \
         OPTIONS {{ indexConfig: {{ dimensions: {DIMS}, similarity_function: 'l2_squared', encoding: 'f32', algorithm: 'ivf_flat' }} }}"
    )
}

fn gql_vector_search_query(index_name: &str) -> String {
    let query_bytes = "00".repeat(DIMS as usize * 4);
    format!(
        "MATCH (n) SEARCH n IN (VECTOR INDEX {index_name} FOR X'{query_bytes}' LIMIT 1) \
         DISTANCE AS distance RETURN n, distance"
    )
}

/// `CREATE VECTOR INDEX` over `User` (SEARCH name = embedding name), then the target assignment.
/// Asserts the Router allocated `index_id`; the fixtures create their indexes in id order.
fn register(
    env: &FederationEnv,
    embedding_name: &str,
    index_id: u32,
    metric: VectorMetric,
    target: Option<Principal>,
) {
    let created = gleaph_pocket_ic_tests::create_vector_index_as_admin(
        env,
        embedding_name,
        "User",
        DIMS,
        metric,
        target,
    );
    assert_eq!(
        created, index_id,
        "the Router allocates vector index ids in order"
    );
}

fn activation_status(
    env: &FederationEnv,
    index_id: u32,
) -> Result<VectorIndexActivationStatus, RouterError> {
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "get_vector_index_status",
            Encode!(&GRAPH_NAME.to_string(), &index_id).expect("encode status args"),
        )
        .expect("vector_index_activation_status call");
    Decode!(&bytes, Result<VectorIndexActivationStatus, RouterError>).expect("decode status")
}

fn list(env: &FederationEnv) -> Result<Vec<VectorIndexInfo>, RouterError> {
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "list_vector_indexes",
            Encode!(&GRAPH_NAME.to_string()).expect("encode list args"),
        )
        .expect("list_vector_indexes call");
    Decode!(&bytes, Result<Vec<VectorIndexInfo>, RouterError>).expect("decode list")
}

fn resolve_target(env: &FederationEnv, index_id: u32) -> Result<Principal, RouterError> {
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "get_vector_index_target",
            Encode!(&GRAPH_NAME.to_string(), &index_id).expect("encode resolve args"),
        )
        .expect("resolve_vector_index_target call");
    Decode!(&bytes, Result<Principal, RouterError>).expect("decode resolve")
}

/// Assert the index reports `DispatchBlocked` with the exact fail-closed reason.
fn assert_activation_blocked(
    env: &FederationEnv,
    index_id: u32,
    expected_reason: VectorActivationBlockReason,
) {
    let status = activation_status(env, index_id).expect("activation status");
    assert_eq!(
        status.activation_state,
        VectorIndexActivationStateView::DispatchBlocked,
        "index {index_id} should be DispatchBlocked"
    );
    assert_eq!(
        status.blocked_reason.as_deref(),
        Some(expected_reason.to_string().as_str()),
        "blocked reason mismatch for index {index_id}"
    );
}

fn set_target(env: &FederationEnv, index_id: u32, target: Principal) -> Result<(), RouterError> {
    let args = SetVectorIndexTargetArgs {
        logical_graph_name: GRAPH_NAME.to_string(),
        index_id,
        target,
    };
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "set_vector_index_target",
            Encode!(&args).expect("encode set-target args"),
        )
        .expect("admin_set_vector_index_target call");
    Decode!(&bytes, Result<(), RouterError>).expect("decode set-target result")
}

#[test]
fn gql_create_vector_index_nested_options_is_idempotent_and_fail_closed() {
    let env = install_single_shard_federation();
    ensure_user_graph_type(&env);
    assert_ne!(
        GQL_LOGICAL_INDEX_NAME, GQL_EMBEDDING_FIELD,
        "the public logical index name must remain distinct from its embedding field"
    );

    // This is the Neo4j-shaped nested OPTIONS form on the real Router gql_mutate update path.
    let create = gql_vector_index_ddl(GQL_EMBEDDING_FIELD);
    assert_eq!(
        gql_mutate_as_admin(&env, &create, "adr0065_vector_ddl_create"),
        0,
        "CREATE VECTOR INDEX is a rowless DDL mutation"
    );

    let after_create = list(&env).expect("list after CREATE VECTOR INDEX");
    assert_eq!(after_create.len(), 1, "one vector definition was created");
    let created = &after_create[0];
    assert_ne!(created.index_id, 0, "Router allocated a physical index id");
    assert_eq!(created.dims, DIMS, "nested dimensions option is persisted");
    assert_eq!(
        created.metric,
        VectorMetric::L2Squared,
        "nested similarity_function option is persisted"
    );
    assert!(
        created.target.is_none(),
        "GQL creation must not choose a vector-canister target"
    );
    assert_eq!(
        created.activation_state,
        VectorIndexActivationStateView::Registered,
        "targetless GQL creation remains Registered"
    );
    let status = activation_status(&env, created.index_id).expect("targetless activation status");
    assert_eq!(
        status.activation_state,
        VectorIndexActivationStateView::Registered,
        "the targetless catalog definition remains Registered"
    );
    assert!(
        status.blocked_reason.is_none(),
        "Registered has no dispatch-block reason"
    );

    // SEARCH resolves the public logical index name before failing on the intentionally targetless
    // definition. The embedding field is not a public SEARCH name.
    let logical_search = gql_vector_search_query(GQL_LOGICAL_INDEX_NAME);
    let logical_err = gql_query_as_admin_expect_err(&env, &logical_search);
    assert!(
        matches!(logical_err, RouterError::Conflict(_)),
        "the logical index name must resolve to the targetless definition, got {logical_err:?}"
    );
    let embedding_search = gql_vector_search_query(GQL_EMBEDDING_FIELD);
    let embedding_err = gql_query_as_admin_expect_err(&env, &embedding_search);
    assert!(
        matches!(embedding_err, RouterError::NotFound(_)),
        "the embedding field must not be accepted as a logical SEARCH index name, got {embedding_err:?}"
    );

    // Use a fresh client mutation key: this proves IF NOT EXISTS exact-declaration semantics,
    // rather than the Router's client-mutation-key replay cache.
    assert_eq!(
        gql_mutate_as_admin(&env, &create, "adr0065_vector_ddl_exact_replay"),
        0,
        "an exact IF NOT EXISTS replay is a rowless no-op"
    );
    assert_eq!(
        list(&env).expect("list after exact replay"),
        after_create,
        "an exact replay must not allocate or mutate another vector definition"
    );

    // Same logical index name but a different embedding field is a conflicting declaration, even
    // under IF NOT EXISTS. The full public catalog must remain byte-for-byte observationally equal.
    let conflict = gql_vector_index_ddl(GQL_CONFLICTING_EMBEDDING_FIELD);
    let err = gql_mutate_as_admin_expect_err(&env, &conflict, "adr0065_vector_ddl_conflict");
    assert!(
        matches!(err, RouterError::Conflict(_)),
        "a mismatched declaration for one logical index must conflict, got {err:?}"
    );
    assert_eq!(
        list(&env).expect("list after conflicting declaration"),
        after_create,
        "a rejected conflicting declaration must leave no catalog side effect"
    );
}

#[test]
fn gql_drop_vector_index_removes_targetless_definition_and_fails_closed_on_unknown() {
    let env = install_single_shard_federation();
    ensure_user_graph_type(&env);

    let create = gql_vector_index_ddl(GQL_EMBEDDING_FIELD);
    assert_eq!(
        gql_mutate_as_admin(&env, &create, "adr0065_vector_drop_create"),
        0,
        "CREATE VECTOR INDEX is a rowless DDL mutation"
    );
    let after_create = list(&env).expect("list after CREATE VECTOR INDEX");
    assert_eq!(after_create.len(), 1, "one vector definition was created");
    let created = &after_create[0];
    assert!(
        created.target.is_none(),
        "GQL creation must not choose a vector-canister target"
    );
    assert_eq!(
        created.activation_state,
        VectorIndexActivationStateView::Registered,
        "targetless GQL creation remains Registered"
    );
    let old_index_id = created.index_id;

    // DROP of an unknown logical name fails closed without touching the catalog.
    let unknown_err = gql_mutate_as_admin_expect_err(
        &env,
        "DROP VECTOR INDEX no_such_vec_idx",
        "adr0065_vector_drop_unknown",
    );
    assert!(
        matches!(unknown_err, RouterError::NotFound(_)),
        "an unknown DROP without IF EXISTS must fail closed, got {unknown_err:?}"
    );
    assert_eq!(
        list(&env).expect("list after unknown DROP"),
        after_create,
        "a rejected unknown DROP must leave no catalog side effect"
    );

    // DROP ... IF EXISTS on an unknown name is a rowless no-op.
    assert_eq!(
        gql_mutate_as_admin(
            &env,
            "DROP VECTOR INDEX no_such_vec_idx IF EXISTS",
            "adr0065_vector_drop_unknown_if_exists"
        ),
        0,
        "IF EXISTS suppresses the absent-name error"
    );
    assert_eq!(
        list(&env).expect("list after unknown DROP IF EXISTS"),
        after_create,
        "an unknown DROP IF EXISTS must leave no catalog side effect"
    );

    // DROP removes the targetless definition.
    assert_eq!(
        gql_mutate_as_admin(
            &env,
            &format!("DROP VECTOR INDEX {GQL_LOGICAL_INDEX_NAME}"),
            "adr0065_vector_drop"
        ),
        0,
        "DROP VECTOR INDEX is a rowless DDL mutation"
    );
    assert!(
        list(&env).expect("list after DROP VECTOR INDEX").is_empty(),
        "the dropped definition must leave the vector catalog"
    );

    // SEARCH on the dropped logical name fails closed with no scan fallback.
    let dropped_search = gql_vector_search_query(GQL_LOGICAL_INDEX_NAME);
    let dropped_err = gql_query_as_admin_expect_err(&env, &dropped_search);
    assert!(
        matches!(dropped_err, RouterError::NotFound(_)),
        "the dropped logical name must not resolve, got {dropped_err:?}"
    );

    // Re-DROP under IF EXISTS is a no-op, and the freed logical name is reusable with a fresh
    // physical id (allocator monotonicity end to end).
    assert_eq!(
        gql_mutate_as_admin(
            &env,
            &format!("DROP VECTOR INDEX {GQL_LOGICAL_INDEX_NAME} IF EXISTS"),
            "adr0065_vector_drop_redrop"
        ),
        0,
        "re-DROP under IF EXISTS is a rowless no-op"
    );
    assert_eq!(
        gql_mutate_as_admin(&env, &create, "adr0065_vector_drop_recreate"),
        0,
        "re-CREATE after DROP is a rowless DDL mutation"
    );
    let after_recreate = list(&env).expect("list after re-CREATE");
    assert_eq!(
        after_recreate.len(),
        1,
        "one vector definition was recreated"
    );
    assert_ne!(
        after_recreate[0].index_id, old_index_id,
        "the id allocator must not rewind across DROP"
    );
}

#[test]
fn catalog_lifecycle_keeps_activation_fail_closed_and_rejects_anonymous_target() {
    let env = install_federation();
    ensure_user_graph_type(&env);
    let target = env.index;

    // Scenario (first, while the graph has no vector target, which a later index would inherit):
    // targetless definition rejects an anonymous target and stays targetless.
    register(
        &env,
        TARGETLESS_EMBEDDING_NAME,
        TARGETLESS_INDEX_ID,
        VectorMetric::L2Squared,
        None,
    );

    assert!(
        matches!(
            set_target(&env, TARGETLESS_INDEX_ID, Principal::anonymous()),
            Err(RouterError::InvalidArgument(_))
        ),
        "anonymous target principal must be rejected"
    );

    // Adversarial postcondition: the error must not have mutated the definition.
    let status = activation_status(&env, TARGETLESS_INDEX_ID).expect("activation status");
    assert_eq!(
        status.activation_state,
        VectorIndexActivationStateView::Registered,
        "targetless def must stay Registered after anonymous-target rejection"
    );
    assert!(
        status.blocked_reason.is_none(),
        "Registered state has no blocked reason"
    );

    let defs = list(&env).expect("list after rejection");
    let targetless = defs
        .iter()
        .find(|d| d.index_id == TARGETLESS_INDEX_ID)
        .expect("targetless def present");
    assert!(
        targetless.target.is_none(),
        "targetless def must remain targetless after the rejected set_target call"
    );

    // Scenario: targeted registration / resolve / list / activation-gate-disabled.
    register(
        &env,
        EMBEDDING_NAME,
        TARGETED_INDEX_ID,
        VectorMetric::L2Squared,
        Some(target),
    );

    let status = activation_status(&env, TARGETED_INDEX_ID).expect("activation status");
    assert_eq!(
        status.activation_state,
        VectorIndexActivationStateView::DispatchBlocked,
        "targeted def stays DispatchBlocked until activation + attach"
    );
    assert!(
        status.blocked_reason.is_some(),
        "blocked state must carry an explanation"
    );

    assert_eq!(
        resolve_target(&env, TARGETED_INDEX_ID).expect("resolve target"),
        target,
        "resolve returns the registered target"
    );

    let defs = list(&env).expect("list");
    assert_eq!(defs.len(), 2, "the targetless and the targeted index");
    let targeted_def = defs
        .iter()
        .find(|d| d.index_id == TARGETED_INDEX_ID)
        .expect("targeted def present");
    assert_eq!(targeted_def.dims, DIMS);
    assert_eq!(targeted_def.target, Some(target));
    assert_ne!(
        targeted_def.embedding_name_id, 0,
        "embedding name id 0 is reserved/unset"
    );

    // The dispatch flag defaults to enabled; assert the breaker path by disabling it
    // (incident-response position) and checking the reason mapping.
    set_dispatch_activation(&env, false).expect("disable dispatch flag");
    assert_activation_blocked(
        &env,
        TARGETED_INDEX_ID,
        VectorActivationBlockReason::DispatchNotActivated,
    );
}

fn set_dispatch_activation(env: &FederationEnv, enabled: bool) -> Result<(), RouterError> {
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "set_vector_dispatch_enabled",
            Encode!(&enabled).expect("encode activation flag"),
        )
        .expect("admin_set_vector_dispatch_activation call");
    Decode!(&bytes, Result<(), RouterError>).expect("decode activation result")
}

fn dispatch_activation_enabled(env: &FederationEnv) -> bool {
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "get_vector_dispatch_enabled",
            Encode!().expect("encode activation query"),
        )
        .expect("vector_dispatch_activation_enabled call");
    Decode!(&bytes, bool).expect("decode activation flag")
}

fn attach_shard(
    env: &FederationEnv,
    shard_id: ShardId,
    vector_canister: Principal,
) -> Result<(), RouterError> {
    let args = AdminAttachVectorIndexShardArgs {
        logical_graph_name: GRAPH_NAME.to_string(),
        shard_id,
        vector_canister,
    };
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "attach_vector_shard",
            Encode!(&args).expect("encode attach args"),
        )
        .expect("admin_attach_vector_index_shard call");
    Decode!(&bytes, Result<(), RouterError>).expect("decode attach result")
}

fn router_graph_id(env: &FederationEnv) -> GraphId {
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "get_graph_id",
            Encode!(&GRAPH_NAME.to_string()).expect("encode lookup_graph_id"),
        )
        .expect("lookup_graph_id call");
    Decode!(&bytes, Result<GraphId, RouterError>)
        .expect("decode lookup_graph_id")
        .expect("graph id")
}

fn attach_shard_to_vector(
    env: &FederationEnv,
    vector: Principal,
    graph_id: GraphId,
    shard_id: ShardId,
    shard_canister: Principal,
) -> Result<(), String> {
    let bytes = env
        .pic
        .update_call(
            vector,
            env.router,
            "admin_attach_shard_canister",
            Encode!(&graph_id, &shard_id, &shard_canister).expect("encode vector attach"),
        )
        .expect("vector admin_attach_shard_canister call");
    Decode!(&bytes, Result<(), String>).expect("decode vector attach")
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
    Decode!(&bytes, Result<(), String>)
        .expect("decode set vector routing")
        .expect("graph accepts router-set vector routing");
}

/// Activate the vector index for a single-shard graph (used by GQL search fixtures).
fn fully_activate_single_shard_index(env: &FederationEnv, vector: Principal) {
    set_dispatch_activation(env, true).expect("enable dispatch flag");
    let graph_id = router_graph_id(env);
    set_graph_vector_routing(env, env.graph_source, vector);
    attach_shard_to_vector(env, vector, graph_id, ShardId::new(0), env.graph_source)
        .expect("vector accepts shard 0");
    attach_shard(env, ShardId::new(0), vector).expect("attach shard 0");
}

#[test]
fn activation_flag_and_shard_attach_gate_empty_search_and_aggregate() {
    let env = install_federation();
    ensure_user_graph_type(&env);
    let vector = install_vector_canister(&env.pic, env.router);

    register(
        &env,
        EMBEDDING_NAME,
        INDEX_ID,
        VectorMetric::L2Squared,
        Some(vector),
    );

    // Gate 1 only: flag on, no shard attach -> blocked on shard attachment.
    set_dispatch_activation(&env, true).expect("enable dispatch flag");
    assert!(dispatch_activation_enabled(&env), "flag is now on");
    assert_activation_blocked(
        &env,
        INDEX_ID,
        VectorActivationBlockReason::ShardsNotVectorAttached,
    );

    // Wire graph/vector handshakes explicitly so we can observe the partial-shard gate.
    let graph_id = router_graph_id(&env);
    set_graph_vector_routing(&env, env.graph_source, vector);
    set_graph_vector_routing(&env, env.graph_dest, vector);
    attach_shard_to_vector(&env, vector, graph_id, ShardId::new(0), env.graph_source)
        .expect("vector accepts shard 0");
    attach_shard_to_vector(&env, vector, graph_id, ShardId::new(1), env.graph_dest)
        .expect("single vector target accepts shard 1");

    // Attach only shard 0 via the Router catalog: activation must stay blocked.
    attach_shard(&env, ShardId::new(0), vector).expect("attach shard 0");
    assert!(
        matches!(
            activation_status(&env, INDEX_ID)
                .expect("activation status")
                .activation_state,
            VectorIndexActivationStateView::DispatchBlocked
        ),
        "shard 1 still missing -> DispatchBlocked"
    );
    assert_activation_blocked(
        &env,
        INDEX_ID,
        VectorActivationBlockReason::ShardsNotVectorAttached,
    );

    // Attach shard 1 -> both gates pass.
    attach_shard(&env, ShardId::new(1), vector).expect("attach shard 1");
    let status = activation_status(&env, INDEX_ID).expect("activation status");
    assert_eq!(
        status.activation_state,
        VectorIndexActivationStateView::DispatchEnabled,
        "flag on + all shards attached -> DispatchEnabled"
    );
    assert!(
        status.blocked_reason.is_none(),
        "enabled state has no reason"
    );

    // Attach is idempotent.
    attach_shard(&env, ShardId::new(0), vector).expect("re-attach is idempotent");
    assert_eq!(
        activation_status(&env, INDEX_ID)
            .expect("status")
            .activation_state,
        VectorIndexActivationStateView::DispatchEnabled,
        "idempotent attach keeps DispatchEnabled"
    );

    // Scenario: activated-empty Router search returns no hits.
    let router_result = router_vector_search(&env, 1.0, 10).expect("router search on empty index");
    assert!(
        router_result.hits.is_empty(),
        "activated empty index must return zero router hits"
    );

    // Scenario: empty leading-search aggregate dispatches the stripped tail and returns one zero row.
    let query = format!(
        "MATCH (d) SEARCH d IN (VECTOR INDEX {EMBEDDING_NAME} FOR $query LIMIT 10) DISTANCE AS distance RETURN count(*) AS c"
    );
    let params = gleaph_gql_ic::wire::encode_gql_params_blob(vec![(
        "query".to_string(),
        Value::Bytes(vec_bytes(5.0)),
    )])
    .expect("encode query params");

    let result = gql_query_with_params_as_admin(&env, &query, params);
    assert_eq!(
        result.row_count, 1,
        "global aggregate over empty leading search must return one row"
    );
    let rows_blob = result.rows_blob.expect("rows blob");
    let wire = GqlWireRows::decode_blob(&rows_blob).expect("decode rows");
    assert_eq!(wire.rows.len(), 1);
    let columns: BTreeMap<String, gleaph_gql_ic::GqlWireValue> =
        wire.rows[0].columns.clone().into_iter().collect();
    match columns.get("c").expect("count column") {
        gleaph_gql_ic::GqlWireValue::Int64(cnt) => {
            assert_eq!(*cnt, 0, "count over empty search hits must be 0");
        }
        other => panic!("count must be Int64, got {other:?}"),
    }

    // Re-fence dispatch by disabling the global flag.
    set_dispatch_activation(&env, false).expect("disable dispatch flag");
    assert!(!dispatch_activation_enabled(&env), "flag is now off");
    assert_activation_blocked(
        &env,
        INDEX_ID,
        VectorActivationBlockReason::DispatchNotActivated,
    );
}

fn vec_bytes(value: f32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(DIMS as usize * 4);
    for _ in 0..DIMS {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    bytes
}

fn seed_embedding(
    env: &FederationEnv,
    vector: Principal,
    shard_canister: Principal,
    vertex_id: u32,
    value: f32,
) -> Result<(), VectorCanisterError> {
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
        late: None,
        late_bytes: Vec::new(),
    };
    let bytes = env
        .pic
        .update_call(
            vector,
            shard_canister,
            "vector_upsert",
            Encode!(&op).expect("encode upsert op"),
        )
        .expect("vector_upsert call");
    Decode!(&bytes, Result<(), VectorCanisterError>).expect("decode upsert result")
}

fn seed_embedding_with_metric(
    env: &FederationEnv,
    vector: Principal,
    shard_canister: Principal,
    vertex_id: u32,
    value: f32,
    metric: VectorMetric,
) -> Result<(), VectorCanisterError> {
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
        metric,
        bytes: vec_bytes(value),
        remove: false,
        late: None,
        late_bytes: Vec::new(),
    };
    let bytes = env
        .pic
        .update_call(
            vector,
            shard_canister,
            "vector_upsert",
            Encode!(&op).expect("encode upsert op"),
        )
        .expect("vector_upsert call");
    Decode!(&bytes, Result<(), VectorCanisterError>).expect("decode upsert result")
}

fn router_vector_search(
    env: &FederationEnv,
    query_value: f32,
    top_k: u32,
) -> Result<VectorSearchResult, RouterError> {
    let query = vec_bytes(query_value);
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "vector_search",
            Encode!(
                &GRAPH_NAME.to_string(),
                &EMBEDDING_NAME.to_string(),
                &query,
                &top_k
            )
            .expect("encode router vector search"),
        )
        .expect("router vector_search call");
    Decode!(&bytes, Result<VectorSearchResult, RouterError>).expect("decode router search result")
}

fn direct_vector_search(
    env: &FederationEnv,
    vector: Principal,
) -> Result<VectorSearchResult, VectorCanisterError> {
    let request = VectorSearchRequest {
        index_id: INDEX_ID,
        query: vec_bytes(0.0),
        encoding: VectorEncoding::F32,
        dims: DIMS,
        metric: VectorMetric::L2Squared,
        top_k: 10,
        candidate_subjects: None,
    };
    let bytes = env
        .pic
        .query_call(
            vector,
            env.router,
            "vector_search",
            Encode!(&request).expect("encode direct vector search"),
        )
        .expect("direct vector_search call");
    Decode!(&bytes, Result<VectorSearchResult, VectorCanisterError>)
        .expect("decode direct vector search")
}

#[test]
fn unregister_shard_drives_vector_detach_before_registry_removal() {
    let env = install_single_shard_federation();
    ensure_user_graph_type(&env);
    let vector = install_vector_canister(&env.pic, env.router);
    register(
        &env,
        EMBEDDING_NAME,
        INDEX_ID,
        VectorMetric::L2Squared,
        Some(vector),
    );
    fully_activate_single_shard_index(&env, vector);
    seed_embedding(&env, vector, env.graph_source, 7, 0.0).expect("seed vector subject");
    assert_eq!(
        direct_vector_search(&env, vector)
            .expect("search before unregister")
            .hits
            .len(),
        1
    );

    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "unregister_shard",
            Encode!(&GRAPH_NAME.to_string(), &ShardId::new(0)).expect("encode unregister shard"),
        )
        .expect("unregister shard call");
    Decode!(&bytes, Result<(), RouterError>)
        .expect("decode unregister shard")
        .expect("unregister shard succeeds");

    assert!(
        direct_vector_search(&env, vector)
            .expect("search after unregister")
            .hits
            .is_empty(),
        "Router unregister must purge the Vector subject before deleting its registry row"
    );

    let graph_id = router_graph_id(&env);
    let replacement = Principal::from_slice(&[77; 29]);
    let attach_bytes = env
        .pic
        .update_call(
            vector,
            env.router,
            "admin_attach_shard_canister",
            Encode!(&graph_id, &ShardId::new(0), &replacement)
                .expect("encode replacement vector attach"),
        )
        .expect("replacement vector attach call");
    Decode!(&attach_bytes, Result<(), String>)
        .expect("decode replacement vector attach")
        .expect("Vector owner accepts replacement after Router detach");
}

#[test]
fn vector_and_gql_search_reject_top_k_above_shared_bound() {
    let env = install_single_shard_federation();
    ensure_user_graph_type(&env);
    let vector = install_vector_canister(&env.pic, env.router);

    register(
        &env,
        EMBEDDING_NAME,
        INDEX_ID,
        VectorMetric::L2Squared,
        Some(vector),
    );
    fully_activate_single_shard_index(&env, vector);

    let rejected_router = router_vector_search(&env, 1.0, MAX_VECTOR_SEARCH_TOP_K + 1)
        .expect_err("Router vector_search must reject an oversized top_k");
    assert!(
        matches!(rejected_router, RouterError::InvalidArgument(ref message) if message.contains("top_k")),
        "unexpected Router error: {rejected_router:?}"
    );

    let query = format!(
        "MATCH (d) SEARCH d IN (VECTOR INDEX {EMBEDDING_NAME} FOR $query LIMIT {}) DISTANCE AS distance RETURN d, distance",
        MAX_VECTOR_SEARCH_TOP_K + 1
    );
    let params = gleaph_gql_ic::wire::encode_gql_params_blob(vec![(
        "query".to_string(),
        Value::Bytes(vec_bytes(1.0)),
    )])
    .expect("encode query params");
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "gql_query",
            Encode!(&query, &params, &ReadMode::Eventual).expect("encode gql query"),
        )
        .expect("gql_query call");
    let rejected_gql: Result<GqlQueryResult, RouterError> =
        Decode!(&bytes, Result<GqlQueryResult, RouterError>).expect("decode gql result");
    let rejected_gql = rejected_gql.expect_err("GQL SEARCH must reject an oversized LIMIT");
    assert!(
        rejected_gql.to_string().contains("SEARCH LIMIT"),
        "unexpected GQL error: {rejected_gql:?}"
    );
}

fn vertex_element_id(env: &FederationEnv) -> gleaph_gql_ic::GqlWireValue {
    let result = gql_query_as_admin(env, "MATCH (v) RETURN ELEMENT_ID(v) AS v_id");
    assert_eq!(
        result.row_count, 1,
        "expected exactly one graph vertex for element-id lookup"
    );
    let rows_blob = result.rows_blob.expect("rows blob");
    let wire = GqlWireRows::decode_blob(&rows_blob).expect("decode rows");
    assert_eq!(wire.rows.len(), 1);
    let mut columns: BTreeMap<String, gleaph_gql_ic::GqlWireValue> = wire
        .rows
        .into_iter()
        .next()
        .expect("one row")
        .columns
        .into_iter()
        .collect();
    columns
        .remove("v_id")
        .expect("ELEMENT_ID(v) column present")
}

fn extract_id_and_distance(row: &gleaph_gql_ic::GqlWireRow) -> (gleaph_gql_ic::GqlWireValue, f64) {
    let columns: BTreeMap<String, gleaph_gql_ic::GqlWireValue> = row
        .columns
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let id = columns.get("d_id").expect("d_id column present").clone();
    let distance = match columns.get("distance").expect("distance column present") {
        gleaph_gql_ic::GqlWireValue::Float64(d) => *d,
        other => panic!("distance must be Float64, got {other:?}"),
    };
    (id, distance)
}

fn extract_id_and_score(row: &gleaph_gql_ic::GqlWireRow) -> (gleaph_gql_ic::GqlWireValue, f64) {
    let columns: BTreeMap<String, gleaph_gql_ic::GqlWireValue> = row
        .columns
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let id = columns.get("d_id").expect("d_id column present").clone();
    let score = match columns.get("score").expect("score column present") {
        gleaph_gql_ic::GqlWireValue::Float64(s) => *s,
        other => panic!("score must be Float64, got {other:?}"),
    };
    (id, score)
}

#[test]
fn seeded_l2_search_orders_exact_subject_and_returns_element_id_distance() {
    let env = install_single_shard_federation();
    ensure_user_graph_type(&env);
    let vector = install_vector_canister(&env.pic, env.router);

    register(
        &env,
        EMBEDDING_NAME,
        INDEX_ID,
        VectorMetric::L2Squared,
        Some(vector),
    );

    fully_activate_single_shard_index(&env, vector);

    // Seed two adversarial subjects directly on the vector canister.
    seed_embedding(&env, vector, env.graph_source, 101, 1.0).expect("seed raw subject 101");
    seed_embedding(&env, vector, env.graph_source, 102, 5.0).expect("seed raw subject 102");

    // Insert a graph vertex and seed an embedding that is an exact match for the query.
    let inserted = e2e_insert_vertex(&env, env.graph_source);
    seed_embedding(
        &env,
        vector,
        env.graph_source,
        inserted.local_vertex_id,
        6.0,
    )
    .expect("seed embedding for inserted vertex");

    // Scenario: Router search orders by distance and reports the exact nearest subject/distance.
    let router_result = router_vector_search(&env, 6.0, 10).expect("router search");
    assert_eq!(
        router_result.hits.len(),
        3,
        "all three seeded vectors are router candidates"
    );
    let nearest = &router_result.hits[0];
    assert_eq!(
        nearest.subject,
        VectorSubject::Vertex {
            shard_id: ShardId::new(0),
            vertex_id: inserted.local_vertex_id,
        },
        "nearest subject must be the inserted graph vertex"
    );
    assert_eq!(nearest.distance, 0.0, "exact match has zero distance");
    assert!(
        router_result.hits[1].distance > 0.0,
        "the second hit must be farther than the exact match"
    );

    // Scenario: GQL DISTANCE AS returns the exact graph ELEMENT_ID with distance zero.
    let expected_id = vertex_element_id(&env);
    let query = format!(
        "MATCH (d) SEARCH d IN (VECTOR INDEX {EMBEDDING_NAME} FOR $query LIMIT 10) DISTANCE AS distance RETURN ELEMENT_ID(d) AS d_id, distance"
    );
    let params = gleaph_gql_ic::wire::encode_gql_params_blob(vec![(
        "query".to_string(),
        Value::Bytes(vec_bytes(6.0)),
    )])
    .expect("encode query params");

    let result = gql_query_with_params_as_admin(&env, &query, params);
    assert_eq!(
        result.row_count, 1,
        "exact L2 query should return the seeded graph vertex, not a row count"
    );
    let rows_blob = result.rows_blob.expect("rows blob");
    let wire = GqlWireRows::decode_blob(&rows_blob).expect("decode rows");
    assert_eq!(wire.rows.len(), 1);
    let (id, distance) = extract_id_and_distance(&wire.rows[0]);
    assert_eq!(
        id, expected_id,
        "GQL DISTANCE AS must return the exact inserted vertex ELEMENT_ID"
    );
    assert!(
        (distance - 0.0f64).abs() < 1e-6,
        "exact match distance must be zero"
    );
}

#[test]
fn cosine_score_as_is_exact_and_distance_as_rejected_without_poisoning() {
    let env = install_single_shard_federation();
    ensure_user_graph_type(&env);
    let vector = install_vector_canister(&env.pic, env.router);

    register(
        &env,
        EMBEDDING_NAME,
        INDEX_ID,
        VectorMetric::Cosine,
        Some(vector),
    );

    fully_activate_single_shard_index(&env, vector);

    let inserted = e2e_insert_vertex(&env, env.graph_source);
    seed_embedding_with_metric(
        &env,
        vector,
        env.graph_source,
        inserted.local_vertex_id,
        5.0,
        VectorMetric::Cosine,
    )
    .expect("seed cosine embedding");

    let expected_id = vertex_element_id(&env);
    let score_query = format!(
        "MATCH (d) SEARCH d IN (VECTOR INDEX {EMBEDDING_NAME} FOR $query LIMIT 10) SCORE AS score RETURN ELEMENT_ID(d) AS d_id, score"
    );
    let params = gleaph_gql_ic::wire::encode_gql_params_blob(vec![(
        "query".to_string(),
        Value::Bytes(vec_bytes(5.0)),
    )])
    .expect("encode query params");

    let first_score = {
        let result = gql_query_with_params_as_admin(&env, &score_query, params.clone());
        assert_eq!(
            result.row_count, 1,
            "exact cosine query should return the seeded vertex"
        );
        let rows_blob = result.rows_blob.expect("rows blob");
        let wire = GqlWireRows::decode_blob(&rows_blob).expect("decode rows");
        assert_eq!(wire.rows.len(), 1);
        let (id, score) = extract_id_and_score(&wire.rows[0]);
        assert_eq!(
            id, expected_id,
            "GQL SCORE AS must return the exact inserted vertex ELEMENT_ID"
        );
        assert!(
            (score - 1.0f64).abs() < 1e-6,
            "identical directions must score ~1.0"
        );
        (id, score)
    };

    // Scenario: DISTANCE AS is rejected for a cosine index.
    let distance_query = format!(
        "MATCH (d) SEARCH d IN (VECTOR INDEX {EMBEDDING_NAME} FOR $query LIMIT 10) DISTANCE AS distance RETURN d, distance"
    );
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "gql_query",
            Encode!(&distance_query.clone(), &params, &ReadMode::Eventual)
                .expect("encode gql_query"),
        )
        .expect("gql_query call");
    let result: Result<GqlQueryResult, RouterError> =
        Decode!(&bytes, Result<GqlQueryResult, RouterError>).expect("decode gql_query result");
    let err = result.expect_err("DISTANCE AS on cosine must fail");
    assert!(
        err.to_string().contains("not supported for metric"),
        "unexpected error: {err}"
    );

    // Adversarial postcondition: the rejected DISTANCE AS must not poison later SCORE AS.
    let second_score = {
        let result = gql_query_with_params_as_admin(&env, &score_query, params.clone());
        assert_eq!(result.row_count, 1, "SCORE AS still returns one row");
        let rows_blob = result.rows_blob.expect("rows blob");
        let wire = GqlWireRows::decode_blob(&rows_blob).expect("decode rows");
        assert_eq!(wire.rows.len(), 1);
        extract_id_and_score(&wire.rows[0])
    };
    assert_eq!(
        first_score, second_score,
        "SCORE AS result must be unchanged after the rejected DISTANCE AS query"
    );
}
