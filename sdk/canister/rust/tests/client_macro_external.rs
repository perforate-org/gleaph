//! Cross-crate usability of the `gql!` macro and `GleaphClient` through the `gleaph-cdk`
//! facade. Compiled as a separate crate, like a downstream application canister.

#![cfg_attr(
    test,
    expect(
        clippy::items_after_statements,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

use candid::Principal;
use gleaph_cdk::gql;
use gleaph_cdk::{CallError, GleaphClient, GqlQueryResult, GqlValue, ReadMode};

#[test]
fn gql_macro_is_usable_through_the_cdk_facade() {
    let principal = Principal::from_text("aaaaa-aa").unwrap();
    let query = gql!(
        "MATCH (n:Person {owner: $owner}) RETURN n.name",
        owner = principal
    );
    assert_eq!(query.params[0].0, "owner");
    assert!(matches!(query.params[0].1, GqlValue::Extension(_)));
}

#[test]
fn client_methods_are_awaitable_from_an_external_crate() {
    fn assert_future<T>(_: &impl Future<Output = Result<T, CallError>>) {}

    let client = GleaphClient::new(Principal::anonymous());
    let request = gleaph_cdk::MutationRequest {
        session: 1,
        seq: 0,
        ack_below: 0,
    };
    fn assert_send<T: Send>(_: &T) {}
    assert_send(&client.mutation_request());
    assert_send(&client.prepared_mutate("increment", vec![1, 2, 3], request));
    assert_send(&client.prepared_query("find-users", vec![1, 2, 3], None, ReadMode::Eventual));
    assert_future(&client.mutation_request());
    assert_future(&client.mutation_status(None, request));
    assert_future(&client.gql_query("RETURN 1"));
    assert_future(&client.gql_query(gql!("RETURN $x", x = 1i64)));
    assert_future(&client.gql_query_with_mode(gql!("RETURN $x", x = 1i64), ReadMode::Eventual));
    assert_future(&client.gql_mutate(gql!("CREATE (n:Person {id: $id})", id = 1i64), request));
    assert_future(&client.prepared_query("find-users", vec![1, 2, 3], None, ReadMode::Eventual));
    assert_future(&client.prepared_mutate("increment", vec![1, 2, 3], request));
    assert_future(&client.bulk_load(gleaph_cdk::BulkLoadCommand::Start {
        graph_name: None,
        request,
    }));
    let job = gleaph_cdk::BulkLoadJobId {
        session: request.session,
        seq: request.seq,
    };
    assert_future(&client.bulk_load_status(None, job, None, 16));
    assert_future(&client.prepare(vec![gleaph_cdk::PreparedRegistration {
        name: "find-users".into(),
        query: "MATCH (n) RETURN n".into(),
        metadata: None,
    }]));
    assert_future(&client.drop_prepared("find-users"));
    assert_future(&client.list_prepared(None));
}

#[test]
fn mutation_session_state_survives_a_round_trip_for_upgrades() {
    // A canister persists its session bookkeeping across an upgrade as Candid.
    let state = gleaph_cdk::MutationSessionState::resume(5, 12, [3, 9]);
    let bytes = candid::encode_one(&state).unwrap();
    let restored: gleaph_cdk::MutationSessionState = candid::decode_one(&bytes).unwrap();
    assert_eq!(restored, state);
    assert_eq!(restored.outstanding().collect::<Vec<_>>(), vec![3, 9]);

    // The heap state is per Router canister id and survives a resume.
    let client = GleaphClient::new(Principal::anonymous());
    client.resume_mutation_session(state.clone());
    assert_eq!(client.mutation_session(), state);
    client.release_mutation_request(gleaph_cdk::MutationRequest {
        session: 5,
        seq: 3,
        ack_below: 3,
    });
    assert_eq!(
        client.mutation_session().outstanding().collect::<Vec<_>>(),
        vec![9]
    );
    client.reset_mutation_session();
    assert_eq!(client.mutation_session().session(), None);
}

#[test]
fn gql_query_result_envelope_decodes_without_rows() {
    let response = GqlQueryResult {
        row_count: 0,
        rows_blob: None,
        phase: None,
        token: None,
        truncated: None,
        next_page: None,
        decimal_scales: None,
    };
    assert!(response.decode_rows().unwrap().is_none());
}
