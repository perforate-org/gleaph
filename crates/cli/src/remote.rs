//! Shared IC-agent transport for Router subcommands.
//!
//! Owns network/identity setup and the candid `Result` decode only. Subcommand logic stays in
//! the pure modules (`migration`, `load`); this module is the single place that touches the
//! agent, so the same conventions apply to every Router-facing command.

use candid::{CandidType, Decode, Encode};
use ic_agent::Agent;
use std::path::Path;

/// Mainnet API boundary URL used for the `ic` network.
pub const DEFAULT_IC_URL: &str = "https://icp-api.io";
/// Gleaph launcher gateway URL used for `local` when no icp-cli gateway is found.
pub const DEFAULT_LOCAL_URL: &str = "http://localhost:8000";

/// Resolve a Router canister id from the Account canister for a caller's account.
///
/// `account_canister` is the platform-fixed Account canister id (from `.gleaph/data/mappings/`).
/// `router_id` is the logical Router name within the account. The caller's identity (already on
/// the transport) is used by Account to authorize the resolution. Returns `Ok(None)` when the
/// Router is not yet issued (Account `NotFound`), so the caller can trigger lazy issuance.
///
/// # Errors
///
/// Returns a message when an Account query fails, the caller has no account or more than one,
/// or Account rejects the resolution with anything other than `NotFound`.
pub fn resolve_router_id(
    transport: &RemoteTransport,
    account_canister: &candid::Principal,
    router_id: &str,
) -> Result<Option<candid::Principal>, String> {
    // `resolve_my_accounts` returns `vec principal` (account ids), not text.
    let accounts: Vec<candid::Principal> = transport
        .query_plain(account_canister, "resolve_my_accounts", &())
        .map_err(|e| format!("resolve_my_accounts: {e}"))?;
    let account_id = select_account(
        &accounts
            .iter()
            .map(candid::Principal::to_text)
            .collect::<Vec<_>>(),
    )?;
    // `resolve_router` takes (principal, text): pass the account id as a principal.
    let account = candid::Principal::from_text(&account_id)
        .map_err(|e| format!("invalid account id {account_id}: {e}"))?;
    let result: Result<candid::Principal, gleaph_account::types::AccountError> = transport
        .query_args_on(
            account_canister,
            "resolve_router",
            (&account, &router_id.to_owned()),
        )
        .map_err(|e| format!("resolve_router: {e}"))?;
    match result {
        Ok(p) => Ok(Some(p)),
        Err(gleaph_account::types::AccountError::NotFound) => Ok(None),
        Err(e) => Err(format!("resolve_router: {e:?}")),
    }
}

/// Select the account id to use from the caller's account list. Errors when there is none or more
/// than one (a `--account` disambiguation flag is a later slice).
fn select_account(accounts: &[String]) -> Result<String, String> {
    match accounts {
        [] => Err("no account registered for this identity; run `gleaph network start` (auto-registers) or `gleaph signup` first".into()),
        [single] => Ok(single.clone()),
        _ => Err(format!(
            "multiple accounts ({}) registered; pass --account to disambiguate",
            accounts.len()
        )),
    }
}

/// One connected Router endpoint.
pub struct RemoteTransport {
    agent: Agent,
    canister: candid::Principal,
    runtime: tokio::runtime::Runtime,
    /// True when this connection targets the mainnet (`ic`) selector, where the standard
    /// `create_canister` management method applies and provisional methods are unavailable.
    mainnet: bool,
    /// The local network's default effective canister id (a principal within the application
    /// subnet's canister ranges), read from the `/_/topology` endpoint. Required as the
    /// effective canister id for `provisional_create_canister_with_cycles` so its response
    /// certification passes. `None` on mainnet or when the endpoint is unavailable.
    default_effective_canister_id: Option<candid::Principal>,
    /// This invocation's Router mutation session and its next sequence number, opened on the
    /// first idempotent mutation.
    mutation_session: std::cell::Cell<Option<(u64, u64)>>,
}

impl RemoteTransport {
    /// Call a management-canister method (e.g. `create_canister`, `install_code`) and decode the
    /// plain response value. The management canister is `aaaaa-aa`; it returns values directly
    /// (not wrapped in a candid `Result`), and rejections surface as IC call errors.
    ///
    /// # Errors
    ///
    /// Returns a message when the arguments cannot be encoded, the call fails or is rejected, or
    /// the response does not decode as `T`.
    pub fn management_call<T>(&self, method: &str, args: &impl CandidType) -> Result<T, String>
    where
        T: CandidType + for<'de> serde::Deserialize<'de>,
    {
        let management = candid::Principal::from_text("aaaaa-aa")
            .map_err(|e| format!("management canister id: {e}"))?;
        let encoded = Encode!(args).map_err(|error| format!("encode {method} args: {error}"))?;
        let response = self
            .block_on(
                self.agent
                    .update(&management, method)
                    .with_arg(encoded)
                    .call_and_wait(),
            )
            .map_err(|error| format!("update {method}: {error}"))?;
        Decode!(&response, T).map_err(|error| format!("decode {method} response: {error}"))
    }

    /// Call a management-canister method with an explicit effective canister ID. Management
    /// calls that target a specific canister (`install_code`, `install_chunked_code`, …) must
    /// route through that canister's effective ID, not the management canister `aaaaa-aa`.
    ///
    /// # Errors
    ///
    /// Fails as [`Self::management_call`] does.
    pub fn management_call_with_effective_canister_id<T>(
        &self,
        method: &str,
        args: &impl CandidType,
        effective_canister_id: candid::Principal,
    ) -> Result<T, String>
    where
        T: CandidType + for<'de> serde::Deserialize<'de>,
    {
        let management = candid::Principal::from_text("aaaaa-aa")
            .map_err(|e| format!("management canister id: {e}"))?;
        let encoded = Encode!(args).map_err(|error| format!("encode {method} args: {error}"))?;
        let response = self
            .block_on(
                self.agent
                    .update(&management, method)
                    .with_arg(encoded)
                    .with_effective_canister_id(effective_canister_id)
                    .call_and_wait(),
            )
            .map_err(|error| format!("update {method}: {error}"))?;
        Decode!(&response, T).map_err(|error| format!("decode {method} response: {error}"))
    }

    /// Clone the underlying agent so another canister transport can share this network/identity.
    pub fn agent(&self) -> Agent {
        self.agent.clone()
    }

    /// Whether this connection targets the mainnet (`ic`) selector, where the standard
    /// `create_canister` management method applies and provisional methods are unavailable.
    pub fn is_mainnet(&self) -> bool {
        self.mainnet
    }

    /// The local network's default effective canister id, used as the effective canister id
    /// for `provisional_create_canister_with_cycles` (see GAP-2026-08-24-006(a)).
    pub fn default_effective_canister_id(&self) -> Option<candid::Principal> {
        self.default_effective_canister_id
    }

    /// Build a transport using the same network and identity conventions as `gleaph migration`.
    ///
    /// # Errors
    ///
    /// Returns a message when the network cannot be resolved (see [`resolve_network`]), `canister`
    /// is not a principal, the identity PEM cannot be read, or the agent, runtime or root-key fetch
    /// fails.
    pub fn connect(
        canister: &str,
        network: &str,
        identity: Option<&Path>,
        fetch_root_key: bool,
        project_root: Option<&Path>,
    ) -> Result<Self, String> {
        let (url, should_fetch_root_key) = resolve_network(network, fetch_root_key, project_root)?;
        let canister = candid::Principal::from_text(canister)
            .map_err(|error| format!("invalid canister principal: {error}"))?;
        let agent = if let Some(identity) = identity {
            let identity = ic_agent::identity::Secp256k1Identity::from_pem_file(identity)
                .map_err(|error| format!("read identity {}: {error}", identity.display()))?;
            Agent::builder()
                .with_url(&url)
                .with_identity(identity)
                .build()
                .map_err(|error| format!("create IC agent: {error}"))?
        } else {
            Agent::builder()
                .with_url(&url)
                .build()
                .map_err(|error| format!("create IC agent: {error}"))?
        };
        let runtime = tokio::runtime::Runtime::new()
            .map_err(|error| format!("create async runtime: {error}"))?;
        if should_fetch_root_key {
            runtime
                .block_on(agent.fetch_root_key())
                .map_err(|error| format!("fetch IC root key: {error}"))?;
        }
        let mainnet = network == "ic";
        let default_effective_canister_id = if mainnet {
            None
        } else {
            runtime.block_on(fetch_default_effective_canister_id(&url))
        };
        Ok(Self {
            agent,
            canister,
            runtime,
            mainnet,
            default_effective_canister_id,
            mutation_session: std::cell::Cell::new(None),
        })
    }

    /// The next idempotent mutation request of this invocation: a Router mutation session is
    /// opened on first use, and requests take its sequence numbers in order. The CLI sends one
    /// at a time and has every earlier outcome when it sends the next, so each request
    /// acknowledges all before it.
    ///
    /// # Errors
    ///
    /// Returns a message when opening the mutation session fails or the Router rejects it.
    pub fn next_mutation_request(
        &self,
    ) -> Result<gleaph_graph_kernel::federation::MutationRequest, String> {
        let (session, seq) = if let Some(held) = self.mutation_session.get() {
            held
        } else {
            let session = match self
                .update_args::<u64, gleaph_graph_kernel::federation::RouterError>(
                    "open_mutation_session",
                    (),
                )? {
                Ok(session) => session,
                Err(error) => {
                    return Err(format!("Router rejected open_mutation_session: {error:?}"));
                }
            };
            (session, 0)
        };
        self.mutation_session.set(Some((session, seq + 1)));
        Ok(gleaph_graph_kernel::federation::MutationRequest {
            session,
            seq,
            ack_below: seq,
        })
    }

    pub(crate) fn block_on<T>(&self, future: impl Future<Output = T>) -> T {
        self.runtime.block_on(future)
    }

    /// Query one Router method whose arguments are a single Candid value, and decode the
    /// candid `Result<T, E>` envelope.
    ///
    /// # Errors
    ///
    /// Returns a message when the arguments cannot be encoded, the call fails or is rejected, or
    /// the response does not decode as `Result<T, E>`; the inner `Err(E)` is the canister's own
    /// error.
    pub fn query<T, E>(&self, method: &str, args: &impl CandidType) -> Result<Result<T, E>, String>
    where
        T: CandidType + for<'de> serde::Deserialize<'de>,
        E: CandidType + for<'de> serde::Deserialize<'de>,
    {
        self.query_on(&self.canister, method, args)
    }

    /// Query one method on an arbitrary canister (e.g. the Account canister) with a single
    /// Candid argument, decoding the candid `Result<T, E>` envelope.
    ///
    /// # Errors
    ///
    /// Fails as [`Self::query`] does.
    pub fn query_on<T, E>(
        &self,
        canister: &candid::Principal,
        method: &str,
        args: &impl CandidType,
    ) -> Result<Result<T, E>, String>
    where
        T: CandidType + for<'de> serde::Deserialize<'de>,
        E: CandidType + for<'de> serde::Deserialize<'de>,
    {
        let encoded = Encode!(args).map_err(|error| format!("encode {method} args: {error}"))?;
        self.query_raw_on(canister, method, encoded)
    }

    /// Query one method on an arbitrary canister that returns a plain (non-`Result`) value.
    ///
    /// # Errors
    ///
    /// Returns a message when the arguments cannot be encoded, the query fails, or the response
    /// does not decode as `T`.
    pub fn query_plain<T>(
        &self,
        canister: &candid::Principal,
        method: &str,
        args: &impl CandidType,
    ) -> Result<T, String>
    where
        T: CandidType + for<'de> serde::Deserialize<'de>,
    {
        let encoded = Encode!(args).map_err(|error| format!("encode {method} args: {error}"))?;
        let response = self
            .block_on(self.agent.query(canister, method).with_arg(encoded).call())
            .map_err(|error| format!("query {method}: {error}"))?;
        Decode!(&response, T).map_err(|error| format!("decode {method} response: {error}"))
    }

    /// Query one Router method whose arguments are multiple separate Candid values (one per
    /// tuple element), e.g. `bulk_load_status(graph, key, cursor, max_receipts)`. A tuple
    /// passed as a single `&impl CandidType` value would encode as one record argument, so
    /// multi-argument methods must use this variant.
    ///
    /// # Errors
    ///
    /// Fails as [`Self::query`] does.
    pub fn query_args<T, E>(
        &self,
        method: &str,
        args: impl candid::utils::ArgumentEncoder,
    ) -> Result<Result<T, E>, String>
    where
        T: CandidType + for<'de> serde::Deserialize<'de>,
        E: CandidType + for<'de> serde::Deserialize<'de>,
    {
        let encoded =
            candid::encode_args(args).map_err(|error| format!("encode {method} args: {error}"))?;
        self.query_raw_on(&self.canister, method, encoded)
    }

    /// Query one method on an arbitrary canister with multiple separate Candid arguments,
    /// decoding the candid `Result<T, E>` envelope. Mirrors [`Self::update_args_on`]: a tuple
    /// would encode as one record, but multi-argument canister methods need separate values.
    ///
    /// # Errors
    ///
    /// Fails as [`Self::query`] does.
    pub fn query_args_on<T, E>(
        &self,
        canister: &candid::Principal,
        method: &str,
        args: impl candid::utils::ArgumentEncoder,
    ) -> Result<Result<T, E>, String>
    where
        T: CandidType + for<'de> serde::Deserialize<'de>,
        E: CandidType + for<'de> serde::Deserialize<'de>,
    {
        let encoded =
            candid::encode_args(args).map_err(|error| format!("encode {method} args: {error}"))?;
        self.query_raw_on(canister, method, encoded)
    }

    fn query_raw_on<T, E>(
        &self,
        canister: &candid::Principal,
        method: &str,
        encoded: Vec<u8>,
    ) -> Result<Result<T, E>, String>
    where
        T: CandidType + for<'de> serde::Deserialize<'de>,
        E: CandidType + for<'de> serde::Deserialize<'de>,
    {
        let response = self
            .block_on(self.agent.query(canister, method).with_arg(encoded).call())
            .map_err(|error| format!("query {method}: {error}"))?;
        decode_result(&response, method)
    }

    /// Update one Router method whose arguments are a single Candid value, and decode the
    /// candid `Result<T, E>` envelope.
    ///
    /// # Errors
    ///
    /// Returns a message when the arguments cannot be encoded, the call fails or is rejected, or
    /// the response does not decode as `Result<T, E>`; the inner `Err(E)` is the canister's own
    /// error.
    pub fn update<T, E>(&self, method: &str, args: &impl CandidType) -> Result<Result<T, E>, String>
    where
        T: CandidType + for<'de> serde::Deserialize<'de>,
        E: CandidType + for<'de> serde::Deserialize<'de>,
    {
        let encoded = Encode!(args).map_err(|error| format!("encode {method} args: {error}"))?;
        self.update_raw_on(&self.canister, method, encoded)
    }

    /// Update one method on an arbitrary canister (e.g. the Account canister) with a single
    /// Candid argument, decoding the candid `Result<T, E>` envelope.
    ///
    /// # Errors
    ///
    /// Fails as [`Self::update`] does.
    pub fn update_on<T, E>(
        &self,
        canister: &candid::Principal,
        method: &str,
        args: &impl CandidType,
    ) -> Result<Result<T, E>, String>
    where
        T: CandidType + for<'de> serde::Deserialize<'de>,
        E: CandidType + for<'de> serde::Deserialize<'de>,
    {
        let encoded = Encode!(args).map_err(|error| format!("encode {method} args: {error}"))?;
        self.update_raw_on(canister, method, encoded)
    }

    /// Update one Router method whose arguments are multiple separate Candid values (one per
    /// tuple element), e.g. `ensure_properties(graph, names)`. See [`Self::query_args`].
    ///
    /// # Errors
    ///
    /// Fails as [`Self::update`] does.
    pub fn update_args<T, E>(
        &self,
        method: &str,
        args: impl candid::utils::ArgumentEncoder,
    ) -> Result<Result<T, E>, String>
    where
        T: CandidType + for<'de> serde::Deserialize<'de>,
        E: CandidType + for<'de> serde::Deserialize<'de>,
    {
        let encoded =
            candid::encode_args(args).map_err(|error| format!("encode {method} args: {error}"))?;
        self.update_raw_on(&self.canister, method, encoded)
    }

    fn update_raw_on<T, E>(
        &self,
        canister: &candid::Principal,
        method: &str,
        encoded: Vec<u8>,
    ) -> Result<Result<T, E>, String>
    where
        T: CandidType + for<'de> serde::Deserialize<'de>,
        E: CandidType + for<'de> serde::Deserialize<'de>,
    {
        let response = self
            .block_on(
                self.agent
                    .update(canister, method)
                    .with_arg(encoded)
                    .call_and_wait(),
            )
            .map_err(|error| format!("update {method}: {error}"))?;
        decode_result(&response, method)
    }

    /// Update one method on an arbitrary canister whose arguments are multiple separate Candid
    /// values (one per tuple element). See [`Self::query_args`].
    ///
    /// # Errors
    ///
    /// Fails as [`Self::update`] does.
    pub fn update_args_on<T, E>(
        &self,
        canister: &candid::Principal,
        method: &str,
        args: impl candid::utils::ArgumentEncoder,
    ) -> Result<Result<T, E>, String>
    where
        T: CandidType + for<'de> serde::Deserialize<'de>,
        E: CandidType + for<'de> serde::Deserialize<'de>,
    {
        let encoded =
            candid::encode_args(args).map_err(|error| format!("encode {method} args: {error}"))?;
        self.update_raw_on(canister, method, encoded)
    }
}

/// Map a network name or URL to the agent URL and whether the root key must be fetched.
///
/// `ic` uses [`DEFAULT_IC_URL`] without fetching; `local` always fetches, using the icp-cli
/// gateway when `project_root` has an `icp.yaml` and [`DEFAULT_LOCAL_URL`] otherwise; an
/// http(s) URL is used as is and requires `fetch_root_key`.
///
/// # Errors
///
/// Returns a message for a custom URL without `fetch_root_key`, and for any other name.
pub fn resolve_network(
    network: &str,
    fetch_root_key: bool,
    project_root: Option<&Path>,
) -> Result<(String, bool), String> {
    match network {
        "ic" => Ok((DEFAULT_IC_URL.to_owned(), false)),
        "local" => {
            // An icp.yaml project manages its "local" network through icp-cli, whose gateway
            // binds a dynamic port — the Gleaph launcher default below would point at a port
            // nobody listens on. Ask `icp network status` for the real endpoint; fall back to
            // the launcher default with a warning when icp cannot answer (the icp.yaml may be
            // stale, or the network may be a Gleaph-owned one after all).
            if let Some(root) = project_root
                && crate::identity::has_icp_yaml(root)
            {
                match icp_gateway_url(network) {
                    Some(url) => return Ok((url, true)),
                    None => eprintln!(
                        "warning: `icp network status {network}` reported no Api Url; \
                         falling back to {DEFAULT_LOCAL_URL}"
                    ),
                }
            }
            Ok((DEFAULT_LOCAL_URL.to_owned(), true))
        }
        url if url.starts_with("http://") || url.starts_with("https://") => {
            if !fetch_root_key {
                return Err("a custom network URL requires --fetch-root-key".to_string());
            }
            Ok((url.to_owned(), true))
        }
        other => Err(format!(
            "unknown network {other:?}; expected \"ic\", \"local\", or an http(s) URL"
        )),
    }
}

/// Resolve the gateway URL of an icp-cli-managed network by running `icp network status
/// <network>` and parsing the `Api Url:` line. icp-cli networks bind their gateway on a
/// dynamic port, so the endpoint must be read from icp-cli rather than assumed.
///
/// Returns `None` when the `icp` command is unavailable, fails, or reports no URL — callers
/// fall back to [`DEFAULT_LOCAL_URL`] with a warning (a missing/failing `icp` must not turn
/// every command into a hard error).
#[must_use]
pub fn icp_gateway_url(network: &str) -> Option<String> {
    let output = std::process::Command::new("icp")
        .args(["network", "status", network])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_icp_api_url(&String::from_utf8_lossy(&output.stdout))
}

/// Parse the `Api Url: <url>` line out of `icp network status` output (the gateway endpoint
/// icp-cli binds on a dynamic port). The trailing slash icp-cli prints is trimmed so callers
/// appending paths (e.g. `/_/topology`) do not produce a double slash (which the gateway
/// rejects with `canister_id_not_resolved`).
fn parse_icp_api_url(status_output: &str) -> Option<String> {
    status_output
        .lines()
        .map(str::trim)
        .find(|line| line.to_ascii_lowercase().starts_with("api url:"))
        .map(|line| {
            line["api url:".len()..]
                .trim()
                .trim_end_matches('/')
                .to_owned()
        })
        .filter(|url| !url.is_empty())
}

/// Fetch the local network's default effective canister id from the `/_/topology` endpoint
/// (the same source dfx's `dfx info default-effective-canister-id` uses). Returns `None` when
/// the endpoint is unavailable or the field is absent.
async fn fetch_default_effective_canister_id(url: &str) -> Option<candid::Principal> {
    #[derive(serde::Deserialize)]
    struct Topology {
        default_effective_canister_id: Option<DefaultEffectiveCanisterId>,
    }
    #[derive(serde::Deserialize)]
    struct DefaultEffectiveCanisterId {
        canister_id: String,
    }
    let body: Topology = reqwest::get(format!("{url}/_/topology"))
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let b64 = body.default_effective_canister_id?.canister_id;
    let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &b64).ok()?;
    Some(candid::Principal::from_slice(&bytes))
}

/// Decode one candid `Result<T, E>` payload, keeping the `Err` variant typed so callers can
/// distinguish domain errors (e.g. `NotFound`) from transport failures.
fn decode_result<T, E>(response: &[u8], method: &str) -> Result<Result<T, E>, String>
where
    T: CandidType + for<'de> serde::Deserialize<'de>,
    E: CandidType + for<'de> serde::Deserialize<'de>,
{
    // Decode the `Result` envelope directly. Round-tripping through `IDLArgs`/`IDLValue` is
    // lossy: it re-encodes `None` options as `opt empty` and collapses variants to their single
    // observed member, so `Decode!` can no longer match record types that contain options or
    // multi-member variants (e.g. `list_schema_migrations`).
    Decode!(response, Result<T, E>).map_err(|error| format!("decode {method} response: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gleaph_graph_kernel::entry::GraphId;
    use gleaph_graph_kernel::federation::RouterError;
    use gleaph_migration_api::{
        ListSchemaMigrationsResult, ListSchemaMigrationsResultV1, ResolvedSchemaMigrationGraph,
        SchemaMigrationChecksum, SchemaMigrationChecksumAlgorithm, SchemaMigrationGraphSelector,
        SchemaMigrationRecord, SchemaMigrationRecordState, SchemaMigrationRecordV1,
        SchemaMigrationStatementProfile,
    };

    fn sample_result() -> Result<ListSchemaMigrationsResult, RouterError> {
        Ok(ListSchemaMigrationsResult::V1(
            ListSchemaMigrationsResultV1 {
                migrations: vec![
                    SchemaMigrationRecord::V1(SchemaMigrationRecordV1 {
                        id: "000001_init".into(),
                        parent: None,
                        graph_selector: SchemaMigrationGraphSelector::Default,
                        resolved_graph: None,
                        checksum: SchemaMigrationChecksum {
                            algorithm: SchemaMigrationChecksumAlgorithm::Sha256,
                            digest: vec![7; 32],
                        },
                        actor: candid::Principal::anonymous(),
                        recorded_at: 1,
                        statement: "CREATE GRAPH TYPE Social {}".into(),
                        profile: vec![SchemaMigrationStatementProfile::CreateGraphType],
                        state: SchemaMigrationRecordState::Applied { applied_at: 2 },
                    }),
                    SchemaMigrationRecord::V1(SchemaMigrationRecordV1 {
                        id: "000002_graph".into(),
                        parent: Some("000001_init".into()),
                        graph_selector: SchemaMigrationGraphSelector::Named("social".into()),
                        resolved_graph: Some(ResolvedSchemaMigrationGraph {
                            graph_id: GraphId::from_raw(1),
                            graph_name: "social".into(),
                        }),
                        checksum: SchemaMigrationChecksum {
                            algorithm: SchemaMigrationChecksumAlgorithm::Sha256,
                            digest: vec![8; 32],
                        },
                        actor: candid::Principal::anonymous(),
                        recorded_at: 3,
                        statement: "CREATE GRAPH social TYPED Social".into(),
                        profile: vec![SchemaMigrationStatementProfile::CreateTypedGraph],
                        state: SchemaMigrationRecordState::Applied { applied_at: 4 },
                    }),
                ],
                next_start_after: None,
            },
        ))
    }

    #[test]
    fn select_account_handles_zero_one_many() {
        assert!(select_account(&[]).is_err());
        assert_eq!(select_account(&["a".into()]).unwrap(), "a");
        assert!(select_account(&["a".into(), "b".into()]).is_err());
    }

    #[test]
    fn decode_result_preserves_records_with_options_and_variants() {
        // Regression: the previous IDLArgs/IDLValue round-trip re-encoded `None` options as
        // `opt empty` and collapsed multi-member variants to their observed member, so any
        // record containing options or variants (e.g. `list_schema_migrations`) failed to
        // decode even when the payload was produced by the same candid version.
        let bytes = Encode!(&sample_result()).expect("encode result");
        let decoded = decode_result::<ListSchemaMigrationsResult, RouterError>(&bytes, "probe")
            .expect("decode");
        match decoded {
            Ok(value) => assert_eq!(value, sample_result().expect("sample")),
            Err(error) => panic!("decoded Err variant: {error:?}"),
        }
    }

    #[test]
    fn decode_result_preserves_typed_err_variant() {
        let bytes = Encode!(&Err::<ListSchemaMigrationsResult, RouterError>(
            RouterError::NotFound("social".into())
        ))
        .expect("encode err");
        let decoded = decode_result::<ListSchemaMigrationsResult, RouterError>(&bytes, "probe")
            .expect("decode");
        assert!(matches!(
            decoded,
            Err(RouterError::NotFound(name)) if name == "social"
        ));
    }

    #[test]
    fn multi_arg_encoding_emits_one_argument_per_element() {
        // Regression: `Encode!(&tuple)` encodes ONE record argument (a Rust tuple is a Candid
        // record), so multi-argument Router methods (ensure_properties, bulk_load_status) must
        // be called through `query_args`/`update_args`, which encode each tuple element as a
        // separate Candid argument.
        let tuple_bytes =
            Encode!(&("social".to_string(), vec!["user_id".to_string()])).expect("encode tuple");
        assert!(
            candid::decode_args::<(String, Vec<String>)>(&tuple_bytes).is_err(),
            "a tuple passed as one CandidType value must not decode as two arguments"
        );

        let args_bytes = candid::encode_args((&"social".to_string(), &vec!["user_id".to_string()]))
            .expect("encode args");
        let decoded = candid::decode_args::<(String, Vec<String>)>(&args_bytes).expect("decode");
        assert_eq!(decoded, ("social".to_string(), vec!["user_id".to_string()]));
    }

    #[test]
    fn property_id_vec_round_trips_through_candid() {
        use gleaph_graph_kernel::entry::PropertyId;

        // Regression: `PropertyId` derives a transparent candid type (nat32), but its serde
        // derive used to emit a newtype-struct wrapper for values inside containers, so
        // `ensure_properties`' `Result<Vec<PropertyId>, _>` response could not be decoded even
        // though the wire carried a plain `vec nat32`.
        let ids = vec![PropertyId::from_raw(1), PropertyId::from_raw(2)];
        let encoded = Encode!(&ids).expect("encode");
        let decoded = candid::Decode!(&encoded, Vec<PropertyId>).expect("decode");
        assert_eq!(decoded, ids);
    }

    #[test]
    fn parses_the_api_url_line_from_icp_network_status() {
        // Real `icp network status local` shape: the gateway URL on the first line (icp-cli
        // binds a dynamic port), followed by unrelated lines.
        let output = "Api Url: http://localhost:32768/\n\
                      Gateway Url: http://localhost:32768/\n\
                      Root Key: 308182…\n\
                      Candid UI Principal: 4mc4g-43777-77775-aaaaa-cai\n";
        assert_eq!(
            parse_icp_api_url(output).as_deref(),
            // The trailing slash icp-cli prints is trimmed: callers append paths like
            // `/_/topology`, and `…:32770//_/topology` is rejected by the gateway.
            Some("http://localhost:32768")
        );
    }

    #[test]
    fn api_url_parse_is_tolerant_of_case_and_surrounding_whitespace() {
        assert_eq!(
            parse_icp_api_url("  API URL:   http://localhost:4321/  \n").as_deref(),
            Some("http://localhost:4321")
        );
        assert_eq!(
            parse_icp_api_url("Gateway Url: http://localhost:4321/\n"),
            None
        );
        assert_eq!(parse_icp_api_url(""), None);
        assert_eq!(
            parse_icp_api_url("Api Url:   \n"),
            None,
            "empty URL is absent"
        );
    }

    #[test]
    fn local_without_icp_yaml_keeps_the_launcher_default_without_spawning_icp() {
        // No project root / no icp.yaml: the Gleaph launcher default applies and the `icp`
        // subprocess is never consulted (hermetic test).
        let (url, fetch) = resolve_network("local", false, None).expect("local");
        assert_eq!(url, DEFAULT_LOCAL_URL);
        assert!(fetch);

        let root = std::env::temp_dir().join("gleaph-remote-no-icp-yaml");
        let _ = std::fs::create_dir_all(&root);
        let (url, fetch) = resolve_network("local", false, Some(&root)).expect("local");
        assert_eq!(url, DEFAULT_LOCAL_URL);
        assert!(fetch);

        let (url, fetch) =
            resolve_network("ic", false, Some(Path::new("/nonexistent"))).expect("ic");
        assert_eq!(url, DEFAULT_IC_URL);
        assert!(!fetch);
    }
}
