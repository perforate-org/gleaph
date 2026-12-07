use super::super::stable::bulk_load::{
    BulkLoadChunkEnvelopeV1, BulkLoadChunkProgressV1, BulkLoadChunkReceiptKey,
    BulkLoadChunkReceiptRecordV1, BulkLoadGraphReceiptV1, BulkLoadGraphRequestV1,
};
use super::super::stable::label_stats::{
    BulkLoadCoordinatorV1, BulkLoadLifecycleV1, BulkLoadTargetV1,
};
use super::super::stable::label_stats::{
    ClientMutationKey, LabelStats, RouterMutationPayloadV1, RouterMutationRecord,
    RouterMutationShardV1,
};
use super::*;
use crate::facade::stable::{
    ROUTER_BULK_LOAD_CHUNK_RECEIPTS, ROUTER_EDGE_INLINE_PROPERTY_PROFILES,
};
use crate::facade::store::bulk_load::BulkChildRef;
use crate::init::RouterInitArgs;

use crate::types::{
    AdminAttachVectorIndexShardArgs, AdminRegisterShardArgs, AtomicInsertVertexV1, BulkLoadChunkV1,
    GraphRegistryEntry, GraphStatus, ProvisioningState,
};
use candid::Principal;
use gleaph_graph_kernel::entry::EdgeInlinePropertyProfile;
use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::federation::ShardId;
use gleaph_graph_kernel::plan_exec::{
    GraphOrderedVertexBatchReceiptV1, LabelStatsDelta, LabelStatsDeltaEventWire,
    OrderedVertexBatchGraphItemV1, OrderedVertexBatchGraphRequestV1, ResolvedInlineSchema,
    ResolvedLabelTable, ResolvedPropertyTable,
};
use leaph_gql::types::EdgeDirection;
use leaph_gql_planner::{NodeLabelRef, PhysicalPlan, PlanOp};
use std::collections::BTreeSet;
use std::ops::Bound;

use crate::facade::stable::graph_catalog::lookup_graph_id;
#[cfg(test)]
use crate::facade::store::bulk_load::BULK_LOAD_RECEIPT_ROW_READS;
use crate::facade::store::registry_invariants::assert_registry_invariants;

pub(crate) fn graph_principal(byte: u8) -> Principal {
    Principal::self_authenticating([byte; 32])
}

pub(crate) fn test_init_args() -> RouterInitArgs {
    RouterInitArgs {
        issuing_principal: Principal::anonymous(),
        initial_admins: vec![],
        provision_canister: None,
    }
}

pub(crate) fn register_test_graph(store: &RouterStore, admin: Principal, name: &str) {
    store
        .admin_register_graph(
            admin,
            GraphRegistryEntry {
                graph_id: GraphId::from_raw(0),
                canister_id: Principal::management_canister(),
                owner: admin,
                admins: BTreeSet::new(),
                status: GraphStatus::Active,
                version: 1,
                updated_at_ns: 0,
                provisioning_state: ProvisioningState::None,
                is_home: false,
            },
            name,
        )
        .expect("register graph");
    assert_registry_invariants();
}

fn tenant_main_graph_id() -> GraphId {
    lookup_graph_id("tenant.main").expect("tenant.main")
}

fn test_mutation_key(caller: Principal, graph_id: GraphId, name: &str) -> ClientMutationKey {
    crate::facade::store::test_mutation_key(caller, graph_id, name)
}

#[test]
fn list_shards_for_graph_returns_matching_registrations() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    register_test_graph(&store, admin, "other.graph");

    let graph_a = graph_principal(1);
    let graph_b = graph_principal(4);
    let graph_c = graph_principal(5);
    let index = graph_principal(2);

    for (shard_id, graph) in [
        (ShardId::new(0), graph_a),
        (ShardId::new(1), graph_c),
        (ShardId::new(0), graph_b),
    ] {
        futures::executor::block_on(store.admin_register_shard(
            admin,
            AdminRegisterShardArgs {
                shard_id,
                graph_canister: graph,
                logical_graph_name: if graph == graph_b {
                    "other.graph".into()
                } else {
                    "tenant.main".into()
                },
            },
        ))
        .expect("register");
        futures::executor::block_on(store.admin_attach_index_shard(
            admin,
            crate::types::AdminAttachIndexShardArgs {
                logical_graph_name: if graph == graph_b {
                    "other.graph".into()
                } else {
                    "tenant.main".into()
                },
                shard_id,
                index_canister: index,
            },
        ))
        .expect("attach index");
    }

    let listed = store.list_shards_for_graph("tenant.main").expect("list");
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().any(|e| e.shard_id == ShardId::new(0)));
    assert!(listed.iter().any(|e| e.shard_id == ShardId::new(1)));
}

#[test]
fn unregister_shard_removes_registry_and_leaves_siblings() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    let graph_a = graph_principal(1);
    let graph_b = graph_principal(4);
    let index = graph_principal(2);

    for (shard_id, graph) in [(ShardId::new(0), graph_a), (ShardId::new(1), graph_b)] {
        futures::executor::block_on(store.admin_register_shard(
            admin,
            AdminRegisterShardArgs {
                shard_id,
                graph_canister: graph,
                logical_graph_name: "tenant.main".into(),
            },
        ))
        .expect("register");
        futures::executor::block_on(store.admin_attach_index_shard(
            admin,
            crate::types::AdminAttachIndexShardArgs {
                logical_graph_name: "tenant.main".into(),
                shard_id,
                index_canister: index,
            },
        ))
        .expect("attach index");
    }

    futures::executor::block_on(store.admin_unregister_shard(
        admin,
        "tenant.main",
        ShardId::new(0),
    ))
    .expect("unregister");

    let listed = store.list_shards_for_graph("tenant.main").expect("list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].shard_id, ShardId::new(1));
    assert_eq!(listed[0].graph_canister, graph_b);
    let graph_id = tenant_main_graph_id();
    assert!(store.resolve_shard(graph_id, ShardId::new(0)).is_err());
    assert!(store.resolve_shard(graph_id, ShardId::new(1)).is_ok());
    assert_registry_invariants();
}

/// An indexless shard (ADR 0054) carries the anonymous index target, so unregistering it must not
/// call the index detach: the call would go to the anonymous principal and fail.
#[test]
fn unregister_indexless_shard_skips_the_index_detach() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register");

    crate::index_sync::set_test_detach_shard_hook(async {
        panic!("an indexless shard must not be detached from an index canister");
    });
    futures::executor::block_on(store.admin_unregister_shard(
        admin,
        "tenant.main",
        ShardId::new(0),
    ))
    .expect("unregister");

    assert!(
        store
            .list_shards_for_graph("tenant.main")
            .expect("list")
            .is_empty()
    );
    assert_registry_invariants();
}

fn register_targeted_text_index(
    graph_id: GraphId,
    text_index_id: u32,
    property_id: u32,
    target: Option<Principal>,
) {
    use crate::facade::stable::text_index_catalog::{TextIndexDefinition, register_text_index};
    use gleaph_graph_kernel::entry::{PropertyId, VertexLabelId};

    let index_name_id = crate::facade::stable::index_name_catalog::intern_index_name(
        graph_id,
        &format!("shard_text_writer_idx_{text_index_id}"),
    )
    .expect("intern text index name");
    register_text_index(
        graph_id,
        TextIndexDefinition {
            text_index_id,
            index_name_id,
            label_id: VertexLabelId::from_raw(1),
            property_id: PropertyId::from_raw(property_id),
            analyzer_id: 1,
            kinds: Vec::new(),
            positions: Default::default(),
            language: Default::default(),
            stop_words: Default::default(),
            document_limit: Default::default(),
            target,
        },
        false,
    )
    .expect("register text index");
}

#[test]
fn shard_registered_after_text_index_is_attached_and_unregister_detaches_it() {
    use crate::text_sync::{TextHandshakeCall, take_test_calls};

    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let graph_id = tenant_main_graph_id();
    let register = |shard_id: ShardId, graph_canister: Principal| {
        futures::executor::block_on(store.admin_register_shard(
            admin,
            AdminRegisterShardArgs {
                shard_id,
                graph_canister,
                logical_graph_name: "tenant.main".into(),
            },
        ))
        .expect("register shard");
    };

    register(ShardId::new(0), graph_principal(1));
    // Two targeted definitions sharing one canister, one on its own canister, and one not yet
    // provisioned (no target, so nothing to attach).
    let text_a = graph_principal(30);
    let text_b = graph_principal(31);
    register_targeted_text_index(graph_id, 0, 10, Some(text_a));
    register_targeted_text_index(graph_id, 1, 11, Some(text_b));
    register_targeted_text_index(graph_id, 2, 12, Some(text_a));
    register_targeted_text_index(graph_id, 3, 13, None);
    take_test_calls();

    // A shard added after the indexes exist becomes a writer of every targeted definition: the
    // text canister authorizes it before the shard learns each target.
    let late = graph_principal(4);
    register(ShardId::new(1), late);
    let attach = |text_canister, property_id| {
        [
            TextHandshakeCall::Attach {
                text_canister,
                shard_id: 1,
                shard_canister: late,
            },
            TextHandshakeCall::SetGraphTarget {
                graph_canister: late,
                label_id: 1,
                property_id,
                text_canister,
            },
        ]
    };
    let expected_attach: Vec<TextHandshakeCall> =
        [attach(text_a, 10), attach(text_b, 11), attach(text_a, 12)]
            .into_iter()
            .flatten()
            .collect();
    assert_eq!(take_test_calls(), expected_attach);

    // An exact replay of the registration converges the text leg again (idempotent attach).
    register(ShardId::new(1), late);
    assert_eq!(take_test_calls(), expected_attach);

    // Unregistering detaches the shard once per distinct text canister, before the row goes.
    futures::executor::block_on(store.admin_unregister_shard(
        admin,
        "tenant.main",
        ShardId::new(1),
    ))
    .expect("unregister shard");
    let mut detached = take_test_calls();
    detached.sort_by_key(|call| format!("{call:?}"));
    let mut expected_detach = vec![
        TextHandshakeCall::Detach {
            text_canister: text_a,
            shard_id: 1,
        },
        TextHandshakeCall::Detach {
            text_canister: text_b,
            shard_id: 1,
        },
    ];
    expected_detach.sort_by_key(|call| format!("{call:?}"));
    assert_eq!(detached, expected_detach);
    assert!(store.resolve_shard(graph_id, ShardId::new(1)).is_err());
    assert!(store.resolve_shard(graph_id, ShardId::new(0)).is_ok());
    assert_registry_invariants();
}

#[test]
fn unregister_shard_prunes_graph_index_lookup_targets_to_live_shards() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let graph_id = tenant_main_graph_id();

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard 0");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            index_canister: graph_principal(2),
        },
    ))
    .expect("attach index");
    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(1),
            graph_canister: graph_principal(3),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard 1");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(1),
            index_canister: graph_principal(4),
        },
    ))
    .expect("attach index");
    let targets = store.graph_index_lookup_targets(graph_id).expect("targets");
    assert_eq!(targets.len(), 2);
    assert!(targets.contains(&graph_principal(2)));
    assert!(targets.contains(&graph_principal(4)));

    futures::executor::block_on(store.admin_unregister_shard(
        admin,
        "tenant.main",
        ShardId::new(1),
    ))
    .expect("unregister shard 1");

    assert_eq!(
        store.graph_index_lookup_targets(graph_id).expect("targets"),
        vec![graph_principal(2)]
    );
}

#[test]
fn admin_register_graph_with_random_key_persists_runtime_config() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    let entry = GraphRegistryEntry {
        graph_id: GraphId::from_raw(0),
        canister_id: Principal::management_canister(),
        owner: admin,
        admins: BTreeSet::new(),
        status: GraphStatus::Active,
        version: 1,
        updated_at_ns: 0,
        provisioning_state: ProvisioningState::None,
        is_home: false,
    };

    futures::executor::block_on(store.admin_register_graph_with_random_key(
        admin,
        entry,
        "tenant.main",
    ))
    .expect("register graph");
    let graph_id = lookup_graph_id("tenant.main").expect("graph id");
    let key = store
        .graph_element_id_encoding_key(graph_id)
        .expect("runtime key");
    assert_ne!(
        key,
        gleaph_graph_kernel::federation::ElementIdEncodingKey::host_test_fixture()
    );
}

#[test]
fn admin_register_graph_derives_distinct_element_id_keys_per_graph() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);

    for (name, is_home) in [("graph_a", true), ("graph_b", false)] {
        store
            .admin_register_graph(
                admin,
                GraphRegistryEntry {
                    graph_id: GraphId::from_raw(0),
                    canister_id: Principal::management_canister(),
                    owner: admin,
                    admins: BTreeSet::new(),
                    status: GraphStatus::Active,
                    version: 1,
                    updated_at_ns: 0,
                    provisioning_state: ProvisioningState::None,
                    is_home,
                },
                name,
            )
            .expect("register graph");
    }

    let key_a = store
        .graph_element_id_encoding_key(lookup_graph_id("graph_a").expect("graph a"))
        .expect("key a");
    let key_b = store
        .graph_element_id_encoding_key(lookup_graph_id("graph_b").expect("graph b"))
        .expect("key b");
    assert_ne!(key_a, key_b);
}

#[test]
fn register_shard_extends_runtime_index_cluster_by_group() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let graph_id = tenant_main_graph_id();

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard 0");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            index_canister: graph_principal(2),
        },
    ))
    .expect("attach index");
    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(1),
            graph_canister: graph_principal(3),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard 1");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(1),
            index_canister: graph_principal(4),
        },
    ))
    .expect("attach index");

    let runtime = crate::facade::stable::ROUTER_GRAPH_RUNTIME_CONFIG
        .with_borrow(|cfg| cfg.get(&graph_id))
        .expect("runtime config");
    assert_eq!(runtime.index_group_size, 1);
    assert_eq!(
        runtime.index_cluster,
        vec![graph_principal(2), graph_principal(4)]
    );
}

#[test]
fn register_shard_rejects_index_canister_mismatch_within_group() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let graph_id = tenant_main_graph_id();
    crate::facade::stable::ROUTER_GRAPH_RUNTIME_CONFIG.with_borrow_mut(|cfg| {
        let mut runtime = cfg.get(&graph_id).expect("runtime config");
        runtime.index_group_size = 2;
        cfg.insert(graph_id, runtime);
    });

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard 0");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            index_canister: graph_principal(2),
        },
    ))
    .expect("attach index");

    // Registration carries no index target (ADR 0054); the same-group mismatch surfaces at
    // attach time instead, when the group's canister assignment already exists.
    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(1),
            graph_canister: graph_principal(3),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard 1");
    let err = futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(1),
            index_canister: graph_principal(4),
        },
    ))
    .expect_err("group index canister mismatch");
    assert!(matches!(err, RouterError::Conflict(_)));
}

#[test]
fn unregister_graph_rejects_when_shards_exist() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            index_canister: graph_principal(2),
        },
    ))
    .expect("attach index");

    let err = store
        .admin_unregister_graph(admin, "tenant.main")
        .expect_err("must reject while shards exist");
    assert!(matches!(err, RouterError::Conflict(_)));
}

#[test]
fn unregister_graph_cascades_vocabulary_partitions() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let graph_id = tenant_main_graph_id();
    let edge = store
        .admin_intern_edge_label(admin, "tenant.main", "KNOWS")
        .expect("edge label");
    let vertex = store
        .admin_intern_vertex_label(admin, "tenant.main", "Person")
        .expect("vertex label");
    catalog_test_support::intern_property(&store, admin, "tenant.main", "age");
    store
        .commit_set_edge_label_inline_scalar_schema(graph_id, "KNOWS", "age", InlineScalarType::U16)
        .expect("inline scalar schema");
    store.apply_label_stats_delta_payload(
        graph_id,
        ShardId::new(0),
        &LabelStatsDelta {
            vertex: vec![(vertex, 2)],
            edge: vec![(edge, 1)],
        },
    );

    store
        .admin_unregister_graph(admin, "tenant.main")
        .expect("unregister graph");

    assert!(store.resolve_graph_id("tenant.main").is_err());
    register_test_graph(&store, admin, "tenant.main");
    let new_graph_id = tenant_main_graph_id();
    assert_eq!(
        store
            .admin_intern_vertex_label(admin, "tenant.main", "Person")
            .expect("vertex re-intern")
            .raw(),
        1
    );
    assert_eq!(
        store
            .admin_intern_edge_label(admin, "tenant.main", "KNOWS")
            .expect("edge re-intern")
            .raw(),
        1
    );
    assert_eq!(
        catalog_test_support::intern_property(&store, admin, "tenant.main", "age",).raw(),
        1
    );
    assert_eq!(
        store.vertex_label_stats(new_graph_id, vertex),
        LabelStats::default()
    );
    assert_eq!(
        store.edge_label_stats(new_graph_id, edge),
        LabelStats::default()
    );
    assert_eq!(
        store.vertex_label_shard_live_count(new_graph_id, ShardId::new(0), vertex),
        0
    );
    assert_eq!(
        store.edge_label_shard_live_count(new_graph_id, ShardId::new(0), edge),
        0
    );
    assert!(store.lookup_edge_label_id(new_graph_id, "KNOWS").is_ok());
    assert!(store.lookup_property_id(new_graph_id, "age").is_ok());
    assert_registry_invariants();
}

#[test]
fn unregister_graph_sweeps_grant_rows_of_the_dropped_vocabulary() {
    use gleaph_auth::{GrantSubject, GraphOperation, GraphPrivilege, GraphResource, Privilege};

    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    register_test_graph(&store, admin, "other.graph");
    let dropped_id = tenant_main_graph_id();
    let survivor_id = lookup_graph_id("other.graph").expect("other.graph");

    let traverse_on = |graph: u32, label: u32| {
        Privilege::Graph(GraphPrivilege {
            graph,
            operation: GraphOperation::Traverse(Some(gleaph_auth::Direction::Outgoing)),
            resource: GraphResource::EdgeLabel(label),
        })
    };
    let grantee = Principal::from_slice(&[7; 29]);
    // Rows on the dropped graph (named subject + PUBLIC) and survivors elsewhere: the
    // sibling graph reuses the same numeric label id, proving exact-key scoping.
    crate::facade::auth::add_grant(
        GrantSubject::Principal(grantee),
        &traverse_on(dropped_id.raw(), 1),
        None,
        None,
    )
    .expect("dropped-graph principal row");
    crate::facade::auth::add_grant(
        GrantSubject::Public,
        &traverse_on(dropped_id.raw(), 1),
        None,
        None,
    )
    .expect("dropped-graph PUBLIC row");
    crate::facade::auth::add_grant(
        GrantSubject::Principal(grantee),
        &traverse_on(survivor_id.raw(), 1),
        None,
        None,
    )
    .expect("sibling-graph row with identical label id");
    crate::facade::auth::add_grant(
        GrantSubject::Principal(grantee),
        &Privilege::ExecutePreparedQuery {
            name: gleaph_auth::PreparedQueryName::new("q").expect("valid test prepared name"),
        },
        None,
        None,
    )
    .expect("name-keyed execute row");
    assert_eq!(crate::facade::auth::grant_rows().len(), 4);

    store
        .admin_unregister_graph(admin, "tenant.main")
        .expect("unregister graph");

    let remaining = crate::facade::auth::grant_rows();
    assert_eq!(
        remaining.len(),
        2,
        "exactly the dropped graph's rows must be swept, got {remaining:?}"
    );
    assert!(matches!(
        &remaining[0].privilege,
        Privilege::ExecutePreparedQuery { .. }
    ));
    assert!(
        remaining
            .iter()
            .any(|row| row.privilege == traverse_on(survivor_id.raw(), 1))
    );
}

#[test]
fn registry_invariants_hold_after_graph_and_shard_register() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            index_canister: graph_principal(2),
        },
    ))
    .expect("attach index");

    assert_registry_invariants();
}

#[test]
fn list_shards_for_graph_fails_on_stale_shard_index() {
    use crate::facade::stable::ROUTER_SHARDS_BY_GRAPH_ID;

    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            index_canister: graph_principal(2),
        },
    ))
    .expect("attach index");

    let graph_id = tenant_main_graph_id();
    ROUTER_SHARDS_BY_GRAPH_ID.with_borrow_mut(|index| {
        let mut list = index.get(&graph_id).unwrap_or_default();
        list.shard_ids.push(ShardId::new(99));
        index.insert(graph_id, list);
    });

    let err = store
        .list_shards_for_graph("tenant.main")
        .expect_err("stale index must fail");
    assert!(matches!(err, RouterError::Internal(_)));
}

#[test]
fn check_registry_invariants_fails_when_shard_missing_from_index() {
    use super::registry_invariants::check_registry_invariants;
    use crate::facade::stable::ROUTER_SHARDS_BY_GRAPH_ID;

    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            index_canister: graph_principal(2),
        },
    ))
    .expect("attach index");

    let graph_id = tenant_main_graph_id();
    ROUTER_SHARDS_BY_GRAPH_ID.with_borrow_mut(|index| {
        index.remove(&graph_id);
    });

    let err = check_registry_invariants().expect_err("missing index entry must fail invariants");
    assert!(err.contains("ROUTER_SHARDS_BY_GRAPH_ID"));
}

#[test]
fn admin_register_shard_rejects_orphan_catalog_graph() {
    use crate::facade::stable::graph_catalog::insert_graph_name;

    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    insert_graph_name("orphan.graph", GraphId::from_raw(99)).expect("catalog insert");

    let err = futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "orphan.graph".into(),
        },
    ))
    .expect_err("orphan catalog graph");
    assert_eq!(err, RouterError::NotFound("orphan.graph".into()));
}

#[test]
fn admin_register_shard_allows_same_ordinal_under_different_graphs() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    register_test_graph(&store, admin, "other.graph");

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register under tenant.main");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            index_canister: graph_principal(2),
        },
    ))
    .expect("attach index");

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(3),
            logical_graph_name: "other.graph".into(),
        },
    ))
    .expect("same graph-local ordinal under other.graph");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "other.graph".into(),
            shard_id: ShardId::new(0),
            index_canister: graph_principal(4),
        },
    ))
    .expect("attach index");

    assert_registry_invariants();
}

#[test]
fn admin_register_shard_rejects_wrong_shard_id_for_existing_graph_canister() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard 0");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            index_canister: graph_principal(2),
        },
    ))
    .expect("attach index");

    let err = futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(1),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect_err("wrong shard id must not succeed");

    assert!(matches!(err, RouterError::Conflict(_)));
    assert_registry_invariants();
}

#[test]
fn pending_shard_excluded_from_index_lookup_targets() {
    use crate::facade::stable::ROUTER_SHARDS;
    use gleaph_graph_kernel::federation::GraphShardKey;

    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            index_canister: graph_principal(2),
        },
    ))
    .expect("attach index");

    let graph_id = tenant_main_graph_id();
    assert_eq!(
        store.graph_index_lookup_targets(graph_id).expect("targets"),
        vec![graph_principal(2)]
    );

    ROUTER_SHARDS.with_borrow_mut(|shards| {
        let key = GraphShardKey::new(graph_id, ShardId::new(0));
        let mut entry = shards.get(&key).expect("shard row");
        entry.index_attached = false;
        shards.insert(key, entry);
    });
    assert!(
        store
            .graph_index_lookup_targets(graph_id)
            .expect("targets")
            .is_empty()
    );
}

#[test]
fn unregister_shard_never_reuses_the_retired_graph_local_id() {
    use crate::facade::stable::{
        ROUTER_GRAPH_RUNTIME_CONFIG, ROUTER_SHARD_BY_GRAPH, ROUTER_SHARDS,
        ROUTER_SHARDS_BY_GRAPH_ID,
    };

    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            index_canister: graph_principal(2),
        },
    ))
    .expect("attach index");

    futures::executor::block_on(store.admin_unregister_shard(
        admin,
        "tenant.main",
        ShardId::new(0),
    ))
    .expect("unregister shard");

    let graph_id = tenant_main_graph_id();
    let shards_before: Vec<_> = ROUTER_SHARDS.with_borrow(|rows| {
        rows.iter()
            .map(|entry| (*entry.key(), entry.value()))
            .collect()
    });
    let reverse_before: Vec<_> = ROUTER_SHARD_BY_GRAPH.with_borrow(|rows| {
        rows.iter()
            .map(|entry| (*entry.key(), entry.value()))
            .collect()
    });
    let list_before = ROUTER_SHARDS_BY_GRAPH_ID.with_borrow(|rows| rows.get(&graph_id));
    let runtime_before = ROUTER_GRAPH_RUNTIME_CONFIG
        .with_borrow(|configs| configs.get(&graph_id))
        .expect("runtime config");

    let stale = futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(3),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect_err("retired shard id must not be reused");
    assert_eq!(
        stale,
        RouterError::Conflict(
            "expected next graph-local shard ShardId(1) for `tenant.main`, got ShardId(0)"
                .to_string()
        )
    );
    assert!(
        store
            .list_shards_for_graph("tenant.main")
            .expect("list after rejected reuse")
            .is_empty(),
        "rejected reuse must not recreate any registry row"
    );
    assert_eq!(
        ROUTER_SHARDS.with_borrow(|rows| {
            rows.iter()
                .map(|entry| (*entry.key(), entry.value()))
                .collect::<Vec<_>>()
        }),
        shards_before
    );
    assert_eq!(
        ROUTER_SHARD_BY_GRAPH.with_borrow(|rows| {
            rows.iter()
                .map(|entry| (*entry.key(), entry.value()))
                .collect::<Vec<_>>()
        }),
        reverse_before
    );
    assert_eq!(
        ROUTER_SHARDS_BY_GRAPH_ID.with_borrow(|rows| rows.get(&graph_id)),
        list_before
    );
    assert_eq!(
        ROUTER_GRAPH_RUNTIME_CONFIG
            .with_borrow(|configs| configs.get(&graph_id))
            .expect("runtime config"),
        runtime_before,
        "rejected reuse must leave the complete runtime config unchanged"
    );

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(1),
            graph_canister: graph_principal(3),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register next never-issued shard id");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(1),
            index_canister: graph_principal(4),
        },
    ))
    .expect("attach index");

    let listed = store.list_shards_for_graph("tenant.main").expect("list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].shard_id, ShardId::new(1));
    assert_eq!(
        ROUTER_GRAPH_RUNTIME_CONFIG
            .with_borrow(|configs| configs.get(&graph_id))
            .expect("runtime config")
            .next_shard_id,
        2
    );

    assert_registry_invariants();
}

#[test]
fn exhausted_graph_local_shard_allocator_rejects_without_registry_mutation() {
    use crate::facade::stable::{
        ROUTER_GRAPH_RUNTIME_CONFIG, ROUTER_SHARD_BY_GRAPH, ROUTER_SHARDS,
        ROUTER_SHARDS_BY_GRAPH_ID,
    };

    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let graph_id = tenant_main_graph_id();
    let expected_runtime = ROUTER_GRAPH_RUNTIME_CONFIG.with_borrow_mut(|configs| {
        let mut runtime = configs.get(&graph_id).expect("runtime config");
        runtime.next_shard_id = u64::from(u32::MAX) + 1;
        configs.insert(graph_id, runtime.clone());
        runtime
    });

    let error = futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(u32::MAX),
            graph_canister: graph_principal(3),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect_err("exhausted shard allocator");
    assert_eq!(
        error,
        RouterError::IdExhausted(format!("shard for graph {graph_id:?}"))
    );
    assert!(ROUTER_SHARDS.with_borrow(ic_stable_structures::BTreeMap::is_empty));
    assert!(ROUTER_SHARD_BY_GRAPH.with_borrow(ic_stable_structures::BTreeMap::is_empty));
    assert!(ROUTER_SHARDS_BY_GRAPH_ID.with_borrow(|rows| rows.get(&graph_id).is_none()));
    assert_eq!(
        ROUTER_GRAPH_RUNTIME_CONFIG.with_borrow(|configs| configs.get(&graph_id)),
        Some(expected_runtime)
    );
    assert_registry_invariants();
}

#[test]
fn registry_invariants_reject_active_shard_at_allocator_high_water() {
    use super::registry_invariants::check_registry_invariants;
    use crate::facade::stable::ROUTER_GRAPH_RUNTIME_CONFIG;

    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            index_canister: graph_principal(2),
        },
    ))
    .expect("attach index");

    let graph_id = tenant_main_graph_id();
    ROUTER_GRAPH_RUNTIME_CONFIG.with_borrow_mut(|configs| {
        let mut runtime = configs.get(&graph_id).expect("runtime config");
        runtime.next_shard_id = 0;
        configs.insert(graph_id, runtime);
    });

    let error = check_registry_invariants().expect_err("high-water corruption must fail");
    assert!(
        error.contains("is not below runtime next_shard_id 0"),
        "unexpected invariant error: {error}"
    );
}

#[test]
fn unregister_shard_with_vector_target_removes_vector_readiness_row() {
    use crate::facade::stable::ROUTER_SHARDS;
    use gleaph_graph_kernel::federation::GraphShardKey;

    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            index_canister: graph_principal(2),
        },
    ))
    .expect("attach index");

    let graph_id = tenant_main_graph_id();
    let vector_canister = graph_principal(7);
    graph_type_catalog_vocabulary::register_vector_def(graph_id, 1, vector_canister);
    futures::executor::block_on(store.admin_attach_vector_index_shard(
        admin,
        AdminAttachVectorIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            vector_canister,
        },
    ))
    .expect("attach vector target");

    ROUTER_SHARDS.with_borrow(|shards| {
        let entry = shards
            .get(&GraphShardKey::new(graph_id, ShardId::new(0)))
            .expect("shard row");
        assert_eq!(entry.vector_canister, Some(vector_canister));
        assert!(entry.vector_index_attached);
    });

    futures::executor::block_on(store.admin_unregister_shard(
        admin,
        "tenant.main",
        ShardId::new(0),
    ))
    .expect("unregister shard");

    assert!(store.resolve_shard(graph_id, ShardId::new(0)).is_err());
    assert_registry_invariants();
}

#[test]
fn unregister_start_response_loss_then_register_requires_explicit_vector_reattach() {
    use crate::facade::stable::{ROUTER_SHARDS, vector_activation};
    use gleaph_graph_kernel::federation::GraphShardKey;

    let _guard = crate::facade::stable::vector_ingest_outbox::test_lock();
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let graph_id = tenant_main_graph_id();
    let shard_id = ShardId::new(0);
    let graph_canister = graph_principal(1);
    let index_canister = graph_principal(2);
    let vector_canister = graph_principal(7);

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id,
            graph_canister,
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id,
            index_canister,
        },
    ))
    .expect("attach index");
    graph_type_catalog_vocabulary::register_vector_def(graph_id, 1, vector_canister);
    futures::executor::block_on(store.admin_attach_vector_index_shard(
        admin,
        AdminAttachVectorIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id,
            vector_canister,
        },
    ))
    .expect("attach vector target");
    vector_activation::set_vector_dispatch_globally_enabled(true);
    assert!(store.graph_vector_dispatch_ready(graph_id));

    // Model a Vector detach that committed remotely but whose response was lost: only the
    // synchronous canonical unregister-start transition is observed, so the registry row and exact
    // retry target remain.
    RouterStore::commit_begin_shard_unregister(graph_id, shard_id)
        .expect("begin unregister before detach await");
    let key = GraphShardKey::new(graph_id, shard_id);
    let unregistering = ROUTER_SHARDS
        .with_borrow(|shards| shards.get(&key))
        .expect("unregistering shard row");
    assert!(!unregistering.index_attached);
    assert!(
        !unregistering.vector_index_attached,
        "unregister start must revoke Vector readiness before the detach await"
    );
    assert_eq!(unregistering.vector_canister, Some(vector_canister));

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id,
            graph_canister,
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("re-register index attachment after lost detach response");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id,
            index_canister,
        },
    ))
    .expect("attach index");
    let reregistered = ROUTER_SHARDS
        .with_borrow(|shards| shards.get(&key))
        .expect("re-registered shard row");
    assert!(reregistered.index_attached);
    assert!(!reregistered.vector_index_attached);
    assert_eq!(reregistered.vector_canister, None);
    assert!(
        reregistered.vector_attach_epoch > unregistering.vector_attach_epoch,
        "index re-registration must advance the epoch that owns delayed unregister work"
    );
    assert!(
        !store.graph_vector_dispatch_ready(graph_id),
        "index re-registration alone must not restore full Vector readiness"
    );

    futures::executor::block_on(store.admin_attach_vector_index_shard(
        admin,
        AdminAttachVectorIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id,
            vector_canister,
        },
    ))
    .expect("explicit canonical Vector reattach");
    assert!(store.graph_vector_dispatch_ready(graph_id));
    vector_activation::set_vector_dispatch_globally_enabled(false);
    assert_registry_invariants();
}

#[test]
fn stale_vector_attach_finalizer_after_unregister_reregister_requires_new_attach() {
    use crate::facade::stable::{ROUTER_SHARDS, graph_catalog, vector_activation};
    use gleaph_graph_kernel::federation::GraphShardKey;

    let _guard = crate::facade::stable::vector_ingest_outbox::test_lock();
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let graph_id = tenant_main_graph_id();
    let shard_id = ShardId::new(0);
    let graph_canister = graph_principal(1);
    let index_canister = graph_principal(2);
    let vector_canister = graph_principal(7);
    let key = GraphShardKey::new(graph_id, shard_id);

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id,
            graph_canister,
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id,
            index_canister,
        },
    ))
    .expect("attach index");
    graph_type_catalog_vocabulary::register_vector_def(graph_id, 1, vector_canister);
    vector_activation::set_vector_dispatch_globally_enabled(true);

    let old_claim =
        RouterStore::commit_claim_shard_vector_target(graph_id, shard_id, vector_canister)
            .expect("claim old Vector attach target before await");
    RouterStore::commit_begin_shard_unregister(graph_id, shard_id)
        .expect("begin unregister while old Vector callback is pending");
    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id,
            graph_canister,
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("re-register index attachment");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id,
            index_canister,
        },
    ))
    .expect("attach index");

    let reregistered = ROUTER_SHARDS
        .with_borrow(|shards| shards.get(&key))
        .expect("re-registered shard row");
    assert!(reregistered.index_attached);
    assert_eq!(reregistered.vector_canister, None);
    assert!(!reregistered.vector_index_attached);

    let error = RouterStore::commit_set_shard_vector_attached(graph_id, shard_id, old_claim)
        .expect_err("old Vector attach finalizer must be stale after re-registration");
    assert_eq!(
        error,
        RouterError::Conflict(format!(
            "stale vector attach claim for shard {shard_id:?}: epoch {} is not current epoch {}",
            old_claim.epoch, reregistered.vector_attach_epoch
        ))
    );
    assert!(!store.graph_vector_dispatch_ready(graph_id));
    assert_eq!(
        graph_catalog::scan_attached_vector_lane(None)
            .expect("scan catalog after stale finalizer")
            .lane,
        None,
        "the stale finalizer must not make the lane discoverable"
    );

    futures::executor::block_on(store.admin_attach_vector_index_shard(
        admin,
        AdminAttachVectorIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id,
            vector_canister,
        },
    ))
    .expect("explicit new Vector attach");
    assert!(store.graph_vector_dispatch_ready(graph_id));

    vector_activation::set_vector_dispatch_globally_enabled(false);
    assert_registry_invariants();
}

#[test]
fn same_target_vector_reattach_claim_fences_delayed_pre_unregister_finalizer() {
    use crate::facade::stable::{ROUTER_SHARDS, graph_catalog, vector_activation};
    use gleaph_graph_kernel::federation::GraphShardKey;

    let _guard = crate::facade::stable::vector_ingest_outbox::test_lock();
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let graph_id = tenant_main_graph_id();
    let shard_id = ShardId::new(0);
    let graph_canister = graph_principal(1);
    let index_canister = graph_principal(2);
    let vector_canister = graph_principal(7);
    let key = GraphShardKey::new(graph_id, shard_id);

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id,
            graph_canister,
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id,
            index_canister,
        },
    ))
    .expect("attach index");
    let initially_registered = ROUTER_SHARDS
        .with_borrow(|shards| shards.get(&key))
        .expect("initial shard row");
    assert!(initially_registered.index_attached);
    assert_eq!(initially_registered.vector_canister, None);
    assert!(!initially_registered.vector_index_attached);

    graph_type_catalog_vocabulary::register_vector_def(graph_id, 1, vector_canister);
    vector_activation::set_vector_dispatch_globally_enabled(true);

    // Model the old Vector attach message after it has claimed the exact target but before its
    // remote attach response invokes the local readiness finalizer.
    let old_claim =
        RouterStore::commit_claim_shard_vector_target(graph_id, shard_id, vector_canister)
            .expect("claim old Vector attach target before await");
    assert_eq!(
        RouterStore::commit_claim_shard_vector_target(graph_id, shard_id, vector_canister)
            .expect("concurrent duplicate shares the old claim"),
        old_claim,
        "a same-target duplicate before await must replay the in-flight claim"
    );
    let claimed = ROUTER_SHARDS
        .with_borrow(|shards| shards.get(&key))
        .expect("claimed shard row");
    assert_eq!(claimed.vector_canister, Some(vector_canister));
    assert!(!claimed.vector_index_attached);

    RouterStore::commit_begin_shard_unregister(graph_id, shard_id)
        .expect("begin unregister while old Vector callback is pending");
    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id,
            graph_canister,
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("re-register index attachment");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id,
            index_canister,
        },
    ))
    .expect("attach index");

    let reregistered = ROUTER_SHARDS
        .with_borrow(|shards| shards.get(&key))
        .expect("re-registered shard row");
    assert!(reregistered.index_attached);
    assert_eq!(reregistered.vector_canister, None);
    assert!(!reregistered.vector_index_attached);

    // A new explicit attach to the same target claims the re-registered row before its remote
    // await. The delayed finalizer below still belongs to the pre-unregister attach and must not
    // satisfy this newer claim merely because the target principal is equal.
    let new_claim =
        RouterStore::commit_claim_shard_vector_target(graph_id, shard_id, vector_canister)
            .expect("claim new same-target Vector attach before await");
    assert_eq!(new_claim.vector_canister, old_claim.vector_canister);
    assert!(
        new_claim.epoch > old_claim.epoch,
        "unregister and re-registration must fence the old same-target claim"
    );
    assert_eq!(
        RouterStore::commit_claim_shard_vector_target(graph_id, shard_id, vector_canister)
            .expect("concurrent duplicate shares the new claim"),
        new_claim,
        "a same-target duplicate must not supersede the current in-flight claim"
    );

    let error = RouterStore::commit_set_shard_vector_attached(graph_id, shard_id, old_claim)
        .expect_err("old Vector attach finalizer must be stale after re-registration");
    assert_eq!(
        error,
        RouterError::Conflict(format!(
            "stale vector attach claim for shard {shard_id:?}: epoch {} is not current epoch {}",
            old_claim.epoch, new_claim.epoch
        ))
    );
    assert!(!store.graph_vector_dispatch_ready(graph_id));
    assert_eq!(
        graph_catalog::scan_attached_vector_lane(None)
            .expect("scan catalog after stale finalizer")
            .lane,
        None,
        "the stale finalizer must not make the lane discoverable"
    );

    RouterStore::commit_set_shard_vector_attached(graph_id, shard_id, new_claim)
        .expect("new same-target Vector attach finalizer");
    assert!(store.graph_vector_dispatch_ready(graph_id));
    assert_eq!(
        graph_catalog::scan_attached_vector_lane(None)
            .expect("scan catalog after explicit Vector attach")
            .lane,
        Some(graph_catalog::AttachedVectorLane {
            vector_target: vector_canister,
            shard_id,
        })
    );

    vector_activation::set_vector_dispatch_globally_enabled(false);
    assert_registry_invariants();
}

#[test]
fn delayed_unregister_cannot_detach_or_remove_new_same_target_ownership() {
    use crate::facade::stable::ROUTER_SHARDS;
    use gleaph_graph_kernel::federation::GraphShardKey;
    use std::cell::Cell;
    use std::rc::Rc;

    let _guard = crate::facade::stable::vector_ingest_outbox::test_lock();
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let graph_id = tenant_main_graph_id();
    let shard_id = ShardId::new(0);
    let graph_canister = graph_principal(1);
    let index_canister = graph_principal(2);
    let vector_canister = graph_principal(7);
    let key = GraphShardKey::new(graph_id, shard_id);

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id,
            graph_canister,
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id,
            index_canister,
        },
    ))
    .expect("attach index");
    graph_type_catalog_vocabulary::register_vector_def(graph_id, 1, vector_canister);
    futures::executor::block_on(store.admin_attach_vector_index_shard(
        admin,
        AdminAttachVectorIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id,
            vector_canister,
        },
    ))
    .expect("attach initial Vector ownership");
    let initial_epoch = ROUTER_SHARDS
        .with_borrow(|shards| shards.get(&key))
        .expect("initial attached row")
        .vector_attach_epoch;

    let old_unregister_epoch = Rc::new(Cell::new(None));
    let observed_old_epoch = Rc::clone(&old_unregister_epoch);
    crate::index_sync::set_test_detach_shard_hook(async move {
        observed_old_epoch.set(Some(
            ROUTER_SHARDS
                .with_borrow(|shards| shards.get(&key))
                .expect("old unregistering row")
                .vector_attach_epoch,
        ));
        let concurrent = RouterStore::new();
        concurrent
            .admin_register_shard(
                admin,
                AdminRegisterShardArgs {
                    shard_id,
                    graph_canister,
                    logical_graph_name: "tenant.main".into(),
                },
            )
            .await
            .expect("re-register while old unregister awaits Graph detach");
        concurrent
            .admin_attach_vector_index_shard(
                admin,
                AdminAttachVectorIndexShardArgs {
                    logical_graph_name: "tenant.main".into(),
                    shard_id,
                    vector_canister,
                },
            )
            .await
            .expect("finalize newer same-target Vector ownership");
    });
    let vector_detach_called = Rc::new(Cell::new(false));
    let observed = Rc::clone(&vector_detach_called);
    crate::vector_sync::set_test_detach_shard_hook(async move { observed.set(true) });

    let error =
        futures::executor::block_on(store.admin_unregister_shard(admin, "tenant.main", shard_id))
            .expect_err("old unregister continuation must conflict with newer ownership");
    assert_eq!(
        error,
        RouterError::Conflict(format!(
            "stale shard unregister claim for shard {shard_id:?}: target {:?} epoch {} no longer owns the unregistering row",
            Some(vector_canister),
            old_unregister_epoch
                .get()
                .expect("old unregister epoch observed during detach await")
        ))
    );
    assert!(
        !vector_detach_called.get(),
        "old unregister must not issue Vector detach for the newer ownership"
    );
    let current = ROUTER_SHARDS
        .with_borrow(|shards| shards.get(&key))
        .expect("newer attached row must survive");
    assert!(current.index_attached);
    assert_eq!(current.vector_canister, Some(vector_canister));
    assert!(current.vector_index_attached);
    assert!(current.vector_attach_epoch > initial_epoch);
    assert_registry_invariants();
}

#[test]
fn delayed_unregister_final_commit_cannot_remove_new_same_target_ownership_after_vector_detach() {
    use crate::facade::stable::{ROUTER_SHARDS, graph_catalog, vector_activation};
    use gleaph_graph_kernel::federation::GraphShardKey;
    use std::cell::Cell;
    use std::rc::Rc;

    let _guard = crate::facade::stable::vector_ingest_outbox::test_lock();
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let graph_id = tenant_main_graph_id();
    let shard_id = ShardId::new(0);
    let graph_canister = graph_principal(1);
    let index_canister = graph_principal(2);
    let vector_canister = graph_principal(7);
    let key = GraphShardKey::new(graph_id, shard_id);

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id,
            graph_canister,
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id,
            index_canister,
        },
    ))
    .expect("attach index");
    graph_type_catalog_vocabulary::register_vector_def(graph_id, 1, vector_canister);
    futures::executor::block_on(store.admin_attach_vector_index_shard(
        admin,
        AdminAttachVectorIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id,
            vector_canister,
        },
    ))
    .expect("attach initial Vector ownership");
    vector_activation::set_vector_dispatch_globally_enabled(true);

    let old_unregister_epoch = Rc::new(Cell::new(None));
    let observed_epoch = Rc::clone(&old_unregister_epoch);
    crate::vector_sync::set_test_detach_shard_hook(async move {
        observed_epoch.set(Some(
            ROUTER_SHARDS
                .with_borrow(|shards| shards.get(&key))
                .expect("old unregistering row after Vector detach response")
                .vector_attach_epoch,
        ));

        // The old remote detach has completed. Before its Router continuation can remove the row,
        // re-register the retained row and finish a new explicit attach to the same target.
        let concurrent = RouterStore::new();
        concurrent
            .admin_register_shard(
                admin,
                AdminRegisterShardArgs {
                    shard_id,
                    graph_canister,
                    logical_graph_name: "tenant.main".into(),
                },
            )
            .await
            .expect("re-register after the old Vector detach response");
        concurrent
            .admin_attach_vector_index_shard(
                admin,
                AdminAttachVectorIndexShardArgs {
                    logical_graph_name: "tenant.main".into(),
                    shard_id,
                    vector_canister,
                },
            )
            .await
            .expect("finalize newer same-target Vector ownership");
    });

    let error =
        futures::executor::block_on(store.admin_unregister_shard(admin, "tenant.main", shard_id))
            .expect_err("old final commit must exact-conflict with newer ownership");
    assert_eq!(
        error,
        RouterError::Conflict(format!(
            "stale shard unregister claim for shard {shard_id:?}: target {:?} epoch {} no longer owns the unregistering row",
            Some(vector_canister),
            old_unregister_epoch
                .get()
                .expect("old unregister epoch observed after Vector detach")
        ))
    );
    assert_eq!(
        crate::vector_sync::test_detach_shard_call_count(),
        1,
        "the old unregister must complete exactly one Vector detach call"
    );

    let current = ROUTER_SHARDS
        .with_borrow(|shards| shards.get(&key))
        .expect("newer attached row must survive the old final commit");
    assert!(current.index_attached);
    assert_eq!(current.vector_canister, Some(vector_canister));
    assert!(current.vector_index_attached);
    assert!(store.graph_vector_dispatch_ready(graph_id));
    assert_eq!(
        graph_catalog::scan_attached_vector_lane(None)
            .expect("scan catalog after final-commit conflict")
            .lane,
        Some(graph_catalog::AttachedVectorLane {
            vector_target: vector_canister,
            shard_id,
        })
    );

    vector_activation::set_vector_dispatch_globally_enabled(false);
    assert_registry_invariants();
}

#[test]
fn second_graph_same_vector_target_and_shard_cannot_duplicate_lane_ownership() {
    use crate::facade::stable::ROUTER_SHARDS;
    use gleaph_graph_kernel::federation::GraphShardKey;

    let _guard = crate::facade::stable::vector_ingest_outbox::test_lock();
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    register_test_graph(&store, admin, "other.graph");
    let first_graph_id = lookup_graph_id("tenant.main").expect("first graph id");
    let second_graph_id = lookup_graph_id("other.graph").expect("second graph id");
    let shard_id = ShardId::new(0);
    let vector_canister = graph_principal(7);

    for (logical_graph_name, graph_canister, index_canister) in [
        ("tenant.main", graph_principal(1), graph_principal(2)),
        ("other.graph", graph_principal(3), graph_principal(4)),
    ] {
        futures::executor::block_on(store.admin_register_shard(
            admin,
            AdminRegisterShardArgs {
                shard_id,
                graph_canister,
                logical_graph_name: logical_graph_name.into(),
            },
        ))
        .expect("register graph-local shard zero");
        futures::executor::block_on(store.admin_attach_index_shard(
            admin,
            crate::types::AdminAttachIndexShardArgs {
                logical_graph_name: logical_graph_name.into(),
                shard_id,
                index_canister,
            },
        ))
        .expect("attach index");
    }
    graph_type_catalog_vocabulary::register_vector_def(first_graph_id, 1, vector_canister);
    graph_type_catalog_vocabulary::register_vector_def(second_graph_id, 2, vector_canister);

    futures::executor::block_on(store.admin_attach_vector_index_shard(
        admin,
        AdminAttachVectorIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id,
            vector_canister,
        },
    ))
    .expect("first graph owns exact lane");
    let error = futures::executor::block_on(store.admin_attach_vector_index_shard(
        admin,
        AdminAttachVectorIndexShardArgs {
            logical_graph_name: "other.graph".into(),
            shard_id,
            vector_canister,
        },
    ))
    .expect_err("second graph cannot duplicate exact lane ownership");
    assert!(
        matches!(error, RouterError::Conflict(ref message) if message.contains("already owns an attached shard")),
        "expected exact vector-lane Conflict, got {error:?}"
    );

    let first = ROUTER_SHARDS
        .with_borrow(|shards| shards.get(&GraphShardKey::new(first_graph_id, shard_id)))
        .expect("first shard row");
    let second = ROUTER_SHARDS
        .with_borrow(|shards| shards.get(&GraphShardKey::new(second_graph_id, shard_id)))
        .expect("second shard row");
    assert!(first.index_attached && first.vector_index_attached);
    assert_eq!(first.vector_canister, Some(vector_canister));
    assert!(second.index_attached && !second.vector_index_attached);
    assert_eq!(second.vector_canister, None);
    assert_eq!(
        ROUTER_SHARDS.with_borrow(|shards| {
            shards
                .iter()
                .filter(|lazy| {
                    let entry = lazy.value();
                    entry.index_attached
                        && entry.vector_index_attached
                        && entry.vector_canister == Some(vector_canister)
                        && entry.shard_id == shard_id
                })
                .count()
        }),
        1,
        "the stable catalog must retain one exact lane owner"
    );
    assert_registry_invariants();
}

#[test]
fn admin_register_graph_with_random_key_rejects_duplicate_home_after_first() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);

    store
        .admin_register_graph(
            admin,
            GraphRegistryEntry {
                graph_id: GraphId::from_raw(0),
                canister_id: Principal::management_canister(),
                owner: admin,
                admins: BTreeSet::new(),
                status: GraphStatus::Active,
                version: 1,
                updated_at_ns: 0,
                provisioning_state: ProvisioningState::None,
                is_home: true,
            },
            "home.graph",
        )
        .expect("register home");

    let err = futures::executor::block_on(store.admin_register_graph_with_random_key(
        admin,
        GraphRegistryEntry {
            graph_id: GraphId::from_raw(0),
            canister_id: Principal::management_canister(),
            owner: admin,
            admins: BTreeSet::new(),
            status: GraphStatus::Active,
            version: 1,
            updated_at_ns: 0,
            provisioning_state: ProvisioningState::None,
            is_home: true,
        },
        "other.home",
    ))
    .expect_err("second home graph");

    assert!(matches!(err, RouterError::Conflict(_)));
}

#[test]
fn admin_register_shard_rejects_duplicate_graph_local_ordinal() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard 0");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            index_canister: graph_principal(2),
        },
    ))
    .expect("attach index");

    let err = futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(3),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect_err("second shard 0 must fail");

    assert!(matches!(err, RouterError::Conflict(_)));
    assert_registry_invariants();
}

#[test]
fn list_shards_for_graph_fails_on_duplicate_shard_index() {
    use crate::facade::stable::ROUTER_SHARDS_BY_GRAPH_ID;

    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            index_canister: graph_principal(2),
        },
    ))
    .expect("attach index");

    let graph_id = tenant_main_graph_id();
    ROUTER_SHARDS_BY_GRAPH_ID.with_borrow_mut(|index| {
        let mut list = index.get(&graph_id).unwrap_or_default();
        list.shard_ids.push(ShardId::new(0));
        index.insert(graph_id, list);
    });

    let err = store
        .list_shards_for_graph("tenant.main")
        .expect_err("duplicate index entry must fail");
    assert!(matches!(err, RouterError::Internal(_)));
}

#[test]
fn check_registry_invariants_rejects_orphan_catalog_entry() {
    use super::registry_invariants::check_registry_invariants;
    use crate::facade::stable::graph_catalog::insert_graph_name;

    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    insert_graph_name("orphan.graph", GraphId::from_raw(99)).expect("catalog insert");

    let err = check_registry_invariants().expect_err("orphan catalog");
    assert!(err.contains("ROUTER_GRAPH_CATALOG"));
    assert!(err.contains("ROUTER_GRAPHS"));
}

#[test]
fn resolve_graph_checks_permissions() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    let owner = graph_principal(10);
    let other = graph_principal(11);

    store
        .admin_register_graph(
            admin,
            GraphRegistryEntry {
                graph_id: GraphId::from_raw(0),
                canister_id: owner,
                owner,
                admins: BTreeSet::new(),
                status: GraphStatus::Active,
                version: 1,
                updated_at_ns: 0,
                provisioning_state: ProvisioningState::None,
                is_home: false,
            },
            "g",
        )
        .expect("register");

    assert!(store.resolve_graph("g", owner).is_ok());
    // Existence non-disclosure: a non-tenant gets NotFound, not Forbidden, so it cannot
    // distinguish "exists but forbidden" from "does not exist".
    assert_eq!(
        store.resolve_graph("g", other),
        Err(RouterError::NotFound("g".into()))
    );
    // ADR 0080: the former global-admin superuser arm is deleted. A full-caps holder
    // without an elevation receives identical treatment to a stranger.
    assert_eq!(
        store.resolve_graph("g", admin),
        Err(RouterError::NotFound("g".into()))
    );
}

#[test]
fn resolve_graph_id_authorized_enforces_tenancy() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    let owner = graph_principal(10);
    let member = graph_principal(12);
    let other = graph_principal(11);

    let mut admins = BTreeSet::new();
    admins.insert(member);
    store
        .admin_register_graph(
            admin,
            GraphRegistryEntry {
                graph_id: GraphId::from_raw(0),
                canister_id: owner,
                owner,
                admins,
                status: GraphStatus::Active,
                version: 1,
                updated_at_ns: 0,
                provisioning_state: ProvisioningState::None,
                is_home: false,
            },
            "g",
        )
        .expect("register");

    let gid = lookup_graph_id("g").expect("g");
    assert_eq!(store.resolve_graph_id_authorized("g", owner), Ok(gid));
    assert_eq!(store.resolve_graph_id_authorized("g", member), Ok(gid));
    // ADR 0080: no superuser bypass — a full-caps non-tenant is denied like any stranger.
    assert_eq!(
        store.resolve_graph_id_authorized("g", admin),
        Err(RouterError::NotFound("g".into()))
    );
    // Non-tenant cannot even confirm existence.
    assert_eq!(
        store.resolve_graph_id_authorized("g", other),
        Err(RouterError::NotFound("g".into()))
    );
    // Unknown graph is indistinguishable from a forbidden one.
    assert_eq!(
        store.resolve_graph_id_authorized("missing", other),
        Err(RouterError::NotFound("missing".into()))
    );
}

#[test]
fn resolve_graph_id_authorized_allows_registered_shard_canister() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    register_test_graph(&store, admin, "other.graph");

    let shard_canister = graph_principal(1);
    let index = graph_principal(2);
    futures::executor::block_on(store.admin_register_shard(
        admin,
        AdminRegisterShardArgs {
            shard_id: ShardId::new(0),
            graph_canister: shard_canister,
            logical_graph_name: "tenant.main".into(),
        },
    ))
    .expect("register shard");
    futures::executor::block_on(store.admin_attach_index_shard(
        admin,
        crate::types::AdminAttachIndexShardArgs {
            logical_graph_name: "tenant.main".into(),
            shard_id: ShardId::new(0),
            index_canister: index,
        },
    ))
    .expect("attach index");

    let tenant = lookup_graph_id("tenant.main").expect("tenant.main");
    // A graph's own registered shard canister may resolve its routing metadata
    // (keeps federation/index-routing inter-canister calls working).
    assert_eq!(
        store.resolve_graph_id_authorized("tenant.main", shard_canister),
        Ok(tenant)
    );
    // ...but not a different graph it is not a shard of.
    assert_eq!(
        store.resolve_graph_id_authorized("other.graph", shard_canister),
        Err(RouterError::NotFound("other.graph".into()))
    );
    // An unrelated principal is rejected entirely.
    assert_eq!(
        store.resolve_graph_id_authorized("tenant.main", graph_principal(99)),
        Err(RouterError::NotFound("tenant.main".into()))
    );
}

/// ADR 0080 gate matrix at the metadata ACL: caps alone deny, a graph-scoped
/// `ReadMetadata` elevation admits, and a cross-graph `ControlPlane` elevation covers
/// multiple graphs — while the own-shard arm (tested above) stays untouched.
#[test]
fn metadata_elevation_replaces_the_deleted_admin_arm() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let registrar = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[registrar]);
    // The graph belongs to a foreign tenant so the caps-holding registrar is a plain
    // non-tenant there.
    let owner = graph_principal(80);
    store
        .admin_register_graph(
            registrar,
            GraphRegistryEntry {
                graph_id: GraphId::from_raw(0),
                canister_id: Principal::management_canister(),
                owner,
                admins: BTreeSet::new(),
                status: GraphStatus::Active,
                version: 1,
                updated_at_ns: 0,
                provisioning_state: ProvisioningState::None,
                is_home: false,
            },
            "tenant.main",
        )
        .expect("register graph");
    let gid = tenant_main_graph_id();

    // Former implicit holder: full caps without an elevation are treated exactly like a
    // stranger's (ADR 0028 non-disclosure preserved).
    assert_eq!(
        store.resolve_graph_id_authorized("tenant.main", registrar),
        Err(RouterError::NotFound("tenant.main".into()))
    );

    // Graph-scoped elevation admits.
    crate::facade::auth::add_elevation_grant(
        registrar,
        gleaph_auth::MetadataScope::Graph(gid.raw()),
        u64::MAX,
        owner,
        "incident-1".to_owned(),
        false,
    )
    .expect("issue elevation");
    assert_eq!(
        store.resolve_graph_id_authorized("tenant.main", registrar),
        Ok(gid)
    );
}

#[test]
fn control_plane_elevation_covers_multiple_graphs_at_the_metadata_acl() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let operator = graph_principal(70);
    crate::facade::auth::grant_admins(&[operator]);
    register_test_graph(&store, operator, "tenant.main");
    register_test_graph(&store, operator, "other.graph");
    let first = lookup_graph_id("tenant.main").expect("first");
    let second = lookup_graph_id("other.graph").expect("second");

    // The operator owns these fixture graphs; strip that authority by asking for a
    // third principal instead. A ControlPlane row must cover both graphs.
    let elevated = graph_principal(71);
    assert_eq!(
        store.resolve_graph_id_authorized("tenant.main", elevated),
        Err(RouterError::NotFound("tenant.main".into()))
    );
    crate::facade::auth::add_elevation_grant(
        elevated,
        gleaph_auth::MetadataScope::ControlPlane,
        u64::MAX,
        operator,
        "fleet sweep".to_owned(),
        false,
    )
    .expect("issue control-plane elevation");
    assert_eq!(
        store.resolve_graph_id_authorized("tenant.main", elevated),
        Ok(first)
    );
    assert_eq!(
        store.resolve_graph_id_authorized("other.graph", elevated),
        Ok(second)
    );
}

#[test]
fn register_graph_rejects_anonymous_owner_and_admin() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);

    let anon_owner = GraphRegistryEntry {
        graph_id: GraphId::from_raw(0),
        canister_id: Principal::management_canister(),
        owner: Principal::anonymous(),
        admins: BTreeSet::new(),
        status: GraphStatus::Active,
        version: 1,
        updated_at_ns: 0,
        provisioning_state: ProvisioningState::None,
        is_home: false,
    };
    assert!(matches!(
        store.admin_register_graph(admin, anon_owner, "g"),
        Err(RouterError::InvalidArgument(_))
    ));
    // Rejected before any state mutation: the name was never interned.
    assert!(lookup_graph_id("g").is_none());

    let owner = graph_principal(10);
    let mut admins = BTreeSet::new();
    admins.insert(Principal::anonymous());
    let anon_admin = GraphRegistryEntry {
        graph_id: GraphId::from_raw(0),
        canister_id: owner,
        owner,
        admins,
        status: GraphStatus::Active,
        version: 1,
        updated_at_ns: 0,
        provisioning_state: ProvisioningState::None,
        is_home: false,
    };
    assert!(matches!(
        store.admin_register_graph(admin, anon_admin, "g2"),
        Err(RouterError::InvalidArgument(_))
    ));
}

#[test]
fn vertex_and_edge_labels_with_same_name_get_distinct_ids() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);

    register_test_graph(&store, admin, "tenant.main");

    let v = store
        .admin_intern_vertex_label(admin, "tenant.main", "Person")
        .expect("vertex label");
    let e = store
        .admin_intern_edge_label(admin, "tenant.main", "Person")
        .expect("edge label");
    // Same numeric id is fine — namespaces are separate.
    assert_eq!(v.raw(), 1);
    assert_eq!(e.raw(), 1);
    assert_eq!(
        store
            .lookup_vertex_label_id(tenant_main_graph_id(), "Person")
            .unwrap(),
        v
    );
    assert_eq!(
        store
            .lookup_edge_label_id(tenant_main_graph_id(), "Person")
            .unwrap(),
        e
    );
    assert!(
        store
            .lookup_edge_label_id(tenant_main_graph_id(), "KNOWS")
            .is_err()
    );
    let v2 = store
        .admin_intern_vertex_label(admin, "tenant.main", "KNOWS")
        .expect("vertex only");
    assert_eq!(v2.raw(), 2);
}

#[test]
fn lookup_vertex_label_id_fails_closed_on_unknown_label() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    store
        .admin_intern_vertex_label(admin, "tenant.main", "Person")
        .expect("intern label");
    // Known label resolves; an unknown label fails closed.
    assert!(
        store
            .lookup_vertex_label_id(tenant_main_graph_id(), "Person")
            .is_ok()
    );
    assert!(matches!(
        store.lookup_vertex_label_id(tenant_main_graph_id(), "Unknown"),
        Err(RouterError::NotFound(_))
    ));
}

#[test]
fn ordered_catalog_resolution_is_read_only_and_deduplicates_names() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    let edge_id = store
        .admin_intern_edge_label(admin, "tenant.main", "KNOWS")
        .expect("edge label");
    let property_id = catalog_test_support::intern_property(&store, admin, "tenant.main", "weight");

    let (labels, properties) = store
        .resolve_ordered_edge_catalogs(
            tenant_main_graph_id(),
            vec![Some("KNOWS".into()), Some("KNOWS".into()), None],
            vec!["weight".into(), "weight".into()],
        )
        .expect("resolve ordered catalogs");
    assert_eq!(labels.edge.len(), 1);
    assert_eq!(labels.edge[0].id, edge_id);
    assert_eq!(properties.properties.len(), 1);
    assert_eq!(properties.properties[0].id, property_id);
    assert!(
        store
            .lookup_edge_label_id(tenant_main_graph_id(), "MISSING")
            .is_err()
    );
}

#[test]
fn read_plan_requires_existing_label() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    let plan = PhysicalPlan::from_ops(vec![PlanOp::NodeScan {
        variable: "n".into(),
        label: Some(NodeLabelRef::from("Missing")),
        property_projection: None,
    }]);

    assert_eq!(
        store.resolve_plan_labels(tenant_main_graph_id(), &[plan]),
        Err(RouterError::NotFound("Missing".into()))
    );
}

#[test]
fn dml_plan_creates_only_requested_label_namespaces() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    let node_only = PhysicalPlan::from_ops(vec![PlanOp::InsertVertex {
        variable: Some("n".into()),
        labels: vec![NodeLabelRef::from("Person")],
        properties: vec![],
    }]);

    let resolved = store
        .resolve_plan_labels(tenant_main_graph_id(), &[node_only])
        .expect("resolve node DML labels");
    assert_eq!(resolved.vertex.len(), 1);
    assert_eq!(resolved.vertex[0].name, "Person");
    assert_eq!(resolved.vertex[0].id.raw(), 1);
    assert!(resolved.edge.is_empty());
    assert_eq!(
        store
            .lookup_vertex_label_id(tenant_main_graph_id(), "Person")
            .unwrap()
            .raw(),
        1
    );
    assert!(
        store
            .lookup_edge_label_id(tenant_main_graph_id(), "Person")
            .is_err()
    );

    let edge_only = PhysicalPlan::from_ops(vec![PlanOp::InsertEdge {
        variable: Some("e".into()),
        src: "a".into(),
        dst: "b".into(),
        direction: EdgeDirection::PointingRight,
        labels: vec!["Person".into()],
        properties: vec![],
    }]);

    let resolved = store
        .resolve_plan_labels(tenant_main_graph_id(), &[edge_only])
        .expect("resolve edge DML labels");
    assert_eq!(resolved.edge.len(), 1);
    assert_eq!(resolved.edge[0].name, "Person");
    assert_eq!(resolved.edge[0].id.raw(), 1);
    assert_eq!(
        store
            .lookup_vertex_label_id(tenant_main_graph_id(), "Person")
            .unwrap()
            .raw(),
        1
    );
    assert_eq!(
        store
            .lookup_edge_label_id(tenant_main_graph_id(), "Person")
            .unwrap()
            .raw(),
        1
    );
}

#[test]
fn resolve_plan_attaches_edge_inline_property_profile() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);

    register_test_graph(&store, admin, "tenant.main");

    let profile = InlineScalarType::U16.edge_inline_property_profile();
    store
        .commit_set_edge_label_inline_scalar_schema(
            tenant_main_graph_id(),
            "KNOWS",
            "weight",
            InlineScalarType::U16,
        )
        .expect("inline scalar schema");

    let edge_only = PhysicalPlan::from_ops(vec![PlanOp::InsertEdge {
        variable: Some("e".into()),
        src: "a".into(),
        dst: "b".into(),
        direction: EdgeDirection::PointingRight,
        labels: vec!["KNOWS".into()],
        properties: vec![],
    }]);

    let resolved = store
        .resolve_plan_labels(tenant_main_graph_id(), &[edge_only])
        .expect("resolve edge DML labels");
    assert_eq!(resolved.edge.len(), 1);
    assert_eq!(resolved.edge[0].name, "KNOWS");
    assert_eq!(resolved.edge[0].inline_property_profile, profile);
}

#[test]
fn label_stats_delta_updates_namespace_separated_stats() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);

    register_test_graph(&store, admin, "tenant.main");

    let vertex_label = store
        .admin_intern_vertex_label(admin, "tenant.main", "Person")
        .expect("vertex label");
    let edge_label = store
        .admin_intern_edge_label(admin, "tenant.main", "Person")
        .expect("edge label");

    store.apply_label_stats_delta_payload(
        tenant_main_graph_id(),
        ShardId::new(0),
        &LabelStatsDelta {
            vertex: vec![(vertex_label, 2)],
            edge: vec![(edge_label, 3)],
        },
    );

    assert_eq!(
        store.vertex_label_stats(tenant_main_graph_id(), vertex_label),
        LabelStats {
            live_count: 2,
            total_adds: 2,
            total_removes: 0
        }
    );
    assert_eq!(
        store.edge_label_stats(tenant_main_graph_id(), edge_label),
        LabelStats {
            live_count: 3,
            total_adds: 3,
            total_removes: 0
        }
    );
    assert_eq!(
        store.vertex_label_shard_live_count(tenant_main_graph_id(), ShardId::new(0), vertex_label),
        2
    );
    assert_eq!(
        store.edge_label_shard_live_count(tenant_main_graph_id(), ShardId::new(0), edge_label),
        3
    );

    store.apply_label_stats_delta_payload(
        tenant_main_graph_id(),
        ShardId::new(0),
        &LabelStatsDelta {
            vertex: vec![(vertex_label, -1)],
            edge: vec![(edge_label, -2)],
        },
    );

    assert_eq!(
        store.vertex_label_stats(tenant_main_graph_id(), vertex_label),
        LabelStats {
            live_count: 1,
            total_adds: 2,
            total_removes: 1
        }
    );
    assert_eq!(
        store.edge_label_stats(tenant_main_graph_id(), edge_label),
        LabelStats {
            live_count: 1,
            total_adds: 3,
            total_removes: 2
        }
    );
    assert_eq!(
        store.vertex_label_shard_live_count(tenant_main_graph_id(), ShardId::new(0), vertex_label),
        1
    );
    assert_eq!(
        store.edge_label_shard_live_count(tenant_main_graph_id(), ShardId::new(0), edge_label),
        1
    );
}

#[test]
fn label_stats_delta_tracks_per_shard_live_counts() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let label = store
        .admin_intern_vertex_label(admin, "tenant.main", "Person")
        .expect("vertex label");

    store.apply_label_stats_delta_payload(
        tenant_main_graph_id(),
        ShardId::new(0),
        &LabelStatsDelta {
            vertex: vec![(label, 2)],
            edge: vec![],
        },
    );
    store.apply_label_stats_delta_payload(
        tenant_main_graph_id(),
        ShardId::new(1),
        &LabelStatsDelta {
            vertex: vec![(label, 1)],
            edge: vec![],
        },
    );
    store.apply_label_stats_delta_payload(
        tenant_main_graph_id(),
        ShardId::new(0),
        &LabelStatsDelta {
            vertex: vec![(label, -1)],
            edge: vec![],
        },
    );

    assert_eq!(
        store.vertex_label_stats(tenant_main_graph_id(), label),
        LabelStats {
            live_count: 2,
            total_adds: 3,
            total_removes: 1
        }
    );
    assert_eq!(
        store.vertex_label_shard_live_count(tenant_main_graph_id(), ShardId::new(0), label),
        1
    );
    assert_eq!(
        store.vertex_label_shard_live_count(tenant_main_graph_id(), ShardId::new(1), label),
        1
    );
}

#[test]
fn label_stats_projection_applies_delta_once_per_seq() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let label = store
        .admin_intern_vertex_label(admin, "tenant.main", "Person")
        .expect("vertex label");
    let shard_id = ShardId::new(0);
    let graph = graph_principal(1);
    let deltas = vec![LabelStatsDeltaEventWire {
        mutation_id: 1.into(),
        shard_event_seq: 1.into(),
        label_stats_delta: LabelStatsDelta {
            vertex: vec![(label, 2)],
            edge: vec![],
        },
    }];

    futures::executor::block_on(store.advance_label_stats_projection(
        tenant_main_graph_id(),
        graph,
        shard_id,
        10,
        |_graph, from_seq, _limit| {
            assert_eq!(from_seq, 1);
            async { Ok(deltas.clone()) }
        },
        |_graph, through_seq| {
            assert_eq!(through_seq, 1);
            async { Ok(()) }
        },
    ))
    .expect("first advance");

    assert_eq!(
        store.vertex_label_stats(tenant_main_graph_id(), label),
        LabelStats {
            live_count: 2,
            total_adds: 2,
            total_removes: 0
        }
    );

    futures::executor::block_on(store.advance_label_stats_projection(
        tenant_main_graph_id(),
        graph,
        shard_id,
        10,
        |_graph, from_seq, _limit| {
            assert_eq!(from_seq, 2);
            async { Ok(Vec::new()) }
        },
        |_graph, _through_seq| async { Ok(()) },
    ))
    .expect("second advance");

    assert_eq!(
        store.vertex_label_stats(tenant_main_graph_id(), label),
        LabelStats {
            live_count: 2,
            total_adds: 2,
            total_removes: 0
        }
    );

    futures::executor::block_on(store.advance_label_stats_projection(
        tenant_main_graph_id(),
        graph,
        ShardId::new(1),
        10,
        |_graph, from_seq, _limit| {
            assert_eq!(from_seq, 1);
            async { Ok(deltas) }
        },
        |_graph, through_seq| {
            assert_eq!(through_seq, 1);
            async { Ok(()) }
        },
    ))
    .expect("other shard advance");

    assert_eq!(
        store.vertex_label_stats(tenant_main_graph_id(), label),
        LabelStats {
            live_count: 4,
            total_adds: 4,
            total_removes: 0
        }
    );
}

#[test]
fn mutation_id_is_monotonic_and_rejects_exhaustion() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());

    assert_eq!(store.allocate_mutation_id().expect("first"), 1);
    assert_eq!(store.allocate_mutation_id().expect("second"), 2);

    ROUTER_MUTATION_COUNTER.with_borrow_mut(|counter| {
        counter.set(u64::MAX);
    });
    assert_eq!(
        store.allocate_mutation_id(),
        Err(RouterError::IdExhausted("mutation_id".into()))
    );
}

#[test]
fn client_mutation_key_reuses_router_mutation_id() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let caller = graph_principal(42);
    let request = crate::facade::stable::label_stats::test_fingerprint(b"request-a");
    // Open both callers' sessions first: a session id takes a value of the mutation id counter.
    let key = test_mutation_key(caller, tenant_main_graph_id(), "client-key-1");
    let key_2 = test_mutation_key(caller, tenant_main_graph_id(), "client-key-2");
    let other_caller_key =
        test_mutation_key(graph_principal(43), tenant_main_graph_id(), "client-key-1");
    assert_ne!(key, other_caller_key);

    let first = store
        .reserve_mutation_id_for_client_key(key, request)
        .expect("first mutation id")
        .mutation_id;
    store
        .record_router_mutation_shards(
            &key,
            first,
            ResolvedLabelTable::default(),
            ResolvedPropertyTable::default(),
            vec![RouterMutationShardV1::new(
                ShardId::new(0),
                graph_principal(1),
                None,
            )],
        )
        .expect("record empty envelope");
    assert_eq!(
        store
            .reserve_mutation_id_for_client_key(key, request)
            .expect("retry mutation id")
            .mutation_id,
        first
    );
    assert_eq!(
        store
            .reserve_mutation_id_for_client_key(key_2, request)
            .expect("second mutation id")
            .mutation_id,
        first.raw() + 1
    );
    assert_eq!(
        store
            .reserve_mutation_id_for_client_key(other_caller_key, request)
            .expect("different caller mutation id")
            .mutation_id,
        first.raw() + 2
    );
}

#[test]
fn client_mutation_key_rejects_different_request() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let caller = graph_principal(42);
    let key = test_mutation_key(caller, tenant_main_graph_id(), "client-key-1");

    store
        .reserve_mutation_id_for_client_key(
            key,
            crate::facade::stable::label_stats::test_fingerprint(b"a"),
        )
        .expect("first mutation id");
    assert_eq!(
        store.reserve_mutation_id_for_client_key(
            key,
            crate::facade::stable::label_stats::test_fingerprint(b"b")
        ),
        Err(RouterError::Conflict(
            "mutation request was already used for a different request".into()
        ))
    );
}

/// A terminal record past its session's lease is released: the sweep drops it, and a retry
/// under its session is refused at admission rather than run again.
#[test]
fn client_mutation_key_released_past_session_lease_is_refused() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let caller = graph_principal(42);
    let graph_id = tenant_main_graph_id();
    let request = test_mutation_request(caller, graph_id, "client-key-1");
    let key = ClientMutationKey::request(graph_id, request.session, request.seq);
    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| {
        let mut record = RouterMutationRecord::new(
            1.into(),
            0,
            crate::facade::stable::label_stats::test_fingerprint(b"a"),
        );
        record.as_v1_mut().routing_in_progress = false;
        record.as_v1_mut().completed_row_count = Some(0);
        record.mark_terminal_at_ns(0);
        m.insert(key, record);
    });
    let past_lease = MUTATION_SESSION_LEASE_NS + 1;

    assert!(matches!(
        store.admit_mutation_request_at(caller, graph_id, request, past_lease),
        Err(RouterError::Conflict(_))
    ));
    assert!(sessions::mutation_record_released(&key, past_lease));
    idempotency::reset_mutation_gc_cursor_for_test();
    store.gc_expired_client_mutation_keys(past_lease);
    assert!(store.router_mutation_record(&key).is_none());
}

fn insert_mutation_record(
    caller: Principal,
    client_key: &str,
    created_at_ns: u64,
    routing_in_progress: bool,
) -> ClientMutationKey {
    let key = test_mutation_key(caller, tenant_main_graph_id(), client_key);
    let mut record = RouterMutationRecord::new(
        1.into(),
        created_at_ns,
        crate::facade::stable::label_stats::test_fingerprint(b"fp"),
    );
    record.as_v1_mut().routing_in_progress = routing_in_progress;
    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| {
        m.insert(key, record);
    });
    key
}

/// A terminal record whose Graph evidence has already been retired.
///
/// The retirement is what makes the record evictable at all (ADR 0137): a terminal scalar record that still owes
/// one is pinned, which the dedicated pin test covers. Existing GC tests model the discharged state, so the fixture marks
/// it - otherwise every one of them would be testing the pin instead of the sweep.
fn insert_completed_mutation_record(
    caller: Principal,
    client_key: &str,
    terminal_at_ns: u64,
) -> ClientMutationKey {
    let key = test_mutation_key(caller, tenant_main_graph_id(), client_key);
    let mut record = RouterMutationRecord::new(
        1.into(),
        terminal_at_ns,
        crate::facade::stable::label_stats::test_fingerprint(b"fp"),
    );
    record.as_v1_mut().routing_in_progress = false;
    record.as_v1_mut().completed_row_count = Some(0);
    record.mark_scalar_retirement_acked();
    record.mark_terminal_at_ns(terminal_at_ns);
    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| {
        m.insert(key, record);
    });
    key
}

/// Admits `caller`'s next request in `key`'s session acknowledging every outcome through `key`,
/// which releases `key`'s record to the journal sweep.
fn acknowledge_through(store: &RouterStore, caller: Principal, key: ClientMutationKey, now: u64) {
    let next = test_mutation_request(caller, key.graph_id, &format!("ack-after-{}", key.seq));
    assert_eq!(next.session, key.session, "one session per caller");
    store
        .admit_mutation_request_at(
            caller,
            key.graph_id,
            gleaph_graph_kernel::federation::MutationRequest {
                ack_below: key.seq + 1,
                ..next
            },
            now,
        )
        .expect("admit the acknowledging request");
    assert!(sessions::mutation_record_released(&key, now));
}

fn mutation_journal_len() -> u64 {
    ROUTER_MUTATION_BY_CLIENT_KEY
        .with_borrow(super::super::stable::mutation_journal::MutationJournal::len)
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "ratchet: replace these flags with an enum parameter"
)]
fn shard_with(shard_id: u32, completed: bool, projection_advanced: bool) -> RouterMutationShardV1 {
    let mut shard = RouterMutationShardV1::new(ShardId::new(shard_id), graph_principal(9), None);
    shard.set_completed(completed);
    shard.set_projection_advanced(projection_advanced);
    shard
}

fn insert_mutation_record_with_shards(
    caller: Principal,
    client_key: &str,
    created_at_ns: u64,
    shards: Vec<RouterMutationShardV1>,
) -> ClientMutationKey {
    let key = test_mutation_key(caller, tenant_main_graph_id(), client_key);
    let mut record = RouterMutationRecord::new(
        1.into(),
        created_at_ns,
        crate::facade::stable::label_stats::test_fingerprint(b"fp"),
    );
    record.as_v1_mut().routing_in_progress = false;
    record.as_v1_mut().payload = RouterMutationPayloadV1::Scalar {
        shards,
        retirement: None,
    };
    record.mark_terminal_at_ns(created_at_ns);
    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| {
        m.insert(key, record);
    });
    key
}

fn bulk_load_gc_fixture_row(
    graph_id: GraphId,
    target: &BulkLoadTargetV1,
    parent_mutation_id: u64,
    chunk_index: u32,
    progress: BulkLoadChunkProgressV1,
) -> (BulkLoadChunkReceiptKey, BulkLoadChunkReceiptRecordV1) {
    let graph_request = BulkLoadGraphRequestV1::Vertex(OrderedVertexBatchGraphRequestV1 {
        graph_id,
        target_shard_id: target.shard_id,
        target_graph_canister: target.graph_canister,
        resolved_labels: ResolvedLabelTable::default(),
        resolved_properties: ResolvedPropertyTable::default(),
        items: vec![OrderedVertexBatchGraphItemV1 {
            resolved_vertex_labels: Vec::new(),
            resolved_initial_properties: Vec::new(),
        }],
    });
    let graph_request_fingerprint = graph_request.fingerprint().expect("Graph fingerprint");
    let chunk = BulkLoadChunkV1::Vertices(vec![AtomicInsertVertexV1 {
        vertex_labels: Vec::new(),
        initial_properties: Vec::new(),
    }]);
    let chunk_fingerprint = BulkLoadChunkEnvelopeV1::from_chunk(&chunk)
        .fingerprint()
        .expect("chunk fingerprint");
    let (graph_request, graph_request_fingerprint, public_receipt, graph_receipt, completed_at_ns) =
        match progress {
            BulkLoadChunkProgressV1::CanonicalPending => (
                Some(graph_request),
                Some(graph_request_fingerprint),
                None,
                None,
                None,
            ),
            BulkLoadChunkProgressV1::CanonicalCommitted
            | BulkLoadChunkProgressV1::ProjectionPending
            | BulkLoadChunkProgressV1::RetirementPending
            | BulkLoadChunkProgressV1::Completed => {
                let graph_receipt =
                    BulkLoadGraphReceiptV1::Vertex(GraphOrderedVertexBatchReceiptV1 {
                        logical_vertex_count: 1,
                        emitted_delta_first_seq: None,
                        emitted_delta_last_seq: None,
                        hot_forward_vertices: gleaph_graph_kernel::federation::LocalVertexIds::new(
                        ),
                        allocated_vertex_ids: vec![
                            gleaph_graph_kernel::federation::LocalVertexId::new(chunk_index + 1),
                        ]
                        .into(),
                    });
                let public_receipt = crate::types::AtomicInsertReceiptV1 {
                    logical_operation_count: 1,
                    logical_vertex_count: 1,
                    logical_edge_count: 0,
                    allocated_vertex_ids: vec![vec![
                        0;
                        gleaph_graph_kernel::federation::ENCODED_VERTEX_ID_BYTES
                    ]],
                };
                let completed_at_ns =
                    (progress == BulkLoadChunkProgressV1::Completed).then_some(10);
                // Completed rows are compacted; non-terminal rows retain the Graph request.
                let request =
                    (progress != BulkLoadChunkProgressV1::Completed).then_some(graph_request);
                let fingerprint = (progress != BulkLoadChunkProgressV1::Completed)
                    .then_some(graph_request_fingerprint);
                (
                    request,
                    fingerprint,
                    Some(public_receipt),
                    Some(graph_receipt),
                    completed_at_ns,
                )
            }
        };
    let row = BulkLoadChunkReceiptRecordV1 {
        chunk_fingerprint,
        graph_request,
        graph_request_fingerprint,
        child_mutation_id: MutationId::new(parent_mutation_id) + u64::from(chunk_index) + 1,
        progress,
        public_receipt,
        graph_receipt,
        resolved_update_vertex_ids: None,
        completed_at_ns,
        updated_row_count: None,
    };
    row.validate().expect("valid bulk-load fixture row");
    (
        BulkLoadChunkReceiptKey::new(parent_mutation_id.into(), chunk_index),
        row,
    )
}

fn insert_bulk_load_gc_fixture(
    caller: Principal,
    client_key: &str,
    parent_mutation_id: u64,
    lifecycle: BulkLoadLifecycleV1,
    chunk_count: u32,
    terminal_at_ns: Option<u64>,
) -> ClientMutationKey {
    let graph_id = tenant_main_graph_id();
    let target = BulkLoadTargetV1 {
        shard_id: ShardId::new(0),
        graph_canister: graph_principal(200),
    };
    let mut coordinator = BulkLoadCoordinatorV1::new(target.clone());
    coordinator.logical_operation_count = u64::from(chunk_count);
    coordinator.logical_vertex_count = u64::from(chunk_count);
    coordinator.next_chunk_index = match &lifecycle {
        BulkLoadLifecycleV1::AppendPending { .. } => chunk_count.saturating_sub(1),
        BulkLoadLifecycleV1::Open
        | BulkLoadLifecycleV1::FinalizePending { .. }
        | BulkLoadLifecycleV1::Completed
        | BulkLoadLifecycleV1::Aborted
        | BulkLoadLifecycleV1::Failed { .. } => chunk_count,
        BulkLoadLifecycleV1::AbortPending { active_chunk, .. } => *active_chunk,
    };
    coordinator.committed_chunk_count = match &lifecycle {
        BulkLoadLifecycleV1::AppendPending { .. } | BulkLoadLifecycleV1::AbortPending { .. } => {
            coordinator.next_chunk_index
        }
        _ => chunk_count,
    };
    coordinator.completed_chunk_count = match &lifecycle {
        BulkLoadLifecycleV1::AppendPending { .. } | BulkLoadLifecycleV1::AbortPending { .. } => {
            coordinator.next_chunk_index
        }
        _ => chunk_count,
    };
    coordinator.lifecycle = lifecycle.clone();
    coordinator
        .validate()
        .expect("valid bulk-load coordinator fixture");
    let mut record = RouterMutationRecord::new_bulk_load(parent_mutation_id.into(), 0, coordinator)
        .expect("bulk-load parent");
    if let Some(terminal_at_ns) = terminal_at_ns {
        record.mark_terminal_at_ns(terminal_at_ns);
    }
    let key = test_mutation_key(caller, graph_id, client_key);
    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|map| map.insert(key, record));
    ROUTER_BULK_LOAD_CHUNK_RECEIPTS.with_borrow_mut(|map| {
        for chunk_index in 0..chunk_count {
            let progress = if matches!(&lifecycle, BulkLoadLifecycleV1::AppendPending { .. })
                && chunk_index == chunk_count.saturating_sub(1)
            {
                BulkLoadChunkProgressV1::CanonicalPending
            } else {
                BulkLoadChunkProgressV1::Completed
            };
            let (row_key, row) = bulk_load_gc_fixture_row(
                graph_id,
                &target,
                parent_mutation_id,
                chunk_index,
                progress,
            );
            map.insert(row_key, row);
        }
    });
    key
}

#[test]
fn bulk_load_gc_owner_keeps_nonterminal_retryable_and_pending_child() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    let caller = graph_principal(210);
    let pending_key = insert_bulk_load_gc_fixture(
        caller,
        "pending",
        9_700_001,
        BulkLoadLifecycleV1::AppendPending {
            chunk_index: 0,
            fingerprint: [1; 32],
            child_mutation_id: 9_700_002.into(),
        },
        1,
        None,
    );
    let retryable_key = insert_mutation_record(caller, "retryable", 0, false);

    store
        .admin_sweep_expired_client_mutation_keys_at(
            admin,
            None,
            100,
            MUTATION_SESSION_LEASE_NS + 1,
        )
        .expect("sweep");

    assert!(ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|map| map.get(&retryable_key).is_some()));
    assert!(ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|map| map.get(&pending_key).is_some()));
    assert!(ROUTER_BULK_LOAD_CHUNK_RECEIPTS.with_borrow(|map| {
        map.get(&BulkLoadChunkReceiptKey::new(9_700_001.into(), 0))
            .is_some_and(|row| row.progress == BulkLoadChunkProgressV1::CanonicalPending)
    }));
}

#[test]
fn bulk_load_gc_owner_retains_terminal_parent_before_release() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    // The last instant of the session's lease: the terminal parent is not yet released.
    let now = MUTATION_SESSION_LEASE_NS;
    let key = insert_bulk_load_gc_fixture(
        graph_principal(211),
        "fresh-terminal",
        9_700_101,
        BulkLoadLifecycleV1::Completed,
        1,
        Some(0),
    );
    store
        .admin_sweep_expired_client_mutation_keys_at(admin, None, 100, now)
        .expect("sweep at the lease boundary");

    assert!(ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|map| map.get(&key).is_some()));
    assert!(ROUTER_BULK_LOAD_CHUNK_RECEIPTS.with_borrow(|map| {
        map.get(&BulkLoadChunkReceiptKey::new(9_700_101.into(), 0))
            .is_some()
    }));
}

#[test]
fn bulk_load_gc_owner_resumes_bounded_cursor_and_removes_parent_last() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    let now = MUTATION_SESSION_LEASE_NS + 1;
    let parent_id = 9_700_201;
    let chunk_count = crate::facade::stable::bulk_load::BULK_LOAD_RECEIPT_GC_ROWS_PER_STEP + 1;
    let key = insert_bulk_load_gc_fixture(
        graph_principal(212),
        "large-terminal",
        parent_id,
        BulkLoadLifecycleV1::Completed,
        chunk_count,
        Some(0),
    );

    store
        .admin_sweep_expired_client_mutation_keys_at(admin, None, 100, now)
        .expect("first bounded sweep");
    let first = store
        .router_mutation_record(&key)
        .expect("parent retained while receipts remain");
    let RouterMutationPayloadV1::BulkLoadCoordinator(coordinator) = first.payload() else {
        panic!("bulk parent payload");
    };
    assert_eq!(coordinator.lifecycle, BulkLoadLifecycleV1::Completed);
    assert_eq!(first.as_v1().terminal_at_ns, Some(0));
    assert_eq!(
        coordinator.receipt_gc_cursor,
        Some(crate::facade::stable::bulk_load::BULK_LOAD_RECEIPT_GC_ROWS_PER_STEP)
    );
    assert_eq!(
        ROUTER_BULK_LOAD_CHUNK_RECEIPTS.with_borrow(|map| {
            map.range((
                Bound::Included(BulkLoadChunkReceiptKey::new(parent_id.into(), 0)),
                Bound::Unbounded,
            ))
            .take_while(|entry| entry.key().job_mutation_id == parent_id)
            .count()
        }),
        1
    );

    // A later sweep resumes from the durable parent cursor rather than restarting the scan.
    store
        .admin_sweep_expired_client_mutation_keys_at(admin, None, 100, now)
        .expect("resumed bounded sweep");
    store
        .admin_sweep_expired_client_mutation_keys_at(admin, None, 100, now)
        .expect("parent removal sweep");
    assert!(ROUTER_BULK_LOAD_CHUNK_RECEIPTS.with_borrow(ic_stable_structures::BTreeMap::is_empty));
    assert!(ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|map| map.get(&key).is_none()));
}

#[test]
fn bulk_load_finalize_step_stops_at_ssot_bound() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    ROUTER_MUTATION_BY_CLIENT_KEY
        .with_borrow_mut(super::super::stable::mutation_journal::MutationJournal::clear_new);
    ROUTER_BULK_LOAD_CHUNK_RECEIPTS.with_borrow_mut(ic_stable_structures::BTreeMap::clear_new);

    let caller = graph_principal(214);
    let parent_id = 9_700_401;
    let page = crate::facade::stable::bulk_load::BULK_LOAD_FINALIZE_SCAN_ROWS_PER_STEP;
    let chunk_count = page * 3 + 1;
    let key = insert_bulk_load_gc_fixture(
        caller,
        "finalize-large",
        parent_id,
        BulkLoadLifecycleV1::FinalizePending {
            stage: crate::facade::stable::label_stats::BulkLoadFinalizeStageV1::VerifyReceipts,
            cursor: 0,
        },
        chunk_count,
        None,
    );

    for expected_cursor in [page, page * 2, page * 3] {
        BULK_LOAD_RECEIPT_ROW_READS.with(|reads| reads.set(0));
        let coordinator = store
            .finalize_bulk_load_step(key, 10)
            .expect("bounded Finalize step");
        assert!(matches!(
            coordinator.lifecycle,
            BulkLoadLifecycleV1::FinalizePending { cursor, .. } if cursor == expected_cursor
        ));
        assert!(
            BULK_LOAD_RECEIPT_ROW_READS.with(std::cell::Cell::get) <= page as usize,
            "Finalize read more than one SSOT page"
        );
    }

    BULK_LOAD_RECEIPT_ROW_READS.with(|reads| reads.set(0));
    let completed = store
        .finalize_bulk_load_step(key, 10)
        .expect("final bounded Finalize step");
    assert_eq!(completed.lifecycle, BulkLoadLifecycleV1::Completed);
    assert!(
        BULK_LOAD_RECEIPT_ROW_READS.with(std::cell::Cell::get) <= page as usize,
        "finalize completion rescanned the full job"
    );
}

#[test]
fn bulk_load_finalize_rejects_hole_and_extra_receipt_ranges() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let caller = graph_principal(215);
    let page = crate::facade::stable::bulk_load::BULK_LOAD_FINALIZE_SCAN_ROWS_PER_STEP;

    ROUTER_MUTATION_BY_CLIENT_KEY
        .with_borrow_mut(super::super::stable::mutation_journal::MutationJournal::clear_new);
    ROUTER_BULK_LOAD_CHUNK_RECEIPTS.with_borrow_mut(ic_stable_structures::BTreeMap::clear_new);
    let hole_parent = 9_700_501;
    let hole_key = insert_bulk_load_gc_fixture(
        caller,
        "finalize-hole",
        hole_parent,
        BulkLoadLifecycleV1::FinalizePending {
            stage: crate::facade::stable::label_stats::BulkLoadFinalizeStageV1::VerifyReceipts,
            cursor: 0,
        },
        2,
        None,
    );
    ROUTER_BULK_LOAD_CHUNK_RECEIPTS.with_borrow_mut(|map| {
        map.remove(&BulkLoadChunkReceiptKey::new(hole_parent.into(), 1));
        let (row_key, row) = bulk_load_gc_fixture_row(
            hole_key.graph_id,
            &BulkLoadTargetV1 {
                shard_id: ShardId::new(0),
                graph_canister: graph_principal(200),
            },
            hole_parent,
            2,
            BulkLoadChunkProgressV1::Completed,
        );
        map.insert(row_key, row);
    });
    assert!(matches!(
        store.finalize_bulk_load_step(hole_key, 10),
        Err(RouterError::Conflict(message)) if message.contains("contiguous")
    ));

    ROUTER_MUTATION_BY_CLIENT_KEY
        .with_borrow_mut(super::super::stable::mutation_journal::MutationJournal::clear_new);
    ROUTER_BULK_LOAD_CHUNK_RECEIPTS.with_borrow_mut(ic_stable_structures::BTreeMap::clear_new);
    let extra_parent = 9_700_502;
    let extra_key = insert_bulk_load_gc_fixture(
        caller,
        "finalize-extra",
        extra_parent,
        BulkLoadLifecycleV1::FinalizePending {
            stage: crate::facade::stable::label_stats::BulkLoadFinalizeStageV1::VerifyReceipts,
            cursor: 0,
        },
        2,
        None,
    );
    ROUTER_BULK_LOAD_CHUNK_RECEIPTS.with_borrow_mut(|map| {
        let (row_key, row) = bulk_load_gc_fixture_row(
            extra_key.graph_id,
            &BulkLoadTargetV1 {
                shard_id: ShardId::new(0),
                graph_canister: graph_principal(200),
            },
            extra_parent,
            2,
            BulkLoadChunkProgressV1::Completed,
        );
        map.insert(row_key, row);
    });
    assert!(matches!(
        store.finalize_bulk_load_step(extra_key, 10),
        Err(RouterError::Conflict(message)) if message.contains("aggregate counters")
    ));
    assert_eq!(page, 32);
}

#[test]
fn bulk_load_receipt_gc_step_deletes_bound_and_persists_cursor() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    ROUTER_MUTATION_BY_CLIENT_KEY
        .with_borrow_mut(super::super::stable::mutation_journal::MutationJournal::clear_new);
    ROUTER_BULK_LOAD_CHUNK_RECEIPTS.with_borrow_mut(ic_stable_structures::BTreeMap::clear_new);

    let caller = graph_principal(216);
    let parent_id = 9_700_601;
    let page = crate::facade::stable::bulk_load::BULK_LOAD_RECEIPT_GC_ROWS_PER_STEP;
    let chunk_count = page * 3 + 1;
    let key = insert_bulk_load_gc_fixture(
        caller,
        "gc-large",
        parent_id,
        BulkLoadLifecycleV1::Completed,
        chunk_count,
        Some(0),
    );
    let now = MUTATION_SESSION_LEASE_NS + 1;

    for expected_cursor in [page, page * 2, page * 3, page * 3 + 1] {
        BULK_LOAD_RECEIPT_ROW_READS.with(|reads| reads.set(0));
        let result = store
            .bulk_load_receipt_gc_step(key, now)
            .expect("bounded receipt GC step");
        assert!(result.removed <= page);
        let record = store
            .router_mutation_record(&key)
            .expect("terminal parent retained while rows remain");
        let RouterMutationPayloadV1::BulkLoadCoordinator(coordinator) = record.payload() else {
            panic!("bulk parent payload");
        };
        assert_eq!(coordinator.receipt_gc_cursor, Some(expected_cursor));
        assert!(
            BULK_LOAD_RECEIPT_ROW_READS.with(std::cell::Cell::get) <= page as usize,
            "receipt GC rescanned beyond its bounded page"
        );
    }

    let done = store
        .bulk_load_receipt_gc_step(key, now)
        .expect("parent removal step");
    assert!(done.done);
    assert!(store.router_mutation_record(&key).is_none());
}

#[test]
fn bulk_load_receipt_gc_rewinds_stale_cursor_before_parent_removal() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    ROUTER_MUTATION_BY_CLIENT_KEY
        .with_borrow_mut(super::super::stable::mutation_journal::MutationJournal::clear_new);
    ROUTER_BULK_LOAD_CHUNK_RECEIPTS.with_borrow_mut(ic_stable_structures::BTreeMap::clear_new);

    let caller = graph_principal(217);
    let parent_id = 9_700_701;
    let key = insert_bulk_load_gc_fixture(
        caller,
        "gc-stale-cursor",
        parent_id,
        BulkLoadLifecycleV1::Completed,
        1,
        Some(0),
    );
    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|map| {
        let mut record = map.get(&key).expect("bulk parent");
        let RouterMutationPayloadV1::BulkLoadCoordinator(coordinator) = record.payload_mut() else {
            panic!("bulk parent payload");
        };
        coordinator.receipt_gc_cursor = Some(99);
        map.insert(key, record);
    });

    let now = MUTATION_SESSION_LEASE_NS + 1;
    let rewound = store
        .bulk_load_receipt_gc_step(key, now)
        .expect("stale cursor rewind");
    assert_eq!(rewound.removed, 0);
    assert!(!rewound.done);
    let record = store
        .router_mutation_record(&key)
        .expect("parent retained after rewind");
    let RouterMutationPayloadV1::BulkLoadCoordinator(coordinator) = record.payload() else {
        panic!("bulk parent payload");
    };
    assert_eq!(coordinator.receipt_gc_cursor, Some(0));

    let removed = store
        .bulk_load_receipt_gc_step(key, now)
        .expect("rewound row delete");
    assert_eq!(removed.removed, 1);
    let done = store
        .bulk_load_receipt_gc_step(key, now)
        .expect("parent removal");
    assert!(done.done);
    assert!(store.router_mutation_record(&key).is_none());
}

#[test]
fn bulk_load_gc_owner_blocks_delayed_child_dispatch_and_commit() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    let caller = graph_principal(213);
    let graph_id = tenant_main_graph_id();
    let parent_id = 9_700_301;
    let chunk_count = crate::facade::stable::bulk_load::BULK_LOAD_RECEIPT_GC_ROWS_PER_STEP + 1;
    let key = insert_bulk_load_gc_fixture(
        caller,
        "delayed-child",
        parent_id,
        BulkLoadLifecycleV1::Completed,
        chunk_count,
        Some(0),
    );
    let target = BulkLoadTargetV1 {
        shard_id: ShardId::new(0),
        graph_canister: graph_principal(200),
    };
    let (_new_key, new_child) = bulk_load_gc_fixture_row(
        graph_id,
        &target,
        parent_id,
        chunk_count,
        BulkLoadChunkProgressV1::CanonicalPending,
    );
    store
        .admin_sweep_expired_client_mutation_keys_at(
            admin,
            None,
            100,
            MUTATION_SESSION_LEASE_NS + 1,
        )
        .expect("first GC step");
    let admit = store.admit_bulk_load_child(
        BulkChildRef {
            client_key: key,
            parent_mutation_id: parent_id.into(),
            chunk_index: chunk_count,
            chunk_fingerprint: new_child.chunk_fingerprint,
        },
        new_child,
    );
    assert!(matches!(admit, Err(RouterError::Conflict(_))));
    let existing = store
        .bulk_load_chunk_receipt(parent_id.into(), chunk_count - 1)
        .expect("last retained receipt");
    let graph_receipt = existing.graph_receipt.clone().expect("Graph receipt");
    let public_receipt = existing.public_receipt.clone().expect("public receipt");
    let commit = store.record_bulk_load_canonical_committed(
        BulkChildRef {
            client_key: key,
            parent_mutation_id: parent_id.into(),
            chunk_index: chunk_count - 1,
            chunk_fingerprint: existing.chunk_fingerprint,
        },
        graph_receipt,
        public_receipt,
    );
    assert!(matches!(commit, Err(RouterError::Conflict(_))));

    store
        .admin_sweep_expired_client_mutation_keys_at(
            admin,
            None,
            100,
            MUTATION_SESSION_LEASE_NS + 1,
        )
        .expect("final GC step");
    store
        .admin_sweep_expired_client_mutation_keys_at(
            admin,
            None,
            100,
            MUTATION_SESSION_LEASE_NS + 1,
        )
        .expect("parent removal step");
    let (_late_key, late_child) = bulk_load_gc_fixture_row(
        graph_id,
        &target,
        parent_id,
        chunk_count,
        BulkLoadChunkProgressV1::CanonicalPending,
    );
    assert!(matches!(
        store.admit_bulk_load_child(
            BulkChildRef {
                client_key: key,
                parent_mutation_id: parent_id.into(),
                chunk_index: chunk_count,
                chunk_fingerprint: late_child.chunk_fingerprint,
            },
            late_child
        ),
        Err(RouterError::NotFound(_))
    ));
    assert!(
        store
            .record_bulk_load_canonical_committed(
                BulkChildRef {
                    client_key: key,
                    parent_mutation_id: parent_id.into(),
                    chunk_index: chunk_count - 1,
                    chunk_fingerprint: existing.chunk_fingerprint,
                },
                existing.graph_receipt.unwrap(),
                existing.public_receipt.unwrap()
            )
            .is_err()
    );
}

#[test]
fn ordered_batch_transition_persists_target_and_releases_routing_lease() {
    use crate::facade::stable::label_stats::{
        OrderedEdgeBatchTargetProgressV1, RouterMutationPayloadV1, RouterMutationRequestIdentityV1,
        RouterOrderedEdgeBatchTargetV1,
    };
    use gleaph_graph_kernel::plan_exec::{
        GraphOrderedEdgeBatchReceiptV1, OrderedEdgeBatchGraphItemV1, OrderedEdgeBatchGraphRequest,
        OrderedEdgeBatchGraphRequestV1, ordered_edge_batch_graph_request_fingerprint,
    };

    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    let caller = graph_principal(1);
    let client_key = "ordered-transition";
    let public_fingerprint = [7; 32];
    let key = test_mutation_key(caller, tenant_main_graph_id(), client_key);
    let mutation_id = store
        .reserve_mutation_id_for_client_key(key, public_fingerprint)
        .expect("ordered reservation")
        .mutation_id;

    let request = OrderedEdgeBatchGraphRequestV1 {
        graph_id: tenant_main_graph_id(),
        target_shard_id: ShardId::new(0),
        target_graph_canister: graph_principal(9),
        resolved_labels: Default::default(),
        resolved_properties: Default::default(),
        items: vec![OrderedEdgeBatchGraphItemV1 {
            source_local_vertex_id: 10.into(),
            target_local_vertex_id: 11.into(),
            directed: true,
            catalog_edge_label_id: None,
            inline_property_bytes: Vec::new(),
            resolved_initial_edge_properties: Vec::new(),
        }],
    };
    let graph_request = OrderedEdgeBatchGraphRequest::V1(request.clone());
    let graph_fingerprint = ordered_edge_batch_graph_request_fingerprint(&graph_request)
        .expect("Graph request fingerprint");
    let target = RouterOrderedEdgeBatchTargetV1 {
        graph_request_fingerprint: graph_fingerprint,
        request,
        progress: OrderedEdgeBatchTargetProgressV1::CanonicalPending,
        projection_watermark: None,
    };
    let reserved = store
        .router_mutation_record(&key)
        .expect("reserved edge record");
    let err = store
        .transition_to_ordered_edge_batch(
            &key,
            mutation_id,
            RouterMutationRequestIdentityV1::OrderedVertexBatch {
                public_fingerprint,
                public_item_count: 1,
            },
            Default::default(),
            Default::default(),
            target.clone(),
        )
        .expect_err("wrong edge identity family must be rejected");
    assert_eq!(
        err,
        RouterError::InvalidArgument(
            "ordered edge batch transition requires an OrderedEdgeBatch request identity".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after rejected admission"),
        reserved
    );
    let err = store
        .transition_to_ordered_edge_batch(
            &key,
            mutation_id,
            RouterMutationRequestIdentityV1::OrderedEdgeBatch {
                public_fingerprint,
                public_item_count: 2,
            },
            Default::default(),
            Default::default(),
            target.clone(),
        )
        .expect_err("mismatched edge item count must be rejected");
    assert_eq!(
        err,
        RouterError::InvalidArgument(
            "ordered public item count does not match Graph request".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after rejected count admission"),
        reserved
    );
    store
        .transition_to_ordered_edge_batch(
            &key,
            mutation_id,
            RouterMutationRequestIdentityV1::OrderedEdgeBatch {
                public_fingerprint,
                public_item_count: 1,
            },
            Default::default(),
            Default::default(),
            target,
        )
        .expect("ordered transition");

    let record = store.router_mutation_record(&key).expect("ordered record");
    assert!(!record.as_v1().routing_in_progress);
    assert!(matches!(
        record.as_v1().request_identity,
        RouterMutationRequestIdentityV1::OrderedEdgeBatch {
            public_item_count: 1,
            ..
        }
    ));
    assert!(matches!(
        record.payload(),
        RouterMutationPayloadV1::OrderedEdgeBatch(replay)
            if matches!(replay.target.progress, OrderedEdgeBatchTargetProgressV1::CanonicalPending)
    ));
    assert_eq!(record.as_v1().routing_lease_ns, None);

    let receipt = GraphOrderedEdgeBatchReceiptV1 {
        logical_edge_count: 1,
        emitted_delta_first_seq: None,
        emitted_delta_last_seq: None,
        hot_forward_vertices: gleaph_graph_kernel::federation::LocalVertexIds::new(),
    };
    let before_canonical = store
        .router_mutation_record(&key)
        .expect("edge canonical-pending record");
    let wrong_canonical_fingerprint = {
        let mut fingerprint = graph_fingerprint;
        fingerprint[0] ^= 1;
        fingerprint
    };
    let err = store
        .record_ordered_edge_batch_canonical_committed(
            &key,
            mutation_id,
            wrong_canonical_fingerprint,
            receipt.clone(),
        )
        .expect_err("a different Graph fingerprint must be rejected before canonical commit");
    assert_eq!(
        err,
        RouterError::Conflict(
            "Graph request fingerprint mismatch at ordered canonical completion".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after canonical fingerprint rejection"),
        before_canonical,
        "a rejected canonical fingerprint must leave the durable record unchanged"
    );
    store
        .record_ordered_edge_batch_canonical_committed(
            &key,
            mutation_id,
            graph_fingerprint,
            receipt.clone(),
        )
        .expect("canonical completion");
    let canonical_committed = store
        .router_mutation_record(&key)
        .expect("edge canonical-committed record");
    store
        .record_ordered_edge_batch_canonical_committed(
            &key,
            mutation_id,
            graph_fingerprint,
            receipt.clone(),
        )
        .expect("idempotent canonical completion");
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after canonical replay"),
        canonical_committed,
        "an exact canonical replay must leave the durable record unchanged"
    );
    let mut mismatched_receipt = receipt.clone();
    mismatched_receipt.hot_forward_vertices = vec![7.into()].into();
    mismatched_receipt
        .validate()
        .expect("mismatched edge canonical receipt remains valid");
    let err = store
        .record_ordered_edge_batch_canonical_committed(
            &key,
            mutation_id,
            graph_fingerprint,
            mismatched_receipt,
        )
        .expect_err("a different canonical receipt must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered canonical completion conflicts with persisted progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after canonical receipt rejection"),
        canonical_committed,
        "a rejected canonical receipt must leave the durable record unchanged"
    );
    let before_projection_pending = store
        .router_mutation_record(&key)
        .expect("edge canonical record before projection pending");
    let wrong_pending_fingerprint = {
        let mut fingerprint = graph_fingerprint;
        fingerprint[0] ^= 1;
        fingerprint
    };
    let err = store
        .record_ordered_edge_batch_projection_pending(&key, mutation_id, wrong_pending_fingerprint)
        .expect_err("a different Graph fingerprint must be rejected before projection pending");
    assert_eq!(
        err,
        RouterError::Conflict(
            "Graph request fingerprint mismatch at ordered projection pending".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after projection-pending fingerprint rejection"),
        before_projection_pending,
        "a rejected projection-pending fingerprint must leave the durable record unchanged"
    );
    store
        .record_ordered_edge_batch_projection_pending(&key, mutation_id, graph_fingerprint)
        .expect("projection pending");
    let projection_pending = store
        .router_mutation_record(&key)
        .expect("edge projection-pending record");
    store
        .record_ordered_edge_batch_projection_pending(&key, mutation_id, graph_fingerprint)
        .expect("idempotent projection pending");
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after projection-pending replay"),
        projection_pending,
        "an exact projection-pending replay must leave the durable record unchanged"
    );
    let err = store
        .record_ordered_edge_batch_canonical_committed(
            &key,
            mutation_id,
            graph_fingerprint,
            receipt.clone(),
        )
        .expect_err("canonical commit after projection pending must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered canonical completion conflicts with persisted progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after canonical progress conflict"),
        projection_pending,
        "a canonical progress conflict must leave the durable record unchanged"
    );
    let before_projection_advanced = projection_pending;
    let watermark = gleaph_graph_kernel::plan_exec::MutationTokenShard {
        shard_id: ShardId::new(0),
        label_stats_seq: None,
    };
    let wrong_shard_watermark = gleaph_graph_kernel::plan_exec::MutationTokenShard {
        shard_id: ShardId::new(1),
        label_stats_seq: None,
    };
    let err = store
        .record_ordered_edge_batch_projection_advanced(
            &key,
            mutation_id,
            graph_fingerprint,
            wrong_shard_watermark,
        )
        .expect_err("a watermark for another shard must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict("ordered projection watermark targets a different shard".into())
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after wrong-shard rejection"),
        before_projection_advanced,
        "a rejected projection watermark must leave the durable record unchanged"
    );
    let wrong_projection_fingerprint = {
        let mut fingerprint = graph_fingerprint;
        fingerprint[0] ^= 1;
        fingerprint
    };
    let err = store
        .record_ordered_edge_batch_projection_advanced(
            &key,
            mutation_id,
            wrong_projection_fingerprint,
            watermark.clone(),
        )
        .expect_err("a different Graph fingerprint must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "Graph request fingerprint mismatch at ordered projection advancement".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after projection fingerprint rejection"),
        before_projection_advanced,
        "a rejected projection fingerprint must leave the durable record unchanged"
    );
    store
        .record_ordered_edge_batch_projection_advanced(
            &key,
            mutation_id,
            graph_fingerprint,
            watermark.clone(),
        )
        .expect("projection advanced");
    let projection_advanced = store
        .router_mutation_record(&key)
        .expect("edge projection-advanced record");
    store
        .record_ordered_edge_batch_projection_advanced(
            &key,
            mutation_id,
            graph_fingerprint,
            watermark.clone(),
        )
        .expect("idempotent projection advancement");
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after projection-advanced replay"),
        projection_advanced,
        "an exact projection-advanced replay must leave the durable record unchanged"
    );
    let conflicting_watermark = gleaph_graph_kernel::plan_exec::MutationTokenShard {
        shard_id: ShardId::new(0),
        label_stats_seq: Some(1.into()),
    };
    let err = store
        .record_ordered_edge_batch_projection_advanced(
            &key,
            mutation_id,
            graph_fingerprint,
            conflicting_watermark,
        )
        .expect_err("a different projection watermark must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered projection advancement conflicts with persisted progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after projection watermark conflict"),
        projection_advanced,
        "a conflicting projection watermark must leave the durable record unchanged"
    );
    let err = store
        .record_ordered_edge_batch_projection_pending(&key, mutation_id, graph_fingerprint)
        .expect_err("projection pending after advancement must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered projection pending conflicts with persisted progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after projection-pending progress conflict"),
        projection_advanced,
        "a projection-pending progress conflict must leave the durable record unchanged"
    );
    let before_retirement_pending = store
        .router_mutation_record(&key)
        .expect("projected edge record");
    let err = store
        .record_ordered_edge_batch_retired(&key, mutation_id, graph_fingerprint, receipt.clone())
        .expect_err("retirement completion before RetirementPending must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered retirement completion requires RetirementPending progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after premature retirement completion"),
        before_retirement_pending,
        "premature retirement completion must leave the durable record unchanged"
    );
    store
        .record_ordered_edge_batch_retirement_pending(&key, mutation_id, graph_fingerprint)
        .expect("retirement pending");
    let retirement_pending = store
        .router_mutation_record(&key)
        .expect("edge retirement-pending record");
    store
        .record_ordered_edge_batch_retirement_pending(&key, mutation_id, graph_fingerprint)
        .expect("idempotent retirement-pending replay");
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after retirement-pending replay"),
        retirement_pending,
        "exact retirement-pending replay must leave the durable record unchanged"
    );
    let mut mismatched_pending_receipt = receipt.clone();
    mismatched_pending_receipt.hot_forward_vertices = vec![7.into()].into();
    mismatched_pending_receipt
        .validate()
        .expect("mismatched pending edge receipt remains valid");
    let err = store
        .record_ordered_edge_batch_retired(
            &key,
            mutation_id,
            graph_fingerprint,
            mismatched_pending_receipt,
        )
        .expect_err("different receipt at RetirementPending must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered retirement completion requires RetirementPending progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after pending receipt rejection"),
        retirement_pending,
        "rejected pending receipt must leave the durable record unchanged"
    );
    store
        .record_ordered_edge_batch_retired(&key, mutation_id, graph_fingerprint, receipt.clone())
        .expect("retirement completion");
    let record = store
        .router_mutation_record(&key)
        .expect("completed ordered record");
    assert!(matches!(
        record.payload(),
        RouterMutationPayloadV1::CompletedOrderedEdgeBatch {
            graph_request_fingerprint: persisted_graph_fingerprint,
            receipt,
            projection_watermark,
        } if persisted_graph_fingerprint == &graph_fingerprint
            && receipt.logical_edge_count == 1
            && projection_watermark.shard_id == ShardId::new(0)
    ));
    assert_eq!(record.as_v1().completed_row_count, Some(1));
    let mismatched_graph_fingerprint = {
        let mut fingerprint = graph_fingerprint;
        fingerprint[0] ^= 1;
        fingerprint
    };
    let err = store
        .record_ordered_edge_batch_retired(
            &key,
            mutation_id,
            mismatched_graph_fingerprint,
            receipt.clone(),
        )
        .expect_err("mismatched terminal Graph fingerprint must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "Graph request fingerprint mismatch at ordered retirement completion".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("record after fingerprint rejection"),
        record,
        "mismatched terminal fingerprint must leave the durable record unchanged"
    );
    let mut mismatched_receipt = receipt.clone();
    mismatched_receipt.hot_forward_vertices = vec![7.into()].into();
    mismatched_receipt
        .validate()
        .expect("mismatched edge receipt remains valid");
    let err = store
        .record_ordered_edge_batch_retired(&key, mutation_id, graph_fingerprint, mismatched_receipt)
        .expect_err("mismatched terminal receipt must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered retirement completion requires an ordered replay payload".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("record after receipt rejection"),
        record,
        "mismatched terminal receipt must leave the durable record unchanged"
    );
    store
        .record_ordered_edge_batch_retired(&key, mutation_id, graph_fingerprint, receipt)
        .expect("idempotent retirement completion");
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("edge record after terminal retirement replay"),
        record,
        "exact terminal retirement replay must leave the durable record unchanged"
    );
}

#[test]
fn ordered_mixed_batch_transition_persists_phase_counts_and_replay_target() {
    use crate::facade::stable::label_stats::{
        OrderedMixedBatchTargetProgressV1, RouterMutationPayloadV1,
        RouterMutationRequestIdentityV1, RouterOrderedMixedBatchTargetV1,
    };
    use gleaph_graph_kernel::plan_exec::{
        GraphOrderedMixedBatchReceiptV1, OrderedMixedBatchGraphRequest,
        OrderedMixedBatchGraphRequestV1, OrderedMixedGraphEdgeItemV1, OrderedMixedGraphEndpointV1,
        OrderedMixedGraphOperationV1, OrderedVertexBatchGraphItemV1,
        ordered_mixed_batch_graph_request_fingerprint,
    };

    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    let caller = graph_principal(1);
    let client_key = "ordered-mixed-transition";
    let public_fingerprint = [8; 32];
    let key = test_mutation_key(caller, tenant_main_graph_id(), client_key);
    let mutation_id = store
        .reserve_mutation_id_for_client_key(key, public_fingerprint)
        .expect("mixed reservation")
        .mutation_id;

    let request = OrderedMixedBatchGraphRequestV1 {
        graph_id: tenant_main_graph_id(),
        target_shard_id: ShardId::new(0),
        target_graph_canister: graph_principal(9),
        resolved_labels: Default::default(),
        resolved_properties: Default::default(),
        operations: vec![
            OrderedMixedGraphOperationV1::Vertex(OrderedVertexBatchGraphItemV1 {
                resolved_vertex_labels: Vec::new(),
                resolved_initial_properties: Vec::new(),
            }),
            OrderedMixedGraphOperationV1::Edge(OrderedMixedGraphEdgeItemV1 {
                source: OrderedMixedGraphEndpointV1::NewVertexOrdinal(0),
                target: OrderedMixedGraphEndpointV1::NewVertexOrdinal(0),
                directed: false,
                catalog_edge_label_id: None,
                inline_property_bytes: Vec::new(),
                resolved_initial_edge_properties: Vec::new(),
            }),
        ],
    };
    let graph_request = OrderedMixedBatchGraphRequest::V1(request.clone());
    let graph_fingerprint = ordered_mixed_batch_graph_request_fingerprint(&graph_request)
        .expect("mixed Graph request fingerprint");
    let target = RouterOrderedMixedBatchTargetV1 {
        graph_request_fingerprint: graph_fingerprint,
        request,
        progress: OrderedMixedBatchTargetProgressV1::CanonicalPending,
        projection_watermark: None,
    };
    let reserved = store
        .router_mutation_record(&key)
        .expect("reserved mixed record");
    let err = store
        .transition_to_ordered_mixed_batch(
            &key,
            mutation_id,
            RouterMutationRequestIdentityV1::OrderedEdgeBatch {
                public_fingerprint,
                public_item_count: 2,
            },
            Default::default(),
            Default::default(),
            target.clone(),
        )
        .expect_err("wrong mixed identity family must be rejected");
    assert_eq!(
        err,
        RouterError::InvalidArgument(
            "ordered mixed batch transition requires an OrderedMixedBatch request identity".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after rejected admission"),
        reserved
    );
    let err = store
        .transition_to_ordered_mixed_batch(
            &key,
            mutation_id,
            RouterMutationRequestIdentityV1::OrderedMixedBatch {
                public_fingerprint,
                public_operation_count: 2,
                public_vertex_count: 2,
                public_edge_count: 0,
            },
            Default::default(),
            Default::default(),
            target.clone(),
        )
        .expect_err("mismatched mixed phase counts must be rejected");
    assert_eq!(
        err,
        RouterError::InvalidArgument(
            "ordered mixed phase counts do not match Graph request".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after rejected count admission"),
        reserved
    );
    store
        .transition_to_ordered_mixed_batch(
            &key,
            mutation_id,
            RouterMutationRequestIdentityV1::OrderedMixedBatch {
                public_fingerprint,
                public_operation_count: 2,
                public_vertex_count: 1,
                public_edge_count: 1,
            },
            Default::default(),
            Default::default(),
            target,
        )
        .expect("mixed transition");

    let record = store.router_mutation_record(&key).expect("mixed record");
    assert!(!record.as_v1().routing_in_progress);
    assert!(matches!(
        record.as_v1().request_identity,
        RouterMutationRequestIdentityV1::OrderedMixedBatch {
            public_operation_count: 2,
            public_vertex_count: 1,
            public_edge_count: 1,
            ..
        }
    ));
    assert!(matches!(
        record.payload(),
        RouterMutationPayloadV1::OrderedMixedBatch(replay)
            if matches!(replay.target.progress, OrderedMixedBatchTargetProgressV1::CanonicalPending)
    ));

    let receipt = GraphOrderedMixedBatchReceiptV1 {
        logical_operation_count: 2,
        logical_vertex_count: 1,
        logical_edge_count: 1,
        emitted_delta_first_seq: None,
        emitted_delta_last_seq: None,
        hot_forward_vertices: gleaph_graph_kernel::federation::LocalVertexIds::new(),
        allocated_vertex_ids: vec![7.into()].into(),
    };
    let before_canonical = store
        .router_mutation_record(&key)
        .expect("mixed canonical-pending record");
    let wrong_canonical_fingerprint = {
        let mut fingerprint = graph_fingerprint;
        fingerprint[0] ^= 1;
        fingerprint
    };
    let err = store
        .record_ordered_mixed_batch_canonical_committed(
            &key,
            mutation_id,
            wrong_canonical_fingerprint,
            receipt.clone(),
        )
        .expect_err("a different mixed Graph fingerprint must be rejected before canonical commit");
    assert_eq!(
        err,
        RouterError::Conflict(
            "Graph request fingerprint mismatch at ordered mixed canonical completion".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after canonical fingerprint rejection"),
        before_canonical,
        "a rejected mixed canonical fingerprint must leave the durable record unchanged"
    );
    store
        .record_ordered_mixed_batch_canonical_committed(
            &key,
            mutation_id,
            graph_fingerprint,
            receipt.clone(),
        )
        .expect("mixed canonical receipt");
    let canonical_committed = store
        .router_mutation_record(&key)
        .expect("mixed canonical record");
    assert!(matches!(
        canonical_committed.payload(),
        RouterMutationPayloadV1::OrderedMixedBatch(replay)
            if matches!(replay.target.progress, OrderedMixedBatchTargetProgressV1::CanonicalCommitted(ref persisted) if persisted == &receipt)
    ));
    store
        .record_ordered_mixed_batch_canonical_committed(
            &key,
            mutation_id,
            graph_fingerprint,
            receipt.clone(),
        )
        .expect("idempotent mixed canonical receipt");
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after canonical replay"),
        canonical_committed,
        "an exact mixed canonical replay must leave the durable record unchanged"
    );
    let mut mismatched_receipt = receipt.clone();
    mismatched_receipt.allocated_vertex_ids = vec![8.into()].into();
    mismatched_receipt
        .validate()
        .expect("mismatched mixed canonical receipt remains valid");
    let err = store
        .record_ordered_mixed_batch_canonical_committed(
            &key,
            mutation_id,
            graph_fingerprint,
            mismatched_receipt,
        )
        .expect_err("a different mixed canonical receipt must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered mixed canonical completion conflicts with persisted progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after canonical receipt rejection"),
        canonical_committed,
        "a rejected mixed canonical receipt must leave the durable record unchanged"
    );
    let before_projection_pending = canonical_committed;
    let wrong_pending_fingerprint = {
        let mut fingerprint = graph_fingerprint;
        fingerprint[0] ^= 1;
        fingerprint
    };
    let err = store
        .record_ordered_mixed_batch_projection_pending(&key, mutation_id, wrong_pending_fingerprint)
        .expect_err(
            "a different mixed Graph fingerprint must be rejected before projection pending",
        );
    assert_eq!(
        err,
        RouterError::Conflict(
            "Graph request fingerprint mismatch at ordered mixed projection pending".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after projection-pending fingerprint rejection"),
        before_projection_pending,
        "a rejected mixed projection-pending fingerprint must leave the durable record unchanged"
    );
    store
        .record_ordered_mixed_batch_projection_pending(&key, mutation_id, graph_fingerprint)
        .expect("mixed projection pending");
    let projection_pending = store
        .router_mutation_record(&key)
        .expect("mixed projection-pending record");
    store
        .record_ordered_mixed_batch_projection_pending(&key, mutation_id, graph_fingerprint)
        .expect("idempotent mixed projection pending");
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after projection-pending replay"),
        projection_pending,
        "an exact mixed projection-pending replay must leave the durable record unchanged"
    );
    let err = store
        .record_ordered_mixed_batch_canonical_committed(
            &key,
            mutation_id,
            graph_fingerprint,
            receipt.clone(),
        )
        .expect_err("mixed canonical commit after projection pending must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered mixed canonical completion conflicts with persisted progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after canonical progress conflict"),
        projection_pending,
        "a mixed canonical progress conflict must leave the durable record unchanged"
    );
    let before_projection_advanced = projection_pending;
    let watermark = gleaph_graph_kernel::plan_exec::MutationTokenShard {
        shard_id: ShardId::new(0),
        label_stats_seq: None,
    };
    let wrong_shard_watermark = gleaph_graph_kernel::plan_exec::MutationTokenShard {
        shard_id: ShardId::new(1),
        label_stats_seq: None,
    };
    let err = store
        .record_ordered_mixed_batch_projection_advanced(
            &key,
            mutation_id,
            graph_fingerprint,
            wrong_shard_watermark,
        )
        .expect_err("a mixed watermark for another shard must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered mixed projection watermark targets a different shard".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after wrong-shard rejection"),
        before_projection_advanced,
        "a rejected mixed projection watermark must leave the durable record unchanged"
    );
    let wrong_projection_fingerprint = {
        let mut fingerprint = graph_fingerprint;
        fingerprint[0] ^= 1;
        fingerprint
    };
    let err = store
        .record_ordered_mixed_batch_projection_advanced(
            &key,
            mutation_id,
            wrong_projection_fingerprint,
            watermark.clone(),
        )
        .expect_err("a different mixed Graph fingerprint must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "Graph request fingerprint mismatch at ordered mixed projection advancement".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after projection fingerprint rejection"),
        before_projection_advanced,
        "a rejected mixed projection fingerprint must leave the durable record unchanged"
    );
    store
        .record_ordered_mixed_batch_projection_advanced(
            &key,
            mutation_id,
            graph_fingerprint,
            watermark.clone(),
        )
        .expect("mixed projection advanced");
    let projection_advanced = store
        .router_mutation_record(&key)
        .expect("mixed projected record");
    store
        .record_ordered_mixed_batch_projection_advanced(
            &key,
            mutation_id,
            graph_fingerprint,
            watermark.clone(),
        )
        .expect("idempotent mixed projection advancement");
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after projection-advanced replay"),
        projection_advanced,
        "an exact mixed projection-advanced replay must leave the durable record unchanged"
    );
    let conflicting_watermark = gleaph_graph_kernel::plan_exec::MutationTokenShard {
        shard_id: ShardId::new(0),
        label_stats_seq: Some(1.into()),
    };
    let err = store
        .record_ordered_mixed_batch_projection_advanced(
            &key,
            mutation_id,
            graph_fingerprint,
            conflicting_watermark,
        )
        .expect_err("a different mixed projection watermark must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered mixed projection advancement conflicts with persisted progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after projection watermark conflict"),
        projection_advanced,
        "a conflicting mixed projection watermark must leave the durable record unchanged"
    );
    let err = store
        .record_ordered_mixed_batch_projection_pending(&key, mutation_id, graph_fingerprint)
        .expect_err("mixed projection pending after advancement must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered mixed projection pending conflicts with persisted progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after projection-pending progress conflict"),
        projection_advanced,
        "a mixed projection-pending progress conflict must leave the durable record unchanged"
    );
    let record = projection_advanced;
    assert!(matches!(
        record.payload(),
        RouterMutationPayloadV1::OrderedMixedBatch(replay)
            if matches!(replay.target.progress, OrderedMixedBatchTargetProgressV1::ProjectionAdvanced(_))
                && replay.target.projection_watermark.is_some()
    ));
    let before_retirement_pending = record;
    let err = store
        .record_ordered_mixed_batch_retired(&key, mutation_id, graph_fingerprint, receipt.clone())
        .expect_err("mixed retirement completion before RetirementPending must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered mixed retirement completion requires RetirementPending progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after premature retirement completion"),
        before_retirement_pending,
        "premature mixed retirement completion must leave the durable record unchanged"
    );
    store
        .record_ordered_mixed_batch_retirement_pending(&key, mutation_id, graph_fingerprint)
        .expect("mixed retirement pending");
    let retirement_pending = store
        .router_mutation_record(&key)
        .expect("mixed retirement-pending record");
    store
        .record_ordered_mixed_batch_retirement_pending(&key, mutation_id, graph_fingerprint)
        .expect("idempotent mixed retirement-pending replay");
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after retirement-pending replay"),
        retirement_pending,
        "exact mixed retirement-pending replay must leave the durable record unchanged"
    );
    let mut mismatched_pending_receipt = receipt.clone();
    mismatched_pending_receipt.allocated_vertex_ids = vec![8.into()].into();
    mismatched_pending_receipt
        .validate()
        .expect("mismatched pending mixed receipt remains valid");
    let err = store
        .record_ordered_mixed_batch_retired(
            &key,
            mutation_id,
            graph_fingerprint,
            mismatched_pending_receipt,
        )
        .expect_err("different mixed receipt at RetirementPending must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered mixed retirement completion requires RetirementPending progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after pending receipt rejection"),
        retirement_pending,
        "rejected pending mixed receipt must leave the durable record unchanged"
    );
    store
        .record_ordered_mixed_batch_retired(&key, mutation_id, graph_fingerprint, receipt.clone())
        .expect("mixed retirement complete");
    let record = store
        .router_mutation_record(&key)
        .expect("mixed completed record");
    assert!(matches!(
        record.payload(),
        RouterMutationPayloadV1::CompletedOrderedMixedBatch {
            graph_request_fingerprint: persisted_graph_fingerprint,
            receipt: persisted,
            projection_watermark: _,
        } if persisted_graph_fingerprint == &graph_fingerprint && persisted == &receipt
    ));
    assert_eq!(record.as_v1().completed_row_count, Some(2));
    let mismatched_graph_fingerprint = {
        let mut fingerprint = graph_fingerprint;
        fingerprint[0] ^= 1;
        fingerprint
    };
    let err = store
        .record_ordered_mixed_batch_retired(
            &key,
            mutation_id,
            mismatched_graph_fingerprint,
            receipt.clone(),
        )
        .expect_err("mismatched terminal mixed Graph fingerprint must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "Graph request fingerprint mismatch at ordered mixed retirement completion".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after fingerprint rejection"),
        record,
        "mismatched terminal mixed fingerprint must leave the durable record unchanged"
    );
    let mut mismatched_receipt = receipt.clone();
    mismatched_receipt.allocated_vertex_ids = vec![8.into()].into();
    mismatched_receipt
        .validate()
        .expect("mismatched mixed receipt remains valid");
    let err = store
        .record_ordered_mixed_batch_retired(
            &key,
            mutation_id,
            graph_fingerprint,
            mismatched_receipt,
        )
        .expect_err("mismatched terminal mixed receipt must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered mixed retirement completion requires an ordered replay payload".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after receipt rejection"),
        record,
        "mismatched terminal mixed receipt must leave the durable record unchanged"
    );
    store
        .record_ordered_mixed_batch_retired(&key, mutation_id, graph_fingerprint, receipt)
        .expect("idempotent mixed retirement completion");
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("mixed record after terminal retirement replay"),
        record,
        "exact terminal mixed retirement replay must leave the durable record unchanged"
    );
}

#[test]
fn ordered_vertex_batch_lifecycle_rejects_out_of_order_advance_without_mutation() {
    use crate::facade::stable::label_stats::{
        OrderedVertexBatchTargetProgressV1, RouterMutationPayloadV1,
        RouterMutationRequestIdentityV1, RouterOrderedVertexBatchTargetV1,
    };
    use gleaph_graph_kernel::plan_exec::{
        GraphOrderedVertexBatchReceiptV1, OrderedVertexBatchGraphRequest,
        ordered_vertex_batch_graph_request_fingerprint,
    };

    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    let caller = graph_principal(1);
    let client_key = "ordered-vertex-lifecycle";
    let key = test_mutation_key(caller, tenant_main_graph_id(), client_key);
    let public_fingerprint = [9; 32];
    let mutation_id = store
        .reserve_mutation_id_for_client_key(key, public_fingerprint)
        .expect("vertex reservation")
        .mutation_id;

    let request = OrderedVertexBatchGraphRequestV1 {
        graph_id: tenant_main_graph_id(),
        target_shard_id: ShardId::new(0),
        target_graph_canister: graph_principal(9),
        resolved_labels: Default::default(),
        resolved_properties: Default::default(),
        items: vec![OrderedVertexBatchGraphItemV1 {
            resolved_vertex_labels: Vec::new(),
            resolved_initial_properties: Vec::new(),
        }],
    };
    let graph_request = OrderedVertexBatchGraphRequest::V1(request.clone());
    let graph_fingerprint = ordered_vertex_batch_graph_request_fingerprint(&graph_request)
        .expect("vertex Graph request fingerprint");
    let target = RouterOrderedVertexBatchTargetV1 {
        graph_request_fingerprint: graph_fingerprint,
        request,
        progress: OrderedVertexBatchTargetProgressV1::CanonicalPending,
        projection_watermark: None,
    };
    let reserved = store
        .router_mutation_record(&key)
        .expect("reserved vertex record");
    let err = store
        .transition_to_ordered_vertex_batch(
            &key,
            mutation_id,
            RouterMutationRequestIdentityV1::OrderedEdgeBatch {
                public_fingerprint,
                public_item_count: 1,
            },
            Default::default(),
            Default::default(),
            target.clone(),
        )
        .expect_err("wrong vertex identity family must be rejected");
    assert_eq!(
        err,
        RouterError::InvalidArgument(
            "ordered vertex batch transition requires an OrderedVertexBatch request identity"
                .into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("vertex record after rejected admission"),
        reserved
    );
    let err = store
        .transition_to_ordered_vertex_batch(
            &key,
            mutation_id,
            RouterMutationRequestIdentityV1::OrderedVertexBatch {
                public_fingerprint,
                public_item_count: 2,
            },
            Default::default(),
            Default::default(),
            target.clone(),
        )
        .expect_err("mismatched vertex item count must be rejected");
    assert_eq!(
        err,
        RouterError::InvalidArgument(
            "ordered public vertex item count does not match Graph request".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("vertex record after rejected count admission"),
        reserved
    );
    store
        .transition_to_ordered_vertex_batch(
            &key,
            mutation_id,
            RouterMutationRequestIdentityV1::OrderedVertexBatch {
                public_fingerprint,
                public_item_count: 1,
            },
            Default::default(),
            Default::default(),
            target,
        )
        .expect("vertex transition");

    let record = store.router_mutation_record(&key).expect("vertex record");
    assert_eq!(
        record.as_v1().request_identity,
        RouterMutationRequestIdentityV1::OrderedVertexBatch {
            public_fingerprint,
            public_item_count: 1,
        }
    );

    let receipt = GraphOrderedVertexBatchReceiptV1 {
        logical_vertex_count: 1,
        emitted_delta_first_seq: None,
        emitted_delta_last_seq: None,
        hot_forward_vertices: gleaph_graph_kernel::federation::LocalVertexIds::new(),
        allocated_vertex_ids: vec![7.into()].into(),
    };
    store
        .record_ordered_vertex_batch_canonical_committed(
            &key,
            mutation_id,
            graph_fingerprint,
            receipt.clone(),
        )
        .expect("vertex canonical completion");

    let before = store
        .router_mutation_record(&key)
        .expect("canonical record");
    let wrong_pending_fingerprint = {
        let mut fingerprint = graph_fingerprint;
        fingerprint[0] ^= 1;
        fingerprint
    };
    let err = store
        .record_ordered_vertex_batch_projection_pending(
            &key,
            mutation_id,
            wrong_pending_fingerprint,
        )
        .expect_err(
            "a different vertex Graph fingerprint must be rejected before projection pending",
        );
    assert_eq!(
        err,
        RouterError::Conflict(
            "Graph request fingerprint mismatch at ordered vertex projection pending".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("vertex record after projection-pending fingerprint rejection"),
        before,
        "a rejected vertex projection-pending fingerprint must leave the durable record unchanged"
    );
    let err = store
        .record_ordered_vertex_batch_projection_advanced(
            &key,
            mutation_id,
            graph_fingerprint,
            gleaph_graph_kernel::plan_exec::MutationTokenShard {
                shard_id: ShardId::new(0),
                label_stats_seq: None,
            },
        )
        .expect_err("out-of-order projection advancement must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered vertex projection advancement conflicts with persisted progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("record after rejection"),
        before,
        "rejected phase transition must leave the durable record unchanged"
    );

    store
        .record_ordered_vertex_batch_projection_pending(&key, mutation_id, graph_fingerprint)
        .expect("vertex projection pending");
    let projection_pending = store
        .router_mutation_record(&key)
        .expect("vertex projection-pending record");
    store
        .record_ordered_vertex_batch_projection_pending(&key, mutation_id, graph_fingerprint)
        .expect("idempotent vertex projection pending");
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("vertex record after projection-pending replay"),
        projection_pending,
        "an exact vertex projection-pending replay must leave the durable record unchanged"
    );
    let before_projection_advanced = projection_pending;
    let watermark = gleaph_graph_kernel::plan_exec::MutationTokenShard {
        shard_id: ShardId::new(0),
        label_stats_seq: None,
    };
    let wrong_shard_watermark = gleaph_graph_kernel::plan_exec::MutationTokenShard {
        shard_id: ShardId::new(1),
        label_stats_seq: None,
    };
    let err = store
        .record_ordered_vertex_batch_projection_advanced(
            &key,
            mutation_id,
            graph_fingerprint,
            wrong_shard_watermark,
        )
        .expect_err("a vertex watermark for another shard must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered vertex projection watermark targets a different shard".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("vertex record after wrong-shard rejection"),
        before_projection_advanced,
        "a rejected vertex projection watermark must leave the durable record unchanged"
    );
    let wrong_projection_fingerprint = {
        let mut fingerprint = graph_fingerprint;
        fingerprint[0] ^= 1;
        fingerprint
    };
    let err = store
        .record_ordered_vertex_batch_projection_advanced(
            &key,
            mutation_id,
            wrong_projection_fingerprint,
            watermark.clone(),
        )
        .expect_err("a different vertex Graph fingerprint must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "Graph request fingerprint mismatch at ordered vertex projection advancement".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("vertex record after projection fingerprint rejection"),
        before_projection_advanced,
        "a rejected vertex projection fingerprint must leave the durable record unchanged"
    );
    store
        .record_ordered_vertex_batch_projection_advanced(
            &key,
            mutation_id,
            graph_fingerprint,
            watermark.clone(),
        )
        .expect("vertex projection advanced");
    let projection_advanced = store
        .router_mutation_record(&key)
        .expect("vertex projection-advanced record");
    store
        .record_ordered_vertex_batch_projection_advanced(
            &key,
            mutation_id,
            graph_fingerprint,
            watermark.clone(),
        )
        .expect("idempotent vertex projection advancement");
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("vertex record after projection-advanced replay"),
        projection_advanced,
        "an exact vertex projection-advanced replay must leave the durable record unchanged"
    );
    let conflicting_watermark = gleaph_graph_kernel::plan_exec::MutationTokenShard {
        shard_id: ShardId::new(0),
        label_stats_seq: Some(1.into()),
    };
    let err = store
        .record_ordered_vertex_batch_projection_advanced(
            &key,
            mutation_id,
            graph_fingerprint,
            conflicting_watermark,
        )
        .expect_err("a different vertex projection watermark must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered vertex projection advancement conflicts with persisted progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("vertex record after projection watermark conflict"),
        projection_advanced,
        "a conflicting vertex projection watermark must leave the durable record unchanged"
    );
    let err = store
        .record_ordered_vertex_batch_projection_pending(&key, mutation_id, graph_fingerprint)
        .expect_err("vertex projection pending after advancement must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered vertex projection pending conflicts with persisted progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("vertex record after projection-pending progress conflict"),
        projection_advanced,
        "a vertex projection-pending progress conflict must leave the durable record unchanged"
    );
    let before_retirement_pending = store
        .router_mutation_record(&key)
        .expect("projected vertex record");
    let err = store
        .record_ordered_vertex_batch_retired(&key, mutation_id, graph_fingerprint, receipt.clone())
        .expect_err("vertex retirement completion before RetirementPending must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered vertex retirement completion requires RetirementPending progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("vertex record after premature retirement completion"),
        before_retirement_pending,
        "premature vertex retirement completion must leave the durable record unchanged"
    );
    store
        .record_ordered_vertex_batch_retirement_pending(&key, mutation_id, graph_fingerprint)
        .expect("vertex retirement pending");
    let retirement_pending = store
        .router_mutation_record(&key)
        .expect("vertex retirement-pending record");
    store
        .record_ordered_vertex_batch_retirement_pending(&key, mutation_id, graph_fingerprint)
        .expect("idempotent vertex retirement-pending replay");
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("vertex record after retirement-pending replay"),
        retirement_pending,
        "exact vertex retirement-pending replay must leave the durable record unchanged"
    );
    let mut mismatched_pending_receipt = receipt.clone();
    mismatched_pending_receipt.allocated_vertex_ids = vec![8.into()].into();
    mismatched_pending_receipt
        .validate()
        .expect("mismatched pending vertex receipt remains valid");
    let err = store
        .record_ordered_vertex_batch_retired(
            &key,
            mutation_id,
            graph_fingerprint,
            mismatched_pending_receipt,
        )
        .expect_err("different vertex receipt at RetirementPending must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered vertex retirement completion requires RetirementPending progress".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("vertex record after pending receipt rejection"),
        retirement_pending,
        "rejected pending vertex receipt must leave the durable record unchanged"
    );
    store
        .record_ordered_vertex_batch_retired(&key, mutation_id, graph_fingerprint, receipt.clone())
        .expect("vertex retirement complete");

    let record = store
        .router_mutation_record(&key)
        .expect("completed vertex record");
    assert!(matches!(
        record.payload(),
        RouterMutationPayloadV1::CompletedOrderedVertexBatch {
            graph_request_fingerprint: persisted_graph_fingerprint,
            receipt: persisted,
            projection_watermark,
        } if persisted_graph_fingerprint == &graph_fingerprint
            && persisted == &receipt
            && projection_watermark == &watermark
    ));
    assert_eq!(record.as_v1().completed_row_count, Some(1));
    let mismatched_graph_fingerprint = {
        let mut fingerprint = graph_fingerprint;
        fingerprint[0] ^= 1;
        fingerprint
    };
    let err = store
        .record_ordered_vertex_batch_retired(
            &key,
            mutation_id,
            mismatched_graph_fingerprint,
            receipt.clone(),
        )
        .expect_err("mismatched terminal vertex Graph fingerprint must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "Graph request fingerprint mismatch at ordered vertex retirement completion".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("vertex record after fingerprint rejection"),
        record,
        "mismatched terminal vertex fingerprint must leave the durable record unchanged"
    );
    let mut mismatched_receipt = receipt.clone();
    mismatched_receipt.allocated_vertex_ids = vec![8.into()].into();
    mismatched_receipt
        .validate()
        .expect("mismatched vertex receipt remains valid");
    let err = store
        .record_ordered_vertex_batch_retired(
            &key,
            mutation_id,
            graph_fingerprint,
            mismatched_receipt,
        )
        .expect_err("mismatched terminal vertex receipt must be rejected");
    assert_eq!(
        err,
        RouterError::Conflict(
            "ordered vertex retirement completion requires an ordered replay payload".into()
        )
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("vertex record after receipt rejection"),
        record,
        "mismatched terminal vertex receipt must leave the durable record unchanged"
    );
    store
        .record_ordered_vertex_batch_retired(&key, mutation_id, graph_fingerprint, receipt)
        .expect("idempotent vertex retirement completion");
    assert_eq!(
        store
            .router_mutation_record(&key)
            .expect("vertex record after terminal retirement replay"),
        record,
        "exact terminal vertex retirement replay must leave the durable record unchanged"
    );
}

// ADR 0029: eviction must retain non-terminal sagas (recovery targets) and only reclaim
// terminal ones; the old "not routing" rule wrongly stranded committed-but-unprojected federated
// mutations. A released session (here: past its lease) does not change that.
#[test]
fn release_retains_retryable_failure_until_its_later_terminal_completion() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    // Past the lease of the helper's sessions: every record below is released by its session.
    let now = MUTATION_SESSION_LEASE_NS + 1;
    // Non-terminal: canonical committed on its shard, projection not yet advanced.
    let pending = insert_mutation_record_with_shards(
        graph_principal(1),
        "pending",
        0,
        vec![shard_with(0, true, false)],
    );
    // Retryable: dispatched to its shard, outcome still unknown. It is not terminal, so it survives
    // its session's release. (One released before it reached any Graph would instead be ended as
    // abandoned: `the_sweep_abandons_a_pristine_released_record_and_leaves_a_dispatched_one`.)
    let failed = insert_mutation_record_with_shards(
        graph_principal(2),
        "failed",
        0,
        vec![shard_with(0, false, false)],
    );

    let result = store
        .admin_sweep_expired_client_mutation_keys_at(admin, None, 100, now)
        .expect("sweep");
    assert_eq!(result.removed, 0);
    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|m| {
        assert!(
            m.get(&pending).is_some(),
            "non-terminal saga must be retained as a recovery target"
        );
        let retryable = m.get(&failed).expect("retryable failure survives");
        assert!(!retryable.is_terminal());
        assert_eq!(retryable.as_v1().terminal_at_ns, None);
    });

    // A same-key retry (admitted past the lease as a replay of unfinished work) can later
    // complete; only then does the released record become evictable.
    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| {
        let mut record = m.get(&failed).expect("retryable record");
        record.as_v1_mut().completed_row_count = Some(0);
        // Discharged obligation, so this test measures release and not the retirement pin.
        record.mark_scalar_retirement_acked();
        record.mark_terminal_at_ns(now);
        m.insert(failed, record);
    });
    store
        .admin_sweep_expired_client_mutation_keys_at(admin, None, 100, now)
        .expect("sweep after terminal completion");
    assert!(ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|m| m.get(&failed).is_none()));
    assert!(ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|m| m.get(&pending).is_some()));
}

/// A terminal scalar record still owing a retirement is pinned; acknowledging it releases the pin.
///
/// This is the Router half of ADR 0137: the Graph journal entry stays `Active` (unreclaimable) until the
/// Router retires it, so evicting the record first would leave nobody able to retire it and the evidence would never be
/// reclaimed. The pin is therefore an obligation, exactly like the reservation/effect pins beside it.
#[test]
fn gc_pin_retains_a_terminal_scalar_record_until_its_retirement_is_acknowledged() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let now = 1_000;
    let key = test_mutation_key(
        Principal::from_slice(&[7; 29]),
        tenant_main_graph_id(),
        "scalar-retirement-pin",
    );
    let mut record = RouterMutationRecord::new(
        5.into(),
        now,
        crate::facade::stable::label_stats::test_fingerprint(b"fp"),
    );
    record.as_v1_mut().routing_in_progress = false;
    record.as_v1_mut().completed_row_count = Some(3);
    record.as_v1_mut().payload = RouterMutationPayloadV1::Scalar {
        shards: vec![RouterMutationShardV1::new(
            ShardId::new(0),
            Principal::from_slice(&[9; 29]),
            None,
        )],
        retirement: Some(crate::facade::stable::label_stats::ScalarRetirementOwed {
            graph_canister: Principal::from_slice(&[9; 29]),
            shard_id: ShardId::new(0),
            row_count: 3,
        }),
    };
    record.mark_terminal_at_ns(now);
    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|records| {
        records.insert(key, record);
    });

    let sweep_at = now + MUTATION_SESSION_LEASE_NS + 1;
    let removed = store.gc_expired_client_mutation_keys(sweep_at);
    assert!(
        store.router_mutation_record(&key).is_some(),
        "a record owing a retirement must survive the sweep (removed {removed})"
    );

    store
        .mark_scalar_retirement_acked(&key, 5.into())
        .expect("acknowledge the retirement");
    store.gc_expired_client_mutation_keys(sweep_at);
    assert!(
        store.router_mutation_record(&key).is_none(),
        "once acknowledged, the record ages out like any other terminal one"
    );
}

/// The in-doubt view owns the whole decision, so each entry is tested here rather than through a caller.
mod in_doubt_view {
    use super::*;
    use crate::facade::store::{InDoubt, InDoubtResolution, InDoubtView, UNRESOLVED_AFTER_NS};

    fn key(name: &str) -> ClientMutationKey {
        test_mutation_key(
            Principal::from_slice(&[3; 29]),
            tenant_main_graph_id(),
            name,
        )
    }

    /// A scalar record with no dispatch envelope: nothing was sent, so nothing is in doubt.
    fn unsent_record(created_at_ns: u64) -> RouterMutationRecord {
        let mut record = RouterMutationRecord::new(
            7.into(),
            created_at_ns,
            crate::facade::stable::label_stats::test_fingerprint(b"fp"),
        );
        record.as_v1_mut().routing_in_progress = false;
        record
    }

    /// A record that reached a terminal verdict without ever capturing an outcome: terminal, owing nothing.
    fn settled_record(created_at_ns: u64) -> RouterMutationRecord {
        let mut record = unsent_record(created_at_ns);
        record.as_v1_mut().terminal_failure = Some("failed before dispatch".into());
        record.mark_terminal_at_ns(created_at_ns);
        record
    }

    fn install(key: ClientMutationKey, record: RouterMutationRecord) {
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|records| {
            records.insert(key, record);
        });
    }

    #[test]
    fn classify_reports_each_state_once() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "tenant.main");

        let fresh = unsent_record(1_000);
        assert_eq!(
            InDoubtView::new(&store, 1_100).classify(&fresh),
            InDoubt::Converging,
            "a record with no progress yet is the recovery driver's work"
        );

        let settled = settled_record(1_000);
        assert_eq!(
            InDoubtView::new(&store, 1_100).classify(&settled),
            InDoubt::Settled,
            "terminal with no stateable receipt owes nothing"
        );

        let mut owing = unsent_record(1_000);
        owing.as_v1_mut().completed_row_count = Some(2);
        owing.as_v1_mut().payload = RouterMutationPayloadV1::Scalar {
            shards: vec![RouterMutationShardV1::new(
                ShardId::new(0),
                Principal::from_slice(&[4; 29]),
                None,
            )],
            retirement: Some(crate::facade::stable::label_stats::ScalarRetirementOwed {
                graph_canister: Principal::from_slice(&[4; 29]),
                shard_id: ShardId::new(0),
                row_count: 2,
            }),
        };
        owing.mark_terminal_at_ns(1_000);
        assert_eq!(
            InDoubtView::new(&store, 1_100).classify(&owing),
            InDoubt::AwaitingRetirement,
            "a terminal record that still owes its retirement converges without an operator"
        );

        let stale = unsent_record(1_000);
        assert_eq!(
            InDoubtView::new(&store, 1_000 + UNRESOLVED_AFTER_NS).classify(&stale),
            InDoubt::Unresolved {
                idle_ns: UNRESOLVED_AFTER_NS
            },
            "no progress past the reporting threshold needs an operator"
        );
    }

    #[test]
    fn next_action_only_speaks_for_states_that_need_it() {
        assert_eq!(InDoubt::Settled.next_action(), None);
        assert_eq!(InDoubt::Converging.next_action(), None);
        assert!(InDoubt::AwaitingRetirement.next_action().is_some());
        assert!(
            InDoubt::Unresolved { idle_ns: 1 }
                .next_action()
                .expect("operator guidance")
                .contains("resolve_in_doubt_mutation")
        );
    }

    #[test]
    fn scan_lists_only_unresolved_records_and_pages() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "tenant.main");

        install(key("a-settled"), settled_record(1_000));
        install(key("b-stale"), unsent_record(1_000));
        install(key("c-fresh"), unsent_record(9_999_999_999_999));

        let late = InDoubtView::new(&store, 1_000 + UNRESOLVED_AFTER_NS + 1);
        let (found, last, scanned) = late.scan(None, 100);
        assert_eq!(scanned, 3, "the scan walks the whole page it was given");
        assert_eq!(found.len(), 1, "only the unresolved record is listed");
        assert_eq!(found[0].0, key("b-stale"));
        assert_eq!(found[0].1, UNRESOLVED_AFTER_NS + 1);
        assert!(last.is_some(), "a paging cursor is returned");

        let (first_page, cursor, _) = late.scan(None, 1);
        assert!(first_page.is_empty(), "the first key in order is settled");
        let (second_page, _, _) = late.scan(cursor.as_ref(), 1);
        assert_eq!(second_page.len(), 1, "paging reaches the unresolved record");
    }

    #[test]
    fn resolve_records_the_decision_and_releases_the_key() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "tenant.main");
        let key = key("to-resolve");
        install(key, unsent_record(1_000));

        let late = InDoubtView::new(&store, 1_000 + UNRESOLVED_AFTER_NS + 1);
        assert_eq!(
            late.resolve(&key, InDoubtResolution::AbortInDoubt),
            Ok(7.into()),
            "the view answers which mutation it resolved"
        );
        let resolved = store.router_mutation_record(&key).expect("record retained");
        assert!(
            resolved.is_terminal(),
            "the decision makes the record terminal"
        );
        assert!(
            resolved
                .as_v1()
                .terminal_failure
                .as_deref()
                .is_some_and(|reason| reason.contains("in-doubt")),
            "the decision is durable and says what it was"
        );
        assert_eq!(
            late.classify(&resolved),
            InDoubt::Settled,
            "a resolved mutation is no longer in doubt"
        );
    }

    #[test]
    fn resolve_refuses_a_mutation_that_is_not_unresolved() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "tenant.main");
        let key = key("still-converging");
        install(key, unsent_record(1_000));

        let fresh = InDoubtView::new(&store, 1_100);
        assert_eq!(
            fresh.resolve(&key, InDoubtResolution::AbortInDoubt),
            Err(RouterError::Conflict(
                "mutation has no unresolved outcome to abort".into()
            )),
            "aborting a converging mutation would risk the late-commit race"
        );
        let unknown = test_mutation_key(
            Principal::from_slice(&[3; 29]),
            tenant_main_graph_id(),
            "unknown",
        );
        assert_eq!(
            InDoubtView::new(&store, 1_100).resolve(&unknown, InDoubtResolution::AbortInDoubt),
            Err(RouterError::NotFound(
                "mutation request is not known".into()
            ))
        );
    }
}

// ADR 0029: an unexpired routing lease blocks a concurrent owner, but a lease past
// ROUTING_LEASE_TTL_NS is reclaimable (the previous owner trapped before persisting an
// envelope, so no canonical write happened and reclaiming is safe).
#[test]
fn expired_routing_lease_is_reclaimable_by_retry() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let caller = graph_principal(42);

    let first = store
        .reserve_mutation_id_for_client_key_at(
            test_mutation_key(caller, tenant_main_graph_id(), "k"),
            crate::facade::stable::label_stats::test_fingerprint(b"a"),
            0,
        )
        .expect("first owner");
    assert!(first.routing_owner);

    assert_eq!(
        store.reserve_mutation_id_for_client_key_at(
            test_mutation_key(caller, tenant_main_graph_id(), "k"),
            crate::facade::stable::label_stats::test_fingerprint(b"a"),
            ROUTING_LEASE_TTL_NS,
        ),
        Err(RouterError::Conflict(
            "mutation request is already in progress; retry later".into()
        )),
        "an unexpired routing lease must block a concurrent owner"
    );

    let reclaimed = store
        .reserve_mutation_id_for_client_key_at(
            test_mutation_key(caller, tenant_main_graph_id(), "k"),
            crate::facade::stable::label_stats::test_fingerprint(b"a"),
            ROUTING_LEASE_TTL_NS + 1,
        )
        .expect("reclaim expired lease");
    assert_eq!(reclaimed.mutation_id, first.mutation_id);
    assert!(reclaimed.routing_owner);
}

// ADR 0030: a terminally-failed mutation is irreversible — a same-key retry must return
// the stored terminal error verbatim instead of re-routing. Try runs after the dispatch envelope is
// recorded, so the cancelable state is "envelope present + no committed canonical shard", and only a
// new client key may attempt the work again.
#[test]
fn terminally_failed_mutation_blocks_same_key_retry() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let caller = graph_principal(7);

    // Uncommitted dispatch: a durable envelope exists but no shard's canonical write committed.
    // `insert_mutation_record_with_shards` uses mutation_id 1 and `fp` as the fingerprint.
    let key = insert_mutation_record_with_shards(caller, "k", 0, vec![shard_with(0, false, false)]);
    assert!(
        store.terminally_fail_uncommitted_dispatch(
            &key,
            1.into(),
            "uniqueness reclaim cancelled".into()
        ),
        "an uncommitted-dispatch record can be terminal-ized"
    );
    // Idempotent: a sibling reservation of the same already-failed mutation is still cancelable.
    assert!(
        store.terminally_fail_uncommitted_dispatch(&key, 1.into(), "other".into()),
        "already-terminal mutation reports cancelable (idempotent)"
    );

    // Same key + same fingerprint, within TTL: the stored terminal error is returned, not a retry.
    assert_eq!(
        store.reserve_mutation_id_for_client_key_at(
            test_mutation_key(caller, tenant_main_graph_id(), "k"),
            crate::facade::stable::label_stats::test_fingerprint(b"fp"),
            1,
        ),
        Err(RouterError::Conflict("uniqueness reclaim cancelled".into())),
        "a terminally-failed mutation must not be re-dispatched under the same key"
    );
}

// ADR 0030: terminal-ization is fenced on the uncommitted-dispatch predicate + mutation_id.
// A re-routed (`Routing`) mutation, one whose canonical write completed on a shard, an id mismatch
// (recycled key), or a missing record must all be refused so the reconciler holds.
#[test]
fn terminal_failure_is_refused_unless_uncommitted_dispatch() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    // Routing: a retry reclaimed the key and is re-dispatching.
    let routing = insert_mutation_record(graph_principal(1), "routing", 0, true);
    assert!(
        !store.terminally_fail_uncommitted_dispatch(&routing, 1.into(), "late cancel".into()),
        "a Routing mutation must not be terminal-ized"
    );

    // Canonical-committed: a shard's canonical write committed, so the value may be live.
    let committed = insert_mutation_record_with_shards(
        graph_principal(2),
        "committed",
        0,
        vec![shard_with(0, true, false)],
    );
    assert!(
        !store.terminally_fail_uncommitted_dispatch(&committed, 1.into(), "late cancel".into()),
        "a mutation with a completed canonical shard must not be terminal-ized"
    );

    // Mutation-id mismatch: a recycled client key must not be terminal-ized by another mutation.
    let uncommitted = insert_mutation_record_with_shards(
        graph_principal(3),
        "uncommitted",
        0,
        vec![shard_with(0, false, false)],
    );
    assert!(
        !store.terminally_fail_uncommitted_dispatch(&uncommitted, 999.into(), "wrong id".into()),
        "an id mismatch must be refused"
    );
    assert!(
        store.terminally_fail_uncommitted_dispatch(&uncommitted, 1.into(), "right id".into()),
        "the matching id is eligible"
    );

    // Missing record: nothing to flip.
    let missing = test_mutation_key(graph_principal(4), tenant_main_graph_id(), "gone");
    assert!(!store.terminally_fail_uncommitted_dispatch(&missing, 1.into(), "x".into()));
}

#[test]
fn terminal_failure_diagnostic_is_bounded_to_utf8_boundary() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    let uncommitted = insert_mutation_record_with_shards(
        graph_principal(5),
        "uncommitted",
        0,
        vec![shard_with(0, false, false)],
    );
    let diagnostic = format!(
        "a{}",
        "é".repeat(crate::facade::stable::label_stats::MAX_MUTATION_RECOVERY_DIAGNOSTIC_BYTES)
    );
    assert!(store.terminally_fail_uncommitted_dispatch(&uncommitted, 1.into(), diagnostic));
    let record = ROUTER_MUTATION_BY_CLIENT_KEY
        .with_borrow(|m| m.get(&uncommitted))
        .expect("terminal record");
    let terminal_failure = record.as_v1().terminal_failure.as_ref().expect("set");
    assert_eq!(
        terminal_failure.len(),
        crate::facade::stable::label_stats::MAX_MUTATION_RECOVERY_DIAGNOSTIC_BYTES - 1,
        "the byte bound must not split the final two-byte character"
    );
    assert!(terminal_failure.ends_with('é'));
}

// ADR 0030: the reverse index counts a mutation's non-terminal reservations — fresh inserts
// at Try bump it (creating the row, pinned to the owning client key), each FreshlyCommitted/Cancel
// release decrements, and the row (and pin) only vanishes at zero. A unique high mutation_id keeps
// the global-keyed reverse index isolated from records using the default test id.
#[test]
fn reservation_slot_count_increments_and_releases_to_zero() {
    let store = RouterStore::new();
    let caller = graph_principal(71);
    let mid: u64 = 9_100_001;
    let key = test_mutation_key(caller, GraphId::from_raw(71), "rk-count");

    // A fresh count of zero (a pure idempotent replay) creates no row and pins nothing.
    store.apply_reservation_slots(mid.into(), &key, 0);
    assert!(store.reservation_index_client_key(mid.into()).is_none());

    // Two fresh inserts then one more accumulate to three, pinned to `key`.
    store.apply_reservation_slots(mid.into(), &key, 2);
    store.apply_reservation_slots(mid.into(), &key, 1);
    assert_eq!(store.reservation_index_client_key(mid.into()), Some(key));

    // The row survives until the third release drains the count to zero.
    store.release_reservation_slot(mid.into());
    store.release_reservation_slot(mid.into());
    assert_eq!(store.reservation_index_client_key(mid.into()), Some(key));
    store.release_reservation_slot(mid.into());
    assert!(store.reservation_index_client_key(mid.into()).is_none());
}

// ADR 0030: the GC pin is fail-closed. A release with no counted reservation is an
// under-count that could un-pin a still-referenced record, so it traps (rolling back the offending
// Confirm/Cancel) rather than masking the inconsistency with a no-op.
#[test]
#[should_panic(expected = "no reverse index row")]
fn reservation_slot_release_without_count_traps() {
    let store = RouterStore::new();
    store.release_reservation_slot(9_150_001.into());
}

// ADR 0030: a `mutation_id` maps to exactly one client key; a bump that finds a row owned by
// a different key is corruption and must trap, not silently re-pin under the wrong owner.
#[test]
#[should_panic(expected = "owned by a different client key")]
fn reservation_slot_apply_rejects_mismatched_owner() {
    let store = RouterStore::new();
    let mid: u64 = 9_160_001;
    let first = test_mutation_key(graph_principal(74), GraphId::from_raw(74), "rk-a");
    let second = test_mutation_key(graph_principal(75), GraphId::from_raw(75), "rk-b");
    store.apply_reservation_slots(mid.into(), &first, 1);
    store.apply_reservation_slots(mid.into(), &second, 1);
}

// ADR 0030: the count-overflow guard is a read-only preflight that runs before any
// reservation is written, so a Try that would overflow `u32` is rejected with nothing mutated.
#[test]
fn reservation_slot_overflow_preflight_rejects_before_apply() {
    let store = RouterStore::new();
    let caller = graph_principal(72);
    let mid: u64 = 9_200_001;
    let key = test_mutation_key(caller, GraphId::from_raw(72), "rk-of");

    // Drive the count to one below the ceiling (apply saturates; the test needs no preflight).
    store.apply_reservation_slots(mid.into(), &key, u32::MAX - 1);

    // One more fits exactly; five would overflow and is refused.
    assert!(store.preflight_reservation_slots(mid.into(), 1).is_ok());
    assert!(matches!(
        store.preflight_reservation_slots(mid.into(), 5),
        Err(RouterError::Internal(_))
    ));
    // The refused preflight mutated nothing: the owning key is unchanged.
    assert_eq!(store.reservation_index_client_key(mid.into()), Some(key));
}

// ADR 0030: a terminal, past-TTL record stays GC-pinned while it still owns a non-terminal
// reservation (the reclaim reconciler needs it for a terminal-failure decision), and is evicted —
// along with its reverse row — only once that last reservation is released.
#[test]
fn gc_pin_retains_terminal_record_until_reservation_released() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    // Past the lease of the helper's session: the record is released.
    let now = MUTATION_SESSION_LEASE_NS + 1;
    let caller = graph_principal(73);
    let mid: u64 = 9_300_001;
    let key = test_mutation_key(caller, tenant_main_graph_id(), "rk-gc");

    // Terminal (Failed: no envelope, no canonical write) and well past the TTL window.
    let mut record = RouterMutationRecord::new(
        mid.into(),
        0,
        crate::facade::stable::label_stats::test_fingerprint(b"fp"),
    );
    record.as_v1_mut().routing_in_progress = false;
    record.as_v1_mut().terminal_failure = Some("permanent".into());
    record.mark_terminal_at_ns(0);
    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| m.insert(key, record));
    assert!(
        store
            .router_mutation_record(&key)
            .expect("record")
            .is_terminal()
    );

    // Pin it: a non-terminal reservation still depends on this record.
    store.apply_reservation_slots(mid.into(), &key, 1);
    store
        .admin_sweep_expired_client_mutation_keys_at(admin, None, 100_000, now)
        .expect("sweep");
    assert!(
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|m| m.get(&key).is_some()),
        "a pinned terminal record must survive TTL GC"
    );
    assert!(store.reservation_index_client_key(mid.into()).is_some());

    // Release the last reservation; the reverse row goes immediately, and GC may now reclaim the
    // record (and idempotently the reverse row) together.
    store.release_reservation_slot(mid.into());
    assert!(store.reservation_index_client_key(mid.into()).is_none());
    store
        .admin_sweep_expired_client_mutation_keys_at(admin, None, 100_000, now)
        .expect("sweep");
    assert!(
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|m| m.get(&key).is_none()),
        "an unpinned terminal record past TTL must be evicted"
    );
    assert!(store.reservation_index_client_key(mid.into()).is_none());
}

// ADR 0030: a terminal, past-TTL record with no reservation (e.g. a constrained DELETE's
// Release, or an orphan) still stays GC-pinned while a pending unique-effect discovery row remains —
// Driver 2 reads this record's completion state before it removes the row — and is evicted only once
// the last pending row is gone.
#[test]
fn gc_pin_retains_terminal_record_until_pending_effect_removed() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    // Past the lease of the helper's session: the record is released.
    let now = MUTATION_SESSION_LEASE_NS + 1;
    let caller = graph_principal(74);
    let mid: u64 = 9_300_101;
    let shard = ShardId::new(0);
    let key = test_mutation_key(caller, tenant_main_graph_id(), "rk-pe");

    // Terminal (Failed: no envelope, no canonical write) and well past the TTL window.
    let mut record = RouterMutationRecord::new(
        mid.into(),
        0,
        crate::facade::stable::label_stats::test_fingerprint(b"fp"),
    );
    record.as_v1_mut().routing_in_progress = false;
    record.as_v1_mut().terminal_failure = Some("permanent".into());
    record.mark_terminal_at_ns(0);
    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|m| m.insert(key, record));

    // Pin it via a pending-effect row (no reservation reverse-row exists for this mutation).
    store.register_pending_unique_effect(tenant_main_graph_id(), mid.into(), shard, caller, key);
    assert!(store.reservation_index_client_key(mid.into()).is_none());
    store
        .admin_sweep_expired_client_mutation_keys_at(admin, None, 100_000, now)
        .expect("sweep");
    assert!(
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|m| m.get(&key).is_some()),
        "a terminal record with a pending-effect row must survive TTL GC"
    );

    // Remove the last pending row; the record may now be reclaimed.
    crate::facade::stable::unique_effect_pending::remove(tenant_main_graph_id(), mid.into(), shard);
    store
        .admin_sweep_expired_client_mutation_keys_at(admin, None, 100_000, now)
        .expect("sweep");
    assert!(
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|m| m.get(&key).is_none()),
        "a terminal record past TTL with no pending row must be evicted"
    );
}

// ADR 0029: the recovery driver's scan returns only sagas it can safely converge —
// non-terminal records that already have a persisted dispatch envelope (shards) and are not
// held by an active routing lease.
#[test]
fn scan_recoverable_selects_only_nonterminal_with_envelope() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    insert_mutation_record(graph_principal(1), "routing", 0, true);
    insert_mutation_record(graph_principal(2), "failed", 0, false);
    let pending = insert_mutation_record_with_shards(
        graph_principal(3),
        "pending",
        0,
        vec![shard_with(0, true, false)],
    );
    insert_mutation_record_with_shards(
        graph_principal(4),
        "done",
        0,
        vec![shard_with(0, true, true)],
    );

    let (keys, _last, scanned) = store.scan_recoverable_mutations(None, 100);
    assert_eq!(scanned, 4);
    assert_eq!(
        keys.len(),
        1,
        "only the committed-but-unprojected saga is recoverable"
    );
    assert!(keys.contains(&pending));
}

// ADR 0029: recovery diagnostics attach to every non-terminal state, including retryable
// failure, remain bounded for public status sizing, and never resurrect an irreversible terminal
// record.
#[test]
fn record_last_error_bounds_live_diagnostics_and_skips_terminal() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    let pending = insert_mutation_record_with_shards(
        graph_principal(1),
        "pending",
        0,
        vec![shard_with(0, true, false)],
    );
    store.record_router_mutation_last_error(&pending, "boom".into());
    let live = ROUTER_MUTATION_BY_CLIENT_KEY
        .with_borrow(|m| m.get(&pending))
        .expect("record");
    assert_eq!(live.as_v1().last_error.as_deref(), Some("boom"));

    let failed = insert_mutation_record(graph_principal(2), "failed", 0, false);
    store.record_router_mutation_last_error(
        &failed,
        format!(
            "a{}",
            "é".repeat(crate::facade::stable::label_stats::MAX_MUTATION_RECOVERY_DIAGNOSTIC_BYTES)
        ),
    );
    let retryable = ROUTER_MUTATION_BY_CLIENT_KEY
        .with_borrow(|m| m.get(&failed))
        .expect("record");
    assert!(!retryable.is_terminal());
    assert_eq!(
        retryable.as_v1().last_error.as_ref().unwrap().len(),
        crate::facade::stable::label_stats::MAX_MUTATION_RECOVERY_DIAGNOSTIC_BYTES - 1,
        "the byte bound must not split the final two-byte character"
    );
    assert!(
        retryable
            .as_v1()
            .last_error
            .as_ref()
            .unwrap()
            .ends_with('é')
    );

    let terminal = insert_mutation_record_with_shards(
        graph_principal(3),
        "terminal",
        0,
        vec![shard_with(0, false, false)],
    );
    assert!(store.terminally_fail_uncommitted_dispatch(&terminal, 1.into(), "permanent".into()));
    store.record_router_mutation_last_error(&terminal, "ignored".into());
    let terminal = ROUTER_MUTATION_BY_CLIENT_KEY
        .with_borrow(|m| m.get(&terminal))
        .expect("terminal record");
    assert!(
        terminal.as_v1().last_error.is_none(),
        "a terminal record must not record a recovery diagnostic"
    );
}

#[test]
fn sweep_removes_expired_but_keeps_fresh_and_in_progress() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    // Inside every session's lease: only acknowledgement releases a record here.
    let now = 1_000;
    let expired = insert_completed_mutation_record(graph_principal(1), "expired", 0);
    acknowledge_through(&store, graph_principal(1), expired, now);
    let fresh = insert_completed_mutation_record(graph_principal(2), "fresh", now);
    // Released by its session but still actively routing: must not be yanked.
    let expired_in_progress = insert_mutation_record(graph_principal(3), "stuck", 0, true);
    acknowledge_through(&store, graph_principal(3), expired_in_progress, now);
    assert_eq!(mutation_journal_len(), 3);

    let result = store
        .admin_sweep_expired_client_mutation_keys_at(admin, None, 100, now)
        .expect("sweep");
    assert_eq!(result.scanned, 3);
    assert_eq!(result.removed, 1);
    assert!(result.done);
    assert!(result.next_cursor.is_none());

    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|m| {
        assert!(
            m.get(&expired).is_none(),
            "acknowledged record must be evicted"
        );
        assert!(
            m.get(&fresh).is_some(),
            "unacknowledged record inside its lease must be retained"
        );
        assert!(
            m.get(&expired_in_progress).is_some(),
            "in-progress reservation must never be yanked"
        );
    });
}

#[test]
fn sweep_paginates_with_cursor_until_done() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    // Past the lease of the helper's sessions: every record is released.
    let now = MUTATION_SESSION_LEASE_NS + 1;
    for i in 0..5u8 {
        insert_completed_mutation_record(graph_principal(100 + i), "expired", 0);
    }
    assert_eq!(mutation_journal_len(), 5);

    // Budgeted slices must collectively scan the whole keyspace and evict all
    // expired records (bounded growth guarantee).
    let mut cursor = None;
    let mut total_scanned = 0u32;
    let mut total_removed = 0u32;
    loop {
        let result = store
            .admin_sweep_expired_client_mutation_keys_at(admin, cursor, 2, now)
            .expect("sweep step");
        total_scanned += result.scanned;
        total_removed += result.removed;
        if result.done {
            break;
        }
        cursor = result.next_cursor;
        assert!(cursor.is_some(), "non-done step must yield a resume cursor");
    }
    assert_eq!(total_scanned, 5);
    assert_eq!(total_removed, 5);
    assert_eq!(mutation_journal_len(), 0, "journal must be fully bounded");
}

#[test]
fn sweep_requires_admin_and_nonzero_budget() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");

    let non_admin = graph_principal(7);
    assert_eq!(
        store.admin_sweep_expired_client_mutation_keys_at(non_admin, None, 10, 0),
        Err(RouterError::NotAuthorized)
    );
    assert_eq!(
        store.admin_sweep_expired_client_mutation_keys_at(admin, None, 0, 0),
        Err(RouterError::InvalidArgument(
            "max_scan must be greater than zero".into()
        ))
    );
}

#[test]
fn client_mutation_key_blocks_concurrent_routing_owner() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let caller = graph_principal(42);
    let key = test_mutation_key(caller, tenant_main_graph_id(), "client-key-1");

    let first = store
        .reserve_mutation_id_for_client_key(
            test_mutation_key(caller, tenant_main_graph_id(), "client-key-1"),
            crate::facade::stable::label_stats::test_fingerprint(b"a"),
        )
        .expect("first owner");
    // The session took the counter value before it; the first mutation takes the next.
    assert_eq!(first.mutation_id, key.session + 1);
    assert!(first.routing_owner);

    assert_eq!(
        store.reserve_mutation_id_for_client_key(
            test_mutation_key(caller, tenant_main_graph_id(), "client-key-1"),
            crate::facade::stable::label_stats::test_fingerprint(b"a"),
        ),
        Err(RouterError::Conflict(
            "mutation request is already in progress; retry later".into()
        ))
    );

    store
        .record_router_mutation_shards(
            &key,
            first.mutation_id,
            ResolvedLabelTable::default(),
            ResolvedPropertyTable::default(),
            vec![RouterMutationShardV1::new(
                ShardId::new(0),
                graph_principal(1),
                None,
            )],
        )
        .expect("record envelope");
    let retry = store
        .reserve_mutation_id_for_client_key(
            test_mutation_key(caller, tenant_main_graph_id(), "client-key-1"),
            crate::facade::stable::label_stats::test_fingerprint(b"a"),
        )
        .expect("retry after envelope");
    assert_eq!(retry.mutation_id, first.mutation_id);
    assert!(!retry.routing_owner);
}

#[test]
fn abandoned_routing_reservation_preserves_id_and_allows_new_owner() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let caller = graph_principal(42);
    let key = test_mutation_key(caller, tenant_main_graph_id(), "client-key-1");

    let first = store
        .reserve_mutation_id_for_client_key(
            test_mutation_key(caller, tenant_main_graph_id(), "client-key-1"),
            crate::facade::stable::label_stats::test_fingerprint(b"a"),
        )
        .expect("first owner");
    // The session took the counter value before it; the first mutation takes the next.
    assert_eq!(first.mutation_id, key.session + 1);
    assert!(first.routing_owner);

    store
        .abandon_router_mutation_routing_reservation(&key, first.mutation_id)
        .expect("abandon reservation");
    let record = store.router_mutation_record(&key).expect("record");
    assert_eq!(record.as_v1().mutation_id, first.mutation_id);
    assert_eq!(
        record.as_v1().request_identity.request_fingerprint(),
        crate::facade::stable::label_stats::test_fingerprint(b"a")
    );
    assert!(!record.as_v1().routing_in_progress);

    let retry = store
        .reserve_mutation_id_for_client_key(
            test_mutation_key(caller, tenant_main_graph_id(), "client-key-1"),
            crate::facade::stable::label_stats::test_fingerprint(b"a"),
        )
        .expect("retry owner");
    assert_eq!(retry.mutation_id, first.mutation_id);
    assert!(retry.routing_owner);
}

#[test]
fn router_mutation_journal_tracks_shard_completion() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let caller = graph_principal(42);
    let key = test_mutation_key(caller, tenant_main_graph_id(), "client-key-1");
    let reservation = store
        .reserve_mutation_id_for_client_key(
            test_mutation_key(caller, tenant_main_graph_id(), "client-key-1"),
            crate::facade::stable::label_stats::test_fingerprint(b"a"),
        )
        .expect("mutation id");
    store
        .record_router_mutation_shards(
            &key,
            reservation.mutation_id,
            ResolvedLabelTable::default(),
            ResolvedPropertyTable::default(),
            vec![
                RouterMutationShardV1::new(ShardId::new(0), graph_principal(1), Some(vec![1])),
                RouterMutationShardV1::new(ShardId::new(1), graph_principal(2), None),
            ],
        )
        .expect("record shards");
    let record = store.router_mutation_record(&key).expect("record");
    assert_eq!(
        record.as_v1().resolved_labels,
        Some(ResolvedLabelTable::default())
    );
    assert_eq!(store.router_mutation_completed_row_count(&key), None);

    let id = record.as_v1().mutation_id;
    store
        .record_scalar_shard_progress(
            &key,
            id,
            ShardId::new(0),
            ScalarShardProgress::CanonicalCompleted(2),
        )
        .expect("complete shard 0");
    store
        .record_scalar_shard_progress(
            &key,
            id,
            ShardId::new(0),
            ScalarShardProgress::ProjectionAdvanced,
        )
        .expect("advance projection shard 0");
    assert_eq!(store.router_mutation_completed_row_count(&key), None);

    store
        .record_scalar_shard_progress(
            &key,
            id,
            ShardId::new(1),
            ScalarShardProgress::CanonicalCompleted(3),
        )
        .expect("complete shard 1");
    store
        .record_scalar_shard_progress(
            &key,
            id,
            ShardId::new(1),
            ScalarShardProgress::ProjectionAdvanced,
        )
        .expect("advance projection shard 1");
    assert_eq!(store.router_mutation_completed_row_count(&key), Some(5));

    // ADR 0025: once fully completed + projected, the heavy fields are dropped and
    // the final row count is pinned, so replay still returns Some(5) from a small record.
    let compacted = store.router_mutation_record(&key).expect("record");
    assert_eq!(compacted.as_v1().completed_row_count, Some(5));
    assert!(
        compacted.shards().unwrap_or_default().is_empty(),
        "shard fan-out must be dropped"
    );
    assert!(
        compacted.as_v1().resolved_labels.is_none()
            && compacted.as_v1().resolved_properties.is_none(),
        "resolved tables must be dropped after completion"
    );
}

#[test]
fn record_router_mutation_shards_is_idempotent_after_partial_completion() {
    use ic_stable_structures::Storable;
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let caller = graph_principal(42);
    let key = test_mutation_key(caller, tenant_main_graph_id(), "client-key-1");

    let id = store
        .reserve_mutation_id_for_client_key(
            test_mutation_key(caller, tenant_main_graph_id(), "client-key-1"),
            crate::facade::stable::label_stats::test_fingerprint(b"a"),
        )
        .expect("mutation id")
        .mutation_id;
    let shards = vec![
        RouterMutationShardV1::new(ShardId::new(0), graph_principal(1), Some(vec![1])),
        RouterMutationShardV1::new(ShardId::new(1), graph_principal(2), None),
    ];
    store
        .record_router_mutation_shards(
            &key,
            id,
            ResolvedLabelTable::default(),
            ResolvedPropertyTable::default(),
            shards.clone(),
        )
        .expect("record initial envelope");

    // Simulate the first shard completing before the saga retried.
    store
        .record_scalar_shard_progress(
            &key,
            id,
            ShardId::new(0),
            ScalarShardProgress::CanonicalCompleted(2),
        )
        .expect("complete shard 0");

    let saved = store
        .router_mutation_record(&key)
        .unwrap()
        .to_bytes()
        .into_owned();
    // A retry rebuilds the same envelope from the durable record. The writer must
    // accept it as idempotent, not conflict because the stored shard is completed.
    store
        .record_router_mutation_shards(
            &key,
            id,
            ResolvedLabelTable::default(),
            ResolvedPropertyTable::default(),
            shards,
        )
        .expect("retry with the same envelope is idempotent");

    let record = store.router_mutation_record(&key).expect("record");
    let stored_shards = record.shards().unwrap_or_default();
    assert_eq!(stored_shards.len(), 2);
    assert!(stored_shards[0].completed());
    assert_eq!(stored_shards[0].row_count(), 2);
    assert!(!stored_shards[1].completed());
    assert_eq!(record.to_bytes().as_ref(), saved);
    // A conflicting target must not overwrite already captured progress.
    assert_eq!(
        store.record_router_mutation_shards(
            &key,
            id,
            Default::default(),
            Default::default(),
            vec![
                RouterMutationShardV1::new(ShardId::new(0), graph_principal(9), Some(vec![1])),
                RouterMutationShardV1::new(ShardId::new(1), graph_principal(2), None),
            ],
        ),
        Err(RouterError::Conflict(
            "scalar shard writer requires a pristine Scalar payload".into()
        ))
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .unwrap()
            .to_bytes()
            .as_ref(),
        saved
    );
}

#[test]
fn scalar_preparation_writers_reject_invalid_owner_without_writes() {
    use crate::facade::stable::label_stats::RouterMutationRequestIdentityV1;
    use ic_stable_structures::Storable;
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let key = test_mutation_key(graph_principal(42), GraphId::from_raw(8), "prepare-owner");
    let wrong_id = RouterMutationRecord::new(
        42.into(),
        17,
        crate::facade::stable::label_stats::test_fingerprint(&[3]),
    );
    let mut failed = RouterMutationRecord::new(
        41.into(),
        17,
        crate::facade::stable::label_stats::test_fingerprint(&[3]),
    );
    failed.as_v1_mut().terminal_failure = Some("preparation refused".into());
    failed.mark_terminal_at_ns(29);
    let foreign = RouterMutationRecord::new_bulk_load(
        41.into(),
        17,
        BulkLoadCoordinatorV1::new(BulkLoadTargetV1 {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
        }),
    )
    .unwrap();
    let mut inconsistent = RouterMutationRecord::new(
        41.into(),
        17,
        crate::facade::stable::label_stats::test_fingerprint(&[3]),
    );
    inconsistent.as_v1_mut().request_identity = RouterMutationRequestIdentityV1::BulkLoadJob;

    for (record, detail) in [
        (None, "scalar mutation record is unavailable"),
        (Some(wrong_id), "scalar mutation identity changed"),
        (Some(failed), "preparation refused"),
        (
            Some(foreign),
            "mutation request belongs to a different mutation family",
        ),
        (
            Some(inconsistent),
            "mutation record request identity and payload families disagree",
        ),
    ] {
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|map| {
            if let Some(record) = record.clone() {
                map.insert(key, record);
            } else {
                map.remove(&key);
            }
        });
        let before = record.map(|record| record.to_bytes().into_owned());
        for operation in ["envelope", "completion", "release"] {
            let result = match operation {
                "envelope" => store.record_router_mutation_shards(
                    &key,
                    41.into(),
                    Default::default(),
                    Default::default(),
                    vec![RouterMutationShardV1::new(
                        ShardId::new(0),
                        graph_principal(1),
                        Some(vec![9]),
                    )],
                ),
                "completion" => store.record_router_mutation_completed_without_shards(
                    &key,
                    41.into(),
                    Default::default(),
                    Default::default(),
                    0,
                ),
                "release" => store.abandon_router_mutation_routing_reservation(&key, 41.into()),
                _ => unreachable!(),
            };
            assert_eq!(
                result,
                Err(RouterError::Conflict(detail.into())),
                "{operation}"
            );
            assert_eq!(
                store
                    .router_mutation_record(&key)
                    .map(|record| record.to_bytes().into_owned()),
                before,
                "{operation}: rejection must not change the current owner",
            );
        }
    }
}

#[test]
fn scalar_preparation_completion_and_release_are_idempotent() {
    use gleaph_graph_kernel::plan_exec::ResolvedProperty;
    use ic_stable_structures::Storable;
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    for count in [0, 7] {
        let key = test_mutation_key(
            graph_principal(42),
            GraphId::from_raw(8),
            &format!("prepare-{count}"),
        );
        let id = store
            .reserve_mutation_id_for_client_key(
                key,
                crate::facade::stable::label_stats::test_fingerprint(&[3]),
            )
            .unwrap()
            .mutation_id;
        let mut expected = store.router_mutation_record(&key).unwrap();
        expected.as_v1_mut().routing_in_progress = false;
        for _ in 0..2 {
            store
                .abandon_router_mutation_routing_reservation(&key, id)
                .unwrap();
            assert_eq!(
                store.router_mutation_record(&key).unwrap().to_bytes(),
                expected.to_bytes()
            );
        }
        let properties = ResolvedPropertyTable {
            properties: vec![ResolvedProperty {
                name: "score".into(),
                id: gleaph_graph_kernel::entry::PropertyId::from_raw(27),
            }],
        };
        store
            .record_router_mutation_completed_without_shards(
                &key,
                id,
                Default::default(),
                properties.clone(),
                count,
            )
            .unwrap();
        expected.as_v1_mut().resolved_labels = Some(Default::default());
        expected.as_v1_mut().resolved_properties = Some(properties.clone());
        expected.as_v1_mut().completed_row_count = Some(count);
        expected.mark_terminal_at_ns(0);
        assert_eq!(
            store.router_mutation_record(&key).unwrap().to_bytes(),
            expected.to_bytes()
        );
        // Retained terminal time must not be reset by a duplicate native callback.
        expected.as_v1_mut().terminal_at_ns = Some(123);
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|map| map.insert(key, expected.clone()));
        store
            .record_router_mutation_completed_without_shards(
                &key,
                id,
                Default::default(),
                properties.clone(),
                count,
            )
            .unwrap();
        store
            .abandon_router_mutation_routing_reservation(&key, id)
            .unwrap();
        assert_eq!(
            store.router_mutation_record(&key).unwrap().to_bytes(),
            expected.to_bytes()
        );
        for (id, properties, count, detail) in [
            (
                id + 1,
                properties.clone(),
                count,
                "scalar mutation identity changed",
            ),
            (
                id,
                properties.clone(),
                count + 1,
                "scalar completion writer requires a pristine Scalar payload",
            ),
            (
                id,
                Default::default(),
                count,
                "scalar completion writer requires a pristine Scalar payload",
            ),
        ] {
            assert_eq!(
                store.record_router_mutation_completed_without_shards(
                    &key,
                    id,
                    Default::default(),
                    properties,
                    count,
                ),
                Err(RouterError::Conflict(detail.into()))
            );
            assert_eq!(
                store.router_mutation_record(&key).unwrap().to_bytes(),
                expected.to_bytes()
            );
        }
        for (callback_id, detail) in [
            (id, "scalar shard writer requires a pristine Scalar payload"),
            (id + 1, "scalar mutation identity changed"),
        ] {
            assert_eq!(
                store.record_router_mutation_shards(
                    &key,
                    callback_id,
                    Default::default(),
                    properties.clone(),
                    vec![RouterMutationShardV1::new(
                        ShardId::new(0),
                        graph_principal(1),
                        None
                    )],
                ),
                Err(RouterError::Conflict(detail.into()))
            );
            assert_eq!(
                store.router_mutation_record(&key).unwrap().to_bytes(),
                expected.to_bytes()
            );
        }
        assert_eq!(
            store.abandon_router_mutation_routing_reservation(&key, id + 1),
            Err(RouterError::Conflict(
                "scalar mutation identity changed".into()
            ))
        );
        assert_eq!(
            store.router_mutation_record(&key).unwrap().to_bytes(),
            expected.to_bytes()
        );
    }
}

#[test]
fn scalar_shard_progress_is_monotonic() {
    use ic_stable_structures::Storable;
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let caller = graph_principal(42);
    for count in [0, 2] {
        let name = format!("monotonic-{count}");
        let key = test_mutation_key(caller, tenant_main_graph_id(), &name);
        let id = store
            .reserve_mutation_id_for_client_key(
                test_mutation_key(caller, tenant_main_graph_id(), &name),
                crate::facade::stable::label_stats::test_fingerprint(&[1]),
            )
            .unwrap()
            .mutation_id;
        store
            .record_router_mutation_shards(
                &key,
                id,
                Default::default(),
                Default::default(),
                vec![
                    RouterMutationShardV1::new(ShardId::new(0), graph_principal(1), None),
                    RouterMutationShardV1::new(ShardId::new(1), graph_principal(2), None),
                ],
            )
            .unwrap();
        use ScalarShardProgress::{CanonicalCompleted, ProjectionAdvanced};
        store
            .record_scalar_shard_progress(&key, id, ShardId::new(0), CanonicalCompleted(count))
            .unwrap();
        store
            .record_scalar_shard_progress(&key, id, ShardId::new(0), ProjectionAdvanced)
            .unwrap();
        let saved = store
            .router_mutation_record(&key)
            .unwrap()
            .to_bytes()
            .into_owned();
        for progress in [CanonicalCompleted(count), ProjectionAdvanced] {
            store
                .record_scalar_shard_progress(&key, id, ShardId::new(0), progress)
                .unwrap();
            assert_eq!(
                store
                    .router_mutation_record(&key)
                    .unwrap()
                    .to_bytes()
                    .as_ref(),
                saved,
                "duplicate capture must not rewind projection"
            );
            assert_eq!(
                store.record_scalar_shard_progress(&key, id + 1, ShardId::new(0), progress),
                Err(RouterError::Conflict(
                    "scalar mutation identity changed".into()
                ))
            );
        }
        assert_eq!(
            store.record_scalar_shard_progress(
                &key,
                id,
                ShardId::new(0),
                CanonicalCompleted(count + 1)
            ),
            Err(RouterError::Conflict(
                "scalar canonical count conflicts with captured outcome".into()
            )),
        );
        assert_eq!(
            store
                .router_mutation_record(&key)
                .unwrap()
                .to_bytes()
                .as_ref(),
            saved
        );
        assert_eq!(
            store.record_scalar_shard_progress(&key, id, ShardId::new(1), ProjectionAdvanced),
            Err(RouterError::Conflict(
                "scalar projection requires canonical completion".into()
            )),
        );
        assert_eq!(
            store.record_scalar_shard_progress(
                &key,
                id,
                ShardId::new(99),
                CanonicalCompleted(count)
            ),
            Err(RouterError::ShardNotRegistered)
        );
        assert_eq!(
            store
                .router_mutation_record(&key)
                .unwrap()
                .to_bytes()
                .as_ref(),
            saved
        );
    }
}

#[test]
fn scalar_completion_captures_retirement_before_compacting_the_dispatch_envelope() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let caller = graph_principal(42);
    let key = test_mutation_key(caller, tenant_main_graph_id(), "retirement-capture");
    let id = store
        .reserve_mutation_id_for_client_key(
            test_mutation_key(caller, tenant_main_graph_id(), "retirement-capture"),
            crate::facade::stable::label_stats::test_fingerprint(&[1]),
        )
        .unwrap()
        .mutation_id;
    let graph_canister = graph_principal(7);
    store
        .record_router_mutation_shards(
            &key,
            id,
            Default::default(),
            Default::default(),
            vec![RouterMutationShardV1::new(
                ShardId::new(0),
                graph_canister,
                None,
            )],
        )
        .unwrap();
    use ScalarShardProgress::{CanonicalCompleted, ProjectionAdvanced};
    store
        .record_scalar_shard_progress(&key, id, ShardId::new(0), CanonicalCompleted(4))
        .unwrap();
    store
        .record_scalar_shard_progress(&key, id, ShardId::new(0), ProjectionAdvanced)
        .unwrap();

    let record = store.router_mutation_record(&key).expect("record");
    assert!(
        record.shards().unwrap_or_default().is_empty(),
        "terminal representation compacts the dispatch envelope"
    );
    assert!(
        record.scalar_retirement_pending(),
        "the obligation must survive compaction and be observable"
    );
    let owed = record.scalar_retirement().expect("captured obligation");
    assert_eq!(owed.graph_canister, graph_canister);
    assert_eq!(owed.shard_id, ShardId::new(0));
    assert_eq!(owed.row_count, 4);

    store
        .mark_scalar_retirement_acked(&key, id)
        .expect("acknowledge");
    assert!(
        !store
            .router_mutation_record(&key)
            .unwrap()
            .scalar_retirement_pending(),
        "an acknowledged retirement owes nothing"
    );
}

#[test]
fn scalar_dispatch_gate_checks_identity_target_and_terminal_state() {
    use ScalarShardProgress::{CanonicalCompleted, ProjectionAdvanced};
    use ic_stable_structures::Storable;
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let key = test_mutation_key(graph_principal(42), GraphId::from_raw(8), "gate");
    let id = store
        .reserve_mutation_id_for_client_key(
            key,
            crate::facade::stable::label_stats::test_fingerprint(&[1]),
        )
        .unwrap()
        .mutation_id;
    let gate = |id, shard, graph| {
        store.scalar_dispatch_gate(&key, id, ShardId::new(shard), graph_principal(graph))
    };
    assert_eq!(
        gate(id, 0, 1),
        Err(RouterError::Conflict(
            "scalar dispatch requires a durable shard envelope".into()
        ))
    );
    store
        .record_router_mutation_shards(
            &key,
            id,
            Default::default(),
            Default::default(),
            vec![
                RouterMutationShardV1::new(ShardId::new(0), graph_principal(1), None),
                RouterMutationShardV1::new(ShardId::new(1), graph_principal(2), None),
            ],
        )
        .unwrap();
    let pending = store.router_mutation_record(&key).unwrap();
    let bytes = pending.to_bytes().into_owned();
    assert_eq!(gate(id, 0, 1), Ok(ScalarDispatchGate::Dispatch));
    assert_eq!(
        gate(id + 1, 0, 1),
        Err(RouterError::Conflict(
            "scalar mutation identity changed".into()
        ))
    );
    assert_eq!(gate(id, 99, 1), Err(RouterError::ShardNotRegistered));
    assert_eq!(
        gate(id, 0, 2),
        Err(RouterError::Conflict(
            "scalar dispatch target differs from the durable envelope".into()
        ))
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .unwrap()
            .to_bytes()
            .as_ref(),
        bytes
    );

    let mut failed = pending.clone();
    failed.as_v1_mut().terminal_failure = Some("refused before dispatch".into());
    let foreign = RouterMutationRecord::new_bulk_load(
        id,
        0,
        BulkLoadCoordinatorV1::new(BulkLoadTargetV1 {
            shard_id: ShardId::new(0),
            graph_canister: graph_principal(1),
        }),
    )
    .unwrap();
    for (record, error) in [
        (failed, "refused before dispatch"),
        (
            foreign,
            "mutation request belongs to a different mutation family",
        ),
    ] {
        ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|map| map.insert(key, record.clone()));
        assert_eq!(gate(id, 0, 1), Err(RouterError::Conflict(error.into())));
        for action in [CanonicalCompleted(1), ProjectionAdvanced] {
            assert_eq!(
                store.record_scalar_shard_progress(&key, id, ShardId::new(0), action),
                Err(RouterError::Conflict(error.into()))
            );
        }
        assert_eq!(
            store.router_mutation_record(&key).unwrap().to_bytes(),
            record.to_bytes()
        );
    }
    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|map| map.remove(&key));
    assert_eq!(
        gate(id, 0, 1),
        Err(RouterError::Conflict(
            "scalar mutation record is unavailable".into()
        ))
    );
    assert_eq!(
        store.record_scalar_shard_progress(&key, id, ShardId::new(0), CanonicalCompleted(1)),
        Err(RouterError::Conflict(
            "scalar mutation record is unavailable".into()
        ))
    );
    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow_mut(|map| map.insert(key, pending));
    store
        .record_scalar_shard_progress(&key, id, ShardId::new(0), CanonicalCompleted(0))
        .unwrap();
    assert_eq!(gate(id, 0, 1), Ok(ScalarDispatchGate::Reconcile));
    assert_eq!(gate(id, 1, 2), Ok(ScalarDispatchGate::Dispatch));
    store
        .record_scalar_shard_progress(&key, id, ShardId::new(0), ProjectionAdvanced)
        .unwrap();
    store
        .record_scalar_shard_progress(&key, id, ShardId::new(1), CanonicalCompleted(7))
        .unwrap();
    store
        .record_scalar_shard_progress(&key, id, ShardId::new(1), ProjectionAdvanced)
        .unwrap();
    assert_eq!(gate(id, 0, 1), Ok(ScalarDispatchGate::Completed(7)));
    let complete = store
        .router_mutation_record(&key)
        .unwrap()
        .to_bytes()
        .into_owned();
    // Compaction no longer retains per-shard counts: late same-ID callbacks are no-ops,
    // not verification of the supplied count. They cannot replace the aggregate.
    store
        .record_scalar_shard_progress(&key, id, ShardId::new(0), CanonicalCompleted(99))
        .unwrap();
    store
        .record_scalar_shard_progress(&key, id, ShardId::new(1), ProjectionAdvanced)
        .unwrap();
    assert_eq!(
        gate(id + 1, 0, 1),
        Err(RouterError::Conflict(
            "scalar mutation identity changed".into()
        ))
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .unwrap()
            .to_bytes()
            .as_ref(),
        complete
    );
}

#[test]
fn scalar_projection_aggregate_overflow_is_write_free() {
    use ScalarShardProgress::{CanonicalCompleted, ProjectionAdvanced};
    use ic_stable_structures::Storable;
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let key = test_mutation_key(graph_principal(42), GraphId::from_raw(8), "overflow");
    let id = store
        .reserve_mutation_id_for_client_key(
            key,
            crate::facade::stable::label_stats::test_fingerprint(&[1]),
        )
        .unwrap()
        .mutation_id;
    store
        .record_router_mutation_shards(
            &key,
            id,
            Default::default(),
            Default::default(),
            vec![
                RouterMutationShardV1::new(ShardId::new(0), graph_principal(1), None),
                RouterMutationShardV1::new(ShardId::new(1), graph_principal(2), None),
            ],
        )
        .unwrap();
    store
        .record_scalar_shard_progress(&key, id, ShardId::new(0), CanonicalCompleted(u64::MAX))
        .unwrap();
    store
        .record_scalar_shard_progress(&key, id, ShardId::new(0), ProjectionAdvanced)
        .unwrap();
    store
        .record_scalar_shard_progress(&key, id, ShardId::new(1), CanonicalCompleted(1))
        .unwrap();
    let saved = store
        .router_mutation_record(&key)
        .unwrap()
        .to_bytes()
        .into_owned();
    assert_eq!(
        store.record_scalar_shard_progress(&key, id, ShardId::new(1), ProjectionAdvanced),
        Err(RouterError::Conflict(
            "scalar mutation row count overflow".into()
        ))
    );
    assert_eq!(
        store
            .router_mutation_record(&key)
            .unwrap()
            .to_bytes()
            .as_ref(),
        saved
    );
    assert_eq!(store.router_mutation_completed_row_count(&key), None);
}

#[test]
fn scalar_dispatch_gate_follows_typed_bulk_child_closure() {
    use super::bulk_load::BulkLoadStartAdmission;
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let caller = graph_principal(42);
    let graph = GraphId::from_raw(8);
    let shard = ShardId::new(0);
    let target = graph_principal(1);
    let parent_key = test_mutation_key(caller, graph, "parent");
    let BulkLoadStartAdmission::Created {
        mutation_id: parent,
    } = store
        .start_bulk_load_job(
            parent_key,
            BulkLoadTargetV1 {
                shard_id: shard,
                graph_canister: target,
            },
            1,
        )
        .unwrap()
    else {
        panic!("new parent")
    };
    store
        .admit_bulk_load_update_child(
            BulkChildRef {
                client_key: parent_key,
                parent_mutation_id: parent,
                chunk_index: 0,
                chunk_fingerprint: [1; 32],
            },
            Some(vec![vec![1; 8]]),
        )
        .unwrap();
    let key = parent_key.bulk_row(0, 0);
    let id = store
        .reserve_bulk_load_update_row(
            key,
            crate::facade::stable::label_stats::test_fingerprint(&[2]),
            BulkLoadChunkReceiptKey {
                job_mutation_id: parent,
                chunk_index: 0,
            },
        )
        .unwrap()
        .mutation_id;
    store
        .record_router_mutation_shards(
            &key,
            id,
            Default::default(),
            Default::default(),
            vec![RouterMutationShardV1::new(shard, target, None)],
        )
        .unwrap();
    let gate = || store.scalar_dispatch_gate(&key, id, shard, target);
    assert_eq!(gate(), Ok(ScalarDispatchGate::Dispatch));
    store.begin_bulk_load_abort(parent_key, 4).unwrap();
    assert_eq!(
        gate(),
        Ok(ScalarDispatchGate::Dispatch),
        "AbortPending is not cancellation of an admitted unresolved row"
    );
    // Another settlement may prove zero from Graph without having captured the scalar row.
    store
        .complete_bulk_load_update_child(
            BulkChildRef {
                client_key: parent_key,
                parent_mutation_id: parent,
                chunk_index: 0,
                chunk_fingerprint: [1; 32],
            },
            0,
            5,
        )
        .unwrap();
    assert_eq!(
        gate(),
        Err(RouterError::Conflict(
            "bulk-load update row no longer permits dispatch".into()
        ))
    );
    assert!(
        !store
            .router_mutation_record(&key)
            .unwrap()
            .shards()
            .unwrap_or_default()[0]
            .completed()
    );
}

#[test]
fn amortized_gc_evicts_expired_and_keeps_fresh() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    idempotency::reset_mutation_gc_cursor_for_test();

    // Inside every session's lease: the old records are released by acknowledgement.
    let now = 1_000;
    for i in 0..5u8 {
        let old = insert_completed_mutation_record(graph_principal(50 + i), "old", 0);
        acknowledge_through(&store, graph_principal(50 + i), old, now);
    }
    let fresh = insert_completed_mutation_record(graph_principal(200), "fresh", now);
    assert_eq!(mutation_journal_len(), 6);

    // The heap round-robin cursor laps the keyspace; a bounded number of GC steps
    // (budget 2 each) must evict every expired record while retaining the fresh one.
    for _ in 0..8 {
        store.gc_expired_client_mutation_keys(now);
    }
    assert_eq!(
        mutation_journal_len(),
        1,
        "all acknowledged records must be evicted by amortized GC"
    );
    ROUTER_MUTATION_BY_CLIENT_KEY.with_borrow(|m| {
        assert!(
            m.get(&fresh).is_some(),
            "unacknowledged record inside its lease must be retained"
        );
    });
}

#[test]
fn router_mutation_journal_records_zero_shard_completion() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let caller = graph_principal(42);
    let key = test_mutation_key(caller, tenant_main_graph_id(), "client-key-1");
    let reservation = store
        .reserve_mutation_id_for_client_key(
            test_mutation_key(caller, tenant_main_graph_id(), "client-key-1"),
            crate::facade::stable::label_stats::test_fingerprint(b"a"),
        )
        .expect("mutation id");
    store
        .record_router_mutation_completed_without_shards(
            &key,
            reservation.mutation_id,
            ResolvedLabelTable::default(),
            ResolvedPropertyTable::default(),
            0,
        )
        .expect("record zero-shard completion");

    let record = store.router_mutation_record(&key).expect("record");
    assert_eq!(record.as_v1().completed_row_count, Some(0));
    assert!(record.shards().unwrap_or_default().is_empty());
    assert_eq!(store.router_mutation_completed_row_count(&key), Some(0));
    let id = record.as_v1().mutation_id;
    store
        .record_scalar_shard_progress(
            &key,
            id,
            ShardId::new(0),
            ScalarShardProgress::CanonicalCompleted(0),
        )
        .expect("terminal replay completion is idempotent");
    store
        .record_scalar_shard_progress(
            &key,
            id,
            ShardId::new(0),
            ScalarShardProgress::ProjectionAdvanced,
        )
        .expect("terminal replay projection is idempotent");
}

pub(crate) mod graph_type_catalog_vocabulary {
    use super::*;
    use crate::facade::stable::graph_type_catalog::apply_catalog_statement_block;
    use leaph_gql::ast::StatementBlock;
    use leaph_gql::parser;

    const PERSON_KNOWS: &str = "NODE Person LABEL Person { name STRING }, DIRECTED EDGE KNOWS LABEL KNOWS CONNECTING (Person -> Person)";

    fn catalog_block_from(gql: &str) -> StatementBlock {
        parser::parse(gql)
            .expect("parse")
            .transaction_activity
            .expect("tx")
            .body
            .expect("body")
    }

    #[test]
    fn create_graph_inline_ddl_auto_interns_vocabulary() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "g");
        let graph_id = lookup_graph_id("g").expect("graph id");

        let ddl = format!("CREATE GRAPH g {{ {PERSON_KNOWS} }}");
        apply_catalog_statement_block(&catalog_block_from(&ddl), &ddl).expect("apply ddl");

        assert!(store.lookup_vertex_label_id(graph_id, "Person").is_ok());
        assert!(store.lookup_edge_label_id(graph_id, "KNOWS").is_ok());
        assert!(store.lookup_property_id(graph_id, "name").is_ok());
    }

    #[test]
    fn graph_type_order_by_insertion_resolves_label_policy() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "g");
        let graph_id = lookup_graph_id("g").expect("graph id");

        let ddl = "CREATE GRAPH g { NODE Person, DIRECTED EDGE FeedMembership LABEL IN_FEED ORDER BY INSERTION CONNECTING (Person -> Person) }";
        apply_catalog_statement_block(&catalog_block_from(ddl), ddl).expect("apply ddl");

        assert_eq!(
            store
                .lookup_edge_ordering_policy(graph_id, "IN_FEED")
                .expect("policy"),
            gleaph_graph_kernel::plan_exec::EdgeOrderingPolicy::Insertion
        );
        // Labels not declared in the Graph Type resolve to the Unordered default.
        assert_eq!(
            store
                .lookup_edge_ordering_policy(graph_id, "UNDECLARED")
                .expect("policy"),
            gleaph_graph_kernel::plan_exec::EdgeOrderingPolicy::Unordered
        );
    }

    #[test]
    fn graph_type_order_by_insertion_applies_to_all_declared_labels() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "g");
        let graph_id = lookup_graph_id("g").expect("graph id");

        let ddl = "CREATE GRAPH g { NODE Person, DIRECTED EDGE Feed LABEL IN_FEED & IN_TOP_FEED ORDER BY INSERTION CONNECTING (Person -> Person) }";
        apply_catalog_statement_block(&catalog_block_from(ddl), ddl).expect("apply ddl");

        for label in ["IN_FEED", "IN_TOP_FEED"] {
            assert_eq!(
                store
                    .lookup_edge_ordering_policy(graph_id, label)
                    .expect("policy"),
                gleaph_graph_kernel::plan_exec::EdgeOrderingPolicy::Insertion
            );
        }
    }

    #[test]
    fn graph_type_unknown_order_by_key_rejected_at_ddl() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "g");

        let ddl = "CREATE GRAPH g { NODE Person, DIRECTED EDGE FeedMembership LABEL IN_FEED ORDER BY SOMETHING CONNECTING (Person -> Person) }";
        let err = apply_catalog_statement_block(&catalog_block_from(ddl), ddl)
            .expect_err("unsupported ORDER BY key must fail at DDL");
        let msg = err.to_string();
        assert!(msg.contains("ORDER BY"), "expected ORDER BY mention: {msg}");
        assert!(msg.contains("SOMETHING"), "expected key mention: {msg}");
    }

    #[test]
    fn graph_type_conflicting_order_by_declarations_rejected_at_ddl() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "g");

        let ddl = "CREATE GRAPH g { NODE Person, DIRECTED EDGE A LABEL L ORDER BY INSERTION CONNECTING (Person -> Person), DIRECTED EDGE B LABEL L CONNECTING (Person -> Person) }";
        let err = apply_catalog_statement_block(&catalog_block_from(ddl), ddl)
            .expect_err("conflicting per-label policies must fail at DDL");
        let msg = err.to_string();
        assert!(
            msg.contains("conflicting"),
            "expected conflict mention: {msg}"
        );
    }

    fn seed_edge_live_count(store: &RouterStore, graph_id: GraphId, label: &str, count: i64) {
        let label_id = store
            .lookup_edge_label_id(graph_id, label)
            .expect("label id");
        store.apply_label_stats_delta_payload(
            graph_id,
            ShardId::new(0),
            &LabelStatsDelta {
                vertex: vec![],
                edge: vec![(label_id, count)],
            },
        );
    }

    const INLINE_GRAPH_UNORDERED: &str = "CREATE GRAPH g { NODE Person, DIRECTED EDGE FeedMembership LABEL IN_FEED CONNECTING (Person -> Person) }";
    const INLINE_GRAPH_INSERTION: &str = "CREATE GRAPH g { NODE Person, DIRECTED EDGE FeedMembership LABEL IN_FEED ORDER BY INSERTION CONNECTING (Person -> Person) }";
    const OR_REPLACE_GRAPH_INSERTION: &str = "CREATE OR REPLACE GRAPH g { NODE Person, DIRECTED EDGE FeedMembership LABEL IN_FEED ORDER BY INSERTION CONNECTING (Person -> Person) }";

    #[test]
    fn inline_policy_change_with_live_edges_rejected_at_ddl() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "g");
        let graph_id = lookup_graph_id("g").expect("graph id");

        apply_catalog_statement_block(
            &catalog_block_from(INLINE_GRAPH_UNORDERED),
            INLINE_GRAPH_UNORDERED,
        )
        .expect("apply initial graph");
        seed_edge_live_count(&store, graph_id, "IN_FEED", 1);

        let err = apply_catalog_statement_block(
            &catalog_block_from(OR_REPLACE_GRAPH_INSERTION),
            OR_REPLACE_GRAPH_INSERTION,
        )
        .expect_err("policy change on a live label must fail closed");
        let msg = err.to_string();
        assert!(msg.contains("IN_FEED"), "expected label mention: {msg}");
        assert!(msg.contains("live"), "expected live-count mention: {msg}");
        // The catalog binding must be untouched (still the Unordered definition).
        assert_eq!(
            store
                .lookup_edge_ordering_policy(graph_id, "IN_FEED")
                .expect("policy unchanged"),
            gleaph_graph_kernel::plan_exec::EdgeOrderingPolicy::Unordered
        );
    }

    #[test]
    fn inline_policy_change_with_zero_live_edges_accepted_at_ddl() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "g");
        let graph_id = lookup_graph_id("g").expect("graph id");

        apply_catalog_statement_block(
            &catalog_block_from(INLINE_GRAPH_UNORDERED),
            INLINE_GRAPH_UNORDERED,
        )
        .expect("apply initial graph");
        seed_edge_live_count(&store, graph_id, "IN_FEED", 0);

        apply_catalog_statement_block(
            &catalog_block_from(OR_REPLACE_GRAPH_INSERTION),
            OR_REPLACE_GRAPH_INSERTION,
        )
        .expect("zero-live-edge policy change must be accepted");
        assert_eq!(
            store
                .lookup_edge_ordering_policy(graph_id, "IN_FEED")
                .expect("policy"),
            gleaph_graph_kernel::plan_exec::EdgeOrderingPolicy::Insertion
        );
    }

    #[test]
    fn inline_unchanged_policy_with_live_edges_accepted_at_ddl() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "g");
        let graph_id = lookup_graph_id("g").expect("graph id");

        apply_catalog_statement_block(
            &catalog_block_from(INLINE_GRAPH_INSERTION),
            INLINE_GRAPH_INSERTION,
        )
        .expect("apply initial graph");
        seed_edge_live_count(&store, graph_id, "IN_FEED", 5);

        apply_catalog_statement_block(
            &catalog_block_from(OR_REPLACE_GRAPH_INSERTION),
            OR_REPLACE_GRAPH_INSERTION,
        )
        .expect("unchanged policy must be accepted even with live edges");
    }

    #[test]
    fn named_type_policy_change_with_live_edges_rejected_at_ddl() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "g");
        let graph_id = lookup_graph_id("g").expect("graph id");

        let ddl = "CREATE GRAPH TYPE gt { NODE Person, DIRECTED EDGE FeedMembership LABEL IN_FEED CONNECTING (Person -> Person) } NEXT CREATE GRAPH g TYPED gt";
        apply_catalog_statement_block(&catalog_block_from(ddl), ddl).expect("apply typed graph");
        seed_edge_live_count(&store, graph_id, "IN_FEED", 1);

        let ddl2 = "CREATE OR REPLACE GRAPH TYPE gt { NODE Person, DIRECTED EDGE FeedMembership LABEL IN_FEED ORDER BY INSERTION CONNECTING (Person -> Person) }";
        let err = apply_catalog_statement_block(&catalog_block_from(ddl2), ddl2)
            .expect_err("named type policy change on a live label must fail closed");
        assert!(err.to_string().contains("IN_FEED"));
        // The type replacement must not have been applied: graph still Unordered.
        assert_eq!(
            store
                .lookup_edge_ordering_policy(graph_id, "IN_FEED")
                .expect("policy unchanged"),
            gleaph_graph_kernel::plan_exec::EdgeOrderingPolicy::Unordered
        );
    }

    #[test]
    fn create_graph_typed_ddl_auto_interns_vocabulary() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "g");
        let graph_id = lookup_graph_id("g").expect("graph id");

        let ddl = format!("CREATE GRAPH TYPE gt {{ {PERSON_KNOWS} }} NEXT CREATE GRAPH g TYPED gt");
        apply_catalog_statement_block(&catalog_block_from(&ddl), &ddl).expect("apply ddl");

        assert!(store.lookup_vertex_label_id(graph_id, "Person").is_ok());
        assert!(store.lookup_edge_label_id(graph_id, "KNOWS").is_ok());
        assert!(store.lookup_property_id(graph_id, "name").is_ok());
    }

    #[test]
    fn create_graph_type_edge_inline_ddl_registers_schema() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "g");
        let graph_id = lookup_graph_id("g").expect("graph id");

        let ddl = "CREATE GRAPH TYPE gt { NODE City AS city, DIRECTED EDGE Road LABEL ROAD { distance FLOAT32 INLINE } CONNECTING (city -> city) } NEXT CREATE GRAPH g TYPED gt";
        apply_catalog_statement_block(&catalog_block_from(ddl), ddl).expect("apply ddl");

        let label_id = store.lookup_edge_label_id(graph_id, "ROAD").expect("label");
        let property_id = store
            .lookup_property_id(graph_id, "distance")
            .expect("property");
        assert_eq!(
            ROUTER_EDGE_INLINE_PROPERTY_PROFILES.with_borrow(|s| s.get_record(graph_id, label_id)),
            Some(EdgeInlinePropertySchemaRecord::InlineScalar {
                property_id,
                scalar_type: InlineScalarType::F32,
            })
        );
    }

    #[test]
    fn create_graph_type_nested_record_inline_ddl_flattens_schema_paths() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "g");
        let graph_id = lookup_graph_id("g").expect("graph id");
        let ddl = "CREATE GRAPH TYPE gt { NODE City AS city, DIRECTED EDGE Road LABEL ROAD { stats RECORD { score FLOAT32, meta RECORD { source UINT16 } } INLINE } CONNECTING (city -> city) } NEXT CREATE GRAPH g TYPED gt";
        apply_catalog_statement_block(&catalog_block_from(ddl), ddl).expect("apply ddl");

        let label_id = store.lookup_edge_label_id(graph_id, "ROAD").expect("label");
        let (_, schema) = ROUTER_EDGE_INLINE_PROPERTY_PROFILES
            .with_borrow(|s| s.get_profile_and_inline_schema(graph_id, label_id));
        let Some(ResolvedInlineSchema::Struct { fields, .. }) = schema else {
            panic!("expected struct schema");
        };
        assert_eq!(
            fields
                .iter()
                .map(|field| field.name.as_str())
                .collect::<Vec<_>>(),
            vec!["score", "meta.source"]
        );
    }

    #[test]
    fn create_graph_any_skips_vocabulary_intern() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(&store, admin, "g");
        let graph_id = lookup_graph_id("g").expect("graph id");

        apply_catalog_statement_block(
            &catalog_block_from("CREATE GRAPH g ANY"),
            "CREATE GRAPH g ANY",
        )
        .expect("apply ddl");

        assert!(matches!(
            store.lookup_vertex_label_id(graph_id, "Person"),
            Err(RouterError::NotFound(_))
        ));
    }

    // --- Vector dispatch activation + per-graph readiness ---

    pub(crate) fn setup_one_shard_graph(store: &RouterStore, admin: Principal) -> GraphId {
        crate::facade::auth::grant_admins(&[admin]);
        register_test_graph(store, admin, "tenant.main");
        futures::executor::block_on(store.admin_register_shard(
            admin,
            AdminRegisterShardArgs {
                shard_id: ShardId::new(0),
                graph_canister: graph_principal(1),
                logical_graph_name: "tenant.main".into(),
            },
        ))
        .expect("register shard 0");
        futures::executor::block_on(store.admin_attach_index_shard(
            admin,
            crate::types::AdminAttachIndexShardArgs {
                logical_graph_name: "tenant.main".into(),
                shard_id: ShardId::new(0),
                index_canister: graph_principal(2),
            },
        ))
        .expect("attach index");
        tenant_main_graph_id()
    }

    /// Register a vector-index def for `tenant.main` pointing at `target` so the readiness predicate
    /// has a resolved graph target to match shard attachments against. The embedding name
    /// `vec{index_id}` is interned so the public `vector_search` can resolve by name.
    pub(crate) fn register_vector_def(graph_id: GraphId, index_id: u32, target: Principal) {
        let name = format!("vec{index_id}");
        let name_id =
            crate::facade::stable::embedding_name_catalog::intern_embedding_name(graph_id, &name)
                .expect("intern embedding name");
        let index_name_id =
            crate::facade::stable::index_name_catalog::intern_index_name(graph_id, &name)
                .expect("intern index name");
        crate::facade::stable::vector_index_catalog::register_vector_index(
            graph_id,
            crate::facade::stable::vector_index_catalog::VectorIndexDefinition {
                index_id,
                index_name_id,
                embedding_name_id: name_id,
                labels: vec![gleaph_graph_kernel::entry::VertexLabelId::from_raw(1)],
                kind: gleaph_graph_kernel::vector_index::VectorIndexKind::IvfFlat,
                metric: gleaph_graph_kernel::vector_index::VectorMetric::L2Squared,
                encoding: gleaph_graph_kernel::vector_index::VectorEncoding::F32,
                dims: 16,
                model: None,
                target: Some(
                    crate::facade::stable::vector_index_catalog::VectorIndexTarget {
                        canister: target,
                    },
                ),
                search_weights: gleaph_graph_kernel::search_weights::SearchWeights::default(),
                late: None,
                source: None,
            },
            false,
        )
        .expect("register vector index def");
    }

    #[test]
    fn vector_dispatch_not_ready_until_flag_and_attach() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        let graph_id = setup_one_shard_graph(&store, admin);
        register_vector_def(graph_id, 1, graph_principal(7));

        // Default: global flag off, no vector attach.
        assert!(!store.graph_vector_dispatch_ready(graph_id));

        // Flag on alone is not enough — the shard is not vector-attached yet.
        crate::facade::stable::vector_activation::set_vector_dispatch_globally_enabled(true);
        assert!(
            !store.graph_vector_dispatch_ready(graph_id),
            "global flag alone must not enable dispatch while shards are unattached"
        );

        // Attach the shard's vector target; now both conditions hold.
        futures::executor::block_on(store.admin_attach_vector_index_shard(
            admin,
            AdminAttachVectorIndexShardArgs {
                logical_graph_name: "tenant.main".into(),
                shard_id: ShardId::new(0),
                vector_canister: graph_principal(7),
            },
        ))
        .expect("attach vector index shard");
        assert!(store.graph_vector_dispatch_ready(graph_id));

        // A shard attached to a canister that is *not* the def target must not be ready (the
        // misrouting hole): point the def at a different canister and readiness drops.
        crate::facade::stable::vector_index_catalog::purge_graph_vector_indexes(graph_id)
            .expect("purge vector definitions");
        register_vector_def(graph_id, 2, graph_principal(8));
        assert!(
            !store.graph_vector_dispatch_ready(graph_id),
            "shard attached to a non-target canister must not satisfy readiness"
        );
        // Realign the def target with the shard's attachment and readiness returns.
        crate::facade::stable::vector_index_catalog::purge_graph_vector_indexes(graph_id)
            .expect("purge vector definitions");
        register_vector_def(graph_id, 3, graph_principal(7));
        assert!(store.graph_vector_dispatch_ready(graph_id));

        // Flipping the flag back off re-closes the gate (reversible).
        crate::facade::stable::vector_activation::set_vector_dispatch_globally_enabled(false);
        assert!(!store.graph_vector_dispatch_ready(graph_id));
    }

    #[test]
    fn vector_attach_is_idempotent_and_enforces_one_target_per_graph() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        let graph_id = setup_one_shard_graph(&store, admin);
        register_vector_def(graph_id, 1, graph_principal(7));

        let attach = |target: Principal| {
            futures::executor::block_on(store.admin_attach_vector_index_shard(
                admin,
                AdminAttachVectorIndexShardArgs {
                    logical_graph_name: "tenant.main".into(),
                    shard_id: ShardId::new(0),
                    vector_canister: target,
                },
            ))
        };

        attach(graph_principal(7)).expect("first attach");
        // Idempotent replay to the same target is a no-op.
        attach(graph_principal(7)).expect("idempotent re-attach");

        // Register a second shard and try to point it at a *different* vector canister.
        futures::executor::block_on(store.admin_register_shard(
            admin,
            AdminRegisterShardArgs {
                shard_id: ShardId::new(1),
                graph_canister: graph_principal(3),
                logical_graph_name: "tenant.main".into(),
            },
        ))
        .expect("register shard 1");
        futures::executor::block_on(store.admin_attach_index_shard(
            admin,
            crate::types::AdminAttachIndexShardArgs {
                logical_graph_name: "tenant.main".into(),
                shard_id: ShardId::new(1),
                index_canister: graph_principal(2),
            },
        ))
        .expect("attach index");
        let err = futures::executor::block_on(store.admin_attach_vector_index_shard(
            admin,
            AdminAttachVectorIndexShardArgs {
                logical_graph_name: "tenant.main".into(),
                shard_id: ShardId::new(1),
                vector_canister: graph_principal(9),
            },
        ))
        .expect_err("conflicting target must be rejected");
        assert!(
            matches!(err, RouterError::Conflict(_)),
            "one vector-index target per graph, got {err:?}"
        );
    }

    #[test]
    fn vector_attach_rejects_anonymous_target() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        let _graph_id = setup_one_shard_graph(&store, admin);
        let err = futures::executor::block_on(store.admin_attach_vector_index_shard(
            admin,
            AdminAttachVectorIndexShardArgs {
                logical_graph_name: "tenant.main".into(),
                shard_id: ShardId::new(0),
                vector_canister: Principal::anonymous(),
            },
        ))
        .expect_err("anonymous target rejected");
        assert!(matches!(err, RouterError::InvalidArgument(_)), "{err:?}");
    }

    #[test]
    fn vector_attach_requires_definition_target_and_preserves_claim_on_replay_conflict() {
        use crate::facade::stable::ROUTER_SHARDS;
        use gleaph_graph_kernel::federation::GraphShardKey;

        let _guard = crate::facade::stable::vector_ingest_outbox::test_lock();
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        let graph_id = setup_one_shard_graph(&store, admin);
        let target_a = graph_principal(7);
        let target_b = graph_principal(8);

        let attach = |target: Principal| {
            futures::executor::block_on(store.admin_attach_vector_index_shard(
                admin,
                AdminAttachVectorIndexShardArgs {
                    logical_graph_name: "tenant.main".into(),
                    shard_id: ShardId::new(0),
                    vector_canister: target,
                },
            ))
        };

        let err = attach(target_a).expect_err("attach-first must fail without a definition target");
        assert!(matches!(err, RouterError::Conflict(_)), "{err:?}");
        let key = GraphShardKey::new(graph_id, ShardId::new(0));
        let before_definition = ROUTER_SHARDS
            .with_borrow(|shards| shards.get(&key))
            .expect("shard row");
        assert_eq!(before_definition.vector_canister, None);
        assert!(!before_definition.vector_index_attached);

        register_vector_def(graph_id, 1, target_a);
        let err = attach(target_b).expect_err("a different immutable definition target must fail");
        assert!(matches!(err, RouterError::Conflict(_)), "{err:?}");
        let after_mismatch = ROUTER_SHARDS
            .with_borrow(|shards| shards.get(&key))
            .expect("shard row after mismatch");
        assert_eq!(after_mismatch.vector_canister, None);
        assert!(!after_mismatch.vector_index_attached);

        attach(target_a).expect("exact definition target attach");
        attach(target_a).expect("exact target replay");
        let attached = ROUTER_SHARDS
            .with_borrow(|shards| shards.get(&key))
            .expect("attached shard row");
        assert_eq!(attached.vector_canister, Some(target_a));
        assert!(attached.vector_index_attached);

        // Model an in-flight same-target claim whose remote await has not completed. A conflicting
        // target must not overwrite that durable claim or start a remote attach.
        ROUTER_SHARDS.with_borrow_mut(|shards| {
            let mut entry = shards.get(&key).expect("shard row");
            entry.vector_index_attached = false;
            shards.insert(key, entry);
        });
        let err = attach(target_b).expect_err("A/B attach race must preserve target A");
        assert!(matches!(err, RouterError::Conflict(_)), "{err:?}");
        let claimed = ROUTER_SHARDS
            .with_borrow(|shards| shards.get(&key))
            .expect("claimed shard row");
        assert_eq!(claimed.vector_canister, Some(target_a));
        assert!(!claimed.vector_index_attached);
    }

    #[test]
    fn vector_attach_rejects_cross_page_duplicate_before_claiming_candidate() {
        use crate::facade::stable::ROUTER_SHARDS;
        use gleaph_graph_kernel::federation::{GraphShardKey, ShardRegistryEntry};

        let _guard = crate::facade::stable::vector_ingest_outbox::test_lock();
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        let graph_id = setup_one_shard_graph(&store, admin);
        let target = graph_principal(7);
        register_vector_def(graph_id, 1, target);
        let candidate_key = GraphShardKey::new(graph_id, ShardId::new(0));
        let candidate_before = ROUTER_SHARDS
            .with_borrow(|shards| shards.get(&candidate_key))
            .expect("candidate shard row");

        // Keep the candidate's exact (target, shard) lane only in the 65th eligible row. The
        // first 64 rows use distinct shard lanes, so a page-limited preflight cannot see the
        // duplicate while the actual attach write boundary must reject it.
        ROUTER_SHARDS.with_borrow_mut(|shards| {
            for offset in 0..64u32 {
                let filler_graph_id = GraphId::from_raw(graph_id.raw() + 1 + offset);
                let shard_id = ShardId::new(offset + 1);
                let key = GraphShardKey::new(filler_graph_id, shard_id);
                shards.insert(
                    key,
                    ShardRegistryEntry {
                        shard_id,
                        graph_canister: Principal::from_slice(&[(100 + offset) as u8; 29]),
                        index_canister: Principal::management_canister(),
                        graph_id: filler_graph_id,
                        registered_at_ns: 0,
                        index_attached: true,
                        vector_canister: Some(target),
                        vector_index_attached: true,
                    }
                    .into(),
                );
            }
            let duplicate_graph_id = GraphId::from_raw(graph_id.raw() + 65);
            let duplicate_key = GraphShardKey::new(duplicate_graph_id, ShardId::new(0));
            shards.insert(
                duplicate_key,
                ShardRegistryEntry {
                    shard_id: ShardId::new(0),
                    graph_canister: Principal::from_slice(&[200; 29]),
                    index_canister: Principal::management_canister(),
                    graph_id: duplicate_graph_id,
                    registered_at_ns: 0,
                    index_attached: true,
                    vector_canister: Some(target),
                    vector_index_attached: true,
                }
                .into(),
            );
        });

        let error = futures::executor::block_on(store.admin_attach_vector_index_shard(
            admin,
            AdminAttachVectorIndexShardArgs {
                logical_graph_name: "tenant.main".into(),
                shard_id: ShardId::new(0),
                vector_canister: target,
            },
        ))
        .expect_err("cross-page duplicate lane must reject the attach");
        assert!(
            matches!(error, RouterError::Conflict(ref message) if message.contains("already owns an attached shard")),
            "expected exact vector-lane Conflict, got {error:?}"
        );
        assert_eq!(
            ROUTER_SHARDS.with_borrow(|shards| shards.get(&candidate_key)),
            Some(candidate_before),
            "duplicate rejection must leave the candidate row unattached"
        );

        ROUTER_SHARDS.with_borrow_mut(ic_stable_structures::BTreeMap::clear_new);
    }

    #[test]
    fn unregister_rejects_exact_pending_vector_work_without_lifecycle_mutation() {
        use crate::facade::stable::{ROUTER_SHARDS, vector_index_catalog, vector_ingest_outbox};
        use gleaph_graph_kernel::federation::GraphShardKey;
        use gleaph_graph_kernel::vector_index::IndexedEmbeddingSpec;

        let _guard = vector_ingest_outbox::test_lock();
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        let graph_id = setup_one_shard_graph(&store, admin);
        let target = graph_principal(7);
        register_vector_def(graph_id, 1, target);
        futures::executor::block_on(store.admin_attach_vector_index_shard(
            admin,
            AdminAttachVectorIndexShardArgs {
                logical_graph_name: "tenant.main".into(),
                shard_id: ShardId::new(0),
                vector_canister: target,
            },
        ))
        .expect("attach vector target");

        let definition = vector_index_catalog::get_vector_index(graph_id, 1).expect("definition");
        let key = GraphShardKey::new(graph_id, ShardId::new(0));
        let before = ROUTER_SHARDS
            .with_borrow(|shards| shards.get(&key))
            .expect("shard before unregister");
        let intent = vector_ingest_outbox::intent_for_test(
            vector_ingest_outbox::NewVectorIngestIntent {
                graph_id,
                graph_target: before.graph_canister,
                vector_target: target,
                shard_id: ShardId::new(0),
                local_vertex_id: gleaph_graph_kernel::federation::LocalVertexId::from(17u32),
                spec: IndexedEmbeddingSpec {
                    embedding_name_id: definition.embedding_name_id.raw(),
                    index_id: definition.index_id,
                    kind: definition.kind,
                    metric: definition.metric,
                    encoding: definition.encoding,
                    dims: definition.dims,
                    labels: definition.labels.clone(),
                    late: None,
                },
                bytes: vec![0; usize::from(definition.dims) * 4],
                late_bytes: Vec::new(),
            },
            71,
            vector_ingest_outbox::VectorIngestIntentPhase::AwaitingVector,
        );
        vector_ingest_outbox::insert_intents_for_test(&[intent])
            .expect("seed exact pending vector work");
        let pending_before = vector_ingest_outbox::scan(None, 16).0;

        let err = futures::executor::block_on(store.admin_unregister_shard(
            admin,
            "tenant.main",
            ShardId::new(0),
        ))
        .expect_err("pending exact vector work must block unregister");
        assert!(matches!(err, RouterError::Conflict(_)), "{err:?}");
        assert_eq!(
            ROUTER_SHARDS.with_borrow(|shards| shards.get(&key)),
            Some(before),
            "pending rejection must leave live/target/attachment identity unchanged"
        );
        assert_eq!(vector_ingest_outbox::scan(None, 16).0, pending_before);
    }

    #[test]
    fn vector_outbox_append_revalidates_live_target_and_definition_atomically() {
        use crate::facade::stable::{
            ROUTER_SHARDS, ROUTER_VECTOR_INDEXES, vector_index_catalog, vector_ingest_outbox,
        };
        use gleaph_graph_kernel::entry::EmbeddingNameId;
        use gleaph_graph_kernel::federation::GraphShardKey;
        use gleaph_graph_kernel::vector_index::{
            IndexedEmbeddingSpec, VectorEncoding, VectorMetric,
        };

        let _guard = vector_ingest_outbox::test_lock();
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        let graph_id = setup_one_shard_graph(&store, admin);
        let target = graph_principal(7);
        register_vector_def(graph_id, 1, target);
        futures::executor::block_on(store.admin_attach_vector_index_shard(
            admin,
            AdminAttachVectorIndexShardArgs {
                logical_graph_name: "tenant.main".into(),
                shard_id: ShardId::new(0),
                vector_canister: target,
            },
        ))
        .expect("attach vector target");

        let definition = vector_index_catalog::get_vector_index(graph_id, 1).expect("definition");
        let key = GraphShardKey::new(graph_id, ShardId::new(0));
        let graph_target = ROUTER_SHARDS
            .with_borrow(|shards| shards.get(&key))
            .expect("live shard")
            .graph_canister;
        let input = || vector_ingest_outbox::NewVectorIngestIntent {
            graph_id,
            graph_target,
            vector_target: target,
            shard_id: ShardId::new(0),
            local_vertex_id: gleaph_graph_kernel::federation::LocalVertexId::from(17u32),
            spec: IndexedEmbeddingSpec {
                embedding_name_id: definition.embedding_name_id.raw(),
                index_id: definition.index_id,
                kind: definition.kind,
                metric: definition.metric,
                encoding: definition.encoding,
                dims: definition.dims,
                labels: definition.labels.clone(),
                late: None,
            },
            bytes: vec![0; usize::from(definition.dims) * 4],
            late_bytes: Vec::new(),
        };
        let first = vector_ingest_outbox::admit_awaiting_graph(vec![input()])
            .expect("valid live target and definition are accepted")
            .pop()
            .expect("one admitted intent");
        let before_rejection = vector_ingest_outbox::scan(None, 16).0;
        let counter_before_rejection =
            ROUTER_MUTATION_COUNTER.with_borrow(|counter| *counter.get());

        ROUTER_SHARDS.with_borrow_mut(|shards| {
            let mut entry = shards.get(&key).expect("shard row");
            entry.index_attached = false;
            shards.insert(key, entry);
        });
        let err = vector_ingest_outbox::admit_awaiting_graph(vec![input()])
            .expect_err("a stale non-live shard must be rejected before append");
        assert!(err.contains("not live at exact Graph target"), "{err}");
        assert_eq!(
            vector_ingest_outbox::scan(None, 16).0,
            before_rejection,
            "revalidation rejection must not partially append"
        );
        assert_eq!(
            ROUTER_MUTATION_COUNTER.with_borrow(|counter| *counter.get()),
            counter_before_rejection
        );

        ROUTER_SHARDS.with_borrow_mut(|shards| {
            let mut entry = shards.get(&key).expect("shard row");
            entry.index_attached = true;
            shards.insert(key, entry);
        });

        let target_b = graph_principal(8);
        ROUTER_SHARDS.with_borrow_mut(|shards| {
            let mut entry = shards.get(&key).expect("shard row");
            entry.vector_canister = Some(target_b);
            entry.vector_index_attached = true;
            shards.insert(key, entry);
        });
        let err = vector_ingest_outbox::admit_awaiting_graph(vec![input()])
            .expect_err("an attached target mismatch must be rejected before append");
        assert!(err.contains("not attached to exact Vector target"), "{err}");
        assert_eq!(
            vector_ingest_outbox::scan(None, 16).0,
            before_rejection,
            "attached-target rejection must leave the full outbox unchanged"
        );
        ROUTER_SHARDS.with_borrow_mut(|shards| {
            let mut entry = shards.get(&key).expect("shard row");
            entry.vector_canister = Some(target);
            entry.vector_index_attached = true;
            shards.insert(key, entry);
        });

        let definition_key = vector_index_catalog::VectorIndexKey::new(graph_id, 1);
        ROUTER_VECTOR_INDEXES.with_borrow_mut(|definitions| {
            let mut current = definitions.get(&definition_key).expect("vector definition");
            current.target = Some(vector_index_catalog::VectorIndexTarget { canister: target_b });
            definitions.insert(definition_key, current);
        });
        let err = vector_ingest_outbox::admit_awaiting_graph(vec![input()])
            .expect_err("a definition target mismatch must be rejected before append");
        assert!(err.contains("not attached to exact Vector target"), "{err}");
        assert_eq!(
            vector_ingest_outbox::scan(None, 16).0,
            before_rejection,
            "definition-target rejection must leave the full outbox unchanged"
        );
        ROUTER_VECTOR_INDEXES.with_borrow_mut(|definitions| {
            let mut current = definitions.get(&definition_key).expect("vector definition");
            current.target = Some(vector_index_catalog::VectorIndexTarget { canister: target });
            definitions.insert(definition_key, current);
        });

        ROUTER_VECTOR_INDEXES.with_borrow_mut(|definitions| {
            let mut current = definitions.get(&definition_key).expect("vector definition");
            current.embedding_name_id =
                EmbeddingNameId::from_raw(definition.embedding_name_id.raw() ^ 1);
            definitions.insert(definition_key, current);
        });
        let err = vector_ingest_outbox::admit_awaiting_graph(vec![input()])
            .expect_err("an embedding-name mismatch must be rejected before append");
        assert!(err.contains("does not match current definition"), "{err}");
        assert_eq!(
            vector_ingest_outbox::scan(None, 16).0,
            before_rejection,
            "embedding-name revalidation must leave the full outbox unchanged"
        );
        ROUTER_VECTOR_INDEXES.with_borrow_mut(|definitions| {
            let mut current = definitions.get(&definition_key).expect("vector definition");
            current.embedding_name_id = definition.embedding_name_id;
            definitions.insert(definition_key, current);
        });

        ROUTER_VECTOR_INDEXES.with_borrow_mut(|definitions| {
            let mut current = definitions.get(&definition_key).expect("vector definition");
            current.encoding = VectorEncoding::I8;
            definitions.insert(definition_key, current);
        });
        let err = vector_ingest_outbox::admit_awaiting_graph(vec![input()])
            .expect_err("an encoding mismatch must be rejected before append");
        assert!(err.contains("does not match current definition"), "{err}");
        assert_eq!(
            vector_ingest_outbox::scan(None, 16).0,
            before_rejection,
            "encoding revalidation must leave the full outbox unchanged"
        );
        ROUTER_VECTOR_INDEXES.with_borrow_mut(|definitions| {
            let mut current = definitions.get(&definition_key).expect("vector definition");
            current.encoding = definition.encoding;
            definitions.insert(definition_key, current);
        });

        ROUTER_VECTOR_INDEXES.with_borrow_mut(|definitions| {
            let mut current = definitions.get(&definition_key).expect("vector definition");
            current.dims = definition.dims.saturating_add(1);
            definitions.insert(definition_key, current);
        });
        let err = vector_ingest_outbox::admit_awaiting_graph(vec![input()])
            .expect_err("a definition shape mismatch must be rejected before append");
        assert!(err.contains("does not match current definition"), "{err}");
        assert_eq!(
            vector_ingest_outbox::scan(None, 16).0,
            before_rejection,
            "definition-shape rejection must leave the full outbox unchanged"
        );
        ROUTER_VECTOR_INDEXES.with_borrow_mut(|definitions| {
            let mut current = definitions.get(&definition_key).expect("vector definition");
            current.dims = definition.dims;
            definitions.insert(definition_key, current);
        });

        ROUTER_VECTOR_INDEXES.with_borrow_mut(|definitions| {
            let mut current = definitions.get(&definition_key).expect("vector definition");
            current.metric = VectorMetric::Cosine;
            definitions.insert(definition_key, current);
        });
        let err = vector_ingest_outbox::admit_awaiting_graph(vec![input()])
            .expect_err("a metric mismatch must be rejected before append");
        assert!(err.contains("does not match current definition"), "{err}");
        assert_eq!(
            vector_ingest_outbox::scan(None, 16).0,
            before_rejection,
            "metric revalidation must leave the full outbox unchanged"
        );
        ROUTER_VECTOR_INDEXES.with_borrow_mut(|definitions| {
            let mut current = definitions.get(&definition_key).expect("vector definition");
            current.metric = definition.metric;
            definitions.insert(definition_key, current);
        });

        assert_eq!(
            ROUTER_MUTATION_COUNTER.with_borrow(|counter| *counter.get()),
            counter_before_rejection,
            "every rejected admission must preserve the mutation counter"
        );
        let second = vector_ingest_outbox::admit_awaiting_graph(vec![input()])
            .expect("the exact live target and definition must be accepted")
            .pop()
            .expect("one admitted intent");
        assert_eq!(
            vector_ingest_outbox::scan(None, 16).0,
            vec![first, second],
            "an exact live match appends only after every revalidation passes"
        );
        vector_ingest_outbox::clear_for_test();
    }

    #[test]
    fn frontier_marker_capacity_rejects_next_admission_without_counter_or_marker_change() {
        use crate::facade::stable::{
            ROUTER_MUTATION_COUNTER, ROUTER_SHARDS, vector_index_catalog, vector_ingest_outbox,
        };
        use gleaph_graph_kernel::federation::GraphShardKey;
        use gleaph_graph_kernel::vector_index::IndexedEmbeddingSpec;

        let _guard = vector_ingest_outbox::test_lock();
        vector_ingest_outbox::clear_for_test();
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        let graph_id = setup_one_shard_graph(&store, admin);
        let vector_target = graph_principal(7);
        register_vector_def(graph_id, 1, vector_target);
        futures::executor::block_on(store.admin_attach_vector_index_shard(
            admin,
            AdminAttachVectorIndexShardArgs {
                logical_graph_name: "tenant.main".into(),
                shard_id: ShardId::new(0),
                vector_canister: vector_target,
            },
        ))
        .expect("attach vector target");

        let definition = vector_index_catalog::get_vector_index(graph_id, 1).expect("definition");
        let shard_key = GraphShardKey::new(graph_id, ShardId::new(0));
        let graph_target = ROUTER_SHARDS
            .with_borrow(|shards| shards.get(&shard_key))
            .expect("live shard")
            .graph_canister;
        let input = || vector_ingest_outbox::NewVectorIngestIntent {
            graph_id,
            graph_target,
            vector_target,
            shard_id: ShardId::new(0),
            local_vertex_id: gleaph_graph_kernel::federation::LocalVertexId::from(17u32),
            spec: IndexedEmbeddingSpec {
                embedding_name_id: definition.embedding_name_id.raw(),
                index_id: definition.index_id,
                kind: definition.kind,
                metric: definition.metric,
                encoding: definition.encoding,
                dims: definition.dims,
                labels: definition.labels.clone(),
                late: None,
            },
            bytes: vec![0; usize::from(definition.dims) * 4],
            late_bytes: Vec::new(),
        };

        let markers: Vec<_> = (1..=vector_ingest_outbox::MAX_VECTOR_INGEST_OUTBOX_ROWS as u64)
            .map(|mutation_id| {
                vector_ingest_outbox::intent_for_test(
                    input(),
                    mutation_id,
                    vector_ingest_outbox::VectorIngestIntentPhase::AwaitingFrontier,
                )
            })
            .collect();
        vector_ingest_outbox::insert_intents_for_test(&markers).expect("fill marker capacity");
        ROUTER_MUTATION_COUNTER.with_borrow_mut(|counter| {
            counter.set(vector_ingest_outbox::MAX_VECTOR_INGEST_OUTBOX_ROWS as u64)
        });
        let markers_before =
            vector_ingest_outbox::scan(None, vector_ingest_outbox::MAX_VECTOR_INGEST_OUTBOX_ROWS).0;
        let counter_before = ROUTER_MUTATION_COUNTER.with_borrow(|counter| *counter.get());

        let error = vector_ingest_outbox::admit_awaiting_graph(vec![input()])
            .expect_err("a full AwaitingFrontier marker table rejects the next admission");
        assert!(error.contains("capacity"), "{error}");
        assert_eq!(
            ROUTER_MUTATION_COUNTER.with_borrow(|counter| *counter.get()),
            counter_before,
            "capacity rejection must precede mutation-counter advance"
        );
        assert_eq!(
            vector_ingest_outbox::scan(None, vector_ingest_outbox::MAX_VECTOR_INGEST_OUTBOX_ROWS,)
                .0,
            markers_before,
            "capacity rejection must preserve every exact frontier marker"
        );
        vector_ingest_outbox::clear_for_test();
    }

    mod alter_graph_type {
        use super::*;
        use crate::facade::stable::graph_type_catalog::try_property_schema_for_graph_id;
        use leaph_gql::type_check::PropertySchema;

        const SOCIAL: &str = "CREATE GRAPH TYPE gt { NODE Person LABEL Person { name STRING }, NODE City LABEL City, DIRECTED EDGE LivesIn LABEL LIVES_IN CONNECTING (Person -> City) } NEXT CREATE GRAPH g TYPED gt";

        fn typed_graph() -> (RouterStore, GraphId) {
            let store = RouterStore::new();
            store.init_from_args(&test_init_args());
            let admin = Principal::from_slice(&[1; 29]);
            crate::facade::auth::grant_admins(&[admin]);
            register_test_graph(&store, admin, "g");
            let graph_id = lookup_graph_id("g").expect("graph id");
            apply_catalog_statement_block(&catalog_block_from(SOCIAL), SOCIAL).expect("create");
            (store, graph_id)
        }

        fn apply(ddl: &str) -> Result<(), RouterError> {
            apply_catalog_statement_block(&catalog_block_from(ddl), ddl)
        }

        fn person_properties(graph_id: GraphId) -> Vec<(String, bool)> {
            try_property_schema_for_graph_id(graph_id)
                .expect("schema")
                .expect("typed")
                .node_property_types(&["Person".to_owned()])
                .into_iter()
                .map(|(name, _, required)| (name, required))
                .collect()
        }

        fn seed_vertex_live_count(store: &RouterStore, graph_id: GraphId, label: &str) {
            let label_id = store
                .lookup_vertex_label_id(graph_id, label)
                .expect("label id");
            store.apply_label_stats_delta_payload(
                graph_id,
                ShardId::new(0),
                &LabelStatsDelta {
                    vertex: vec![(label_id, 1)],
                    edge: vec![],
                },
            );
        }

        #[test]
        fn edge_labels_carry_the_endpoints_their_type_allows() {
            use gleaph_graph_kernel::plan_exec::{EndpointOrientation, ResolvedEdgeEndpoints};
            use leaph_gql_planner::plan::RemovePlanItem;
            let (store, graph_id) = typed_graph();
            let person = store.lookup_vertex_label_id(graph_id, "Person").unwrap();
            let city = store.lookup_vertex_label_id(graph_id, "City").unwrap();
            let lives_in = vec![ResolvedEdgeEndpoints {
                source: vec![person],
                destination: vec![city],
                orientation: EndpointOrientation::Directed,
            }];
            let insert = PhysicalPlan::from_ops(vec![PlanOp::InsertEdge {
                variable: Some("e".into()),
                src: "a".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                labels: vec!["LIVES_IN".into()],
                properties: vec![],
            }]);
            let resolved = store
                .resolve_plan_labels(graph_id, &[insert])
                .expect("resolve");
            assert_eq!(resolved.edge.len(), 1);
            assert_eq!(resolved.edge[0].endpoints, lives_in);
            // Taking a label off can break an edge the plan never names.
            let remove = PhysicalPlan::from_ops(vec![PlanOp::RemoveProperties {
                items: vec![RemovePlanItem::Label {
                    variable: "v".into(),
                    label: "Person".into(),
                }],
            }]);
            let resolved = store
                .resolve_plan_labels(graph_id, &[remove])
                .expect("resolve");
            assert_eq!(resolved.edge.len(), 1);
            assert_eq!(resolved.edge[0].name, "LIVES_IN");
            assert_eq!(resolved.edge[0].endpoints, lives_in);
            // Ordered edge batches and bulk loads resolve their labels here.
            let (resolved, _) = store
                .resolve_ordered_edge_catalogs(
                    graph_id,
                    [Some("LIVES_IN".to_owned())],
                    std::iter::empty::<String>(),
                )
                .expect("resolve");
            assert_eq!(resolved.edge[0].endpoints, lives_in);
        }

        #[test]
        fn a_new_property_reaches_every_bound_graph_and_its_vocabulary() {
            let (store, graph_id) = typed_graph();
            apply("ALTER GRAPH TYPE gt ALTER NODE TYPE Person ADD PROPERTY age INT64, ADD NODE Company LABEL Company")
                .expect("alter");
            assert_eq!(
                person_properties(graph_id),
                [("name".to_owned(), false), ("age".to_owned(), false)]
            );
            assert!(store.lookup_property_id(graph_id, "age").is_ok());
            assert!(store.lookup_vertex_label_id(graph_id, "Company").is_ok());
        }

        #[test]
        fn not_null_waits_for_an_empty_label() {
            let (store, graph_id) = typed_graph();
            seed_vertex_live_count(&store, graph_id, "Person");
            let error = apply(
                "ALTER GRAPH TYPE gt ALTER NODE TYPE Person ADD PROPERTY email STRING NOT NULL",
            )
            .expect_err("live vertices have no email");
            assert!(error.to_string().contains("Person"), "{error}");
            let error = apply(
                "ALTER GRAPH TYPE gt ALTER NODE TYPE Person ALTER PROPERTY name SET NOT NULL",
            )
            .expect_err("live vertices may lack a name");
            assert!(error.to_string().contains("name"), "{error}");
            assert_eq!(person_properties(graph_id), [("name".to_owned(), false)]);
            // Nothing about a nullable property depends on the data.
            apply("ALTER GRAPH TYPE gt ALTER NODE TYPE Person ADD PROPERTY email STRING")
                .expect("nullable");
            // An empty label takes NOT NULL.
            apply("ALTER GRAPH TYPE gt ALTER NODE TYPE City ADD PROPERTY code STRING NOT NULL")
                .expect("empty label");
        }

        /// A node property declared INLINE gets a vertex column: a plan writing it carries the
        /// column's scalar, and one property has one type across node types (ADR 0150).
        #[test]
        fn node_inline_properties_resolve_to_vertex_columns() {
            use gleaph_graph_kernel::entry::EdgeInlinePropertyEncoding;
            use leaph_gql::ast::{Expr, ExprKind};
            use leaph_gql_planner::PhysicalPlan;
            use leaph_gql_planner::plan::{PlanOp, PropertyAssignment};

            let (store, graph_id) = typed_graph();
            apply("ALTER GRAPH TYPE gt ALTER NODE TYPE City ADD PROPERTY population INT64 INLINE")
                .expect("node inline on an empty label");
            let error = apply(
                "ALTER GRAPH TYPE gt ALTER NODE TYPE Person ADD PROPERTY population FLOAT64 INLINE",
            )
            .expect_err("a second type for the same column");
            assert!(error.to_string().contains("population"), "{error}");
            let error =
                apply("ALTER GRAPH TYPE gt ALTER NODE TYPE Person ADD PROPERTY bio STRING INLINE")
                    .expect_err("not a fixed-width scalar");
            assert!(error.to_string().contains("bio"), "{error}");

            let assign = |name: &str| PropertyAssignment {
                name: name.into(),
                value: Expr::new(ExprKind::Literal(leaph_gql::Value::Int64(1))),
            };
            let write = PhysicalPlan::from_ops(vec![PlanOp::InsertVertex {
                variable: None,
                labels: vec!["City".into()],
                properties: vec![assign("population"), assign("rank")],
            }]);
            let resolved = store
                .resolve_plan_properties(graph_id, std::slice::from_ref(&write))
                .expect("resolve");
            let columns = store
                .resolve_vertex_columns(graph_id, &resolved)
                .expect("columns");
            let population = store
                .lookup_property_id(graph_id, "population")
                .expect("interned");
            assert_eq!(columns.len(), 1);
            let column = &columns[0];
            assert_eq!(column.property_id, population);
            assert_eq!(column.profile.byte_width, 8);
            assert_eq!(column.profile.encoding, EdgeInlinePropertyEncoding::RawI64);
        }

        #[test]
        fn a_node_type_an_edge_type_connects_stays() {
            let (_store, graph_id) = typed_graph();
            apply("ALTER GRAPH TYPE gt DROP NODE TYPE City").expect_err("LIVES_IN connects City");
            apply("ALTER GRAPH TYPE gt DROP EDGE TYPE LivesIn, DROP NODE TYPE City")
                .expect("drop both");
            let schema = try_property_schema_for_graph_id(graph_id)
                .expect("schema")
                .expect("typed");
            assert!(schema.edge_endpoint_types("LIVES_IN").is_empty());
        }

        #[test]
        fn alter_graph_declares_a_label_that_already_has_vertices_only_if_its_data_fits() {
            let store = RouterStore::new();
            store.init_from_args(&test_init_args());
            let admin = Principal::from_slice(&[1; 29]);
            crate::facade::auth::grant_admins(&[admin]);
            register_test_graph(&store, admin, "g");
            let graph_id = lookup_graph_id("g").expect("graph id");
            store
                .admin_intern_vertex_label(admin, "g", "Person")
                .expect("label");
            seed_vertex_live_count(&store, graph_id, "Person");
            apply("ALTER GRAPH g ADD NODE Person LABEL Person { name STRING NOT NULL }")
                .expect_err("live Person vertices may lack a name");
            apply("ALTER GRAPH g ADD NODE Person LABEL Person { name STRING }")
                .expect("a nullable declaration fits any data");
            assert_eq!(person_properties(graph_id), [("name".to_owned(), false)]);
        }

        fn fills() -> Vec<crate::facade::stable::default_fills::DefaultFillJob> {
            crate::facade::stable::default_fills::scan_after(None, 64)
                .0
                .into_iter()
                .map(|(_, job)| job)
                .collect()
        }

        #[test]
        fn a_default_for_a_label_with_vertices_starts_a_fill_and_dropping_it_stops_the_fill() {
            use crate::facade::stable::default_fills::{DefaultFillStage, clear_for_test};
            clear_for_test();
            let (store, graph_id) = typed_graph();
            let admin = Principal::from_slice(&[1; 29]);
            futures::executor::block_on(store.admin_register_shard(
                admin,
                AdminRegisterShardArgs {
                    shard_id: ShardId::new(0),
                    graph_canister: graph_principal(1),
                    logical_graph_name: "g".into(),
                },
            ))
            .expect("register shard");
            // An empty label has nothing to fill.
            apply("ALTER GRAPH TYPE gt ALTER NODE TYPE City ADD PROPERTY code STRING DEFAULT 'x'")
                .expect("empty label");
            assert!(fills().is_empty());

            seed_vertex_live_count(&store, graph_id, "Person");
            apply("ALTER GRAPH TYPE gt ALTER NODE TYPE Person ADD PROPERTY score INT64 DEFAULT -3")
                .expect("literal default");
            let jobs = fills();
            assert_eq!(jobs.len(), 1);
            let job = &jobs[0];
            assert_eq!(
                job.label,
                store.lookup_vertex_label_id(graph_id, "Person").unwrap()
            );
            assert_eq!(
                job.property,
                store.lookup_property_id(graph_id, "score").unwrap()
            );
            assert_eq!(
                leaph_gql::Value::from_binary_bytes(&job.value).unwrap(),
                leaph_gql::Value::Int64(-3)
            );
            assert_eq!(job.stage, DefaultFillStage::Filling);
            assert_eq!(job.pending, vec![graph_principal(1)]);
            // Setting a default on a declared property leaves old vertices as they are.
            apply("ALTER GRAPH TYPE gt ALTER NODE TYPE Person ALTER PROPERTY name SET DEFAULT 'n'")
                .expect("set default");
            assert_eq!(fills().len(), 1);

            apply("ALTER GRAPH TYPE gt ALTER NODE TYPE Person DROP PROPERTY score").expect("drop");
            assert_eq!(fills()[0].stage, DefaultFillStage::Aborting);

            // Added and dropped in one statement: nothing to fill.
            apply(
                "ALTER GRAPH TYPE gt ALTER NODE TYPE Person ADD PROPERTY tmp INT64 DEFAULT 1, \
                 ALTER NODE TYPE Person DROP PROPERTY tmp",
            )
            .expect("add and drop");
            assert_eq!(fills().len(), 1);
            clear_for_test();
        }

        /// New rows get a declared default when they are written: the Router plans with the
        /// graph's type, so an `INSERT` that leaves the property unset writes the default.
        #[test]
        fn an_insert_writes_the_defaults_the_type_declares() {
            use leaph_gql_planner::plan::PlanOp;
            let (_store, graph_id) = typed_graph();
            apply("ALTER GRAPH TYPE gt ALTER NODE TYPE Person ADD PROPERTY score INT64 DEFAULT 7")
                .expect("alter");
            let open = leaph_gql::type_check::NoSchema;
            let mut typed = None;
            let schema = crate::facade::stable::graph_type_catalog::property_schema_for_planning(
                graph_id, &open, &mut typed,
            )
            .expect("schema");
            let plan = crate::gql::build_router_block_plan(
                &catalog_block_from("INSERT (:Person {name: 'a'})"),
                schema,
                &crate::planner_stats::RouterGraphStats::default(),
            )
            .expect("plan");
            let written: Vec<String> = plan
                .ops()
                .iter()
                .find_map(|op| match op {
                    PlanOp::InsertVertex { properties, .. } => Some(
                        properties
                            .iter()
                            .map(|property| property.name.to_string())
                            .collect(),
                    ),
                    _ => None,
                })
                .expect("insert");
            assert_eq!(written, ["name", "score"]);
        }

        #[test]
        fn a_default_old_elements_cannot_take_is_refused() {
            let (store, graph_id) = typed_graph();
            seed_vertex_live_count(&store, graph_id, "Person");
            let error = apply(
                "ALTER GRAPH TYPE gt ALTER NODE TYPE Person ADD PROPERTY seen DATETIME DEFAULT CURRENT_TIMESTAMP",
            )
            .expect_err("not a literal");
            assert!(error.to_string().contains("literal"), "{error}");
            let label = store.lookup_edge_label_id(graph_id, "LIVES_IN").unwrap();
            store.apply_label_stats_delta_payload(
                graph_id,
                ShardId::new(0),
                &LabelStatsDelta {
                    vertex: vec![],
                    edge: vec![(label, 1)],
                },
            );
            let error = apply(
                "ALTER GRAPH TYPE gt ALTER EDGE TYPE LivesIn ADD PROPERTY since INT64 DEFAULT 0",
            )
            .expect_err("live edges");
            assert!(error.to_string().contains("edges"), "{error}");
            apply("ALTER GRAPH TYPE gt ALTER EDGE TYPE LivesIn ADD PROPERTY since INT64")
                .expect("no default");
        }

        #[test]
        fn an_unknown_type_is_not_found() {
            let (_store, _graph_id) = typed_graph();
            assert!(matches!(
                apply("ALTER GRAPH TYPE nope DROP NODE TYPE City"),
                Err(RouterError::NotFound(_))
            ));
        }
    }
}

mod uniqueness_constraints {
    use crate::facade::stable::constraint_catalog::find_active_unique_constraint;
    use crate::facade::stable::constraint_name_catalog::lookup_constraint_name_id;
    use crate::facade::store::RouterStore;
    use crate::facade::store::catalog_test_support::{GRAPH, setup};
    use crate::state::RouterError;

    #[test]
    fn create_on_unused_label_succeeds_and_interns() {
        let (store, _admin, graph_id) = setup();
        // A read-only lookup must not intern the label.
        assert!(store.lookup_vertex_label_id(graph_id, "User").is_err());
        assert!(store.lookup_vertex_label_id(graph_id, "User").is_err());

        store
            .create_unique_constraint(graph_id, "user_email", false, "User", "email")
            .expect("create constraint");

        let label_id = store
            .lookup_vertex_label_id(graph_id, "User")
            .expect("label interned by CREATE");
        let property_id = store
            .lookup_property_id(graph_id, "email")
            .expect("property interned by CREATE");
        let name_id = lookup_constraint_name_id(graph_id, "user_email").expect("name interned");
        let (found_name, def) = find_active_unique_constraint(graph_id, label_id, property_id)
            .expect("constraint registered");
        assert_eq!(found_name, name_id);
        assert_eq!(def.vertex_label_id, label_id);
        assert_eq!(def.property_id, property_id);
    }

    #[test]
    fn existing_label_is_rejected_even_at_zero_live_count() {
        let (store, admin, graph_id) = setup();
        // An admin-interned label has zero live elements but must still be rejected.
        store
            .admin_intern_vertex_label(admin, GRAPH, "User")
            .expect("intern label");
        let err = store
            .create_unique_constraint(graph_id, "user_email", false, "User", "email")
            .unwrap_err();
        assert!(matches!(err, RouterError::Conflict(_)));
        assert!(lookup_constraint_name_id(graph_id, "user_email").is_none());
    }

    #[test]
    fn graph_type_interned_label_is_rejected() {
        let (store, _admin, graph_id) = setup();
        // Graph-type / catalog vocabulary interning uses this same commit path.
        RouterStore::commit_intern_vertex_label_name(graph_id, "User").expect("intern label");
        let err = store
            .create_unique_constraint(graph_id, "user_email", false, "User", "email")
            .unwrap_err();
        assert!(matches!(err, RouterError::Conflict(_)));
    }

    #[test]
    fn read_only_lookup_does_not_intern_label() {
        let (store, _admin, graph_id) = setup();
        assert!(store.lookup_vertex_label_id(graph_id, "Ghost").is_err());
        // Still absent → CREATE on it succeeds (would fail if the lookup had interned it).
        store
            .create_unique_constraint(graph_id, "ghost_key", false, "Ghost", "k")
            .expect("create constraint on still-unused label");
    }

    #[test]
    fn failed_create_leaves_no_partial_state() {
        let (store, _admin, graph_id) = setup();
        store
            .create_unique_constraint(graph_id, "dup", false, "Account", "handle")
            .expect("create first");
        // Reusing the same constraint name on a different brand-new label must fail in the
        // read-only preflight (name already defined) before any catalog mutation.
        let err = store
            .create_unique_constraint(graph_id, "dup", false, "Member", "code")
            .unwrap_err();
        assert!(matches!(err, RouterError::Conflict(_)));
        // The would-be new label and property were never interned, and no constraint exists.
        assert!(store.lookup_vertex_label_id(graph_id, "Member").is_err());
        assert!(store.lookup_property_id(graph_id, "code").is_err());
    }

    #[test]
    fn drop_then_recreate_on_same_label_is_rejected() {
        let (store, _admin, graph_id) = setup();
        store
            .create_unique_constraint(graph_id, "c", false, "User", "email")
            .expect("create");
        store
            .begin_drop_unique_constraint(graph_id, "c", false)
            .expect("drop");
        // The label remains interned while the constraint is Dropping, so re-CREATE with a new name
        // on the same label is rejected by the declare-on-empty (brand-new-label) contract.
        let err = store
            .create_unique_constraint(graph_id, "c2", false, "User", "email")
            .unwrap_err();
        assert!(matches!(err, RouterError::Conflict(_)));
    }

    #[test]
    fn recreate_same_name_while_dropping_is_rejected() {
        let (store, _admin, graph_id) = setup();
        store
            .create_unique_constraint(graph_id, "c", false, "User", "email")
            .expect("create");
        store
            .begin_drop_unique_constraint(graph_id, "c", false)
            .expect("drop");
        // The same name is a tombstone while Dropping: re-CREATE (even on a brand-new label, even
        // with IF NOT EXISTS) is rejected transiently until the drain completes (Removed).
        let err = store
            .create_unique_constraint(graph_id, "c", false, "Member", "code")
            .unwrap_err();
        assert!(matches!(err, RouterError::Conflict(_)), "{err:?}");
        let err = store
            .create_unique_constraint(graph_id, "c", true, "Member", "code")
            .unwrap_err();
        assert!(
            matches!(err, RouterError::Conflict(_)),
            "IF NOT EXISTS does not bypass the tombstone, got {err:?}"
        );
    }
}

// -----------------------------------------------------------------------------
// ADR 0034: inline edge scalar schema tests
// -----------------------------------------------------------------------------

use crate::facade::stable::edge_inline_property_profiles::{
    EdgeInlinePropertySchemaRecord, InlineScalarType,
};

#[test]
fn inline_scalar_schema_creates_label_property_and_record() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let graph_id = tenant_main_graph_id();

    store
        .commit_set_edge_label_inline_scalar_schema(
            graph_id,
            "ROAD",
            "distance",
            InlineScalarType::F32,
        )
        .expect("create inline scalar schema");

    let label_id = store.lookup_edge_label_id(graph_id, "ROAD").expect("label");
    let property_id = store
        .lookup_property_id(graph_id, "distance")
        .expect("property");
    let record = ROUTER_EDGE_INLINE_PROPERTY_PROFILES
        .with_borrow(|s| s.get_record(graph_id, label_id))
        .expect("schema record");
    assert_eq!(
        record,
        EdgeInlinePropertySchemaRecord::InlineScalar {
            property_id,
            scalar_type: InlineScalarType::F32,
        }
    );
    assert_eq!(
        ROUTER_EDGE_INLINE_PROPERTY_PROFILES.with_borrow(|s| s.get_profile(graph_id, label_id)),
        InlineScalarType::F32.edge_inline_property_profile()
    );
}

#[test]
fn inline_scalar_schema_is_idempotent() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let graph_id = tenant_main_graph_id();

    store
        .commit_set_edge_label_inline_scalar_schema(
            graph_id,
            "ROAD",
            "distance",
            InlineScalarType::F32,
        )
        .expect("first");
    store
        .commit_set_edge_label_inline_scalar_schema(
            graph_id,
            "ROAD",
            "distance",
            InlineScalarType::F32,
        )
        .expect("idempotent");
}

#[test]
fn inline_scalar_schema_conflicts_on_different_scalar() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let graph_id = tenant_main_graph_id();

    store
        .commit_set_edge_label_inline_scalar_schema(
            graph_id,
            "ROAD",
            "distance",
            InlineScalarType::F32,
        )
        .expect("first");
    let err = store
        .commit_set_edge_label_inline_scalar_schema(
            graph_id,
            "ROAD",
            "distance",
            InlineScalarType::F64,
        )
        .expect_err("conflict");
    assert!(matches!(err, RouterError::Conflict(_)), "{err:?}");
}

#[test]
fn inline_scalar_schema_conflicts_on_second_property() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let graph_id = tenant_main_graph_id();

    store
        .commit_set_edge_label_inline_scalar_schema(
            graph_id,
            "ROAD",
            "distance",
            InlineScalarType::F32,
        )
        .expect("first");
    RouterStore::commit_intern_property_name(graph_id, "time").expect("property");
    let err = store
        .commit_set_edge_label_inline_scalar_schema(graph_id, "ROAD", "time", InlineScalarType::U32)
        .expect_err("conflict");
    assert!(matches!(err, RouterError::Conflict(_)), "{err:?}");
}

// -----------------------------------------------------------------------------
// ADR 0034: inline edge STRUCT schema tests
// -----------------------------------------------------------------------------

use crate::facade::stable::edge_inline_property_profiles::InlineStructLayout;
use gleaph_graph_kernel::plan_exec::MutationId;

#[test]
fn inline_struct_schema_creates_label_property_and_record() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.struct");
    let graph_id = lookup_graph_id("tenant.struct").expect("graph");

    store
        .commit_set_edge_label_inline_struct_schema(
            graph_id,
            "AFFINITY",
            "stats",
            vec![
                crate::facade::stable::edge_inline_property_profiles::InlineStructFieldSpec {
                    name: "score".into(),
                    scalar_type: InlineScalarType::F32,
                },
                crate::facade::stable::edge_inline_property_profiles::InlineStructFieldSpec {
                    name: "confidence".into(),
                    scalar_type: InlineScalarType::F32,
                },
                crate::facade::stable::edge_inline_property_profiles::InlineStructFieldSpec {
                    name: "updated_at".into(),
                    scalar_type: InlineScalarType::U64,
                },
            ],
        )
        .expect("create inline struct schema");

    let label_id = store
        .lookup_edge_label_id(graph_id, "AFFINITY")
        .expect("label");
    let property_id = store
        .lookup_property_id(graph_id, "stats")
        .expect("property");
    let record = ROUTER_EDGE_INLINE_PROPERTY_PROFILES
        .with_borrow(|s| s.get_record(graph_id, label_id))
        .expect("schema record");
    let layout = InlineStructLayout::from_fields(vec![
        ("score".into(), InlineScalarType::F32),
        ("confidence".into(), InlineScalarType::F32),
        ("updated_at".into(), InlineScalarType::U64),
    ])
    .expect("layout");
    assert_eq!(
        record,
        EdgeInlinePropertySchemaRecord::InlineStruct {
            property_id,
            field_specs: layout.field_specs().to_vec(),
        }
    );
    assert_eq!(
        ROUTER_EDGE_INLINE_PROPERTY_PROFILES.with_borrow(|s| s.get_profile(graph_id, label_id)),
        EdgeInlinePropertyProfile::opaque_bytes(16)
    );

    // Slice 25: the resolved wire projection derived from the canonical record must contain the
    // exact physical field layout; Graph validates it but never persists it.
    let (wire_profile, wire_schema) = ROUTER_EDGE_INLINE_PROPERTY_PROFILES
        .with_borrow(|s| s.get_profile_and_inline_schema(graph_id, label_id));
    assert_eq!(wire_profile, EdgeInlinePropertyProfile::opaque_bytes(16));
    let schema = wire_schema.expect("struct schema projected");
    assert_eq!(schema.property_id(), property_id);
    let ResolvedInlineSchema::Struct { fields, .. } = schema else {
        panic!("expected struct schema");
    };
    assert_eq!(fields.len(), 3);
    assert_eq!(fields[0].name, "score");
    assert_eq!(fields[0].byte_offset, 0);
    assert_eq!(
        fields[0].profile,
        InlineScalarType::F32.edge_inline_property_profile()
    );
    assert_eq!(fields[1].name, "confidence");
    assert_eq!(fields[1].byte_offset, 4);
    assert_eq!(
        fields[1].profile,
        InlineScalarType::F32.edge_inline_property_profile()
    );
    assert_eq!(fields[2].name, "updated_at");
    assert_eq!(fields[2].byte_offset, 8);
    assert_eq!(
        fields[2].profile,
        InlineScalarType::U64.edge_inline_property_profile()
    );
}

#[test]
fn inline_struct_schema_is_idempotent() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.struct_idem");
    let graph_id = lookup_graph_id("tenant.struct_idem").expect("graph");

    let fields = vec![
        crate::facade::stable::edge_inline_property_profiles::InlineStructFieldSpec {
            name: "score".into(),
            scalar_type: InlineScalarType::F32,
        },
        crate::facade::stable::edge_inline_property_profiles::InlineStructFieldSpec {
            name: "confidence".into(),
            scalar_type: InlineScalarType::F32,
        },
    ];

    store
        .commit_set_edge_label_inline_struct_schema(graph_id, "AFFINITY", "stats", fields.clone())
        .expect("first");
    store
        .commit_set_edge_label_inline_struct_schema(graph_id, "AFFINITY", "stats", fields)
        .expect("idempotent");
}

#[test]
fn inline_struct_schema_conflicts_with_scalar() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.struct_scalar_conflict");
    let graph_id = lookup_graph_id("tenant.struct_scalar_conflict").expect("graph");

    store
        .commit_set_edge_label_inline_scalar_schema(
            graph_id,
            "AFFINITY",
            "stats",
            InlineScalarType::F32,
        )
        .expect("scalar");

    let err = store
        .commit_set_edge_label_inline_struct_schema(
            graph_id,
            "AFFINITY",
            "stats",
            vec![
                crate::facade::stable::edge_inline_property_profiles::InlineStructFieldSpec {
                    name: "score".into(),
                    scalar_type: InlineScalarType::F32,
                },
            ],
        )
        .expect_err("conflict");
    assert!(matches!(err, RouterError::Conflict(_)), "{err:?}");
}

#[test]
fn inline_scalar_schema_conflicts_with_struct() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.scalar_struct_conflict");
    let graph_id = lookup_graph_id("tenant.scalar_struct_conflict").expect("graph");

    store
        .commit_set_edge_label_inline_struct_schema(
            graph_id,
            "AFFINITY",
            "stats",
            vec![
                crate::facade::stable::edge_inline_property_profiles::InlineStructFieldSpec {
                    name: "score".into(),
                    scalar_type: InlineScalarType::F32,
                },
            ],
        )
        .expect("struct");

    let err = store
        .commit_set_edge_label_inline_scalar_schema(
            graph_id,
            "AFFINITY",
            "stats",
            InlineScalarType::F32,
        )
        .expect_err("conflict");
    assert!(matches!(err, RouterError::Conflict(_)), "{err:?}");
}

#[test]
fn inline_struct_schema_conflicts_on_reordered_fields() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.struct_reorder");
    let graph_id = lookup_graph_id("tenant.struct_reorder").expect("graph");

    store
        .commit_set_edge_label_inline_struct_schema(
            graph_id,
            "AFFINITY",
            "stats",
            vec![
                crate::facade::stable::edge_inline_property_profiles::InlineStructFieldSpec {
                    name: "a".into(),
                    scalar_type: InlineScalarType::U8,
                },
                crate::facade::stable::edge_inline_property_profiles::InlineStructFieldSpec {
                    name: "b".into(),
                    scalar_type: InlineScalarType::U16,
                },
            ],
        )
        .expect("first");

    let err = store
        .commit_set_edge_label_inline_struct_schema(
            graph_id,
            "AFFINITY",
            "stats",
            vec![
                crate::facade::stable::edge_inline_property_profiles::InlineStructFieldSpec {
                    name: "b".into(),
                    scalar_type: InlineScalarType::U16,
                },
                crate::facade::stable::edge_inline_property_profiles::InlineStructFieldSpec {
                    name: "a".into(),
                    scalar_type: InlineScalarType::U8,
                },
            ],
        )
        .expect_err("conflict");
    assert!(matches!(err, RouterError::Conflict(_)), "{err:?}");
}

#[test]
fn inline_struct_schema_failure_leaves_no_catalog_mutation() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.struct_no_partial");
    let graph_id = lookup_graph_id("tenant.struct_no_partial").expect("graph");

    let err = store
        .commit_set_edge_label_inline_struct_schema(graph_id, "AFFINITY", "stats", vec![])
        .expect_err("empty struct rejected");
    assert!(
        matches!(err, RouterError::InvalidArgument(_)),
        "expected InvalidArgument, got {err:?}"
    );

    // Neither the edge label nor the property name was interned by the failed commit.
    assert!(store.lookup_edge_label_id(graph_id, "AFFINITY").is_err());
    assert!(store.lookup_property_id(graph_id, "stats").is_err());
}

#[test]
fn inline_struct_schema_rejects_invalid_field_name() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.struct_bad_field");
    let graph_id = lookup_graph_id("tenant.struct_bad_field").expect("graph");

    let long_name = "a".repeat(300);
    let err = store
        .commit_set_edge_label_inline_struct_schema(
            graph_id,
            "AFFINITY",
            "stats",
            vec![
                crate::facade::stable::edge_inline_property_profiles::InlineStructFieldSpec {
                    name: long_name,
                    scalar_type: InlineScalarType::U8,
                },
            ],
        )
        .expect_err("invalid field name");
    assert!(
        matches!(err, RouterError::InvalidArgument(_)),
        "expected InvalidArgument, got {err:?}"
    );
    assert!(store.lookup_edge_label_id(graph_id, "AFFINITY").is_err());
    assert!(store.lookup_property_id(graph_id, "stats").is_err());
}

#[test]
fn inline_struct_schema_record_too_large_leaves_no_catalog_mutation() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.struct_record_too_large");
    let graph_id = lookup_graph_id("tenant.struct_record_too_large").expect("graph");

    // Build a struct whose encoded stable record exceeds the 1024-byte envelope.
    let mut fields = Vec::new();
    for i in 0..64 {
        fields.push(
            crate::facade::stable::edge_inline_property_profiles::InlineStructFieldSpec {
                name: format!("very_long_field_name_to_inflate_record_size_{i:03}"),
                scalar_type: InlineScalarType::U8,
            },
        );
    }
    let err = store
        .commit_set_edge_label_inline_struct_schema(graph_id, "AFFINITY", "stats", fields)
        .expect_err("record-too-large struct rejected");
    assert!(
        matches!(err, RouterError::InvalidArgument(_)),
        "expected InvalidArgument, got {err:?}"
    );

    // Catalog preflight must reject before interning the label or property.
    assert!(store.lookup_edge_label_id(graph_id, "AFFINITY").is_err());
    assert!(store.lookup_property_id(graph_id, "stats").is_err());
}

// === ADR 0035 provisioning-request catalog tests =================================

#[cfg(test)]
mod provisioning_tests {
    use super::super::provisioning::{
        ClearError, CompletionError, InsertError, InsertionOutcome, RouterProvisioningRequestStore,
    };
    use crate::facade::stable::ROUTER_PROVISIONING_INTENT_LOCK;
    use crate::facade::store::RouterStore;
    use crate::init::RouterInitArgs;
    use crate::types::{
        CreatedResource, IntentLockOwner, LogicalResource, ProvisionRequest, ProvisionResult,
        ProvisionResultOutcome, ProvisionableResource, ProvisioningIntentKey,
        ProvisioningRequestKey, RouterProvisioningRequest, RouterProvisioningRequestState,
        RouterRegistrationAck, RouterRegistrationAckResponse,
    };
    use candid::{Decode, Encode, Principal};
    use gleaph_graph_kernel::entry::GraphId;
    use gleaph_graph_kernel::federation::{IndexClusterId, ShardId};
    use gleaph_graph_kernel::provisioning::DeploymentId;
    use ic_stable_structures::Storable;

    fn store() -> RouterProvisioningRequestStore {
        // Reset the broader router store state so provisioning maps are clear.
        let router = RouterStore::new();
        router.init_from_args(&RouterInitArgs {
            issuing_principal: Principal::anonymous(),
            initial_admins: vec![],
            provision_canister: None,
        });
        RouterProvisioningRequestStore::new()
    }

    fn test_deployment_id(label: &str) -> DeploymentId {
        let principal = Principal::from_text(label).unwrap_or_else(|_| {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(label.as_bytes());
            let mut bytes = [0u8; 29];
            bytes.copy_from_slice(&digest[..29]);
            Principal::from_slice(&bytes)
        });
        DeploymentId::new(principal)
    }

    fn test_request_id(label: &str) -> [u8; 32] {
        let mut id = [0u8; 32];
        let bytes = label.as_bytes();
        let n = bytes.len().min(32);
        id[..n].copy_from_slice(&bytes[..n]);
        id
    }

    fn sample_request_for(
        deployment_id: &str,
        request_id: &str,
        _fingerprint: &str,
        graph_name: &str,
        requested_resources: Vec<ProvisionableResource>,
    ) -> RouterProvisioningRequest {
        let request_id = test_request_id(request_id);
        let deployment_id = test_deployment_id(deployment_id);
        let request = ProvisionRequest {
            deployment_id,
            request_id,
            intent_key: ProvisioningIntentKey::new(
                deployment_id,
                requested_resources[0].logical_resource,
            ),
            reserved_graph_id: Some(GraphId::from_raw(7)),
            graph_name: graph_name.to_owned(),
            install_args: requested_resources.iter().map(|_| vec![]).collect(),
            requested_resources,
            authorized_caller: Principal::from_slice(&[2; 29]),
            controller_mode: gleaph_graph_kernel::provisioning::ControllerMode::SelfCustody,
        };
        RouterProvisioningRequest {
            request_id,
            caller: Principal::from_slice(&[1; 29]),
            owner: Principal::from_slice(&[2; 29]),
            admins: Default::default(),
            provision_target: Principal::from_slice(&[3; 29]),
            resolved_request_bytes: Encode!(&request).expect("encode sample envelope"),
            state: RouterProvisioningRequestState::Pending,
            created_at_ns: 42,
        }
    }

    fn sample_request(request_id: &str, fingerprint: &str) -> RouterProvisioningRequest {
        sample_request_for(
            "deploy-a",
            request_id,
            fingerprint,
            "tenant.main",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
            }],
        )
    }

    fn owner(request_id: &str, deployment_id: &str, _fingerprint: &str) -> IntentLockOwner {
        IntentLockOwner::new(ProvisioningRequestKey::new(
            &test_request_id(request_id),
            test_deployment_id(deployment_id),
        ))
    }

    #[test]
    fn insert_returns_inserted_outcome_for_fresh_record() {
        let s = store();
        let req = sample_request("req-1", "fp-1");
        let outcome = s
            .insert(test_deployment_id("deploy-a"), req.clone())
            .expect("insert");
        assert!(matches!(outcome, InsertionOutcome::Inserted(_)));
        let key =
            ProvisioningRequestKey::new(&test_request_id("req-1"), test_deployment_id("deploy-a"));
        let got = s.get_by_request_id(&key).expect("exists");
        assert_eq!(got, req);
    }

    #[test]
    fn retry_compares_full_semantic_identity_and_stored_target_bytes() {
        let s = store();
        let req = sample_request("req-1", "fp-1");
        let first = s
            .insert(test_deployment_id("deploy-a"), req.clone())
            .expect("first");
        let InsertionOutcome::Inserted(first_record) = first else {
            panic!("first insert must be Inserted");
        };
        let second = s
            .insert(test_deployment_id("deploy-a"), req.clone())
            .expect("second");
        assert_eq!(second, InsertionOutcome::Existing(first_record.clone()));
        assert_eq!(first_record.request_id, test_request_id("req-1"));
        // Canonical store and derived index must still contain the first record.
        let key =
            ProvisioningRequestKey::new(&test_request_id("req-1"), test_deployment_id("deploy-a"));
        assert_eq!(s.get_by_request_id(&key), Some(first_record.clone()));
        let listed = s.list_by_graph(test_deployment_id("deploy-a"), "tenant.main");
        assert_eq!(listed, vec![first_record.clone()]);
        let mut altered = req;
        altered.provision_target = Principal::from_slice(&[9; 29]);
        assert_eq!(
            s.insert(test_deployment_id("deploy-a"), altered),
            Err(InsertError::IdentityConflict)
        );
        let stored = s.get_by_request_id(&key).unwrap();
        assert_eq!(stored.provision_target, first_record.provision_target);
        assert_eq!(
            stored.resolved_request_bytes,
            first_record.resolved_request_bytes
        );
    }

    #[test]
    fn list_by_graph_returns_only_matching_graph() {
        let s = store();
        let req_a = sample_request_for(
            "deploy-a",
            "req-a",
            "fp-a",
            "graph-a",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
            }],
        );
        let req_b = sample_request_for(
            "deploy-a",
            "req-b",
            "fp-b",
            "graph-b",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(1)),
            }],
        );
        s.insert(test_deployment_id("deploy-a"), req_a.clone())
            .expect("insert a");
        s.insert(test_deployment_id("deploy-a"), req_b.clone())
            .expect("insert b");
        let listed = s.list_by_graph(test_deployment_id("deploy-a"), "graph-a");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0], req_a);
    }

    #[test]
    fn intent_lock_acquire() {
        let s = store();
        let req = sample_request("req-1", "fp-1");
        let key = ProvisioningIntentKey::new(
            test_deployment_id("deploy-a"),
            LogicalResource::GraphShard(ShardId::new(0)),
        );
        assert!(!s.intent_locked(&key, &owner("req-1", "deploy-a", "fp-1")));
        s.insert(test_deployment_id("deploy-a"), req)
            .expect("insert");
        assert!(s.intent_locked(&key, &owner("req-1", "deploy-a", "fp-1")));
    }

    #[test]
    fn intent_lock_release() {
        let s = store();
        let req = sample_request("req-1", "fp-1");
        let key = ProvisioningIntentKey::new(
            test_deployment_id("deploy-a"),
            LogicalResource::GraphShard(ShardId::new(0)),
        );
        s.insert(test_deployment_id("deploy-a"), req)
            .expect("insert");
        assert!(s.intent_locked(&key, &owner("req-1", "deploy-a", "fp-1")));
        s.clear_request(&ProvisioningRequestKey::new(
            &test_request_id("req-1"),
            test_deployment_id("deploy-a"),
        ))
        .expect("clear");
        assert!(!s.intent_locked(&key, &owner("req-1", "deploy-a", "fp-1")));
    }

    #[test]
    fn cross_request_intent_exclusion_does_not_mutate_b() {
        let s = store();
        let req_a = sample_request_for(
            "deploy-a",
            "req-a",
            "fp-a",
            "graph-x",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
            }],
        );
        s.insert(test_deployment_id("deploy-a"), req_a.clone())
            .expect("insert a");
        let intent_key = ProvisioningIntentKey::new(
            test_deployment_id("deploy-a"),
            LogicalResource::GraphShard(ShardId::new(0)),
        );
        let req_b = sample_request_for(
            "deploy-a",
            "req-b",
            "fp-b",
            "graph-x",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
            }],
        );
        let err = s
            .insert(test_deployment_id("deploy-a"), req_b.clone())
            .expect_err("intent conflict");
        assert_eq!(err, InsertError::IntentConflict);
        // B's canonical record and graph-index entry must not exist.
        assert!(
            s.get_by_request_id(&ProvisioningRequestKey::new(
                &test_request_id("req-b"),
                test_deployment_id("deploy-a")
            ))
            .is_none()
        );
        let listed = s.list_by_graph(test_deployment_id("deploy-a"), "graph-x");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].request_id, test_request_id("req-a"));
        // A's intent lock and canonical record must remain untouched.
        assert!(s.intent_locked(&intent_key, &owner("req-a", "deploy-a", "fp-a")));
        assert_eq!(
            s.get_by_request_id(&ProvisioningRequestKey::new(
                &test_request_id("req-a"),
                test_deployment_id("deploy-a")
            ))
            .map(|r| r.request_id),
            Some(test_request_id("req-a"))
        );
    }

    #[test]
    fn multi_resource_lock_lifecycle() {
        let s = store();
        let req = sample_request_for(
            "deploy-a",
            "req-m",
            "fp-m",
            "tenant.main",
            vec![
                ProvisionableResource {
                    logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
                },
                ProvisionableResource {
                    logical_resource: LogicalResource::PropertyIndex(IndexClusterId::new(0)),
                },
            ],
        );
        s.insert(test_deployment_id("deploy-a"), req.clone())
            .expect("insert");
        let key1 = ProvisioningIntentKey::new(
            test_deployment_id("deploy-a"),
            LogicalResource::GraphShard(ShardId::new(0)),
        );
        let key2 = ProvisioningIntentKey::new(
            test_deployment_id("deploy-a"),
            LogicalResource::PropertyIndex(IndexClusterId::new(0)),
        );
        assert!(s.intent_locked(&key1, &owner("req-m", "deploy-a", "fp-m")));
        assert!(s.intent_locked(&key2, &owner("req-m", "deploy-a", "fp-m")));
        s.clear_request(&ProvisioningRequestKey::new(
            &test_request_id("req-m"),
            test_deployment_id("deploy-a"),
        ))
        .expect("clear");
        assert!(!s.intent_locked(&key1, &owner("req-m", "deploy-a", "fp-m")));
        assert!(!s.intent_locked(&key2, &owner("req-m", "deploy-a", "fp-m")));
    }

    #[test]
    fn duplicate_intent_in_one_request_rejects_without_mutation() {
        let s = store();
        let req = sample_request_for(
            "deploy-a",
            "req-d",
            "fp-d",
            "tenant.main",
            vec![
                ProvisionableResource {
                    logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
                },
                ProvisionableResource {
                    logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
                },
            ],
        );
        let err = s
            .insert(test_deployment_id("deploy-a"), req.clone())
            .expect_err("duplicate intent");
        assert_eq!(err, InsertError::InvalidDuplicateIntent);
        assert!(
            s.get_by_request_id(&ProvisioningRequestKey::new(
                &test_request_id("req-d"),
                test_deployment_id("deploy-a")
            ))
            .is_none()
        );
        assert!(
            s.list_by_graph(test_deployment_id("deploy-a"), "tenant.main")
                .is_empty()
        );
        let key = ProvisioningIntentKey::new(
            test_deployment_id("deploy-a"),
            LogicalResource::GraphShard(ShardId::new(0)),
        );
        assert!(!s.intent_locked(&key, &owner("req-d", "deploy-a", "fp-d")));
    }

    #[test]
    fn provision_request_candid_roundtrip() {
        let req = ProvisionRequest {
            deployment_id: test_deployment_id("deploy-a"),
            request_id: test_request_id("req-1"),
            intent_key: ProvisioningIntentKey::new(
                test_deployment_id("deploy-a"),
                LogicalResource::GraphShard(ShardId::new(0)),
            ),
            reserved_graph_id: Some(GraphId::from_raw(7)),
            graph_name: "tenant.main".to_owned(),
            requested_resources: vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
            }],
            install_args: vec![vec![0u8; 0]],
            authorized_caller: Principal::from_slice(&[2; 29]),
            controller_mode: gleaph_graph_kernel::provisioning::ControllerMode::SelfCustody,
        };
        let bytes = candid::Encode!(&req).expect("encode");
        let decoded = candid::Decode!(bytes.as_slice(), ProvisionRequest).expect("decode");
        assert_eq!(decoded, req);
    }

    #[test]
    fn provision_result_candid_roundtrip() {
        let result = ProvisionResult {
            request_id: test_request_id("req-1"),
            release_id: Some("rel-1".to_owned()),
            created_resources: vec![CreatedResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
                canister_id: Principal::from_slice(&[4; 29]),
                artifact_hash: [0xDE; 32],
            }],
            terminal_outcome: ProvisionResultOutcome::Installed,
        };
        let bytes = candid::Encode!(&result).expect("encode");
        let decoded = candid::Decode!(bytes.as_slice(), ProvisionResult).expect("decode");
        assert_eq!(decoded, result);
    }

    #[test]
    fn router_registration_ack_candid_roundtrip() {
        let ack = RouterRegistrationAck {
            deployment_id: test_deployment_id("deploy-1"),
            request_id: test_request_id("req-1"),
        };
        let bytes = candid::Encode!(&ack).expect("encode");
        let decoded = candid::Decode!(bytes.as_slice(), RouterRegistrationAck).expect("decode");
        assert_eq!(decoded, ack);
        let response = RouterRegistrationAckResponse::Replay;
        let bytes = candid::Encode!(&response).expect("encode response");
        let decoded = candid::Decode!(bytes.as_slice(), RouterRegistrationAckResponse)
            .expect("decode response");
        assert_eq!(decoded, response);
    }
    #[test]
    fn clear_request_absent_returns_not_found() {
        let s = store();
        let absent_key = ProvisioningRequestKey {
            request_id: test_request_id("does-not-exist"),
            deployment_id: test_deployment_id("deploy-none"),
        };
        assert_eq!(s.clear_request(&absent_key), Err(ClearError::NotFound));
    }
    #[test]
    fn list_by_graph_handles_max_unicode_request_id() {
        let s = store();
        // Request id starting with U+10FFFF followed by suffix — sorts above naive U+10FFFF sentinel.
        let req_sentinel = sample_request_for(
            "deploy-sentinel",
            "\u{10ffff}req",
            "fp-sentinel",
            "graph-sentinel",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
            }],
        );
        s.insert(test_deployment_id("deploy-sentinel"), req_sentinel.clone())
            .expect("insert sentinel");
        // Normal request in the same graph.
        let req_normal = sample_request_for(
            "deploy-sentinel",
            "normal-req",
            "fp-normal",
            "graph-sentinel",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(1)),
            }],
        );
        s.insert(test_deployment_id("deploy-sentinel"), req_normal.clone())
            .expect("insert normal");
        // Same request_id in a different deployment must not leak into the result.
        let req_other_deploy = sample_request_for(
            "deploy-other",
            "\u{10ffff}req",
            "fp-other",
            "graph-sentinel",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
            }],
        );
        s.insert(test_deployment_id("deploy-other"), req_other_deploy)
            .expect("insert other deploy");
        // Same request_id in a neighboring graph under the same deployment must not leak.
        let req_other_graph = sample_request_for(
            "deploy-sentinel",
            "\u{10ffff}z",
            "fp-graph",
            "graph-sentinelz",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(2)),
            }],
        );
        s.insert(test_deployment_id("deploy-sentinel"), req_other_graph)
            .expect("insert other graph");
        let listed = s.list_by_graph(test_deployment_id("deploy-sentinel"), "graph-sentinel");
        assert_eq!(
            listed.len(),
            2,
            "U+10FFFF request_id must not be silently omitted"
        );
        assert!(
            listed
                .iter()
                .any(|r| r.request_id == test_request_id("\u{10ffff}req"))
        );
        assert!(
            listed
                .iter()
                .any(|r| r.request_id == test_request_id("normal-req"))
        );
    }

    fn sample_awaiting(
        s: &RouterProvisioningRequestStore,
        deployment_id: &str,
        request_id: &str,
    ) -> RouterProvisioningRequest {
        let mut req = sample_request_for(
            deployment_id,
            request_id,
            "fp-await",
            "tenant.main",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
            }],
        );
        req.state = RouterProvisioningRequestState::AwaitingAck;
        s.insert(test_deployment_id(deployment_id), req.clone())
            .expect("insert awaiting");
        req
    }

    #[test]
    fn versionless_completion_releases_only_owned_map47_lock() {
        let s = store();
        let deployment_id = "deploy-ack";
        let request_id = "req-ack";
        sample_awaiting(&s, deployment_id, request_id);

        let key = ProvisioningRequestKey::new(
            &test_request_id(request_id),
            test_deployment_id(deployment_id),
        );
        let record = s.complete_request(&key).expect("complete request");
        assert_eq!(record.state, RouterProvisioningRequestState::Completed);

        let intent_key = ProvisioningIntentKey::new(
            test_deployment_id(deployment_id),
            LogicalResource::GraphShard(ShardId::new(0)),
        );
        assert!(
            !s.intent_locked(&intent_key, &owner(request_id, deployment_id, "fp-await")),
            "intent lock released after Completed"
        );
    }

    #[test]
    fn completion_replay_on_completed_is_idempotent() {
        let s = store();
        let deployment_id = "deploy-replay";
        let request_id = "req-replay";
        sample_awaiting(&s, deployment_id, request_id);

        let key = ProvisioningRequestKey::new(
            &test_request_id(request_id),
            test_deployment_id(deployment_id),
        );
        let first = s.complete_request(&key).expect("first completion");
        let second = s.complete_request(&key).expect("replay completion");
        assert_eq!(first, second);
    }

    #[test]
    fn completed_replay_ignores_later_foreign_lock() {
        let s = store();
        let deployment_id = "deploy-conflict";
        let request_id = "req-conflict";
        sample_awaiting(&s, deployment_id, request_id);

        let key = ProvisioningRequestKey::new(
            &test_request_id(request_id),
            test_deployment_id(deployment_id),
        );
        s.complete_request(&key).expect("first completion");
        let intent = ProvisioningIntentKey::new(
            test_deployment_id(deployment_id),
            LogicalResource::GraphShard(ShardId::new(0)),
        );
        let foreign = IntentLockOwner::new(ProvisioningRequestKey::new(
            &test_request_id("foreign"),
            test_deployment_id(deployment_id),
        ));
        ROUTER_PROVISIONING_INTENT_LOCK.with_borrow_mut(|locks| {
            locks.insert(intent.clone(), foreign.clone());
        });
        assert_eq!(
            s.complete_request(&key).unwrap().state,
            RouterProvisioningRequestState::Completed
        );
        assert!(s.intent_locked(&intent, &foreign));
    }

    #[test]
    fn complete_request_accepts_versionless_completed_record() {
        let deployment_id = "deploy-nover";
        let request_id = "req-nover";
        let mut req = sample_request_for(
            deployment_id,
            request_id,
            "fp-nover",
            "tenant.main",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
            }],
        );
        req.state = RouterProvisioningRequestState::Completed;
        let s = store();
        s.insert(test_deployment_id(deployment_id), req)
            .expect("insert completed no version");

        let key = ProvisioningRequestKey::new(
            &test_request_id(request_id),
            test_deployment_id(deployment_id),
        );
        assert_eq!(
            s.complete_request(&key).unwrap().state,
            RouterProvisioningRequestState::Completed
        );
    }

    #[test]
    fn complete_request_rejects_non_awaiting_non_completed() {
        let deployment_id = "deploy-pending";
        let request_id = "req-pending";
        let mut req = sample_request_for(
            deployment_id,
            request_id,
            "fp-pending",
            "tenant.main",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
            }],
        );
        req.state = RouterProvisioningRequestState::Pending;
        let s = store();
        s.insert(test_deployment_id(deployment_id), req)
            .expect("insert pending");

        let key = ProvisioningRequestKey::new(
            &test_request_id(request_id),
            test_deployment_id(deployment_id),
        );
        let err = s
            .complete_request(&key)
            .expect_err("Pending must be invalid state");
        assert!(
            matches!(err, CompletionError::InvalidState(_)),
            "expected InvalidState, got {err:?}"
        );
    }

    #[test]
    fn completion_preflight_rejects_missing_locks() {
        let deployment_id = "deploy-missing-locks";
        let request_id = "req-missing-locks";
        let mut req = sample_request_for(
            deployment_id,
            request_id,
            "fp-missing-locks",
            "tenant.main",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
            }],
        );
        req.state = RouterProvisioningRequestState::AwaitingAck;
        let s = store();
        s.insert(test_deployment_id(deployment_id), req)
            .expect("insert awaiting");

        // Manually release the intent lock to simulate corruption.
        let intent_key = ProvisioningIntentKey::new(
            test_deployment_id(deployment_id),
            LogicalResource::GraphShard(ShardId::new(0)),
        );
        ROUTER_PROVISIONING_INTENT_LOCK.with_borrow_mut(|locks| {
            locks.remove(&intent_key);
        });

        let key = ProvisioningRequestKey::new(
            &test_request_id(request_id),
            test_deployment_id(deployment_id),
        );
        let err = s
            .complete_request(&key)
            .expect_err("missing locks must be invalid state");
        assert!(
            matches!(err, CompletionError::InvalidState(_)),
            "expected InvalidState, got {err:?}"
        );

        // The record must remain AwaitingAck; no partial write happened before the preflight.
        let record = s.get_by_request_id(&key).expect("record still exists");
        assert_eq!(record.state, RouterProvisioningRequestState::AwaitingAck);
    }

    #[test]
    fn completion_preflight_rejects_lock_with_wrong_owner() {
        let deployment_id = "deploy-wrong-owner";
        let request_id = "req-wrong-owner";
        let mut req = sample_request_for(
            deployment_id,
            request_id,
            "fp-wrong-owner",
            "tenant.main",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
            }],
        );
        req.state = RouterProvisioningRequestState::AwaitingAck;
        let s = store();
        s.insert(test_deployment_id(deployment_id), req)
            .expect("insert awaiting");

        // Replace the rightful owner with an impostor that holds the same resource.
        let intent_key = ProvisioningIntentKey::new(
            test_deployment_id(deployment_id),
            LogicalResource::GraphShard(ShardId::new(0)),
        );
        let impostor = IntentLockOwner::new(ProvisioningRequestKey::new(
            &test_request_id("other-request"),
            test_deployment_id(deployment_id),
        ));
        ROUTER_PROVISIONING_INTENT_LOCK.with_borrow_mut(|locks| {
            locks.insert(intent_key.clone(), impostor);
        });

        let key = ProvisioningRequestKey::new(
            &test_request_id(request_id),
            test_deployment_id(deployment_id),
        );
        let err = s
            .complete_request(&key)
            .expect_err("wrong owner must be invalid state");
        assert!(
            matches!(err, CompletionError::InvalidState(_)),
            "expected InvalidState, got {err:?}"
        );

        // No partial write: record stays AwaitingAck.
        let record = s.get_by_request_id(&key).expect("record still exists");
        assert_eq!(record.state, RouterProvisioningRequestState::AwaitingAck);
    }

    #[test]
    fn release_intent_locks_owned_by_does_not_remove_foreign_lock() {
        let deployment_id = "deploy-foreign-lock";
        let request_id = "req-foreign-lock";
        let mut req = sample_request_for(
            deployment_id,
            request_id,
            "fp-foreign-lock",
            "tenant.main",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
            }],
        );
        req.state = RouterProvisioningRequestState::AwaitingAck;
        let s = store();
        s.insert(test_deployment_id(deployment_id), req)
            .expect("insert awaiting");

        // A foreign request holds the same resource. This can only happen in a corrupt
        // scenario because `insert` preflight rejects conflicting locks; we force it to
        // test that release is owner-scoped.
        let intent_key = ProvisioningIntentKey::new(
            test_deployment_id(deployment_id),
            LogicalResource::GraphShard(ShardId::new(0)),
        );
        let foreign = IntentLockOwner::new(ProvisioningRequestKey::new(
            &test_request_id("foreign-request"),
            test_deployment_id(deployment_id),
        ));
        ROUTER_PROVISIONING_INTENT_LOCK.with_borrow_mut(|locks| {
            locks.insert(intent_key.clone(), foreign.clone());
        });

        // Releasing locks for the local record must leave the foreign lock intact.
        let local_record = s
            .get_by_request_id(&ProvisioningRequestKey::new(
                &test_request_id(request_id),
                test_deployment_id(deployment_id),
            ))
            .expect("local record");
        s.release_intent_locks_owned_by(test_deployment_id(deployment_id), &local_record);
        assert!(
            s.intent_locked(&intent_key, &foreign),
            "foreign intent lock must survive owner-scoped release"
        );
    }

    #[test]
    fn completion_not_found_for_missing_record() {
        let s = store();
        let key = ProvisioningRequestKey::new(
            &test_request_id("no-such"),
            test_deployment_id("deploy-none"),
        );
        let err = s
            .complete_request(&key)
            .expect_err("missing record must be NotFound");
        assert!(
            matches!(err, CompletionError::NotFound(_)),
            "expected NotFound, got {err:?}"
        );
    }

    #[test]
    fn rollback_if_inserted_and_awaiting_preserves_completed_record() {
        let s = store();
        let deployment_id = "deploy-rollback-completed";
        let request_id = "req-rollback-completed";
        let mut req = sample_request_for(
            deployment_id,
            request_id,
            "fp-rollback-completed",
            "tenant.main",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
            }],
        );
        req.state = RouterProvisioningRequestState::AwaitingAck;
        let outcome = s
            .insert(test_deployment_id(deployment_id), req)
            .expect("insert awaiting");
        assert!(matches!(outcome, InsertionOutcome::Inserted(_)));

        let key = ProvisioningRequestKey::new(
            &test_request_id(request_id),
            test_deployment_id(deployment_id),
        );
        s.complete_request(&key).expect("complete request");

        // A retry whose outbound send failed must not delete the durable Completed record.
        s.rollback_if_inserted_and_awaiting(&key, &outcome);

        let record = s.get_by_request_id(&key).expect("record still exists");
        assert_eq!(record.state, RouterProvisioningRequestState::Completed);
    }

    #[test]
    fn rollback_if_inserted_and_awaiting_removes_fresh_awaiting_record() {
        let s = store();
        let deployment_id = "deploy-rollback-awaiting";
        let request_id = "req-rollback-awaiting";
        let mut req = sample_request_for(
            deployment_id,
            request_id,
            "fp-rollback-awaiting",
            "tenant.main",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
            }],
        );
        req.state = RouterProvisioningRequestState::AwaitingAck;
        let outcome = s
            .insert(test_deployment_id(deployment_id), req)
            .expect("insert awaiting");
        assert!(matches!(outcome, InsertionOutcome::Inserted(_)));

        let key = ProvisioningRequestKey::new(
            &test_request_id(request_id),
            test_deployment_id(deployment_id),
        );
        let record = s.get_by_request_id(&key).expect("record exists");
        assert_eq!(record.state, RouterProvisioningRequestState::AwaitingAck);

        // Simulate send-failure rollback via the invocation-owned guard: clear only because
        // the current operation inserted the record and it is still AwaitingAck.
        s.rollback_if_inserted_and_awaiting(&key, &outcome);
        assert!(s.get_by_request_id(&key).is_none());

        let intent_key = ProvisioningIntentKey::new(
            test_deployment_id(deployment_id),
            LogicalResource::GraphShard(ShardId::new(0)),
        );
        assert!(
            !s.intent_locked(
                &intent_key,
                &owner(request_id, deployment_id, "fp-rollback-awaiting"),
            ),
            "intent lock released after rollback"
        );
    }

    #[test]
    fn rollback_if_inserted_and_awaiting_preserves_pre_existing_awaiting_record() {
        let s = store();
        let deployment_id = "deploy-rollback-preexisting";
        let request_id = "req-rollback-preexisting";
        let mut req = sample_request_for(
            deployment_id,
            request_id,
            "fp-preexisting",
            "tenant.main",
            vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
            }],
        );
        req.state = RouterProvisioningRequestState::AwaitingAck;

        // First invocation creates the AwaitingAck record and holds the locks.
        let first_outcome = s
            .insert(test_deployment_id(deployment_id), req.clone())
            .expect("first insert");
        assert!(matches!(first_outcome, InsertionOutcome::Inserted(_)));

        // Retry with the same fingerprint returns the existing record (idempotent insert).
        let second_outcome = s
            .insert(test_deployment_id(deployment_id), req.clone())
            .expect("retry insert");
        assert!(matches!(second_outcome, InsertionOutcome::Existing(_)));

        let key = ProvisioningRequestKey::new(
            &test_request_id(request_id),
            test_deployment_id(deployment_id),
        );

        // A transient send failure during the retry must NOT undo the prior invocation's work.
        s.rollback_if_inserted_and_awaiting(&key, &second_outcome);

        let record = s
            .get_by_request_id(&key)
            .expect("pre-existing AwaitingAck record survives");
        assert_eq!(record.state, RouterProvisioningRequestState::AwaitingAck);

        let intent_key = ProvisioningIntentKey::new(
            test_deployment_id(deployment_id),
            LogicalResource::GraphShard(ShardId::new(0)),
        );
        assert!(
            s.intent_locked(
                &intent_key,
                &owner(request_id, deployment_id, "fp-preexisting"),
            ),
            "pre-existing intent lock remains held"
        );
    }

    #[test]
    fn map45_round_trip_preserves_full_graph_identity_and_envelope_bytes() {
        let record = sample_request("stable-req", "stable-envelope");
        let bytes = record.to_bytes();
        let decoded = RouterProvisioningRequest::from_bytes(bytes);
        assert_eq!(decoded, record);
    }
}

mod register_graph_provisioning_guard {
    use super::*;
    use crate::init::RouterInitArgs;
    use crate::types::ProvisioningState;

    fn setup_store() -> (RouterStore, Principal) {
        let store = RouterStore::new();
        store.init_from_args(&RouterInitArgs {
            issuing_principal: Principal::from_slice(&[1; 29]),
            initial_admins: vec![],
            provision_canister: None,
        });
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        (store, admin)
    }

    #[test]
    fn provisioning_guard_blocks_pending_and_failed_but_allows_none() {
        let (store, admin) = setup_store();
        register_test_graph(&store, admin, "tenant.main");

        // None -> data-plane resolution succeeds.
        store
            .resolve_graph_id("tenant.main")
            .expect("None resolves");
        store
            .resolve_graph_id_authorized("tenant.main", admin)
            .expect("None resolves authorized");

        // Pending -> data-plane resolution rejected at every shared resolver.
        store
            .admin_set_graph_provisioning_state(
                admin,
                "tenant.main",
                ProvisioningState::Pending {
                    request_id: "r-1".into(),
                },
            )
            .expect("set pending");
        let err = store
            .resolve_graph_id("tenant.main")
            .expect_err("pending blocked");
        assert!(matches!(err, RouterError::GraphUnavailable));
        let err = store
            .resolve_graph_id_authorized("tenant.main", admin)
            .expect_err("pending blocked authorized");
        assert!(matches!(err, RouterError::GraphUnavailable));

        // Failed -> still blocked.
        store
            .admin_set_graph_provisioning_state(
                admin,
                "tenant.main",
                ProvisioningState::Failed {
                    request_id: "r-1".into(),
                    reason: "boom".into(),
                },
            )
            .expect("set failed");
        let err = store
            .resolve_graph_id("tenant.main")
            .expect_err("failed blocked");
        assert!(matches!(err, RouterError::GraphUnavailable));

        // Pending -> None transition restores resolvability (the Slice B ack path).
        store
            .admin_set_graph_provisioning_state(admin, "tenant.main", ProvisioningState::None)
            .expect("set none");
        store
            .resolve_graph_id("tenant.main")
            .expect("None resolves again");

        // Operators still see the entry while blocked (get_graph path is not gated).
        store
            .admin_set_graph_provisioning_state(
                admin,
                "tenant.main",
                ProvisioningState::Pending {
                    request_id: "r-2".into(),
                },
            )
            .expect("set pending");
        let entry = store
            .get_graph_operator("tenant.main", admin)
            .expect("operator read sees pending graph");
        assert_eq!(
            entry.graph_id,
            lookup_graph_id("tenant.main").expect("tenant.main")
        );
    }

    #[test]
    fn duplicate_graph_name_is_conflict_and_existing_state_survives() {
        let (store, admin) = setup_store();
        register_test_graph(&store, admin, "tenant.main");
        futures::executor::block_on(store.admin_register_shard(
            admin,
            AdminRegisterShardArgs {
                shard_id: ShardId::new(0),
                graph_canister: Principal::from_slice(&[7; 29]),
                logical_graph_name: "tenant.main".into(),
            },
        ))
        .expect("register first shard");
        futures::executor::block_on(store.admin_attach_index_shard(
            admin,
            crate::types::AdminAttachIndexShardArgs {
                logical_graph_name: "tenant.main".into(),
                shard_id: ShardId::new(0),
                index_canister: Principal::from_slice(&[8; 29]),
            },
        ))
        .expect("attach index");

        let dup = GraphRegistryEntry {
            graph_id: GraphId::from_raw(0),
            canister_id: Principal::from_slice(&[9; 29]),
            owner: admin,
            admins: BTreeSet::new(),
            status: GraphStatus::Active,
            version: 1,
            updated_at_ns: 0,
            provisioning_state: ProvisioningState::None,
            is_home: false,
        };
        let err = store
            .admin_register_graph(admin, dup, "tenant.main")
            .expect_err("duplicate graph name rejected");
        assert!(matches!(err, RouterError::Conflict(_)));

        // The pre-existing entry and its shard survive unchanged.
        let entry = store
            .get_graph_operator("tenant.main", admin)
            .expect("original entry survives");
        assert_eq!(entry.canister_id, Principal::management_canister());
        assert_eq!(
            store
                .list_shards_for_graph("tenant.main")
                .expect("shards")
                .len(),
            1,
            "the original shard registration survives the rejected duplicate"
        );
    }

    #[test]
    fn shard_id_must_match_router_dense_allocation() {
        let (store, admin) = setup_store();
        register_test_graph(&store, admin, "tenant.main");

        // The Router allocates graph-local dense shard ids; a caller-chosen id that does not
        // match the next allocation is rejected, not silently accepted.
        let err = futures::executor::block_on(store.admin_register_shard(
            admin,
            AdminRegisterShardArgs {
                shard_id: ShardId::new(3),
                graph_canister: Principal::from_slice(&[7; 29]),
                logical_graph_name: "tenant.main".into(),
            },
        ))
        .expect_err("wrong shard id rejected");
        assert!(matches!(err, RouterError::Conflict(_)));
        assert!(
            store
                .list_shards_for_graph("tenant.main")
                .expect("shards")
                .is_empty(),
            "no shard is registered when allocation does not match"
        );
    }
}

mod graph_summary_views {
    use super::*;
    use gleaph_graph_kernel::federation::IndexSyncStatus;

    fn setup_one_shard(store: &RouterStore, admin: Principal) {
        register_test_graph(store, admin, "tenant.main");
        futures::executor::block_on(store.admin_register_shard(
            admin,
            AdminRegisterShardArgs {
                shard_id: ShardId::new(0),
                graph_canister: graph_principal(1),
                logical_graph_name: "tenant.main".into(),
            },
        ))
        .expect("register shard 0");
        futures::executor::block_on(store.admin_attach_index_shard(
            admin,
            crate::types::AdminAttachIndexShardArgs {
                logical_graph_name: "tenant.main".into(),
                shard_id: ShardId::new(0),
                index_canister: graph_principal(2),
            },
        ))
        .expect("attach index");
    }

    #[test]
    fn list_graph_summaries_are_registry_local() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        setup_one_shard(&store, admin);
        register_test_graph(&store, admin, "tenant.b");

        let summaries = store
            .list_graph_summaries(admin)
            .expect("registry-local summaries");
        assert_eq!(summaries.len(), 2);
        let main = summaries
            .iter()
            .find(|s| s.graph_name == "tenant.main")
            .expect("tenant.main summary");
        assert_eq!(main.shard_count, 1);
        assert_eq!(main.status, GraphStatus::Active);
        assert_eq!(main.provisioning_state, ProvisioningState::None);
        let b = summaries
            .iter()
            .find(|s| s.graph_name == "tenant.b")
            .expect("tenant.b summary");
        assert_eq!(b.shard_count, 0);
    }

    #[test]
    fn graph_health_view_is_best_effort_with_notes_and_summary() {
        let store = RouterStore::new();
        store.init_from_args(&test_init_args());
        let admin = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[admin]);
        setup_one_shard(&store, admin);

        // Native builds: the per-shard status forward fails closed -> an unreachable note, not an
        // error, and the summary rows are still populated.
        let health = futures::executor::block_on(store.graph_health_view(
            admin,
            "tenant.main",
            crate::graph_client::index_sync_status,
        ))
        .expect("health view is best-effort");
        assert_eq!(health.graph.graph_name, "tenant.main");
        assert_eq!(health.graph.shard_count, 1);
        assert_eq!(health.reachable_shard_count, 0);
        assert!(!health.index_sync_converged);
        assert_eq!(health.vector_index_count, 0);
        assert!(health.unhealthy_vector_indexes.is_empty());
        assert_eq!(health.notes.len(), 1);
        assert!(health.notes[0].contains("unreachable"));

        // A converging forward reports reachable + converged with no notes.
        let health =
            futures::executor::block_on(store.graph_health_view(admin, "tenant.main", |_| async {
                Ok(IndexSyncStatus::new(0, 0))
            }))
            .expect("health view with converging shard");
        assert_eq!(health.reachable_shard_count, 1);
        assert!(health.index_sync_converged);
        assert!(health.notes.is_empty());
    }
}

/// A plan that hands over whole elements (`RETURN n`, `keys(n)`) gets every property and label of
/// the graph, since the shard names what it returns from these tables; any other plan gets only
/// what it names.
#[test]
fn resolve_plan_names_every_property_and_label_for_whole_elements() {
    let store = RouterStore::new();
    store.init_from_args(&test_init_args());
    let admin = Principal::from_slice(&[1; 29]);
    crate::facade::auth::grant_admins(&[admin]);
    register_test_graph(&store, admin, "tenant.main");
    let graph_id = tenant_main_graph_id();
    for name in ["name", "age"] {
        RouterStore::commit_intern_property_name(graph_id, name).expect("property");
    }
    let plan = |gql: &str| {
        let program = leaph_gql::parser::parse(gql).expect("parse");
        let block = program
            .transaction_activity
            .and_then(|activity| activity.body)
            .expect("statement block");
        leaph_gql_planner::build_block_plan(&block, None).expect("plan")
    };
    let names = |gql: &str| {
        let mut names: Vec<String> = store
            .resolve_plan_properties(graph_id, &[plan(gql)])
            .expect("resolve")
            .properties
            .into_iter()
            .map(|property| property.name)
            .collect();
        names.sort();
        names
    };
    assert_eq!(names("MATCH (n) RETURN keys(n) AS k"), ["age", "name"]);
    assert_eq!(names("MATCH (n) RETURN n"), ["age", "name"]);
    assert_eq!(
        names("MATCH (n) RETURN properties(n).age AS a"),
        ["age", "name"]
    );
    assert_eq!(names("MATCH (n) RETURN n.age AS a"), ["age"]);

    RouterStore::commit_intern_vertex_label_name(graph_id, "Person").expect("vertex label");
    RouterStore::commit_intern_vertex_label_name(graph_id, "City").expect("vertex label");
    RouterStore::commit_intern_edge_label_name(graph_id, "LIVES_IN").expect("edge label");
    let labels = |gql: &str| {
        let table = store
            .resolve_plan_labels(graph_id, &[plan(gql)])
            .expect("resolve labels");
        let mut vertex: Vec<String> = table.vertex.into_iter().map(|label| label.name).collect();
        vertex.sort();
        let edge: Vec<String> = table.edge.into_iter().map(|label| label.name).collect();
        (vertex, edge)
    };
    assert_eq!(
        labels("MATCH (n:Person) RETURN n"),
        (
            vec!["City".to_owned(), "Person".to_owned()],
            vec!["LIVES_IN".to_owned()]
        )
    );
    assert_eq!(
        labels("MATCH (n:Person) RETURN n.age AS a"),
        (vec!["Person".to_owned()], Vec::new())
    );
}
