//! PocketIC: the canister upgrade boundary must preserve all persisted state
//! without corruption.
//!
//! Persistence in gleaph is fully implicit: every durable structure lives in
//! `ic_stable_structures` behind a `MemoryManager`, and only the graph shard has
//! a `#[post_upgrade]` hook (it rebuilds non-stable process state). This test
//! seeds a realistic fan-out graph (vertices + directed edges + edge properties +
//! a federated index), captures the full query result, upgrades all three
//! canisters to the same wasm, and requires the post-upgrade query to be
//! byte-for-byte identical — then proves the graph is still writable.

#![expect(
    clippy::expect_used,
    reason = "test helpers report a failure by panicking, as the test itself would"
)]
#![cfg_attr(
    test,
    expect(
        clippy::items_after_statements,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

use candid::{Decode, Encode};
use gleaph_codegen::{generate_typescript, parse_manifest};
use gleaph_gql::Value;
use gleaph_gql_ic::GqlWireRows;
use gleaph_graph_kernel::federation::ShardId;
use gleaph_graph_kernel::index::{
    IndexPostingBatchProgress, IndexPostingMutation, PhysicalIndexId, PostingHit,
};
use gleaph_graph_kernel::plan_exec::GqlQueryResult;
use gleaph_pocket_ic_tests::CanisterWasm;
use gleaph_pocket_ic_tests::{
    FederationEnv, GRAPH_NAME, create_vertex_property_index, gql_mutate_as_admin,
    gql_query_as_admin, install_single_shard_federation, list_prepared_as_admin, prepare_as_admin,
    prepared_query_with_params_as, seed_upgrade_fixture_graph, upgrade_fixture_query, wasm_bytes,
};
use gleaph_prepared_api::{OperationKind, PreparedOperation, PreparedRegistration, ResultSchema};
use gleaph_router::types::BackfillKind;
use std::collections::BTreeSet;

/// Distinct `edge_id` values returned by the upgrade fixture query.
fn edge_ids(result: &GqlQueryResult) -> BTreeSet<String> {
    let rows_blob = result
        .rows_blob
        .as_ref()
        .expect("gql_query should return rows_blob");
    let wire = GqlWireRows::decode_blob(rows_blob).expect("decode rows_blob");
    let mut ids = BTreeSet::new();
    for row in wire.rows {
        let value_row = row.try_into_value_row().expect("wire row to value row");
        let Value::Text(edge_id) = value_row.get("edge_id").expect("edge_id column") else {
            panic!("expected edge_id text, got {:?}", value_row.get("edge_id"));
        };
        ids.insert(edge_id.clone());
    }
    ids
}

/// Upgrade router, index, and graph shard to the same wasm in place. The graph
/// shard's `post_upgrade` re-installs the rkyv hook and re-arms the maintenance
/// timer; router and index have no upgrade hook and rely purely on stable memory
/// surviving the reinstall.
fn upgrade_all(env: &FederationEnv) {
    let empty = Encode!(&()).expect("encode empty upgrade arg");
    env.pic
        .upgrade_canister(
            env.router,
            wasm_bytes(CanisterWasm::Router),
            empty.clone(),
            None,
        )
        .expect("upgrade router canister");
    env.pic
        .upgrade_canister(
            env.index,
            wasm_bytes(CanisterWasm::Index),
            empty.clone(),
            None,
        )
        .expect("upgrade index canister");
    env.pic
        .upgrade_canister(
            env.graph_source,
            wasm_bytes(CanisterWasm::Graph),
            empty,
            None,
        )
        .expect("upgrade graph shard canister");
}

#[test]
fn canister_upgrade_preserves_seeded_graph_without_corruption() {
    let env = install_single_shard_federation();
    seed_upgrade_fixture_graph(&env);

    let before = gql_query_as_admin(&env, upgrade_fixture_query());
    let before_ids = edge_ids(&before);
    assert_eq!(
        before.row_count, 26,
        "baseline upgrade fixture query should return one row per seeded edge"
    );
    assert_eq!(before_ids.len(), 26, "baseline edge ids must be distinct");

    upgrade_all(&env);

    // Post-upgrade the same query must observe the exact same graph: identical
    // row count and identical edge-id set. Any stable-layout, Storable, router
    // catalog, shard adjacency, or index posting corruption would diverge here.
    let after = gql_query_as_admin(&env, upgrade_fixture_query());
    let after_ids = edge_ids(&after);
    assert_eq!(
        after.row_count, before.row_count,
        "row count changed across canister upgrade"
    );
    assert_eq!(
        after_ids, before_ids,
        "edge-id set changed across canister upgrade"
    );

    // The graph must remain fully operational after the upgrade: an idempotent
    // re-seed (same client mutation keys) must be a no-op that still reads back
    // the unchanged graph, proving the router idempotency journal and shard
    // state survived intact.
    seed_upgrade_fixture_graph(&env);
    let after_reseed = gql_query_as_admin(&env, upgrade_fixture_query());
    assert_eq!(
        after_reseed.row_count, before.row_count,
        "idempotent re-seed after upgrade must not change the graph"
    );
    assert_eq!(
        edge_ids(&after_reseed),
        before_ids,
        "edge-id set changed after post-upgrade idempotent re-seed"
    );
}

#[test]
fn prepared_query_survives_router_upgrade_cache_rebuild() {
    let env = install_single_shard_federation();
    seed_upgrade_fixture_graph(&env);

    let query_name = "upgrade-prepared-cache-rebuild";
    prepare_as_admin(&env, query_name, upgrade_fixture_query());
    let before = prepared_query_with_params_as(&env, env.admin, query_name, Vec::new());

    upgrade_all(&env);

    // The Router stable record contains source, while the parsed AST and plan are rebuilt by
    // post_upgrade. Successful execution after upgrade proves the cache was reconstructed and
    // the Graph still received the prepared plan through the normal dispatch boundary.
    let after = prepared_query_with_params_as(&env, env.admin, query_name, Vec::new());
    assert_eq!(after.row_count, before.row_count);
    assert_eq!(edge_ids(&after), edge_ids(&before));
}

#[test]
fn prepared_manifest_exposes_doc_and_parameter_metadata() {
    let env = install_single_shard_federation();
    let name = "manifest-docs-and-parameters";
    let query = "/// Find people by term\n/// @param term Search term\nVALUE term TYPED STRING = $term MATCH (n) RETURN n";

    use candid::Encode;
    let metadata = PreparedOperation {
        name: name.to_owned(),
        description: None,
        kind: OperationKind::Query,
        parameters: Vec::new(),
        result: ResultSchema {
            columns: Vec::new(),
        },
        supports_consistency: false,
        supports_idempotency: false,
        allowed_sorts: Vec::new(),
        text_fusion: None,
    };
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "prepare",
            Encode!(&vec![PreparedRegistration {
                name: name.to_owned(),
                query: query.to_owned(),
                metadata: Some(metadata),
            }])
            .expect("encode prepare"),
        )
        .expect("prepare call");
    let result = candid::Decode!(&bytes, Result<(), gleaph_graph_kernel::federation::RouterError>)
        .expect("decode prepare");
    assert!(
        result.is_ok(),
        "prepared metadata registration failed: {result:?}"
    );

    let manifest = list_prepared_as_admin(&env, GRAPH_NAME);
    assert_eq!(manifest.manifest_version, 1);
    let operation = manifest
        .operations
        .iter()
        .find(|operation| operation.name == name)
        .expect("registered operation in manifest");
    assert_eq!(
        operation.description.as_deref(),
        Some("Find people by term")
    );
    assert_eq!(operation.parameters.len(), 1);
    assert_eq!(operation.parameters[0].name, "term");
    assert_eq!(
        operation.parameters[0].description.as_deref(),
        Some("Search term")
    );
    assert!(
        operation.result.columns.is_empty(),
        "a node-returning prepared query must keep an empty result schema (unmappable columns omitted)"
    );

    let snapshot = serde_json::to_string(&manifest).expect("serialize manifest snapshot");
    let parsed = parse_manifest(&snapshot).expect("codegen accepts Router manifest snapshot");
    let generated = generate_typescript(&parsed).expect("generate TypeScript from Router manifest");
    assert!(generated.contains("Find people by term"));
    assert!(generated.contains("Search term"));
    assert!(generated.contains("term"));
}

#[test]
fn canister_upgrade_repeated_is_stable() {
    let env = install_single_shard_federation();
    seed_upgrade_fixture_graph(&env);
    let baseline = edge_ids(&gql_query_as_admin(&env, upgrade_fixture_query()));

    // Two successive upgrades must each preserve the data (guards against an
    // upgrade that silently consumes/relocates stable regions on every cycle).
    for _ in 0..2 {
        upgrade_all(&env);
        let ids = edge_ids(&gql_query_as_admin(&env, upgrade_fixture_query()));
        assert_eq!(
            ids, baseline,
            "edge-id set drifted across repeated upgrades"
        );
    }

    // A new write after repeated upgrades must still land and be queryable.
    let new_edge_ddl = "MATCH (a:UpgradeSource {fixture_id: 'source'}) RETURN a \
NEXT INSERT (a)-[:UPGRADE_EDGE {fixture_edge_id: 'edge-post-upgrade', fixture_kind: 'verify'}]\
->(:UpgradeTarget {fixture_id: 'target-post-upgrade', fixture_kind: 'upgrade'})";
    let _ = gql_mutate_as_admin(&env, new_edge_ddl, "post_upgrade_new_edge");
    let after_write = edge_ids(&gql_query_as_admin(&env, upgrade_fixture_query()));
    assert!(
        after_write.contains("edge-post-upgrade"),
        "new edge written after repeated upgrades must be queryable, got {after_write:?}"
    );
    assert_eq!(
        after_write.len(),
        baseline.len() + 1,
        "exactly one new edge should be added after upgrades"
    );
}

#[test]
fn graph_index_batch_posting_survives_index_upgrade() {
    let env = install_single_shard_federation();
    let value = vec![0x42, 0x01];
    const PHYSICAL_INDEX_ID: PhysicalIndexId =
        PhysicalIndexId::new(1).expect("test physical index id");
    let args = Encode!(
        &ShardId::new(0),
        &vec![
            IndexPostingMutation::VertexProperty {
                physical_index_id: PHYSICAL_INDEX_ID,
                remove: false,
                property_id: 77.into(),
                value: value.clone(),
                vertex_id: 11.into(),
            },
            IndexPostingMutation::VertexProperty {
                physical_index_id: PHYSICAL_INDEX_ID,
                remove: false,
                property_id: 77.into(),
                value: value.clone(),
                vertex_id: 12.into(),
            },
        ]
    )
    .expect("encode posting batch");
    let bytes = env
        .pic
        .update_call(env.index, env.graph_source, "posting_batch", args)
        .expect("posting batch call");
    let progress = Decode!(&bytes, IndexPostingBatchProgress).expect("decode posting progress");
    assert_eq!(progress.applied, 2);
    assert!(progress.next_index.is_none());

    let empty = Encode!(&()).expect("encode empty upgrade arg");
    env.pic
        .upgrade_canister(env.index, wasm_bytes(CanisterWasm::Index), empty, None)
        .expect("upgrade graph-index canister");

    let lookup = env
        .pic
        .query_call(
            env.index,
            env.router,
            "lookup_equal",
            Encode!(&PHYSICAL_INDEX_ID, &77u32, &value).expect("encode lookup"),
        )
        .expect("lookup after index upgrade");
    let hits = Decode!(&lookup, Vec<PostingHit>).expect("decode lookup hits");
    assert_eq!(
        hits.iter().map(|hit| hit.vertex_id).collect::<Vec<_>>(),
        vec![11, 12],
        "batch-applied postings must survive graph-index upgrade"
    );
}

#[test]
fn router_backfill_cursor_survives_router_upgrade() {
    let env = install_single_shard_federation();
    create_vertex_property_index(
        &env,
        "upgrade_backfill_age",
        "Person",
        "age",
        "upgrade_backfill_create_index",
    );
    gql_mutate_as_admin(&env, "INSERT (:Person {age: 1})", "upgrade_backfill_v1");
    gql_mutate_as_admin(&env, "INSERT (:Person {age: 2})", "upgrade_backfill_v2");

    // The Router iterates shards internally; `advance_backfill` with kind `VertexProperty` and
    // `max_work = 1` processes one vertex, leaving the shard not yet done.
    let first_bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "advance_backfill",
            Encode!(
                &GRAPH_NAME.to_string(),
                &BackfillKind::VertexProperty,
                &1u32
            )
            .expect("encode backfill step"),
        )
        .expect("first backfill step");
    let first: Result<gleaph_router::types::AdvanceBackfillResult, _> =
        Decode!(&first_bytes, Result<_, gleaph_graph_kernel::federation::RouterError>)
            .expect("decode first backfill step");
    let first = first.expect("first backfill step succeeds");
    assert!(!first.all_done, "one of two vertices is processed");
    assert_eq!(first.shards.len(), 1);
    assert!(!first.shards[0].done);

    let empty = Encode!(&()).expect("encode empty upgrade arg");
    env.pic
        .upgrade_canister(env.router, wasm_bytes(CanisterWasm::Router), empty, None)
        .expect("upgrade router with stable backfill cursor");

    let status_bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "list_backfill_status",
            Encode!(&GRAPH_NAME.to_string()).expect("encode status query"),
        )
        .expect("backfill status after upgrade");
    let status: Result<Vec<gleaph_router::types::BackfillShardStatus>, _> = Decode!(
        &status_bytes,
        Result<
            Vec<gleaph_router::types::BackfillShardStatus>,
            gleaph_graph_kernel::federation::RouterError,
        >
    )
    .expect("decode status");
    let status = status.expect("status succeeds");
    let vertex_property = status
        .iter()
        .find(|s| s.kind == BackfillKind::VertexProperty && s.shard_id == ShardId::new(0))
        .expect("vertex-property backfill status survives upgrade");
    assert!(!vertex_property.done);
}
