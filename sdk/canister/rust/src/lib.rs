//! Gleaph canister SDK.
//!
//! Small, opinionated helpers for application canisters that delegate GQL execution to the
//! Gleaph Router via bounded-wait inter-canister calls. The query-building layer ([`gql!`],
//! [`IntoGqlParam`], [`GqlQuery`]) is general-purpose and lives in `gleaph-gql-params`; this
//! crate adds the Router-bound client ([`GleaphClient`]), the wire types it needs, and the
//! typed-binding helpers used by `gleaph-codegen` output.
//!
//! # Idempotent mutations
//!
//! Router mutations (`gql_mutate`, `prepared_mutate`, bulk-load `Start`) run as requests of a
//! Router mutation session (RIFL-style exactly-once calls). The Router keys sessions by caller,
//! so every end user of an application canister shares the canister's session; this crate keeps
//! one per Router canister id in the canister heap, with a sequence allocator and the set of
//! requests still awaiting their outcome. Calls may run concurrently: each takes its own `seq`
//! from [`GleaphClient::mutation_request`], and every request reports `ack_below`, the lowest
//! `seq` whose outcome has not arrived.
//!
//! The heap state does not survive an upgrade. Either persist it — save
//! [`GleaphClient::mutation_session`] in `pre_upgrade` and restore it with
//! [`GleaphClient::resume_mutation_session`] in `post_upgrade` — or do nothing and let the first
//! mutation after the upgrade open a fresh session. Requests of the old session that were still
//! unfinished can be retried under their old `(session, seq)`: unfinished work replays past the
//! session's lease. A session lives 24 hours past its last request.

#![expect(
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::match_same_arms,
    clippy::missing_panics_doc,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![cfg_attr(
    test,
    expect(
        clippy::wildcard_enum_match_arm,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

use candid::{CandidType, Deserialize, Principal};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::marker::PhantomData;

pub use gleaph_router_wire::rows;
pub mod session;
pub mod types;

pub use session::MutationSessionState;

/// Query-building helpers re-exported from `gleaph-gql-params`.
pub use gleaph_gql_params::{
    GqlParams, GqlQuery, IntoGqlParam, encode_gql_params, gql, gql_param_value,
};

/// Serde facade used by generated canister bindings.
pub use serde;

/// JSON facade used by generated canister bindings for open record values.
pub use serde_json;

/// Candid facade used by generated canister bindings for entrypoint arguments and results.
pub use candid;

#[cfg(feature = "decimal")]
pub use types::GqlDecimal;
#[cfg(feature = "f16")]
pub use types::GqlFloat16;
#[cfg(feature = "i256")]
pub use types::GqlInt256;
#[cfg(feature = "u256")]
pub use types::GqlUint256;
pub use types::{
    AtomicInsertPropertyV1, AtomicInsertReceiptV1, AtomicInsertVertexV1, BulkLoadChunkReceiptV1,
    BulkLoadChunkV1, BulkLoadCommand, BulkLoadEdgeV1, BulkLoadEndpointV1, BulkLoadJobId,
    BulkLoadPropertyEndpointV1, BulkLoadPublicStateV1, BulkLoadResponse, BulkLoadStatusPage,
    BulkLoadUpdateV1, EdgePathElementId, FromGqlRow, GqlQueryResult, GqlRecord, GqlRow, GqlValue,
    GqlWireDecodeError, GqlWireRow, GqlWireRows, GqlWireValue, GqlZonedTime,
    MutationLifecyclePhase, MutationRequest, MutationToken, MutationTokenShard, PathElement,
    PrincipalValue, ReadMode, RouterError, VectorActivationBlockReason, VertexPathElementId,
    gql_principal_from_value, gql_record_to_json_map, gql_value_to_json, gql_wire_value_to_json,
    take_gql_row_field,
};
#[cfg(feature = "f256")]
pub use types::{Float256, GqlFloat256};
#[cfg(any(feature = "temporal-jiff", feature = "temporal-chrono"))]
pub use types::{
    GqlDate, GqlDateTime, GqlDuration, GqlLocalDateTime, GqlLocalTime, GqlTime, GqlZonedDateTime,
};

/// Binary128 row binding carrying the canonical little-endian wire form.
#[cfg(feature = "nightly-f128")]
pub use types::Float128;

/// Prepared-operation wire types shared with the Router.
pub use gleaph_prepared_api::{
    PreparedManifest, PreparedOperation, PreparedRegistration, PreparedSortSpec,
};

thread_local! {
    /// This canister's mutation session with each Router it calls, by Router canister id.
    static MUTATION_SESSIONS: RefCell<BTreeMap<Principal, MutationSessionState>> =
        const { RefCell::new(BTreeMap::new()) };
}

fn with_session<R>(router: Principal, f: impl FnOnce(&mut MutationSessionState) -> R) -> R {
    MUTATION_SESSIONS.with_borrow_mut(|sessions| f(sessions.entry(router).or_default()))
}

/// Pull-based status of one mutation request (`mutation_status`).
///
/// The Router's record also names the mutation id and the outstanding shard; Candid record
/// subtyping lets the SDK decode just these fields.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct MutationStatus {
    /// Federated lifecycle phase of the mutation.
    pub phase: MutationLifecyclePhase,
    /// Most recent recovery diagnostic, if any.
    pub last_error: Option<String>,
    /// `none` when terminal or converging on its own, else the step the caller should take.
    pub next_action: String,
}

/// Marker for a client without generated prepared operations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoPrepared;

/// Canister-id-bound client for dynamic GQL and prepared operations.
///
/// The `Prepared` type parameter marks whether generated prepared operations are available:
/// [`GleaphClient::new`] yields [`GleaphClient<NoPrepared>`](Self), while
/// [`GleaphClient::with_prepared`] enables the operations generated for `Prepared` (see the
/// `PreparedExt` trait emitted by `gleaph-codegen`).
pub struct GleaphClient<Prepared = NoPrepared> {
    canister_id: Principal,
    _prepared: PhantomData<Prepared>,
}

impl<Prepared> Clone for GleaphClient<Prepared> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<Prepared> Copy for GleaphClient<Prepared> {}

impl<Prepared> std::fmt::Debug for GleaphClient<Prepared> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GleaphClient")
            .field("canister_id", &self.canister_id)
            .finish()
    }
}

impl<Prepared> PartialEq for GleaphClient<Prepared> {
    fn eq(&self, other: &Self) -> bool {
        self.canister_id == other.canister_id
    }
}

impl<Prepared> Eq for GleaphClient<Prepared> {}

impl GleaphClient<NoPrepared> {
    /// Bind the client to a Router canister without generated prepared operations.
    #[must_use]
    pub const fn new(canister_id: Principal) -> Self {
        Self {
            canister_id,
            _prepared: PhantomData,
        }
    }

    /// Bind the client and enable the generated prepared operations for `Prepared`.
    #[must_use]
    pub fn with_prepared<Prepared>(canister_id: Principal) -> GleaphClient<Prepared> {
        GleaphClient {
            canister_id,
            _prepared: PhantomData,
        }
    }
}

impl<Prepared> GleaphClient<Prepared> {
    /// Execute dynamic GQL through the configured Router canister.
    ///
    /// Reads use the default [`ReadMode::Eventual`] freshness contract; use
    /// [`gql_query_with_mode`](Self::gql_query_with_mode) for read-your-writes.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::Decode`] when the query parameters cannot be encoded or the reply
    /// does not decode, [`CallError::Reject`] when the IC rejects the Router call, and
    /// [`CallError::Router`] when the Router returns an error.
    pub async fn gql_query(&self, query: impl Into<GqlQuery>) -> Result<GqlQueryResult, CallError> {
        self.gql_query_with_mode(query, ReadMode::Eventual).await
    }

    /// Execute dynamic GQL with an explicit read freshness contract.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::Decode`] when the query parameters cannot be encoded or the reply
    /// does not decode, [`CallError::Reject`] when the IC rejects the Router call, and
    /// [`CallError::Router`] when the Router returns an error.
    pub async fn gql_query_with_mode(
        &self,
        query: impl Into<GqlQuery>,
        read_mode: ReadMode,
    ) -> Result<GqlQueryResult, CallError> {
        self.text_query("gql_query", query.into(), read_mode).await
    }

    /// Execute one SQL statement through the configured Router canister (ADR 0145).
    ///
    /// The Router lowers the SQL to the GQL it means and serves it exactly as
    /// [`gql_query`](Self::gql_query) serves GQL. Positional `$1`, `$2`, … parameters are
    /// passed under the names `"1"`, `"2"`, ….
    ///
    /// # Errors
    ///
    /// As [`gql_query`](Self::gql_query).
    pub async fn sql_query(&self, query: impl Into<GqlQuery>) -> Result<GqlQueryResult, CallError> {
        self.sql_query_with_mode(query, ReadMode::Eventual).await
    }

    /// Execute one openCypher query through the configured Router canister (ADR 0151).
    ///
    /// The Router reads the Cypher into the GQL it means and serves it exactly as
    /// [`gql_query`](Self::gql_query) serves GQL. `$name` parameters bind as they do in GQL.
    ///
    /// # Errors
    ///
    /// As [`gql_query`](Self::gql_query).
    pub async fn cypher_query(
        &self,
        query: impl Into<GqlQuery>,
    ) -> Result<GqlQueryResult, CallError> {
        self.cypher_query_with_mode(query, ReadMode::Eventual).await
    }

    /// Execute one SQL statement with an explicit read freshness contract.
    ///
    /// # Errors
    ///
    /// As [`gql_query_with_mode`](Self::gql_query_with_mode).
    pub async fn sql_query_with_mode(
        &self,
        query: impl Into<GqlQuery>,
        read_mode: ReadMode,
    ) -> Result<GqlQueryResult, CallError> {
        self.text_query("sql_query", query.into(), read_mode).await
    }

    /// Execute one openCypher query with an explicit read freshness contract.
    ///
    /// # Errors
    ///
    /// As [`gql_query_with_mode`](Self::gql_query_with_mode).
    pub async fn cypher_query_with_mode(
        &self,
        query: impl Into<GqlQuery>,
        read_mode: ReadMode,
    ) -> Result<GqlQueryResult, CallError> {
        self.text_query("cypher_query", query.into(), read_mode)
            .await
    }

    /// Send query text to the Router's `method` (`gql_query` or `sql_query`).
    async fn text_query(
        &self,
        method: &str,
        query: GqlQuery,
        read_mode: ReadMode,
    ) -> Result<GqlQueryResult, CallError> {
        let params = encode_gql_params(query.params).map_err(|error| CallError::Decode {
            message: format!("failed to encode query params: {error:?}"),
        })?;
        let args = candid::utils::encode_args((query.query, params, read_mode))
            .expect("Candid encode query arguments");
        let result: Result<GqlQueryResult, RouterError> =
            call_router(self.canister_id, method, args).await?;
        result.map_err(CallError::Router)
    }

    /// Allocate the next request of this canister's mutation session with the Router, opening
    /// the session on first use. Concurrent callers each get their own `seq`.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::Reject`], [`CallError::Decode`] or [`CallError::Router`] when no
    /// session is open yet and the Router call that opens one fails.
    pub async fn mutation_request(&self) -> Result<MutationRequest, CallError> {
        if let Some(request) = with_session(self.canister_id, MutationSessionState::allocate) {
            return Ok(request);
        }
        let args = candid::utils::encode_args(()).expect("Candid encode open_mutation_session");
        let opened: Result<u64, RouterError> =
            call_router(self.canister_id, "open_mutation_session", args).await?;
        let opened = opened.map_err(CallError::Router)?;
        Ok(with_session(self.canister_id, |state| {
            state.install(opened);
            state
                .allocate()
                .expect("a session is installed before allocating")
        }))
    }

    /// Give up on a request whose outcome never arrived; it will not be retried. An unsettled
    /// request holds the session's acknowledgement mark back.
    pub fn release_mutation_request(&self, request: MutationRequest) {
        with_session(self.canister_id, |state| {
            state.settle(request.session, request.seq);
        });
    }

    /// Drop the session: the next [`mutation_request`](Self::mutation_request) opens a new one.
    pub fn reset_mutation_session(&self) {
        with_session(self.canister_id, MutationSessionState::reset);
    }

    /// A snapshot of the session bookkeeping, for example to persist in `pre_upgrade`.
    #[must_use]
    pub fn mutation_session(&self) -> MutationSessionState {
        with_session(self.canister_id, |state| state.clone())
    }

    /// Restore bookkeeping saved by [`mutation_session`](Self::mutation_session), for example in
    /// `post_upgrade`.
    pub fn resume_mutation_session(&self, state: MutationSessionState) {
        with_session(self.canister_id, |current| *current = state);
    }

    /// Send `method(args…, request)` with the current acknowledgement mark, settling the request
    /// when its outcome arrives.
    async fn send_mutation<T>(
        &self,
        method: &str,
        request: MutationRequest,
        encode: impl FnOnce(MutationRequest) -> Vec<u8>,
    ) -> Result<T, CallError>
    where
        T: CandidType + for<'de> Deserialize<'de>,
    {
        let stamped = with_session(self.canister_id, |state| state.stamp(request));
        let result =
            match call_router::<Result<T, RouterError>>(self.canister_id, method, encode(stamped))
                .await
            {
                Ok(result) => result.map_err(CallError::Router),
                Err(error) => Err(error),
            };
        if session::outcome_received(&result) {
            with_session(self.canister_id, |state| {
                state.settle(stamped.session, stamped.seq);
            });
        }
        result
    }

    /// Execute an idempotent dynamic GQL mutation under `request` (from
    /// [`mutation_request`](Self::mutation_request)); pass the same request again to retry a call
    /// whose outcome was lost (`CallError::Reject` / `Decode`) — the Router replays it.
    ///
    /// The returned [`GqlQueryResult`] carries the federated mutation lifecycle `phase` and the
    /// read-your-writes [`MutationToken`].
    ///
    /// # Errors
    ///
    /// Returns [`CallError::Decode`] when the query parameters cannot be encoded or the reply
    /// does not decode, [`CallError::Reject`] when the IC rejects the Router call, and
    /// [`CallError::Router`] when the Router returns an error.
    pub async fn gql_mutate(
        &self,
        query: impl Into<GqlQuery>,
        request: MutationRequest,
    ) -> Result<GqlQueryResult, CallError> {
        self.text_mutate("gql_mutate", query.into(), request).await
    }

    /// Execute one idempotent SQL `INSERT`, `UPDATE` or `DELETE` under `request` (ADR 0145);
    /// the Router lowers it to GQL and runs it exactly as [`gql_mutate`](Self::gql_mutate) runs
    /// GQL, with the same retry contract.
    ///
    /// # Errors
    ///
    /// As [`gql_mutate`](Self::gql_mutate).
    pub async fn sql_mutate(
        &self,
        query: impl Into<GqlQuery>,
        request: MutationRequest,
    ) -> Result<GqlQueryResult, CallError> {
        self.text_mutate("sql_mutate", query.into(), request).await
    }

    /// Execute one idempotent openCypher write (`CREATE`, `SET`, `REMOVE`, `DELETE`) under
    /// `request` (ADR 0151); the Router reads it into GQL and runs it exactly as
    /// [`gql_mutate`](Self::gql_mutate) runs GQL, with the same retry contract.
    ///
    /// # Errors
    ///
    /// As [`gql_mutate`](Self::gql_mutate).
    pub async fn cypher_mutate(
        &self,
        query: impl Into<GqlQuery>,
        request: MutationRequest,
    ) -> Result<GqlQueryResult, CallError> {
        self.text_mutate("cypher_mutate", query.into(), request)
            .await
    }

    /// Send mutation text to the Router's `method` (`gql_mutate` or `sql_mutate`).
    async fn text_mutate(
        &self,
        method: &str,
        query: GqlQuery,
        request: MutationRequest,
    ) -> Result<GqlQueryResult, CallError> {
        let params = encode_gql_params(query.params).map_err(|error| CallError::Decode {
            message: format!("failed to encode query params: {error:?}"),
        })?;
        self.send_mutation(method, request, |stamped| {
            candid::utils::encode_args((query.query, params, stamped))
                .expect("Candid encode mutate arguments")
        })
        .await
    }

    /// Pull-based status of a GQL or prepared mutation request.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::Reject`] when the IC rejects the Router call, [`CallError::Decode`] when
    /// the reply does not decode, and [`CallError::Router`] when the Router returns an error.
    pub async fn mutation_status(
        &self,
        graph_name: Option<String>,
        request: MutationRequest,
    ) -> Result<MutationStatus, CallError> {
        let args = candid::utils::encode_args((graph_name, request.session, request.seq))
            .expect("Candid encode mutation_status arguments");
        let result: Result<MutationStatus, RouterError> =
            call_router(self.canister_id, "mutation_status", args).await?;
        result.map_err(CallError::Router)
    }

    /// Execute a named prepared query through the configured Router canister.
    ///
    /// Mirrors the Router `prepared_query` signature: raw compact-binary `params` and an
    /// optional caller-selected sort.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::Reject`] when the IC rejects the Router call, [`CallError::Decode`] when
    /// the reply does not decode, and [`CallError::Router`] when the Router returns an error.
    pub async fn prepared_query(
        &self,
        name: impl Into<String>,
        params: Vec<u8>,
        sort: Option<Vec<PreparedSortSpec>>,
        read_mode: ReadMode,
    ) -> Result<GqlQueryResult, CallError> {
        let args = candid::utils::encode_args((name.into(), params, sort, read_mode))
            .expect("Candid encode prepared query arguments");
        let result: Result<GqlQueryResult, RouterError> =
            call_router(self.canister_id, "prepared_query", args).await?;
        result.map_err(CallError::Router)
    }

    /// Execute an idempotent named prepared mutation under `request`; pass the same request
    /// again to retry it.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::Reject`] when the IC rejects the Router call, [`CallError::Decode`] when
    /// the reply does not decode, and [`CallError::Router`] when the Router returns an error.
    pub async fn prepared_mutate(
        &self,
        name: impl Into<String>,
        params: Vec<u8>,
        request: MutationRequest,
    ) -> Result<GqlQueryResult, CallError> {
        let name = name.into();
        self.send_mutation("prepared_mutate", request, |stamped| {
            candid::utils::encode_args((name, params, stamped))
                .expect("Candid encode prepared mutation arguments")
        })
        .await
    }

    /// Execute one durable Router bulk-load command. A `Start` runs under its `request` (from
    /// [`mutation_request`](Self::mutation_request)) and names the job
    /// `BulkLoadJobId { session: request.session, seq: request.seq }`, which Append, Finalize,
    /// Abort, and status take.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::Reject`] when the IC rejects the Router call, [`CallError::Decode`] when
    /// the reply does not decode, and [`CallError::Router`] when the Router returns an error.
    pub async fn bulk_load(&self, command: BulkLoadCommand) -> Result<BulkLoadResponse, CallError> {
        if let BulkLoadCommand::Start {
            graph_name,
            request,
        } = command
        {
            return self
                .send_mutation("bulk_load", request, |stamped| {
                    candid::utils::encode_args((BulkLoadCommand::Start {
                        graph_name,
                        request: stamped,
                    },))
                    .expect("Candid encode bulk-load command")
                })
                .await;
        }
        let args = candid::utils::encode_args((command,)).expect("Candid encode bulk-load command");
        let result: Result<BulkLoadResponse, RouterError> =
            call_router(self.canister_id, "bulk_load", args).await?;
        result.map_err(CallError::Router)
    }

    /// Read one bounded page of durable Router bulk-load status.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::Reject`] when the IC rejects the Router call, [`CallError::Decode`] when
    /// the reply does not decode, and [`CallError::Router`] when the Router returns an error.
    pub async fn bulk_load_status(
        &self,
        graph_name: Option<String>,
        job: BulkLoadJobId,
        receipt_cursor: Option<u32>,
        max_receipts: u32,
    ) -> Result<BulkLoadStatusPage, CallError> {
        let args = candid::utils::encode_args((graph_name, job, receipt_cursor, max_receipts))
            .expect("Candid encode bulk-load status arguments");
        let result: Result<BulkLoadStatusPage, RouterError> =
            call_router(self.canister_id, "bulk_load_status", args).await?;
        result.map_err(CallError::Router)
    }

    /// Register or replace named prepared operations in one atomic batch (idempotent upsert).
    /// Per-operation `metadata` is optional.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::Reject`] when the IC rejects the Router call, [`CallError::Decode`] when
    /// the reply does not decode, and [`CallError::Router`] when the Router returns an error.
    pub async fn prepare(&self, operations: Vec<PreparedRegistration>) -> Result<(), CallError> {
        let args =
            candid::utils::encode_args((operations,)).expect("Candid encode prepare arguments");
        let result: Result<(), RouterError> =
            call_router(self.canister_id, "prepare", args).await?;
        result.map_err(CallError::Router)
    }

    /// Remove one named prepared operation.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::Reject`] when the IC rejects the Router call, [`CallError::Decode`] when
    /// the reply does not decode, and [`CallError::Router`] when the Router returns an error.
    pub async fn drop_prepared(&self, name: impl Into<String>) -> Result<(), CallError> {
        let args =
            candid::utils::encode_args((name.into(),)).expect("Candid encode drop-prepared args");
        let result: Result<(), RouterError> =
            call_router(self.canister_id, "drop_prepared", args).await?;
        result.map_err(CallError::Router)
    }

    /// The full prepared-operation manifest for one graph.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::Reject`] when the IC rejects the Router call, [`CallError::Decode`] when
    /// the reply does not decode, and [`CallError::Router`] when the Router returns an error.
    pub async fn list_prepared(
        &self,
        graph_name: Option<String>,
    ) -> Result<PreparedManifest, CallError> {
        let args =
            candid::utils::encode_args((graph_name,)).expect("Candid encode list-prepared args");
        let result: Result<PreparedManifest, RouterError> =
            call_router(self.canister_id, "list_prepared", args).await?;
        result.map_err(CallError::Router)
    }
}

/// Error returned when a Router inter-canister call fails before yielding a typed result.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum CallError {
    /// The IC rejected the call (timeout, canister error, destination invalid, etc.).
    Reject {
        /// Reject code as a human-readable string; the textual form of
        /// [`ic_cdk::call::RejectCode`] when available, or the raw numeric code otherwise.
        code: String,
        /// Reject or transport-level error message.
        message: String,
    },
    /// The call succeeded at the transport layer but the response could not be Candid-decoded.
    Decode {
        /// Candid decode error message.
        message: String,
    },
    /// The call succeeded and the Router rejected it with a structured error.
    Router(RouterError),
}

impl From<rows::RowSchemaError> for CallError {
    fn from(error: rows::RowSchemaError) -> Self {
        Self::Decode {
            message: error.to_string(),
        }
    }
}

impl core::fmt::Display for CallError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Reject { code, message } => {
                write!(formatter, "Router call rejected ({code}): {message}")
            }
            Self::Decode { message } => {
                write!(formatter, "failed to decode Router response: {message}")
            }
            Self::Router(error) => write!(formatter, "Router error: {error:?}"),
        }
    }
}

impl std::error::Error for CallError {}

impl From<GqlWireDecodeError> for CallError {
    fn from(error: GqlWireDecodeError) -> Self {
        CallError::Decode {
            message: error.to_string(),
        }
    }
}

/// Make a bounded-wait call to `method` on `canister_id` and Candid-decode the response as `R`.
async fn call_router<R>(canister_id: Principal, method: &str, args: Vec<u8>) -> Result<R, CallError>
where
    R: CandidType + for<'de> Deserialize<'de>,
{
    use ic_cdk::call::{CallFailed, Response};

    let call_result: Result<Response, CallFailed> =
        ic_cdk::call::Call::bounded_wait(canister_id, method)
            .with_raw_args(&args)
            .await;

    match call_result {
        Ok(response) => response.candid().map_err(|error| CallError::Decode {
            message: error.to_string(),
        }),
        Err(CallFailed::CallRejected(rejected)) => Err(CallError::Reject {
            code: rejected.reject_code().map_or_else(
                |_| rejected.raw_reject_code().to_string(),
                |code| format!("{code:?}"),
            ),
            message: rejected.reject_message().to_string(),
        }),
        Err(other) => Err(CallError::Reject {
            code: "CallFailed".to_string(),
            message: other.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gleaph_gql_ic_wire::{GqlWireRow, GqlWireValue};

    #[test]
    fn call_error_display_contains_context() {
        let err = CallError::Reject {
            code: "CanisterReject".to_string(),
            message: "no query".to_string(),
        };
        let text = format!("{err}");
        assert!(text.contains("no query"), "{text}");
        assert!(text.contains("CanisterReject"), "{text}");
    }

    #[test]
    fn call_error_converts_wire_decode_errors() {
        let error = GqlWireDecodeError::MissingField("name".into());
        let call_error = CallError::from(error);
        assert!(matches!(call_error, CallError::Decode { message } if message.contains("name")));
    }

    #[test]
    fn logical_gql_params_round_trip_preserves_order() {
        let params = vec![
            ("first".to_string(), GqlValue::Int8(1)),
            ("second".to_string(), GqlValue::Text("two".to_string())),
        ];
        let encoded = encode_gql_params(params.clone()).expect("encode GQL params");
        let decoded = GqlValue::from_binary_bytes(&encoded).expect("decode GQL params");
        assert_eq!(decoded, GqlValue::Record(params));
    }

    #[test]
    fn gql_query_result_envelope_round_trips() {
        let result = GqlQueryResult {
            row_count: 2,
            rows_blob: Some(vec![1, 2, 3]),
            phase: None,
            token: None,
            truncated: None,
            next_page: None,
            decimal_scales: None,
        };
        let bytes = candid::encode_one(&result).expect("encode result");
        let decoded: GqlQueryResult = candid::decode_one(&bytes).expect("decode result");
        assert_eq!(decoded, result);
        assert_eq!(decoded.rows_blob(), Some(&[1, 2, 3][..]));
    }

    #[test]
    fn gql_query_result_decodes_from_router_result_envelope() {
        // The Router responds with `Result<GqlQueryResult, RouterError>`; the CDK must decode
        // through the Candid Ok/Err variant, matching the wire shape exactly.
        let ok = Ok::<GqlQueryResult, RouterError>(GqlQueryResult {
            row_count: 1,
            rows_blob: None,
            phase: Some(MutationLifecyclePhase::Completed),
            token: None,
            truncated: None,
            next_page: None,
            decimal_scales: None,
        });
        let bytes = candid::encode_one(&ok).expect("encode ok envelope");
        let decoded: Result<GqlQueryResult, RouterError> =
            candid::decode_one(&bytes).expect("decode ok envelope");
        assert_eq!(decoded, ok);

        let err = Err::<GqlQueryResult, RouterError>(RouterError::ProjectionLag {
            shard_id: 3,
            watermark: "label_stats".into(),
            required: 10,
            current: 7,
        });
        let bytes = candid::encode_one(&err).expect("encode err envelope");
        let decoded: Result<GqlQueryResult, RouterError> =
            candid::decode_one(&bytes).expect("decode err envelope");
        assert_eq!(decoded, err);
    }

    #[test]
    fn router_error_mirror_round_trips_candid() {
        let errors = [
            RouterError::NotAuthorized,
            RouterError::NotFound("graph".into()),
            RouterError::Busy {
                operation: "bulk_load.append".into(),
            },
            RouterError::UnsupportedMultiDmlBundle {
                dml_statements: 2,
                shard_count: 4,
            },
            RouterError::VectorDispatchActivationBlocked(
                VectorActivationBlockReason::DispatchNotActivated,
            ),
            RouterError::ResponseTooLarge {
                limit_bytes: 3 * 1024 * 1024,
                actual_bytes: 3 * 1024 * 1024 + 1,
            },
            RouterError::Internal("boom".into()),
        ];
        for error in errors {
            let bytes = candid::encode_one(&error).expect("encode router error");
            let decoded: RouterError = candid::decode_one(&bytes).expect("decode router error");
            assert_eq!(decoded, error);
        }
    }

    #[test]
    fn mutation_lifecycle_phase_round_trips_candid() {
        let phases = [
            MutationLifecyclePhase::Routing,
            MutationLifecyclePhase::CanonicalPending,
            MutationLifecyclePhase::CanonicalCommitted,
            MutationLifecyclePhase::ProjectionPending,
            MutationLifecyclePhase::Completed,
            MutationLifecyclePhase::Failed,
        ];
        for phase in phases {
            let bytes = candid::encode_one(phase).expect("encode phase");
            let decoded: MutationLifecyclePhase = candid::decode_one(&bytes).expect("decode phase");
            assert_eq!(decoded, phase);
        }
    }

    #[test]
    fn prepared_query_args_round_trip() {
        let args = candid::utils::encode_args((
            "alice_home_feed".to_string(),
            vec![0_u8, 1, 2],
            Some(vec![PreparedSortSpec {
                key: "created_at".into(),
                direction: "desc".into(),
            }]),
            ReadMode::Eventual,
        ))
        .expect("encode prepared query args");
        let decoded: (String, Vec<u8>, Option<Vec<PreparedSortSpec>>, ReadMode) =
            candid::utils::decode_args(&args).expect("decode prepared query args");
        assert_eq!(
            decoded,
            (
                "alice_home_feed".into(),
                vec![0, 1, 2],
                Some(vec![PreparedSortSpec {
                    key: "created_at".into(),
                    direction: "desc".into(),
                }]),
                ReadMode::Eventual
            )
        );
    }

    #[test]
    fn bulk_load_command_round_trips_candid() {
        let command = BulkLoadCommand::Append {
            graph_name: Some("tenant.main".into()),
            job: BulkLoadJobId { session: 1, seq: 0 },
            chunk_index: 3,
            chunk: BulkLoadChunkV1::Edges(vec![BulkLoadEdgeV1 {
                source: BulkLoadEndpointV1::ByProperty(BulkLoadPropertyEndpointV1 {
                    vertex_label: "Person".into(),
                    property_name: "email".into(),
                    value: vec![1, 2, 3],
                }),
                target: BulkLoadEndpointV1::Existing(vec![9; 16]),
                directed: true,
                edge_label_name: Some("follows".into()),
                inline_property: Some(vec![7, 8]),
                initial_edge_properties: vec![AtomicInsertPropertyV1 {
                    property_name: "weight".into(),
                    value: vec![9],
                }],
            }]),
        };
        let bytes = candid::encode_one(&command).expect("encode bulk-load command");
        let decoded: BulkLoadCommand =
            candid::decode_one(&bytes).expect("decode bulk-load command");
        assert_eq!(decoded, command);
    }

    /// The SDK surface must carry the complete Router contract, including the update-mode
    /// chunk and response. A hand-written mirror previously omitted these, so an SDK user
    /// could not express `Updates` and could not decode `Updated`.
    #[test]
    fn bulk_load_update_shapes_are_on_the_sdk_surface() {
        let command = BulkLoadCommand::Append {
            graph_name: Some("tenant.main".into()),
            job: BulkLoadJobId { session: 1, seq: 1 },
            chunk_index: 0,
            chunk: BulkLoadChunkV1::Updates(vec![BulkLoadUpdateV1 {
                vertex_label: "Person".into(),
                property_name: "email".into(),
                match_value: vec![1, 2, 3],
                set_properties: vec![AtomicInsertPropertyV1 {
                    property_name: "name".into(),
                    value: vec![4],
                }],
                remove_properties: vec!["nick".into()],
            }]),
        };
        let bytes = candid::encode_one(&command).expect("encode update chunk");
        let decoded: BulkLoadCommand = candid::decode_one(&bytes).expect("decode update chunk");
        assert_eq!(decoded, command);

        let response = BulkLoadResponse::Updated {
            chunk_index: 0,
            next_offset: 1,
            updated_row_count: 1,
        };
        let bytes = candid::encode_one(&response).expect("encode update response");
        let decoded: BulkLoadResponse = candid::decode_one(&bytes).expect("decode update response");
        assert_eq!(decoded, response);

        let receipt = BulkLoadChunkReceiptV1 {
            chunk_index: 0,
            receipt: AtomicInsertReceiptV1 {
                logical_operation_count: 1,
                logical_vertex_count: 0,
                logical_edge_count: 0,
                allocated_vertex_ids: Vec::new(),
            },
            updated_row_count: 1,
        };
        let bytes = candid::encode_one(&receipt).expect("encode update receipt");
        let decoded: BulkLoadChunkReceiptV1 =
            candid::decode_one(&bytes).expect("decode update receipt");
        assert_eq!(decoded, receipt);
    }

    #[test]
    fn bulk_load_status_args_round_trip() {
        let args = candid::utils::encode_args((
            Some("tenant.main".to_string()),
            "bulk-1".to_string(),
            Some(8_u32),
            16_u32,
        ))
        .expect("encode bulk-load status args");
        let decoded: (Option<String>, String, Option<u32>, u32) =
            candid::utils::decode_args(&args).expect("decode bulk-load status args");
        assert_eq!(
            decoded,
            (Some("tenant.main".into()), "bulk-1".into(), Some(8), 16)
        );
    }

    #[test]
    fn gql_mutate_args_round_trip() {
        let args = candid::utils::encode_args((
            "MATCH (n) RETURN n".to_string(),
            vec![1_u8, 2, 3],
            "request-1".to_string(),
        ))
        .expect("encode gql mutate args");
        let decoded: (String, Vec<u8>, String) =
            candid::utils::decode_args(&args).expect("decode gql mutate args");
        assert_eq!(
            decoded,
            (
                "MATCH (n) RETURN n".into(),
                vec![1, 2, 3],
                "request-1".into()
            )
        );
    }

    #[test]
    fn gql_response_decodes_wire_rows() {
        let rows = GqlWireRows {
            rows: vec![GqlWireRow {
                columns: vec![("name".into(), GqlWireValue::Text("Ada".into()))],
            }],
        };
        let response = GqlQueryResult {
            row_count: 1,
            rows_blob: Some(candid::encode_one(&rows).expect("encode rows")),
            phase: None,
            token: None,
            truncated: None,
            next_page: None,
            decimal_scales: None,
        };
        assert_eq!(response.decode_rows().unwrap(), Some(rows));
    }

    #[derive(Debug, PartialEq)]
    struct TypedRow {
        name: String,
    }

    impl FromGqlRow for TypedRow {
        fn from_gql_row(mut row: GqlRow) -> Result<Self, GqlWireDecodeError> {
            let value = take_gql_row_field(&mut row, "name")?;
            match value {
                GqlValue::Text(name) => Ok(Self { name }),
                _ => Err(GqlWireDecodeError::TypeMismatch("Text")),
            }
        }
    }

    #[derive(serde::Deserialize, Debug, PartialEq)]
    struct SerdeRow {
        #[serde(rename = "name")]
        name: String,
    }

    #[test]
    fn gql_query_result_decodes_serde_rows() {
        let rows = GqlWireRows {
            rows: vec![GqlWireRow {
                columns: vec![("name".into(), GqlWireValue::Text("Ada".into()))],
            }],
        };
        let response = GqlQueryResult {
            row_count: 1,
            rows_blob: Some(candid::encode_one(&rows).expect("encode rows")),
            phase: None,
            token: None,
            truncated: None,
            next_page: None,
            decimal_scales: None,
        };
        assert_eq!(
            response.decode_serde_rows::<SerdeRow>().unwrap(),
            Some(vec![SerdeRow { name: "Ada".into() }])
        );
    }

    #[test]
    fn gql_response_decodes_typed_rows() {
        let rows = GqlWireRows {
            rows: vec![GqlWireRow {
                columns: vec![("name".into(), GqlWireValue::Text("Ada".into()))],
            }],
        };
        let response = GqlQueryResult {
            row_count: 1,
            rows_blob: Some(candid::encode_one(&rows).expect("encode rows")),
            phase: None,
            token: None,
            truncated: None,
            next_page: None,
            decimal_scales: None,
        };
        assert_eq!(
            response.decode_typed_rows::<TypedRow>().unwrap(),
            Some(vec![TypedRow { name: "Ada".into() }])
        );
    }

    #[test]
    fn duplicate_typed_row_fields_are_rejected() {
        let mut row = vec![
            ("name".into(), GqlValue::Text("Ada".into())),
            ("name".into(), GqlValue::Text("Grace".into())),
        ];
        assert_eq!(
            take_gql_row_field(&mut row, "name"),
            Err(GqlWireDecodeError::DuplicateField("name".into()))
        );
    }

    #[test]
    fn logical_gql_records_project_to_open_json_maps() {
        let value = GqlValue::Record(vec![
            ("name".into(), GqlValue::Text("Ada".into())),
            ("active".into(), GqlValue::Bool(true)),
            (
                "nested".into(),
                GqlValue::List(vec![GqlValue::Int8(1), GqlValue::Int8(2)]),
            ),
            ("bytes".into(), GqlValue::Bytes(vec![1, 2, 3])),
        ]);

        let projected = gql_record_to_json_map(value).expect("project record");
        assert_eq!(projected["name"], serde_json::json!("Ada"));
        assert_eq!(projected["active"], serde_json::json!(true));
        assert_eq!(projected["nested"], serde_json::json!([1, 2]));
        assert_eq!(projected["bytes"], serde_json::json!([1, 2, 3]));
    }

    #[test]
    fn logical_gql_records_reject_duplicate_fields() {
        let value = GqlValue::Record(vec![
            ("name".into(), GqlValue::Text("Ada".into())),
            ("name".into(), GqlValue::Text("Grace".into())),
        ]);

        assert_eq!(
            gql_record_to_json_map(value),
            Err(GqlWireDecodeError::DuplicateField("name".into()))
        );
    }

    #[cfg(all(
        feature = "i256",
        feature = "u256",
        feature = "f16",
        feature = "decimal",
        feature = "f256"
    ))]
    #[test]
    fn value_bindings_build_logical_values_from_real_types() {
        assert_eq!(
            GqlValue::from(GqlFloat16::from(half::f16::from_bits(0x3c00)).into_inner()),
            GqlValue::Float16(half::f16::from_bits(0x3c00))
        );
        assert!(matches!(
            GqlValue::from(GqlInt256::from(ethnum::I256::from(-7)).into_inner()),
            GqlValue::Int256(_)
        ));
        assert!(matches!(
            GqlValue::from(GqlUint256::from(ethnum::U256::from(7u64)).into_inner()),
            GqlValue::Uint256(_)
        ));
        assert!(matches!(
            GqlValue::from(
                GqlDecimal::from(
                    "123.4500"
                        .parse::<leaph_gql_value::types::Decimal>()
                        .unwrap()
                )
                .into_inner()
            ),
            GqlValue::Decimal(_)
        ));
        assert!(matches!(
            GqlValue::from(f256::f256::from(1.25_f64)),
            GqlValue::Float256(_)
        ));
    }

    #[cfg(all(
        feature = "i256",
        feature = "decimal",
        feature = "f16",
        feature = "f256"
    ))]
    #[test]
    fn row_binding_wrappers_round_trip_serde_and_candid() {
        let value = GqlInt256::from(ethnum::I256::from(-42));
        let json = serde_json::to_string(&value).unwrap();
        assert_eq!(json, "\"-42\"");
        assert_eq!(serde_json::from_str::<GqlInt256>(&json).unwrap(), value);

        let value = GqlDecimal::from("1.25".parse::<leaph_gql_value::types::Decimal>().unwrap());
        let json = serde_json::to_string(&value).unwrap();
        assert_eq!(serde_json::from_str::<GqlDecimal>(&json).unwrap(), value);

        let value = GqlFloat16::from(half::f16::from_bits(0x3c00));
        let json = serde_json::to_string(&value).unwrap();
        assert_eq!(json, "15360");
        assert_eq!(serde_json::from_str::<GqlFloat16>(&json).unwrap(), value);

        let bytes = [0xabu8; 32];
        let value = Float256::from_le_bytes(bytes);
        let encoded = candid::encode_one(value).unwrap();
        assert_eq!(candid::decode_one::<Float256>(&encoded).unwrap(), value);
    }

    #[test]
    fn principal_value_wraps_the_shared_extension() {
        let anonymous = Principal::anonymous();
        let value = GqlValue::Extension(Box::new(PrincipalValue(anonymous)));
        let parsed = gql_principal_from_value(value).expect("parse principal extension");
        assert_eq!(parsed.0, anonymous);
    }

    #[cfg(all(
        feature = "i256",
        feature = "u256",
        feature = "f16",
        feature = "decimal",
        feature = "f256"
    ))]
    #[test]
    fn wire_value_projection_matches_generated_row_shapes() {
        let rows = GqlWireRows {
            rows: vec![GqlWireRow {
                columns: vec![
                    ("name".into(), GqlWireValue::Text("Ada".into())),
                    (
                        "big".into(),
                        GqlWireValue::Int256(ethnum::I256::from(42).to_le_bytes().to_vec()),
                    ),
                    ("wide".into(), GqlWireValue::Int128(i128::from(i64::MAX))),
                    (
                        "price".into(),
                        GqlWireValue::Decimal(
                            "123.45"
                                .parse::<leaph_gql_value::types::Decimal>()
                                .unwrap()
                                .to_bytes()
                                .as_slice()
                                .to_vec(),
                        ),
                    ),
                    ("bits".into(), GqlWireValue::Float16(0x3c00)),
                    ("raw".into(), GqlWireValue::Float256(vec![0xabu8; 32])),
                    ("data".into(), GqlWireValue::Bytes(vec![1, 2, 3])),
                    (
                        "owner".into(),
                        GqlWireValue::Principal(Principal::anonymous()),
                    ),
                ],
            }],
        };

        #[derive(serde::Deserialize, Debug, PartialEq)]
        struct WireRow {
            name: String,
            big: GqlInt256,
            wide: i128,
            price: GqlDecimal,
            bits: GqlFloat16,
            raw: Float256,
            data: Vec<u8>,
            owner: Principal,
            truncated: None,
        }

        let response = GqlQueryResult {
            row_count: 1,
            rows_blob: Some(candid::encode_one(&rows).expect("encode rows")),
            phase: None,
            token: None,
            truncated: None,
        };
        assert_eq!(
            response.decode_serde_rows::<WireRow>().unwrap(),
            Some(vec![WireRow {
                name: "Ada".into(),
                big: GqlInt256::from(ethnum::I256::from(42)),
                wide: i128::from(i64::MAX),
                price: GqlDecimal::from(
                    "123.45".parse::<leaph_gql_value::types::Decimal>().unwrap()
                ),
                bits: GqlFloat16::from(half::f16::from_bits(0x3c00)),
                raw: Float256::from_le_bytes([0xabu8; 32]),
                data: vec![1, 2, 3],
                owner: Principal::anonymous(),
            }])
        );
    }
}
