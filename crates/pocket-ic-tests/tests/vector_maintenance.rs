//! PocketIC coverage for vector maintenance: a partition past the split size is split by the
//! vector canister's own timer, the Router forwards status and a manual step to the activated
//! target, and an upgrade keeps the split index searchable.

#![expect(
    clippy::expect_used,
    reason = "test helpers report a failure by panicking, as the test itself would"
)]
#![cfg_attr(
    test,
    expect(
        clippy::as_conversions,
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::indexing_slicing,
        clippy::unwrap_used,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

use candid::{Decode, Encode, Principal};
use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::federation::{RouterError, ShardId};
use gleaph_graph_kernel::vector_index::{
    VectorEmbeddingSyncOp, VectorEncoding, VectorIndexStatus, VectorMaintenanceProgress,
    VectorMetric, VectorSearchResult, VectorSubject, VectorSyncBatchOutcome,
    VectorSyncBatchUnavailable,
};
use gleaph_pocket_ic_tests::CanisterWasm;
use gleaph_pocket_ic_tests::{
    FederationEnv, GRAPH_NAME, ensure_user_graph_type, install_federation, install_vector_canister,
};
use gleaph_router::types::{AdminAttachVectorIndexShardArgs, RegisterVectorIndexArgs};

const EMBEDDING_NAME: &str = "vector_maint_vec";
const INDEX_ID: u32 = 1;
const DIMS: u16 = 4;
/// The vector canister's split size, plus some.
const ROWS: u32 = 4100;

fn vec_bytes(v: [f32; 4]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn point(i: u32) -> [f32; 4] {
    let x = i as f32;
    [x.sin(), x.cos(), (0.3 * x).sin(), 1.0]
}

fn router_graph_id(env: &FederationEnv) -> GraphId {
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "get_graph_id",
            Encode!(&GRAPH_NAME.to_string()).expect("encode"),
        )
        .expect("get_graph_id call");
    Decode!(&bytes, Result<GraphId, RouterError>)
        .expect("decode")
        .expect("graph id")
}

fn update<T: candid::CandidType + for<'de> candid::Deserialize<'de>>(
    env: &FederationEnv,
    canister: Principal,
    sender: Principal,
    method: &str,
    args: Vec<u8>,
) -> T {
    let bytes = env
        .pic
        .update_call(canister, sender, method, args)
        .unwrap_or_else(|e| panic!("{method} call: {e:?}"));
    Decode!(&bytes, T).unwrap_or_else(|e| panic!("{method} decode: {e}"))
}

/// Registers the index, activates dispatch, and attaches both shards to `vector`.
fn activated_vector(env: &FederationEnv) -> Principal {
    let vector = install_vector_canister(&env.pic, env.router);
    let args = RegisterVectorIndexArgs {
        logical_graph_name: GRAPH_NAME.to_string(),
        embedding_name: EMBEDDING_NAME.to_string(),
        index_id: INDEX_ID,
        dims: DIMS,
        labels: vec!["User".to_string()],
        metric: Some(VectorMetric::L2Squared),
        encoding: None,
        target: Some(vector),
        if_not_exists: false,
    };
    update::<Result<bool, RouterError>>(
        env,
        env.router,
        env.admin,
        "admin_register_vector_index",
        Encode!(&args).unwrap(),
    )
    .expect("register");
    update::<Result<(), RouterError>>(
        env,
        env.router,
        env.admin,
        "set_vector_dispatch_enabled",
        Encode!(&true).unwrap(),
    )
    .expect("activate");
    let graph_id = router_graph_id(env);
    for (shard, graph) in [(0, env.graph_source), (1, env.graph_dest)] {
        update::<Result<(), String>>(
            env,
            graph,
            env.router,
            "admin_set_vector_canister",
            Encode!(&vector).unwrap(),
        )
        .expect("graph routing");
        update::<Result<(), String>>(
            env,
            vector,
            env.router,
            "admin_attach_shard_canister",
            Encode!(&graph_id, &ShardId::new(shard), &graph).unwrap(),
        )
        .expect("vector attach");
        let args = AdminAttachVectorIndexShardArgs {
            logical_graph_name: GRAPH_NAME.to_string(),
            shard_id: ShardId::new(shard),
            vector_canister: vector,
        };
        update::<Result<(), RouterError>>(
            env,
            env.router,
            env.admin,
            "attach_vector_shard",
            Encode!(&args).unwrap(),
        )
        .expect("router attach");
    }
    vector
}

fn seed(env: &FederationEnv, vector: Principal) {
    let ops: Vec<VectorEmbeddingSyncOp> = (0..ROWS)
        .map(|i| VectorEmbeddingSyncOp {
            index_id: INDEX_ID,
            embedding_name_id: 0,
            subject: VectorSubject::Vertex {
                shard_id: ShardId::new(0),
                vertex_id: i,
            },
            mutation_id: 1,
            encoding: VectorEncoding::F32,
            dims: DIMS,
            metric: VectorMetric::L2Squared,
            bytes: vec_bytes(point(i)),
            remove: false,
        })
        .collect();
    for chunk in ops.chunks(1000) {
        let out = update::<Result<VectorSyncBatchOutcome, VectorSyncBatchUnavailable>>(
            env,
            vector,
            env.graph_source,
            "vector_sync_batch_outcome",
            Encode!(&chunk.to_vec()).unwrap(),
        )
        .expect("available");
        assert_eq!(
            out,
            VectorSyncBatchOutcome::Progress {
                applied: chunk.len() as u32
            }
        );
    }
}

fn shape(env: &FederationEnv) -> VectorIndexStatus {
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "get_vector_index_shape",
            Encode!(&GRAPH_NAME.to_string(), &INDEX_ID).unwrap(),
        )
        .expect("get_vector_index_shape call");
    Decode!(&bytes, Result<VectorIndexStatus, RouterError>)
        .expect("decode")
        .expect("shape")
}

fn step(env: &FederationEnv, sender: Principal) -> Result<VectorMaintenanceProgress, RouterError> {
    update(
        env,
        env.router,
        sender,
        "advance_vector_maintenance",
        Encode!(&GRAPH_NAME.to_string(), &INDEX_ID).unwrap(),
    )
}

fn nearest(env: &FederationEnv, i: u32) -> u32 {
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "vector_search",
            Encode!(
                &GRAPH_NAME.to_string(),
                &EMBEDDING_NAME.to_string(),
                &vec_bytes(point(i)),
                &1u32
            )
            .unwrap(),
        )
        .expect("vector_search call");
    let result = Decode!(&bytes, Result<VectorSearchResult, RouterError>)
        .expect("decode")
        .expect("search");
    let VectorSubject::Vertex { vertex_id, .. } = result.hits[0].subject;
    vertex_id
}

#[test]
fn the_timer_splits_oversized_partitions_and_the_router_forwards_maintenance() {
    let env = install_federation();
    ensure_user_graph_type(&env);
    let vector = activated_vector(&env);
    seed(&env, vector);

    // The batch armed the timer; a few rounds let it run its split.
    for _ in 0..5 {
        env.pic.tick();
    }
    let s = shape(&env);
    assert_eq!(s.live_rows, u64::from(ROWS));
    assert_eq!((s.partitions, s.oversized_partitions), (2, 0), "{s:?}");
    assert!(s.largest_partition_rows < s.split_at);

    // A manual step has nothing left to do; a stranger may not step.
    assert_eq!(
        step(&env, env.admin).expect("step"),
        VectorMaintenanceProgress {
            splits: 0,
            oversized_partitions: 0
        }
    );
    assert!(matches!(
        step(&env, Principal::from_slice(&[0x42; 29])),
        Err(RouterError::Forbidden)
    ));

    // Each row is its own nearest neighbour, before and after an upgrade.
    for i in [0, 17, 2048, ROWS - 1] {
        assert_eq!(nearest(&env, i), i);
    }
    env.pic
        .upgrade_canister(
            vector,
            gleaph_pocket_ic_tests::wasm_bytes(CanisterWasm::VectorIndex),
            Encode!().unwrap(),
            None,
        )
        .expect("vector upgrade");
    assert_eq!(shape(&env), s);
    for i in [0, 17, 2048, ROWS - 1] {
        assert_eq!(nearest(&env, i), i);
    }
}
