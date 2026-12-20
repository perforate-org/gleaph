use super::*;
use crate::edge_key::EdgePostingKey;
use crate::facade::stable::memory::{ActiveShardDetach, IndexOwnershipConfig};
use crate::facade::stable::{INDEX_EDGE_POSTINGS, INDEX_OWNERSHIP_CONFIG, INDEX_VERTEX_POSTINGS};
use crate::facade::store::property_postings::equal_sieve_dense_threshold_met;
use crate::init::IndexInitArgs;
use crate::state::IndexError;
use candid::{Encode, Principal};
use gleaph_gql_ic::PrincipalValue;
use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::federation::{IndexPurgeKind, ShardDetachStepResult, ShardId};
use gleaph_graph_kernel::index::MAX_EQUALITY_INTERSECTION_ARMS;
use gleaph_graph_kernel::index::{
    EdgePostingCursor, EdgePostingHit, IndexEqualSpec, IndexIntersectionResult,
    IntersectionPostingCursor, LabelIntersectionPageRequest, LabelLookupPageRequest,
    LabelPostingCursor, LookupEdgeEqualBatchRequest, LookupEdgeEqualPageRequest,
    LookupEdgeRangePageRequest, LookupEqualBatchRequest, LookupEqualPageForLabelRequest,
    LookupEqualPageRequest, LookupIntersectionPageForLabelRequest, LookupIntersectionPageRequest,
    LookupPropertyIntersectionPageRequest, LookupRangeIntersectionPageForLabelRequest,
    LookupRangeIntersectionPageRequest, LookupRangePageForLabelRequest, LookupRangePageRequest,
    LookupValuePostingCountPageRequest, PhysicalIndexId, PostingHit, PostingHitPage,
    PostingRangeRequest, PropertyPostingCursor, ValuePostingCount, ValuePostingCountCursor,
};
use leaph_gql::{Value, value_to_index_key_bytes};

const TEST_PHYSICAL_INDEX_ID: PhysicalIndexId = PhysicalIndexId::new(1).expect("test physical id");

impl IndexStore {
    fn test_posting_insert(
        &self,
        caller: Principal,
        shard_id: ShardId,
        property_id: u32,
        value: Vec<u8>,
        vertex_id: u32,
    ) -> Result<(), IndexError> {
        self.posting_insert(
            caller,
            shard_id,
            TEST_PHYSICAL_INDEX_ID,
            property_id,
            value,
            vertex_id,
        )
    }

    fn test_posting_remove(
        &self,
        caller: Principal,
        shard_id: ShardId,
        property_id: u32,
        value: Vec<u8>,
        vertex_id: u32,
    ) -> Result<(), IndexError> {
        self.posting_remove(
            caller,
            shard_id,
            TEST_PHYSICAL_INDEX_ID,
            property_id,
            value,
            vertex_id,
        )
    }

    fn test_lookup_equal(
        &self,
        property_id: u32,
        value: &[u8],
    ) -> Result<Vec<PostingHit>, IndexError> {
        self.lookup_equal(TEST_PHYSICAL_INDEX_ID, property_id, value)
    }

    fn test_lookup_range(
        &self,
        property_id: u32,
        request: &PostingRangeRequest,
    ) -> Result<Vec<PostingHit>, IndexError> {
        self.lookup_range(TEST_PHYSICAL_INDEX_ID, property_id, request)
    }

    fn test_count_postings_by_value(
        &self,
        property_id: u32,
        min_count: u64,
        max_groups: usize,
        vertex_filter: Option<&nohash_hasher::IntSet<u64>>,
    ) -> Vec<ValuePostingCount> {
        self.count_postings_by_value(
            TEST_PHYSICAL_INDEX_ID,
            property_id,
            min_count,
            max_groups,
            vertex_filter,
        )
    }

    fn test_edge_posting_insert(
        &self,
        caller: Principal,
        key: EdgePostingKey,
    ) -> Result<(), IndexError> {
        self.edge_posting_insert(caller, key)
    }

    fn test_edge_posting_remove(
        &self,
        caller: Principal,
        key: EdgePostingKey,
    ) -> Result<(), IndexError> {
        self.edge_posting_remove(caller, key)
    }

    fn test_lookup_edge_equal(
        &self,
        property_id: u32,
        value: &[u8],
        label_id: Option<u16>,
    ) -> Result<Vec<EdgePostingHit>, IndexError> {
        self.lookup_edge_equal(TEST_PHYSICAL_INDEX_ID, property_id, value, label_id)
    }
}

fn index_key(value: Value) -> Vec<u8> {
    value_to_index_key_bytes(&value).unwrap().unwrap()
}

fn test_router() -> Principal {
    Principal::from_slice(&[9])
}

fn init_test_store(store: &IndexStore) -> Principal {
    let router = test_router();
    store
        .init_from_args(&IndexInitArgs {
            router_canister: router,
        })
        .expect("non-anonymous router init");
    router
}

fn attach_shard_canister(
    store: &IndexStore,
    router: Principal,
    shard_id: ShardId,
    shard_canister: Principal,
) {
    const INDEX_GROUP_SIZE: u32 = 2;
    let group_index = shard_id.raw() / INDEX_GROUP_SIZE;
    store
        .admin_attach_shard_canister(
            router,
            GraphId::from_raw(1),
            INDEX_GROUP_SIZE,
            group_index,
            shard_id,
            shard_canister,
        )
        .expect("attach shard canister");
}

#[test]
fn count_postings_by_value_groups_across_shards() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    let shard_b = Principal::from_slice(&[2]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);
    attach_shard_canister(&store, router, ShardId::new(1), shard_b);

    let property_id = 42;
    let us = index_key(Value::Text("US".into()));
    let uk = index_key(Value::Text("UK".into()));
    for (shard, owner, vid) in [
        (ShardId::new(0), shard_a, 1),
        (ShardId::new(0), shard_a, 2),
        (ShardId::new(1), shard_b, 3),
        (ShardId::new(0), shard_a, 4),
    ] {
        store
            .test_posting_insert(owner, shard, property_id, us.clone(), vid)
            .expect("insert us");
    }
    store
        .test_posting_insert(shard_a, ShardId::new(0), property_id, uk.clone(), 5)
        .expect("insert uk");

    let counts = store.test_count_postings_by_value(property_id, 2, 100, None);
    assert_eq!(counts.len(), 1);
    assert_eq!(counts[0].encoded_value, us);
    assert_eq!(counts[0].count, 4);

    let all = store.test_count_postings_by_value(property_id, 1, 100, None);
    assert_eq!(all.len(), 2);
}

#[test]
fn count_postings_by_value_respects_vertex_filter() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    let property_id = 42;
    let us = index_key(Value::Text("US".into()));
    let uk = index_key(Value::Text("UK".into()));
    store
        .test_posting_insert(shard_a, ShardId::new(0), property_id, us.clone(), 1)
        .expect("us");
    store
        .test_posting_insert(shard_a, ShardId::new(0), property_id, us.clone(), 2)
        .expect("us");
    store
        .test_posting_insert(shard_a, ShardId::new(0), property_id, uk.clone(), 3)
        .expect("uk");

    let mut filter = nohash_hasher::IntSet::default();
    filter.insert(pack_posting_vertex(ShardId::new(0), 1));
    let counts = store.test_count_postings_by_value(property_id, 1, 100, Some(&filter));
    assert_eq!(counts.len(), 1);
    assert_eq!(counts[0].encoded_value, us);
    assert_eq!(counts[0].count, 1);
}

#[test]
fn count_postings_by_value_page_resumes_after_value_cursor() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);

    for (value, vertex_id) in [(b"a", 1), (b"a", 2), (b"b", 3), (b"c", 4)] {
        store
            .test_posting_insert(shard, ShardId::new(0), 42, value.to_vec(), vertex_id)
            .expect("posting");
    }

    let first = store.count_postings_by_value_page(&LookupValuePostingCountPageRequest {
        physical_index_id: TEST_PHYSICAL_INDEX_ID,
        property_id: 42,
        min_count: 1,
        vertex_filter_packed: None,
        after: None,
        limit: 2,
    });
    assert_eq!(
        first
            .counts
            .iter()
            .map(|count| count.encoded_value.clone())
            .collect::<Vec<_>>(),
        vec![b"a".to_vec(), b"b".to_vec()]
    );
    assert!(!first.done);

    let second = store.count_postings_by_value_page(&LookupValuePostingCountPageRequest {
        physical_index_id: TEST_PHYSICAL_INDEX_ID,
        property_id: 42,
        min_count: 1,
        vertex_filter_packed: None,
        after: first.next,
        limit: 2,
    });
    assert_eq!(second.counts[0].encoded_value, b"c");
    assert!(second.done);
}

#[test]
fn count_postings_by_value_page_applies_label_filter_and_clamps_limit() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);
    store
        .label_posting_insert(shard, ShardId::new(0), 7, 1)
        .expect("label 1");
    store
        .label_posting_insert(shard, ShardId::new(0), 7, 3)
        .expect("label 3");
    for (value, vertex_id) in [(b"a", 1), (b"b", 2), (b"c", 3)] {
        store
            .test_posting_insert(shard, ShardId::new(0), 42, value.to_vec(), vertex_id)
            .expect("posting");
    }

    let page = store.count_postings_by_value_for_label_page(
        &LookupValuePostingCountPageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 42,
            min_count: 1,
            vertex_filter_packed: None,
            after: Some(ValuePostingCountCursor {
                encoded_value: b"a".to_vec(),
            }),
            limit: u32::MAX,
        },
        7,
    );
    assert_eq!(
        page.counts
            .iter()
            .map(|count| count.encoded_value.clone())
            .collect::<Vec<_>>(),
        vec![b"c".to_vec()]
    );
    assert!(page.done);
}

#[test]
fn insert_and_lookup_equal() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    store
        .test_posting_insert(shard_principal, ShardId::new(0), 42, b"v".to_vec(), 100)
        .expect("insert");

    let hits = store.test_lookup_equal(42, b"v").expect("lookup_equal");
    assert_eq!(
        hits,
        vec![PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 100
        }]
    );
}

#[test]
fn physical_index_namespaces_are_isolated_idempotent_and_purged_independently() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    let shard_id = ShardId::new(0);
    attach_shard_canister(&store, router, shard_id, shard);

    let index_a = PhysicalIndexId::new(11).expect("non-zero physical index id");
    let index_b = PhysicalIndexId::new(12).expect("non-zero physical index id");

    for physical_index_id in [index_a, index_a, index_b] {
        store
            .posting_insert(shard, shard_id, physical_index_id, 42, b"same".to_vec(), 7)
            .expect("insert namespaced vertex posting");
        store
            .edge_posting_insert(
                shard,
                EdgePostingKey {
                    physical_index_id,
                    property_id: 42,
                    value: b"same".to_vec(),
                    label_id: 3,
                    shard_id,
                    owner_vertex_id: 7,
                    target: 0,
                    slot_index: 0,
                },
            )
            .expect("insert namespaced edge posting");
    }

    assert_eq!(store.lookup_equal(index_a, 42, b"same").unwrap().len(), 1);
    assert_eq!(store.lookup_equal(index_b, 42, b"same").unwrap().len(), 1);
    assert_eq!(
        store
            .lookup_edge_equal(index_a, 42, b"same", Some(3))
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        store
            .lookup_edge_equal(index_b, 42, b"same", Some(3))
            .unwrap()
            .len(),
        1
    );

    let vertex_purge = store
        .purge_property_postings_step_for_test(index_a, IndexPurgeKind::Vertex, 42, 0, None, 100)
        .unwrap();
    assert!(vertex_purge.done());
    assert_eq!(vertex_purge.removed, 1);
    let edge_purge = store
        .purge_property_postings_step_for_test(index_a, IndexPurgeKind::Edge, 42, 3, None, 100)
        .unwrap();
    assert!(edge_purge.done());
    assert_eq!(edge_purge.removed, 1);

    assert!(store.lookup_equal(index_a, 42, b"same").unwrap().is_empty());
    assert_eq!(store.lookup_equal(index_b, 42, b"same").unwrap().len(), 1);
    assert!(
        store
            .lookup_edge_equal(index_a, 42, b"same", Some(3))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .lookup_edge_equal(index_b, 42, b"same", Some(3))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn namespaced_postings_survive_stable_reopen_in_separate_vertex_and_edge_regions() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    let shard_id = ShardId::new(0);
    attach_shard_canister(&store, router, shard_id, shard);

    let vertex_index_id = PhysicalIndexId::new(21).expect("non-zero physical index id");
    let edge_index_id = PhysicalIndexId::new(22).expect("non-zero physical index id");
    store
        .posting_insert(shard, shard_id, vertex_index_id, 5, b"vertex".to_vec(), 9)
        .expect("insert vertex posting");
    store
        .edge_posting_insert(
            shard,
            EdgePostingKey {
                physical_index_id: edge_index_id,
                property_id: 5,
                value: b"edge".to_vec(),
                label_id: 3,
                shard_id,
                owner_vertex_id: 9,
                target: 0,
                slot_index: 0,
            },
        )
        .expect("insert edge posting");

    let vertex_key = crate::key::PostingKey {
        physical_index_id: vertex_index_id,
        property_id: 5,
        value: b"vertex".to_vec(),
        shard_id,
        vertex_id: 9,
    };
    let edge_key = EdgePostingKey {
        physical_index_id: edge_index_id,
        property_id: 5,
        value: b"edge".to_vec(),
        label_id: 3,
        shard_id,
        owner_vertex_id: 9,
        target: 0,
        slot_index: 0,
    };

    let reopened_vertex = crate::facade::stable::memory::init_index_vertex_postings();
    let reopened_edge = crate::facade::stable::memory::init_index_edge_postings();
    assert!(reopened_vertex.contains(&vertex_key));
    assert!(reopened_edge.contains(&edge_key));
    assert_eq!(reopened_vertex.len(), 1);
    assert_eq!(reopened_edge.len(), 1);
}

#[test]
fn insert_and_lookup_equal_principal_value_index_key() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    let p = Principal::from_text("aaaaa-aa").expect("management id");
    let key = index_key(Value::from(PrincipalValue(p)));

    store
        .test_posting_insert(shard_principal, ShardId::new(0), 42, key.clone(), 100)
        .expect("insert");

    let hits = store.test_lookup_equal(42, &key).expect("lookup_equal");
    assert_eq!(
        hits,
        vec![PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 100
        }]
    );
}

#[test]
fn lookup_range_ge_and_lt_use_encoded_lex_order() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    for (vid, val) in [
        (100u32, vec![1u8]),
        (200u32, vec![2u8]),
        (300u32, vec![3u8]),
    ] {
        store
            .test_posting_insert(shard_principal, ShardId::new(0), 42, val, vid)
            .expect("insert");
    }

    let mut ge2: Vec<u32> = store
        .test_lookup_range(42, &PostingRangeRequest::Ge(vec![2]))
        .expect("lookup_range")
        .into_iter()
        .map(|h| h.vertex_id)
        .collect();
    ge2.sort_unstable();
    assert_eq!(ge2, vec![200, 300]);

    let mut lt2: Vec<u32> = store
        .test_lookup_range(42, &PostingRangeRequest::Lt(vec![2]))
        .expect("lookup_range")
        .into_iter()
        .map(|h| h.vertex_id)
        .collect();
    lt2.sort_unstable();
    assert_eq!(lt2, vec![100]);
}

#[test]
fn lookup_range_respects_sortable_value_key_boundaries() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    for (vid, value) in [
        (10u32, Value::Int64(-1)),
        (20u32, Value::Uint8(0)),
        (30u32, Value::Int16(5)),
        (40u32, Value::Uint64(9)),
    ] {
        store
            .test_posting_insert(shard_principal, ShardId::new(0), 42, index_key(value), vid)
            .expect("insert");
    }

    let five = index_key(Value::Uint8(5));
    let mut ge5: Vec<u32> = store
        .test_lookup_range(42, &PostingRangeRequest::Ge(five.clone()))
        .expect("lookup_range")
        .into_iter()
        .map(|h| h.vertex_id)
        .collect();
    ge5.sort_unstable();
    assert_eq!(ge5, vec![30, 40]);

    let mut lt5: Vec<u32> = store
        .test_lookup_range(42, &PostingRangeRequest::Lt(five))
        .expect("lookup_range")
        .into_iter()
        .map(|h| h.vertex_id)
        .collect();
    lt5.sort_unstable();
    assert_eq!(lt5, vec![10, 20]);
}

#[test]
fn lookup_range_text_prefix_boundaries_are_exact() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    for (vid, value) in [
        (1u32, Value::Text("a".into())),
        (2u32, Value::Text("a\0".into())),
        (3u32, Value::Text("aa".into())),
    ] {
        store
            .test_posting_insert(shard_principal, ShardId::new(0), 77, index_key(value), vid)
            .expect("insert");
    }

    let a = index_key(Value::Text("a".into()));
    assert_eq!(
        store.test_lookup_equal(77, &a).expect("lookup_equal")[0].vertex_id,
        1
    );

    let mut gt_a: Vec<u32> = store
        .test_lookup_range(77, &PostingRangeRequest::Gt(a))
        .expect("lookup_range")
        .into_iter()
        .map(|h| h.vertex_id)
        .collect();
    gt_a.sort_unstable();
    assert_eq!(gt_a, vec![2, 3]);
}

#[test]
fn lookup_range_respects_list_value_key_boundaries() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    let values = [
        (10u32, Value::List(vec![])),
        (20u32, Value::List(vec![Value::Int64(1)])),
        (30u32, Value::List(vec![Value::Int64(1), Value::Int64(2)])),
        (40u32, Value::List(vec![Value::Int64(2)])),
    ];
    for (vid, value) in values {
        store
            .test_posting_insert(shard_principal, ShardId::new(0), 88, index_key(value), vid)
            .expect("insert");
    }

    let one = index_key(Value::List(vec![Value::Int64(1)]));
    let two = index_key(Value::List(vec![Value::Int64(2)]));

    let mut ge_one: Vec<u32> = store
        .test_lookup_range(88, &PostingRangeRequest::Ge(one))
        .expect("lookup_range")
        .into_iter()
        .map(|h| h.vertex_id)
        .collect();
    ge_one.sort_unstable();
    assert_eq!(ge_one, vec![20, 30, 40]);

    let mut lt_two: Vec<u32> = store
        .test_lookup_range(88, &PostingRangeRequest::Lt(two))
        .expect("lookup_range")
        .into_iter()
        .map(|h| h.vertex_id)
        .collect();
    lt_two.sort_unstable();
    assert_eq!(lt_two, vec![10, 20, 30]);
}

#[test]
fn lookup_range_respects_record_value_key_boundaries() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    for (vid, value) in [
        (10u32, Value::Record(vec![("a".into(), Value::Int64(1))])),
        (20u32, Value::Record(vec![("a".into(), Value::Int64(2))])),
        (30u32, Value::Record(vec![("b".into(), Value::Int64(1))])),
    ] {
        store
            .test_posting_insert(shard_principal, ShardId::new(0), 99, index_key(value), vid)
            .expect("insert");
    }

    let same_key = index_key(Value::Record(vec![
        ("b".into(), Value::Int64(2)),
        ("a".into(), Value::Int64(1)),
    ]));
    assert_eq!(
        same_key,
        index_key(Value::Record(vec![
            ("a".into(), Value::Int64(1)),
            ("b".into(), Value::Int64(2)),
        ]))
    );

    let bound = index_key(Value::Record(vec![("a".into(), Value::Int64(2))]));
    let mut ge_bound: Vec<u32> = store
        .test_lookup_range(99, &PostingRangeRequest::Ge(bound))
        .expect("lookup_range")
        .into_iter()
        .map(|h| h.vertex_id)
        .collect();
    ge_bound.sort_unstable();
    assert_eq!(ge_bound, vec![20, 30]);
}

#[test]
fn admin_attach_shard_canister_idempotent_same_principal() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[2]);
    store
        .admin_attach_shard_canister(router, GraphId::from_raw(1), 1, 1, ShardId::new(1), shard)
        .expect("first register");
    store
        .admin_attach_shard_canister(router, GraphId::from_raw(1), 1, 1, ShardId::new(1), shard)
        .expect("idempotent re-register");
}

#[test]
fn admin_attach_shard_canister_rejects_principal_change() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let a = Principal::self_authenticating([1u8; 32]);
    let b = Principal::self_authenticating([2u8; 32]);
    store
        .admin_attach_shard_canister(router, GraphId::from_raw(1), 1, 1, ShardId::new(1), a)
        .unwrap();
    assert_eq!(
        store.admin_attach_shard_canister(router, GraphId::from_raw(1), 1, 1, ShardId::new(1), b),
        Err(IndexError::ShardCanisterAlreadyAttached)
    );
}

#[test]
fn admin_attach_shard_canister_rejects_anonymous_principal() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    assert_eq!(
        store.admin_attach_shard_canister(
            router,
            GraphId::from_raw(1),
            1,
            3,
            ShardId::new(3),
            Principal::anonymous(),
        ),
        Err(IndexError::InvalidPrincipalInRegistry)
    );
}

#[test]
fn init_from_args_rejects_anonymous_router_without_clearing_state() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[2]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);

    // Seed a posting so we can prove postings are not cleared by a rejected re-init.
    let property_id = 42;
    let value = index_key(Value::Text("US".into()));
    store
        .test_posting_insert(shard, ShardId::new(0), property_id, value.clone(), 100)
        .expect("seed posting");
    assert_eq!(
        store
            .test_lookup_equal(property_id, &value)
            .expect("lookup_equal"),
        vec![PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 100
        }]
    );

    // A re-init with an anonymous router must be rejected before any state is cleared.
    assert_eq!(
        store.init_from_args(&IndexInitArgs {
            router_canister: Principal::anonymous(),
        }),
        Err(IndexError::AnonymousRouter)
    );

    // Postings, catalog, and router configuration remain intact: the seeded posting is still
    // queryable, the previously attached shard canister still authorizes, and the anonymous
    // principal was not persisted as the router.
    assert_eq!(
        store
            .test_lookup_equal(property_id, &value)
            .expect("lookup_equal"),
        vec![PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 100
        }],
        "posting must survive a rejected init"
    );
    assert_eq!(store.assert_shard_canister(shard, ShardId::new(0)), Ok(()));
    assert_eq!(
        store.assert_router_caller(Principal::anonymous()),
        Err(IndexError::NotAuthorized)
    );
    assert_eq!(store.assert_router_caller(router), Ok(()));
}

#[test]
fn assert_router_caller_rejects_anonymous_even_if_configured() {
    let store = IndexStore::new();
    let _router = init_test_store(&store);
    assert_eq!(
        store.assert_router_caller(Principal::anonymous()),
        Err(IndexError::NotAuthorized)
    );
}

#[test]
fn admin_attach_shard_canister_rejects_anonymous_router_caller() {
    let store = IndexStore::new();
    let _router = init_test_store(&store);
    assert_eq!(
        store.admin_attach_shard_canister(
            Principal::anonymous(),
            GraphId::from_raw(1),
            1,
            0,
            ShardId::new(0),
            Principal::from_slice(&[2]),
        ),
        Err(IndexError::NotAuthorized)
    );
}

#[test]
fn admin_attach_shard_canister_rejects_non_router_caller() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let other = Principal::from_slice(&[8]);
    assert_eq!(
        store.admin_attach_shard_canister(
            other,
            GraphId::from_raw(1),
            1,
            1,
            ShardId::new(1),
            Principal::from_slice(&[1]),
        ),
        Err(IndexError::NotAuthorized)
    );
    let _ = router;
}

#[test]
fn admin_attach_shard_canister_rejects_graph_ownership_mismatch() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[2]);
    store
        .admin_attach_shard_canister(router, GraphId::from_raw(1), 1, 0, ShardId::new(0), shard)
        .expect("first register");
    assert_eq!(
        store.admin_attach_shard_canister(
            router,
            GraphId::from_raw(2),
            1,
            0,
            ShardId::new(0),
            shard
        ),
        Err(IndexError::GraphOwnershipMismatch)
    );
}

#[test]
fn admin_attach_shard_canister_rejects_shard_out_of_group_range() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[2]);
    assert_eq!(
        store.admin_attach_shard_canister(
            router,
            GraphId::from_raw(1),
            4,
            1,
            ShardId::new(2),
            shard
        ),
        Err(IndexError::ShardOutOfRangeForGroup)
    );
}

#[test]
fn admin_detach_shard_canister_purges_shard_postings() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let graph_id = GraphId::from_raw(1);
    let shard_a = Principal::from_slice(&[1]);
    store
        .admin_attach_shard_canister(router, graph_id, 1, 0, ShardId::new(0), shard_a)
        .expect("attach shard 0");

    store
        .test_posting_insert(shard_a, ShardId::new(0), 42, b"v".to_vec(), 10)
        .expect("insert shard0 vertex posting");
    store
        .label_posting_insert(shard_a, ShardId::new(0), 7, 10)
        .expect("insert shard0 label posting");
    store
        .test_edge_posting_insert(
            shard_a,
            EdgePostingKey {
                physical_index_id: TEST_PHYSICAL_INDEX_ID,
                property_id: 88,
                value: b"e".to_vec(),
                label_id: 3,
                shard_id: ShardId::new(0),
                owner_vertex_id: 10,
                target: 0,
                slot_index: 0,
            },
        )
        .expect("insert shard0 edge posting");

    drive_detach_to_completion(&store, router, ShardId::new(0));

    assert!(
        store
            .test_lookup_equal(42, b"v")
            .expect("lookup_equal")
            .is_empty()
    );
    assert!(store.lookup_label(7).is_empty());
    assert!(
        store
            .test_lookup_edge_equal(88, b"e", Some(3))
            .expect("lookup_edge_equal")
            .is_empty()
    );
}

/// Drives the bounded shard detach steps to completion using the production
/// budget, returning the total keys removed across steps.
fn drive_detach_to_completion(store: &IndexStore, router: Principal, shard_id: ShardId) -> u32 {
    let mut resume = None;
    let mut removed_total = 0u32;
    loop {
        let step: ShardDetachStepResult = store
            .admin_detach_shard_canister(router, shard_id, resume)
            .expect("detach step");
        removed_total += step.removed;
        if let Some(cursor) = step.next {
            resume = Some(cursor);
        } else {
            assert!(step.done);
            return removed_total;
        }
    }
}

#[test]
fn admin_detach_shard_canister_requires_router_caller() {
    let store = IndexStore::new();
    let _router = init_test_store(&store);
    let intruder = Principal::from_slice(&[0xAB]);
    assert_eq!(
        store
            .admin_detach_shard_canister(intruder, ShardId::new(0), None)
            .err(),
        Some(IndexError::NotAuthorized)
    );
}

#[test]
fn bounded_detach_resumes_and_only_purges_target_shard() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let graph_id = GraphId::from_raw(1);
    let shard0 = Principal::from_slice(&[1]);
    let shard1 = Principal::from_slice(&[2]);
    store
        .admin_attach_shard_canister(router, graph_id, 4, 0, ShardId::new(0), shard0)
        .expect("attach shard 0");
    store
        .admin_attach_shard_canister(router, graph_id, 4, 0, ShardId::new(1), shard1)
        .expect("attach shard 1");

    // Several vertex postings on each shard under the same property.
    for vid in 0..5u32 {
        store
            .test_posting_insert(shard0, ShardId::new(0), 42, b"v".to_vec(), vid)
            .expect("insert shard0 posting");
        store
            .test_posting_insert(shard1, ShardId::new(1), 42, b"v".to_vec(), vid)
            .expect("insert shard1 posting");
    }

    // Budget of 1 examined key per step forces resume across the scan.
    let mut resume = None;
    let mut steps = 0u32;
    let mut removed_total = 0u32;
    loop {
        let step = store
            .detach_shard_step_for_test(ShardId::new(0), resume, 1)
            .expect("detach step");
        steps += 1;
        removed_total += step.removed;
        assert!(step.examined <= 1);
        match step.next {
            Some(cursor) => resume = Some(cursor),
            None => break,
        }
        assert!(steps < 1000, "bounded detach did not converge");
    }

    assert_eq!(removed_total, 5, "all shard 0 postings purged");
    assert!(steps > 5, "scan was actually bounded across multiple steps");
    // Shard 1 postings survive the targeted detach.
    let survivors = store.test_lookup_equal(42, b"v").expect("lookup_equal");
    assert_eq!(survivors.len(), 5);
    assert!(survivors.iter().all(|hit| hit.shard_id == ShardId::new(1)));
}

#[test]
fn detach_generation_fences_reattach_replay_and_later_sessions() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard0 = Principal::from_slice(&[1]);
    let shard1 = Principal::from_slice(&[2]);
    attach_shard_canister(&store, router, ShardId::new(0), shard0);
    attach_shard_canister(&store, router, ShardId::new(1), shard1);

    // The lower unrelated key keeps each first bounded step before shard 0's target posting.
    store
        .test_posting_insert(shard1, ShardId::new(1), 1, b"other".to_vec(), 1)
        .expect("insert unrelated posting");
    store
        .test_posting_insert(shard0, ShardId::new(0), 99, b"target".to_vec(), 10)
        .expect("insert D1 target posting");

    let d1_first = store
        .detach_shard_step_for_test(ShardId::new(0), None, 1)
        .expect("begin D1");
    let d1_cursor = d1_first.next.expect("D1 remains bounded");
    let d1_generation = d1_cursor.detach_generation;
    assert_eq!(
        store.admin_attach_shard_canister(
            router,
            GraphId::from_raw(1),
            2,
            0,
            ShardId::new(0),
            shard0,
        ),
        Err(IndexError::DetachInProgress)
    );

    let d1_restart = store
        .detach_shard_step_for_test(ShardId::new(0), None, 1)
        .expect("restart D1 from the beginning");
    assert_eq!(
        d1_restart
            .next
            .as_ref()
            .map(|cursor| cursor.detach_generation),
        Some(d1_generation),
        "resume=None reuses the active D1 generation"
    );

    let mut resume = d1_restart.next;
    while let Some(cursor) = resume {
        resume = store
            .detach_shard_step_for_test(ShardId::new(0), Some(cursor), 1)
            .expect("complete D1")
            .next;
    }
    assert_eq!(
        store.detach_shard_step_for_test(ShardId::new(0), Some(d1_cursor.clone()), 1),
        Err(IndexError::StaleDetachCursor),
        "a completed session rejects its last issued cursor"
    );

    store
        .admin_attach_shard_canister(router, GraphId::from_raw(1), 2, 0, ShardId::new(0), shard0)
        .expect("reattach after D1 completion");
    store
        .test_posting_insert(shard0, ShardId::new(0), 99, b"new".to_vec(), 20)
        .expect("insert post-reattach posting");

    let d2 = store
        .detach_shard_step_for_test(ShardId::new(0), None, 1)
        .expect("begin D2");
    let d2_cursor = d2.next.expect("D2 remains bounded");
    let d2_generation = d2_cursor.detach_generation;
    assert!(d2_generation > d1_generation);
    assert_eq!(
        store.detach_shard_step_for_test(ShardId::new(0), Some(d1_cursor), 1),
        Err(IndexError::StaleDetachCursor)
    );
    assert_eq!(
        store
            .test_lookup_equal(99, b"new")
            .expect("lookup post-reattach posting"),
        vec![PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 20,
        }],
        "stale D1 did not delete D2 state"
    );

    let other_session = store
        .detach_shard_step_for_test(ShardId::new(1), None, 1)
        .expect("begin independent shard-1 detach");
    let other_cursor = other_session.next.expect("shard-1 detach remains bounded");
    assert_ne!(
        other_cursor.detach_generation, d2_cursor.detach_generation,
        "independent active sessions have distinct generations"
    );
    assert_eq!(
        store.detach_shard_step_for_test(ShardId::new(1), Some(d2_cursor.clone()), 1),
        Err(IndexError::StaleDetachCursor),
        "a cursor cannot cross shard sessions"
    );
    assert!(
        store
            .detach_shard_step_for_test(ShardId::new(0), Some(d2_cursor), 1)
            .is_ok(),
        "starting another shard detach does not invalidate D2"
    );
}

#[test]
fn detach_generation_exhaustion_is_an_exact_no_write_failure() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);
    store
        .test_posting_insert(shard, ShardId::new(0), 42, b"live".to_vec(), 7)
        .expect("seed live posting");
    INDEX_OWNERSHIP_CONFIG.with_borrow_mut(|cell| {
        let mut config = cell.get().clone();
        config.next_detach_generation = u64::MAX;
        config.active_detaches = Vec::new();
        cell.set(config);
    });
    let before = INDEX_OWNERSHIP_CONFIG.with_borrow(|cell| cell.get().clone());

    assert_eq!(
        store.detach_shard_step_for_test(ShardId::new(0), None, 1),
        Err(IndexError::DetachGenerationExhausted)
    );
    assert_eq!(
        INDEX_OWNERSHIP_CONFIG.with_borrow(|cell| cell.get().clone()),
        before
    );
    assert_eq!(store.assert_shard_canister(shard, ShardId::new(0)), Ok(()));
    assert_eq!(
        store.test_lookup_equal(42, b"live").expect("lookup live"),
        vec![PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 7,
        }]
    );
}

#[test]
fn detach_capacity_is_an_exact_no_write_failure() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);
    store
        .test_posting_insert(shard, ShardId::new(0), 42, b"live".to_vec(), 7)
        .expect("seed live posting");
    INDEX_OWNERSHIP_CONFIG.with_borrow_mut(|cell| {
        let mut config = cell.get().clone();
        config.next_detach_generation = 65;
        config.active_detaches = (0..authorization::MAX_CONCURRENT_SHARD_DETACHES)
            .map(|offset| ActiveShardDetach {
                shard_id: ShardId::new(1_000 + u32::try_from(offset).expect("bounded offset")),
                generation: u64::try_from(offset + 1).expect("bounded generation"),
            })
            .collect();
        cell.set(config);
    });
    let before: IndexOwnershipConfig =
        INDEX_OWNERSHIP_CONFIG.with_borrow(|cell| cell.get().clone());

    assert_eq!(
        store.detach_shard_step_for_test(ShardId::new(0), None, 1),
        Err(IndexError::TooManyActiveDetaches)
    );
    assert_eq!(
        INDEX_OWNERSHIP_CONFIG.with_borrow(|cell| cell.get().clone()),
        before
    );
    assert_eq!(store.assert_shard_canister(shard, ShardId::new(0)), Ok(()));
    assert_eq!(
        store.test_lookup_equal(42, b"live").expect("lookup live"),
        vec![PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 7,
        }]
    );
}

#[test]
fn bounded_vertex_purge_removes_only_target_property() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard0 = Principal::from_slice(&[1]);
    let shard1 = Principal::from_slice(&[2]);
    attach_shard_canister(&store, router, ShardId::new(0), shard0);
    attach_shard_canister(&store, router, ShardId::new(1), shard1);

    // Postings on the dropped property (42) across shards plus a neighbour (43)
    // bracketing it on either side (41, 43) to prove the range is scoped.
    for vid in 0..4u32 {
        for pid in [41u32, 42, 43] {
            store
                .test_posting_insert(shard0, ShardId::new(0), pid, b"v".to_vec(), vid)
                .expect("insert shard0 posting");
            store
                .test_posting_insert(shard1, ShardId::new(1), pid, b"v".to_vec(), vid)
                .expect("insert shard1 posting");
        }
    }

    // Budget of 1 examined key per step forces resume across the scan.
    let mut resume = None;
    let mut steps = 0u32;
    let mut removed_total = 0u32;
    loop {
        let step = store
            .purge_property_postings_step_for_test(
                TEST_PHYSICAL_INDEX_ID,
                IndexPurgeKind::Vertex,
                42,
                0,
                resume,
                1,
            )
            .unwrap();
        steps += 1;
        removed_total += step.removed;
        assert!(step.examined <= 1);
        match step.next {
            Some(cursor) => resume = Some(cursor),
            None => break,
        }
        assert!(steps < 1000, "bounded purge did not converge");
    }

    assert_eq!(
        removed_total, 8,
        "all property-42 postings purged across shards"
    );
    // budget 1 over the 8-key property range ⇒ one key per step (bounded/resumed).
    assert!(
        steps >= 8,
        "scan was actually bounded across multiple steps"
    );
    assert!(
        store
            .test_lookup_equal(42, b"v")
            .expect("lookup 42")
            .is_empty()
    );
    assert_eq!(
        store.test_lookup_equal(41, b"v").expect("lookup 41").len(),
        8
    );
    assert_eq!(
        store.test_lookup_equal(43, b"v").expect("lookup 43").len(),
        8
    );
}

#[test]
fn bounded_edge_purge_removes_only_target_label() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard0 = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard0);

    // Two edge indexes share property 88 under different labels (3 and 7); a
    // third property (89) brackets the range. Dropping the (88, label 3) index
    // must purge only its postings.
    for owner in 0..4u32 {
        store
            .test_edge_posting_insert(
                shard0,
                EdgePostingKey {
                    physical_index_id: TEST_PHYSICAL_INDEX_ID,
                    property_id: 88,
                    value: b"e".to_vec(),
                    label_id: 3,
                    shard_id: ShardId::new(0),
                    owner_vertex_id: owner,
                    target: 0,
                    slot_index: 0,
                },
            )
            .expect("insert label 3");
        store
            .test_edge_posting_insert(
                shard0,
                EdgePostingKey {
                    physical_index_id: TEST_PHYSICAL_INDEX_ID,
                    property_id: 88,
                    value: b"e".to_vec(),
                    label_id: 7,
                    shard_id: ShardId::new(0),
                    owner_vertex_id: owner,
                    target: 0,
                    slot_index: 0,
                },
            )
            .expect("insert label 7");
        store
            .test_edge_posting_insert(
                shard0,
                EdgePostingKey {
                    physical_index_id: TEST_PHYSICAL_INDEX_ID,
                    property_id: 89,
                    value: b"e".to_vec(),
                    label_id: 3,
                    shard_id: ShardId::new(0),
                    owner_vertex_id: owner,
                    target: 0,
                    slot_index: 0,
                },
            )
            .expect("insert other property");
    }

    let mut resume = None;
    let mut removed_total = 0u32;
    let mut steps = 0u32;
    loop {
        let step = store
            .purge_property_postings_step_for_test(
                TEST_PHYSICAL_INDEX_ID,
                IndexPurgeKind::Edge,
                88,
                3,
                resume,
                1,
            )
            .unwrap();
        steps += 1;
        removed_total += step.removed;
        match step.next {
            Some(cursor) => resume = Some(cursor),
            None => break,
        }
        assert!(steps < 1000, "bounded edge purge did not converge");
    }

    assert_eq!(
        removed_total, 4,
        "only (property 88, label 3) postings purged"
    );
    assert!(
        store
            .test_lookup_edge_equal(88, b"e", Some(3))
            .expect("lookup label 3")
            .is_empty()
    );
    assert_eq!(
        store
            .test_lookup_edge_equal(88, b"e", Some(7))
            .expect("lookup label 7")
            .len(),
        4
    );
    assert_eq!(
        store
            .test_lookup_edge_equal(89, b"e", Some(3))
            .expect("lookup property 89")
            .len(),
        4
    );
}

#[test]
fn admin_purge_property_postings_requires_router_caller() {
    let store = IndexStore::new();
    let _router = init_test_store(&store);
    let intruder = Principal::from_slice(&[200]);
    assert_eq!(
        store
            .admin_purge_property_postings(
                intruder,
                TEST_PHYSICAL_INDEX_ID,
                IndexPurgeKind::Vertex,
                42,
                0,
                None,
            )
            .err(),
        Some(IndexError::NotAuthorized)
    );
}

#[test]
fn max_physical_and_property_bucket_is_scanned_counted_and_purged() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);

    let max_physical_index_id = PhysicalIndexId::new(u64::MAX).expect("max id is non-zero");
    store
        .posting_insert(
            shard,
            ShardId::new(0),
            max_physical_index_id,
            u32::MAX,
            b"v".to_vec(),
            7,
        )
        .expect("insert posting in terminal bucket");

    // lookup_equal finds the terminal (u64::MAX, u32::MAX) bucket posting.
    assert_eq!(
        store
            .lookup_equal(max_physical_index_id, u32::MAX, b"v")
            .expect("terminal lookup"),
        vec![PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 7,
        }]
    );

    // Range scans cover the terminal bucket instead of treating it as empty.
    assert_eq!(
        store
            .lookup_range(
                max_physical_index_id,
                u32::MAX,
                &PostingRangeRequest::Ge(b"v".to_vec()),
            )
            .expect("terminal Ge range")
            .len(),
        1
    );
    assert_eq!(
        store
            .lookup_range(
                max_physical_index_id,
                u32::MAX,
                &PostingRangeRequest::Lt(b"z".to_vec()),
            )
            .expect("terminal Lt range")
            .len(),
        1
    );

    // Count walks the terminal bucket and reports the group.
    let counts = store.count_postings_by_value(max_physical_index_id, u32::MAX, 1, 100, None);
    assert_eq!(counts.len(), 1);
    assert_eq!(counts[0].count, 1);
    let page = store.count_postings_by_value_page(&LookupValuePostingCountPageRequest {
        physical_index_id: max_physical_index_id,
        property_id: u32::MAX,
        min_count: 1,
        vertex_filter_packed: None,
        after: None,
        limit: 10,
    });
    assert!(page.done);
    assert_eq!(page.counts.len(), 1);
    assert_eq!(page.counts[0].count, 1);

    // The terminal bucket is purged and removable like any other scope.
    let step = store
        .purge_property_postings_step_for_test(
            max_physical_index_id,
            IndexPurgeKind::Vertex,
            u32::MAX,
            0,
            None,
            100,
        )
        .expect("purge terminal bucket");
    assert!(step.done());
    assert_eq!(step.removed, 1);
    assert!(
        store
            .lookup_equal(max_physical_index_id, u32::MAX, b"v")
            .expect("post-purge lookup")
            .is_empty()
    );
}

#[test]
fn lookup_intersection_returns_vertices_in_all_specs() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    store
        .test_posting_insert(shard_principal, ShardId::new(0), 1, b"alice".to_vec(), 10)
        .expect("uid alice v10");
    store
        .test_posting_insert(shard_principal, ShardId::new(0), 1, b"alice".to_vec(), 20)
        .expect("uid alice v20");
    store
        .test_posting_insert(shard_principal, ShardId::new(0), 2, b"a@b.c".to_vec(), 20)
        .expect("email v20");
    store
        .test_posting_insert(shard_principal, ShardId::new(0), 2, b"a@b.c".to_vec(), 30)
        .expect("email v30");

    let result = store
        .lookup_intersection(&gleaph_graph_kernel::index::IndexIntersectionRequest {
            specs: vec![
                IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 1, b"alice".to_vec()),
                IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 2, b"a@b.c".to_vec()),
            ],
        })
        .expect("lookup_intersection");
    assert_eq!(
        result,
        IndexIntersectionResult::Vertices(vec![PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 20
        }])
    );
}

#[test]
fn filter_hits_by_equal_keeps_arm_members_only() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    store
        .test_posting_insert(shard_principal, ShardId::new(0), 2, b"a@b.c".to_vec(), 20)
        .expect("email v20");
    store
        .test_posting_insert(shard_principal, ShardId::new(0), 2, b"a@b.c".to_vec(), 30)
        .expect("email v30");

    let hits = vec![
        PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 10,
        },
        PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 20,
        },
        PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 30,
        },
    ];
    let filtered = store
        .filter_hits_by_equal(TEST_PHYSICAL_INDEX_ID, 2, b"a@b.c", hits)
        .expect("filter_hits_by_equal");
    assert_eq!(
        filtered,
        vec![
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 20
            },
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 30
            },
        ]
    );
}

#[test]
fn filter_hits_by_equal_sorts_unsorted_input() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    for v in [10u32, 20, 30] {
        store
            .test_posting_insert(shard_principal, ShardId::new(0), 2, b"a@b.c".to_vec(), v)
            .expect("arm insert");
    }

    // Descending input must still be sieved correctly by the merge-join (it sorts internally).
    let hits = vec![
        PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 30,
        },
        PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 25,
        },
        PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 10,
        },
    ];
    let filtered = store
        .filter_hits_by_equal(TEST_PHYSICAL_INDEX_ID, 2, b"a@b.c", hits)
        .expect("filter_hits_by_equal");
    assert_eq!(
        filtered,
        vec![
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 10
            },
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 30
            },
        ]
    );
}

#[test]
fn paged_walk_plus_equal_sieve_matches_lookup_intersection() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    for v in [10u32, 20, 30, 40] {
        store
            .test_posting_insert(shard_principal, ShardId::new(0), 1, b"alice".to_vec(), v)
            .expect("arm 1");
    }
    for v in [20u32, 30] {
        store
            .test_posting_insert(shard_principal, ShardId::new(0), 2, b"a@b.c".to_vec(), v)
            .expect("arm 2");
    }

    let IndexIntersectionResult::Vertices(mut expected) = store
        .lookup_intersection(&gleaph_graph_kernel::index::IndexIntersectionRequest {
            specs: vec![
                IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 1, b"alice".to_vec()),
                IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 2, b"a@b.c".to_vec()),
            ],
        })
        .expect("lookup_intersection")
    else {
        panic!("expected vertex intersection");
    };
    expected.sort_by_key(|hit| (hit.shard_id, hit.vertex_id));

    // Stream the first arm in pages of 1 and sieve the second arm via `contains`,
    // mirroring the router/graph streaming composition (no full-bucket materialization).
    let mut streamed = Vec::new();
    let mut after = None;
    loop {
        let page = store
            .lookup_equal_page(&LookupEqualPageRequest {
                physical_index_id: TEST_PHYSICAL_INDEX_ID,
                property_id: 1,
                value: b"alice".to_vec(),
                after,
                limit: 1,
            })
            .expect("lookup_equal_page");
        let survivors = store
            .filter_hits_by_equal(TEST_PHYSICAL_INDEX_ID, 2, b"a@b.c", page.hits)
            .expect("filter_hits_by_equal");
        streamed.extend(survivors);
        if page.done {
            break;
        }
        after = page.next;
    }

    // The paged walk emits hits in `(shard, vertex)` order; the materializing baseline is unordered.
    assert_eq!(streamed, expected);
}

#[test]
fn lookup_intersection_page_paginates_and_matches_lookup_intersection() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    for v in [10u32, 20, 30, 40] {
        store
            .test_posting_insert(shard_principal, ShardId::new(0), 1, b"alice".to_vec(), v)
            .expect("arm 1");
    }
    for v in [20u32, 30] {
        store
            .test_posting_insert(shard_principal, ShardId::new(0), 2, b"a@b.c".to_vec(), v)
            .expect("arm 2");
    }

    let IndexIntersectionResult::Vertices(mut expected) = store
        .lookup_intersection(&gleaph_graph_kernel::index::IndexIntersectionRequest {
            specs: vec![
                IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 1, b"alice".to_vec()),
                IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 2, b"a@b.c".to_vec()),
            ],
        })
        .expect("lookup_intersection")
    else {
        panic!("expected vertex intersection");
    };
    expected.sort_by_key(|hit| (hit.shard_id, hit.vertex_id));

    // Drive the server-side paged endpoint with a 1-hit page so the walk arm spans multiple
    // pages, including pages that yield zero survivors after the sieve.
    let mut streamed = Vec::new();
    let mut after = None;
    loop {
        let page = store
            .lookup_intersection_page(&LookupIntersectionPageRequest {
                specs: vec![
                    IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 1, b"alice".to_vec()),
                    IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 2, b"a@b.c".to_vec()),
                ],
                after,
                limit: 1,
            })
            .expect("lookup_intersection_page");
        streamed.extend(page.hits);
        if page.done {
            break;
        }
        after = page.next;
    }

    // The paged walk emits hits in `(shard, vertex)` order; the materializing baseline is unordered.
    assert_eq!(streamed, expected);
}

#[test]
fn lookup_intersection_page_rejects_fewer_than_two_specs() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);
    store
        .test_posting_insert(shard_principal, ShardId::new(0), 1, b"alice".to_vec(), 10)
        .expect("arm");

    for specs in [
        vec![],
        vec![IndexEqualSpec::vertex(
            TEST_PHYSICAL_INDEX_ID,
            1,
            b"alice".to_vec(),
        )],
    ] {
        assert_eq!(
            store.lookup_intersection_page(&LookupIntersectionPageRequest {
                specs,
                after: None,
                limit: 16,
            }),
            Err(IndexError::MissingEqualityIntersectionArms)
        );
    }
}

#[test]
fn lookup_intersection_page_rejects_non_vertex_spec() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    let specs: Vec<IndexEqualSpec> = vec![
        IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 1, b"v".to_vec()),
        IndexEqualSpec::edge(TEST_PHYSICAL_INDEX_ID, 2, b"v".to_vec(), Some(1)),
    ];
    let err = store
        .lookup_intersection_page(&LookupIntersectionPageRequest {
            specs,
            after: None,
            limit: 16,
        })
        .expect_err("mixed vertex+edge spec must fail");
    assert_eq!(err, IndexError::InvalidIntersectionSubject);
}

#[test]
fn lookup_intersection_page_deterministic_walk_arm_for_eight_specs() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    // Each arm shares only vertex 5; every other vertex is unique to a single arm.
    // The walk arm (property 1, value p1) also contains vertex 6 so that the survivor page is
    // non-terminal and exposes a resume cursor for assertion.
    for prop in 1u32..=8 {
        let value = format!("p{prop}").into_bytes();
        store
            .test_posting_insert(shard_principal, ShardId::new(0), prop, value.clone(), prop)
            .expect("unique arm vertex");
        store
            .test_posting_insert(shard_principal, ShardId::new(0), prop, value.clone(), 5)
            .expect("shared arm vertex");
    }
    store
        .test_posting_insert(shard_principal, ShardId::new(0), 1, b"p1".to_vec(), 6)
        .expect("extra walk arm posting after survivor");

    // Reverse the spec order; the endpoint must canonicalize and still find the same hit.
    let specs: Vec<IndexEqualSpec> = (1u32..=8)
        .rev()
        .map(|prop| {
            IndexEqualSpec::vertex(
                TEST_PHYSICAL_INDEX_ID,
                prop,
                format!("p{prop}").into_bytes(),
            )
        })
        .collect();

    // Walk the canonical arm one hit at a time. The first walk hit (vertex 1) is unique to the
    // walk arm, so the sieve yields an empty page and a non-terminal cursor. The endpoint must
    // keep paging internally until it either fills the requested limit or exhausts the walk arm.
    // With limit=1 and vertex 5 as the only true survivor, this proves the walk cursor belongs to
    // the canonical arm and resumes deterministically regardless of request order.
    let mut after: Option<PropertyPostingCursor> = None;
    let mut found_hit: Option<PostingHit> = None;
    let mut seen_cursor_value: Option<Vec<u8>> = None;
    loop {
        let page = store
            .lookup_intersection_page(&LookupIntersectionPageRequest {
                specs: specs.clone(),
                after: after.clone(),
                limit: 1,
            })
            .expect("lookup_intersection_page");
        if !page.hits.is_empty() {
            assert_eq!(
                page.hits.len(),
                1,
                "limit=1 page must contain at most one survivor"
            );
            found_hit = Some(page.hits[0]);
            seen_cursor_value = page.next.as_ref().map(|c| c.value.clone());
            break;
        }
        if page.done {
            break;
        }
        after = page.next;
    }
    assert_eq!(
        found_hit,
        Some(PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 5,
        }),
        "canonical walk must eventually return the single survivor"
    );
    assert_eq!(
        seen_cursor_value,
        Some(b"p1".to_vec()),
        "walk cursor must describe the canonical (property_id=1, value=p1) arm"
    );

    // A fresh call with the canonical (ascending) order must produce the same final survivor.
    let canonical_specs: Vec<IndexEqualSpec> = (1u32..=8)
        .map(|prop| {
            IndexEqualSpec::vertex(
                TEST_PHYSICAL_INDEX_ID,
                prop,
                format!("p{prop}").into_bytes(),
            )
        })
        .collect();
    let mut canonical_after: Option<PropertyPostingCursor> = None;
    let mut canonical_found: Option<PostingHit> = None;
    loop {
        let page = store
            .lookup_intersection_page(&LookupIntersectionPageRequest {
                specs: canonical_specs.clone(),
                after: canonical_after.clone(),
                limit: 1,
            })
            .expect("canonical-order call");
        if !page.hits.is_empty() {
            canonical_found = Some(page.hits[0]);
            break;
        }
        if page.done {
            break;
        }
        canonical_after = page.next;
    }
    assert_eq!(
        found_hit, canonical_found,
        "reversed and canonical request orders must converge on the same survivor"
    );
}

#[test]
fn lookup_intersection_page_rejects_more_than_max_arms() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);
    for prop in 1u32..=9 {
        store
            .test_posting_insert(shard_principal, ShardId::new(0), prop, b"v".to_vec(), 1)
            .expect("arm");
    }

    // Derived from the contract's own bound, not from a literal: the limit was relaxed 8 -> 16 and a test that hard-codes "nine
    // arms" keeps asserting the old number, which is how two of these tests came to fail on a tree where the code was right.
    let over_max = MAX_EQUALITY_INTERSECTION_ARMS + 1;
    let specs: Vec<IndexEqualSpec> = (0..over_max)
        .map(|prop| {
            IndexEqualSpec::vertex(
                TEST_PHYSICAL_INDEX_ID,
                u32::try_from(prop).expect("arm index fits u32"),
                b"v".to_vec(),
            )
        })
        .collect();
    let err = store
        .lookup_intersection_page(&LookupIntersectionPageRequest {
            specs,
            after: None,
            limit: 16,
        })
        .expect_err("more arms than the contract allows must fail");
    assert_eq!(
        err,
        IndexError::TooManyEqualityIntersectionArms,
        "expected explicit arm-count error, not an empty page"
    );
}

#[test]
fn lookup_intersection_empty_when_disjoint() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    store
        .test_posting_insert(shard_principal, ShardId::new(0), 1, b"alice".to_vec(), 10)
        .expect("uid");
    store
        .test_posting_insert(shard_principal, ShardId::new(0), 2, b"bob".to_vec(), 20)
        .expect("email");

    let result = store
        .lookup_intersection(&gleaph_graph_kernel::index::IndexIntersectionRequest {
            specs: vec![
                IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 1, b"alice".to_vec()),
                IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 2, b"bob".to_vec()),
            ],
        })
        .expect("lookup_intersection");
    assert_eq!(result, IndexIntersectionResult::Vertices(vec![]));
}

#[test]
fn lookup_intersection_requires_two_specs() {
    let store = IndexStore::new();
    let result = store
        .lookup_intersection(&gleaph_graph_kernel::index::IndexIntersectionRequest {
            specs: vec![IndexEqualSpec::vertex(
                TEST_PHYSICAL_INDEX_ID,
                1,
                b"x".to_vec(),
            )],
        })
        .expect("lookup_intersection");
    assert_eq!(result, IndexIntersectionResult::Vertices(vec![]));
}

#[test]
fn lookup_intersection_mixed_vertex_and_edge_projects_owners() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let owner = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), owner);

    store
        .test_posting_insert(owner, ShardId::new(0), 10, b"30".to_vec(), 100)
        .expect("age");
    store
        .test_edge_posting_insert(
            owner,
            EdgePostingKey {
                physical_index_id: TEST_PHYSICAL_INDEX_ID,
                property_id: 20,
                value: b"5".to_vec(),
                label_id: 7,
                shard_id: ShardId::new(0),
                owner_vertex_id: 100,
                target: 0,
                slot_index: 2,
            },
        )
        .expect("weight edge");
    store
        .test_edge_posting_insert(
            owner,
            EdgePostingKey {
                physical_index_id: TEST_PHYSICAL_INDEX_ID,
                property_id: 20,
                value: b"5".to_vec(),
                label_id: 7,
                shard_id: ShardId::new(0),
                owner_vertex_id: 101,
                target: 0,
                slot_index: 0,
            },
        )
        .expect("other owner");

    let result = store
        .lookup_intersection(&gleaph_graph_kernel::index::IndexIntersectionRequest {
            specs: vec![
                IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 10, b"30".to_vec()),
                IndexEqualSpec::edge(TEST_PHYSICAL_INDEX_ID, 20, b"5".to_vec(), Some(7)),
            ],
        })
        .expect("lookup_intersection");
    assert_eq!(
        result,
        IndexIntersectionResult::Vertices(vec![PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 100,
        }])
    );
}

#[test]
fn lookup_intersection_all_edge_arms_returns_edge_hits() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let owner = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), owner);

    store
        .test_edge_posting_insert(
            owner,
            EdgePostingKey {
                physical_index_id: TEST_PHYSICAL_INDEX_ID,
                property_id: 30,
                value: b"1".to_vec(),
                label_id: 9,
                shard_id: ShardId::new(0),
                owner_vertex_id: 50,
                target: 0,
                slot_index: 1,
            },
        )
        .expect("prop a");
    store
        .test_edge_posting_insert(
            owner,
            EdgePostingKey {
                physical_index_id: TEST_PHYSICAL_INDEX_ID,
                property_id: 31,
                value: b"2".to_vec(),
                label_id: 9,
                shard_id: ShardId::new(0),
                owner_vertex_id: 50,
                target: 0,
                slot_index: 1,
            },
        )
        .expect("prop b");

    let result = store
        .lookup_intersection(&gleaph_graph_kernel::index::IndexIntersectionRequest {
            specs: vec![
                IndexEqualSpec::edge(TEST_PHYSICAL_INDEX_ID, 30, b"1".to_vec(), Some(9)),
                IndexEqualSpec::edge(TEST_PHYSICAL_INDEX_ID, 31, b"2".to_vec(), Some(9)),
            ],
        })
        .expect("lookup_intersection");
    assert_eq!(
        result,
        IndexIntersectionResult::Edges(vec![EdgePostingHit {
            shard_id: ShardId::new(0),
            owner_vertex_id: 50,
            label_id: 9,
            target: 0,
            slot_index: 1,
        }])
    );
}

#[test]
fn lookup_property_intersection_page_paginates_all_edge_arms() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let owner = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), owner);

    for owner_vertex_id in [50, 60, 70] {
        store
            .test_edge_posting_insert(
                owner,
                EdgePostingKey {
                    physical_index_id: TEST_PHYSICAL_INDEX_ID,
                    property_id: 30,
                    value: b"1".to_vec(),
                    label_id: 9,
                    shard_id: ShardId::new(0),
                    owner_vertex_id,
                    target: 0,
                    slot_index: 1,
                },
            )
            .expect("walk arm");
        store
            .test_edge_posting_insert(
                owner,
                EdgePostingKey {
                    physical_index_id: TEST_PHYSICAL_INDEX_ID,
                    property_id: 31,
                    value: b"2".to_vec(),
                    label_id: 9,
                    shard_id: ShardId::new(0),
                    owner_vertex_id,
                    target: 0,
                    slot_index: 1,
                },
            )
            .expect("sieve arm");
    }

    let specs = vec![
        IndexEqualSpec::edge(TEST_PHYSICAL_INDEX_ID, 30, b"1".to_vec(), Some(9)),
        IndexEqualSpec::edge(TEST_PHYSICAL_INDEX_ID, 31, b"2".to_vec(), Some(9)),
    ];
    let mut after = None;
    let mut streamed = Vec::new();
    loop {
        let page = store
            .lookup_property_intersection_page(&LookupPropertyIntersectionPageRequest {
                specs: specs.clone(),
                after,
                limit: 1,
            })
            .expect("edge intersection page");
        let IndexIntersectionResult::Edges(hits) = page.hits else {
            panic!("expected edge hits");
        };
        streamed.extend(hits);
        if page.done {
            break;
        }
        after = page.next;
        assert!(matches!(after, Some(IntersectionPostingCursor::Edge(_))));
    }

    assert_eq!(streamed.len(), 3);
    assert_eq!(
        streamed
            .iter()
            .map(|hit| hit.owner_vertex_id)
            .collect::<Vec<_>>(),
        vec![50, 60, 70]
    );
}

#[test]
fn lookup_property_intersection_page_paginates_mixed_arms() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let owner = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), owner);

    for vertex_id in [50, 60, 70] {
        store
            .test_posting_insert(owner, ShardId::new(0), 10, b"30".to_vec(), vertex_id)
            .expect("vertex arm");
    }
    for vertex_id in [50, 70] {
        store
            .test_edge_posting_insert(
                owner,
                EdgePostingKey {
                    physical_index_id: TEST_PHYSICAL_INDEX_ID,
                    property_id: 20,
                    value: b"5".to_vec(),
                    label_id: 7,
                    shard_id: ShardId::new(0),
                    owner_vertex_id: vertex_id,
                    target: 0,
                    slot_index: 0,
                },
            )
            .expect("edge arm");
    }

    let mut after = None;
    let mut streamed = Vec::new();
    loop {
        let page = store
            .lookup_property_intersection_page(&LookupPropertyIntersectionPageRequest {
                specs: vec![
                    IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 10, b"30".to_vec()),
                    IndexEqualSpec::edge(TEST_PHYSICAL_INDEX_ID, 20, b"5".to_vec(), Some(7)),
                ],
                after,
                limit: 1,
            })
            .expect("mixed intersection page");
        let IndexIntersectionResult::Vertices(hits) = page.hits else {
            panic!("expected vertex hits");
        };
        streamed.extend(hits);
        if page.done {
            break;
        }
        after = page.next;
        assert!(matches!(after, Some(IntersectionPostingCursor::Vertex(_))));
    }

    assert_eq!(
        streamed.iter().map(|hit| hit.vertex_id).collect::<Vec<_>>(),
        vec![50, 70]
    );
}

#[test]
fn insert_and_lookup_label() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    store
        .label_posting_insert(shard_principal, ShardId::new(0), 3, 100)
        .expect("insert");
    store
        .label_posting_insert(shard_principal, ShardId::new(0), 3, 200)
        .expect("insert");
    store
        .label_posting_insert(shard_principal, ShardId::new(0), 4, 300)
        .expect("other label");

    let hits = store.lookup_label(3);
    assert_eq!(hits.len(), 2);
    assert!(hits.contains(&PostingHit {
        shard_id: ShardId::new(0),
        vertex_id: 100
    }));
    assert!(hits.contains(&PostingHit {
        shard_id: ShardId::new(0),
        vertex_id: 200
    }));
    assert!(store.lookup_label(4).contains(&PostingHit {
        shard_id: ShardId::new(0),
        vertex_id: 300
    }));
}

#[test]
fn label_posting_remove() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    store
        .label_posting_insert(shard_principal, ShardId::new(0), 1, 10)
        .expect("insert");
    store
        .label_posting_remove(shard_principal, ShardId::new(0), 1, 10)
        .expect("remove");
    assert!(store.lookup_label(1).is_empty());
}

#[test]
fn filter_hits_by_label_keeps_members_only() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    store
        .label_posting_insert(shard_principal, ShardId::new(0), 2, 10)
        .expect("label");
    store
        .label_posting_insert(shard_principal, ShardId::new(0), 2, 30)
        .expect("label");

    let hits = vec![
        PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 10,
        },
        PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 20,
        },
        PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 30,
        },
    ];
    let filtered = store.filter_hits_by_label(2, &hits);
    assert_eq!(
        filtered,
        vec![
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 10
            },
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 30
            },
        ]
    );
}

#[test]
fn lookup_equal_page_for_label_sieves_inside_index_call() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    let value = index_key(Value::Int64(7));
    for vertex_id in [10, 20, 30] {
        store
            .test_posting_insert(
                shard_principal,
                ShardId::new(0),
                5,
                value.clone(),
                vertex_id,
            )
            .expect("posting");
    }
    for vertex_id in [10, 30] {
        store
            .label_posting_insert(shard_principal, ShardId::new(0), 2, vertex_id)
            .expect("label");
    }

    let page = store
        .lookup_equal_page_for_label(&LookupEqualPageForLabelRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 5,
            value,
            vertex_label_id: 2,
            after: None,
            limit: 10,
        })
        .expect("filtered page");
    assert_eq!(
        page.hits,
        vec![
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 10,
            },
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 30,
            },
        ]
    );
    assert!(page.done);
}

#[test]
fn lookup_intersection_page_for_label_sieves_inside_index_call() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);

    for vertex_id in [10, 20, 30] {
        store
            .test_posting_insert(shard, ShardId::new(0), 5, b"alice".to_vec(), vertex_id)
            .expect("walk posting");
    }
    for vertex_id in [10, 30] {
        store
            .test_posting_insert(shard, ShardId::new(0), 6, b"active".to_vec(), vertex_id)
            .expect("sieve posting");
        store
            .label_posting_insert(shard, ShardId::new(0), 2, vertex_id)
            .expect("label posting");
    }

    let page = store
        .lookup_intersection_page_for_label(&LookupIntersectionPageForLabelRequest {
            specs: vec![
                IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 5, b"alice".to_vec()),
                IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 6, b"active".to_vec()),
            ],
            vertex_label_id: 2,
            after: None,
            limit: 10,
        })
        .expect("filtered intersection page");
    assert_eq!(
        page.hits,
        vec![
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 10,
            },
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 30,
            },
        ]
    );
    assert!(page.done);
}

#[test]
fn lookup_label_intersection_page_sieves_inside_index_call() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    for vertex_id in [10, 20, 30] {
        store
            .label_posting_insert(shard_principal, ShardId::new(0), 1, vertex_id)
            .expect("walk label");
    }
    for vertex_id in [10, 30] {
        store
            .label_posting_insert(shard_principal, ShardId::new(0), 2, vertex_id)
            .expect("sieve label");
    }

    let page = store.lookup_label_intersection_page(&LabelIntersectionPageRequest {
        walk_label_id: 1.into(),
        sieve_label_ids: vec![2.into()],
        shard_id: ShardId::new(0),
        after: None,
        limit: 10,
    });
    assert_eq!(
        page.hits,
        vec![
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 10,
            },
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 30,
            },
        ]
    );
    assert!(page.done);
}

#[test]
fn lookup_range_page_for_label_sieves_inside_index_call() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    for (vertex_id, value) in [
        (10, index_key(Value::Int64(5))),
        (20, index_key(Value::Int64(7))),
        (30, index_key(Value::Int64(9))),
    ] {
        store
            .test_posting_insert(shard_principal, ShardId::new(0), 5, value, vertex_id)
            .expect("posting");
    }
    for vertex_id in [10, 30] {
        store
            .label_posting_insert(shard_principal, ShardId::new(0), 2, vertex_id)
            .expect("label");
    }

    let page = store
        .lookup_range_page_for_label(&LookupRangePageForLabelRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 5,
            range: PostingRangeRequest::Between {
                low: index_key(Value::Int64(5)),
                high: index_key(Value::Int64(10)),
            },
            vertex_label_id: 2,
            after: None,
            limit: 10,
        })
        .expect("filtered page");
    assert_eq!(
        page.hits,
        vec![
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 10,
            },
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 30,
            },
        ]
    );
    assert!(page.done);
}

#[test]
fn lookup_label_for_shard_returns_only_local_shard() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    let shard_b = Principal::from_slice(&[2]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);
    attach_shard_canister(&store, router, ShardId::new(1), shard_b);

    store
        .label_posting_insert(shard_a, ShardId::new(0), 3, 10)
        .expect("shard 7");
    store
        .label_posting_insert(shard_b, ShardId::new(1), 3, 20)
        .expect("shard 9");

    let hits = store.lookup_label_for_shard(3, ShardId::new(0));
    assert_eq!(
        hits,
        vec![PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 10
        }]
    );
}

#[test]
fn lookup_label_page_paginates_within_shard() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    for vid in [1u32, 2, 3] {
        store
            .label_posting_insert(shard_a, ShardId::new(0), 4, vid)
            .expect("insert");
    }

    let page1 = store.lookup_label_page(&LabelLookupPageRequest {
        vertex_label_id: 4.into(),
        shard_id: ShardId::new(0),
        after: None,
        limit: 2,
    });
    assert_eq!(page1.hits.len(), 2);
    assert!(!page1.done);
    assert_eq!(
        page1.next,
        Some(LabelPostingCursor {
            shard_id: ShardId::new(0),
            vertex_id: 2.into()
        })
    );

    let page2 = store.lookup_label_page(&LabelLookupPageRequest {
        vertex_label_id: 4.into(),
        shard_id: ShardId::new(0),
        after: page1.next,
        limit: 2,
    });
    assert_eq!(page2.hits.len(), 1);
    assert!(page2.done);
}

#[test]
fn lookup_equal_page_paginates_and_resumes() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    for vid in [1u32, 2, 3] {
        store
            .test_posting_insert(shard_a, ShardId::new(0), 42, b"v".to_vec(), vid)
            .expect("insert");
    }

    let page1 = store
        .lookup_equal_page(&LookupEqualPageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 42,
            value: b"v".to_vec(),
            after: None,
            limit: 2,
        })
        .expect("page1");
    assert_eq!(page1.hits.len(), 2);
    assert!(!page1.done);
    assert_eq!(
        page1.next,
        Some(PropertyPostingCursor {
            value: b"v".to_vec(),
            shard_id: ShardId::new(0),
            vertex_id: 2,
        })
    );

    let page2 = store
        .lookup_equal_page(&LookupEqualPageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 42,
            value: b"v".to_vec(),
            after: page1.next,
            limit: 2,
        })
        .expect("page2");
    assert_eq!(
        page2.hits,
        vec![PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 3,
        }]
    );
    assert!(page2.done);
    assert_eq!(page2.next, None);
}

#[test]
fn lookup_equal_batch_answers_all_buckets_in_order() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    store
        .test_posting_insert(shard_a, ShardId::new(0), 1, b"a".to_vec(), 10)
        .expect("insert a");
    store
        .test_posting_insert(shard_a, ShardId::new(0), 2, b"b".to_vec(), 20)
        .expect("insert b");
    store
        .test_posting_insert(shard_a, ShardId::new(0), 2, b"b".to_vec(), 21)
        .expect("insert b2");
    store
        .test_posting_insert(shard_a, ShardId::new(0), 3, b"c".to_vec(), 30)
        .expect("insert c");

    let result = store
        .lookup_equal_batch(&LookupEqualBatchRequest {
            specs: vec![
                IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 1, b"a".to_vec()),
                IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 2, b"b".to_vec()),
                IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 3, b"c".to_vec()),
            ],
            limit: 10,
        })
        .expect("batch");

    assert_eq!(result.next, None);
    assert_eq!(result.pages.len(), 3);
    assert_eq!(
        result.pages[0].hits,
        vec![PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 10,
        }]
    );
    assert_eq!(
        result.pages[1].hits,
        vec![
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 20,
            },
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 21,
            },
        ]
    );
    assert!(result.pages.iter().all(|p| p.done));
}

#[test]
fn lookup_equal_batch_rejects_edge_subject() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    attach_shard_canister(&store, router, ShardId::new(0), Principal::from_slice(&[1]));

    let err = store
        .lookup_equal_batch(&LookupEqualBatchRequest {
            specs: vec![IndexEqualSpec::edge(
                TEST_PHYSICAL_INDEX_ID,
                7,
                b"e".to_vec(),
                Some(3),
            )],
            limit: 10,
        })
        .expect_err("edge spec rejected");
    assert_eq!(err, IndexError::InvalidBatchSubject);
}

#[test]
fn lookup_edge_equal_batch_answers_edge_buckets_and_rejects_vertex_subject() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    store
        .test_edge_posting_insert(
            shard_a,
            EdgePostingKey {
                physical_index_id: TEST_PHYSICAL_INDEX_ID,
                property_id: 7,
                value: b"e".to_vec(),
                label_id: 3,
                shard_id: ShardId::new(0),
                owner_vertex_id: 9,
                target: 0,
                slot_index: 0,
            },
        )
        .expect("insert edge posting");

    let result = store
        .lookup_edge_equal_batch(&LookupEdgeEqualBatchRequest {
            specs: vec![IndexEqualSpec::edge(
                TEST_PHYSICAL_INDEX_ID,
                7,
                b"e".to_vec(),
                Some(3),
            )],
            limit: 10,
        })
        .expect("batch");
    assert_eq!(result.next, None);
    assert_eq!(result.pages.len(), 1);
    assert_eq!(result.pages[0].hits.len(), 1);
    assert!(result.pages[0].done);

    let err = store
        .lookup_edge_equal_batch(&LookupEdgeEqualBatchRequest {
            specs: vec![IndexEqualSpec::vertex(
                TEST_PHYSICAL_INDEX_ID,
                7,
                b"e".to_vec(),
            )],
            limit: 10,
        })
        .expect_err("vertex spec rejected");
    assert_eq!(err, IndexError::InvalidBatchSubject);
}

#[test]
fn answer_batch_pages_stops_at_payload_boundary_without_touching_further_buckets() {
    // Each page carries four hits; the budget admits exactly one page beyond the empty envelope.
    let page_bytes = Encode!(&PostingHitPage {
        hits: (0..4)
            .map(|vertex_id| PostingHit {
                shard_id: ShardId::new(0),
                vertex_id,
            })
            .collect(),
        next: None,
        done: true,
    })
    .expect("encode page")
    .len();

    let mut calls = Vec::new();
    let (pages, next) = answer_batch_pages::<PostingHitPage, _>(5, 0, page_bytes + 1, |index| {
        calls.push(index);
        Ok(PostingHitPage {
            hits: (0..4)
                .map(|vertex_id| PostingHit {
                    shard_id: ShardId::new(0),
                    vertex_id,
                })
                .collect(),
            next: None,
            done: true,
        })
    })
    .expect("answer");

    assert_eq!(pages.len(), 1);
    assert_eq!(next, Some(1));
    // Only the boundary bucket is measured beyond the admitted page; buckets 2..5 are untouched.
    assert_eq!(calls, vec![0, 1]);
}

#[test]
fn lookup_range_page_walks_values_across_pages() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    for (vid, val) in [
        (100u32, vec![1u8]),
        (200u32, vec![2u8]),
        (300u32, vec![3u8]),
    ] {
        store
            .test_posting_insert(shard_a, ShardId::new(0), 42, val, vid)
            .expect("insert");
    }

    let mut seen = Vec::new();
    let mut after = None;
    loop {
        let page = store
            .lookup_range_page(&LookupRangePageRequest {
                physical_index_id: TEST_PHYSICAL_INDEX_ID,
                property_id: 42,
                range: PostingRangeRequest::Ge(vec![1]),
                after,
                limit: 1,
            })
            .expect("range page");
        seen.extend(page.hits.iter().map(|h| h.vertex_id));
        if page.done {
            break;
        }
        after = page.next;
    }
    assert_eq!(seen, vec![100, 200, 300]);
}

#[test]
fn lookup_range_page_descending_walks_down_from_the_top_across_pages() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    for (property, vid, val) in [
        (42, 100u32, vec![1u8]),
        (42, 200, vec![2]),
        (42, 300, vec![3]),
        (42, 320, vec![3]),
        (42, 400, vec![4]),
        (42, 500, vec![5]),
        // Another property's postings lie after the range and must not leak into it.
        (43, 900, vec![0]),
        (43, 910, vec![9]),
    ] {
        store
            .test_posting_insert(shard_a, ShardId::new(0), property, val, vid)
            .expect("insert");
    }

    let walk = |range: PostingRangeRequest, limit: u32| {
        let mut seen = Vec::new();
        let mut after = None;
        loop {
            let page = store
                .lookup_range_page_descending(&LookupRangePageRequest {
                    physical_index_id: TEST_PHYSICAL_INDEX_ID,
                    property_id: 42,
                    range: range.clone(),
                    after,
                    limit,
                })
                .expect("descending range page");
            assert!(page.hits.len() <= limit as usize);
            seen.extend(page.hits.iter().map(|h| h.vertex_id));
            if page.done {
                break;
            }
            after = page.next;
        }
        seen
    };
    for limit in [1, 2, 7] {
        assert_eq!(
            walk(PostingRangeRequest::Ge(vec![2]), limit),
            vec![500, 400, 320, 300, 200],
            "Ge, pages of {limit}"
        );
        assert_eq!(
            walk(
                PostingRangeRequest::Between {
                    low: vec![2],
                    high: vec![4],
                },
                limit,
            ),
            vec![320, 300, 200],
            "Between, pages of {limit}"
        );
        assert_eq!(
            walk(PostingRangeRequest::Lt(vec![3]), limit),
            vec![200, 100],
            "Lt, pages of {limit}"
        );
    }
}

#[test]
fn lookup_edge_equal_page_paginates_and_resumes() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    for slot in [0u32, 1, 2] {
        store
            .test_edge_posting_insert(
                shard_a,
                EdgePostingKey {
                    physical_index_id: TEST_PHYSICAL_INDEX_ID,
                    property_id: 88,
                    value: b"e".to_vec(),
                    label_id: 3,
                    shard_id: ShardId::new(0),
                    owner_vertex_id: 10,
                    target: 0,
                    slot_index: slot,
                },
            )
            .expect("insert edge posting");
    }

    let page1 = store
        .lookup_edge_equal_page(&LookupEdgeEqualPageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 88,
            value: b"e".to_vec(),
            label_id: Some(3),
            after: None,
            limit: 2,
        })
        .expect("page1");
    assert_eq!(page1.hits.len(), 2);
    assert!(!page1.done);
    assert_eq!(
        page1.next,
        Some(EdgePostingCursor {
            value: b"e".to_vec(),
            label_id: 3,
            shard_id: ShardId::new(0),
            owner_vertex_id: 10,
            target: 0,
            slot_index: 1,
        })
    );

    let page2 = store
        .lookup_edge_equal_page(&LookupEdgeEqualPageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 88,
            value: b"e".to_vec(),
            label_id: Some(3),
            after: page1.next,
            limit: 2,
        })
        .expect("page2");
    assert_eq!(page2.hits.len(), 1);
    assert_eq!(page2.hits[0].slot_index, 2);
    assert!(page2.done);
}

#[test]
fn lookup_edge_range_page_walks_values_across_pages() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    // One posting per encoded value; owner ids track the value so ordering is observable.
    for n in 0u32..3 {
        store
            .test_edge_posting_insert(
                shard_a,
                EdgePostingKey {
                    physical_index_id: TEST_PHYSICAL_INDEX_ID,
                    property_id: 88,
                    value: index_key(Value::Int64(i64::from(n))),
                    label_id: 3,
                    shard_id: ShardId::new(0),
                    owner_vertex_id: 100 + n,
                    target: 0,
                    slot_index: 0,
                },
            )
            .expect("insert edge posting");
    }

    let mut seen = Vec::new();
    let mut after = None;
    loop {
        let page = store
            .lookup_edge_range_page(&LookupEdgeRangePageRequest {
                physical_index_id: TEST_PHYSICAL_INDEX_ID,
                property_id: 88,
                range: PostingRangeRequest::Ge(index_key(Value::Int64(0))),
                label_id: None,
                after,
                limit: 1,
            })
            .expect("edge range page");
        seen.extend(page.hits.iter().map(|h| h.owner_vertex_id));
        if page.done {
            break;
        }
        after = page.next;
    }
    assert_eq!(seen, vec![100, 101, 102]);
}

#[test]
fn lookup_edge_range_page_between_is_exact_and_sieves_label_inside_interval() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    // Label 3 holds numeric values 0 and 5 inside [0, 9); label 7 holds 1 and 6 in the same
    // interval; a TEXT-domain posting must be excluded by the numeric bounds.
    let postings = [
        (index_key(Value::Int64(0)), 3u16, 10u32),
        (index_key(Value::Int64(5)), 3, 11),
        (index_key(Value::Int64(1)), 7, 12),
        (index_key(Value::Int64(6)), 7, 13),
        (index_key(Value::Int64(-1)), 3, 14),
        (index_key(Value::Int64(9)), 3, 15),
        (index_key(Value::Text("a".into())), 3, 16),
    ];
    for (value, label, owner) in postings {
        store
            .test_edge_posting_insert(
                shard_a,
                EdgePostingKey {
                    physical_index_id: TEST_PHYSICAL_INDEX_ID,
                    property_id: 88,
                    value,
                    label_id: label,
                    shard_id: ShardId::new(0),
                    owner_vertex_id: owner,
                    target: 0,
                    slot_index: 0,
                },
            )
            .expect("insert edge posting");
    }

    let low = index_key(Value::Int64(0));
    let high = index_key(Value::Int64(9));
    let page = store
        .lookup_edge_range_page(&LookupEdgeRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 88,
            range: PostingRangeRequest::Between {
                low: low.clone(),
                high: high.clone(),
            },
            label_id: Some(3),
            after: None,
            limit: 100,
        })
        .expect("labeled between page");
    assert!(page.done);
    let owners: Vec<_> = page.hits.iter().map(|h| h.owner_vertex_id).collect();
    assert_eq!(owners, vec![10, 11]);
    assert!(
        page.hits.iter().all(|h| h.label_id == 3),
        "label sieve must run inside the index call"
    );

    let unlabeled = store
        .lookup_edge_range_page(&LookupEdgeRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 88,
            range: PostingRangeRequest::Between { low, high },
            label_id: None,
            after: None,
            limit: 100,
        })
        .expect("unlabeled between page");
    assert!(unlabeled.done);
    let mut unlabeled_owners: Vec<_> = unlabeled.hits.iter().map(|h| h.owner_vertex_id).collect();
    unlabeled_owners.sort_unstable();
    assert_eq!(unlabeled_owners, vec![10, 11, 12, 13]);
}

#[test]
fn lookup_edge_range_page_one_sided_bound_excludes_boundary_value() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    for (n, owner) in [(2i64, 20u32), (3, 21), (4, 22)] {
        store
            .test_edge_posting_insert(
                shard_a,
                EdgePostingKey {
                    physical_index_id: TEST_PHYSICAL_INDEX_ID,
                    property_id: 88,
                    value: index_key(Value::Int64(n)),
                    label_id: 3,
                    shard_id: ShardId::new(0),
                    owner_vertex_id: owner,
                    target: 0,
                    slot_index: 0,
                },
            )
            .expect("insert edge posting");
    }

    // Strictly-above 3 excludes the boundary posting.
    let gt = store
        .lookup_edge_range_page(&LookupEdgeRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 88,
            range: PostingRangeRequest::Gt(index_key(Value::Int64(3))),
            label_id: None,
            after: None,
            limit: 100,
        })
        .expect("gt page");
    assert_eq!(
        gt.hits
            .iter()
            .map(|h| h.owner_vertex_id)
            .collect::<Vec<_>>(),
        vec![22]
    );

    // At-or-below 3 keeps the boundary posting.
    let le = store
        .lookup_edge_range_page(&LookupEdgeRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 88,
            range: PostingRangeRequest::Le(index_key(Value::Int64(3))),
            label_id: None,
            after: None,
            limit: 100,
        })
        .expect("le page");
    assert_eq!(
        le.hits
            .iter()
            .map(|h| h.owner_vertex_id)
            .collect::<Vec<_>>(),
        vec![20, 21]
    );
}

#[test]
fn lookup_edge_range_page_between_paginates_across_values_and_resumes() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    for n in 0u32..4 {
        store
            .test_edge_posting_insert(
                shard_a,
                EdgePostingKey {
                    physical_index_id: TEST_PHYSICAL_INDEX_ID,
                    property_id: 88,
                    value: index_key(Value::Int64(i64::from(n))),
                    label_id: 3,
                    shard_id: ShardId::new(0),
                    owner_vertex_id: 30 + n,
                    target: 0,
                    slot_index: 0,
                },
            )
            .expect("insert edge posting");
    }

    let low = index_key(Value::Int64(0));
    let high = index_key(Value::Int64(4));
    let page1 = store
        .lookup_edge_range_page(&LookupEdgeRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 88,
            range: PostingRangeRequest::Between {
                low: low.clone(),
                high: high.clone(),
            },
            label_id: None,
            after: None,
            limit: 2,
        })
        .expect("first between page");
    assert!(!page1.done);
    assert_eq!(
        page1
            .hits
            .iter()
            .map(|h| h.owner_vertex_id)
            .collect::<Vec<_>>(),
        vec![30, 31]
    );

    let page2 = store
        .lookup_edge_range_page(&LookupEdgeRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 88,
            range: PostingRangeRequest::Between { low, high },
            label_id: None,
            after: page1.next,
            limit: 2,
        })
        .expect("second between page");
    assert!(page2.done);
    assert_eq!(
        page2
            .hits
            .iter()
            .map(|h| h.owner_vertex_id)
            .collect::<Vec<_>>(),
        vec![32, 33]
    );
}

#[test]
fn lookup_edge_range_page_cursor_outside_interval_is_clamped_or_empty() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    for (n, owner) in [(2i64, 40u32), (3, 41)] {
        store
            .test_edge_posting_insert(
                shard_a,
                EdgePostingKey {
                    physical_index_id: TEST_PHYSICAL_INDEX_ID,
                    property_id: 88,
                    value: index_key(Value::Int64(n)),
                    label_id: 3,
                    shard_id: ShardId::new(0),
                    owner_vertex_id: owner,
                    target: 0,
                    slot_index: 0,
                },
            )
            .expect("insert edge posting");
    }

    let low = index_key(Value::Int64(2));
    let high = index_key(Value::Int64(4));

    // A cursor below `low` is clamped to an inclusive low bound.
    let below_low = store
        .lookup_edge_range_page(&LookupEdgeRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 88,
            range: PostingRangeRequest::Between {
                low: low.clone(),
                high: high.clone(),
            },
            label_id: None,
            after: Some(EdgePostingCursor {
                value: index_key(Value::Int64(0)),
                label_id: 3,
                shard_id: ShardId::new(0),
                owner_vertex_id: 0,
                target: 0,
                slot_index: 0,
            }),
            limit: 100,
        })
        .expect("cursor below low");
    assert_eq!(
        below_low
            .hits
            .iter()
            .map(|h| h.owner_vertex_id)
            .collect::<Vec<_>>(),
        vec![40, 41]
    );

    // A cursor at or above `high` leaves nothing in the interval.
    let at_high = store
        .lookup_edge_range_page(&LookupEdgeRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 88,
            range: PostingRangeRequest::Between { low, high },
            label_id: None,
            after: Some(EdgePostingCursor {
                value: index_key(Value::Int64(4)),
                label_id: 3,
                shard_id: ShardId::new(0),
                owner_vertex_id: 99,
                target: 0,
                slot_index: 0,
            }),
            limit: 100,
        })
        .expect("cursor at high");
    assert!(at_high.done);
    assert!(at_high.hits.is_empty());
}

#[test]
fn lookup_edge_range_page_rejects_inverted_and_oversized_bounds() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    let inverted = store
        .lookup_edge_range_page(&LookupEdgeRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 88,
            range: PostingRangeRequest::Between {
                low: index_key(Value::Int64(9)),
                high: index_key(Value::Int64(1)),
            },
            label_id: None,
            after: None,
            limit: 100,
        })
        .expect_err("inverted bounds must fail");
    assert!(
        inverted
            .to_string()
            .contains("range bounds are empty, inverted, or otherwise invalid"),
        "unexpected error: {inverted}"
    );

    let oversized = vec![0u8; gleaph_graph_kernel::index::MAX_INDEX_VALUE_KEY_BYTES + 1];
    let oversized_err = store
        .lookup_edge_range_page(&LookupEdgeRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 88,
            range: PostingRangeRequest::Between {
                low: oversized,
                high: index_key(Value::Int64(1)),
            },
            label_id: None,
            after: None,
            limit: 100,
        })
        .expect_err("oversized bound must fail");
    assert!(
        oversized_err.to_string().contains("IndexValueKeyTooLarge")
            || oversized_err
                .to_string()
                .contains("index value key exceeds"),
        "unexpected error: {oversized_err}"
    );

    let zero_limit = {
        store
            .test_edge_posting_insert(
                shard_a,
                EdgePostingKey {
                    physical_index_id: TEST_PHYSICAL_INDEX_ID,
                    property_id: 88,
                    value: index_key(Value::Int64(5)),
                    label_id: 3,
                    shard_id: ShardId::new(0),
                    owner_vertex_id: 50,
                    target: 0,
                    slot_index: 0,
                },
            )
            .expect("insert edge posting");
        store
            .lookup_edge_range_page(&LookupEdgeRangePageRequest {
                physical_index_id: TEST_PHYSICAL_INDEX_ID,
                property_id: 88,
                range: PostingRangeRequest::Ge(index_key(Value::Int64(0))),
                label_id: None,
                after: None,
                limit: 0,
            })
            .expect("zero limit page")
    };
    // Limit clamps to at least one, so the single posting is returned.
    assert_eq!(zero_limit.hits.len(), 1);
}

#[test]
fn lookup_range_page_between_is_exact_and_excludes_non_numeric_domain() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    // Numeric postings for property 42.
    let neg_one = index_key(Value::Int64(-1));
    let zero = index_key(Value::Int64(0));
    let five = index_key(Value::Int64(5));
    let nine = index_key(Value::Int64(9));
    let text_a = index_key(Value::Text("a".into()));

    for (vid, val) in [
        (100u32, neg_one.clone()),
        (200u32, zero.clone()),
        (300u32, five.clone()),
        (400u32, nine.clone()),
        (500u32, text_a.clone()),
    ] {
        store
            .test_posting_insert(shard_a, ShardId::new(0), 42, val, vid)
            .expect("insert");
    }

    // [0, 9): includes 0 and 5, excludes -1 and 9, and excludes the text value.
    let (low, _high_for_0) =
        leaph_gql::range_bounds(&Value::Int64(0), leaph_gql::ast::CmpOp::Ge).unwrap();
    let high = leaph_gql::range_bounds(&Value::Int64(9), leaph_gql::ast::CmpOp::Lt)
        .unwrap()
        .1;

    let page = store
        .lookup_range_page(&LookupRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 42,
            range: PostingRangeRequest::Between { low, high },
            after: None,
            limit: 100,
        })
        .expect("bounded range page");
    assert!(page.done);
    let mut ids: Vec<_> = page.hits.iter().map(|h| h.vertex_id).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec![200, 300]);
}

#[test]
fn lookup_range_page_between_unpopulated_range_returns_done() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    let five = index_key(Value::Int64(5));
    let six = index_key(Value::Int64(6));
    let seven = index_key(Value::Int64(7));
    store
        .test_posting_insert(shard_a, ShardId::new(0), 42, five.clone(), 1)
        .expect("insert");

    // [6, 7) is structurally valid but contains no postings in this fixture.
    let page = store
        .lookup_range_page(&LookupRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 42,
            range: PostingRangeRequest::Between {
                low: six,
                high: seven,
            },
            after: None,
            limit: 100,
        })
        .expect("unpopulated range page");
    assert!(page.done);
    assert!(page.hits.is_empty());
}

#[test]
fn lookup_range_page_between_clamps_cursor_below_low_to_inclusive_low() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    // Posting exactly at the lower bound: (property 42, value 2, shard 0, vertex 0).
    let low = index_key(Value::Int64(2));
    let high = index_key(Value::Int64(4));
    store
        .test_posting_insert(shard_a, ShardId::new(0), 42, low.clone(), 0)
        .expect("insert low-bound posting");
    // One above low.
    let key3 = index_key(Value::Int64(3));
    store
        .test_posting_insert(shard_a, ShardId::new(0), 42, key3, 1)
        .expect("insert");

    // A cursor below `low` must be clamped to an inclusive low bound, so the posting at vertex 0
    // is returned.
    let below_low = index_key(Value::Int64(0));
    let page = store
        .lookup_range_page(&LookupRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 42,
            range: PostingRangeRequest::Between {
                low: low.clone(),
                high: high.clone(),
            },
            after: Some(PropertyPostingCursor {
                value: below_low,
                shard_id: ShardId::new(0),
                vertex_id: 0,
            }),
            limit: 100,
        })
        .expect("page with cursor below low");
    assert!(page.done);
    let ids: Vec<_> = page.hits.iter().map(|h| h.vertex_id).collect();
    assert_eq!(ids, vec![0, 1]);
}

#[test]
fn lookup_range_page_between_returns_empty_when_cursor_at_or_above_high() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    for vid in 0..5u32 {
        let key = index_key(Value::Int64(i64::from(vid)));
        store
            .test_posting_insert(shard_a, ShardId::new(0), 42, key, vid + 100)
            .expect("insert");
    }

    let low = index_key(Value::Int64(0));
    let high = index_key(Value::Int64(4));

    // Cursor at `high` itself means nothing remains in [low, high).
    let at_high = index_key(Value::Int64(4));
    let page = store
        .lookup_range_page(&LookupRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 42,
            range: PostingRangeRequest::Between {
                low: low.clone(),
                high: high.clone(),
            },
            after: Some(PropertyPostingCursor {
                value: at_high,
                shard_id: ShardId::new(0),
                vertex_id: 0,
            }),
            limit: 100,
        })
        .expect("page with cursor at high");
    assert!(page.done);
    assert!(page.hits.is_empty());
}

#[test]
fn lookup_range_page_between_rejects_oversized_cursor() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    let low = index_key(Value::Int64(0));
    let high = index_key(Value::Int64(4));
    let oversized = vec![0u8; gleaph_graph_kernel::index::MAX_INDEX_VALUE_KEY_BYTES + 1];
    let err = store
        .lookup_range_page(&LookupRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 42,
            range: PostingRangeRequest::Between { low, high },
            after: Some(PropertyPostingCursor {
                value: oversized,
                shard_id: ShardId::new(0),
                vertex_id: 0,
            }),
            limit: 100,
        })
        .expect_err("oversized cursor must fail");
    assert!(
        err.to_string().contains("index value key exceeds")
            || err.to_string().contains("IndexValueKeyTooLarge"),
        "unexpected error: {err}"
    );
}

#[test]
fn lookup_range_page_between_paginates_and_resumes() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    // Insert five numeric values 0..=4 under property 42.
    for vid in 0..5u32 {
        let key = index_key(Value::Int64(i64::from(vid)));
        store
            .test_posting_insert(shard_a, ShardId::new(0), 42, key, vid + 100)
            .expect("insert");
    }

    // [1, 4) should return vids 1 and 2 (vertex ids 101 and 102), then vid 3 (103).
    let low = index_key(Value::Int64(1));
    let high = index_key(Value::Int64(4));

    let page1 = store
        .lookup_range_page(&LookupRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 42,
            range: PostingRangeRequest::Between {
                low: low.clone(),
                high: high.clone(),
            },
            after: None,
            limit: 2,
        })
        .expect("first page");
    assert!(!page1.done);
    assert_eq!(page1.hits.len(), 2);
    let ids1: Vec<_> = page1.hits.iter().map(|h| h.vertex_id).collect();
    assert_eq!(ids1, vec![101, 102]);
    let cursor = page1.next.expect("page1 cursor");

    let page2 = store
        .lookup_range_page(&LookupRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 42,
            range: PostingRangeRequest::Between { low, high },
            after: Some(cursor),
            limit: 2,
        })
        .expect("second page");
    assert!(page2.done);
    assert_eq!(page2.hits.len(), 1);
    assert_eq!(page2.hits[0].vertex_id, 103);
}

#[test]
fn lookup_range_page_between_is_isolated_per_property_id() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    let low = index_key(Value::Int64(0));
    let high = index_key(Value::Int64(10));
    store
        .test_posting_insert(shard_a, ShardId::new(0), 7, low.clone(), 1)
        .expect("insert property 7");
    store
        .test_posting_insert(shard_a, ShardId::new(0), 8, low.clone(), 2)
        .expect("insert property 8");

    let page = store
        .lookup_range_page(&LookupRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 7,
            range: PostingRangeRequest::Between {
                low: low.clone(),
                high: high.clone(),
            },
            after: None,
            limit: 100,
        })
        .expect("property 7 page");
    assert!(page.done);
    assert_eq!(page.hits.len(), 1);
    assert_eq!(page.hits[0].vertex_id, 1);
}

#[test]
fn lookup_range_page_between_rejects_inverted_bounds() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    let err = store
        .lookup_range_page(&LookupRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 42,
            range: PostingRangeRequest::Between {
                low: index_key(Value::Int64(9)),
                high: index_key(Value::Int64(1)),
            },
            after: None,
            limit: 100,
        })
        .expect_err("inverted bounds must fail");
    assert!(
        err.to_string()
            .contains("range bounds are empty, inverted, or otherwise invalid"),
        "unexpected error: {err}"
    );
}

#[test]
fn lookup_range_page_between_rejects_oversized_bound() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    let oversized = vec![0u8; gleaph_graph_kernel::index::MAX_INDEX_VALUE_KEY_BYTES + 1];
    let valid = index_key(Value::Int64(1));
    let err = store
        .lookup_range_page(&LookupRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 42,
            range: PostingRangeRequest::Between {
                low: oversized,
                high: valid,
            },
            after: None,
            limit: 100,
        })
        .expect_err("oversized low bound must fail");
    assert!(
        err.to_string().contains("IndexValueKeyTooLarge")
            || err.to_string().contains("index value key exceeds"),
        "unexpected error: {err}"
    );
}

#[test]
fn lookup_range_page_between_clamps_zero_limit() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_a = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_a);

    let key = index_key(Value::Int64(5));
    store
        .test_posting_insert(shard_a, ShardId::new(0), 42, key.clone(), 1)
        .expect("insert");

    let page = store
        .lookup_range_page(&LookupRangePageRequest {
            physical_index_id: TEST_PHYSICAL_INDEX_ID,
            property_id: 42,
            range: PostingRangeRequest::Between {
                low: key.clone(),
                high: index_key(Value::Int64(6)),
            },
            after: None,
            limit: 0,
        })
        .expect("page with zero limit");
    // Limit is clamped to at least one, so the single posting is returned.
    assert!(page.done);
    assert_eq!(page.hits.len(), 1);
}

#[test]
fn lookup_label_intersection_returns_common_vertices() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    for vid in [10u32, 20, 30] {
        store
            .label_posting_insert(shard_principal, ShardId::new(0), 1, vid)
            .expect("L1");
        store
            .label_posting_insert(shard_principal, ShardId::new(0), 2, vid)
            .expect("L2");
    }
    store
        .label_posting_insert(shard_principal, ShardId::new(0), 1, 40)
        .expect("L1 only");

    let hits = store.lookup_label_intersection(&[1, 2]);
    assert_eq!(hits.len(), 3);
    assert!(hits.contains(&PostingHit {
        shard_id: ShardId::new(0),
        vertex_id: 10
    }));
    assert!(!hits.iter().any(|hit| hit.vertex_id == 40));
}

#[test]
fn count_postings_by_value_for_label_sieves_by_label() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard_principal = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard_principal);

    let property_id = 42;
    let us = index_key(Value::Text("US".into()));
    let uk = index_key(Value::Text("UK".into()));
    for vid in [1, 2, 3] {
        store
            .test_posting_insert(
                shard_principal,
                ShardId::new(0),
                property_id,
                us.clone(),
                vid,
            )
            .expect("us");
        store
            .label_posting_insert(shard_principal, ShardId::new(0), 5, vid)
            .expect("person");
    }
    store
        .test_posting_insert(shard_principal, ShardId::new(0), property_id, uk.clone(), 4)
        .expect("uk unlabeled");

    let counts =
        store.count_postings_by_value_for_label(TEST_PHYSICAL_INDEX_ID, property_id, 5, 1, 100);
    assert_eq!(counts.len(), 1);
    assert_eq!(counts[0].encoded_value, us);
    assert_eq!(counts[0].count, 3);
}

#[test]
fn edge_posting_insert_remove_and_lookup_equal() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let owner = Principal::from_slice(&[3]);
    attach_shard_canister(&store, router, ShardId::new(0), owner);

    let property_id = 77;
    let value = index_key(Value::Int64(5));
    store
        .test_edge_posting_insert(
            owner,
            EdgePostingKey {
                physical_index_id: TEST_PHYSICAL_INDEX_ID,
                property_id,
                value: value.clone(),
                label_id: 9,
                shard_id: ShardId::new(0),
                owner_vertex_id: 100,
                target: 0,
                slot_index: 2,
            },
        )
        .expect("insert");
    store
        .test_edge_posting_insert(
            owner,
            EdgePostingKey {
                physical_index_id: TEST_PHYSICAL_INDEX_ID,
                property_id,
                value: value.clone(),
                label_id: 9,
                shard_id: ShardId::new(0),
                owner_vertex_id: 101,
                target: 0,
                slot_index: 0,
            },
        )
        .expect("insert other slot");

    let hits = store
        .test_lookup_edge_equal(property_id, &value, Some(9))
        .expect("lookup_edge_equal");
    assert_eq!(hits.len(), 2);
    assert!(
        hits.iter()
            .any(|h| h.owner_vertex_id == 100 && h.slot_index == 2)
    );
    assert!(
        hits.iter()
            .any(|h| h.owner_vertex_id == 101 && h.slot_index == 0)
    );

    store
        .test_edge_posting_remove(
            owner,
            EdgePostingKey {
                physical_index_id: TEST_PHYSICAL_INDEX_ID,
                property_id,
                value: value.clone(),
                label_id: 9,
                shard_id: ShardId::new(0),
                owner_vertex_id: 100,
                target: 0,
                slot_index: 2,
            },
        )
        .expect("remove");
    let remaining = store
        .test_lookup_edge_equal(property_id, &value, None)
        .expect("lookup_edge_equal");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].owner_vertex_id, 101);
}

#[test]
fn edge_posting_lookup_filters_by_label_prefix() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let owner = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), owner);

    let property_id = 88;
    let value = index_key(Value::Int64(1));
    store
        .test_edge_posting_insert(
            owner,
            EdgePostingKey {
                physical_index_id: TEST_PHYSICAL_INDEX_ID,
                property_id,
                value: value.clone(),
                label_id: 1,
                shard_id: ShardId::new(0),
                owner_vertex_id: 10,
                target: 0,
                slot_index: 0,
            },
        )
        .expect("label 1");
    store
        .test_edge_posting_insert(
            owner,
            EdgePostingKey {
                physical_index_id: TEST_PHYSICAL_INDEX_ID,
                property_id,
                value: value.clone(),
                label_id: 2,
                shard_id: ShardId::new(0),
                owner_vertex_id: 11,
                target: 0,
                slot_index: 0,
            },
        )
        .expect("label 2");

    assert_eq!(
        store
            .test_lookup_edge_equal(property_id, &value, Some(1))
            .expect("lookup_edge_equal")
            .len(),
        1
    );
    assert_eq!(
        store
            .test_lookup_edge_equal(property_id, &value, None)
            .expect("lookup_edge_equal")
            .len(),
        2
    );
}

fn bytes_index_key_of_len(len: usize) -> Vec<u8> {
    assert!(len >= 3);
    index_key(Value::Bytes(vec![1u8; len - 3]))
}

#[test]
fn posting_insert_accepts_at_limit_key_and_rejects_over_limit_without_stable_mutation() {
    use gleaph_graph_kernel::index::MAX_INDEX_VALUE_KEY_BYTES;

    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);

    let at_limit = bytes_index_key_of_len(MAX_INDEX_VALUE_KEY_BYTES);
    let over_limit = bytes_index_key_of_len(MAX_INDEX_VALUE_KEY_BYTES + 1);
    assert_eq!(at_limit.len(), MAX_INDEX_VALUE_KEY_BYTES);
    assert_eq!(over_limit.len(), MAX_INDEX_VALUE_KEY_BYTES + 1);

    store
        .test_posting_insert(shard, ShardId::new(0), 1, at_limit.clone(), 10)
        .expect("at-limit insert");
    assert_eq!(
        store
            .test_lookup_equal(1, &at_limit)
            .expect("lookup_equal")
            .len(),
        1
    );

    assert_eq!(
        store.test_posting_insert(shard, ShardId::new(0), 1, over_limit.clone(), 11),
        Err(IndexError::IndexValueKeyTooLarge)
    );
    assert_eq!(
        store.test_lookup_equal(1, &over_limit),
        Err(IndexError::IndexValueKeyTooLarge)
    );
    assert_eq!(
        store
            .test_lookup_equal(1, &at_limit)
            .expect("lookup_equal")
            .len(),
        1
    );
}

#[test]
fn edge_posting_insert_rejects_over_limit_without_stable_mutation() {
    use gleaph_graph_kernel::index::MAX_INDEX_VALUE_KEY_BYTES;

    let store = IndexStore::new();
    let router = init_test_store(&store);
    let owner = Principal::from_slice(&[2]);
    attach_shard_canister(&store, router, ShardId::new(0), owner);

    let over_limit = bytes_index_key_of_len(MAX_INDEX_VALUE_KEY_BYTES + 1);
    assert_eq!(
        store.test_edge_posting_insert(
            owner,
            EdgePostingKey {
                physical_index_id: TEST_PHYSICAL_INDEX_ID,
                property_id: 9,
                value: over_limit.clone(),
                label_id: 3,
                shard_id: ShardId::new(0),
                owner_vertex_id: 10,
                target: 0,
                slot_index: 0,
            }
        ),
        Err(IndexError::IndexValueKeyTooLarge)
    );
    assert_eq!(
        store.test_lookup_edge_equal(9, &over_limit, None),
        Err(IndexError::IndexValueKeyTooLarge)
    );
}

/// Insert refuses an oversized value, so no such posting exists; removing one is an `Ok` no-op,
/// which keeps a shard's maintenance from wedging on a value that was never indexable.
#[test]
fn posting_remove_of_oversized_value_is_a_no_op() {
    use gleaph_graph_kernel::index::MAX_INDEX_VALUE_KEY_BYTES;

    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[3]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);

    let oversized = bytes_index_key_of_len(MAX_INDEX_VALUE_KEY_BYTES + 1);
    assert_eq!(
        store.test_posting_insert(shard, ShardId::new(0), 5, oversized.clone(), 7),
        Err(IndexError::IndexValueKeyTooLarge)
    );
    store
        .test_posting_remove(shard, ShardId::new(0), 5, oversized, 7)
        .expect("removing an oversized value is a no-op");
    assert!(INDEX_VERTEX_POSTINGS.with_borrow(gleaph_posting_lists::PostingLists::is_empty));
}

/// The edge counterpart of `posting_remove_of_oversized_value_is_a_no_op`.
#[test]
fn edge_posting_remove_of_oversized_value_is_a_no_op() {
    use gleaph_graph_kernel::index::MAX_INDEX_VALUE_KEY_BYTES;

    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[5]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);

    let key = EdgePostingKey {
        physical_index_id: TEST_PHYSICAL_INDEX_ID,
        property_id: 9,
        value: bytes_index_key_of_len(MAX_INDEX_VALUE_KEY_BYTES + 1),
        label_id: 3,
        shard_id: ShardId::new(0),
        owner_vertex_id: 10,
        target: 0,
        slot_index: 0,
    };
    store
        .test_edge_posting_remove(shard, key)
        .expect("removing an oversized value is a no-op");
    assert!(INDEX_EDGE_POSTINGS.with_borrow(gleaph_posting_lists::PostingLists::is_empty));
}

#[test]
fn read_boundaries_reject_oversized_keys_without_false_empty_range() {
    use gleaph_graph_kernel::index::MAX_INDEX_VALUE_KEY_BYTES;

    let store = IndexStore::new();
    init_test_store(&store);
    let oversized = bytes_index_key_of_len(MAX_INDEX_VALUE_KEY_BYTES + 1);

    assert_eq!(
        store.test_lookup_equal(1, &oversized),
        Err(IndexError::IndexValueKeyTooLarge)
    );
    assert_eq!(
        store.test_lookup_edge_equal(2, &oversized, None),
        Err(IndexError::IndexValueKeyTooLarge)
    );
    assert_eq!(
        store.test_lookup_range(3, &PostingRangeRequest::Ge(oversized.clone())),
        Err(IndexError::IndexValueKeyTooLarge)
    );
    assert_eq!(
        store.lookup_intersection(&gleaph_graph_kernel::index::IndexIntersectionRequest {
            specs: vec![
                IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 1, b"ok".to_vec()),
                IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, 2, oversized),
            ],
        }),
        Err(IndexError::IndexValueKeyTooLarge)
    );
}

#[test]
fn lookup_range_intersection_page_filters_range_walk_by_equality_arm() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);

    let range_property = 10u32;
    let eq_property = 11u32;
    let category_doc = index_key(Value::Text("doc".into()));
    let category_other = index_key(Value::Text("other".into()));

    // price >= 5 encoded range: include vids 1..=4 by price, but only 1,3 have category=doc.
    for vid in [1u32, 2u32, 3u32, 4u32] {
        let price = index_key(Value::Int64(i64::from(vid)));
        store
            .test_posting_insert(shard, ShardId::new(0), range_property, price, vid)
            .expect("price insert");
    }
    for vid in [1u32, 3u32] {
        store
            .test_posting_insert(
                shard,
                ShardId::new(0),
                eq_property,
                category_doc.clone(),
                vid,
            )
            .expect("doc insert");
    }
    store
        .test_posting_insert(
            shard,
            ShardId::new(0),
            eq_property,
            category_other.clone(),
            2,
        )
        .expect("other insert");

    let (low, high) =
        leaph_gql::range_bounds(&Value::Int64(2), leaph_gql::ast::CmpOp::Ge).expect("range bounds");

    let req = LookupRangeIntersectionPageRequest {
        range_physical_index_id: TEST_PHYSICAL_INDEX_ID,
        range_property_id: range_property,
        low,
        high,
        equal_specs: vec![IndexEqualSpec::vertex(
            TEST_PHYSICAL_INDEX_ID,
            eq_property,
            category_doc,
        )],
        after: None,
        limit: 100,
    };
    let page = store
        .lookup_range_intersection_page(&req)
        .expect("lookup_range_intersection_page");
    let mut vids: Vec<u32> = page.hits.iter().map(|h| h.vertex_id).collect();
    vids.sort_unstable();
    assert_eq!(vids, vec![3]);
    assert!(page.done, "single-page range should be terminal");
}

#[test]
fn lookup_range_intersection_page_for_label_sieves_inside_index_call() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);

    for vertex_id in [1u32, 2, 3, 4] {
        store
            .test_posting_insert(
                shard,
                ShardId::new(0),
                10,
                index_key(Value::Int64(i64::from(vertex_id))),
                vertex_id,
            )
            .expect("range posting");
    }
    for vertex_id in [3u32, 4] {
        store
            .test_posting_insert(shard, ShardId::new(0), 11, b"doc".to_vec(), vertex_id)
            .expect("equality posting");
    }
    store
        .label_posting_insert(shard, ShardId::new(0), 2, 3)
        .expect("label posting");

    let (low, high) =
        leaph_gql::range_bounds(&Value::Int64(2), leaph_gql::ast::CmpOp::Ge).expect("range bounds");
    let page = store
        .lookup_range_intersection_page_for_label(&LookupRangeIntersectionPageForLabelRequest {
            range_physical_index_id: TEST_PHYSICAL_INDEX_ID,
            range_property_id: 10,
            low,
            high,
            equal_specs: vec![IndexEqualSpec::vertex(
                TEST_PHYSICAL_INDEX_ID,
                11,
                b"doc".to_vec(),
            )],
            vertex_label_id: 2,
            after: None,
            limit: 10,
        })
        .expect("filtered range intersection page");
    assert_eq!(
        page.hits,
        vec![PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 3,
        }]
    );
    assert!(page.done);
}

#[test]
fn lookup_range_intersection_page_filters_range_walk_by_multiple_equality_arms() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);

    let range_property = 10u32;
    let eq_category = 11u32;
    let eq_tenant = 12u32;
    let eq_org = 13u32;
    let category_doc = index_key(Value::Text("doc".into()));
    let tenant_a = index_key(Value::Text("tenant_a".into()));
    let org_x = index_key(Value::Text("org_x".into()));

    // price >= 3 => vids 3,4,5,6; only 4 satisfies all three equality arms.
    for vid in [1u32, 2u32, 3u32, 4u32, 5u32, 6u32] {
        let price = index_key(Value::Int64(i64::from(vid)));
        store
            .test_posting_insert(shard, ShardId::new(0), range_property, price, vid)
            .expect("price insert");
    }
    for vid in [1u32, 4u32] {
        store
            .test_posting_insert(
                shard,
                ShardId::new(0),
                eq_category,
                category_doc.clone(),
                vid,
            )
            .expect("category insert");
    }
    for vid in [3u32, 4u32] {
        store
            .test_posting_insert(shard, ShardId::new(0), eq_tenant, tenant_a.clone(), vid)
            .expect("tenant insert");
    }
    for vid in [4u32, 5u32] {
        store
            .test_posting_insert(shard, ShardId::new(0), eq_org, org_x.clone(), vid)
            .expect("org insert");
    }

    let (low, high) =
        leaph_gql::range_bounds(&Value::Int64(3), leaph_gql::ast::CmpOp::Ge).expect("range bounds");

    // Verify canonical sieve order: arms are sorted by (property_id, value), not request order.
    let req = LookupRangeIntersectionPageRequest {
        range_physical_index_id: TEST_PHYSICAL_INDEX_ID,
        range_property_id: range_property,
        low,
        high,
        equal_specs: vec![
            IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, eq_org, org_x.clone()),
            IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, eq_tenant, tenant_a.clone()),
            IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, eq_category, category_doc.clone()),
        ],
        after: None,
        limit: 100,
    };
    let page = store
        .lookup_range_intersection_page(&req)
        .expect("lookup_range_intersection_page multi");
    assert_eq!(page.hits.len(), 1);
    assert_eq!(page.hits[0].vertex_id, 4);
    assert!(page.done);
}

#[test]
fn lookup_range_intersection_page_rejects_zero_equal_specs() {
    let store = IndexStore::new();
    init_test_store(&store);
    let req = LookupRangeIntersectionPageRequest {
        range_physical_index_id: TEST_PHYSICAL_INDEX_ID,
        range_property_id: 1,
        low: vec![0u8],
        high: vec![1u8],
        equal_specs: vec![],
        after: None,
        limit: 10,
    };
    assert_eq!(
        store.lookup_range_intersection_page(&req),
        Err(IndexError::MissingEqualityIntersectionArms)
    );
}

#[test]
fn lookup_range_intersection_page_rejects_nine_equal_specs() {
    let store = IndexStore::new();
    init_test_store(&store);
    let over_max = MAX_EQUALITY_INTERSECTION_ARMS + 1;
    let specs: Vec<IndexEqualSpec> = (0..over_max)
        .map(|i| {
            IndexEqualSpec::vertex(
                TEST_PHYSICAL_INDEX_ID,
                u32::try_from(i).expect("arm index fits u32"),
                vec![u8::try_from(i).expect("arm index fits u8")],
            )
        })
        .collect();
    let req = LookupRangeIntersectionPageRequest {
        range_physical_index_id: TEST_PHYSICAL_INDEX_ID,
        range_property_id: 1,
        low: vec![0u8],
        high: vec![1u8],
        equal_specs: specs,
        after: None,
        limit: 10,
    };
    assert_eq!(
        store.lookup_range_intersection_page(&req),
        Err(IndexError::TooManyEqualityIntersectionArms)
    );
}

#[test]
fn lookup_range_intersection_page_preserves_cursor_on_empty_survivor_page() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);

    let range_property = 10u32;
    let eq_property = 11u32;
    let category_doc = index_key(Value::Text("doc".into()));

    // Two range pages: first page has no doc matches; second page has one doc match.
    for vid in [1u32, 2u32, 3u32] {
        let price = index_key(Value::Int64(i64::from(vid)));
        store
            .test_posting_insert(shard, ShardId::new(0), range_property, price, vid)
            .expect("price insert");
    }
    store
        .test_posting_insert(shard, ShardId::new(0), eq_property, category_doc.clone(), 3)
        .expect("doc insert");

    let (low, high) =
        leaph_gql::range_bounds(&Value::Int64(1), leaph_gql::ast::CmpOp::Ge).expect("range bounds");

    // First page: limit 2 captures vids 1,2; neither has category=doc.
    let first = LookupRangeIntersectionPageRequest {
        range_physical_index_id: TEST_PHYSICAL_INDEX_ID,
        range_property_id: range_property,
        low: low.clone(),
        high: high.clone(),
        equal_specs: vec![IndexEqualSpec::vertex(
            TEST_PHYSICAL_INDEX_ID,
            eq_property,
            category_doc.clone(),
        )],
        after: None,
        limit: 2,
    };
    let first_page = store
        .lookup_range_intersection_page(&first)
        .expect("first page");
    assert!(
        first_page.hits.is_empty(),
        "first survivor page should be empty"
    );
    assert!(
        !first_page.done,
        "range walk must continue when survivors are empty but cursor remains"
    );
    let after = first_page.next.expect("first page cursor");

    // Second page: captures vid 3, which has category=doc.
    let second = LookupRangeIntersectionPageRequest {
        range_physical_index_id: TEST_PHYSICAL_INDEX_ID,
        range_property_id: range_property,
        low: low.clone(),
        high: high.clone(),
        equal_specs: vec![IndexEqualSpec::vertex(
            TEST_PHYSICAL_INDEX_ID,
            eq_property,
            category_doc,
        )],
        after: Some(after),
        limit: 2,
    };
    let second_page = store
        .lookup_range_intersection_page(&second)
        .expect("second page");
    assert_eq!(second_page.hits.len(), 1);
    assert_eq!(second_page.hits[0].vertex_id, 3);
    assert!(second_page.done);
}

fn build_n_arm_range_intersection_store(
    sieve_count: usize,
    matched_vid: u32,
) -> (IndexStore, Principal, u32, Vec<(u32, Vec<u8>)>) {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);

    let range_property = 100u32;
    let mut eq_properties = Vec::with_capacity(sieve_count);

    // price in [3, 8] => candidate vids 3..=7; only matched_vid gets all equality postings.
    for vid in [1u32, 2u32, 3u32, 4u32, 5u32, 6u32, 7u32, 8u32] {
        let price = index_key(Value::Int64(i64::from(vid)));
        store
            .test_posting_insert(shard, ShardId::new(0), range_property, price, vid)
            .expect("price insert");
    }

    for i in 0..sieve_count {
        let eq_property = 101u32 + i as u32;
        let value = index_key(Value::Text(format!("arm_{i}")));
        // Only the matched vertex (and a decoy below the range) gets the value for this arm;
        // the rest of the in-range vids are missing it.
        for vid in [matched_vid, 2u32] {
            store
                .test_posting_insert(shard, ShardId::new(0), eq_property, value.clone(), vid)
                .expect("eq insert");
        }
        eq_properties.push((eq_property, value));
    }

    (store, shard, range_property, eq_properties)
}

#[test]
fn lookup_range_intersection_page_filters_by_four_equality_arms() {
    let (store, _shard, range_property, eq_properties) = build_n_arm_range_intersection_store(4, 5);

    let (low, high) =
        leaph_gql::range_bounds(&Value::Int64(3), leaph_gql::ast::CmpOp::Ge).expect("range bounds");

    let specs: Vec<IndexEqualSpec> = eq_properties
        .into_iter()
        .map(|(property_id, value)| {
            IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, property_id, value)
        })
        .collect();
    assert_eq!(specs.len(), 4);

    let req = LookupRangeIntersectionPageRequest {
        range_physical_index_id: TEST_PHYSICAL_INDEX_ID,
        range_property_id: range_property,
        low,
        high,
        equal_specs: specs,
        after: None,
        limit: 100,
    };
    let page = store
        .lookup_range_intersection_page(&req)
        .expect("four-arm intersection");
    assert_eq!(page.hits.len(), 1);
    assert_eq!(page.hits[0].vertex_id, 5);
    assert!(page.done);
}

#[test]
fn lookup_range_intersection_page_filters_by_eight_equality_arms() {
    let (store, _shard, range_property, eq_properties) = build_n_arm_range_intersection_store(8, 6);

    let (low, high) =
        leaph_gql::range_bounds(&Value::Int64(3), leaph_gql::ast::CmpOp::Ge).expect("range bounds");

    let specs: Vec<IndexEqualSpec> = eq_properties
        .into_iter()
        .map(|(property_id, value)| {
            IndexEqualSpec::vertex(TEST_PHYSICAL_INDEX_ID, property_id, value)
        })
        .collect();
    assert_eq!(specs.len(), 8);

    let req = LookupRangeIntersectionPageRequest {
        range_physical_index_id: TEST_PHYSICAL_INDEX_ID,
        range_property_id: range_property,
        low,
        high,
        equal_specs: specs,
        after: None,
        limit: 100,
    };
    let page = store
        .lookup_range_intersection_page(&req)
        .expect("eight-arm intersection");
    assert_eq!(page.hits.len(), 1);
    assert_eq!(page.hits[0].vertex_id, 6);
    assert!(page.done);
}

#[test]
fn lookup_range_intersection_page_rejects_non_vertex_equal_spec() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);

    let (low, high) =
        leaph_gql::range_bounds(&Value::Int64(0), leaph_gql::ast::CmpOp::Ge).expect("range bounds");
    let req = LookupRangeIntersectionPageRequest {
        range_physical_index_id: TEST_PHYSICAL_INDEX_ID,
        range_property_id: 1,
        low,
        high,
        equal_specs: vec![IndexEqualSpec::edge(
            TEST_PHYSICAL_INDEX_ID,
            2,
            b"v".to_vec(),
            Some(1),
        )],
        after: None,
        limit: 10,
    };
    let err = store
        .lookup_range_intersection_page(&req)
        .expect_err("non-vertex spec must be rejected");
    assert_eq!(err, IndexError::InvalidIntersectionSubject);
}

#[test]
fn lookup_range_intersection_page_rejects_malformed_bounds() {
    let store = IndexStore::new();
    init_test_store(&store);
    let req = LookupRangeIntersectionPageRequest {
        range_physical_index_id: TEST_PHYSICAL_INDEX_ID,
        range_property_id: 1,
        low: vec![2u8],
        high: vec![1u8],
        equal_specs: vec![IndexEqualSpec::vertex(
            TEST_PHYSICAL_INDEX_ID,
            2,
            b"v".to_vec(),
        )],
        after: None,
        limit: 10,
    };
    assert_eq!(
        store.lookup_range_intersection_page(&req),
        Err(IndexError::InvalidRangeBounds)
    );
}

#[test]
fn lookup_range_intersection_page_empty_range_returns_terminal_page() {
    let store = IndexStore::new();
    init_test_store(&store);
    let (low, high) = leaph_gql::range_bounds(&Value::Int64(10), leaph_gql::ast::CmpOp::Ge)
        .expect("range bounds");
    let req = LookupRangeIntersectionPageRequest {
        range_physical_index_id: TEST_PHYSICAL_INDEX_ID,
        range_property_id: 1,
        low,
        high,
        equal_specs: vec![IndexEqualSpec::vertex(
            TEST_PHYSICAL_INDEX_ID,
            2,
            b"v".to_vec(),
        )],
        after: None,
        limit: 10,
    };
    let page = store
        .lookup_range_intersection_page(&req)
        .expect("empty range page");
    assert!(page.hits.is_empty());
    assert!(page.done);
}

#[test]
fn lookup_range_intersection_page_uses_point_lookup_for_far_apart_hits() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    attach_shard_canister(&store, router, ShardId::new(0), shard);

    let range_property = 12u32;
    let eq_property = 13u32;
    let category_doc = index_key(Value::Text("doc".into()));

    // Two range hits far apart in vertex_id. The matching equality posting is only on the first
    // hit. The span-aware sieve must detect the large (shard_id, vertex_id) span and use point
    // lookups instead of a dense range scan, returning only the one matching hit.
    let near_vid = 0u32;
    let far_vid = 1_000_000u32;
    for vid in [near_vid, far_vid] {
        let price = index_key(Value::Int64(i64::from(vid)));
        store
            .test_posting_insert(shard, ShardId::new(0), range_property, price, vid)
            .expect("range insert");
    }
    store
        .test_posting_insert(
            shard,
            ShardId::new(0),
            eq_property,
            category_doc.clone(),
            near_vid,
        )
        .expect("doc insert near");

    let low = index_key(Value::Int64(-1));
    let high = index_key(Value::Int64(i64::from(far_vid) + 1));
    let req = LookupRangeIntersectionPageRequest {
        range_physical_index_id: TEST_PHYSICAL_INDEX_ID,
        range_property_id: range_property,
        low,
        high,
        equal_specs: vec![IndexEqualSpec::vertex(
            TEST_PHYSICAL_INDEX_ID,
            eq_property,
            category_doc,
        )],
        after: None,
        limit: 10,
    };
    let page = store
        .lookup_range_intersection_page(&req)
        .expect("lookup_range_intersection_page");
    assert_eq!(
        page.hits,
        vec![PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: near_vid,
        }],
        "only the matching far-apart hit should survive"
    );
}

fn posting_hit_for_test(shard_id: u32, vertex_id: u32) -> PostingHit {
    PostingHit {
        shard_id: ShardId::new(shard_id),
        vertex_id,
    }
}

#[test]
fn equal_sieve_dense_threshold_met_tight_page() {
    // Four hits on the same shard spanning three ids: span 3 <= 4 * 4.
    let hits = vec![
        posting_hit_for_test(0, 0),
        posting_hit_for_test(0, 1),
        posting_hit_for_test(0, 2),
        posting_hit_for_test(0, 5),
    ];
    assert!(equal_sieve_dense_threshold_met(&hits));
}

#[test]
fn equal_sieve_dense_threshold_met_exactly_at_threshold() {
    // Two hits spanning ids [0, 7]: span 8 == 4 * 2.
    let hits = vec![posting_hit_for_test(0, 0), posting_hit_for_test(0, 7)];
    assert!(equal_sieve_dense_threshold_met(&hits));
}

#[test]
fn equal_sieve_dense_threshold_met_far_apart_falls_back_to_point_lookup() {
    // Two hits 1M ids apart: span far exceeds 4 * 2.
    let hits = vec![
        posting_hit_for_test(0, 0),
        posting_hit_for_test(0, 1_000_000),
    ];
    assert!(!equal_sieve_dense_threshold_met(&hits));
}

#[test]
fn an_edge_posting_move_carries_the_posting_to_its_new_slot() {
    let store = IndexStore::new();
    let router = init_test_store(&store);
    let shard = Principal::from_slice(&[1]);
    store
        .admin_attach_shard_canister(router, GraphId::from_raw(1), 1, 0, ShardId::new(0), shard)
        .expect("attach shard 0");
    let at = |slot_index| EdgePostingKey {
        physical_index_id: TEST_PHYSICAL_INDEX_ID,
        property_id: 88,
        value: b"e".to_vec(),
        label_id: 3,
        shard_id: ShardId::new(0),
        owner_vertex_id: 10,
        target: 11,
        slot_index,
    };
    store
        .test_edge_posting_insert(shard, at(5))
        .expect("insert at slot 5");
    store
        .edge_posting_move(shard, at(5), 2)
        .expect("move to slot 2");
    let slots: Vec<u32> = store
        .test_lookup_edge_equal(88, b"e", Some(3))
        .expect("lookup_edge_equal")
        .into_iter()
        .map(|hit| hit.slot_index)
        .collect();
    assert_eq!(slots, [2], "the posting left slot 5 for slot 2");

    let stranger = Principal::from_slice(&[9]);
    assert!(
        store.edge_posting_move(stranger, at(2), 0).is_err(),
        "an unattached caller moves nothing"
    );
    let slots: Vec<u32> = store
        .test_lookup_edge_equal(88, b"e", Some(3))
        .expect("lookup_edge_equal")
        .into_iter()
        .map(|hit| hit.slot_index)
        .collect();
    assert_eq!(slots, [2], "a rejected move changes nothing");
}
