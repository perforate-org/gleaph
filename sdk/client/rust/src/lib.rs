//! Gleaph Rust client SDK for application clients that call the Gleaph Router from outside a
//! canister.
//!
//! This crate is the application-client counterpart to `gleaph-cdk` (the canister SDK). It uses
//! `ic-agent` for transport, mirrors the canister SDK's `GleaphClient<Prepared>` API surface, and
//! shares the Router data-plane wire contract via `gleaph-router-wire`.
//!
//! Caller identity is injected through the agent identity. Construct a client with
//! [`connect`] (accepts a [`GleaphClientOptions`] carrying an `ic_agent::Identity`) or with a
//! custom [`GleaphTransport`] via [`create_gleaph_client`].

#![expect(
    clippy::default_trait_access,
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::match_same_arms,
    clippy::missing_panics_doc,
    clippy::needless_pass_by_value,
    clippy::struct_excessive_bools,
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![warn(missing_docs)]

use candid::{CandidType, Deserialize, Principal};
use std::marker::PhantomData;

pub mod transport;

/// Client-side mutation session bookkeeping (RIFL-style exactly-once requests).
pub mod session;

/// Optional text-embedding provider boundary (ADR 0148). No model is bundled or downloaded.
pub mod embedding;

/// Natural-language routing client (tokenisation, inference-canister wire contract, slot binding).
#[cfg(feature = "routing")]
pub mod routing;

/// Router data-plane wire contract as a module, for path-qualified use in bindings.
pub mod types {
    pub use gleaph_prepared_api::{PreparedManifest, PreparedRegistration, PreparedSortSpec};
    pub use gleaph_router_wire::rows;
    pub use gleaph_router_wire::types::*;

    /// GQL `Date` row binding used by generated client bindings.
    #[cfg(any(feature = "temporal-jiff", feature = "temporal-chrono"))]
    pub use gleaph_gql_ic_wire::GqlDate;
    /// GQL `DateTime` row binding used by generated client bindings.
    #[cfg(any(feature = "temporal-jiff", feature = "temporal-chrono"))]
    pub use gleaph_gql_ic_wire::GqlDateTime;
    /// GQL `Duration` row binding used by generated client bindings.
    #[cfg(any(feature = "temporal-jiff", feature = "temporal-chrono"))]
    pub use gleaph_gql_ic_wire::GqlDuration;
    /// GQL `LocalDateTime` row binding used by generated client bindings.
    #[cfg(any(feature = "temporal-jiff", feature = "temporal-chrono"))]
    pub use gleaph_gql_ic_wire::GqlLocalDateTime;
    /// GQL `LocalTime` row binding used by generated client bindings.
    #[cfg(any(feature = "temporal-jiff", feature = "temporal-chrono"))]
    pub use gleaph_gql_ic_wire::GqlLocalTime;
    /// GQL `Time` row binding used by generated client bindings.
    #[cfg(any(feature = "temporal-jiff", feature = "temporal-chrono"))]
    pub use gleaph_gql_ic_wire::GqlTime;
    /// GQL `ZonedDateTime` row binding used by generated client bindings.
    #[cfg(any(feature = "temporal-jiff", feature = "temporal-chrono"))]
    pub use gleaph_gql_ic_wire::GqlZonedDateTime;
    /// GQL `ZonedTime` row binding used by generated client bindings.
    #[cfg(any(feature = "temporal-jiff", feature = "temporal-chrono"))]
    pub use gleaph_gql_ic_wire::GqlZonedTime;
}

pub use embedding::{
    EMBEDDING_CONTRACT_VERSION, EmbeddingContract, EmbeddingError, EmbeddingProvider,
};

/// Query-building helpers re-exported from `gleaph-gql-params`.
pub use gleaph_gql_params::{
    GqlParams, GqlQuery, GqlValue, IntoGqlParam, encode_gql_params, gql, gql_param_value,
};

/// Serde facade used by generated client bindings.
pub use serde;

/// JSON facade used by generated client bindings for open record values.
pub use serde_json;

/// Candid facade used by generated client bindings for entrypoint arguments and results.
pub use candid;

/// Router data-plane wire contract (response envelope, read modes, mutation tokens,
/// `RouterError`, bulk-load family, row-decode helpers).
pub use gleaph_router_wire::types::*;

/// Declared result columns and row validation used by generated bindings.
pub use gleaph_router_wire::rows;

/// The Router's prepared-operation wire types.
pub use gleaph_prepared_api::{
    Column, GraphIdentity, OperationKind, Parameter, PreparedManifest, PreparedOperation,
    PreparedRegistration, PreparedSortSpec, ResultSchema, SemanticType, SortKey,
};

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

/// Error returned when a Router call fails before yielding a typed result.
#[derive(CandidType, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum CallError {
    /// The IC rejected the call (timeout, canister error, destination invalid, etc.).
    Reject {
        /// Reject code as a human-readable string.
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

/// Marker for a client without generated prepared operations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoPrepared;

/// Canister-bound client for dynamic GQL and prepared operations.
///
/// The `Prepared` type parameter marks whether generated prepared operations are available:
/// [`GleaphClient::new`] yields [`GleaphClient<NoPrepared>`](Self), while
/// [`GleaphClient::with_prepared`] enables the operations generated for `Prepared` (see the
/// `PreparedExt` trait emitted by `gleaph-codegen`).
///
/// Idempotent mutations run under requests of one Router mutation session per client (shared by
/// its clones): allocate one with [`mutation_request`](Self::mutation_request), pass it to
/// [`gql_mutate`](Self::gql_mutate), [`prepared_mutate`](Self::prepared_mutate), or a bulk-load
/// `Start`, and retry a call whose outcome was lost (`CallError::Reject` / `Decode`) by passing
/// the same request again: the Router replays instead of running it twice. The client settles a
/// request when its outcome arrives and reports the settled prefix as `ack_below` on every
/// request; [`release_mutation_request`](Self::release_mutation_request) a request you will not
/// retry, since an unsettled one holds that mark back.
pub struct GleaphClient<Prepared = NoPrepared> {
    transport: std::sync::Arc<dyn transport::GleaphTransport>,
    sessions: std::sync::Arc<std::sync::Mutex<session::MutationSessionState>>,
    _prepared: PhantomData<Prepared>,
}

impl<Prepared> Clone for GleaphClient<Prepared> {
    fn clone(&self) -> Self {
        Self {
            transport: self.transport.clone(),
            sessions: self.sessions.clone(),
            _prepared: PhantomData,
        }
    }
}

impl<Prepared> std::fmt::Debug for GleaphClient<Prepared> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GleaphClient")
            .finish_non_exhaustive()
    }
}

impl GleaphClient<NoPrepared> {
    /// Bind the client to a transport without generated prepared operations.
    pub fn new(transport: std::sync::Arc<dyn transport::GleaphTransport>) -> Self {
        Self {
            transport,
            sessions: Default::default(),
            _prepared: PhantomData,
        }
    }

    /// Bind the client and enable the generated prepared operations for `Prepared`.
    pub fn with_prepared<Prepared>(
        transport: std::sync::Arc<dyn transport::GleaphTransport>,
    ) -> GleaphClient<Prepared> {
        GleaphClient {
            transport,
            sessions: Default::default(),
            _prepared: PhantomData,
        }
    }
}

/// The wire form of query parameters, for `gql_*` and `sql_*` alike.
fn encode_params(params: GqlParams) -> Result<Vec<u8>, CallError> {
    encode_gql_params(params).map_err(|error| CallError::Decode {
        message: format!("failed to encode query params: {error:?}"),
    })
}

impl<Prepared> GleaphClient<Prepared> {
    /// Execute dynamic GQL through the configured Router canister.
    ///
    /// Reads use the default [`ReadMode::Eventual`] freshness contract; use
    /// [`gql_query_with_mode`](Self::gql_query_with_mode) for read-your-writes.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::Decode`] when the query parameters cannot be encoded, and otherwise
    /// the transport's [`CallError`] for a rejected call, an undecodable reply or a Router error.
    pub async fn gql_query(&self, query: impl Into<GqlQuery>) -> Result<GqlQueryResult, CallError> {
        self.gql_query_with_mode(query, ReadMode::Eventual).await
    }

    /// Execute dynamic GQL with an explicit read freshness contract.
    ///
    /// # Errors
    ///
    /// Returns [`CallError::Decode`] when the query parameters cannot be encoded, and otherwise
    /// the transport's [`CallError`] for a rejected call, an undecodable reply or a Router error.
    pub async fn gql_query_with_mode(
        &self,
        query: impl Into<GqlQuery>,
        read_mode: ReadMode,
    ) -> Result<GqlQueryResult, CallError> {
        let query = query.into();
        let params = encode_params(query.params)?;
        self.transport
            .gql_query(query.query, params, read_mode)
            .await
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
        let query = query.into();
        let params = encode_params(query.params)?;
        self.transport
            .sql_query(query.query, params, read_mode)
            .await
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
        let query = query.into();
        let params = encode_params(query.params)?;
        self.transport
            .cypher_query(query.query, params, read_mode)
            .await
    }

    fn session_state(&self) -> std::sync::MutexGuard<'_, session::MutationSessionState> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Allocate the next request of this client's mutation session, opening the session with
    /// the Router on first use.
    ///
    /// # Errors
    ///
    /// Returns the transport's [`CallError`] when no session is open yet and opening one with
    /// the Router fails.
    pub async fn mutation_request(&self) -> Result<MutationRequest, CallError> {
        if let Some(request) = self.session_state().allocate() {
            return Ok(request);
        }
        let opened = self.transport.open_mutation_session().await?;
        let mut state = self.session_state();
        state.install(opened);
        Ok(state
            .allocate()
            .expect("a session is installed before allocating"))
    }

    /// Give up on a request whose outcome never arrived; it will not be retried.
    pub fn release_mutation_request(&self, request: MutationRequest) {
        self.session_state().settle(request.session, request.seq);
    }

    /// Drop the session: the next [`mutation_request`](Self::mutation_request) opens a new one
    /// (for example after the old one's 24-hour lease ran out). Requests of the old session can
    /// still be retried by passing them explicitly.
    pub fn reset_mutation_session(&self) {
        self.session_state().reset();
    }

    /// A snapshot of the session bookkeeping (session id, next seq, outstanding requests).
    #[must_use]
    pub fn mutation_session(&self) -> session::MutationSessionState {
        self.session_state().clone()
    }

    /// Send under `request` with the current acknowledgement mark, settling it when the outcome
    /// arrives.
    async fn send_mutation<T, F>(
        &self,
        request: MutationRequest,
        call: impl FnOnce(MutationRequest) -> F,
    ) -> Result<T, CallError>
    where
        F: Future<Output = Result<T, CallError>>,
    {
        let stamped = self.session_state().stamp(request);
        let result = call(stamped).await;
        if session::outcome_received(&result) {
            self.session_state().settle(stamped.session, stamped.seq);
        }
        result
    }

    /// Execute an idempotent dynamic GQL mutation under `request` (from
    /// [`mutation_request`](Self::mutation_request)); pass the same request again to retry it.
    ///
    /// The returned [`GqlQueryResult`] carries the federated mutation lifecycle `phase` and the
    /// read-your-writes [`MutationToken`].
    ///
    /// # Errors
    ///
    /// Returns [`CallError::Decode`] when the query parameters cannot be encoded, and otherwise
    /// the transport's [`CallError`] for a rejected call, an undecodable reply or a Router error.
    pub async fn gql_mutate(
        &self,
        query: impl Into<GqlQuery>,
        request: MutationRequest,
    ) -> Result<GqlQueryResult, CallError> {
        let query = query.into();
        let params = encode_params(query.params)?;
        self.send_mutation(request, |stamped| {
            self.transport.gql_mutate(query.query, params, stamped)
        })
        .await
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
        let query = query.into();
        let params = encode_params(query.params)?;
        self.send_mutation(request, |stamped| {
            self.transport.sql_mutate(query.query, params, stamped)
        })
        .await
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
        let query = query.into();
        let params = encode_params(query.params)?;
        self.send_mutation(request, |stamped| {
            self.transport.cypher_mutate(query.query, params, stamped)
        })
        .await
    }

    /// Pull-based status of a GQL or prepared mutation request.
    ///
    /// # Errors
    ///
    /// Returns the transport's [`CallError`]: [`CallError::Reject`] when the call is rejected,
    /// [`CallError::Decode`] when the reply does not decode, and [`CallError::Router`] when the
    /// Router returns an error.
    pub async fn mutation_status(
        &self,
        graph_name: Option<String>,
        request: MutationRequest,
    ) -> Result<MutationStatus, CallError> {
        self.transport
            .mutation_status(graph_name, request.session, request.seq)
            .await
    }

    /// Execute a named prepared query through the configured Router canister.
    ///
    /// Mirrors the Router `prepared_query` signature: raw compact-binary `params` and an
    /// optional caller-selected sort.
    ///
    /// # Errors
    ///
    /// Returns the transport's [`CallError`]: [`CallError::Reject`] when the call is rejected,
    /// [`CallError::Decode`] when the reply does not decode, and [`CallError::Router`] when the
    /// Router returns an error.
    pub async fn prepared_query(
        &self,
        name: impl Into<String>,
        params: Vec<u8>,
        sort: Option<Vec<PreparedSortSpec>>,
        read_mode: ReadMode,
    ) -> Result<GqlQueryResult, CallError> {
        self.transport
            .prepared_query(name.into(), params, sort, read_mode)
            .await
    }

    /// Execute an idempotent named prepared mutation under `request`; pass the same request
    /// again to retry it.
    ///
    /// # Errors
    ///
    /// Returns the transport's [`CallError`]: [`CallError::Reject`] when the call is rejected,
    /// [`CallError::Decode`] when the reply does not decode, and [`CallError::Router`] when the
    /// Router returns an error.
    pub async fn prepared_mutate(
        &self,
        name: impl Into<String>,
        params: Vec<u8>,
        request: MutationRequest,
    ) -> Result<GqlQueryResult, CallError> {
        let name = name.into();
        self.send_mutation(request, |stamped| {
            self.transport.prepared_mutate(name, params, stamped)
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
    /// Returns the transport's [`CallError`]: [`CallError::Reject`] when the call is rejected,
    /// [`CallError::Decode`] when the reply does not decode, and [`CallError::Router`] when the
    /// Router returns an error.
    pub async fn bulk_load(&self, command: BulkLoadCommand) -> Result<BulkLoadResponse, CallError> {
        match command {
            BulkLoadCommand::Start {
                graph_name,
                request,
            } => {
                self.send_mutation(request, |stamped| {
                    self.transport.bulk_load(BulkLoadCommand::Start {
                        graph_name,
                        request: stamped,
                    })
                })
                .await
            }
            command => self.transport.bulk_load(command).await,
        }
    }

    /// Read one bounded page of durable Router bulk-load status.
    ///
    /// # Errors
    ///
    /// Returns the transport's [`CallError`]: [`CallError::Reject`] when the call is rejected,
    /// [`CallError::Decode`] when the reply does not decode, and [`CallError::Router`] when the
    /// Router returns an error.
    pub async fn bulk_load_status(
        &self,
        graph_name: Option<String>,
        job: BulkLoadJobId,
        receipt_cursor: Option<u32>,
        max_receipts: u32,
    ) -> Result<BulkLoadStatusPage, CallError> {
        self.transport
            .bulk_load_status(graph_name, job, receipt_cursor, max_receipts)
            .await
    }

    /// Register or replace named prepared operations in one atomic batch (idempotent upsert).
    /// Per-operation `metadata` is optional.
    ///
    /// # Errors
    ///
    /// Returns the transport's [`CallError`]: [`CallError::Reject`] when the call is rejected,
    /// [`CallError::Decode`] when the reply does not decode, and [`CallError::Router`] when the
    /// Router returns an error.
    pub async fn prepare(&self, operations: Vec<PreparedRegistration>) -> Result<(), CallError> {
        self.transport.prepare(operations).await
    }

    /// Remove one named prepared operation.
    ///
    /// # Errors
    ///
    /// Returns the transport's [`CallError`]: [`CallError::Reject`] when the call is rejected,
    /// [`CallError::Decode`] when the reply does not decode, and [`CallError::Router`] when the
    /// Router returns an error.
    pub async fn drop_prepared(&self, name: impl Into<String>) -> Result<(), CallError> {
        self.transport.drop_prepared(name.into()).await
    }

    /// The full prepared-operation manifest for one graph.
    ///
    /// # Errors
    ///
    /// Returns the transport's [`CallError`]: [`CallError::Reject`] when the call is rejected,
    /// [`CallError::Decode`] when the reply does not decode, and [`CallError::Router`] when the
    /// Router returns an error.
    pub async fn list_prepared(
        &self,
        graph_name: Option<String>,
    ) -> Result<PreparedManifest, CallError> {
        self.transport.list_prepared(graph_name).await
    }

    /// The caller principal of the underlying transport identity, when known.
    ///
    /// Equivalent to the canister-side `IC.MSG_CALLER()` context for debugging client calls that
    /// exercise caller-dependent prepared queries.
    ///
    /// # Errors
    ///
    /// Returns a message when the transport does not expose a caller principal.
    pub fn caller(&self) -> Result<Principal, String> {
        self.transport.caller()
    }
}

/// Connect a [`GleaphClient<NoPrepared>`] to a Router canister over the IC.
///
/// # Errors
///
/// Returns [`CallError::Reject`] when the `ic-agent` agent cannot be built or, with
/// `fetch_root_key` set, the root key cannot be fetched.
pub fn connect(options: transport::GleaphClientOptions) -> Result<GleaphClient, CallError> {
    let transport = std::sync::Arc::new(transport::IcAgentTransport::connect(options)?);
    Ok(GleaphClient::new(transport))
}

/// Wrap an arbitrary transport as a [`GleaphClient<NoPrepared>`].
pub fn create_gleaph_client(
    transport: std::sync::Arc<dyn transport::GleaphTransport>,
) -> GleaphClient {
    GleaphClient::new(transport)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn mutation_futures_are_send_for_generated_bindings() {
        fn assert_send<T: Send>(_: &T) {}
        let agent = ic_agent::Agent::builder()
            .with_url("http://127.0.0.1:4943")
            .build()
            .unwrap();
        let client = create_gleaph_client(std::sync::Arc::new(
            transport::IcAgentTransport::from_agent(agent, Principal::anonymous()),
        ));
        let request = MutationRequest {
            session: 1,
            seq: 0,
            ack_below: 0,
        };
        assert_send(&client.mutation_request());
        assert_send(&client.gql_mutate("CREATE (:Person)", request));
        assert_send(&client.prepared_mutate("increment", Vec::new(), request));
        assert_send(&client.bulk_load(BulkLoadCommand::Start {
            graph_name: None,
            request,
        }));
        assert_send(&client.mutation_status(None, request));
        assert_eq!(client.mutation_session().session(), None);
    }

    #[test]
    fn call_error_converts_wire_decode_errors() {
        let error = GqlWireDecodeError::MissingField("name".into());
        let call_error = CallError::from(error);
        assert!(matches!(call_error, CallError::Decode { message } if message.contains("name")));
    }
}
