//! Example application canister: `gleaph-codegen` output + `gleaph-cdk`.
//!
//! End-to-end flow:
//!   1. `manifest.json` declares prepared operations.
//!   2. Codegen generates the typed operations into `generated.rs`:
//!      `cargo run -p gleaph-codegen -- --manifest manifest.json --target rust-canister \
//!         --format rust=rustfmt --output src/generated.rs`
//!   3. This crate creates a [`GleaphClient<Prepared>`] with
//!      [`GleaphClient::with_prepared`] and exposes canister entrypoints that delegate to the
//!      Gleaph Router.
//!
//! The three entrypoints demonstrate the API surface:
//! - [`find_users`]: prepared read through the generated [`PreparedExt`] trait.
//! - [`user_names_by_prefix`]: dynamic GQL built with the [`gql!`] macro.
//! - [`create_user_and_read`]: idempotent mutation plus read-your-writes via the returned
//!   [`MutationToken`](gleaph_cdk::MutationToken).
//!
//! Generated `*Row` structs derive [`CandidType`] and serde, so a canister can return them
//! directly over its candid interface without hand-written mapping types.

#![expect(
    clippy::allow_attributes_without_reason,
    clippy::doc_markdown,
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::missing_errors_doc,
    clippy::needless_continue,
    missing_docs,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]

use candid::Principal;
use gleaph_cdk::{CallError, GleaphClient, GqlQueryResult, MutationToken, ReadMode, gql};
use ic_cdk_macros::{query, update};

pub mod generated;
use generated::{FindUsersParams, FindUsersRow, Prepared, PreparedExt, PreparedResponse};

/// Principal of the deployed Gleaph Router. In production, set this from canister init args or
/// environment configuration.
fn router_id() -> Principal {
    Principal::from_text("rrkah-fqaaa-aaaaa-aaaaq-cai").expect("valid router principal")
}

/// Prepared read: find users whose name starts with `term`.
#[query(composite = true)]
async fn find_users(term: String) -> Result<PreparedResponse<FindUsersRow>, CallError> {
    let client = GleaphClient::with_prepared::<Prepared>(router_id());
    client.find_users(FindUsersParams { term }).await
}

/// Dynamic GQL: name-prefix search built with the [`gql!`] macro.
#[query(composite = true)]
async fn user_names_by_prefix(prefix: String) -> Result<Vec<String>, CallError> {
    let client = GleaphClient::new(router_id());
    let result = client
        .gql_query(gql!(
            "MATCH (n:Person) WHERE n.name STARTS WITH $prefix RETURN n.name AS user_name",
            prefix = prefix,
        ))
        .await?;
    let rows = result
        .decode_serde_rows::<FindUsersRow>()?
        .unwrap_or_default();
    Ok(rows.into_iter().map(|row| row.user_name).collect())
}

/// How often [`create_user_and_read`] resends a mutation whose outcome was lost.
const MUTATION_ATTEMPTS: usize = 3;

/// Idempotent mutation plus read-your-writes: create a person, then read it back through the
/// returned token with `ReadMode::AtLeast`.
///
/// The mutation runs as one request of this canister's Router mutation session. When a call's
/// outcome is lost (a reject or an undecodable reply), it is resent under the same request, so the
/// Router replays the first outcome instead of creating the person twice.
#[update]
async fn create_user_and_read(
    user_id: u64,
    user_name: String,
) -> Result<GqlQueryResult, CallError> {
    let client = GleaphClient::new(router_id());
    let request = client.mutation_request().await?;
    let mut attempt = 0;
    let write = loop {
        attempt += 1;
        let outcome = client
            .gql_mutate(
                gql!(
                    "CREATE (n:Person {user_id: $user_id, name: $user_name}) RETURN n.user_id AS user_id",
                    user_id = user_id,
                    user_name = user_name.clone(),
                ),
                request,
            )
            .await;
        match outcome {
            Err(CallError::Reject { .. } | CallError::Decode { .. })
                if attempt < MUTATION_ATTEMPTS =>
            {
                continue;
            }
            Err(error @ (CallError::Reject { .. } | CallError::Decode { .. })) => {
                // Give up retrying; the request no longer holds the acknowledgement mark back.
                client.release_mutation_request(request);
                return Err(error);
            }
            other => break other?,
        }
    };
    let token: MutationToken = write.token.ok_or_else(|| CallError::Decode {
        message: "mutation did not return a read-your-writes token".into(),
    })?;
    client
        .gql_query_with_mode(
            gql!(
                "MATCH (n:Person {user_id: $user_id}) RETURN n.name AS user_name",
                user_id = user_id,
            ),
            ReadMode::AtLeast(token),
        )
        .await
}
