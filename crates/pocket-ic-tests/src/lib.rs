//! Shared helpers for PocketIC federation tests.

#![expect(
    clippy::expect_used,
    reason = "test helpers report a failure by panicking, as the test itself would"
)]
#![expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::default_trait_access,
    clippy::duration_suboptimal_units,
    clippy::exhaustive_structs,
    clippy::fn_params_excessive_bools,
    clippy::format_collect,
    clippy::indexing_slicing,
    clippy::missing_panics_doc,
    clippy::needless_pass_by_value,
    clippy::single_match_else,
    clippy::struct_excessive_bools,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![expect(
    clippy::must_use_candidate,
    reason = "the helpers drive a PocketIC instance through `&PocketIc`, a side effect clippy cannot \
              see, and tests call many of them only for that effect"
)]

use candid::{CandidType, Decode, Deserialize, Encode, Principal};

use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::federation::{GlobalVertexId, RouterError, ShardId};
use gleaph_graph_kernel::plan_exec::{GqlQueryResult, ReadMode};
use gleaph_graph_kernel::provisioning::LogicalResource;
use gleaph_graph_kernel::provisioning::wire::ProvisionableResource;
use gleaph_graph_kernel::vector_index::{VectorMetric, VertexEmbeddingProjectionOutcome};
use gleaph_provision::canister::init::ProvisionInitArgs;
use gleaph_provision::types::{DeploymentGrantScope, UpsertDeploymentGrantArgs};
use gleaph_router::RouterInitArgs;
use gleaph_router::types::{
    AdminAttachIndexShardArgs, AdminAttachVectorIndexShardArgs, AtomicInsertRequest,
    AtomicInsertResponse, BulkLoadCommand, BulkLoadResponse, BulkLoadStatusPage,
    ProvisionGraphArgs, RegisterGraphArgs, RegisterGraphShard, SetVectorIndexTargetArgs,
    VectorIndexInfo,
};
use pocket_ic::{PocketIc, PocketIcBuilder};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

mod run_scope;

/// PocketIC instance using a server binary compatible with the `pocket-ic` crate version.
///
/// `POCKET_IC_BIN` may override the build-managed `.pocket-ic/pocket-ic` when it reports
/// `pocket-ic-server {version}` matching [`env!("POCKET_IC_VERSION")`]. A stale override
/// (for example an older install on `PATH`) is ignored with a warning.
pub fn new_pocket_ic() -> PocketIc {
    pocket_ic_builder().with_application_subnet().build()
}

/// The builder every instance in this suite starts from: an instance on the run's shared server
/// (see [`run_scope`]), started from the version-checked server binary.
fn pocket_ic_builder() -> PocketIcBuilder {
    PocketIcBuilder::new().with_server_url(run_scope::server_url(resolve_pocket_ic_server_binary))
}

fn resolve_pocket_ic_server_binary() -> PathBuf {
    const BUILD_BIN: &str = env!("POCKET_IC_BIN");
    const EXPECTED_VERSION: &str = env!("POCKET_IC_VERSION");
    let build_bin = PathBuf::from(BUILD_BIN);

    if let Some(override_path) = std::env::var_os("POCKET_IC_BIN") {
        let path = PathBuf::from(override_path);
        if path == build_bin {
            return build_bin;
        }
        match validate_pocket_ic_server_binary(&path, EXPECTED_VERSION) {
            Ok(()) => return path,
            Err(reason) => eprintln!(
                "warning: ignoring POCKET_IC_BIN={} ({}); using {}",
                path.display(),
                reason,
                build_bin.display()
            ),
        }
    }

    build_bin
}

fn validate_pocket_ic_server_binary(path: &Path, version: &str) -> Result<(), String> {
    let output = Command::new(path)
        .arg("--version")
        .output()
        .map_err(|e| format!("run --version: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "pocket-ic --version failed: status {}; stderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let line = String::from_utf8_lossy(&output.stdout);
    let line = line.trim_end();
    let expected = format!("pocket-ic-server {version}");
    if line == expected {
        return Ok(());
    }
    if line.starts_with("pocket-ic-server ")
        && line
            .strip_prefix("pocket-ic-server ")
            .is_some_and(|v| v == version || v.starts_with(&format!("{version}.")))
    {
        return Ok(());
    }
    Err(format!("expected pocket-ic-server {version}, got {line:?}"))
}

/// Logical graph name the single- and two-shard fixtures register.
pub const GRAPH_NAME: &str = "gleaph.pocket_ic";
/// Logical graph name of the home graph in the two-graph fixtures.
pub const GRAPH_HOME_NAME: &str = "tenant_a";
/// Logical graph name of the remote graph in the two-graph fixtures.
pub const GRAPH_REMOTE_NAME: &str = "tenant_b";
/// Shard of `graph_source`; also the only shard of each one-shard logical graph.
pub const SOURCE_SHARD: ShardId = ShardId::new(0);
/// Second shard of the two-shard fixture, held by `graph_dest`.
pub const DEST_SHARD: ShardId = ShardId::new(1);

/// A Router, its index canisters and up to two graph shards on one PocketIC instance.
///
/// Every canister id is that of an installed canister except where a fixture says otherwise:
/// an unused graph slot is `Principal::anonymous()`.
pub struct FederationEnv {
    /// The instance every canister of this environment runs on.
    pub pic: PocketIc,
    /// Router issuing principal: the bootstrap admin and owner of every fixture graph.
    pub admin: Principal,
    /// The Router canister.
    pub router: Principal,
    /// Property-index canister of the source (or only) shard.
    pub index: Principal,
    /// Second federation index canister when one exists; equals `index` for
    /// single-index topologies. Lets upgrade tests reach every index canister.
    pub index_dest: Principal,
    /// Graph canister of `SOURCE_SHARD`, or of the home graph in the two-graph fixture.
    pub graph_source: Principal,
    /// Graph canister of `DEST_SHARD`, or of the remote graph in the two-graph fixture;
    /// `Principal::anonymous()` when the fixture has one shard.
    pub graph_dest: Principal,
}

/// The principals of a [`FederationEnv`]: what an install hands back and a state snapshot stores.
#[derive(CandidType, Deserialize, Clone, Copy)]
struct FederationIds {
    admin: Principal,
    router: Principal,
    index: Principal,
    index_dest: Principal,
    graph_source: Principal,
    graph_dest: Principal,
}

impl FederationEnv {
    fn from_ids(pic: PocketIc, ids: FederationIds) -> Self {
        let FederationIds {
            admin,
            router,
            index,
            index_dest,
            graph_source,
            graph_dest,
        } = ids;
        Self {
            pic,
            admin,
            router,
            index,
            index_dest,
            graph_source,
            graph_dest,
        }
    }
}

/// The federation topologies most tests start from. Each is installed once per run and every
/// test mounts its own copy of the resulting state (see [`run_scope`]).
#[derive(Clone, Copy)]
enum FederationFixture {
    SingleShard,
    TwoShard,
    TwoGraph,
}

impl FederationFixture {
    fn snapshot_name(self) -> &'static str {
        match self {
            Self::SingleShard => "single-shard",
            Self::TwoShard => "two-shard",
            Self::TwoGraph => "two-graph",
        }
    }

    fn install(self, pic: &PocketIc) -> FederationIds {
        match self {
            Self::SingleShard => install_single_shard_federation_on(pic, BTreeSet::new()),
            Self::TwoShard => install_two_shard_federation_on(pic),
            Self::TwoGraph => install_two_graph_federation_on(pic),
        }
    }

    fn mount(self) -> FederationEnv {
        let (pic, ids) =
            run_scope::mount_snapshot(pocket_ic_builder, self.snapshot_name(), |pic| {
                self.install(pic)
            });
        let env = FederationEnv::from_ids(pic, ids);
        env.compile_canister_modules();
        env
    }
}

impl FederationEnv {
    /// Run one query on every canister so the instance compiles its module now.
    ///
    /// A mounted snapshot carries canister state but no compiled modules (PocketIC compiles per
    /// instance), so without this a canister compiles on its first call. When that first call is
    /// a Router composite query reaching a shard or index, the compile time counts against the
    /// composite query's wall-clock limit and the test fails with `QueryTimeLimitExceeded`. A
    /// freshly installed canister is compiled by its install; this restores that. The replies are
    /// not inspected: a guard rejection or an argument decode trap is still an execution.
    fn compile_canister_modules(&self) {
        let graphs = [self.graph_source, self.graph_dest];
        let indexes = [self.index, self.index_dest];
        let calls = std::iter::once((self.router, "whoami"))
            .chain(graphs.map(|graph| (graph, "index_sync_status")))
            .chain(indexes.map(|index| (index, "lookup_equal")));
        let mut compiled = BTreeSet::new();
        for (canister, method) in calls {
            if canister != Principal::anonymous() && compiled.insert(canister) {
                let _ = self.pic.query_call(
                    canister,
                    self.router,
                    method,
                    Encode!().expect("encode ()"),
                );
            }
        }
    }
}

/// The `provision_graph` arguments for a single graph shard under the grant model.
///
/// The Router issues under its own principal as the deployment; the owner and caller are the admin. The text-install knobs are named at their ignored values on purpose: a struct literal does not
/// pick up `#[serde(default)]`, so a knob added to `ProvisionGraphArgs` has to be answered here once rather
/// than in every test that provisions a graph - which is how `adr0035_router_outbound_accept_envelope`
/// stopped compiling for the whole crate when plans 0331/0343 added two of them.
pub fn graph_shard_provision_args(
    administrator: Principal,
    graph_name: &str,
) -> ProvisionGraphArgs {
    ProvisionGraphArgs {
        graph_name: graph_name.to_owned(),
        requested_resources: vec![ProvisionableResource {
            logical_resource: LogicalResource::GraphShard(ShardId::new(0)),
        }],
        authorized_caller: administrator,
        owner: administrator,
        admins: BTreeSet::new(),
        text_analyzer_id: 0,
        text_kinds: Vec::new(),
        text_positions: Default::default(),
        text_language: Default::default(),
        text_stop_words: Default::default(),
        text_document_limit: Default::default(),
    }
}

/// Two one-shard logical graphs (home and remote), each with its own index canister.
pub struct TwoGraphTwoIndexEnv {
    /// The instance every canister of this environment runs on.
    pub pic: PocketIc,
    /// Router issuing principal and owner of both graphs.
    pub admin: Principal,
    /// The Router canister.
    pub router: Principal,
    /// Index canister of the home graph's shard.
    pub index_home: Principal,
    /// Index canister of the remote graph's shard.
    pub index_remote: Principal,
    /// Graph canister of the home graph (`GRAPH_HOME_NAME`).
    pub graph_home: Principal,
    /// Graph canister of the remote graph (`GRAPH_REMOTE_NAME`).
    pub graph_remote: Principal,
}

/// Candid init arguments of the graph canister, mirroring the canister's own type.
#[derive(CandidType, serde::Deserialize)]
pub struct GraphInitArgs {
    /// Logical graph this shard belongs to.
    pub logical_graph_name: Option<String>,
    /// Router to federate with; required together with `shard_id`.
    pub router_canister: Option<Principal>,
    /// This canister's shard ordinal within its logical graph.
    pub shard_id: Option<ShardId>,
    /// Index canister the shard sends its postings to; passed at install because init cannot call.
    pub index_canister: Option<Principal>,
}

/// Candid init arguments of the property-index canister.
#[derive(CandidType)]
pub struct IndexInitArgs {
    /// The only Router the index canister accepts calls from.
    pub router_canister: Principal,
}

/// Reply of the graph canister's `e2e_insert_vertex*` hooks.
#[derive(CandidType, Clone, Debug, serde::Deserialize)]
pub struct E2eInsertVertexResult {
    /// Vertex id within the shard that inserted it.
    pub local_vertex_id: u32,
    /// Graph-wide id of the same vertex (shard plus local id).
    pub global_vertex_id: GlobalVertexId,
}

/// Arguments of the graph canister's `e2e_insert_directed_edge` hook.
#[derive(CandidType, Clone, Debug, serde::Deserialize)]
pub struct E2eInsertDirectedEdgeArgs {
    /// Shard-local id of the edge's source vertex.
    pub source_local_vertex_id: u32,
    /// Shard-local id of the edge's target vertex.
    pub target_local_vertex_id: u32,
}

/// Arguments of the graph canister's `e2e_insert_vertex_with_label` hook.
#[derive(CandidType, Clone, Debug)]
pub struct E2eInsertVertexWithLabelArgs {
    /// Raw vertex label id, as [`ensure_vertex_label`] returns it.
    pub label_id: u16,
}

/// Arguments of the graph canister's `e2e_insert_directed_edge_with_label` hook.
#[derive(CandidType, Clone, Debug)]
pub struct E2eInsertDirectedEdgeWithLabelArgs {
    /// Shard-local id of the edge's source vertex.
    pub source_local_vertex_id: u32,
    /// Shard-local id of the edge's target vertex.
    pub target_local_vertex_id: u32,
    /// Raw edge label id, as [`ensure_edge_label`] returns it.
    pub edge_label_id: u16,
}

/// Arguments of the graph canister's `e2e_insert_directed_edge_with_inline_property` hook.
#[derive(CandidType, Clone, Debug)]
pub struct E2eInsertDirectedEdgeWithInlinePropertyArgs {
    /// Shard-local id of the edge's source vertex.
    pub source_local_vertex_id: u32,
    /// Shard-local id of the edge's target vertex.
    pub target_local_vertex_id: u32,
    /// Raw edge label id, as [`ensure_edge_label`] returns it.
    pub edge_label_id: u16,
    /// Encoded inline property payload, stored on the edge as given.
    pub inline_property_bytes: Vec<u8>,
    /// Inline property profile of the edge label, which the Router supplies in production.
    pub inline_property_profile: gleaph_graph_kernel::entry::EdgeInlinePropertyProfile,
}

/// Arguments of the graph canister's `e2e_insert_vertex_with_property` hook.
#[derive(CandidType, Clone, Debug)]
pub struct E2eInsertVertexWithPropertyArgs {
    /// Raw property id, as [`ensure_property`] returns it.
    pub property_id: u32,
    /// Integer value stored under `property_id`.
    pub value: i64,
}

/// Arguments of the graph canister's `e2e_insert_vertex_with_two_properties` hook.
#[derive(CandidType, Clone, Debug)]
pub struct E2eInsertVertexWithTwoPropertiesArgs {
    /// Raw id of the first property.
    pub property_a: u32,
    /// Integer value stored under `property_a`.
    pub value_a: i64,
    /// Raw id of the second property.
    pub property_b: u32,
    /// Integer value stored under `property_b`.
    pub value_b: i64,
}
/// Arguments of the graph canister's `e2e_insert_vertex_with_label_and_property` hook.
#[derive(CandidType, Clone, Debug)]
pub struct E2eInsertVertexWithLabelAndPropertyArgs {
    /// Raw vertex label id, as [`ensure_vertex_label`] returns it.
    pub label_id: u16,
    /// Raw property id, as [`ensure_property`] returns it.
    pub property_id: u32,
    /// Integer value stored under `property_id`.
    pub value: i64,
}
/// Arguments of the graph canister's `e2e_insert_vertex_with_label_and_text_property` hook.
#[derive(CandidType, Clone, Debug)]
pub struct E2eInsertVertexWithLabelAndTextPropertyArgs {
    /// Raw vertex label id, as [`ensure_vertex_label`] returns it.
    pub label_id: u16,
    /// Raw property id, as [`ensure_property`] returns it.
    pub property_id: u32,
    /// Text value stored under `property_id`.
    pub value: String,
}
/// Arguments of the graph canister's `e2e_insert_vertex_with_label_and_two_properties` hook.
#[derive(CandidType, Clone, Debug)]
pub struct E2eInsertVertexWithLabelAndTwoPropertiesArgs {
    /// Raw vertex label id, as [`ensure_vertex_label`] returns it.
    pub label_id: u16,
    /// Raw id of the first property.
    pub property_a: u32,
    /// Integer value stored under `property_a`.
    pub value_a: i64,
    /// Raw id of the second property.
    pub property_b: u32,
    /// Integer value stored under `property_b`.
    pub value_b: i64,
}

/// Arguments of the graph canister's `e2e_set_vertex_property` hook.
#[derive(CandidType, Clone, Debug)]
pub struct E2eSetVertexPropertyArgs {
    /// Shard-local id of an existing vertex.
    pub local_vertex_id: u32,
    /// Raw property id, as [`ensure_property`] returns it.
    pub property_id: u32,
    /// Integer value that replaces the vertex's value under `property_id`.
    pub value: i64,
}

/// Arguments of the graph canister's `e2e_set_vertex_record` hook.
#[derive(CandidType, Clone, Debug)]
pub struct E2eSetVertexRecordArgs {
    /// Shard-local id of an existing vertex.
    pub local_vertex_id: u32,
    /// Raw property id the record is stored under.
    pub property_id: u32,
    /// Record fields stored verbatim under `property_id`, replacing the old value.
    pub record: Vec<(String, E2eRecordFieldValue)>,
}

/// Rewrites the record stored under `property_id` on an existing vertex, exercising the
/// production index-maintenance dispatch for nested record leaves.
pub fn e2e_set_vertex_record(
    env: &FederationEnv,
    graph: Principal,
    local_vertex_id: u32,
    property_id: u32,
    record: Vec<(String, E2eRecordFieldValue)>,
) {
    let _: () = update_as_router(
        env,
        graph,
        "e2e_set_vertex_record",
        E2eSetVertexRecordArgs {
            local_vertex_id,
            property_id,
            record,
        },
    );
}

/// Arguments of the graph canister's `e2e_insert_directed_edge_with_property` hook.
#[derive(CandidType, Clone, Debug)]
pub struct E2eInsertDirectedEdgeWithPropertyArgs {
    /// Shard-local id of the edge's source vertex.
    pub source_local_vertex_id: u32,
    /// Shard-local id of the edge's target vertex.
    pub target_local_vertex_id: u32,
    /// Raw edge label id, as [`ensure_edge_label`] returns it.
    pub edge_label_id: u16,
    /// Raw property id, as [`ensure_property`] returns it.
    pub property_id: u32,
    /// Integer value stored on the edge under `property_id`.
    pub value: i64,
}

/// Arguments of the graph canister's `e2e_enqueue_forward_compaction` hook.
#[derive(CandidType, Clone, Debug)]
pub struct E2eEnqueueForwardCompactionArgs {
    /// Shard-local id of the vertex whose forward edge span is compacted.
    pub local_vertex_id: u32,
}

/// Arguments of the graph canister's `e2e_set_edge_property` hook.
#[derive(CandidType, Clone, Debug)]
pub struct E2eSetEdgePropertyArgs {
    /// Shard-local id of the existing edge's source vertex.
    pub source_local_vertex_id: u32,
    /// Shard-local id of the existing edge's target vertex.
    pub target_local_vertex_id: u32,
    /// Raw property id, as [`ensure_property`] returns it.
    pub property_id: u32,
    /// Integer value stored in the edge's property sidecar under `property_id`.
    pub value: i64,
}

/// Arguments of the graph canister's `e2e_delete_directed_edge_with_property` hook.
#[derive(CandidType, Clone, Debug)]
pub struct E2eDeleteDirectedEdgeArgs {
    /// Shard-local id of the edge's source vertex.
    pub source_local_vertex_id: u32,
    /// Shard-local id of the edge's target vertex.
    pub target_local_vertex_id: u32,
}

/// Arguments of the graph canister's `e2e_reverse_resolved_edge_property` query.
#[derive(CandidType, Clone, Debug)]
pub struct E2eReverseResolvedEdgePropertyArgs {
    /// Shard-local id of the edge's source vertex.
    pub source_local_vertex_id: u32,
    /// Shard-local id of the edge's target vertex, whose in-edges are searched.
    pub target_local_vertex_id: u32,
    /// Raw id of the integer edge property to read.
    pub property_id: u32,
}

/// Arguments of the graph canister's `e2e_insert_undirected_edge_with_property` hook.
#[derive(CandidType, Clone, Debug)]
pub struct E2eInsertUndirectedEdgeWithPropertyArgs {
    /// Shard-local id of one endpoint.
    pub source_local_vertex_id: u32,
    /// Shard-local id of the other endpoint.
    pub target_local_vertex_id: u32,
    /// Raw edge label id, as [`ensure_edge_label`] returns it.
    pub edge_label_id: u16,
    /// Raw property id, as [`ensure_property`] returns it.
    pub property_id: u32,
    /// Integer value stored on the edge under `property_id`.
    pub value: i64,
}

/// A canister wasm that `build.rs` builds and post-processes for this suite.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CanisterWasm {
    /// The Router canister (`gleaph-router`), built with its PocketIC E2E hooks.
    Router,
    /// The federated property-index canister (`gleaph-graph-index`).
    Index,
    /// The graph shard canister (`gleaph-graph`), built with its PocketIC E2E hooks.
    Graph,
    /// The federated vector canister that owns embedding bytes (`gleaph-vector-canister`), built
    /// with its PocketIC E2E hooks.
    VectorIndex,
    /// The Provision canister (`gleaph-provision`), which owns provisioning jobs and receipts.
    Provision,
    /// The Account canister (`gleaph-account`), which owns developer registration and the
    /// account-to-Router mapping.
    Account,
}

impl CanisterWasm {
    /// The artifact path `build.rs` recorded when this crate was compiled, or `None` when the
    /// build skipped the federation wasm (`POCKET_IC_SKIP_FEDERATION_WASM=1`).
    ///
    /// Read at compile time so the path reaches the test whichever runner starts the binary;
    /// `cargo:rustc-env` values exist only in the compiler's environment, not the test's.
    pub fn built_path(self) -> Option<&'static Path> {
        let path = match self {
            Self::Router => option_env!("ROUTER_WASM"),
            Self::Index => option_env!("INDEX_WASM"),
            Self::Graph => option_env!("GRAPH_WASM"),
            Self::VectorIndex => option_env!("VECTOR_INDEX_WASM"),
            Self::Provision => option_env!("PROVISION_WASM"),
            Self::Account => option_env!("ACCOUNT_WASM"),
        };
        path.map(Path::new)
    }
}

/// The module bytes of `wasm`, read from the path `build.rs` recorded.
///
/// Panics when the build skipped the wasm or the file cannot be read.
pub fn wasm_bytes(wasm: CanisterWasm) -> Vec<u8> {
    let path = wasm.built_path().unwrap_or_else(|| {
        panic!(
            "build.rs built no {wasm:?} wasm (it skips them under POCKET_IC_SKIP_FEDERATION_WASM=1)"
        )
    });
    std::fs::read(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn create_funded_canister(pic: &PocketIc) -> Principal {
    let id = pic.create_canister();
    pic.add_cycles(id, 2_000_000_000_000);
    id
}

#[derive(CandidType)]
struct VectorCanisterInitArgs {
    router_canister: Principal,
    definition_map_seed: u64,
    subject_map_seed: u64,
}

/// Install a derived vector canister (`gleaph-vector-canister`) authorized for `router`.
/// Used by the vector-index activation + attach coverage.
pub fn install_vector_canister(pic: &PocketIc, router: Principal) -> Principal {
    let vector = create_funded_canister(pic);
    pic.install_canister(
        vector,
        wasm_bytes(CanisterWasm::VectorIndex),
        Encode!(&VectorCanisterInitArgs {
            router_canister: router,
            definition_map_seed: 0x6a09_e667_f3bc_c909,
            subject_map_seed: 0xbb67_ae85_84ca_a73b,
        })
        .expect("encode vector init"),
        None,
    );
    vector
}

/// Install the Provision canister with the given governance authority, then seed deployment
/// grants for `granted_issuers` via `upsert_deployment_grant` (governance-only ingress).
pub fn install_provision_canister(
    pic: &PocketIc,
    governance: Principal,
    granted_issuers: &[Principal],
) -> Principal {
    let grants: Vec<_> = granted_issuers
        .iter()
        .map(|issuer| (*issuer, DeploymentGrantScope::OwnDeployment))
        .collect();
    install_provision_canister_with_scopes(pic, governance, &grants)
}

/// Install Provision and seed each `(issuer, scope)` grant. Account E2E tests pass the Account
/// canister as `Relay`; every other caller uses [`install_provision_canister`] (own deployment).
pub fn install_provision_canister_with_scopes(
    pic: &PocketIc,
    governance: Principal,
    grants: &[(Principal, DeploymentGrantScope)],
) -> Principal {
    let provision = create_funded_canister(pic);
    pic.install_canister(
        provision,
        wasm_bytes(CanisterWasm::Provision),
        Encode!(&ProvisionInitArgs {
            governance_principal: governance,
        })
        .expect("encode provision init"),
        None,
    );
    // Unit-style PocketIC fixtures exercise protocol behavior, not payment. Production keeps the
    // ServiceConfig default `require_prepaid_admission = true`; dedicated funding tests opt back in.
    pic.update_call(
        provision,
        governance,
        "admin_set_service_config",
        Encode!(&gleaph_provision::types::ServiceConfig {
            version: 2,
            require_prepaid_admission: false,
            ..gleaph_provision::types::ServiceConfig::default()
        })
        .expect("encode service config"),
    )
    .expect("disable paid admission for fixture");
    for (issuer, scope) in grants {
        pic.update_call(
            provision,
            governance,
            "upsert_deployment_grant",
            Encode!(&UpsertDeploymentGrantArgs {
                scope: *scope,
                issuer: *issuer,
            })
            .expect("encode upsert args"),
        )
        .expect("seed deployment grant");
    }
    provision
}

/// Install the Account canister.
pub fn install_account_canister(pic: &PocketIc) -> Principal {
    let account = create_funded_canister(pic);
    pic.install_canister(
        account,
        wasm_bytes(CanisterWasm::Account),
        Encode!(&()).expect("encode account init"),
        None,
    );
    account
}

/// Router + index only (no graph WASM). Used for placement smoke tests.
pub fn install_router_and_index() -> FederationEnv {
    let pic = new_pocket_ic();
    let admin = Principal::from_slice(&[0xAB; 29]);

    let router = create_funded_canister(&pic);
    pic.install_canister(
        router,
        wasm_bytes(CanisterWasm::Router),
        Encode!(&RouterInitArgs {
            issuing_principal: admin,
            initial_admins: vec![],
            provision_canister: None
        })
        .expect("encode router init"),
        None,
    );

    let index = create_funded_canister(&pic);
    pic.install_canister(
        index,
        wasm_bytes(CanisterWasm::Index),
        Encode!(&IndexInitArgs {
            router_canister: router,
        })
        .expect("encode index init"),
        None,
    );

    FederationEnv {
        pic,
        admin,
        router,
        index_dest: index,
        index,
        graph_source: Principal::anonymous(),
        graph_dest: Principal::anonymous(),
    }
}

/// Router, two index canisters and two graph shards of one logical graph.
pub fn install_federation() -> FederationEnv {
    FederationFixture::TwoShard.mount()
}

fn install_two_shard_federation_on(pic: &PocketIc) -> FederationIds {
    let admin = Principal::from_slice(&[0xAB; 29]);

    let router = create_funded_canister(pic);
    pic.install_canister(
        router,
        wasm_bytes(CanisterWasm::Router),
        Encode!(&RouterInitArgs {
            issuing_principal: admin,
            initial_admins: vec![],
            provision_canister: None
        })
        .expect("encode router init"),
        None,
    );

    let index_source = create_funded_canister(pic);
    let index_dest = create_funded_canister(pic);
    for index in [index_source, index_dest] {
        pic.install_canister(
            index,
            wasm_bytes(CanisterWasm::Index),
            Encode!(&IndexInitArgs {
                router_canister: router,
            })
            .expect("encode index init"),
            None,
        );
    }

    let graph_source = create_funded_canister(pic);
    let graph_dest = create_funded_canister(pic);

    register_graph_and_shards(
        pic,
        admin,
        router,
        index_source,
        index_dest,
        graph_source,
        graph_dest,
    );

    // Install each shard's graph canister with complete, validated federation routing.
    // Two shards of the same logical graph keep their distinct shard ordinals (0 and 1).
    for (graph, shard, index) in [
        (graph_source, SOURCE_SHARD, index_source),
        (graph_dest, DEST_SHARD, index_dest),
    ] {
        pic.install_canister(
            graph,
            wasm_bytes(CanisterWasm::Graph),
            Encode!(&GraphInitArgs {
                logical_graph_name: Some(GRAPH_NAME.into()),
                router_canister: Some(router),
                shard_id: Some(shard),
                index_canister: Some(index),
            })
            .expect("encode graph init"),
            None,
        );
    }

    FederationIds {
        admin,
        router,
        index_dest,
        index: index_source,
        graph_source,
        graph_dest,
    }
}

/// Two logical graphs (home + remote), one shard each — ADR 0011 remote `USE` / HOME e2e.
pub fn install_two_graph_federation() -> FederationEnv {
    FederationFixture::TwoGraph.mount()
}

fn install_two_graph_federation_on(pic: &PocketIc) -> FederationIds {
    let admin = Principal::from_slice(&[0xAB; 29]);

    let router = create_funded_canister(pic);
    pic.install_canister(
        router,
        wasm_bytes(CanisterWasm::Router),
        Encode!(&RouterInitArgs {
            issuing_principal: admin,
            initial_admins: vec![],
            provision_canister: None
        })
        .expect("encode router init"),
        None,
    );

    let index_home = create_funded_canister(pic);
    let index_remote = create_funded_canister(pic);
    for index in [index_home, index_remote] {
        pic.install_canister(
            index,
            wasm_bytes(CanisterWasm::Index),
            Encode!(&IndexInitArgs {
                router_canister: router,
            })
            .expect("encode index init"),
            None,
        );
    }

    let graph_source = create_funded_canister(pic);
    let graph_dest = create_funded_canister(pic);

    register_two_graphs_and_shards(
        pic,
        admin,
        router,
        index_home,
        index_remote,
        graph_source,
        graph_dest,
    );

    // Install each logical graph's single shard with complete, validated federation routing.
    // Shard ordinals are graph-local: each one-shard logical graph owns shard 0.
    for (graph, graph_name, index) in [
        (graph_source, GRAPH_HOME_NAME, index_home),
        (graph_dest, GRAPH_REMOTE_NAME, index_remote),
    ] {
        pic.install_canister(
            graph,
            wasm_bytes(CanisterWasm::Graph),
            Encode!(&GraphInitArgs {
                logical_graph_name: Some(graph_name.into()),
                router_canister: Some(router),
                shard_id: Some(SOURCE_SHARD),
                index_canister: Some(index),
            })
            .expect("encode graph init"),
            None,
        );
    }

    FederationIds {
        admin,
        router,
        index_dest: index_home,
        index: index_home,
        graph_source,
        graph_dest,
    }
}

/// Router + index + one federated graph shard (standalone dispatch policy).
pub fn install_single_shard_federation() -> FederationEnv {
    FederationFixture::SingleShard.mount()
}

/// Router + index + one federated graph shard, with `graph_scoped_callers` added to
/// the graph's `admins` set so those default-Executor principals can execute
/// administrator-registered prepared queries scoped to this graph. The callers are
/// **not** Router admins/owners, so general ad-hoc `gql_query` remains forbidden for them.
pub fn install_single_shard_federation_with_graph_admins(
    graph_admins: BTreeSet<Principal>,
) -> FederationEnv {
    let pic = new_pocket_ic();
    let ids = install_single_shard_federation_on(&pic, graph_admins);
    FederationEnv::from_ids(pic, ids)
}

fn install_single_shard_federation_on(
    pic: &PocketIc,
    graph_admins: BTreeSet<Principal>,
) -> FederationIds {
    let admin = Principal::from_slice(&[0xAB; 29]);

    let router = create_funded_canister(pic);
    pic.install_canister(
        router,
        wasm_bytes(CanisterWasm::Router),
        Encode!(&RouterInitArgs {
            issuing_principal: admin,
            initial_admins: vec![],
            provision_canister: None
        })
        .expect("encode router init"),
        None,
    );

    let index = create_funded_canister(pic);
    pic.install_canister(
        index,
        wasm_bytes(CanisterWasm::Index),
        Encode!(&IndexInitArgs {
            router_canister: router,
        })
        .expect("encode index init"),
        None,
    );

    let graph_source = create_funded_canister(pic);
    register_graph_single_shard_with_admins(
        pic,
        admin,
        router,
        index,
        graph_source,
        SOURCE_SHARD,
        graph_admins,
    );

    pic.install_canister(
        graph_source,
        wasm_bytes(CanisterWasm::Graph),
        Encode!(&GraphInitArgs {
            logical_graph_name: Some(GRAPH_NAME.into()),
            router_canister: Some(router),
            shard_id: Some(SOURCE_SHARD),
            index_canister: Some(index),
        })
        .expect("encode graph init"),
        None,
    );

    FederationIds {
        admin,
        router,
        index_dest: index,
        index,
        graph_source,
        graph_dest: Principal::anonymous(),
    }
}

/// Phase 1 of the provision-wired single-shard stack: PocketIC instance, admin, Provision
/// canister, Router BORN wired to it (ADR 0035 issuance active), and the shard's property-index
/// canister. Graph registration deliberately happens in
/// [`finish_provision_wired_single_shard_federation`]: a provision-wired router rejects
/// `register_graph` until a release is ACTIVE on Provision, so tests must publish + activate
/// their release between the two phases.
pub struct ProvisionWiredRouterEnv {
    /// The instance every canister of this environment runs on.
    pub pic: PocketIc,
    /// Governance principal of Provision and issuing principal of the Router.
    pub admin: Principal,
    /// The Router, installed wired to `provision`.
    pub router: Principal,
    /// Property-index canister for the shard registered in phase 2.
    pub index: Principal,
    /// The Provision canister, with a deployment grant for the Router.
    pub provision: Principal,
}

/// Phase 1 of the provision-wired single-shard stack; see [`ProvisionWiredRouterEnv`].
pub fn install_provision_wired_router() -> ProvisionWiredRouterEnv {
    let pic = new_pocket_ic();
    let admin = Principal::from_slice(&[0xAB; 29]);

    let router = create_funded_canister(&pic);
    // Under the grant model each issuer IS its own deployment; the Router is granted so it can
    // request issuance of the graph resources (deployment_id = issuer = caller).
    let provision = create_funded_canister(&pic);
    pic.add_cycles(provision, 100_000_000_000_000);
    pic.install_canister(
        provision,
        wasm_bytes(CanisterWasm::Provision),
        Encode!(&ProvisionInitArgs {
            governance_principal: admin,
        })
        .expect("encode provision init"),
        None,
    );
    pic.update_call(
        provision,
        admin,
        "upsert_deployment_grant",
        Encode!(&UpsertDeploymentGrantArgs {
            scope: DeploymentGrantScope::OwnDeployment,
            issuer: router
        })
        .expect("encode upsert args"),
    )
    .expect("seed router grant");

    pic.install_canister(
        router,
        wasm_bytes(CanisterWasm::Router),
        Encode!(&RouterInitArgs {
            issuing_principal: admin,
            initial_admins: vec![],
            provision_canister: Some(provision),
        })
        .expect("encode router init"),
        None,
    );

    let index = create_funded_canister(&pic);
    pic.install_canister(
        index,
        wasm_bytes(CanisterWasm::Index),
        Encode!(&IndexInitArgs {
            router_canister: router,
        })
        .expect("encode index init"),
        None,
    );

    ProvisionWiredRouterEnv {
        pic,
        admin,
        router,
        index,
        provision,
    }
}

/// Phase 2: AFTER a release is active on Provision, register the single-shard logical graph,
/// attach its index shard, and install the graph canister. Consumes `wired` because
/// [`FederationEnv`] owns the PocketIC instance. Returns the federation env (`graph_dest`
/// stays anonymous: one live shard IS the home shard).
pub fn finish_provision_wired_single_shard_federation(
    wired: ProvisionWiredRouterEnv,
) -> FederationEnv {
    // Provision-wired routers require at least one requested resource at registration; this
    // stack requests the shard it installs. Issuance then creates a NEW empty canister for
    // the requested GraphShard and the router records THAT principal as the shard target —
    // so the fixture must discover the issued principal and install GRAPH_WASM on it,
    // never on a locally pre-created canister.
    register_graph_intent(
        &wired.pic,
        wired.admin,
        wired.router,
        RegisterGraphIntent {
            graph_name: GRAPH_NAME,
            owner: wired.admin,
            admins: Default::default(),
            is_home: false,
            shards: vec![RegisterGraphShard {
                shard_id: SOURCE_SHARD,
                graph_canister: Principal::anonymous(),
            }],
            requested_resources: vec![ProvisionableResource {
                logical_resource: LogicalResource::GraphShard(SOURCE_SHARD),
            }],
        },
    );
    let graph_id = lookup_graph_id(&wired.pic, wired.admin, wired.router, GRAPH_NAME);
    let graph_source = issued_shard_canister(&wired.pic, wired.admin, wired.router, GRAPH_NAME);
    attach_index_shard_canister(
        &wired.pic,
        graph_id,
        IndexShardWiring {
            index_group_size: 1,
            group_index: 0,
            router: wired.router,
            index: wired.index,
            shard_id: SOURCE_SHARD,
            graph: graph_source,
        },
    );

    // Issuance already created this canister and installed the release artifact, but its
    // generic init args carry no per-shard index wiring (label flushes would dial the
    // anonymous principal). Reinstall the same graph wasm with full shard init args —
    // stable memory is empty at this point, so reinstall is lossless.
    wired
        .pic
        .reinstall_canister(
            graph_source,
            wasm_bytes(CanisterWasm::Graph),
            Encode!(&GraphInitArgs {
                logical_graph_name: Some(GRAPH_NAME.into()),
                router_canister: Some(wired.router),
                shard_id: Some(SOURCE_SHARD),
                index_canister: Some(wired.index),
            })
            .expect("encode graph init"),
            // Issuance provisions shard canisters with controllers [provision, governance
            // principal]; the install helper needs a controller as sender.
            Some(wired.admin),
        )
        .expect("reinstall graph wasm with full shard init args");

    FederationEnv {
        pic: wired.pic,
        admin: wired.admin,
        router: wired.router,
        index_dest: wired.index,
        index: wired.index,
        graph_source,
        graph_dest: Principal::anonymous(),
    }
}

/// Wires the graph-index canister onto an already-registered shard through the Router's
/// admin attach command (ADR 0054: registration carries no index target; dev-mode fixtures
/// attach explicitly after `register_graph_intent`). Pairs with the index-side handshake in
/// [`attach_index_shard_canister`].
pub fn attach_index_canister_to_shard(
    pic: &PocketIc,
    admin: Principal,
    router: Principal,
    graph_name: &str,
    shard_id: ShardId,
    index: Principal,
) {
    let args = AdminAttachIndexShardArgs {
        logical_graph_name: graph_name.to_owned(),
        shard_id,
        index_canister: index,
    };
    let bytes = pic
        .update_call(
            router,
            admin,
            "admin_attach_index_shard",
            Encode!(&args).expect("encode admin_attach_index_shard"),
        )
        .expect("admin_attach_index_shard");
    match Decode!(&bytes, Result<(), RouterError>) {
        Ok(Ok(())) => {}
        Ok(Err(err)) => panic!("admin_attach_index_shard rejected: {err:?}"),
        Err(err) => panic!("decode admin_attach_index_shard: {err}"),
    }
}

/// The principals one index shard is wired to, and which group slot it fills.
///
/// Four principals and a shard id were positional arguments here; `router`, `index` and `graph` are all `Principal`, so a call site could
/// wire the shard to the wrong canister and the test would only fail later, at the call the wrong canister received.
struct IndexShardWiring {
    index_group_size: u32,
    group_index: u32,
    router: Principal,
    index: Principal,
    shard_id: ShardId,
    graph: Principal,
}

fn attach_index_shard_canister(pic: &PocketIc, graph_id: GraphId, wiring: IndexShardWiring) {
    let IndexShardWiring {
        index_group_size,
        group_index,
        router,
        index,
        shard_id,
        graph,
    } = wiring;
    let bytes = pic
        .update_call(
            index,
            router,
            "admin_attach_shard_canister",
            Encode!(
                &graph_id,
                &index_group_size,
                &group_index,
                &shard_id,
                &graph
            )
            .expect("encode admin_attach_shard_canister"),
        )
        .expect("admin_attach_shard_canister");
    match Decode!(&bytes, Result<(), String>) {
        Ok(Ok(())) => {}
        Ok(Err(err)) => panic!("admin_attach_shard_canister rejected: {err}"),
        Err(err) => panic!("decode admin_attach_shard_canister: {err}"),
    }
}

fn lookup_graph_id(
    pic: &PocketIc,
    admin: Principal,
    router: Principal,
    graph_name: &str,
) -> GraphId {
    let bytes = pic
        .query_call(
            router,
            admin,
            "get_graph_id",
            Encode!(&graph_name.to_string()).expect("encode lookup_graph_id"),
        )
        .expect("get_graph_id");
    match Decode!(
        &bytes,
        Result<GraphId, RouterError>
    ) {
        Ok(Ok(graph_id)) => graph_id,
        Ok(Err(err)) => panic!("lookup_graph_id rejected: {err:?}"),
        Err(err) => panic!("decode lookup_graph_id: {err}"),
    }
}

/// Discovers the PROVISION-ISSUED graph shard principal from the router registry.
///
/// Requesting a `GraphShard` resource at registration makes issuance create a fresh, empty
/// canister and the router records THAT principal as the shard's graph target (the declared
/// `shards` entries are ignored in provisioned mode). Tests must therefore install
/// `GRAPH_WASM` on the issued canister instead of a locally pre-created one — journal reads
/// dial whatever the registry recorded (ADR 0059).
fn issued_shard_canister(
    pic: &PocketIc,
    admin: Principal,
    router: Principal,
    graph_name: &str,
) -> Principal {
    let bytes = pic
        .query_call(
            router,
            admin,
            "list_shards",
            Encode!(&graph_name.to_string()).expect("encode list_shards"),
        )
        .expect("list_shards");
    let entries = match Decode!(
        &bytes,
        Result<Vec<gleaph_graph_kernel::federation::ShardRegistryEntry>, RouterError>
    ) {
        Ok(Ok(entries)) => entries,
        Ok(Err(err)) => panic!("list_shards rejected: {err:?}"),
        Err(err) => panic!("decode list_shards: {err}"),
    };
    let mut issued = entries
        .iter()
        .filter(|entry| entry.shard_id == SOURCE_SHARD)
        .map(|entry| entry.graph_canister);
    match (issued.next(), issued.next()) {
        (Some(principal), None) => principal,
        _ => panic!(
            "expected exactly one issued GraphShard({SOURCE_SHARD}) entry in list_shards: {entries:?}"
        ),
    }
}

/// Registers [`GRAPH_NAME`] with the one shard `graph` and wires `index` as that shard's
/// index canister.
pub fn register_graph_single_shard(
    pic: &PocketIc,
    admin: Principal,
    router: Principal,
    index: Principal,
    graph: Principal,
    shard_id: ShardId,
) {
    register_graph_single_shard_with_admins(
        pic,
        admin,
        router,
        index,
        graph,
        shard_id,
        Default::default(),
    );
}

/// Dev-mode `register_graph` intent (ADR 0056): commit a graph entry and its shards in
/// one synchronous call. `owner`/`admins`/`is_home` come from the caller; shard topology is passed
/// as caller-installed canister principals.
/// Dev-mode `register_graph` intent (ADR 0056): `owner`/`admins`/`is_home` come from
/// the caller; shard topology is passed as caller-installed canister principals.
pub struct RegisterGraphIntent<'a> {
    /// Logical graph name to register.
    pub graph_name: &'a str,
    /// Owner recorded on the graph entry.
    pub owner: Principal,
    /// Graph-scoped admins, in addition to `owner`.
    pub admins: BTreeSet<Principal>,
    /// Whether this graph is the Router's home graph.
    pub is_home: bool,
    /// Shard ids and the caller-installed graph canisters that serve them.
    pub shards: Vec<RegisterGraphShard>,
    /// Issuance requests honored only when the Router is provision-wired; dev-mode routers
    /// take an empty vec (the historical shape).
    pub requested_resources: Vec<ProvisionableResource>,
}

/// Dev-mode `register_graph`: commit a graph entry and its shards in one synchronous call.
pub fn register_graph_intent(
    pic: &PocketIc,
    admin: Principal,
    router: Principal,
    intent: RegisterGraphIntent<'_>,
) {
    let args = RegisterGraphArgs {
        graph_name: intent.graph_name.into(),
        owner: intent.owner,
        admins: intent.admins,
        is_home: intent.is_home,
        shards: intent.shards,
        requested_resources: intent.requested_resources,
    };
    let bytes = pic
        .update_call(
            router,
            admin,
            "register_graph",
            Encode!(&args).expect("encode register_graph"),
        )
        .expect("register_graph");
    // Surface app-level rejections (a provision-wired router rejects registration until a
    // release is active); swallowing them left later lookups failing with an opaque NotFound.
    match Decode!(
        &bytes,
        Result<(), RouterError>
    ) {
        Ok(Ok(())) => {}
        Ok(Err(err)) => panic!("register_graph rejected: {err:?}"),
        Err(err) => panic!("decode register_graph: {err}"),
    }
}

fn register_graph_single_shard_with_admins(
    pic: &PocketIc,
    admin: Principal,
    router: Principal,
    index: Principal,
    graph: Principal,
    shard_id: ShardId,
    admins: BTreeSet<Principal>,
) {
    register_graph_intent(
        pic,
        admin,
        router,
        RegisterGraphIntent {
            graph_name: GRAPH_NAME,
            owner: admin,
            admins,
            is_home: false,
            shards: vec![RegisterGraphShard {
                shard_id,
                graph_canister: graph,
            }],
            requested_resources: Vec::new(),
        },
    );
    let graph_id = lookup_graph_id(pic, admin, router, GRAPH_NAME);
    attach_index_canister_to_shard(pic, admin, router, GRAPH_NAME, shard_id, index);
    attach_index_shard_canister(
        pic,
        graph_id,
        IndexShardWiring {
            index_group_size: 1,
            group_index: 0,
            router,
            index,
            shard_id,
            graph,
        },
    );
}

/// Registers [`GRAPH_NAME`] with [`SOURCE_SHARD`] and [`DEST_SHARD`] and wires each shard to
/// its own index canister.
pub fn register_graph_and_shards(
    pic: &PocketIc,
    admin: Principal,
    router: Principal,
    source_index: Principal,
    dest_index: Principal,
    graph_source: Principal,
    graph_dest: Principal,
) {
    register_graph_intent(
        pic,
        admin,
        router,
        RegisterGraphIntent {
            graph_name: GRAPH_NAME,
            owner: admin,
            admins: Default::default(),
            is_home: false,
            shards: vec![
                RegisterGraphShard {
                    shard_id: SOURCE_SHARD,
                    graph_canister: graph_source,
                },
                RegisterGraphShard {
                    shard_id: DEST_SHARD,
                    graph_canister: graph_dest,
                },
            ],
            requested_resources: Vec::new(),
        },
    );

    for (shard, graph, index) in [
        (SOURCE_SHARD, graph_source, source_index),
        (DEST_SHARD, graph_dest, dest_index),
    ] {
        let graph_id = lookup_graph_id(pic, admin, router, GRAPH_NAME);
        let group_index = shard.raw();
        attach_index_canister_to_shard(pic, admin, router, GRAPH_NAME, shard, index);
        attach_index_shard_canister(
            pic,
            graph_id,
            IndexShardWiring {
                index_group_size: 1,
                group_index,
                router,
                index,
                shard_id: shard,
                graph,
            },
        );
    }
}

/// Registers the home and remote one-shard graphs ([`GRAPH_HOME_NAME`], [`GRAPH_REMOTE_NAME`])
/// and wires each shard to its own index canister.
pub fn register_two_graphs_and_shards(
    pic: &PocketIc,
    admin: Principal,
    router: Principal,
    home_index: Principal,
    remote_index: Principal,
    graph_home: Principal,
    graph_remote: Principal,
) {
    for (name, graph, index, is_home) in [
        (GRAPH_HOME_NAME, graph_home, home_index, true),
        (GRAPH_REMOTE_NAME, graph_remote, remote_index, false),
    ] {
        register_graph_intent(
            pic,
            admin,
            router,
            RegisterGraphIntent {
                graph_name: name,
                owner: admin,
                admins: Default::default(),
                is_home,
                shards: vec![RegisterGraphShard {
                    shard_id: SOURCE_SHARD,
                    graph_canister: graph,
                }],
                requested_resources: Vec::new(),
            },
        );
        let graph_id = lookup_graph_id(pic, admin, router, name);
        attach_index_canister_to_shard(pic, admin, router, name, SOURCE_SHARD, index);
        attach_index_shard_canister(
            pic,
            graph_id,
            IndexShardWiring {
                index_group_size: 1,
                group_index: 0,
                router,
                index,
                shard_id: SOURCE_SHARD,
                graph,
            },
        );
    }
}

/// Two logical graphs, both graph-local `ShardId(0)`, with distinct index canisters.
pub fn install_two_graph_two_index_federation() -> TwoGraphTwoIndexEnv {
    let pic = new_pocket_ic();
    let admin = Principal::from_slice(&[0xAB; 29]);

    let router = create_funded_canister(&pic);
    pic.install_canister(
        router,
        wasm_bytes(CanisterWasm::Router),
        Encode!(&RouterInitArgs {
            issuing_principal: admin,
            initial_admins: vec![],
            provision_canister: None
        })
        .expect("encode router init"),
        None,
    );

    let index_home = create_funded_canister(&pic);
    let index_remote = create_funded_canister(&pic);
    for index in [index_home, index_remote] {
        pic.install_canister(
            index,
            wasm_bytes(CanisterWasm::Index),
            Encode!(&IndexInitArgs {
                router_canister: router,
            })
            .expect("encode index init"),
            None,
        );
    }

    let graph_home = create_funded_canister(&pic);
    let graph_remote = create_funded_canister(&pic);
    for (name, graph, index, is_home) in [
        (GRAPH_HOME_NAME, graph_home, index_home, true),
        (GRAPH_REMOTE_NAME, graph_remote, index_remote, false),
    ] {
        register_graph_intent(
            &pic,
            admin,
            router,
            RegisterGraphIntent {
                graph_name: name,
                owner: admin,
                admins: Default::default(),
                is_home,
                shards: vec![RegisterGraphShard {
                    shard_id: SOURCE_SHARD,
                    graph_canister: graph,
                }],
                requested_resources: Vec::new(),
            },
        );

        let graph_id = lookup_graph_id(&pic, admin, router, name);
        attach_index_canister_to_shard(&pic, admin, router, name, SOURCE_SHARD, index);
        attach_index_shard_canister(
            &pic,
            graph_id,
            IndexShardWiring {
                index_group_size: 1,
                group_index: 0,
                router,
                index,
                shard_id: SOURCE_SHARD,
                graph,
            },
        );
    }

    // Install each logical graph's single shard with complete, validated federation routing.
    // Both one-shard logical graphs own graph-local shard 0 with distinct index canisters.
    for (graph, graph_name, index) in [
        (graph_home, GRAPH_HOME_NAME, index_home),
        (graph_remote, GRAPH_REMOTE_NAME, index_remote),
    ] {
        pic.install_canister(
            graph,
            wasm_bytes(CanisterWasm::Graph),
            Encode!(&GraphInitArgs {
                logical_graph_name: Some(graph_name.into()),
                router_canister: Some(router),
                shard_id: Some(SOURCE_SHARD),
                index_canister: Some(index),
            })
            .expect("encode graph init"),
            None,
        );
    }

    TwoGraphTwoIndexEnv {
        pic,
        admin,
        router,
        index_home,
        index_remote,
        graph_home,
        graph_remote,
    }
}

/// Update call to `method` on `canister` with the Router as caller, for methods that return
/// `Result<R, String>`.
///
/// Panics when the call fails, the reply does not decode or the callee returns `Err`.
pub fn update_as_router<T: CandidType, R: CandidType + serde::de::DeserializeOwned>(
    env: &FederationEnv,
    canister: Principal,
    method: &str,
    args: T,
) -> R {
    let bytes = env
        .pic
        .update_call(
            canister,
            env.router,
            method,
            Encode!(&args).expect("encode"),
        )
        .unwrap_or_else(|e| panic!("{method} on {canister}: {e:?}"));
    match Decode!(&bytes, Result<R, String>) {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => panic!("{method} on {canister} rejected: {err}"),
        Err(err) => panic!("decode {method}: {err}"),
    }
}

/// [`update_as_router`] but returning the callee's `Result` instead of panicking on a rejection.
///
/// Tests that assert a *refusal* need this: the panicking form proves a call succeeded, not that it was rejected with a
/// specific reason.
///
/// # Errors
///
/// Returns the callee's own `Err` message when it rejects the call. A failed call or an
/// undecodable reply panics.
pub fn try_update_as_router<T: CandidType, R: CandidType + serde::de::DeserializeOwned>(
    env: &FederationEnv,
    canister: Principal,
    method: &str,
    args: T,
) -> Result<R, String> {
    let bytes = env
        .pic
        .update_call(
            canister,
            env.router,
            method,
            Encode!(&args).expect("encode"),
        )
        .unwrap_or_else(|e| panic!("{method} on {canister}: {e:?}"));
    match Decode!(&bytes, Result<R, String>) {
        Ok(result) => result,
        Err(err) => panic!("decode {method}: {err}"),
    }
}

/// Query call counterpart of [`update_as_router`].
pub fn query_as_router<T: CandidType, R: CandidType + serde::de::DeserializeOwned>(
    env: &FederationEnv,
    canister: Principal,
    method: &str,
    args: T,
) -> R {
    let bytes = env
        .pic
        .query_call(
            canister,
            env.router,
            method,
            Encode!(&args).expect("encode"),
        )
        .unwrap_or_else(|e| panic!("{method} on {canister}: {e:?}"));
    match Decode!(&bytes, Result<R, String>) {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => panic!("{method} on {canister} rejected: {err}"),
        Err(err) => panic!("decode {method}: {err}"),
    }
}

/// Calls the graph's `execute_plan_query` as the Router and returns the rejection message.
///
/// Panics when the graph accepts the plan.
pub fn execute_plan_query_as_router_reject(
    env: &FederationEnv,
    graph: Principal,
    args: gleaph_graph_kernel::plan_exec::ExecutePlanArgs,
) -> String {
    use gleaph_graph_kernel::plan_exec::ExecutePlanResult;

    let bytes = env
        .pic
        .query_call(
            graph,
            env.router,
            "execute_plan_query",
            Encode!(&args).expect("encode"),
        )
        .unwrap_or_else(|e| panic!("execute_plan_query on {graph}: {e:?}"));
    match Decode!(&bytes, Result<ExecutePlanResult, String>) {
        Ok(Err(err)) => err,
        Ok(Ok(result)) => panic!("execute_plan_query should reject, got {result:?}"),
        Err(err) => panic!("decode execute_plan_query: {err}"),
    }
}

/// Inserts one unlabeled vertex through the graph's E2E hook.
pub fn e2e_insert_vertex(env: &FederationEnv, graph: Principal) -> E2eInsertVertexResult {
    update_as_router(env, graph, "e2e_insert_vertex", ())
}

/// Inserts one vertex with the raw label `label_id` through the graph's E2E hook.
pub fn e2e_insert_vertex_with_label(
    env: &FederationEnv,
    graph: Principal,
    label_id: u16,
) -> E2eInsertVertexResult {
    update_as_router(
        env,
        graph,
        "e2e_insert_vertex_with_label",
        E2eInsertVertexWithLabelArgs { label_id },
    )
}

/// Inserts one labeled vertex holding the integer `value` under `property_id`.
pub fn e2e_insert_vertex_with_label_and_property(
    env: &FederationEnv,
    graph: Principal,
    label_id: u16,
    property_id: u32,
    value: i64,
) -> E2eInsertVertexResult {
    update_as_router(
        env,
        graph,
        "e2e_insert_vertex_with_label_and_property",
        E2eInsertVertexWithLabelAndPropertyArgs {
            label_id,
            property_id,
            value,
        },
    )
}

/// Text-seed variant (ADR 0059 text backfill proof): stores `Value::Text`.
pub fn e2e_insert_vertex_with_label_and_text_property(
    env: &FederationEnv,
    graph: Principal,
    label_id: u16,
    property_id: u32,
    value: String,
) -> E2eInsertVertexResult {
    update_as_router(
        env,
        graph,
        "e2e_insert_vertex_with_label_and_text_property",
        E2eInsertVertexWithLabelAndTextPropertyArgs {
            label_id,
            property_id,
            value,
        },
    )
}

/// One field value inside an E2E seed record.
#[derive(CandidType, Deserialize, Clone, Debug)]
pub enum E2eRecordFieldValue {
    /// A 64-bit integer.
    Int(i64),
    /// A list of 64-bit integers.
    IntList(Vec<i64>),
    /// A nested record of named fields.
    Record(Vec<(String, E2eRecordFieldValue)>),
}

/// Arguments of the graph canister's `e2e_insert_vertex_with_label_and_record` hook.
#[derive(CandidType, Clone, Debug)]
pub struct E2eInsertVertexWithLabelAndRecordArgs {
    /// Raw vertex label id, as [`ensure_vertex_label`] returns it.
    pub label_id: u16,
    /// Raw property id the record is stored under.
    pub property_id: u32,
    /// Record fields stored verbatim under `property_id`.
    pub record: Vec<(String, E2eRecordFieldValue)>,
}

/// Seeds one labeled vertex whose `property_id` holds a record built from `record`.
pub fn e2e_insert_vertex_with_label_and_record(
    env: &FederationEnv,
    graph: Principal,
    label_id: u16,
    property_id: u32,
    record: Vec<(String, E2eRecordFieldValue)>,
) -> E2eInsertVertexResult {
    update_as_router(
        env,
        graph,
        "e2e_insert_vertex_with_label_and_record",
        E2eInsertVertexWithLabelAndRecordArgs {
            label_id,
            property_id,
            record,
        },
    )
}
/// Inserts one labeled vertex holding two integer properties.
pub fn e2e_insert_vertex_with_label_and_two_properties(
    env: &FederationEnv,
    graph: Principal,
    label_id: u16,
    property_a: u32,
    value_a: i64,
    property_b: u32,
    value_b: i64,
) -> E2eInsertVertexResult {
    update_as_router(
        env,
        graph,
        "e2e_insert_vertex_with_label_and_two_properties",
        E2eInsertVertexWithLabelAndTwoPropertiesArgs {
            label_id,
            property_a,
            value_a,
            property_b,
            value_b,
        },
    )
}

/// Sets integer property `property_id` of an existing vertex to `value`.
pub fn e2e_set_vertex_property(
    env: &FederationEnv,
    graph: Principal,
    local_vertex_id: gleaph_graph_kernel::federation::LocalVertexId,
    property_id: u32,
    value: i64,
) {
    update_as_router::<_, ()>(
        env,
        graph,
        "e2e_set_vertex_property",
        E2eSetVertexPropertyArgs {
            local_vertex_id: local_vertex_id.raw(),
            property_id,
            value,
        },
    );
}

/// Sets sidecar property `property_id` of the existing directed edge `source_local -> target_local`.
pub fn e2e_set_edge_property(
    env: &FederationEnv,
    graph: Principal,
    source_local: u32,
    target_local: u32,
    property_id: u32,
    value: i64,
) {
    let _: () = update_as_router(
        env,
        graph,
        "e2e_set_edge_property",
        E2eSetEdgePropertyArgs {
            source_local_vertex_id: source_local,
            target_local_vertex_id: target_local,
            property_id,
            value,
        },
    );
}

/// Inserts one unlabeled vertex holding the integer `value` under `property_id`.
pub fn e2e_insert_vertex_with_property(
    env: &FederationEnv,
    graph: Principal,
    property_id: u32,
    value: i64,
) -> E2eInsertVertexResult {
    update_as_router(
        env,
        graph,
        "e2e_insert_vertex_with_property",
        E2eInsertVertexWithPropertyArgs { property_id, value },
    )
}

/// Inserts one unlabeled vertex holding two integer properties.
pub fn e2e_insert_vertex_with_two_properties(
    env: &FederationEnv,
    graph: Principal,
    property_a: u32,
    value_a: i64,
    property_b: u32,
    value_b: i64,
) -> E2eInsertVertexResult {
    update_as_router(
        env,
        graph,
        "e2e_insert_vertex_with_two_properties",
        E2eInsertVertexWithTwoPropertiesArgs {
            property_a,
            value_a,
            property_b,
            value_b,
        },
    )
}

/// The id of property `name` in [`GRAPH_NAME`]'s catalog, created on first use.
pub fn ensure_property(env: &FederationEnv, name: &str) -> gleaph_graph_kernel::entry::PropertyId {
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "ensure_properties",
            Encode!(&GRAPH_NAME.to_string(), &vec![name.to_string()])
                .expect("encode ensure_properties"),
        )
        .unwrap_or_else(|e| panic!("ensure_properties on {}: {e:?}", env.router));
    match Decode!(
        &bytes,
        Result<Vec<gleaph_graph_kernel::entry::PropertyId>, RouterError>
    ) {
        Ok(Ok(mut ids)) => ids
            .pop()
            .unwrap_or_else(|| panic!("ensure_properties returned no ids for {name:?}")),
        Ok(Err(err)) => panic!("ensure_properties rejected: {err:?}"),
        Err(err) => panic!("decode ensure_properties: {err}"),
    }
}

/// The id of vertex label `name` in [`GRAPH_NAME`]'s catalog, created on first use.
pub fn ensure_vertex_label(
    env: &FederationEnv,
    name: &str,
) -> gleaph_graph_kernel::entry::VertexLabelId {
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "ensure_vertex_label",
            Encode!(&GRAPH_NAME.to_string(), &name.to_string())
                .expect("encode ensure_vertex_label"),
        )
        .unwrap_or_else(|e| panic!("ensure_vertex_label on {}: {e:?}", env.router));
    match Decode!(
        &bytes,
        Result<
            gleaph_graph_kernel::entry::VertexLabelId,
            RouterError
        >
    ) {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => panic!("ensure_vertex_label rejected: {err:?}"),
        Err(err) => panic!("decode ensure_vertex_label: {err}"),
    }
}

/// The id of edge label `name` in [`GRAPH_NAME`]'s catalog, created on first use.
pub fn ensure_edge_label(
    env: &FederationEnv,
    name: &str,
) -> gleaph_graph_kernel::entry::EdgeLabelId {
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "ensure_edge_label",
            Encode!(&GRAPH_NAME.to_string(), &name.to_string()).expect("encode ensure_edge_label"),
        )
        .unwrap_or_else(|e| panic!("ensure_edge_label on {}: {e:?}", env.router));
    match Decode!(
        &bytes,
        Result<
            gleaph_graph_kernel::entry::EdgeLabelId,
            RouterError
        >
    ) {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => panic!("ensure_edge_label rejected: {err:?}"),
        Err(err) => panic!("decode ensure_edge_label: {err}"),
    }
}

/// The mutation request `name` stands for when `caller` sends it to `env`'s router.
///
/// The router numbers idempotent mutations in per-caller sessions (RIFL style); tests name
/// requests instead. The first name a caller uses opens its session (`open_mutation_session`),
/// and each distinct name takes the session's next sequence number, so reusing a name retries
/// the same request. Sessions are remembered per PocketIC instance, router and caller.
pub fn mutation_request_as(
    env: &FederationEnv,
    caller: Principal,
    name: &str,
) -> gleaph_graph_kernel::federation::MutationRequest {
    mutation_request_on(&env.pic, env.router, caller, name)
}

/// [`mutation_request_as`] against any `router` installed on `pic`.
pub fn mutation_request_on(
    pic: &PocketIc,
    router: Principal,
    caller: Principal,
    name: &str,
) -> gleaph_graph_kernel::federation::MutationRequest {
    use std::cell::RefCell;
    use std::collections::HashMap;
    /// The router's session lease (`MUTATION_SESSION_LEASE_NS`): a new name after this long
    /// without use goes to a fresh session, as a real client would open one.
    const LEASE_NS: u64 = 24 * 60 * 60 * 1_000_000_000;
    thread_local! {
        /// (instance, router, caller) → (session, PocketIC time of its last use).
        static SESSIONS: RefCell<HashMap<(String, Principal, Principal), (u64, u64)>> =
            RefCell::new(HashMap::new());
        /// (instance, router, caller, name) → the request the name stands for.
        static NAMED: RefCell<HashMap<(String, Principal, Principal, String), (u64, u64)>> =
            RefCell::new(HashMap::new());
        static NEXT_SEQ: RefCell<HashMap<u64, u64>> = RefCell::new(HashMap::new());
    }
    let instance = format!("{:?}", pic.instance_id());
    let now = pic.get_time().as_nanos_since_unix_epoch();
    let scope = (instance.clone(), router, caller);
    let named = NAMED.with_borrow(|named| {
        named
            .get(&(instance.clone(), router, caller, name.to_owned()))
            .copied()
    });
    let (session, seq) = match named {
        Some(request) => request,
        None => {
            let held = SESSIONS
                .with_borrow(|sessions| sessions.get(&scope).copied())
                .filter(|(_, last_use)| now.saturating_sub(*last_use) < LEASE_NS)
                .map(|(id, _)| id);
            let session = held.unwrap_or_else(|| {
                let bytes = pic
                    .update_call(
                        router,
                        caller,
                        "open_mutation_session",
                        Encode!().expect("encode open_mutation_session"),
                    )
                    .unwrap_or_else(|e| panic!("open_mutation_session on router: {e:?}"));
                Decode!(&bytes, Result<u64, RouterError>)
                    .expect("decode open_mutation_session")
                    .unwrap_or_else(|err| panic!("open_mutation_session rejected: {err:?}"))
            });
            let seq = NEXT_SEQ.with_borrow_mut(|next| {
                let slot = next.entry(session).or_insert(0);
                *slot += 1;
                *slot - 1
            });
            NAMED.with_borrow_mut(|named| {
                named.insert(
                    (instance.clone(), router, caller, name.to_owned()),
                    (session, seq),
                )
            });
            SESSIONS.with_borrow_mut(|sessions| sessions.insert(scope.clone(), (session, now)));
            (session, seq)
        }
    };
    SESSIONS.with_borrow_mut(|sessions| {
        let entry = sessions.entry(scope).or_insert((session, now));
        if entry.0 == session {
            entry.1 = now;
        }
    });
    gleaph_graph_kernel::federation::MutationRequest {
        session,
        seq,
        ack_below: 0,
    }
}

/// [`mutation_request_as`] for the bootstrap admin.
pub fn mutation_request(
    env: &FederationEnv,
    name: &str,
) -> gleaph_graph_kernel::federation::MutationRequest {
    mutation_request_as(env, env.admin, name)
}

/// Session id that marks a [`named_request`] or [`named_job`] not yet bound to a real session:
/// the router's counter never issues it.
const NAMED_SESSION: u64 = u64::MAX;

thread_local! {
    static REQUEST_NAMES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A request named `name`, to build an atomic-insert or bulk-load command before the session is
/// known; the helpers that send it ([`atomic_insert_as_admin`], [`bulk_load_as_admin`], ...)
/// bind it to the sender's session with [`resolve_named_request`].
pub fn named_request(name: &str) -> gleaph_graph_kernel::federation::MutationRequest {
    let seq = REQUEST_NAMES.with_borrow_mut(|names| {
        names
            .iter()
            .position(|known| known == name)
            .unwrap_or_else(|| {
                names.push(name.to_owned());
                names.len() - 1
            }) as u64
    });
    gleaph_graph_kernel::federation::MutationRequest {
        session: NAMED_SESSION,
        seq,
        ack_below: 0,
    }
}

/// The bulk-load job started as [`named_request`] `name`, bound on sending like it.
pub fn named_job(name: &str) -> gleaph_router::types::BulkLoadJobId {
    let request = named_request(name);
    gleaph_router::types::BulkLoadJobId {
        session: request.session,
        seq: request.seq,
    }
}

/// `request` bound to `caller`'s session on `env` when it is a [`named_request`]; any other
/// request as it is.
pub fn resolve_named_request(
    env: &FederationEnv,
    caller: Principal,
    request: gleaph_graph_kernel::federation::MutationRequest,
) -> gleaph_graph_kernel::federation::MutationRequest {
    if request.session != NAMED_SESSION {
        return request;
    }
    let name = REQUEST_NAMES.with_borrow(|names| names[request.seq as usize].clone());
    mutation_request_as(env, caller, &name)
}

/// `job` bound to `caller`'s session on `env` when it is a [`named_job`].
pub fn resolve_named_job(
    env: &FederationEnv,
    caller: Principal,
    job: gleaph_router::types::BulkLoadJobId,
) -> gleaph_router::types::BulkLoadJobId {
    let request = resolve_named_request(
        env,
        caller,
        gleaph_graph_kernel::federation::MutationRequest {
            session: job.session,
            seq: job.seq,
            ack_below: 0,
        },
    );
    gleaph_router::types::BulkLoadJobId {
        session: request.session,
        seq: request.seq,
    }
}

/// `command` with its named request or job bound to `caller`'s session on `env`.
pub fn resolve_named_bulk_command(
    env: &FederationEnv,
    caller: Principal,
    command: BulkLoadCommand,
) -> BulkLoadCommand {
    match command {
        BulkLoadCommand::Start {
            graph_name,
            request,
        } => BulkLoadCommand::Start {
            graph_name,
            request: resolve_named_request(env, caller, request),
        },
        BulkLoadCommand::Append {
            graph_name,
            job,
            chunk_index,
            chunk,
        } => BulkLoadCommand::Append {
            graph_name,
            job: resolve_named_job(env, caller, job),
            chunk_index,
            chunk,
        },
        BulkLoadCommand::Finalize { graph_name, job } => BulkLoadCommand::Finalize {
            graph_name,
            job: resolve_named_job(env, caller, job),
        },
        BulkLoadCommand::Abort { graph_name, job } => BulkLoadCommand::Abort {
            graph_name,
            job: resolve_named_job(env, caller, job),
        },
    }
}

/// `request` with its named mutation request bound to `caller`'s session on `env`.
pub fn resolve_named_atomic_insert(
    env: &FederationEnv,
    caller: Principal,
    request: AtomicInsertRequest,
) -> AtomicInsertRequest {
    let AtomicInsertRequest::V1(mut request) = request;
    request.mutation_request = resolve_named_request(env, caller, request.mutation_request);
    AtomicInsertRequest::V1(request)
}

/// The bulk-load job the admin started as request `name` ([`mutation_request`]).
pub fn bulk_job(env: &FederationEnv, name: &str) -> gleaph_router::types::BulkLoadJobId {
    let request = mutation_request(env, name);
    gleaph_router::types::BulkLoadJobId {
        session: request.session,
        seq: request.seq,
    }
}

/// Gleaph extension DDL on the router update path (`gql_mutate`).
pub fn gql_mutate_as_admin(env: &FederationEnv, query: &str, client_mutation_key: &str) -> u64 {
    gql_mutate_result_as_admin(env, query, client_mutation_key).row_count
}

/// Like [`gql_mutate_as_admin`] but returns the full `GqlQueryResult`
/// (lifecycle `phase` and ADR 0029 mutation `token`), not just the row count.
pub fn gql_mutate_result_as_admin(
    env: &FederationEnv,
    query: &str,
    client_mutation_key: &str,
) -> GqlQueryResult {
    use gleaph_graph_kernel::federation::RouterError;

    let query = query.to_string();
    let params: Vec<u8> = Vec::new();
    let mutation_key = client_mutation_key.to_string();
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "gql_mutate",
            Encode!(&query, &params, &mutation_request(env, client_mutation_key))
                .expect("encode gql_mutate"),
        )
        .unwrap_or_else(|e| panic!("gql_mutate on router: {e:?}"));
    match Decode!(&bytes, Result<GqlQueryResult, RouterError>) {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => {
            panic!("gql_mutate rejected for client mutation key '{mutation_key}': {err:?}")
        }
        Err(err) => {
            panic!("decode gql_mutate for client mutation key '{mutation_key}': {err}")
        }
    }
}

/// Graph shard query (as router): smallest tracked mutation id with unapplied index
/// postings, or `None` when index work has drained (ADR 0029 projection watermark).
pub fn graph_index_pending_min_mutation_id(
    env: &FederationEnv,
    graph: Principal,
) -> Option<gleaph_graph_kernel::plan_exec::MutationId> {
    use gleaph_graph_kernel::plan_exec::MutationId;

    // Query-semantics export (ADR 0029 projection floor): the graph canister exports
    // `index_pending_min_mutation_id` as a `query` (not an update) because the Router reads it
    // inside its composite `gql_query`, whose inter-canister calls are query-only on the IC.
    let bytes = env
        .pic
        .query_call(
            graph,
            env.router,
            "index_pending_min_mutation_id",
            Encode!(&()).expect("encode index_pending_min_mutation_id"),
        )
        .unwrap_or_else(|e| panic!("index_pending_min_mutation_id on {graph}: {e:?}"));
    Decode!(&bytes, Option<MutationId>).expect("decode index_pending_min_mutation_id")
}

/// Call the router's read-only registry-invariant oracle as admin. Returns the raw
/// `Result` so callers can assert both the consistent and divergent outcomes.
///
/// # Errors
///
/// Returns the router's `RouterError` when the registry violates an invariant or the router
/// refuses the call. A failed call or an undecodable reply panics.
pub fn check_registry_invariants(env: &FederationEnv) -> Result<(), RouterError> {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "check_registry_invariants",
            Encode!().expect("encode admin_check_registry_invariants"),
        )
        .unwrap_or_else(|e| panic!("admin_check_registry_invariants on router: {e:?}"));
    Decode!(&bytes, Result<(), RouterError>)
        .unwrap_or_else(|err| panic!("decode admin_check_registry_invariants: {err}"))
}

/// Register an edge property index via `CREATE INDEX` (ADR 0009).
pub fn create_edge_property_index(
    env: &FederationEnv,
    index_name: &str,
    edge_label: &str,
    property: &str,
    client_mutation_key: &str,
) {
    ensure_edge_label(env, edge_label);
    let _ = ensure_property(env, property);
    let ddl = format!(
        "CREATE INDEX {index_name} IF NOT EXISTS FOR ()-[e:{edge_label}]-() ON (e.{property})"
    );
    let row_count = gql_mutate_as_admin(env, &ddl, client_mutation_key);
    assert_eq!(
        row_count, 0,
        "CREATE INDEX DDL should return row_count 0, got {row_count}"
    );
}

/// Register a directed-only edge property index (`FOR ()-[e:L]->()`, ADR 0012).
pub fn create_directed_edge_property_index(
    env: &FederationEnv,
    index_name: &str,
    edge_label: &str,
    property: &str,
    client_mutation_key: &str,
) {
    ensure_edge_label(env, edge_label);
    let _ = ensure_property(env, property);
    let ddl = format!(
        "CREATE INDEX {index_name} IF NOT EXISTS FOR ()-[e:{edge_label}]->() ON (e.{property})"
    );
    let row_count = gql_mutate_as_admin(env, &ddl, client_mutation_key);
    assert_eq!(
        row_count, 0,
        "CREATE INDEX DDL should return row_count 0, got {row_count}"
    );
}

/// Register an undirected-only edge property index (`FOR () ~[e:L]~ ()`, ADR 0012).
pub fn create_undirected_edge_property_index(
    env: &FederationEnv,
    index_name: &str,
    edge_label: &str,
    property: &str,
    client_mutation_key: &str,
) {
    ensure_edge_label(env, edge_label);
    let _ = ensure_property(env, property);
    let ddl = format!(
        "CREATE INDEX {index_name} IF NOT EXISTS FOR () ~[e:{edge_label}]~ () ON (e.{property})"
    );
    let row_count = gql_mutate_as_admin(env, &ddl, client_mutation_key);
    assert_eq!(
        row_count, 0,
        "CREATE INDEX DDL should return row_count 0, got {row_count}"
    );
}

/// Register a vertex property index via `CREATE INDEX` (ADR 0009).
pub fn create_vertex_property_index(
    env: &FederationEnv,
    index_name: &str,
    vertex_label: &str,
    property: &str,
    client_mutation_key: &str,
) {
    ensure_vertex_label(env, vertex_label);
    let _ = ensure_property(env, property);
    let ddl =
        format!("CREATE INDEX {index_name} IF NOT EXISTS FOR (n:{vertex_label}) ON (n.{property})");
    let row_count = gql_mutate_as_admin(env, &ddl, client_mutation_key);
    assert_eq!(
        row_count, 0,
        "CREATE INDEX DDL should return row_count 0, got {row_count}"
    );
}

/// Drop a named index via `DROP INDEX` (ADR 0009).
pub fn drop_vertex_property_index(
    env: &FederationEnv,
    index_name: &str,
    if_exists: bool,
    client_mutation_key: &str,
) {
    let ddl = if if_exists {
        format!("DROP INDEX {index_name} IF EXISTS")
    } else {
        format!("DROP INDEX {index_name}")
    };
    let row_count = gql_mutate_as_admin(env, &ddl, client_mutation_key);
    assert_eq!(
        row_count, 0,
        "DROP INDEX DDL should return row_count 0, got {row_count}"
    );
}

/// Inserts the unlabeled directed edge `source_local -> target_local` through the graph's E2E hook.
pub fn e2e_insert_edge(
    env: &FederationEnv,
    graph: Principal,
    source_local: u32,
    target_local: u32,
) {
    let _: () = update_as_router(
        env,
        graph,
        "e2e_insert_directed_edge",
        E2eInsertDirectedEdgeArgs {
            source_local_vertex_id: source_local,
            target_local_vertex_id: target_local,
        },
    );
}

/// Inserts the directed edge `source_local -> target_local` with label `edge_label_id`.
pub fn e2e_insert_edge_with_label(
    env: &FederationEnv,
    graph: Principal,
    source_local: u32,
    target_local: u32,
    edge_label_id: u16,
) {
    let _: () = update_as_router(
        env,
        graph,
        "e2e_insert_directed_edge_with_label",
        E2eInsertDirectedEdgeWithLabelArgs {
            source_local_vertex_id: source_local,
            target_local_vertex_id: target_local,
            edge_label_id,
        },
    );
}

/// Inserts a labeled directed edge carrying inline property bytes laid out by
/// `inline_property_profile`.
pub fn e2e_insert_directed_edge_with_inline_property(
    env: &FederationEnv,
    graph: Principal,
    source_local: u32,
    target_local: u32,
    edge_label_id: u16,
    inline_property_bytes: Vec<u8>,
    inline_property_profile: gleaph_graph_kernel::entry::EdgeInlinePropertyProfile,
) {
    let _: () = update_as_router(
        env,
        graph,
        "e2e_insert_directed_edge_with_inline_property",
        E2eInsertDirectedEdgeWithInlinePropertyArgs {
            source_local_vertex_id: source_local,
            target_local_vertex_id: target_local,
            edge_label_id,
            inline_property_bytes,
            inline_property_profile,
        },
    );
}

/// Inserts a labeled directed edge holding the integer `value` under `property_id`.
pub fn e2e_insert_directed_edge_with_property(
    env: &FederationEnv,
    graph: Principal,
    source_local: u32,
    target_local: u32,
    edge_label_id: u16,
    property_id: u32,
    value: i64,
) {
    let _: () = update_as_router(
        env,
        graph,
        "e2e_insert_directed_edge_with_property",
        E2eInsertDirectedEdgeWithPropertyArgs {
            source_local_vertex_id: source_local,
            target_local_vertex_id: target_local,
            edge_label_id,
            property_id,
            value,
        },
    );
}

/// Inserts a labeled undirected edge holding the integer `value` under `property_id`.
pub fn e2e_insert_undirected_edge_with_property(
    env: &FederationEnv,
    graph: Principal,
    source_local: u32,
    target_local: u32,
    edge_label_id: u16,
    property_id: u32,
    value: i64,
) {
    let _: () = update_as_router(
        env,
        graph,
        "e2e_insert_undirected_edge_with_property",
        E2eInsertUndirectedEdgeWithPropertyArgs {
            source_local_vertex_id: source_local,
            target_local_vertex_id: target_local,
            edge_label_id,
            property_id,
            value,
        },
    );
}

/// Enqueue forward-span compaction on `graph` and arm its maintenance timer
/// without an inline drain (PocketIC E2E hook; see the graph canister handler).
///
/// Leaves a `CompactVertexEdgeSpan` work item in the shard's stable deferred
/// queue so [`drain_maintenance_via_timer`] can drive the wasm async timer tick.
pub fn e2e_enqueue_forward_compaction(env: &FederationEnv, graph: Principal, local_vertex_id: u32) {
    let _: () = update_as_router(
        env,
        graph,
        "e2e_enqueue_forward_compaction",
        E2eEnqueueForwardCompactionArgs { local_vertex_id },
    );
}

/// Delete the directed edge `source -> target` on `graph`, flushing the index
/// posting removal, and leave a tombstone at its slot (PocketIC E2E hook).
pub fn e2e_delete_directed_edge_with_property(
    env: &FederationEnv,
    graph: Principal,
    source_local: u32,
    target_local: u32,
) {
    let _: () = update_as_router(
        env,
        graph,
        "e2e_delete_directed_edge_with_property",
        E2eDeleteDirectedEdgeArgs {
            source_local_vertex_id: source_local,
            target_local_vertex_id: target_local,
        },
    );
}

/// Reads the directed edge `source -> target`'s `property_id` value through the
/// reverse in-edge → edge-alias → canonical-forward path on `graph` (E2E hook).
///
/// Resolves at the *moved* canonical slot, so it surfaces a stale edge-alias
/// canonical target or an un-moved property sidecar after compaction — the
/// alias-resolved counterpart to the forward index-served lookup.
pub fn e2e_reverse_resolved_edge_property(
    env: &FederationEnv,
    graph: Principal,
    source_local: u32,
    target_local: u32,
    property_id: u32,
) -> Option<i64> {
    let bytes = env
        .pic
        .query_call(
            graph,
            env.router,
            "e2e_reverse_resolved_edge_property",
            Encode!(&E2eReverseResolvedEdgePropertyArgs {
                source_local_vertex_id: source_local,
                target_local_vertex_id: target_local,
                property_id,
            })
            .expect("encode e2e_reverse_resolved_edge_property"),
        )
        .unwrap_or_else(|e| panic!("e2e_reverse_resolved_edge_property on {graph}: {e:?}"));
    Decode!(&bytes, Result<Option<i64>, String>)
        .expect("decode e2e_reverse_resolved_edge_property")
        .expect("e2e_reverse_resolved_edge_property handler error")
}

/// Pending deferred-maintenance work items in `graph`'s stable queue (E2E hook).
pub fn e2e_maintenance_queue_len(env: &FederationEnv, graph: Principal) -> u64 {
    let bytes = env
        .pic
        .query_call(
            graph,
            env.router,
            "e2e_maintenance_queue_len",
            Encode!(&()).expect("encode e2e_maintenance_queue_len"),
        )
        .unwrap_or_else(|e| panic!("e2e_maintenance_queue_len on {graph}: {e:?}"));
    Decode!(&bytes, u64).expect("decode e2e_maintenance_queue_len")
}

/// Pending durable derived-index operations in `graph`'s Plan 0088 outbox.
pub fn e2e_derived_index_outbox_len(env: &FederationEnv, graph: Principal) -> u64 {
    let bytes = env
        .pic
        .query_call(
            graph,
            env.router,
            "e2e_derived_index_outbox_len",
            Encode!(&()).expect("encode e2e_derived_index_outbox_len"),
        )
        .unwrap_or_else(|e| panic!("e2e_derived_index_outbox_len on {graph}: {e:?}"));
    Decode!(&bytes, u64).expect("decode e2e_derived_index_outbox_len")
}

/// Pending repair-journal operations in `graph`'s stable memory (E2E hook).
pub fn e2e_repair_journal_len(env: &FederationEnv, graph: Principal) -> u64 {
    let bytes = env
        .pic
        .query_call(
            graph,
            env.router,
            "e2e_repair_journal_len",
            Encode!(&()).expect("encode e2e_repair_journal_len"),
        )
        .unwrap_or_else(|e| panic!("e2e_repair_journal_len on {graph}: {e:?}"));
    Decode!(&bytes, u64).expect("decode e2e_repair_journal_len")
}

/// Advance PocketIC time past the maintenance-timer floor delay and tick until
/// the graph shard's deferred-maintenance queue drains (timer-fire harness).
///
/// `ic-cdk-timers` one-shot timers do not fire until simulated time passes their
/// delay and the IC executes a round, and the async tick spans several
/// inter-canister hops (router catalog fetch, posting flush). Each outer round
/// advances time well past the 1s floor delay, then ticks enough times to let
/// the timer fire and its cross-canister calls settle. Panics if the queue is
/// still non-empty after the bounded number of rounds.
pub fn drain_maintenance_via_timer(env: &FederationEnv, graph: Principal) {
    use std::time::Duration;

    const MAX_ROUNDS: usize = 40;
    const TICKS_PER_ROUND: usize = 12;

    for _ in 0..MAX_ROUNDS {
        if e2e_maintenance_queue_len(env, graph) == 0
            && e2e_derived_index_outbox_len(env, graph) == 0
            && e2e_repair_journal_len(env, graph) == 0
        {
            return;
        }
        env.pic.advance_time(Duration::from_secs(2));
        for _ in 0..TICKS_PER_ROUND {
            env.pic.tick();
        }
    }
    assert_eq!(
        e2e_maintenance_queue_len(env, graph),
        0,
        "maintenance timer failed to drain the deferred queue within {MAX_ROUNDS} rounds"
    );
    assert_eq!(
        e2e_derived_index_outbox_len(env, graph),
        0,
        "maintenance timer failed to drain the derived-index outbox within {MAX_ROUNDS} rounds"
    );
    assert_eq!(
        e2e_repair_journal_len(env, graph),
        0,
        "maintenance timer failed to drain the repair journal within {MAX_ROUNDS} rounds"
    );
}

/// Router composite `gql_query` (parse → plan → shard dispatch) as the bootstrap admin principal.
pub fn gql_query_as_admin(env: &FederationEnv, query: &str) -> GqlQueryResult {
    gql_query_on_router(&env.pic, env.admin, env.router, query)
}

/// Router composite `gql_query` as admin with explicit parameter blob.
pub fn gql_query_with_params_as_admin(
    env: &FederationEnv,
    query: &str,
    params_blob: Vec<u8>,
) -> GqlQueryResult {
    gql_query_with_params_on_router(&env.pic, env.admin, env.router, query, params_blob)
}

/// Router composite `gql_query_page` (ADR 0158) as admin: the page after the cursor `after`.
///
/// # Errors
///
/// What the Router rejects the page with.
pub fn gql_query_page_as_admin(
    env: &FederationEnv,
    query: &str,
    params_blob: Vec<u8>,
    after: Option<Vec<u8>>,
) -> Result<GqlQueryResult, RouterError> {
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "gql_query_page",
            Encode!(
                &query.to_string(),
                &params_blob,
                &ReadMode::Eventual,
                &after
            )
            .expect("encode gql_query_page"),
        )
        .unwrap_or_else(|e| panic!("gql_query_page on router: {e:?}"));
    Decode!(
        &bytes,
        Result<GqlQueryResult, RouterError>
    )
    .unwrap_or_else(|err| panic!("decode gql_query_page: {err}"))
}

/// Router composite `gql_query` with explicit caller, router, and parameter blob.
pub fn gql_query_with_params_on_router(
    pic: &PocketIc,
    caller: Principal,
    router: Principal,
    query: &str,
    params_blob: Vec<u8>,
) -> GqlQueryResult {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = pic
        .query_call(
            router,
            caller,
            "gql_query",
            Encode!(&query.to_string(), &params_blob, &ReadMode::Eventual)
                .expect("encode gql_query"),
        )
        .unwrap_or_else(|e| panic!("gql_query on router: {e:?}"));
    match Decode!(&bytes, Result<GqlQueryResult, RouterError>) {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => panic!("gql_query rejected: {err:?}"),
        Err(err) => panic!("decode gql_query: {err}"),
    }
}

/// Router composite `gql_query` with explicit caller and router principals.
pub fn gql_query_on_router(
    pic: &PocketIc,
    caller: Principal,
    router: Principal,
    query: &str,
) -> GqlQueryResult {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = pic
        .query_call(
            router,
            caller,
            "gql_query",
            Encode!(&query.to_string(), &Vec::<u8>::new(), &ReadMode::Eventual)
                .expect("encode gql_query"),
        )
        .unwrap_or_else(|e| panic!("gql_query on router: {e:?}"));
    match Decode!(&bytes, Result<GqlQueryResult, RouterError>) {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => panic!("gql_query rejected: {err:?}"),
        Err(err) => panic!("decode gql_query: {err}"),
    }
}

/// Register a named prepared operation as the bootstrap admin principal through the batch API.
pub fn prepare_as_admin(env: &FederationEnv, name: &str, query: &str) {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "prepare",
            Encode!(&vec![gleaph_prepared_api::PreparedRegistration {
                name: name.to_string(),
                query: query.to_string(),
                metadata: None,
            }])
            .expect("encode prepare"),
        )
        .unwrap_or_else(|e| panic!("prepare on router: {e:?}"));
    match Decode!(&bytes, Result<(), RouterError>) {
        Ok(Ok(())) => {}
        Ok(Err(err)) => panic!("prepare rejected: {err:?}"),
        Err(err) => panic!("decode prepare: {err}"),
    }
}

/// Register a batch of prepared operations as the bootstrap admin principal; returns the Router
/// verdict so tests can assert rejection and all-or-nothing atomicity.
///
/// # Errors
///
/// Returns the Router's `RouterError` when it rejects the batch; none of its operations is
/// then registered. A failed call or an undecodable reply panics.
pub fn prepare_batch_as_admin(
    env: &FederationEnv,
    operations: &[gleaph_prepared_api::PreparedRegistration],
) -> Result<(), RouterError> {
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "prepare",
            Encode!(&operations.to_vec()).expect("encode prepare batch"),
        )
        .unwrap_or_else(|e| panic!("prepare on router: {e:?}"));
    match Decode!(&bytes, Result<(), RouterError>) {
        Ok(result) => result,
        Err(err) => panic!("decode prepare: {err}"),
    }
}

/// Shared publish-after-register helper (ADR 0074): issues
/// `GRANT EXECUTE ON PREPARED QUERY <name> TO <subject>` on the Router control path as
/// `caller`. `subject` is `PUBLIC` or a `PRINCIPAL '<text>'` clause. Registration no longer
/// auto-seeds anonymous execution; every fixture that executes anonymously flows through
/// this helper. Returns the Router verdict so tests can assert rejections of publications the
/// granter's own privileges do not cover.
///
/// `mutation_key` must be unique per logical invocation within one environment (ADR 0029
/// idempotency): reuse would replay the earlier verdict instead of executing.
///
/// # Errors
///
/// Returns the Router's `RouterError` when it rejects the grant, for example because `caller`
/// lacks the privilege to publish. A failed call or an undecodable reply panics.
pub fn publish_prepared_query_as(
    env: &FederationEnv,
    caller: Principal,
    name: &str,
    subject: &str,
    mutation_key: &str,
) -> Result<(), RouterError> {
    authorization_statement(
        env,
        caller,
        format!("GRANT EXECUTE ON PREPARED QUERY {name} TO {subject}"),
        mutation_key,
    )
}

/// Inverse of [`publish_prepared_query_as`]: issues
/// `REVOKE EXECUTE ON PREPARED QUERY <name> FROM <subject>` and returns the verdict, so
/// tests can assert exact-key misses (`NotFound`) as well as success.
///
/// # Errors
///
/// Returns the Router's `RouterError` when it rejects the revoke, such as
/// `RouterError::NotFound` when no publication matches. A failed call or an undecodable reply panics.
pub fn revoke_prepared_publication_as(
    env: &FederationEnv,
    caller: Principal,
    name: &str,
    subject: &str,
    mutation_key: &str,
) -> Result<(), RouterError> {
    authorization_statement(
        env,
        caller,
        format!("REVOKE EXECUTE ON PREPARED QUERY {name} FROM {subject}"),
        mutation_key,
    )
}

fn authorization_statement(
    env: &FederationEnv,
    caller: Principal,
    statement: String,
    mutation_key: &str,
) -> Result<(), RouterError> {
    let bytes = env
        .pic
        .update_call(
            env.router,
            caller,
            "gql_mutate",
            Encode!(
                &statement,
                &Vec::<u8>::new(),
                &mutation_request_as(env, caller, mutation_key)
            )
            .expect("encode gql_mutate"),
        )
        .unwrap_or_else(|e| panic!("gql_mutate on router ({statement}): {e:?}"));
    match Decode!(&bytes, Result<GqlQueryResult, RouterError>) {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(err)) => Err(err),
        Err(err) => panic!("decode gql_mutate ({statement}): {err}"),
    }
}

/// Read the stored source and metadata of one prepared operation as the bootstrap admin principal.
pub fn get_prepared_as_admin(
    env: &FederationEnv,
    name: &str,
) -> gleaph_prepared_api::PreparedOperationRecord {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "get_prepared",
            Encode!(&name.to_string()).expect("encode get_prepared"),
        )
        .unwrap_or_else(|e| panic!("get_prepared on router: {e:?}"));
    match Decode!(
        &bytes,
        Result<gleaph_prepared_api::PreparedOperationRecord, RouterError>
    ) {
        Ok(Ok(record)) => record,
        Ok(Err(err)) => panic!("get_prepared rejected: {err:?}"),
        Err(err) => panic!("decode get_prepared: {err}"),
    }
}

/// Read the prepared manifest for the default graph as the bootstrap admin principal.
pub fn list_prepared_as_admin(
    env: &FederationEnv,
    graph_name: &str,
) -> gleaph_prepared_api::PreparedManifest {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "list_prepared",
            Encode!(&graph_name.to_string()).expect("encode prepared_manifest"),
        )
        .unwrap_or_else(|e| panic!("prepared_manifest on router: {e:?}"));
    match Decode!(&bytes, Result<gleaph_prepared_api::PreparedManifest, RouterError>) {
        Ok(Ok(manifest)) => manifest,
        Ok(Err(err)) => panic!("prepared_manifest rejected: {err:?}"),
        Err(err) => panic!("decode prepared_manifest: {err}"),
    }
}

/// Execute a registered prepared query as `caller` with an explicit parameter blob.
pub fn prepared_query_with_params_as(
    env: &FederationEnv,
    caller: Principal,
    name: &str,
    params_blob: Vec<u8>,
) -> GqlQueryResult {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = env
        .pic
        .query_call(
            env.router,
            caller,
            "prepared_query",
            Encode!(
                &name.to_string(),
                &params_blob,
                &Option::<Vec<gleaph_prepared_api::PreparedSortSpec>>::None,
                &ReadMode::Eventual
            )
            .expect("encode prepared_query"),
        )
        .unwrap_or_else(|e| panic!("prepared_query on router: {e:?}"));
    match Decode!(&bytes, Result<GqlQueryResult, RouterError>) {
        Ok(Ok(result)) => result,
        Ok(Err(err)) => panic!("prepared_query rejected: {err:?}"),
        Err(err) => panic!("decode prepared_query: {err}"),
    }
}

/// Router composite `gql_query` as `caller`, returning the raw `Result` so a test can
/// assert the exact rejection reason when ad-hoc GQL is forbidden.
///
/// # Errors
///
/// Returns the Router's `RouterError` when it refuses or fails the query, for example when
/// `caller` may not run ad-hoc GQL. A failed call or an undecodable reply panics.
pub fn gql_query_as(
    env: &FederationEnv,
    caller: Principal,
    query: &str,
) -> Result<GqlQueryResult, RouterError> {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = env
        .pic
        .query_call(
            env.router,
            caller,
            "gql_query",
            Encode!(&query.to_string(), &Vec::<u8>::new(), &ReadMode::Eventual)
                .expect("encode gql_query"),
        )
        .unwrap_or_else(|e| panic!("gql_query on router: {e:?}"));
    Decode!(&bytes, Result<GqlQueryResult, RouterError>).expect("decode gql_query")
}

/// Router composite `gql_query` (ADR 0029) as admin with an explicit read-consistency mode.
///
/// Returns the raw `Result` so a test can assert both the served (`Ok`) and the retryable
/// projection-lag / rejected (`Err`) outcomes of the read barrier.
///
/// # Errors
///
/// Returns the Router's `RouterError` when it cannot serve the query at `read_mode`
/// (projection lag) or rejects it. A failed call or an undecodable reply panics.
pub fn gql_query_as_admin_with_read_mode(
    env: &FederationEnv,
    query: &str,
    read_mode: ReadMode,
) -> Result<GqlQueryResult, RouterError> {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "gql_query",
            Encode!(&query.to_string(), &Vec::<u8>::new(), &read_mode).expect("encode gql_query"),
        )
        .unwrap_or_else(|e| panic!("gql_query on router: {e:?}"));
    Decode!(&bytes, Result<GqlQueryResult, RouterError>).expect("decode gql_query")
}

/// Router `mutation_status` (ADR 0029) as the bootstrap admin principal. Returns the
/// raw `Result` so a test can assert both a found saga and the not-found error.
///
/// # Errors
///
/// Returns the Router's `RouterError`, such as `RouterError::NotFound` when no saga is
/// recorded for `client_mutation_key`. A failed call or an undecodable reply panics.
pub fn mutation_status_as_admin(
    env: &FederationEnv,
    logical_graph_name: &str,
    client_mutation_key: &str,
) -> Result<gleaph_router::types::MutationStatus, RouterError> {
    use gleaph_graph_kernel::federation::RouterError;
    use gleaph_router::types::MutationStatus;

    let graph_name = Some(logical_graph_name.to_owned());
    let bytes = env
        .pic
        .query_call(env.router, env.admin, "mutation_status", {
            let request = mutation_request(env, client_mutation_key);
            Encode!(&graph_name, &request.session, &request.seq).expect("encode mutation_status")
        })
        .unwrap_or_else(|e| panic!("mutation_status on router: {e:?}"));
    Decode!(&bytes, Result<MutationStatus, RouterError>).expect("decode mutation_status")
}

/// Test-only (`pocket-ic-e2e`): the status of bulk-load update row `(chunk, ordinal)` of the
/// admin's job started as request `client_bulk_key`.
///
/// # Errors
///
/// Returns the Router's `RouterError`: `NotAuthorized` when the admin lacks
/// `MANAGE_FEDERATION`; `NotFound` when the graph is unknown or hidden from the admin, when the
/// job's mutation session is unknown or belongs to another caller, or when no record exists for
/// the row; `GraphUnavailable` when the graph's provisioning is incomplete. A failed call or an
/// undecodable reply panics.
pub fn bulk_load_row_status_as_admin(
    env: &FederationEnv,
    logical_graph_name: &str,
    client_bulk_key: &str,
    chunk: u32,
    ordinal: u32,
) -> Result<gleaph_router::types::MutationStatus, RouterError> {
    use gleaph_graph_kernel::federation::RouterError;
    use gleaph_router::types::MutationStatus;

    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "test_bulk_load_row_status",
            Encode!(
                &logical_graph_name.to_string(),
                &bulk_job(env, client_bulk_key),
                &chunk,
                &ordinal
            )
            .expect("encode test_bulk_load_row_status"),
        )
        .unwrap_or_else(|e| panic!("test_bulk_load_row_status on router: {e:?}"));
    Decode!(&bytes, Result<MutationStatus, RouterError>).expect("decode test_bulk_load_row_status")
}

/// Router `atomic_insert_status` as the bootstrap admin. Returns the durable receipt, including
/// graph-scoped allocated vertex IDs, even when the original update response was lost.
///
/// # Errors
///
/// Returns the Router's `RouterError` when it holds no receipt for `client_mutation_key` or
/// rejects the read. A failed call or an undecodable reply panics.
pub fn atomic_insert_status_as_admin(
    env: &FederationEnv,
    logical_graph_name: &str,
    client_mutation_key: &str,
) -> Result<AtomicInsertResponse, RouterError> {
    use gleaph_graph_kernel::federation::RouterError;

    let graph_name = Some(logical_graph_name.to_owned());
    let bytes = env
        .pic
        .query_call(env.router, env.admin, "atomic_insert_status", {
            let request = mutation_request(env, client_mutation_key);
            Encode!(&graph_name, &request.session, &request.seq)
                .expect("encode atomic_insert_status")
        })
        .unwrap_or_else(|e| panic!("atomic_insert_status on router: {e:?}"));
    Decode!(&bytes, Result<AtomicInsertResponse, RouterError>).expect("decode atomic_insert_status")
}

/// Execute one Router atomic insert as the bootstrap admin.
///
/// # Errors
///
/// Returns the Router's `RouterError` when it rejects the insert. A failed call or an undecodable reply panics.
pub fn atomic_insert_as_admin(
    env: &FederationEnv,
    request: AtomicInsertRequest,
) -> Result<AtomicInsertResponse, RouterError> {
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "atomic_insert",
            Encode!(&resolve_named_atomic_insert(env, env.admin, request))
                .expect("encode atomic_insert"),
        )
        .unwrap_or_else(|e| panic!("atomic_insert on router: {e:?}"));
    Decode!(
        &bytes,
        Result<AtomicInsertResponse, RouterError>
    )
    .expect("decode atomic_insert")
}

/// `CREATE INDEX vertex_<label>_<property> IF NOT EXISTS FOR (n:<label>) ON (n.<property>)` on
/// [`GRAPH_NAME`] as the bootstrap admin.
pub fn index_vertex_property(env: &FederationEnv, vertex_label: &str, property: &str) {
    index_vertex_property_in_graph(env, GRAPH_NAME, vertex_label, property);
}

/// [`index_vertex_property`] on the logical graph `graph`, selected with `SESSION SET GRAPH`.
pub fn index_vertex_property_in_graph(
    env: &FederationEnv,
    graph: &str,
    vertex_label: &str,
    property: &str,
) {
    gql_mutate_as_admin(
        env,
        &format!(
            "SESSION SET GRAPH `{graph}` CREATE INDEX vertex_{vertex_label}_{property} IF NOT EXISTS \
             FOR (n:{vertex_label}) ON (n.{property})"
        ),
        &format!("index-vertex-{graph}-{vertex_label}-{property}"),
    );
}

/// The vector-index definitions of [`GRAPH_NAME`].
pub fn list_vector_indexes_as_admin(env: &FederationEnv) -> Vec<VectorIndexInfo> {
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "list_vector_indexes",
            Encode!(&GRAPH_NAME.to_string()).expect("encode list_vector_indexes"),
        )
        .expect("list_vector_indexes");
    Decode!(&bytes, Result<Vec<VectorIndexInfo>, RouterError>)
        .expect("decode list_vector_indexes")
        .expect("list_vector_indexes succeeds")
}

/// `CREATE VECTOR INDEX <embedding_name> FOR (n:<label>) ON n.<embedding_name>` with `f32`
/// encoding on [`GRAPH_NAME`] as the bootstrap admin, then assigns `target` when given. The SEARCH
/// name equals the embedding name. Returns the Router-allocated index id.
pub fn create_vector_index_as_admin(
    env: &FederationEnv,
    embedding_name: &str,
    label: &str,
    dims: u16,
    metric: VectorMetric,
    target: Option<Principal>,
) -> u32 {
    create_vector_index_with_encoding_as_admin(
        env,
        embedding_name,
        label,
        dims,
        metric,
        gleaph_graph_kernel::vector_index::VectorEncoding::F32,
        target,
    )
}

/// [`create_vector_index_as_admin`] with an explicit stored `encoding`.
pub fn create_vector_index_with_encoding_as_admin(
    env: &FederationEnv,
    embedding_name: &str,
    label: &str,
    dims: u16,
    metric: VectorMetric,
    encoding: gleaph_graph_kernel::vector_index::VectorEncoding,
    target: Option<Principal>,
) -> u32 {
    use gleaph_graph_kernel::vector_index::VectorEncoding;
    let metric = match metric {
        VectorMetric::L2Squared => "l2_squared",
        VectorMetric::Cosine => "cosine",
    };
    let encoding = match encoding {
        VectorEncoding::F32 => "f32",
        VectorEncoding::I8 => "i8",
        VectorEncoding::F16 => "f16",
        VectorEncoding::Bf16 => "bf16",
        VectorEncoding::U8 => "u8",
        VectorEncoding::Binary => "binary",
    };
    register_vector_index_as_admin(
        env,
        embedding_name,
        &format!(
            "CREATE VECTOR INDEX {embedding_name} FOR (n:{label}) ON n.{embedding_name} \
             OPTIONS {{ dimensions: {dims}, metric: '{metric}', encoding: '{encoding}', algorithm: 'ivf_flat' }}"
        ),
        target,
    )
}

/// `CREATE VECTOR INDEX <embedding_name> FOR (n:<label>) ON n.<embedding_name>` naming the embedding
/// `model` (cosine, `i8`), so `SEARCH ... FOR` takes a string. Assigns `target` when given and
/// returns the Router-allocated index id.
pub fn create_model_vector_index_as_admin(
    env: &FederationEnv,
    embedding_name: &str,
    label: &str,
    model: &str,
    target: Option<Principal>,
) -> u32 {
    register_vector_index_as_admin(
        env,
        embedding_name,
        &format!(
            "CREATE VECTOR INDEX {embedding_name} FOR (n:{label}) ON n.{embedding_name} \
             OPTIONS {{ model: '{model}', metric: 'cosine', encoding: 'i8', algorithm: 'ivf_flat' }}"
        ),
        target,
    )
}

/// [`create_model_vector_index_as_admin`] with `late_interaction`: each passage also keeps its
/// token vectors, encoded from the text property `source`, for `SEARCH ... RERANK ... ON
/// n.<source>` (ADR 0157).
pub fn create_late_vector_index_as_admin(
    env: &FederationEnv,
    embedding_name: &str,
    label: &str,
    model: &str,
    source: &str,
    target: Option<Principal>,
) -> u32 {
    register_vector_index_as_admin(
        env,
        embedding_name,
        &format!(
            "CREATE VECTOR INDEX {embedding_name} FOR (n:{label}) ON n.{embedding_name} \
             OPTIONS {{ model: '{model}', late_interaction: 'residual2_d64_c128', \
             source: '{source}', metric: 'cosine', encoding: 'i8', algorithm: 'ivf_flat' }}"
        ),
        target,
    )
}

/// Runs one `CREATE VECTOR INDEX` statement, finds the definition it added and assigns `target`.
fn register_vector_index_as_admin(
    env: &FederationEnv,
    embedding_name: &str,
    ddl: &str,
    target: Option<Principal>,
) -> u32 {
    let before: BTreeSet<u32> = list_vector_indexes_as_admin(env)
        .iter()
        .map(|info| info.index_id)
        .collect();
    gql_mutate_as_admin(env, ddl, &format!("create-vector-index-{embedding_name}"));
    let index_id = list_vector_indexes_as_admin(env)
        .iter()
        .map(|info| info.index_id)
        .find(|id| !before.contains(id))
        .expect("CREATE VECTOR INDEX adds one definition");
    if let Some(target) = target {
        let args = SetVectorIndexTargetArgs {
            logical_graph_name: GRAPH_NAME.to_string(),
            index_id,
            target,
        };
        let bytes = env
            .pic
            .update_call(
                env.router,
                env.admin,
                "set_vector_index_target",
                Encode!(&args).expect("encode set_vector_index_target"),
            )
            .expect("set_vector_index_target");
        Decode!(&bytes, Result<(), RouterError>)
            .expect("decode set_vector_index_target")
            .expect("set_vector_index_target succeeds");
    }
    index_id
}

/// Execute one durable Router bulk-load command as the bootstrap admin.
///
/// # Errors
///
/// Returns the Router's `RouterError` when it rejects the command. A trap, a failed call or
/// an undecodable reply panics; see [`bulk_load_as_admin_expect_trap`] for the trap case.
pub fn bulk_load_as_admin(
    env: &FederationEnv,
    command: BulkLoadCommand,
) -> Result<BulkLoadResponse, RouterError> {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "bulk_load",
            Encode!(&resolve_named_bulk_command(env, env.admin, command))
                .expect("encode bulk_load"),
        )
        .unwrap_or_else(|e| panic!("bulk_load on router: {e:?}"));
    Decode!(&bytes, Result<BulkLoadResponse, RouterError>).expect("decode bulk_load")
}

/// Execute one durable Router bulk-load command and require the ingress itself to trap.
pub fn bulk_load_as_admin_expect_trap(env: &FederationEnv, command: BulkLoadCommand) {
    let result = env.pic.update_call(
        env.router,
        env.admin,
        "bulk_load",
        Encode!(&resolve_named_bulk_command(env, env.admin, command)).expect("encode bulk_load"),
    );
    assert!(result.is_err(), "bulk_load should trap, got {result:?}");
}

/// Inspect the test-only durable Start allocation boundary for one bulk-load key.
pub fn bulk_load_start_probe_as_admin(
    env: &FederationEnv,
    logical_graph_name: &str,
    client_bulk_key: &str,
) -> (u64, Option<u64>, bool) {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "test_bulk_load_start_probe",
            Encode!(
                &logical_graph_name.to_string(),
                &bulk_job(env, client_bulk_key)
            )
            .expect("encode test_bulk_load_start_probe"),
        )
        .unwrap_or_else(|e| panic!("test_bulk_load_start_probe on router: {e:?}"));
    Decode!(&bytes, Result<(u64, Option<u64>, bool), RouterError>)
        .expect("decode test_bulk_load_start_probe")
        .unwrap_or_else(|err| panic!("test_bulk_load_start_probe rejected: {err:?}"))
}

/// Expand one publicly completed bulk-load receipt into the fixed 65-row deterministic GC fixture.
pub fn seed_bulk_load_gc_fixture_as_admin(
    env: &FederationEnv,
    logical_graph_name: &str,
    client_bulk_key: &str,
) {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "test_seed_bulk_load_gc_fixture",
            Encode!(
                &logical_graph_name.to_string(),
                &bulk_job(env, client_bulk_key)
            )
            .expect("encode test_seed_bulk_load_gc_fixture"),
        )
        .unwrap_or_else(|error| panic!("test_seed_bulk_load_gc_fixture: {error:?}"));
    Decode!(&bytes, Result<(), RouterError>)
        .expect("decode test_seed_bulk_load_gc_fixture")
        .unwrap_or_else(|error| panic!("test_seed_bulk_load_gc_fixture rejected: {error:?}"));
}

/// Drive exactly one production bulk receipt-GC step through the test-feature seam.
pub fn bulk_load_gc_step_as_admin(
    env: &FederationEnv,
    logical_graph_name: &str,
    client_bulk_key: &str,
) -> (u32, u32, bool) {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "test_bulk_load_gc_step",
            Encode!(
                &logical_graph_name.to_string(),
                &bulk_job(env, client_bulk_key)
            )
            .expect("encode test_bulk_load_gc_step"),
        )
        .unwrap_or_else(|error| panic!("test_bulk_load_gc_step: {error:?}"));
    Decode!(&bytes, Result<(u32, u32, bool), RouterError>)
        .expect("decode test_bulk_load_gc_step")
        .unwrap_or_else(|error| panic!("test_bulk_load_gc_step rejected: {error:?}"))
}

/// Observe the exact durable parent/receipt state without advancing bulk GC.
pub fn bulk_load_gc_probe_as_admin(
    env: &FederationEnv,
    logical_graph_name: &str,
    client_bulk_key: &str,
) -> (bool, Option<u32>, u32, Option<String>) {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "test_bulk_load_gc_probe",
            Encode!(
                &logical_graph_name.to_string(),
                &bulk_job(env, client_bulk_key)
            )
            .expect("encode test_bulk_load_gc_probe"),
        )
        .unwrap_or_else(|error| panic!("test_bulk_load_gc_probe: {error:?}"));
    Decode!(
        &bytes,
        Result<(bool, Option<u32>, u32, Option<String>), RouterError>
    )
    .expect("decode test_bulk_load_gc_probe")
    .unwrap_or_else(|error| panic!("test_bulk_load_gc_probe rejected: {error:?}"))
}

/// Read one bounded durable Router bulk-load status page of the admin's job started as request
/// `client_bulk_key` ([`bulk_job`]).
///
/// # Errors
///
/// Returns the Router's `RouterError` when it rejects the status read, as
/// [`bulk_load_job_status_as_admin`] does.
pub fn bulk_load_status_as_admin(
    env: &FederationEnv,
    logical_graph_name: &str,
    client_bulk_key: &str,
    receipt_cursor: Option<u32>,
    max_receipts: u32,
) -> Result<BulkLoadStatusPage, RouterError> {
    bulk_load_job_status_as_admin(
        env,
        logical_graph_name,
        bulk_job(env, client_bulk_key),
        receipt_cursor,
        max_receipts,
    )
}

/// Read one bounded durable Router bulk-load status page of `job` as the bootstrap admin.
///
/// # Errors
///
/// Returns the Router's `RouterError` when it rejects the status read, for example for an
/// unknown job. A failed call or an undecodable reply panics.
pub fn bulk_load_job_status_as_admin(
    env: &FederationEnv,
    logical_graph_name: &str,
    job: gleaph_router::types::BulkLoadJobId,
    receipt_cursor: Option<u32>,
    max_receipts: u32,
) -> Result<BulkLoadStatusPage, RouterError> {
    use gleaph_graph_kernel::federation::RouterError;

    let graph_name = Some(logical_graph_name.to_owned());
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "bulk_load_status",
            Encode!(&graph_name, &job, &receipt_cursor, &max_receipts)
                .expect("encode bulk_load_status"),
        )
        .unwrap_or_else(|e| panic!("bulk_load_status on router: {e:?}"));
    Decode!(&bytes, Result<BulkLoadStatusPage, RouterError>).expect("decode bulk_load_status")
}

/// Test-only (`pocket-ic-e2e`): inject a projection-lagging federated saga under `client_mutation_key`
/// referencing an already-committed `mutation_id` (e.g. a token from a prior idempotent DML). Used to
/// exercise the autonomous recovery driver's `ProjectionPending` -> `Completed` convergence.
pub fn test_inject_projection_pending_saga(
    env: &FederationEnv,
    logical_graph_name: &str,
    client_mutation_key: &str,
    mutation_id: u64,
    row_count: u64,
) {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "test_inject_projection_pending_saga",
            {
                let request = mutation_request(env, client_mutation_key);
                Encode!(
                    &logical_graph_name.to_string(),
                    &request.session,
                    &request.seq,
                    &mutation_id,
                    &row_count
                )
                .expect("encode test_inject_projection_pending_saga")
            },
        )
        .unwrap_or_else(|e| panic!("test_inject_projection_pending_saga on router: {e:?}"));
    match Decode!(&bytes, Result<(), RouterError>) {
        Ok(Ok(())) => {}
        Ok(Err(err)) => panic!("test_inject_projection_pending_saga rejected: {err:?}"),
        Err(err) => panic!("decode test_inject_projection_pending_saga: {err:?}"),
    }
}

/// Test-only (`pocket-ic-e2e`): declare a uniqueness constraint (ADR 0030). Public `CREATE`/`DROP
/// CONSTRAINT` DDL stays `NotImplemented` (CREATE pending the publication decision, DROP pending a
/// dedicated lifecycle), so the E2E suite reaches the admin-authorized, declare-on-empty store
/// path through this seam. The constraint must be declared on a **brand-new** vertex label
/// (declare-on-empty) — call it before inserting any such vertex.
pub fn test_declare_unique_constraint(
    env: &FederationEnv,
    logical_graph_name: &str,
    constraint_name: &str,
    label: &str,
    property: &str,
) {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "test_declare_unique_constraint",
            Encode!(
                &logical_graph_name.to_string(),
                &constraint_name.to_string(),
                &label.to_string(),
                &property.to_string()
            )
            .expect("encode test_declare_unique_constraint"),
        )
        .unwrap_or_else(|e| panic!("test_declare_unique_constraint on router: {e:?}"));
    match Decode!(&bytes, Result<(), RouterError>) {
        Ok(Ok(())) => {
            // The declaration seam intentionally checks that the label is absent. Once the
            // constraint exists, publish the normal GQL label/property catalog entries so later
            // DML carries the declared ids.
            ensure_vertex_label(env, label);
            ensure_property(env, property);
        }
        Ok(Err(err)) => panic!("test_declare_unique_constraint rejected: {err:?}"),
        Err(err) => panic!("decode test_declare_unique_constraint: {err:?}"),
    }
}

/// Test-only (`pocket-ic-e2e`): invoke the constraint-declaration seam as an arbitrary `sender`,
/// returning the router's `Result` so callers can assert the admin guard rejects non-admins.
///
/// # Errors
///
/// Returns the Router's `RouterError` when it rejects the declaration, such as when `sender`
/// is not an admin. A failed call or an undecodable reply panics.
pub fn test_declare_unique_constraint_as(
    env: &FederationEnv,
    sender: Principal,
    logical_graph_name: &str,
    constraint_name: &str,
    label: &str,
    property: &str,
) -> Result<(), RouterError> {
    let bytes = env
        .pic
        .update_call(
            env.router,
            sender,
            "test_declare_unique_constraint",
            Encode!(
                &logical_graph_name.to_string(),
                &constraint_name.to_string(),
                &label.to_string(),
                &property.to_string()
            )
            .expect("encode test_declare_unique_constraint"),
        )
        .unwrap_or_else(|e| panic!("test_declare_unique_constraint on router: {e:?}"));
    Decode!(
        &bytes,
        Result<(), RouterError>
    )
    .expect("decode test_declare_unique_constraint")
}

/// Advance simulated time past the ADR 0030 reclaim eligibility window
/// (`UNIQUE_RESERVATION_TTL_NS`, 30 min) and tick repeatedly so the recovery timer's reclaim driver
/// (Driver 1) becomes eligible to act on an overdue `Reserved` reservation. Use for the
/// failure-injection reclaim/Cancel paths; for the prompt projection/effect drivers
/// [`run_router_recovery_timer`] is enough.
pub fn run_router_recovery_after_reservation_ttl(env: &FederationEnv) {
    use std::time::Duration;

    // Jump just past the 30-minute reservation TTL so the next reclaim scan finds the entry overdue.
    env.pic.advance_time(Duration::from_secs(31 * 60));
    for _ in 0..40 {
        env.pic.advance_time(Duration::from_secs(3));
        for _ in 0..12 {
            env.pic.tick();
        }
    }
}

/// Advance simulated time past every time window a journal-lifetime test must show is **not** what
/// evicts the Graph's mutation journal: the router mutation session lease (`MUTATION_SESSION_LEASE_NS`,
/// 1 day), the router key TTL (7 days) and the old 9-day graph journal window. Graph journal entries
/// go only once the Router's retired watermark passes them, so time alone evicts nothing there; a
/// subsequent router key sweep does treat every released record as age-expired. Ticks once; callers
/// drive convergence.
pub fn advance_past_journal_eviction(env: &FederationEnv) {
    use std::time::Duration;

    // 9 days + 1h margin — past the 1-day session lease and the 7-day router key TTL.
    env.pic
        .advance_time(Duration::from_secs(9 * 24 * 60 * 60 + 60 * 60));
    env.pic.tick();
}

/// Arm (or clear, with `0`) the graph shard's ADR 0030 unique-effect ack fault (PocketIC E2E seam),
/// so the failure-injection suite can trap the Router's `Acquire` ack and exercise re-ack
/// recovery. Called with the router principal as sender (the shard's control-plane guard).
pub fn arm_graph_unique_ack_fault(env: &FederationEnv, shard: Principal, code: u8) {
    let _: () = update_as_router(env, shard, "e2e_arm_unique_ack_fault", code);
}

/// Arm (or clear, with `0`) the graph shard's one-shot ordered post-commit response-loss fault.
/// Arming and clearing both reset the ordered dispatch counter and reject-next marker.
pub fn arm_graph_ordered_response_loss(env: &FederationEnv, shard: Principal, code: u8) {
    let _: () = update_as_router(env, shard, "e2e_arm_ordered_response_loss", code);
}

/// Return the ordered dispatch counter and reject-next marker from the Graph E2E seam.
pub fn graph_ordered_dispatch_state(env: &FederationEnv, shard: Principal) -> (u64, bool) {
    query_as_router(env, shard, "e2e_ordered_dispatch_state", ())
}

/// Count of currently pinned (un-acked) unique effects in a graph shard's outbox (PocketIC E2E).
pub fn graph_unique_outbox_len(env: &FederationEnv, shard: Principal) -> u64 {
    query_as_router(env, shard, "e2e_unique_outbox_len", ())
}

/// Count of entries in a graph shard's mutation journal (PocketIC E2E).
pub fn graph_mutation_journal_len(env: &FederationEnv, shard: Principal) -> u64 {
    query_as_router(env, shard, "e2e_mutation_journal_len", ())
}

/// Remove every graph mutation-journal entry below the shard's retired watermark (the Router's, as
/// last carried by a retirement) and return the remaining entry count (PocketIC E2E).
pub fn evict_graph_mutation_journal(env: &FederationEnv, shard: Principal) -> u64 {
    update_as_router(env, shard, "e2e_evict_mutation_journal", ())
}

/// Whether a graph shard's mutation journal still holds an entry for `mutation_id`.
pub fn graph_mutation_journal_has(
    env: &FederationEnv,
    shard: Principal,
    mutation_id: gleaph_graph_kernel::plan_exec::MutationId,
) -> bool {
    let (entry,): (Option<gleaph_graph_kernel::plan_exec::GraphMutationJournalEntryWire>,) =
        pocket_ic::update_candid_as(
            &env.pic,
            shard,
            env.router,
            "get_mutation_journal_entry",
            (mutation_id,),
        )
        .unwrap_or_else(|e| panic!("get_mutation_journal_entry on {shard}: {e:?}"));
    entry.is_some()
}

// --- two-shard (`install_federation`) FederatedTcc helpers (ADR 0030) ---
//
// Single-shard constraints freeze to the `ShardLocalGlobal` fast path, which bypasses the
// federated reservation / outbox / ack machinery. Tests that exercise that machinery must run on a
// two-shard graph (`install_federation`), where a constrained value routes by hash to *one* of the
// two shards. These helpers act on *both* shards so a test stays agnostic to which one owns the value.

/// Arm/clear the unique-ack fault on both shards of a two-shard federation (PocketIC E2E).
pub fn arm_graph_unique_ack_fault_all_shards(env: &FederationEnv, code: u8) {
    arm_graph_unique_ack_fault(env, env.graph_source, code);
    arm_graph_unique_ack_fault(env, env.graph_dest, code);
}

/// Sum of currently pinned (un-acked) unique effects across both shards (PocketIC E2E).
pub fn graph_unique_outbox_len_all_shards(env: &FederationEnv) -> u64 {
    graph_unique_outbox_len(env, env.graph_source) + graph_unique_outbox_len(env, env.graph_dest)
}

/// Sum of mutation-journal entries across both shards (PocketIC E2E).
pub fn graph_mutation_journal_len_all_shards(env: &FederationEnv) -> u64 {
    graph_mutation_journal_len(env, env.graph_source)
        + graph_mutation_journal_len(env, env.graph_dest)
}

/// Evict the mutation journal on both shards and return the summed remaining entry count (PocketIC E2E).
pub fn evict_graph_mutation_journal_all_shards(env: &FederationEnv) -> u64 {
    evict_graph_mutation_journal(env, env.graph_source)
        + evict_graph_mutation_journal(env, env.graph_dest)
}

/// Stop both shards of a two-shard federation so a constrained value's canonical dispatch fails no
/// matter which shard owns it (PocketIC E2E).
pub fn stop_graph_shards_all(env: &FederationEnv) {
    stop_graph_shard(env, env.graph_source);
    stop_graph_shard(env, env.graph_dest);
}

/// Start both shards of a two-shard federation (PocketIC E2E).
pub fn start_graph_shards_all(env: &FederationEnv) {
    start_graph_shard(env, env.graph_source);
    start_graph_shard(env, env.graph_dest);
}

/// Test-only (`pocket-ic-e2e`): force a `Reserved` reservation for `(label, property, value)` into
/// `Reclaiming` (admin). Returns whether the transition happened. See `gleaph_router` `test_fault`
/// neighbours; used by the ADR 0030 reclaim-during-retry fence test.
pub fn test_force_reclaiming(
    env: &FederationEnv,
    logical_graph_name: &str,
    label: &str,
    property: &str,
    value: &str,
) -> bool {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "test_force_reclaiming",
            Encode!(
                &logical_graph_name.to_string(),
                &label.to_string(),
                &property.to_string(),
                &value.to_string()
            )
            .expect("encode test_force_reclaiming"),
        )
        .unwrap_or_else(|e| panic!("test_force_reclaiming on router: {e:?}"));
    Decode!(&bytes, Result<bool, RouterError>)
        .expect("decode test_force_reclaiming")
        .unwrap_or_else(|err| panic!("test_force_reclaiming rejected: {err:?}"))
}

/// Run one full expired-client-mutation-key sweep pass (admin) and return how many records it
/// evicted. A record pinned by a non-terminal reservation or a pending unique-effect row must not be
/// evicted (ADR 0030 GC pin).
pub fn sweep_mutation_keys(env: &FederationEnv, max_scan: u32) -> u32 {
    use gleaph_graph_kernel::federation::RouterError;

    use gleaph_router::types::{AdminSweepMutationKeysStepArgs, AdminSweepMutationKeysStepResult};

    let args = AdminSweepMutationKeysStepArgs {
        start_after: None,
        max_scan,
    };
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "sweep_expired_mutation_keys",
            Encode!(&args).expect("encode admin_sweep_expired_client_mutation_keys"),
        )
        .unwrap_or_else(|e| panic!("admin_sweep_expired_client_mutation_keys on router: {e:?}"));
    let result = Decode!(&bytes, Result<AdminSweepMutationKeysStepResult, RouterError>)
        .expect("decode admin_sweep_expired_client_mutation_keys")
        .unwrap_or_else(|err| panic!("admin_sweep_expired_client_mutation_keys rejected: {err:?}"));
    result.removed
}

/// Advance simulated time and tick so the router's autonomous recovery timer fires
/// (ADR 0029).
pub fn run_router_recovery_timer(env: &FederationEnv) {
    use std::time::Duration;

    for _ in 0..6 {
        env.pic.advance_time(Duration::from_secs(3));
        for _ in 0..12 {
            env.pic.tick();
        }
    }
}

/// Stop a graph-shard canister to simulate a crashed / unavailable shard mid-saga
/// (federated-saga recovery tests). Canisters are created with the anonymous controller, so the
/// management call is sent as `None` (anonymous).
pub fn stop_graph_shard(env: &FederationEnv, shard: Principal) {
    env.pic
        .stop_canister(shard, None)
        .unwrap_or_else(|e| panic!("stop graph shard {shard}: {e:?}"));
}

/// Restart a previously [`stop_graph_shard`]-ed graph-shard canister.
pub fn start_graph_shard(env: &FederationEnv, shard: Principal) {
    env.pic
        .start_canister(shard, None)
        .unwrap_or_else(|e| panic!("start graph shard {shard}: {e:?}"));
}

/// Admin query: per-graph `ElementIdEncodingKey` bytes from router runtime config (ADR 0019).
pub fn graph_element_id_encoding_key(
    pic: &PocketIc,
    caller: Principal,
    router: Principal,
    logical_graph_name: &str,
) -> gleaph_graph_kernel::federation::ElementIdEncodingKey {
    use gleaph_graph_kernel::federation::{ElementIdEncodingKey, RouterError};

    let bytes = pic
        .query_call(
            router,
            caller,
            "get_id_encoding_key",
            Encode!(&logical_graph_name.to_string()).expect("encode graph_element_id_encoding_key"),
        )
        .unwrap_or_else(|e| panic!("graph_element_id_encoding_key on router: {e:?}"));
    match Decode!(&bytes, Result<[u8; 16], RouterError>) {
        Ok(Ok(key)) => ElementIdEncodingKey(key),
        Ok(Err(err)) => panic!("graph_element_id_encoding_key rejected: {err:?}"),
        Err(err) => panic!("decode graph_element_id_encoding_key: {err}"),
    }
}

/// Insert one `User` vertex through the real Router GQL path so Router label stats and the
/// Graph mutation journal are updated together. Returns the local/global id for vector helpers.
pub fn gql_insert_user_vertex(env: &FederationEnv, client_key: &str) -> E2eInsertVertexResult {
    use gleaph_graph_kernel::path::GraphPathVertexId;

    gql_mutate_as_admin(env, "INSERT (:User)", client_key);
    let result = gql_query_as_admin(env, "MATCH (u:User) RETURN ELEMENT_ID(u) AS id");
    let encoding_key = graph_element_id_encoding_key(&env.pic, env.admin, env.router, GRAPH_NAME);
    let bytes = element_id_bytes_from_gql_result(&result, "id");
    let global_vertex_id = GraphPathVertexId::try_from_slice(bytes.as_ref())
        .expect("decode User ELEMENT_ID bytes")
        .decode_global(&encoding_key);
    E2eInsertVertexResult {
        local_vertex_id: global_vertex_id.local_vertex_id.raw(),
        global_vertex_id,
    }
}

/// Insert one vertex on `graph` with the router as update caller (federation e2e).
pub fn e2e_insert_vertex_via_router(
    pic: &PocketIc,
    router: Principal,
    graph: Principal,
) -> E2eInsertVertexResult {
    let bytes = pic
        .update_call(
            graph,
            router,
            "e2e_insert_vertex",
            Encode!(&()).expect("encode e2e_insert_vertex"),
        )
        .unwrap_or_else(|e| panic!("e2e_insert_vertex on {graph}: {e:?}"));
    match Decode!(&bytes, Result<E2eInsertVertexResult, String>) {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => panic!("e2e_insert_vertex rejected: {err}"),
        Err(err) => panic!("decode e2e_insert_vertex: {err}"),
    }
}

/// Decode the first row's bytes column from a router `gql_query` `rows_blob` projection.
pub fn element_id_bytes_from_gql_result(result: &GqlQueryResult, column: &str) -> Vec<u8> {
    use gleaph_gql_ic::GqlWireRows;
    use leaph_gql::Value;

    let rows_blob = result
        .rows_blob
        .as_ref()
        .unwrap_or_else(|| panic!("gql_query should return rows_blob for ELEMENT_ID projection"));
    let wire = GqlWireRows::decode_blob(rows_blob).expect("decode rows_blob");
    assert_eq!(wire.rows.len(), 1, "expected one ELEMENT_ID row");
    let row = wire
        .rows
        .into_iter()
        .next()
        .expect("one row")
        .try_into_value_row()
        .expect("wire row to value row");
    let Value::Bytes(id_bytes) = row.get(column).unwrap_or_else(|| {
        panic!(
            "expected ELEMENT_ID bytes in column {column}, got {:?}",
            row.get(column)
        )
    }) else {
        panic!(
            "expected ELEMENT_ID bytes in column {column}, got {:?}",
            row.get(column)
        );
    };
    id_bytes.clone()
}

/// Per-graph encoding key bytes for a federation env's registered graph name.
pub fn federation_graph_element_id_encoding_key_bytes(env: &FederationEnv) -> [u8; 16] {
    graph_element_id_encoding_key(&env.pic, env.admin, env.router, GRAPH_NAME).0
}

/// Applies the `User` vertex-type DDL using a single-stage inline schema binding
/// (`CREATE GRAPH <graph> { NODE ... }`) so vector-index registration labels resolve in the Router's
/// vertex-label catalog.
pub fn ensure_user_graph_type(env: &FederationEnv) {
    gql_mutate_as_admin(
        env,
        "CREATE GRAPH gleaph.pocket_ic { NODE User AS user }",
        "pocket_ic_test_ensure_user_graph_type",
    );
}

/// Resolves the `User` vertex-label id for the registered graph (created by [`ensure_user_graph_type`])
/// so vector-ingestion tests can insert a `User`-labeled vertex (the graph-side label requirement of
/// a vector index registered against the `User` label).
pub fn user_vertex_label_id(env: &FederationEnv) -> u16 {
    use gleaph_graph_kernel::entry::VertexLabelId;
    use gleaph_graph_kernel::federation::RouterError;
    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "lookup_vertex_label_id",
            Encode!(&GRAPH_NAME.to_string(), &"User".to_string()).expect("encode"),
        )
        .expect("lookup_vertex_label_id");
    let result: Result<VertexLabelId, RouterError> =
        Decode!(&bytes, Result<VertexLabelId, RouterError>).expect("decode");
    result
        .expect("User label must exist after ensure_user_graph_type")
        .raw()
}

/// Wire the vector canister `vector` of an existing vector index on [`GRAPH_NAME`]: enables global
/// vector dispatch, points the graph shard at `vector`, and attaches the shard bidirectionally.
pub fn activate_vector_target(env: &FederationEnv, vector: Principal) {
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "set_vector_dispatch_enabled",
            Encode!(&true).expect("encode admin_set_vector_dispatch_activation"),
        )
        .expect("set_vector_dispatch_enabled");
    let _: () = Decode!(&bytes, Result<(), RouterError>)
        .expect("decode admin_set_vector_dispatch_activation")
        .expect("dispatch activation succeeds");

    let graph_id = {
        let bytes = env
            .pic
            .query_call(
                env.router,
                env.admin,
                "get_graph_id",
                Encode!(&GRAPH_NAME.to_string()).expect("encode lookup_graph_id"),
            )
            .expect("get_graph_id");
        Decode!(
            &bytes,
            Result<GraphId, RouterError>
        )
        .expect("decode lookup_graph_id")
        .expect("graph id found")
    };

    let bytes = env
        .pic
        .update_call(
            env.graph_source,
            env.router,
            "admin_set_vector_canister",
            Encode!(&vector).expect("encode admin_set_vector_canister"),
        )
        .expect("admin_set_vector_canister");
    let _: () = Decode!(&bytes, Result<(), String>)
        .expect("decode admin_set_vector_canister")
        .expect("graph accepts vector routing");

    let bytes = env
        .pic
        .update_call(
            vector,
            env.router,
            "admin_attach_shard_canister",
            Encode!(&graph_id, &ShardId::new(0), &env.graph_source).expect("encode vector attach"),
        )
        .expect("vector admin_attach_shard_canister");
    let _: () = Decode!(&bytes, Result<(), String>)
        .expect("decode vector attach")
        .expect("vector accepts shard");

    let attach_args = AdminAttachVectorIndexShardArgs {
        logical_graph_name: GRAPH_NAME.to_string(),
        shard_id: ShardId::new(0),
        vector_canister: vector,
    };
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "attach_vector_shard",
            Encode!(&attach_args).expect("encode admin_attach_vector_index_shard"),
        )
        .expect("attach_vector_shard");
    let _: () = Decode!(&bytes, Result<(), RouterError>)
        .expect("decode admin_attach_vector_index_shard")
        .expect("router attaches shard");
}

/// Encode a deterministic `f32` embedding vector into little-endian bytes.
pub fn encode_f32_embedding(values: &[f32]) -> Vec<u8> {
    values
        .iter()
        .flat_map(|v| v.to_le_bytes().to_vec())
        .collect()
}

/// Ingest every Post embedding from the canonical social manifest through Router's canonical
/// ingestion boundary. `embeddings` is the `embeddings` object from the generated social seeds
/// artifact, keyed by Post application `source_id`. IDs must come from exact-replayed bulk receipts.
pub fn ingest_social_embeddings(
    env: &FederationEnv,
    source_ids: &std::collections::BTreeMap<String, Vec<u8>>,
    embeddings: &serde_json::Value,
) {
    use gleaph_router::types::{
        AdminIngestVertexEmbeddingBatchArgs, AdminIngestVertexEmbeddingBatchItem,
    };

    let embeddings = embeddings
        .as_object()
        .expect("social embeddings must be a JSON object");
    let mut items: Vec<(String, AdminIngestVertexEmbeddingBatchItem)> = Vec::new();
    for (source_id, meta) in embeddings {
        let encoded = source_ids
            .get(source_id)
            .unwrap_or_else(|| panic!("missing replay-proven ID for {source_id}"))
            .clone();
        let values: Vec<f32> = meta["values"]
            .as_array()
            .unwrap_or_else(|| panic!("embedding values for {source_id} must be an array"))
            .iter()
            .map(|v| {
                v.as_f64()
                    .unwrap_or_else(|| panic!("embedding value for {source_id} must be a number"))
                    as f32
            })
            .collect();
        items.push((
            source_id.clone(),
            AdminIngestVertexEmbeddingBatchItem {
                encoded_vertex_id: encoded,
                values,
                late: None,
            },
        ));
    }
    let args = AdminIngestVertexEmbeddingBatchArgs {
        logical_graph_name: GRAPH_NAME.to_string(),
        embedding_name: "post_vec".to_string(),
        model: None,
        model_image: None,
        items: items.iter().map(|(_, item)| item.clone()).collect(),
    };
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "ingest_vertex_embeddings",
            Encode!(&args).expect("encode ingest_vertex_embeddings"),
        )
        .expect("ingest_vertex_embeddings");
    let results: Result<
        Vec<Result<gleaph_graph_kernel::vector_index::VertexEmbeddingIngestionResult, String>>,
        RouterError,
    > = Decode!(
        &bytes,
        Result<
            Vec<Result<gleaph_graph_kernel::vector_index::VertexEmbeddingIngestionResult, String>>,
            RouterError,
        >
    )
    .expect("decode ingest_vertex_embeddings");
    let results = results.expect("ingest_vertex_embeddings succeeds");
    assert_eq!(
        results.len(),
        items.len(),
        "batch ingestion returns one result per item"
    );
    for ((demo_id, _), outcome) in items.into_iter().zip(results) {
        let outcome = outcome.unwrap_or_else(|e| panic!("embedding ingestion for {demo_id}: {e}"));
        assert_eq!(
            outcome.embedding_version, 1,
            "first canonical write for {demo_id} must be version 1"
        );
        assert!(
            matches!(
                outcome.projection_outcome,
                VertexEmbeddingProjectionOutcome::Applied
            ),
            "embedding projection for {demo_id} must be applied on activated index"
        );
    }
}

/// Router composite `gql_query` expected to fail (e.g. after DROP INDEX removes federated anchor).
pub fn gql_query_as_admin_expect_err(env: &FederationEnv, query: &str) -> RouterError {
    use gleaph_graph_kernel::federation::RouterError;

    let bytes = env
        .pic
        .query_call(
            env.router,
            env.admin,
            "gql_query",
            Encode!(&query.to_string(), &Vec::<u8>::new(), &ReadMode::Eventual)
                .expect("encode gql_query"),
        )
        .unwrap_or_else(|e| panic!("gql_query on router: {e:?}"));
    match Decode!(&bytes, Result<GqlQueryResult, RouterError>) {
        Ok(Err(err)) => err,
        Ok(Ok(result)) => panic!("gql_query should fail, got {result:?}"),
        Err(err) => panic!("decode gql_query: {err}"),
    }
}

/// Gleaph extension DDL on the update path, expected to fail.
pub fn gql_mutate_as_admin_expect_err(
    env: &FederationEnv,
    query: &str,
    client_mutation_key: &str,
) -> RouterError {
    use gleaph_graph_kernel::federation::RouterError;

    let query = query.to_string();
    let params: Vec<u8> = Vec::new();
    let _mutation_key = client_mutation_key.to_string();
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "gql_mutate",
            Encode!(&query, &params, &mutation_request(env, client_mutation_key))
                .expect("encode gql_mutate"),
        )
        .unwrap_or_else(|e| panic!("gql_mutate on router: {e:?}"));
    match Decode!(&bytes, Result<GqlQueryResult, RouterError>) {
        Ok(Err(err)) => err,
        Ok(Ok(result)) => {
            panic!("gql_mutate should fail, got row_count {}", result.row_count)
        }
        Err(err) => panic!("decode gql_mutate: {err}"),
    }
}

/// Test-only (`pocket-ic-e2e`): arm (or clear, with `0`) an ADR 0030 write-path fault injection on
/// the router (admin). See `gleaph_router::test_fault`.
pub fn arm_router_fault(env: &FederationEnv, code: u8) {
    let bytes = env
        .pic
        .update_call(
            env.router,
            env.admin,
            "test_arm_fault",
            Encode!(&code).expect("encode test_arm_fault"),
        )
        .unwrap_or_else(|e| panic!("test_arm_fault on router: {e:?}"));
    Decode!(
        &bytes,
        Result<(), RouterError>
    )
    .expect("decode test_arm_fault")
    .unwrap_or_else(|err| panic!("test_arm_fault rejected: {err:?}"));
}

/// Run `gql_mutate` as admin expecting the message itself to **trap** (an injected
/// fault), i.e. the ingress is rejected rather than returning an application `Result`.
pub fn gql_mutate_as_admin_expect_trap(
    env: &FederationEnv,
    query: &str,
    client_mutation_key: &str,
) {
    let result = env.pic.update_call(
        env.router,
        env.admin,
        "gql_mutate",
        Encode!(
            &query.to_string(),
            &Vec::<u8>::new(),
            &mutation_request(env, client_mutation_key)
        )
        .expect("encode gql_mutate"),
    );
    assert!(
        result.is_err(),
        "expected the injected fault to trap the ingress, got Ok({:?})",
        result.ok().map(|bytes| bytes.len())
    );
}

/// Submit two `gql_mutate` ingress messages (as admin) **before** executing any round,
/// then drive rounds so they interleave (each yields at its dispatch `await`). Returns both decoded
/// application results so a caller can assert exactly one winner. Used for the ADR 0030 true
/// concurrent same-value conflict test.
pub fn gql_mutate_pair_concurrent_as_admin(
    env: &FederationEnv,
    query_a: &str,
    key_a: &str,
    query_b: &str,
    key_b: &str,
) -> (
    Result<GqlQueryResult, RouterError>,
    Result<GqlQueryResult, RouterError>,
) {
    let encode = |query: &str, key: &str| {
        Encode!(
            &query.to_string(),
            &Vec::<u8>::new(),
            &mutation_request(env, key)
        )
        .expect("encode gql_mutate")
    };
    let msg_a = env
        .pic
        .submit_call(env.router, env.admin, "gql_mutate", encode(query_a, key_a))
        .expect("submit gql_mutate a");
    let msg_b = env
        .pic
        .submit_call(env.router, env.admin, "gql_mutate", encode(query_b, key_b))
        .expect("submit gql_mutate b");
    // Both ingress messages are now queued; ticking executes them in interleaved rounds.
    for _ in 0..60 {
        env.pic.tick();
    }
    let result_a = match env.pic.await_call(msg_a) {
        Ok(bytes) => Decode!(
            &bytes,
            Result<GqlQueryResult, RouterError>
        )
        .expect("decode gql_mutate a"),
        Err(reject) => panic!("concurrent ingress a unexpectedly trapped: {reject:?}"),
    };
    let result_b = match env.pic.await_call(msg_b) {
        Ok(bytes) => Decode!(
            &bytes,
            Result<GqlQueryResult, RouterError>
        )
        .expect("decode gql_mutate b"),
        Err(reject) => panic!("concurrent ingress b unexpectedly trapped: {reject:?}"),
    };
    (result_a, result_b)
}

// const SOCIAL_LOAD_JSON: &str =
//     include_str!("../../../demo/social/seeds/vertices.jsonl");

const UPGRADE_FIXTURE_QUERY: &str = "\
MATCH ()-[e:UPGRADE_EDGE]->() WHERE e.fixture_edge_id IS NOT NULL \
RETURN e.fixture_edge_id AS edge_id, e.fixture_kind AS edge_kind \
ORDER BY edge_id";

/// Seed a 26-edge fan-out fixture through Router `gql_mutate`.
pub fn seed_upgrade_fixture_graph(env: &FederationEnv) {
    let source_query = "INSERT (:UpgradeSource {fixture_id: 'source', fixture_kind: 'upgrade'})";
    let row_count = gql_mutate_as_admin(env, source_query, "upgrade-fixture-source");
    assert_eq!(row_count, 0, "source seed should not return rows");
    drain_maintenance_via_timer(env, env.graph_source);

    for index in 0..26 {
        let edge_id = format!("edge-{index:02}");
        let gql = format!(
            "MATCH (a:UpgradeSource {{fixture_id: 'source'}}) RETURN a NEXT \
             INSERT (a)-[:UPGRADE_EDGE {{fixture_edge_id: '{edge_id}', fixture_kind: 'upgrade'}}]\
             ->(:UpgradeTarget {{fixture_id: 'target-{index:02}', fixture_kind: 'upgrade'}})"
        );
        let key = format!("upgrade-fixture-{edge_id}");
        let row_count = gql_mutate_as_admin(env, &gql, &key);
        assert_eq!(row_count, 0, "seed {key} should not return rows");
        drain_maintenance_via_timer(env, env.graph_source);
    }
}

/// The GQL query that lists the edges [`seed_upgrade_fixture_graph`] seeds, ordered by
/// `fixture_edge_id`.
pub fn upgrade_fixture_query() -> &'static str {
    UPGRADE_FIXTURE_QUERY
}

/// Splits `raw` into N INDEPENDENT zstd frames (level 19, the pinned catalog artifact level),
/// each ≤ [`gleaph_graph_kernel::provisioning::dictionary::MAX_DICT_COMPRESSED_CHUNK_BYTES`]
/// compressed, using the plan-0342 ADAPTIVE slice-to-cap recipe (grow a raw window until the
/// frame's compressed size would exceed the cap, then emit the largest window that fit). Frame
/// boundaries are part of the artifact identity: frame i = catalog row i = relay call i.
pub fn framed_container(raw: &[u8]) -> Vec<Vec<u8>> {
    use gleaph_graph_kernel::provisioning::dictionary::MAX_DICT_COMPRESSED_CHUNK_BYTES;
    let cap = MAX_DICT_COMPRESSED_CHUNK_BYTES;
    let mut frames = Vec::new();
    let mut start = 0usize;
    while start < raw.len() {
        // Grow the raw window (doubling) until the frame's compressed size would exceed the
        // cap, then emit the largest window that fit. Resets per frame so each frame is as
        // large as the local compressibility allows (minimizes cross-slice context loss).
        let mut window = 1usize;
        let mut best_end = start;
        let mut best_frame = None;
        loop {
            let end = (start + window).min(raw.len());
            let frame =
                zstd::stream::encode_all(&raw[start..end], 19).expect("zstd level-19 encode");
            if frame.len() > cap {
                break;
            }
            best_end = end;
            best_frame = Some(frame);
            if end == raw.len() {
                break;
            }
            window *= 2;
        }
        let frame = best_frame.expect("at least one window fits");
        frames.push(frame);
        start = best_end;
    }
    frames
}

/// Where this suite caches fixtures it derives from its own inputs: `POCKET_IC_FRAME_CACHE`, or
/// `target/pocket-ic-fixtures` under this crate (the directory both `cargo test` and nextest run
/// the tests from).
fn fixture_cache_root() -> PathBuf {
    std::env::var_os("POCKET_IC_FRAME_CACHE").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("target/pocket-ic-fixtures"),
        PathBuf::from,
    )
}

/// Frame a dictionary once and cache the frames under [`fixture_cache_root`].
///
/// zstd level 19 takes ~85 s per container and both `MeCab` and Korean tests need the same
/// bytes before PocketIC boots. The cache key is the raw SHA-256 plus the relay frame cap
/// and level, and every cached frame is verified against its manifest digest before use.
pub fn framed_container_cached(raw: &[u8], namespace: &str) -> Vec<Vec<u8>> {
    use sha2::{Digest, Sha256};

    let cap = gleaph_graph_kernel::provisioning::dictionary::MAX_DICT_COMPRESSED_CHUNK_BYTES;
    let mut hasher = Sha256::new();
    hasher.update(raw);
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let dir = fixture_cache_root()
        .join("framed-dicts")
        .join(namespace)
        .join(format!("{hex}-{cap}-19"));
    let manifest_path = dir.join("manifest.txt");
    if let Ok(manifest) = std::fs::read_to_string(&manifest_path) {
        let mut frames = Vec::new();
        let mut valid = true;
        for (index, line) in manifest.lines().enumerate() {
            let Some((expected_len, expected_digest)) = line.split_once(' ') else {
                valid = false;
                break;
            };
            let Ok(len) = expected_len.parse::<usize>() else {
                valid = false;
                break;
            };
            let Ok(frame) = std::fs::read(dir.join(format!("frame-{index:04}.bin"))) else {
                valid = false;
                break;
            };
            let mut frame_hasher = Sha256::new();
            frame_hasher.update(&frame);
            let actual: String = frame_hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            if frame.len() != len || actual != expected_digest {
                valid = false;
                break;
            }
            frames.push(frame);
        }
        if valid && !frames.is_empty() {
            return frames;
        }
    }
    let frames = framed_container(raw);
    if std::fs::create_dir_all(&dir).is_ok() {
        for (index, frame) in frames.iter().enumerate() {
            let mut frame_hasher = Sha256::new();
            frame_hasher.update(frame);
            let _ = std::fs::write(dir.join(format!("frame-{index:04}.bin")), frame);
        }
        let manifest: String = frames
            .iter()
            .map(|frame| {
                let mut hasher = Sha256::new();
                hasher.update(frame);
                format!(
                    "{} {}\n",
                    frame.len(),
                    hasher
                        .finalize()
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>()
                )
            })
            .collect();
        let _ = std::fs::write(&manifest_path, manifest);
    }
    frames
}

#[cfg(test)]
mod pocket_ic_server_binary_tests {
    use super::validate_pocket_ic_server_binary;
    use std::path::Path;

    #[test]
    fn build_managed_binary_matches_crate_version() {
        validate_pocket_ic_server_binary(
            Path::new(env!("POCKET_IC_BIN")),
            env!("POCKET_IC_VERSION"),
        )
        .expect("build-managed PocketIC server binary");
    }
}
