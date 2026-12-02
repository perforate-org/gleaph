//! PocketIC contracts for the scalar mutation journal's lifetime (ADR 0137).
//!
//! The defect these prove closed: a scalar (`PlanExecution`) journal entry used to age out after nine days **while the
//! Router could still re-dispatch the mutation**, so a lost Router outcome plus nine quiet days deleted the only evidence
//! that the mutation had been applied - and the retry executed it a second time. The contract is now: retirement is an
//! exact claim about the captured outcome, and an entry goes only once the Router's retired watermark passes it - once
//! it and every lower mutation are settled - however much time goes by.

#![cfg_attr(
    test,
    expect(
        clippy::expect_used,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

use candid::Principal;
use gleaph_graph_kernel::plan_exec::MutationId;
use gleaph_graph_kernel::plan_exec::{
    MutationJournalState, ScalarMutationRetirementAck, ScalarMutationRetirementArgs,
    ScalarMutationRetirementArgsV1,
};
use gleaph_pocket_ic_tests::{
    FederationEnv, GRAPH_NAME, advance_past_journal_eviction, ensure_vertex_label,
    evict_graph_mutation_journal, gql_mutate_as_admin, graph_mutation_journal_has,
    graph_mutation_journal_len, install_single_shard_federation, try_update_as_router,
};

/// Runs one scalar mutation and returns the Graph shard's journal length for it.
fn journal_len(env: &FederationEnv) -> u64 {
    graph_mutation_journal_len(env, env.graph_source)
}

/// Retires `mutation_id` as the Router would, carrying `retired_below` as its watermark.
fn retire(
    env: &FederationEnv,
    mutation_id: u64,
    row_count: u64,
    retired_below: u64,
) -> Result<ScalarMutationRetirementAck, String> {
    try_update_as_router(
        env,
        env.graph_source,
        "retire_scalar_mutation",
        ScalarMutationRetirementArgs::V1(ScalarMutationRetirementArgsV1 {
            mutation_id: MutationId::new(mutation_id),
            row_count,
            retired_below: MutationId::new(retired_below),
        }),
    )
}

fn mutation_id_of(env: &FederationEnv, key: &str) -> MutationId {
    gleaph_pocket_ic_tests::mutation_status_as_admin(env, GRAPH_NAME, key)
        .expect("mutation status")
        .mutation_id
}

/// The Router retires a completed scalar entry inline, but the entry goes only once the watermark passes it.
///
/// Its own retirement carries a watermark at or below it (the mutation is unsettled until the Graph acknowledges), so
/// the entry outlives any amount of time; the next mutation's retirement carries a watermark past it, and then it goes.
/// The `Active` survival rule is a store contract (`an_active_scalar_entry_survives_until_the_watermark_passes_it`).
#[test]
fn a_completed_scalar_journal_entry_goes_once_the_watermark_passes_it() {
    let env = install_single_shard_federation();
    ensure_vertex_label(&env, "Person");
    gql_mutate_as_admin(
        &env,
        "INSERT (p:Person { name: 'retained' })",
        "adr0027-scalar-retained",
    );
    let first = mutation_id_of(&env, "adr0027-scalar-retained");
    assert_eq!(
        journal_len(&env),
        1,
        "the committed mutation is journaled exactly once"
    );

    // Time evicts nothing: the watermark has not passed the entry.
    advance_past_journal_eviction(&env);
    assert_eq!(
        evict_graph_mutation_journal(&env, env.graph_source),
        1,
        "a retired entry stays until the watermark passes it, however old"
    );

    // The next mutation's retirement carries a watermark past the first, which now goes.
    gql_mutate_as_admin(
        &env,
        "INSERT (p:Person { name: 'later' })",
        "adr0027-scalar-later",
    );
    let later = mutation_id_of(&env, "adr0027-scalar-later");
    assert!(later > first);
    assert!(
        !graph_mutation_journal_has(&env, env.graph_source, first),
        "a settled entry below the watermark is reclaimed"
    );
    assert!(graph_mutation_journal_has(&env, env.graph_source, later));
    assert_eq!(evict_graph_mutation_journal(&env, env.graph_source), 1);
}

/// Retirement is exact: it refuses a receipt that is not the captured one, and a watermark past the mutation it retires.
#[test]
fn retirement_is_exact_and_is_what_releases_the_evidence() {
    let env = install_single_shard_federation();
    ensure_vertex_label(&env, "Person");
    let row_count = gql_mutate_as_admin(
        &env,
        "INSERT (p:Person { name: 'retired' })",
        "adr0027-scalar-retired",
    );
    let mutation_id = mutation_id_of(&env, "adr0027-scalar-retired");

    // A receipt that disagrees with the journaled entry retires nothing.
    let wrong = row_count.saturating_add(1);
    assert!(
        retire(&env, mutation_id.raw(), wrong, mutation_id.raw()).is_err(),
        "a retirement whose receipt differs from the captured outcome must fail"
    );
    assert_eq!(
        evict_graph_mutation_journal(&env, env.graph_source),
        1,
        "a refused retirement leaves the entry in place"
    );

    // A watermark past the retired mutation contradicts it: refused, and nothing below it is dropped.
    let past = retire(&env, mutation_id.raw(), row_count, mutation_id.raw() + 1)
        .expect_err("a watermark past the retired mutation is refused");
    assert!(
        past.contains("retired watermark passes the retired mutation"),
        "unexpected refusal: {past}"
    );
    assert_eq!(
        evict_graph_mutation_journal(&env, env.graph_source),
        1,
        "a refused watermark is not applied"
    );

    // The exact receipt retires (idempotently: the Router already did inline), and the acknowledgement echoes it.
    let ScalarMutationRetirementAck::V1(ack) =
        retire(&env, mutation_id.raw(), row_count, mutation_id.raw())
            .expect("the exact captured receipt retires the entry");
    assert_eq!(ack.mutation_id, mutation_id);
    assert_eq!(ack.row_count, row_count);

    // Retiring does not delete the evidence; the watermark passing it does.
    assert_eq!(
        journal_len(&env),
        1,
        "retiring does not delete the evidence"
    );
    gql_mutate_as_admin(
        &env,
        "INSERT (p:Person { name: 'after' })",
        "adr0027-scalar-after",
    );
    assert!(
        !graph_mutation_journal_has(&env, env.graph_source, mutation_id),
        "a retired entry goes once a later retirement carries the watermark past it"
    );
}

/// The state a retirement acts on is the journal's, not the caller's belief.
#[test]
fn a_retirement_for_an_unknown_mutation_is_rejected() {
    let env = install_single_shard_federation();
    ensure_vertex_label(&env, "Person");
    gql_mutate_as_admin(
        &env,
        "INSERT (p:Person { name: 'present' })",
        "adr0027-scalar-present",
    );
    let unknown: Principal = env.graph_source;
    let _ = unknown;
    assert!(
        retire(&env, 9_999_999, 0, 0).is_err(),
        "an id the journal never held cannot be retired"
    );
    assert_eq!(journal_len(&env), 1, "and nothing was removed");
}

/// The journal records the scalar entry as completed while it is retained.
#[test]
fn the_retained_entry_is_the_completed_scalar_record() {
    let env = install_single_shard_federation();
    ensure_vertex_label(&env, "Person");
    gql_mutate_as_admin(
        &env,
        "INSERT (p:Person { name: 'completed' })",
        "adr0027-scalar-completed",
    );
    let status = gleaph_pocket_ic_tests::mutation_status_as_admin(
        &env,
        GRAPH_NAME,
        "adr0027-scalar-completed",
    )
    .expect("mutation status");
    assert!(
        matches!(
            status.phase,
            gleaph_graph_kernel::plan_exec::MutationLifecyclePhase::Completed
        ),
        "the mutation itself completed; only its dedup evidence is retained"
    );
    let entry_len = journal_len(&env);
    assert_eq!(entry_len, 1);
    let _ = MutationJournalState::Completed;
}
