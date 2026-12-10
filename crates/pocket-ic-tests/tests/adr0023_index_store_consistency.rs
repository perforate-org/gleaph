//! PocketIC red repros for ADR 0023 (federated index/store consistency across
//! the upgrade boundary).
//!
//! The shard-local index registry (`graph/src/index/registry.rs`) is a volatile
//! `thread_local` derived gate, and `#[post_upgrade]` does not rebuild it. As a
//! result a write that lands after a graph-shard upgrade emits no index posting
//! (the registry reports the property as not-indexed), while the router's index
//! catalog — which is stable — keeps planning index-served lookups. The index
//! and the primary store silently diverge: index-served queries miss the
//! post-upgrade write.
//!
//! This test goes through the real GQL mutation path (router → planner →
//! `ExecutePlanArgs` → shard), which is exactly the path ADR 0023 rewires to
//! carry a router-sourced catalog. It is RED today and becomes the GREEN target
//! once the registry is replaced by the ephemeral per-operation catalog.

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

use candid::{Decode, Encode};
use gleaph_gql_ic::GqlWireRows;
use gleaph_graph_kernel::federation::{ElementIdEncodingKey, GlobalVertexId, RouterError};
use gleaph_graph_kernel::index::{IndexedPropertyCatalog, PhysicalIndexId, PostingHit};
use gleaph_graph_kernel::path::GraphPathVertexId;
use gleaph_graph_kernel::plan_exec::{GqlQueryResult, ReadMode};
use gleaph_pocket_ic_tests::CanisterWasm;
use gleaph_pocket_ic_tests::{
    FederationEnv, GRAPH_NAME, SOURCE_SHARD, create_edge_property_index,
    create_vertex_property_index, drain_maintenance_via_timer, drop_vertex_property_index,
    e2e_delete_directed_edge_with_property, e2e_derived_index_outbox_len,
    e2e_insert_directed_edge_with_property, e2e_insert_vertex, e2e_repair_journal_len,
    e2e_reverse_resolved_edge_property, ensure_edge_label, ensure_property, gql_mutate_as_admin,
    gql_mutate_result_as_admin, gql_query_as_admin, gql_query_as_admin_with_read_mode,
    graph_index_pending_min_mutation_id, install_single_shard_federation, wasm_bytes,
};
use leaph_gql::{Value, value_to_index_key_bytes};

const INDEX_VERTEX_LABEL: &str = "Person";
const INDEX_AGE_NAME: &str = "adr0023_vertex_age";
const INDEX_EDGE_LABEL: &str = "KNOWS";
const INDEX_WEIGHT_NAME: &str = "adr0023_edge_weight";

/// Counts postings on graph-index whose value matches `value` across every
/// (physical index, property) namespace the router's live catalog allocates
/// for the test graph. `lookup_equal` is router-guarded and returns a bare
/// `Vec<PostingHit>`.
fn count_postings_for_value(env: &FederationEnv, value: &[u8]) -> usize {
    let catalog_bytes = env
        .pic
        .query_call(
            env.router,
            env.graph_source,
            "get_indexed_property_catalog",
            Encode!(&GRAPH_NAME).expect("encode graph name"),
        )
        .expect("get_indexed_property_catalog query");
    let catalog: IndexedPropertyCatalog =
        Decode!(&catalog_bytes, Result<IndexedPropertyCatalog, RouterError>)
            .expect("decode catalog result")
            .expect("catalog query ok");
    let mut total = 0usize;
    let namespaces = catalog
        .vertex_indexes
        .iter()
        .map(|m| (m.physical_index_id, m.property_id))
        .chain(
            catalog
                .edge_indexes
                .iter()
                .map(|m| (m.physical_index_id, m.property_id)),
        )
        .collect::<Vec<_>>();
    // A dropped (or never-created) index legitimately leaves zero namespaces; the
    // caller asserts on the summed posting count, so an empty catalog sums to 0.
    for (physical_index_id, property_id) in namespaces {
        let bytes = env
            .pic
            .query_call(
                env.index,
                env.router,
                "lookup_equal",
                Encode!(&physical_index_id, &property_id, &value.to_vec())
                    .expect("encode lookup_equal"),
            )
            .expect("lookup_equal query");
        let hits = Decode!(&bytes, Vec<PostingHit>).expect("decode PostingHit>");
        total += hits.len();
    }
    total
}

#[test]
fn post_upgrade_indexed_write_stays_consistent_with_store() {
    let env = install_single_shard_federation();
    create_vertex_property_index(
        &env,
        INDEX_AGE_NAME,
        INDEX_VERTEX_LABEL,
        "age",
        "adr0023_create_index",
    );

    // Pre-upgrade indexed write: the posting is created and the index-served
    // equality lookup finds exactly the one matching vertex.
    let _ = gql_mutate_as_admin(
        &env,
        "INSERT (:Person {age: 5})",
        "adr0023_pre_upgrade_insert",
    );
    let before = gql_query_as_admin(&env, "MATCH (n {age: 5}) RETURN n");
    assert_eq!(
        before.row_count, 1,
        "pre-upgrade indexed query must find the single matching vertex"
    );

    // Upgrade only the graph shard: its volatile registry is dropped and
    // post_upgrade does not rebuild it (ADR 0023). The router keeps the index
    // in its (stable) catalog, so it still plans index-served lookups.
    let empty = Encode!(&()).expect("encode empty upgrade arg");
    env.pic
        .upgrade_canister(
            env.graph_source,
            wasm_bytes(CanisterWasm::Graph),
            empty,
            None,
        )
        .expect("upgrade graph shard canister");

    // Post-upgrade indexed write of a second vertex with the SAME indexed value.
    let _ = gql_mutate_as_admin(
        &env,
        "INSERT (:Person {age: 5})",
        "adr0023_post_upgrade_insert",
    );

    // The index-served query must now observe BOTH vertices. Today it returns
    // only 1: the post-upgrade write emitted no posting (registry empty), so the
    // index diverged from the store. This is the red repro for P1.
    let after = gql_query_as_admin(&env, "MATCH (n {age: 5}) RETURN n");
    assert_eq!(
        after.row_count, 2,
        "post-upgrade indexed write must be visible through the index \
         (P1: shard registry volatility loses the posting)"
    );
}

/// ADR 0023 (edge variant): an indexed **edge** write that lands after a
/// graph-shard upgrade must still emit its posting via the router-sourced
/// ephemeral catalog, so the edge index stays consistent with the store across
/// the upgrade boundary.
#[test]
fn post_upgrade_indexed_edge_write_stays_consistent_with_store() {
    let env = install_single_shard_federation();
    create_edge_property_index(
        &env,
        INDEX_WEIGHT_NAME,
        INDEX_EDGE_LABEL,
        "weight",
        "adr0023_create_edge_index",
    );

    const EDGE_QUERY: &str = "MATCH (a)-[e:KNOWS {weight: 7}]->(b) RETURN e";

    let _ = gql_mutate_as_admin(
        &env,
        "INSERT (:Person)-[:KNOWS {weight: 7}]->(:Project)",
        "adr0023_pre_upgrade_edge_insert",
    );
    let before = gql_query_as_admin(&env, EDGE_QUERY);
    assert_eq!(
        before.row_count, 1,
        "pre-upgrade indexed edge query must find the single matching edge"
    );

    let empty = Encode!(&()).expect("encode empty upgrade arg");
    env.pic
        .upgrade_canister(
            env.graph_source,
            wasm_bytes(CanisterWasm::Graph),
            empty,
            None,
        )
        .expect("upgrade graph shard canister");

    let _ = gql_mutate_as_admin(
        &env,
        "INSERT (:Person)-[:KNOWS {weight: 7}]->(:Project)",
        "adr0023_post_upgrade_edge_insert",
    );

    let after = gql_query_as_admin(&env, EDGE_QUERY);
    assert_eq!(
        after.row_count, 2,
        "post-upgrade indexed edge write must be visible through the index \
         (INV across the upgrade boundary for edges)"
    );
}

/// ADR 0023: `DROP INDEX` must purge the dropped property's postings from
/// graph-index. Previously the router only cleared its catalog, orphaning the
/// postings on the index canister.
#[test]
fn drop_index_purges_postings_from_graph_index() {
    let env = install_single_shard_federation();
    create_vertex_property_index(
        &env,
        INDEX_AGE_NAME,
        INDEX_VERTEX_LABEL,
        "age",
        "p7_create_index",
    );
    let _ = gql_mutate_as_admin(&env, "INSERT (:Person {age: 5})", "p7_insert");

    let age_value = value_to_index_key_bytes(&Value::Int64(5))
        .expect("encode age value")
        .expect("age value is indexable");

    assert_eq!(
        count_postings_for_value(&env, &age_value),
        1,
        "the indexed write must create exactly one posting on graph-index"
    );

    drop_vertex_property_index(&env, INDEX_AGE_NAME, false, "p7_drop_index");

    assert_eq!(
        count_postings_for_value(&env, &age_value),
        0,
        "DROP INDEX must purge the dropped property's postings from graph-index \
         (P7: dropped indexes used to orphan their postings)"
    );
}

/// Per-namespace posting hits on graph-index for one exact `(physical index, property)`
/// scope. Unlike [`count_postings_for_value`] this does not sum across namespaces, so it
/// can attribute postings to the specific physical namespace being audited.
fn namespace_hits(
    env: &FederationEnv,
    physical_index_id: PhysicalIndexId,
    property_id: u32,
    value: &[u8],
) -> usize {
    let bytes = env
        .pic
        .query_call(
            env.index,
            env.router,
            "lookup_equal",
            Encode!(&physical_index_id, &property_id, &value.to_vec())
                .expect("encode lookup_equal"),
        )
        .expect("lookup_equal query");
    Decode!(&bytes, Vec<PostingHit>)
        .expect("decode PostingHit>")
        .len()
}

/// Active vertex namespaces the router's live catalog allocates for one property.
fn active_vertex_namespaces(env: &FederationEnv, property_id: u32) -> Vec<PhysicalIndexId> {
    let catalog_bytes = env
        .pic
        .query_call(
            env.router,
            env.graph_source,
            "get_indexed_property_catalog",
            Encode!(&GRAPH_NAME).expect("encode graph name"),
        )
        .expect("get_indexed_property_catalog query");
    let catalog: IndexedPropertyCatalog =
        Decode!(&catalog_bytes, Result<IndexedPropertyCatalog, RouterError>)
            .expect("decode catalog result")
            .expect("catalog query ok");
    catalog
        .vertex_indexes
        .iter()
        .filter(|membership| membership.property_id == property_id)
        .map(|membership| membership.physical_index_id)
        .collect()
}

/// GAP-2026-08-20-005 regression: two vertex indexes sharing one property own distinct
/// physical namespaces. Dropping ONE of them must retire exactly that namespace's
/// postings even though the property itself stays registered by its sibling — the old
/// remaining-reference gate skipped the purge entirely and leaked every coexisting
/// namespace until (and even after) the last reference disappeared.
#[test]
fn dropping_one_of_two_indexes_on_shared_property_does_not_leak_its_namespace() {
    let env = install_single_shard_federation();
    let age = ensure_property(&env, "age");
    create_vertex_property_index(
        &env,
        INDEX_AGE_NAME,
        INDEX_VERTEX_LABEL,
        "age",
        "shared_create_person_age",
    );
    const EMPLOYEE_LABEL: &str = "Employee";
    create_vertex_property_index(
        &env,
        "adr0023_shared_employee_age",
        EMPLOYEE_LABEL,
        "age",
        "shared_create_employee_age",
    );
    let _ = gql_mutate_as_admin(&env, "INSERT (:Person {age: 5})", "shared_insert_person");
    let _ = gql_mutate_as_admin(
        &env,
        "INSERT (:Employee {age: 5})",
        "shared_insert_employee",
    );

    let age_value = value_to_index_key_bytes(&Value::Int64(5))
        .expect("encode age value")
        .expect("age value is indexable");

    let both = active_vertex_namespaces(&env, age.raw());
    assert_eq!(
        both.len(),
        2,
        "the two shared-property indexes must own distinct physical namespaces"
    );
    assert_eq!(
        count_postings_for_value(&env, &age_value),
        2,
        "each namespace holds exactly one posting for the written value"
    );

    drop_vertex_property_index(
        &env,
        "adr0023_shared_employee_age",
        false,
        "shared_drop_employee_age",
    );

    let survivor = active_vertex_namespaces(&env, age.raw());
    assert_eq!(
        survivor.len(),
        1,
        "the sibling index must remain registered"
    );
    let retired_namespace = both
        .iter()
        .find(|ns| survivor.first() != Some(ns))
        .copied()
        .expect("the dropped index's namespace differs from the sibling's");
    assert_eq!(
        namespace_hits(&env, retired_namespace, age.raw(), &age_value),
        0,
        "dropping one of two shared-property indexes must retire that namespace's \
         postings instead of leaking them behind the still-registered property"
    );
    assert_eq!(
        namespace_hits(&env, survivor[0], age.raw(), &age_value),
        1,
        "the sibling index's postings must survive the retirement untouched"
    );
}

/// The single edge target bound to `b` by an index-served equality query that is
/// expected to return exactly one row. Resolving the row reads the edge at the
/// slot the index posting points to, so a stale (un-re-keyed) posting surfaces as
/// either a missing row or the wrong target here.
fn unique_edge_target(
    env: &FederationEnv,
    query: &str,
    key: &ElementIdEncodingKey,
) -> GlobalVertexId {
    let result: GqlQueryResult = gql_query_as_admin(env, query);
    assert_eq!(
        result.row_count, 1,
        "expected exactly one row for `{query}`"
    );
    let wire = GqlWireRows::decode_blob(
        result
            .rows_blob
            .as_ref()
            .expect("rows_blob for ELEMENT_ID query"),
    )
    .expect("decode rows_blob");
    let row = wire
        .rows
        .into_iter()
        .next()
        .expect("one row")
        .try_into_value_row()
        .expect("wire row to value row");
    let Value::Bytes(id_bytes) = row.get("bid").expect("bid column") else {
        panic!("expected bid bytes, got {:?}", row.get("bid"));
    };
    GraphPathVertexId::try_from_slice(id_bytes.as_ref())
        .expect("decode vertex id")
        .decode_global(key)
}

/// ADR 0023: rank shifts across the upgrade boundary. An edge is (owner, label,
/// target, rank), its rank its place among the parallel edges to the same target.
/// Removing one moves the later ones down a rank in the same message, which
/// re-keys three sidecars off the same `EdgeSlotMove`: the edge index postings
/// (forward index-served lookups), the edge-alias canonical target, and the
/// property sidecar (`EDGE_PROPERTIES`). The alias + property sidecars are
/// exercised by reading the rank-0 edge's weight through the reverse in-edge ->
/// alias -> canonical path. A graph-shard upgrade between two removals must keep
/// every re-keyed sidecar consistent.
#[test]
fn rank_shifts_rekey_edge_postings_consistently_across_upgrade() {
    let env = install_single_shard_federation();
    create_edge_property_index(
        &env,
        INDEX_WEIGHT_NAME,
        INDEX_EDGE_LABEL,
        "weight",
        "adr0023_rank_create_edge_index",
    );
    let weight = ensure_property(&env, "weight");
    let knows = ensure_edge_label(&env, INDEX_EDGE_LABEL);

    // One source with three parallel KNOWS edges to one target (ranks 0, 1, 2)
    // carrying distinct indexed weights.
    let source = e2e_insert_vertex(&env, env.graph_source);
    let target = e2e_insert_vertex(&env, env.graph_source);
    for value in [10, 20, 30] {
        e2e_insert_directed_edge_with_property(
            &env,
            env.graph_source,
            source.local_vertex_id,
            target.local_vertex_id,
            knows.raw(),
            weight.raw(),
            value,
        );
    }

    let key = ElementIdEncodingKey(
        gleaph_pocket_ic_tests::federation_graph_element_id_encoding_key_bytes(&env),
    );
    let resolves = |value: i64| {
        unique_edge_target(
            &env,
            &format!("MATCH (a)-[e:KNOWS {{weight: {value}}}]->(b) RETURN ELEMENT_ID(b) AS bid"),
            &key,
        )
    };
    let gone = |value: i64| {
        gql_query_as_admin(
            &env,
            &format!("MATCH (a)-[e:KNOWS {{weight: {value}}}]->(b) RETURN b"),
        )
        .row_count
            == 0
    };
    let first_weight = || {
        e2e_reverse_resolved_edge_property(
            &env,
            env.graph_source,
            source.local_vertex_id,
            target.local_vertex_id,
            weight.raw(),
        )
    };
    let remove_first = || {
        e2e_delete_directed_edge_with_property(
            &env,
            env.graph_source,
            source.local_vertex_id,
            target.local_vertex_id,
        );
    };

    // Removing rank 0 (weight 10) moves 20 and 30 to ranks 0 and 1.
    remove_first();
    assert!(
        gone(10),
        "the removed edge is gone from the store and the index"
    );
    assert_eq!(resolves(20), target.global_vertex_id, "20 at its new rank");
    assert_eq!(resolves(30), target.global_vertex_id, "30 at its new rank");
    assert_eq!(
        first_weight(),
        Some(20),
        "the reverse alias path reads the edge now at rank 0"
    );

    let empty = Encode!(&()).expect("encode empty upgrade arg");
    env.pic
        .upgrade_canister(
            env.graph_source,
            wasm_bytes(CanisterWasm::Graph),
            empty,
            None,
        )
        .expect("upgrade graph shard canister");
    drain_maintenance_via_timer(&env, env.graph_source);

    assert_eq!(
        resolves(20),
        target.global_vertex_id,
        "20 after the upgrade"
    );
    assert_eq!(
        resolves(30),
        target.global_vertex_id,
        "30 after the upgrade"
    );
    assert_eq!(
        gql_query_as_admin(&env, "MATCH (a)-[e:KNOWS]->(b) RETURN e").row_count,
        2,
        "exactly the two surviving edges remain"
    );

    // Removing rank 0 again (weight 20) after the upgrade moves 30 to rank 0.
    remove_first();
    assert!(
        gone(10) && gone(20),
        "no removed edge reappears through a stale posting"
    );
    assert_eq!(resolves(30), target.global_vertex_id, "30 at rank 0");
    assert_eq!(
        first_weight(),
        Some(30),
        "the reverse alias path reads the edge moved to rank 0"
    );
}

/// First-delivery outbox work must survive a Graph upgrade and keep an `AtLeast` read fail-closed
/// until the graph-index target is restarted and the durable outbox drains.
#[test]
fn first_delivery_outbox_survives_graph_upgrade_and_atleast_fails_closed_until_drain() {
    let env = install_single_shard_federation();
    create_vertex_property_index(
        &env,
        INDEX_AGE_NAME,
        INDEX_VERTEX_LABEL,
        "age",
        "adr0023_repair_upgrade_create_index",
    );

    env.pic
        .stop_canister(env.index, None)
        .expect("stop graph-index to force a deferred posting flush");
    let outcome = gql_mutate_result_as_admin(
        &env,
        "INSERT (:Person {age: 99})",
        "adr0023_repair_upgrade_insert",
    );
    assert_eq!(
        outcome.row_count, 0,
        "the canonical insert commits while its index flush is deferred"
    );
    let token = outcome
        .token
        .expect("deferred indexed mutation must issue a token");
    assert_ne!(token.mutation_id, 0, "token carries a real mutation id");
    assert!(
        e2e_derived_index_outbox_len(&env, env.graph_source) > 0,
        "stopped graph-index preserves first-delivery work in the Graph outbox"
    );
    assert_eq!(
        e2e_repair_journal_len(&env, env.graph_source),
        0,
        "first-delivery deferral must not copy work into the repair journal"
    );
    assert_eq!(
        graph_index_pending_min_mutation_id(&env, env.graph_source),
        Some(token.mutation_id)
    );
    let lag = gql_query_as_admin_with_read_mode(
        &env,
        "MATCH (n:Person {age: 99}) RETURN n",
        ReadMode::AtLeast(token.clone()),
    )
    .expect_err("AtLeast must fail while the first-delivery outbox is durable");
    assert_eq!(
        lag,
        RouterError::ProjectionLag {
            shard_id: SOURCE_SHARD.raw(),
            watermark: "graph_index".into(),
            required: token.mutation_id.raw(),
            current: token.mutation_id.raw(),
        }
    );

    let empty = Encode!(&()).expect("encode empty upgrade arg");
    env.pic
        .upgrade_canister(
            env.graph_source,
            wasm_bytes(CanisterWasm::Graph),
            empty,
            None,
        )
        .expect("upgrade graph shard with durable outbox");

    assert!(
        e2e_derived_index_outbox_len(&env, env.graph_source) > 0,
        "Graph upgrade preserves first-delivery work while graph-index remains stopped"
    );
    assert_eq!(
        e2e_repair_journal_len(&env, env.graph_source),
        0,
        "Graph upgrade must not move first-delivery work into the repair journal"
    );
    assert_eq!(
        graph_index_pending_min_mutation_id(&env, env.graph_source),
        Some(token.mutation_id)
    );
    let lag_after_upgrade = gql_query_as_admin_with_read_mode(
        &env,
        "MATCH (n:Person {age: 99}) RETURN n",
        ReadMode::AtLeast(token.clone()),
    )
    .expect_err("AtLeast must remain fail-closed after Graph upgrade");
    assert_eq!(
        lag_after_upgrade,
        RouterError::ProjectionLag {
            shard_id: SOURCE_SHARD.raw(),
            watermark: "graph_index".into(),
            required: token.mutation_id.raw(),
            current: token.mutation_id.raw(),
        }
    );

    env.pic
        .start_canister(env.index, None)
        .expect("restart graph-index for durable outbox replay");
    drain_maintenance_via_timer(&env, env.graph_source);

    assert_eq!(e2e_derived_index_outbox_len(&env, env.graph_source), 0);
    assert_eq!(e2e_repair_journal_len(&env, env.graph_source), 0);
    assert_eq!(
        graph_index_pending_min_mutation_id(&env, env.graph_source),
        None
    );

    let result = gql_query_as_admin_with_read_mode(
        &env,
        "MATCH (n:Person {age: 99}) RETURN n",
        ReadMode::AtLeast(token),
    )
    .expect("same AtLeast token succeeds after durable outbox drain");
    assert_eq!(
        result.row_count, 1,
        "durable outbox drain after Graph upgrade must restore the index posting"
    );
}
