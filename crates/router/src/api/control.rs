//! L2 control-plane surface (ADR 0056).
//!
//! The audience is the CLI and the graph-admin UI: graph lifecycle, RBAC, schema seams, vector
//! semantic management, maintenance, and diagnostics summaries. Internal design (shards, backfill
//! machinery, vector physical design, provisioning) stays hidden behind graph-level concepts.

use candid::Principal;
use ic_cdk::api::msg_caller;
use ic_cdk_macros::{query, update};
use std::collections::BTreeMap;

use crate::facade::auth;
#[cfg(feature = "pocket-ic-e2e")]
use crate::facade::stable::label_stats::ClientMutationKey;
use crate::facade::store::RouterStore;
use crate::state::RouterError;
use crate::types;

#[query]
fn whoami() -> Principal {
    msg_caller()
}

#[query]
fn my_caps() -> Result<Vec<String>, RouterError> {
    Ok(auth::caps_of(&msg_caller())
        .names()
        .into_iter()
        .map(String::from)
        .collect())
}

/// Apply one versioned, additive schema migration. Authorization, checksum verification, AST
/// validation, catalog mutation, and durable ledger insertion are owned by the Router store so
/// the public Candid surface cannot bypass those invariants.
#[update]
async fn apply_schema_migration(
    args: gleaph_migration_api::ApplySchemaMigrationArgs,
) -> Result<gleaph_migration_api::ApplySchemaMigrationResult, RouterError> {
    RouterStore::new()
        .admin_apply_schema_migration_control(
            msg_caller(),
            args,
            &crate::facade::store::real_index_migration_driver(),
        )
        .await
}

/// List the bounded global schema-migration chain in canonical parent order.
#[query]
fn list_schema_migrations(
    args: gleaph_migration_api::ListSchemaMigrationsArgs,
) -> Result<gleaph_migration_api::ListSchemaMigrationsResult, RouterError> {
    RouterStore::new().list_schema_migrations(args)
}

/// Caps administration (ADR 0074): replace the target's full capability row. Requires
/// `MANAGE_AUTHORIZATION` on the caller; anonymous targets are rejected before any mutation.
#[update]
fn admin_grant_caps(args: types::GrantCapsArgs) -> Result<(), RouterError> {
    auth::admin_upsert_caps(&msg_caller(), args.target, args.caps)
}

/// Owner listing of one graph's stored grant rows (ADR 0074) plus its graph-scoped
/// metadata elevations ([ADR 0080]). `MANAGE_AUTHORIZATION` holders share the review
/// audience; non-tenants receive `NotFound` (ADR 0028 non-disclosure), visible
/// non-owners without the capability receive `Forbidden`.
#[query]
fn list_graph_grants(graph_name: String) -> Result<Vec<types::GraphGrantSummary>, RouterError> {
    crate::gql_grants::list_graph_grants(&graph_name, msg_caller())
}

/// Review surface of the elevation loop ([ADR 0080]): every stored metadata
/// elevation row — active and recently-expired, emergency rows flagged — with its full
/// evidence payload (requester, approver, justification, window). The issued rows ARE
/// the evidence chain; there is no separate audit store in this slice.
#[query]
fn list_elevations() -> Result<Vec<types::ElevationSummary>, RouterError> {
    crate::gql_grants::list_elevations(msg_caller())
}

/// Request step of the JIT elevation loop ([ADR 0080]): validate a metadata-elevation
/// request and return its canonical form. Gated on `MANAGE_AUTHORIZATION` (ADR 0080);
/// anonymous callers are rejected. Persisting nothing is deliberate — unapproved
/// requests grant nothing and leave no state, while the approved row carries the full
/// evidence chain.
#[query]
fn elevate_request(
    args: types::ElevateRequestArgs,
) -> Result<types::ElevateRequestArgs, RouterError> {
    request_elevation(msg_caller(), args)
}

/// Stage-1 validation body of [`elevate_request`], callable from host tests.
pub(crate) fn request_elevation(
    caller: Principal,
    args: types::ElevateRequestArgs,
) -> Result<types::ElevateRequestArgs, RouterError> {
    if caller == Principal::anonymous() {
        return Err(RouterError::NotAuthorized);
    }
    auth::require_cap(&caller, gleaph_auth::AdminCaps::MANAGE_AUTHORIZATION)?;
    validate_elevation_request(&args)?;
    Ok(args)
}

/// Approval step of the JIT elevation loop ([ADR 0080]): approve a request and issue
/// the windowed `ReadMetadata` grant row carrying the complete evidence (requester,
/// approver, justification, window, emergency flag).
///
/// Gate matrix, evaluated before any mutation:
/// - normal form (`emergency = false`): the approver must hold `MANAGE_AUTHORIZATION`
///   and differ from the requester;
/// - emergency form (`emergency = true`, the only self-elevation): the caller must hold
///   `EMERGENCY_ELEVATE` and be the requester; the row is written flagged with
///   approver = requester.
#[update]
fn elevate_approve(args: types::ElevateApproveArgs) -> Result<(), RouterError> {
    approve_elevation(msg_caller(), args)
}

/// Body of [`elevate_approve`], callable from host tests.
pub(crate) fn approve_elevation(
    caller: Principal,
    args: types::ElevateApproveArgs,
) -> Result<(), RouterError> {
    if caller == Principal::anonymous() {
        return Err(RouterError::NotAuthorized);
    }
    if args.emergency {
        auth::require_cap(&caller, gleaph_auth::AdminCaps::EMERGENCY_ELEVATE)?;
        if args.request.requester != caller {
            return Err(RouterError::InvalidArgument(
                "emergency elevation is self-elevation: requester must equal the caller; \
                 use the approval loop otherwise"
                    .into(),
            ));
        }
    } else {
        auth::require_cap(&caller, gleaph_auth::AdminCaps::MANAGE_AUTHORIZATION)?;
        if args.request.requester == caller {
            return Err(RouterError::NotAuthorized);
        }
    }
    validate_elevation_request(&args.request)?;
    let scope = elevation_scope(&RouterStore::new(), &args.request.scope)?;
    auth::add_elevation_grant(
        args.request.requester,
        scope,
        crate::facade::store::ic_time_ns() + args.request.window.ns(),
        caller,
        args.request.justification,
        args.emergency,
    )
}

/// Shared request-shape validation ([ADR 0080]): non-empty bounded justification.
/// Scope resolution happens through [`elevation_scope`] so both endpoints share one
/// name→id path with identical `NotFound` behavior.
fn validate_elevation_request(args: &types::ElevateRequestArgs) -> Result<(), RouterError> {
    if args.justification.trim().is_empty() {
        return Err(RouterError::InvalidArgument(
            "elevation requires a non-empty justification".into(),
        ));
    }
    if args.justification.len() > gleaph_auth::MAX_ELEVATION_JUSTIFICATION_BYTES {
        return Err(RouterError::InvalidArgument(format!(
            "elevation justification exceeds {} bytes",
            gleaph_auth::MAX_ELEVATION_JUSTIFICATION_BYTES
        )));
    }
    elevation_scope(&RouterStore::new(), &args.scope)?;
    Ok(())
}

fn elevation_scope(
    store: &RouterStore,
    view: &types::ElevationScopeView,
) -> Result<gleaph_auth::MetadataScope, RouterError> {
    match view {
        types::ElevationScopeView::Graph(graph_name) => Ok(gleaph_auth::MetadataScope::Graph(
            store.resolve_graph_id(graph_name)?.raw(),
        )),
        types::ElevationScopeView::ControlPlane => Ok(gleaph_auth::MetadataScope::ControlPlane),
    }
}

#[cfg(test)]
mod elevation_loop_tests {
    //! Gate matrix and evidence completeness of the JIT elevation loop ([ADR 0080]): every
    //! rejection happens before any stable write, and the issued row is the complete
    //! evidence chain.

    use super::*;
    use gleaph_auth::{AdminCaps, GrantSubject, MetadataScope, Privilege};

    fn principal(byte: u8) -> Principal {
        Principal::from_slice(&[byte; 29])
    }

    fn upsert_caps(p: Principal, caps: AdminCaps) {
        crate::facade::stable::ROUTER_AUTH_STATE
            .with_borrow_mut(|auth| auth.upsert_caps(p, caps).expect("non-anonymous"));
    }

    fn metadata_rows_for(subject: GrantSubject) -> Vec<gleaph_auth::GrantRowEntry> {
        crate::facade::stable::ROUTER_AUTH_GRANTS.with_borrow(|grants| {
            grants
                .rows()
                .into_iter()
                .filter(|row| {
                    row.subject == subject && matches!(row.privilege, Privilege::Metadata(_))
                })
                .collect()
        })
    }

    fn graph_scope_args(requester: Principal, justification: &str) -> types::ElevateApproveArgs {
        types::ElevateApproveArgs {
            request: types::ElevateRequestArgs {
                requester,
                scope: types::ElevationScopeView::ControlPlane,
                justification: justification.to_owned(),
                window: types::ElevationWindow::Hour4,
            },
            emergency: false,
        }
    }

    #[test]
    fn anonymous_callers_are_rejected_at_both_endpoints() {
        let requester = principal(40);
        assert!(matches!(
            request_elevation(
                Principal::anonymous(),
                graph_scope_args(requester, "incident-1").request,
            ),
            Err(RouterError::NotAuthorized)
        ));
        assert!(matches!(
            approve_elevation(
                Principal::anonymous(),
                graph_scope_args(requester, "incident-1")
            ),
            Err(RouterError::NotAuthorized)
        ));
        assert!(metadata_rows_for(GrantSubject::Principal(requester)).is_empty());
    }

    #[test]
    fn approval_requires_manage_authorization_and_a_second_principal() {
        let approver = principal(41);
        let requester = principal(42);
        // No caps at all.
        assert!(matches!(
            approve_elevation(approver, graph_scope_args(requester, "incident-2")),
            Err(RouterError::NotAuthorized)
        ));
        // Unrelated cap is not grant authority.
        upsert_caps(approver, AdminCaps::MANAGE_FEDERATION);
        assert!(matches!(
            approve_elevation(approver, graph_scope_args(requester, "incident-2")),
            Err(RouterError::NotAuthorized)
        ));
        assert!(metadata_rows_for(GrantSubject::Principal(requester)).is_empty());

        // With the capability, self-approval stays rejected.
        upsert_caps(approver, AdminCaps::MANAGE_AUTHORIZATION);
        assert!(matches!(
            approve_elevation(approver, graph_scope_args(approver, "incident-2")),
            Err(RouterError::NotAuthorized)
        ));
        assert!(metadata_rows_for(GrantSubject::Principal(approver)).is_empty());
    }

    #[test]
    fn approved_rows_carry_the_complete_evidence_chain() {
        let approver = principal(43);
        let requester = principal(44);
        upsert_caps(approver, AdminCaps::MANAGE_AUTHORIZATION);
        let args = types::ElevateApproveArgs {
            request: types::ElevateRequestArgs {
                requester,
                scope: types::ElevationScopeView::ControlPlane,
                justification: "incident-4711".to_owned(),
                window: types::ElevationWindow::Hour24,
            },
            emergency: false,
        };
        approve_elevation(approver, args).expect("cross-principal approval issues");
        let rows = metadata_rows_for(GrantSubject::Principal(requester));
        assert_eq!(rows.len(), 1, "exactly one issued elevation row");
        let row = &rows[0];
        assert_eq!(
            row.privilege,
            Privilege::Metadata(MetadataScope::ControlPlane)
        );
        assert_eq!(
            row.expires_at_ns,
            Some(types::ElevationWindow::Hour24.ns()),
            "window end = issuance time (host-test 0) + window"
        );
        let evidence = row.evidence.as_ref().expect("evidence-complete row");
        assert!(!evidence.emergency);
        assert_eq!(evidence.approver, approver);
        assert_eq!(evidence.justification, "incident-4711");
    }

    #[test]
    fn emergency_self_elevation_requires_the_cap_and_writes_flagged_rows() {
        let operator = principal(45);
        // Without EMERGENCY_ELEVATE even a MANAGE_AUTHORIZATION holder cannot self-approve.
        upsert_caps(operator, AdminCaps::MANAGE_AUTHORIZATION);
        let mut args = graph_scope_args(operator, "pager duty");
        args.emergency = true;
        assert!(matches!(
            approve_elevation(operator, args),
            Err(RouterError::NotAuthorized)
        ));

        // With the bit, self-elevation issues the flagged no-approval variant.
        upsert_caps(
            operator,
            AdminCaps::MANAGE_AUTHORIZATION | AdminCaps::EMERGENCY_ELEVATE,
        );
        let mut args = graph_scope_args(operator, "pager duty");
        args.emergency = true;
        approve_elevation(operator, args).expect("emergency self-elevation issues");
        let rows = metadata_rows_for(GrantSubject::Principal(operator));
        assert_eq!(rows.len(), 1);
        let evidence = rows[0].evidence.as_ref().expect("flagged row has evidence");
        assert!(evidence.emergency, "the emergency flag must be set");
        assert_eq!(evidence.approver, operator, "approver = requester");

        // Emergency form with a differing requester is rejected outright.
        let mut args = graph_scope_args(principal(46), "not self");
        args.emergency = true;
        assert!(matches!(
            approve_elevation(operator, args),
            Err(RouterError::InvalidArgument(_))
        ));
        assert!(metadata_rows_for(GrantSubject::Principal(principal(46))).is_empty());
    }

    #[test]
    fn empty_justifications_are_rejected_before_any_write() {
        let approver = principal(47);
        let requester = principal(48);
        upsert_caps(approver, AdminCaps::MANAGE_AUTHORIZATION);
        assert!(matches!(
            approve_elevation(approver, graph_scope_args(requester, "   ")),
            Err(RouterError::InvalidArgument(_))
        ));
        assert!(metadata_rows_for(GrantSubject::Principal(requester)).is_empty());
    }
}

#[query]
fn get_graph(
    graph_name: String,
) -> Result<gleaph_gql_ic::graph_registry::GraphRegistryEntry, RouterError> {
    RouterStore::new().get_graph_operator(&graph_name, msg_caller())
}

/// Registry-local summary rows for every graph visible to the caller (ADR 0056). No
/// cross-canister calls, so UI/CLI polling stays cheap.
#[query]
fn list_graphs() -> Result<Vec<types::GraphSummary>, RouterError> {
    RouterStore::new().list_graph_summaries(msg_caller())
}

/// `gleaph search tune` (ADR 0159): the raw parts of a query's `SEARCH` (both windows' scores,
/// passage `MaxSim`, what `EXPAND` reached) under `weights` over the index's own. Needs
/// `MANAGE_CATALOG`.
#[query(composite = true)]
async fn search_score_parts(
    query: String,
    params: Vec<u8>,
    weights: gleaph_graph_kernel::search_weights::SearchWeightsPatch,
) -> Result<gleaph_graph_kernel::search_scoring::SearchScoreParts, RouterError> {
    Box::pin(crate::gql::search_score_parts(query, params, weights)).await
}

/// Best-effort graph-level operational snapshot (ADR 0056): shard reachability, index-sync
/// convergence, and vector-index health summary. Composite query: probes every shard's index-sync
/// status (reachability + convergence) and summarizes vector-index health. Per-shard and physical
/// detail stay at L3; failures are reported in `notes`, not as errors.
#[query(composite = true)]
async fn get_graph_health(graph_name: String) -> Result<types::GraphHealthView, RouterError> {
    RouterStore::new()
        .graph_health_view(
            msg_caller(),
            &graph_name,
            crate::graph_client::index_sync_status,
        )
        .await
}

/// Intent-based graph creation (ADR 0056).
///
/// Dev mode (no `provision_canister` configured) registers the graph and its shards
/// synchronously from caller-installed canisters. Provisioned mode folds the provisioning
/// protocol: it sends the resolved envelope to the configured Provision canister and registers
/// the returned graph shards into the catalog, so `register_graph` is the single public surface
/// for graph creation in both modes.
#[update]
async fn register_graph(args: types::RegisterGraphArgs) -> Result<(), RouterError> {
    use gleaph_gql_ic::graph_registry::{GraphStatus, ProvisioningState};

    let caller = msg_caller();
    auth::require_cap(&caller, gleaph_auth::AdminCaps::MANAGE_FEDERATION)?;

    if crate::facade::stable::router_config::provision_canister().is_some() {
        return register_provisioned_graph(caller, args).await;
    }

    if args.shards.is_empty() {
        return Err(RouterError::InvalidArgument(
            "dev-mode register_graph requires at least one shard".into(),
        ));
    }
    let store = RouterStore::new();
    let entry = gleaph_gql_ic::graph_registry::GraphRegistryEntry {
        graph_id: gleaph_graph_kernel::entry::GraphId::from_raw(0), // store assigns
        canister_id: args.shards[0].graph_canister,
        owner: args.owner,
        admins: args.admins,
        status: GraphStatus::Active,
        version: 1,
        updated_at_ns: ic_cdk::api::time(),
        provisioning_state: ProvisioningState::None,
        is_home: args.is_home,
    };
    store
        .admin_register_graph_with_random_key(caller, entry, &args.graph_name)
        .await?;
    for shard in args.shards {
        store
            .admin_register_shard(
                caller,
                types::AdminRegisterShardArgs {
                    shard_id: shard.shard_id,
                    graph_canister: shard.graph_canister,
                    logical_graph_name: args.graph_name.clone(),
                },
            )
            .await?;
    }
    Ok(())
}

/// Admin: wire a graph-index canister onto an already-registered shard (ADR 0054 indexless
/// bootstrap). Registration carries no index target; dev mode and operations attach one
/// explicitly here, provisioned mode through `ensure_index_canisters_provisioned`.
#[update]
async fn admin_attach_index_shard(
    args: types::AdminAttachIndexShardArgs,
) -> Result<(), RouterError> {
    RouterStore::new()
        .admin_attach_index_shard(msg_caller(), args)
        .await
}

/// Provisioned-mode `register_graph`: derive the provisioning envelope from the intent, send it
/// through the shared admission flow, and surface success/failure. The flow itself registers the
/// returned graph shards into the catalog on a fresh `Accepted`. The flow issues under the
/// Router's own principal as the deployment.
async fn register_provisioned_graph(
    caller: Principal,
    args: types::RegisterGraphArgs,
) -> Result<(), RouterError> {
    if args.requested_resources.is_empty() {
        return Err(RouterError::InvalidArgument(
            "provisioned register_graph requires at least one requested resource".into(),
        ));
    }
    let provision_args = types::ProvisionGraphArgs {
        graph_name: args.graph_name.clone(),
        requested_resources: args.requested_resources,
        authorized_caller: caller,
        owner: args.owner,
        admins: args.admins,
        // Plan 0332: the provision default is the multilingual composite (id 0).
        // Canisters provisioning vector-only resources never consult this field.
        text_analyzer_id: 0,
        text_kinds: Vec::new(),
        text_positions: Default::default(),
        text_language: Default::default(),
        text_stop_words: Default::default(),
        text_document_limit: Default::default(),
    };
    let response = crate::provisioning::graph::provision_graph_flow(caller, provision_args).await?;
    // Accepted (fresh), Replay (already admitted), and Completed (already acked) all mean the
    // provisioned graph is registered and data-plane resolvable.
    match response {
        types::ProvisionGraphResponse::Accepted { .. }
        | types::ProvisionGraphResponse::Replay { .. }
        | types::ProvisionGraphResponse::Completed => Ok(()),
    }
}

#[update]
fn unregister_graph(logical_graph_name: String) -> Result<(), RouterError> {
    RouterStore::new().admin_unregister_graph(msg_caller(), &logical_graph_name)
}

#[update]
fn ensure_vertex_label(
    logical_graph_name: String,
    name: String,
) -> Result<types::VertexLabelId, RouterError> {
    RouterStore::new().admin_intern_vertex_label(msg_caller(), &logical_graph_name, &name)
}

#[update]
fn ensure_edge_label(
    logical_graph_name: String,
    name: String,
) -> Result<types::EdgeLabelId, RouterError> {
    RouterStore::new().admin_intern_edge_label(msg_caller(), &logical_graph_name, &name)
}

#[update]
fn ensure_properties(
    logical_graph_name: String,
    names: Vec<String>,
) -> Result<Vec<types::PropertyId>, RouterError> {
    RouterStore::new().admin_intern_properties(msg_caller(), &logical_graph_name, &names)
}

/// Declare a TEXT index on a vertex label property (plan 0297; `authorize_index_ddl`).
///
/// In provisioned mode this drives the ADR 0035 issuance flow for a standalone `TextIndex`
/// resource — Provision creates + installs the text canister inside the awaited envelope
/// exchange, and the returned canister id is registered as the definition target (`Ready`).
/// Dev mode commits a targetless `Registered` definition. An exact re-issue is a no-op that
/// returns the existing resource.
#[update]
async fn create_text_index(
    logical_graph_name: String,
    index_name: String,
    vertex_label: String,
    property: String,
) -> Result<types::TextIndexInfo, RouterError> {
    crate::rbac::authorize_index_ddl(&msg_caller())?;
    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id(&logical_graph_name)?;
    crate::index_catalog::execute_create_text_index(
        graph_id,
        &index_name,
        &vertex_label,
        &property,
        false,
        // This endpoint takes no analyzer clause: the default is the multilingual
        // composite (id 0). The `ANALYZER <name>` clause flows through the GQL DDL
        // surface (execute_text_index_ddl_for_graph). No `WITH DICTIONARY` clause
        // (plan 0343) means dict-less koine, and no `WITH POSITIONS` means no positions.
        crate::index_catalog::TextIndexAnalysis::default(),
    )
    .await?;
    crate::index_catalog::text_index_info_by_name(graph_id, &index_name)
}

/// Read one TEXT index definition by its graph-scoped logical name (plan 0297).
#[query]
fn get_text_index(
    logical_graph_name: String,
    index_name: String,
) -> Result<types::TextIndexInfo, RouterError> {
    crate::rbac::authorize_index_ddl(&msg_caller())?;
    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id(&logical_graph_name)?;
    crate::index_catalog::text_index_info_by_name(graph_id, &index_name)
}

/// List the derived vector-index definitions registered for a logical graph.
#[query]
fn list_vector_indexes(
    logical_graph_name: String,
) -> Result<Vec<types::VectorIndexInfo>, RouterError> {
    use crate::facade::stable::vector_index_catalog;

    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id(&logical_graph_name)?;
    let dispatch_ready = store.graph_vector_dispatch_ready(graph_id);
    Ok(vector_index_catalog::list_vector_indexes(graph_id)
        .iter()
        .map(|def| vector_index_catalog::vector_index_info(def, dispatch_ready))
        .collect())
}

/// The model images the vector indexes of every graph embed their text queries with (ADR 0155).
/// An image of the inference canister missing from this list serves no index and can be retired.
#[query]
fn embedding_images_in_use() -> Vec<[u8; 32]> {
    crate::facade::stable::vector_index_catalog::model_images_in_use()
}

fn validate_embedding_values(values: &[f32], dims: u16) -> Result<(), RouterError> {
    // One vector, or several passage vectors of the vertex concatenated (ADR 0152).
    if gleaph_graph_kernel::vector_index::embedding_passage_count(
        values.len().saturating_mul(4),
        dims,
    )
    .is_none()
    {
        return Err(RouterError::InvalidArgument(format!(
            "values length {} is not 1 to {} vectors of the vector index dims {}",
            values.len(),
            gleaph_graph_kernel::vector_index::MAX_EMBEDDING_PASSAGES,
            dims
        )));
    }
    if values.iter().copied().any(|value| !value.is_finite()) {
        return Err(RouterError::InvalidArgument(
            "values must be finite".to_string(),
        ));
    }
    Ok(())
}

/// The item's token vectors as little-endian bytes: one [`LateFormat::tail_words`] run per
/// passage when the index keeps them, none otherwise.
///
/// [`LateFormat::tail_words`]: gleaph_graph_kernel::vector_index::LateFormat::tail_words
fn late_embedding_bytes(
    item: &types::AdminIngestVertexEmbeddingBatchItem,
    spec: &gleaph_graph_kernel::vector_index::IndexedEmbeddingSpec,
) -> Result<Vec<u8>, RouterError> {
    match (spec.late, &item.late) {
        (None, None) => Ok(Vec::new()),
        (None, Some(_)) => Err(RouterError::InvalidArgument(
            "this vector index keeps no token vectors (no late_interaction option)".to_string(),
        )),
        (Some(_), None) => Err(RouterError::InvalidArgument(
            "this vector index keeps token vectors for RERANK: each item needs `late`".to_string(),
        )),
        (Some(format), Some(words)) => {
            let passages = item.values.len() / usize::from(spec.dims);
            let want = passages.saturating_mul(format.tail_words() as usize);
            if words.len() != want {
                return Err(RouterError::InvalidArgument(format!(
                    "late has {} words; {passages} passages need {want}",
                    words.len()
                )));
            }
            Ok(words.iter().flat_map(|w| w.to_le_bytes()).collect())
        }
    }
}

type PreparedVertexEmbeddingItems = Vec<(
    crate::facade::stable::vector_ingest_outbox::NewVectorIngestIntent,
    usize,
)>;

type AcceptedVertexEmbeddingItems = Vec<(
    crate::facade::stable::vector_ingest_outbox::VectorIngestOutboxState,
    usize,
)>;

/// Group initial Vector delivery by the exact persisted lane.  Rows are admitted in mutation-id
/// order, so pushing into each lane preserves that order while preventing one Vector call from
/// combining different graph shards even when they share a Vector target.
fn group_initial_vector_rows_by_lane(
    rows: AcceptedVertexEmbeddingItems,
) -> BTreeMap<(Principal, gleaph_graph_kernel::federation::ShardId), AcceptedVertexEmbeddingItems> {
    let mut groups = BTreeMap::new();
    for row in rows {
        groups
            .entry((row.0.vector_target, row.0.shard_id))
            .or_insert_with(Vec::new)
            .push(row);
    }
    groups
}

/// Deliver accepted rows through their exact persisted lanes. The publisher is the production
/// Vector call in the canister and a capturing callback in native tests, while the lane grouping
/// and outcome application remain one canonical orchestration path.
async fn deliver_initial_vector_rows<F, Fut>(
    rows: AcceptedVertexEmbeddingItems,
    results: &mut [Result<
        gleaph_graph_kernel::vector_index::VertexEmbeddingIngestionResult,
        String,
    >],
    mut publish: F,
) where
    F: FnMut(Principal, Vec<gleaph_graph_kernel::vector_index::VectorEmbeddingSyncOp>) -> Fut,
    Fut: Future<Output = Result<gleaph_graph_kernel::vector_index::VectorSyncBatchOutcome, String>>,
{
    for ((vector_target, _shard_id), lane_rows) in group_initial_vector_rows_by_lane(rows) {
        let submitted: Vec<_> = lane_rows.iter().map(|(row, _)| row.clone()).collect();
        let operations: Vec<_> = submitted
            .iter()
            .map(crate::facade::stable::vector_ingest_outbox::VectorIngestOutboxState::vector_operation)
            .collect();
        let outcome = match publish(vector_target, operations).await {
            Ok(outcome) => outcome,
            Err(_) => continue,
        };
        let applied = match outcome {
            gleaph_graph_kernel::vector_index::VectorSyncBatchOutcome::Progress { applied }
            | gleaph_graph_kernel::vector_index::VectorSyncBatchOutcome::Terminal {
                applied, ..
            } => applied as usize,
        };
        if crate::facade::stable::vector_ingest_outbox::apply_outcome(&submitted, outcome).is_err()
        {
            continue;
        }
        for (index, (row, original_index)) in lane_rows.into_iter().enumerate() {
            if index < applied {
                results[original_index] = Ok(
                    gleaph_graph_kernel::vector_index::VertexEmbeddingIngestionResult {
                        embedding_version: row.mutation_id,
                        projection_outcome:
                            gleaph_graph_kernel::vector_index::VertexEmbeddingProjectionOutcome::Applied,
                    },
                );
            }
        }
    }
}

/// Validate and resolve the complete batch before consuming any mutation IDs.
fn prepare_vertex_embedding_items(
    items: Vec<types::AdminIngestVertexEmbeddingBatchItem>,
    graph_id: gleaph_graph_kernel::entry::GraphId,
    vector_target: Principal,
    key: &gleaph_graph_kernel::federation::ElementIdEncodingKey,
    live_shards: &[gleaph_graph_kernel::federation::ShardRegistryEntry],
    spec: &gleaph_graph_kernel::vector_index::IndexedEmbeddingSpec,
) -> Result<PreparedVertexEmbeddingItems, RouterError> {
    use gleaph_graph_kernel::federation::{EncodedVertexId, decode_global_vertex_id};

    let mut resolved = Vec::with_capacity(items.len());
    for (original_index, item) in items.into_iter().enumerate() {
        if item.encoded_vertex_id.len() != gleaph_graph_kernel::federation::ENCODED_VERTEX_ID_BYTES
        {
            return Err(RouterError::InvalidArgument(format!(
                "encoded_vertex_id must be exactly {} bytes",
                gleaph_graph_kernel::federation::ENCODED_VERTEX_ID_BYTES
            )));
        }
        validate_embedding_values(&item.values, spec.dims)?;
        let late_bytes = late_embedding_bytes(&item, spec)?;

        let encoded_bytes: [u8; gleaph_graph_kernel::federation::ENCODED_VERTEX_ID_BYTES] =
            item.encoded_vertex_id.as_slice().try_into().map_err(|_| {
                RouterError::InvalidArgument("encoded_vertex_id conversion failed".to_string())
            })?;
        let global_id = decode_global_vertex_id(key, EncodedVertexId(encoded_bytes));
        let shard = live_shards
            .iter()
            .find(|shard| shard.shard_id == global_id.shard_id)
            .ok_or(RouterError::ShardNotRegistered)?;
        let bytes = item
            .values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect();
        resolved.push((
            crate::facade::stable::vector_ingest_outbox::NewVectorIngestIntent {
                graph_id,
                graph_target: shard.graph_canister,
                vector_target,
                shard_id: global_id.shard_id,
                local_vertex_id: global_id.local_vertex_id,
                spec: spec.clone(),
                bytes,
                late_bytes,
            },
            original_index,
        ));
    }
    Ok(resolved)
}

/// How an ingestion error names a model, or the lack of one.
fn model_label(model: Option<gleaph_routing_wire::EmbeddingModelId>) -> &'static str {
    model.map_or(
        "no named model",
        gleaph_routing_wire::EmbeddingModelId::name,
    )
}

/// The image an ingestion records on its index (ADR 0155): an index with a model takes vectors only
/// with the image they were embedded with, and only the image it already recorded, if any; an index
/// without a model takes no image.
fn checked_model_image(
    embedding_name: &str,
    def: &crate::facade::stable::vector_index_catalog::VectorIndexDefRecord,
    image: Option<[u8; 32]>,
) -> Result<Option<[u8; 32]>, RouterError> {
    use crate::facade::stable::vector_index_catalog::hex_sha;
    match (def.model, image, def.model_image) {
        (None, None, _) => Ok(None),
        (None, Some(_), _) => Err(RouterError::InvalidArgument(format!(
            "the index for {embedding_name} names no model, so its vectors carry no model image"
        ))),
        (Some(model), None, _) => Err(RouterError::InvalidArgument(format!(
            "vectors for {embedding_name} must name the {} image they were embedded with",
            model.name()
        ))),
        (Some(_), Some(image), Some(recorded)) if image != recorded => {
            Err(RouterError::Conflict(format!(
                "the index for {embedding_name} holds vectors from model image {}, not {}; \
                 create a new index for the new image",
                hex_sha(&recorded),
                hex_sha(&image)
            )))
        }
        (Some(_), Some(image), _) => Ok(Some(image)),
    }
}

/// Ingest finite F32 vertex embeddings via the Router-initiated two-call flow (ADR 0064):
/// Router → Graph `stamp_embedding` (validate metadata against a `mutation_id`, no byte storage), then
/// Router → Vector (bytes + stamp). The graph holds no embedding bytes; the vector canister is the
/// sole owner. Items are validated up front and delivered by exact Vector target and graph-shard
/// lane.
#[update]
async fn ingest_vertex_embeddings(
    args: types::AdminIngestVertexEmbeddingBatchArgs,
) -> Result<
    Vec<Result<gleaph_graph_kernel::vector_index::VertexEmbeddingIngestionResult, String>>,
    RouterError,
> {
    crate::rbac::authorize_index_ddl(&msg_caller())?;

    if args.items.is_empty() {
        return Ok(Vec::new());
    }

    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id(&args.logical_graph_name)?;
    let key = store.graph_element_id_encoding_key(graph_id)?;
    let live_shards = store.list_live_shards_for_graph_id(graph_id)?;

    use crate::facade::stable::{embedding_name_catalog, vector_index_catalog};

    let name_id = embedding_name_catalog::lookup_embedding_name_id(graph_id, &args.embedding_name)
        .ok_or_else(|| {
            RouterError::NotFound(format!(
                "embedding name {} is not registered for this graph",
                args.embedding_name
            ))
        })?;
    let def = vector_index_catalog::get_vector_index_by_embedding_name_id(graph_id, name_id)
        .ok_or_else(|| {
            RouterError::NotFound(format!(
                "no vector index registered for embedding name {}",
                args.embedding_name
            ))
        })?;
    // Checked in the same synchronous segment as the outbox admission below, so a drop that has
    // passed its pending-intent gate never sees a new intent for its index.
    if def.lifecycle == vector_index_catalog::VectorIndexLifecycle::Dropping {
        return Err(RouterError::Conflict(format!(
            "vector index for embedding name {} is being dropped",
            args.embedding_name
        )));
    }
    if args.model != def.model {
        return Err(RouterError::InvalidArgument(format!(
            "vectors embedded with {} cannot go into the index for {}, which uses {}",
            model_label(args.model),
            args.embedding_name,
            model_label(def.model)
        )));
    }
    let model_image = checked_model_image(&args.embedding_name, &def, args.model_image)?;
    let vector_canister = def
        .target
        .ok_or_else(|| {
            RouterError::Conflict(format!("vector index {} has no target set", def.index_id))
        })?
        .canister;

    // Model Y: the stored encoding may be F32 or I8; the wire embedding bytes are always canonical
    // F32. The vector canister validates `op.encoding == def.encoding` and quantizes internally.
    if !matches!(
        def.encoding,
        gleaph_graph_kernel::vector_index::VectorEncoding::F32
            | gleaph_graph_kernel::vector_index::VectorEncoding::I8
    ) {
        return Err(RouterError::InvalidArgument(format!(
            "encoding {:?} is not supported for ingestion",
            def.encoding
        )));
    }

    let spec = def.spec();

    let item_count = args.items.len();

    // Resolve and validate every item before allocating the first Router mutation ID. A malformed
    // suffix therefore cannot consume identities for a valid prefix.
    let prepared = prepare_vertex_embedding_items(
        args.items,
        graph_id,
        vector_canister,
        &key,
        &live_shards,
        &spec,
    )?;

    let mut results: Vec<
        Result<gleaph_graph_kernel::vector_index::VertexEmbeddingIngestionResult, String>,
    > = Vec::with_capacity(item_count);
    results.resize(item_count, Err("not dispatched".to_string()));
    let pending_result = |mutation_id| {
        Ok(
            gleaph_graph_kernel::vector_index::VertexEmbeddingIngestionResult {
                embedding_version: mutation_id,
                projection_outcome:
                    gleaph_graph_kernel::vector_index::VertexEmbeddingProjectionOutcome::Pending,
            },
        )
    };

    // Record the image in the same synchronous segment as the admission, so a concurrent ingest
    // with another image cannot interleave between the check above and the first intent.
    if let Some(image) = model_image {
        vector_index_catalog::record_vector_index_model_image(graph_id, def.index_id, image)?;
    }

    // Allocate every stamp together with its exact durable intent before the first Graph await.
    let (inputs, original_indices): (Vec<_>, Vec<_>) = prepared.into_iter().unzip();
    let admitted = crate::facade::stable::vector_ingest_outbox::admit_awaiting_graph(inputs)
        .map_err(RouterError::Internal)?;
    let _initial_delivery =
        crate::facade::stable::vector_ingest_outbox::InitialDeliveryGuard::new(&admitted);

    let mut vector_rows = Vec::new();
    let mut has_pending_intent = false;
    for (row, original_index) in admitted.into_iter().zip(original_indices) {
        match crate::graph_client::stamp_embedding(row.graph_target, row.graph_args()).await {
            Ok(crate::graph_client::GraphStampOutcome::Accepted(mutation_id)) => {
                if let Ok(next) = crate::facade::stable::vector_ingest_outbox::observe_graph_accept(
                    &row,
                    mutation_id,
                ) {
                    results[original_index] = pending_result(row.mutation_id);
                    has_pending_intent = true;
                    vector_rows.push((next, original_index));
                } else {
                    results[original_index] = pending_result(row.mutation_id);
                    has_pending_intent = true;
                }
            }
            Ok(crate::graph_client::GraphStampOutcome::Rejected(error)) => {
                if crate::facade::stable::vector_ingest_outbox::observe_graph_reject(&row).is_ok() {
                    results[original_index] = Err(error);
                    // Graph rejection resolves the exact mutation only after its durable
                    // AwaitingFrontier marker is published and observed by Vector.
                    has_pending_intent = true;
                } else {
                    results[original_index] = pending_result(row.mutation_id);
                    has_pending_intent = true;
                }
            }
            Err(_) => {
                results[original_index] = pending_result(row.mutation_id);
                has_pending_intent = true;
            }
        }
    }

    if has_pending_intent {
        crate::recovery::arm_if_needed();
    }

    deliver_initial_vector_rows(
        vector_rows,
        &mut results,
        crate::vector_sync::vector_sync_batch_outcome,
    )
    .await;

    Ok(results)
}

/// Advance one bounded unit of graph-index repair work of the given kind across every shard
/// (`MANAGE_FEDERATION`; call in a loop until `all_done`). The Router iterates shards internally.
#[update]
async fn advance_backfill(
    graph_name: String,
    kind: types::BackfillKind,
    max_work: u32,
) -> Result<types::AdvanceBackfillResult, RouterError> {
    use crate::types::{AdvanceBackfillResult, BackfillKind, BackfillShardAdvance};

    if max_work == 0 {
        return Err(RouterError::InvalidArgument("max_work must be > 0".into()));
    }
    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id(&graph_name)?;
    let shards = store.list_shards_for_graph_id(graph_id)?;
    let caller = msg_caller();
    let mut shard_results = Vec::with_capacity(shards.len());
    for shard in shards {
        let done =
            match kind {
                BackfillKind::Label => {
                    crate::label_backfill::admin_label_backfill_step(
                        &store,
                        caller,
                        types::AdminLabelBackfillStepArgs {
                            logical_graph_name: graph_name.clone(),
                            shard_id: shard.shard_id,
                            max_vertices: max_work,
                        },
                        crate::graph_client::backfill_label_postings,
                    )
                    .await?
                    .done
                }
                BackfillKind::VertexProperty => {
                    let catalog = crate::facade::stable::indexed_catalog::
                    load_active_indexed_property_catalog(graph_id);
                    crate::vertex_property_backfill::admin_vertex_property_backfill_step(
                        &store,
                        caller,
                        types::AdminVertexPropertyBackfillStepArgs {
                            logical_graph_name: graph_name.clone(),
                            shard_id: shard.shard_id,
                            max_vertices: max_work,
                        },
                        move |graph, bargs| {
                            crate::graph_client::backfill_vertex_property_postings(
                                graph,
                                bargs,
                                catalog.clone(),
                            )
                        },
                    )
                    .await?
                    .done
                }
                BackfillKind::Edge => {
                    let catalog = crate::facade::stable::indexed_catalog::
                    load_active_indexed_property_catalog(graph_id);
                    crate::edge_backfill::admin_edge_backfill_step(
                        &store,
                        caller,
                        types::AdminEdgeBackfillStepArgs {
                            logical_graph_name: graph_name.clone(),
                            shard_id: shard.shard_id,
                            max_entries: max_work,
                        },
                        move |graph, bargs| {
                            crate::graph_client::backfill_edge_property_postings(
                                graph,
                                bargs,
                                catalog.clone(),
                            )
                        },
                    )
                    .await?
                    .done
                }
                BackfillKind::LabelStats => {
                    crate::label_stats_projection::admin_label_stats_projection_step(
                        &store,
                        caller,
                        types::AdminLabelStatsProjectionStepArgs {
                            logical_graph_name: graph_name.clone(),
                            shard_id: shard.shard_id,
                            max_deltas: max_work,
                        },
                        crate::graph_client::list_pending_label_stats_deltas,
                        crate::graph_client::ack_label_stats_deltas_through,
                    )
                    .await?
                    .done
                }
            };
        shard_results.push(BackfillShardAdvance {
            shard_id: shard.shard_id,
            done,
        });
    }
    let all_done = !shard_results.is_empty() && shard_results.iter().all(|s| s.done);
    Ok(AdvanceBackfillResult {
        all_done,
        shards: shard_results,
    })
}

/// Kind-keyed backfill status for every shard of a logical graph (`MANAGE_FEDERATION`).
#[query]
fn list_backfill_status(
    logical_graph_name: String,
) -> Result<Vec<types::BackfillShardStatus>, RouterError> {
    use crate::types::{BackfillKind, BackfillShardStatus};

    let store = RouterStore::new();
    let caller = msg_caller();
    let mut out = Vec::new();
    let label = crate::label_backfill::admin_list_label_backfill_status(
        &store,
        caller,
        &logical_graph_name,
    )?;
    out.extend(label.into_iter().map(|s| BackfillShardStatus {
        kind: BackfillKind::Label,
        shard_id: s.shard_id,
        done: s.done,
    }));
    let vertex = crate::vertex_property_backfill::admin_list_vertex_property_backfill_status(
        &store,
        caller,
        &logical_graph_name,
    )?;
    out.extend(vertex.into_iter().map(|s| BackfillShardStatus {
        kind: BackfillKind::VertexProperty,
        shard_id: s.shard_id,
        done: s.done,
    }));
    let edge =
        crate::edge_backfill::admin_list_edge_backfill_status(&store, caller, &logical_graph_name)?;
    out.extend(edge.into_iter().map(|s| BackfillShardStatus {
        kind: BackfillKind::Edge,
        shard_id: s.shard_id,
        done: s.done,
    }));
    Ok(out)
}

/// Graph-index convergence snapshot for one graph shard (`MANAGE_FEDERATION`). Poll
/// `converged` before dispatching index-dependent waves; the backfill steps repair
/// convergence when it stalls.
#[update]
async fn get_graph_sync_status(
    args: types::AdminIndexSyncStatusArgs,
) -> Result<gleaph_graph_kernel::federation::IndexSyncStatus, RouterError> {
    RouterStore::new()
        .admin_index_sync_status(msg_caller(), args, crate::graph_client::index_sync_status)
        .await
}

/// Admin-only physical stable-memory inventory for every shard in a graph.
#[query(composite = true)]
async fn get_stable_memory_stats(
    graph_name: String,
) -> Result<Vec<types::GraphStableMemoryStats>, RouterError> {
    crate::rbac::authorize_stable_memory_diagnostics(&msg_caller())?;
    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id(&graph_name)?;
    let shards = store.list_shards_for_graph_id(graph_id)?;
    let mut stats = Vec::with_capacity(shards.len());
    for shard in shards {
        let memory = crate::graph_client::admin_stable_memory_stats(shard.graph_canister)
            .await
            .map_err(RouterError::Internal)?;
        stats.push(types::GraphStableMemoryStats {
            shard_id: shard.shard_id,
            graph_canister: shard.graph_canister,
            memory,
        });
    }
    Ok(stats)
}

/// Debug-only: dump the in-memory batch instruction log. Requires `batch-instr-log` feature.
#[query]
fn admin_take_batch_instr_log(offset: u32, limit: u32) -> Vec<String> {
    crate::instr_log::dump()
        .into_iter()
        .skip(offset as usize)
        .take(limit.clamp(1, 10_000) as usize)
        .collect()
}

#[cfg(feature = "batch-instr-log")]
/// Admin-only proxy: per-shard batch instruction logs from the Graph shard.
#[query(composite = true)]
async fn admin_graph_batch_instr_log(
    graph_name: String,
    offset: u32,
    limit: u32,
) -> Result<Vec<types::GraphBatchInstrLogPage>, RouterError> {
    crate::rbac::authorize_stable_memory_diagnostics(&msg_caller())?;
    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id(&graph_name)?;
    let shards = store.list_shards_for_graph_id(graph_id)?;
    let mut pages = Vec::with_capacity(shards.len());
    for shard in shards {
        let lines =
            crate::graph_client::admin_take_batch_instr_log(shard.graph_canister, offset, limit)
                .await
                .map_err(RouterError::Internal)?;
        pages.push(types::GraphBatchInstrLogPage {
            shard_id: shard.shard_id,
            graph_canister: shard.graph_canister,
            lines,
        });
    }
    Ok(pages)
}

// --- Test-only seams (`pocket-ic-e2e` feature) ---

/// Test-only (`pocket-ic-e2e`): inject a projection-lagging federated saga referencing an
/// already-committed `mutation_id`, then arm the recovery timer. Lets the E2E suite drive the
/// autonomous recovery driver from `ProjectionPending` to `Completed` without a client retry.
#[cfg(feature = "pocket-ic-e2e")]
#[update]
fn test_inject_projection_pending_saga(
    logical_graph_name: String,
    session: u64,
    seq: u64,
    mutation_id: gleaph_graph_kernel::plan_exec::MutationId,
    row_count: u64,
) -> Result<(), RouterError> {
    let caller = msg_caller();
    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id_authorized(&logical_graph_name, caller)?;
    let shards = store.list_live_shards_for_graph_id(graph_id)?;
    let key = ClientMutationKey::request(graph_id, session, seq);
    store.test_insert_projection_pending_record(&key, mutation_id, row_count, &shards);
    crate::recovery::arm_if_needed();
    Ok(())
}

/// Test-only (`pocket-ic-e2e`): declare a uniqueness constraint (admin-authorized, declare-on-empty)
/// so the E2E suite can exercise the ADR 0030 write-path lifecycle. Public `CREATE`/`DROP CONSTRAINT`
/// DDL remains `NotImplemented` (CREATE pending the publication decision, DROP pending a dedicated
/// lifecycle slice).
#[cfg(feature = "pocket-ic-e2e")]
#[update]
fn test_declare_unique_constraint(
    logical_graph_name: String,
    constraint_name: String,
    label: String,
    property: String,
) -> Result<(), RouterError> {
    let caller = msg_caller();
    auth::require_cap(&caller, gleaph_auth::AdminCaps::MANAGE_FEDERATION)?;
    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id_authorized(&logical_graph_name, caller)?;
    store.create_unique_constraint(graph_id, &constraint_name, false, &label, &property)
}

/// Test-only (`pocket-ic-e2e`): arm (or clear, with `0`) a Router write-path fault injection so
/// E2E suites can reproduce canonical commit / Router callback trap boundaries.
/// Admin-authorized. See [`crate::test_fault`].
#[cfg(feature = "pocket-ic-e2e")]
#[update]
fn test_arm_fault(code: u8) -> Result<(), RouterError> {
    auth::require_cap(&msg_caller(), gleaph_auth::AdminCaps::MANAGE_FEDERATION)?;
    let fault = crate::test_fault::fault_from_code(code)
        .ok_or_else(|| RouterError::InvalidArgument(format!("unknown fault code {code}")))?;
    crate::test_fault::arm(fault);
    Ok(())
}

/// Test-only (`pocket-ic-e2e`): inspect the mutation ceiling and exact durable direct-ingestion
/// outbox identities. Rows are returned in stable key order and values are not decoded.
#[cfg(feature = "pocket-ic-e2e")]
#[query]
fn test_vector_ingest_probe() -> Result<
    (
        u64,
        Vec<(u64, Principal, gleaph_graph_kernel::federation::ShardId, u8)>,
    ),
    RouterError,
> {
    auth::require_cap(&msg_caller(), gleaph_auth::AdminCaps::MANAGE_FEDERATION)?;
    Ok(crate::facade::stable::vector_ingest_outbox::test_outbox_probe())
}

/// Test-only (`pocket-ic-e2e`): inspect the durable bulk-load Start allocation boundary for one
/// client key. This exposes only the mutation counter, optional bound mutation id, and identity
/// family so an ingress-trap test can prove IC message rollback without adding production API.
#[cfg(feature = "pocket-ic-e2e")]
#[query]
fn test_bulk_load_start_probe(
    logical_graph_name: String,
    job: types::BulkLoadJobId,
) -> Result<(u64, Option<u64>, bool), RouterError> {
    let caller = msg_caller();
    auth::require_cap(&caller, gleaph_auth::AdminCaps::MANAGE_FEDERATION)?;
    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id_authorized(&logical_graph_name, caller)?;
    let counter = crate::facade::stable::ROUTER_MUTATION_COUNTER.with_borrow(|value| *value.get());
    let key = ClientMutationKey::request(graph_id, job.session, job.seq);
    let record = store.router_mutation_record(&key);
    let mutation_id = record.as_ref().map(|value| value.as_v1().mutation_id.raw());
    let is_bulk_load = record.as_ref().is_some_and(|value| {
        matches!(
            value.as_v1().request_identity,
            crate::facade::stable::label_stats::RouterMutationRequestIdentityV1::BulkLoadJob
        )
    });
    Ok((counter, mutation_id, is_bulk_load))
}

/// Test-only (`pocket-ic-e2e`): expand one publicly completed receipt into the fixed 65-row GC
/// fixture at the actual stable owner, then suppress the autonomous timer before simulated time is
/// advanced. Public commands still create and complete the template job.
#[cfg(feature = "pocket-ic-e2e")]
#[update]
fn test_seed_bulk_load_gc_fixture(
    logical_graph_name: String,
    job: types::BulkLoadJobId,
) -> Result<(), RouterError> {
    let caller = msg_caller();
    auth::require_cap(&caller, gleaph_auth::AdminCaps::MANAGE_FEDERATION)?;
    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id_authorized(&logical_graph_name, caller)?;
    let key = store.mutation_key_for_read(caller, graph_id, job.session, job.seq)?;
    store.test_expand_completed_bulk_load_receipts(key)?;
    crate::recovery::test_pause_for_exact_bulk_gc();
    Ok(())
}

/// Test-only (`pocket-ic-e2e`): execute exactly one production-owned bounded receipt-GC step.
#[cfg(feature = "pocket-ic-e2e")]
#[update]
fn test_bulk_load_gc_step(
    logical_graph_name: String,
    job: types::BulkLoadJobId,
) -> Result<(u32, u32, bool), RouterError> {
    let caller = msg_caller();
    auth::require_cap(&caller, gleaph_auth::AdminCaps::MANAGE_FEDERATION)?;
    crate::recovery::test_pause_for_exact_bulk_gc();
    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id_authorized(&logical_graph_name, caller)?;
    let key = store.mutation_key_for_read(caller, graph_id, job.session, job.seq)?;
    let step = store.bulk_load_receipt_gc_step(key, ic_cdk::api::time())?;
    Ok((step.scanned, step.removed, step.done))
}

/// Test-only (`pocket-ic-e2e`): observe parent existence, durable receipt-GC cursor, physical child
/// row count, and preserved terminal outcome without advancing GC.
#[cfg(feature = "pocket-ic-e2e")]
#[query]
fn test_bulk_load_gc_probe(
    logical_graph_name: String,
    job: types::BulkLoadJobId,
) -> Result<(bool, Option<u32>, u32, Option<String>), RouterError> {
    let caller = msg_caller();
    auth::require_cap(&caller, gleaph_auth::AdminCaps::MANAGE_FEDERATION)?;
    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id_authorized(&logical_graph_name, caller)?;
    let key = store.mutation_key_for_read(caller, graph_id, job.session, job.seq)?;
    store.test_bulk_load_gc_probe(key)
}

/// Test-only (`pocket-ic-e2e`): the status of a bulk-load update row, `(chunk, ordinal)` under
/// `job` (admin). Row records are keyed under their job's request, which the public
/// `mutation_status` does not address.
#[cfg(feature = "pocket-ic-e2e")]
#[query]
fn test_bulk_load_row_status(
    logical_graph_name: String,
    job: types::BulkLoadJobId,
    chunk: u32,
    ordinal: u32,
) -> Result<types::MutationStatus, RouterError> {
    let caller = msg_caller();
    auth::require_cap(&caller, gleaph_auth::AdminCaps::MANAGE_FEDERATION)?;
    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id_authorized(&logical_graph_name, caller)?;
    let key = store
        .mutation_key_for_read(caller, graph_id, job.session, job.seq)?
        .bulk_row(chunk, ordinal);
    let record = store
        .router_mutation_record(&key)
        .ok_or_else(|| RouterError::NotFound(format!("bulk-load row {key:?}")))?;
    let in_doubt =
        crate::facade::store::InDoubtView::new(&store, crate::facade::store::ic_time_ns());
    Ok(types::MutationStatus::from_record_with_in_doubt(
        &record,
        in_doubt.classify(&record),
    ))
}

/// Test-only (`pocket-ic-e2e`): force a `Reserved` reservation into `Reclaiming` (admin), so the
/// failure-injection suite can prove a same-`ClaimId` retry is fenced during a reclaim proof.
#[cfg(feature = "pocket-ic-e2e")]
#[update]
fn test_force_reclaiming(
    logical_graph_name: String,
    label: String,
    property: String,
    value: String,
) -> Result<bool, RouterError> {
    let caller = msg_caller();
    auth::require_cap(&caller, gleaph_auth::AdminCaps::MANAGE_FEDERATION)?;
    let store = RouterStore::new();
    let graph_id = store.resolve_graph_id_authorized(&logical_graph_name, caller)?;
    store.test_force_reclaiming_text(graph_id, &label, &property, &value)
}

#[cfg(test)]
mod model_image_tests {
    use super::checked_model_image;
    use crate::facade::stable::vector_index_catalog::{
        VectorIndexActivationState, VectorIndexDefRecord, VectorIndexLifecycle,
    };
    use crate::state::RouterError;
    use gleaph_graph_kernel::entry::{EmbeddingNameId, IndexNameId};
    use gleaph_graph_kernel::vector_index::{VectorEncoding, VectorIndexKind, VectorMetric};
    use gleaph_routing_wire::EmbeddingModelId;

    fn def(model: Option<EmbeddingModelId>, model_image: Option<[u8; 32]>) -> VectorIndexDefRecord {
        VectorIndexDefRecord {
            index_id: 1,
            index_name_id: IndexNameId::from_raw(1),
            embedding_name_id: EmbeddingNameId::from_raw(1),
            labels: Vec::new(),
            kind: VectorIndexKind::IvfFlat,
            metric: VectorMetric::Cosine,
            encoding: VectorEncoding::I8,
            dims: 384,
            model,
            model_image,
            target: None,
            activation_state: VectorIndexActivationState::Registered,
            lifecycle: VectorIndexLifecycle::Active,
            search_weights: gleaph_graph_kernel::search_weights::SearchWeights::default(),
            tuned: None,
            late: None,
            source: None,
        }
    }

    #[test]
    fn an_index_with_a_model_takes_only_its_image() {
        let model = Some(EmbeddingModelId::BekkoEmbeddingV1A8m);
        assert_eq!(
            checked_model_image("e", &def(model, None), Some([1; 32])).unwrap(),
            Some([1; 32])
        );
        assert_eq!(
            checked_model_image("e", &def(model, Some([1; 32])), Some([1; 32])).unwrap(),
            Some([1; 32])
        );
        assert!(matches!(
            checked_model_image("e", &def(model, Some([1; 32])), Some([2; 32])),
            Err(RouterError::Conflict(_))
        ));
        assert!(matches!(
            checked_model_image("e", &def(model, None), None),
            Err(RouterError::InvalidArgument(message)) if message.contains("image")
        ));
    }

    #[test]
    fn an_index_without_a_model_takes_no_image() {
        assert_eq!(
            checked_model_image("e", &def(None, None), None).unwrap(),
            None
        );
        assert!(matches!(
            checked_model_image("e", &def(None, None), Some([1; 32])),
            Err(RouterError::InvalidArgument(_))
        ));
    }
}

#[cfg(test)]
mod vertex_embedding_validation_tests {
    use super::prepare_vertex_embedding_items;
    use crate::facade::stable::vector_ingest_outbox;
    use crate::facade::store::RouterStore;
    use crate::init::RouterInitArgs;
    use crate::state::RouterError;
    use crate::types;
    use candid::Principal;
    use gleaph_graph_kernel::entry::{GraphId, VertexLabelId};
    use gleaph_graph_kernel::federation::{
        ElementIdEncodingKey, GlobalVertexId, LocalVertexId, ShardId, ShardRegistryEntry,
        encode_global_vertex_id,
    };
    use gleaph_graph_kernel::vector_index::{
        IndexedEmbeddingSpec, VectorEncoding, VectorIndexKind, VectorMetric,
        VectorSyncBatchOutcome, VectorSyncTerminalError, VertexEmbeddingIngestionResult,
        VertexEmbeddingProjectionOutcome,
    };

    fn reset_router_state() {
        let store = RouterStore::new();
        store.init_from_args(&RouterInitArgs {
            issuing_principal: Principal::anonymous(),
            initial_admins: Vec::new(),
            provision_canister: None,
        });
        vector_ingest_outbox::clear_for_test();
    }

    fn spec() -> IndexedEmbeddingSpec {
        IndexedEmbeddingSpec {
            embedding_name_id: 1,
            index_id: 7,
            kind: VectorIndexKind::IvfFlat,
            metric: VectorMetric::L2Squared,
            encoding: VectorEncoding::F32,
            dims: 2,
            labels: vec![VertexLabelId::from_raw(1)],
            late: None,
        }
    }

    fn shard() -> ShardRegistryEntry {
        ShardRegistryEntry {
            shard_id: ShardId::new(3),
            graph_canister: Principal::self_authenticating([3; 32]),
            index_canister: Principal::self_authenticating([4; 32]),
            graph_id: GraphId::from_raw(1),
            registered_at_ns: 0,
            index_attached: true,
            vector_canister: None,
            vector_index_attached: false,
        }
    }

    fn item(local_vertex_id: u32, values: Vec<f32>) -> types::AdminIngestVertexEmbeddingBatchItem {
        let encoded = encode_global_vertex_id(
            &ElementIdEncodingKey::host_test_fixture(),
            GlobalVertexId::new(ShardId::new(3), local_vertex_id.into()),
        );
        types::AdminIngestVertexEmbeddingBatchItem {
            encoded_vertex_id: encoded.0.to_vec(),
            values,
            late: None,
        }
    }

    fn prepare(
        items: Vec<types::AdminIngestVertexEmbeddingBatchItem>,
    ) -> Result<super::PreparedVertexEmbeddingItems, RouterError> {
        prepare_vertex_embedding_items(
            items,
            GraphId::from_raw(1),
            Principal::self_authenticating([7; 32]),
            &ElementIdEncodingKey::host_test_fixture(),
            &[shard()],
            &spec(),
        )
    }

    fn mutation_counter() -> u64 {
        crate::facade::stable::ROUTER_MUTATION_COUNTER.with_borrow(|counter| *counter.get())
    }

    fn accepted_row(
        mutation_id: u64,
        local_vertex_id: u32,
        vector_target: Principal,
        shard_id: ShardId,
    ) -> vector_ingest_outbox::VectorIngestOutboxState {
        vector_ingest_outbox::intent_for_test(
            vector_ingest_outbox::NewVectorIngestIntent {
                graph_id: GraphId::from_raw(1),
                graph_target: Principal::self_authenticating([3; 32]),
                vector_target,
                shard_id,
                local_vertex_id: LocalVertexId::from(local_vertex_id),
                spec: spec(),
                bytes: vec![local_vertex_id as u8, 0, 0, 0],
                late_bytes: Vec::new(),
            },
            mutation_id,
            vector_ingest_outbox::VectorIngestIntentPhase::AwaitingVector,
        )
    }

    #[test]
    fn initial_vector_delivery_publishes_and_applies_each_exact_lane() {
        let _guard = vector_ingest_outbox::test_lock();
        vector_ingest_outbox::clear_for_test();

        let shared_target = Principal::from_slice(&[1]);
        let other_target = Principal::from_slice(&[2]);
        let shard_a = ShardId::new(11);
        let shard_b = ShardId::new(12);
        let shard_c = ShardId::new(13);
        let rows = vec![
            (accepted_row(10, 1, shared_target, shard_a), 0),
            (accepted_row(11, 2, shared_target, shard_b), 1),
            (accepted_row(12, 3, shared_target, shard_a), 2),
            (accepted_row(13, 4, other_target, shard_c), 3),
            (accepted_row(14, 5, other_target, shard_c), 4),
        ];
        vector_ingest_outbox::insert_intents_for_test(
            &rows.iter().map(|(row, _)| row.clone()).collect::<Vec<_>>(),
        )
        .expect("seed accepted rows");

        let calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let calls_for_publisher = calls.clone();
        let mut results: Vec<Result<VertexEmbeddingIngestionResult, String>> = rows
            .iter()
            .map(|(row, _)| {
                Ok(VertexEmbeddingIngestionResult {
                    embedding_version: row.mutation_id,
                    projection_outcome: VertexEmbeddingProjectionOutcome::Pending,
                })
            })
            .collect();

        futures::executor::block_on(super::deliver_initial_vector_rows(
            rows.clone(),
            &mut results,
            move |vector_target, operations| {
                let shard_id = operations
                    .first()
                    .expect("a published lane is nonempty")
                    .subject
                    .shard_id();
                let mutation_ids: Vec<_> = operations.iter().map(|op| op.mutation_id).collect();
                calls_for_publisher
                    .borrow_mut()
                    .push((vector_target, shard_id, mutation_ids));
                let outcome = match (vector_target, shard_id) {
                    (target, shard) if target == shared_target && shard == shard_a => {
                        VectorSyncBatchOutcome::Progress { applied: 1 }
                    }
                    (target, shard) if target == shared_target && shard == shard_b => {
                        VectorSyncBatchOutcome::Terminal {
                            applied: 0,
                            failed_index: 0,
                            error: VectorSyncTerminalError::SubjectTablePressure,
                        }
                    }
                    (target, shard) if target == other_target && shard == shard_c => {
                        VectorSyncBatchOutcome::Progress { applied: 2 }
                    }
                    _ => panic!("unexpected Vector lane {vector_target} / {shard_id:?}"),
                };
                async move { Ok(outcome) }
            },
        ));

        let mut calls = calls.borrow().clone();
        calls.sort_unstable_by_key(|(vector_target, shard_id, _)| (*vector_target, *shard_id));
        assert_eq!(
            calls,
            vec![
                (shared_target, shard_a, vec![10, 12]),
                (shared_target, shard_b, vec![11]),
                (other_target, shard_c, vec![13, 14]),
            ],
            "the initial loop must publish each exact lane in mutation order"
        );
        assert_eq!(
            results,
            vec![
                Ok(VertexEmbeddingIngestionResult {
                    embedding_version: 10,
                    projection_outcome: VertexEmbeddingProjectionOutcome::Applied,
                }),
                Ok(VertexEmbeddingIngestionResult {
                    embedding_version: 11,
                    projection_outcome: VertexEmbeddingProjectionOutcome::Pending,
                }),
                Ok(VertexEmbeddingIngestionResult {
                    embedding_version: 12,
                    projection_outcome: VertexEmbeddingProjectionOutcome::Pending,
                }),
                Ok(VertexEmbeddingIngestionResult {
                    embedding_version: 13,
                    projection_outcome: VertexEmbeddingProjectionOutcome::Applied,
                }),
                Ok(VertexEmbeddingIngestionResult {
                    embedding_version: 14,
                    projection_outcome: VertexEmbeddingProjectionOutcome::Applied,
                }),
            ],
            "each lane outcome must update only its own original result positions"
        );
        assert_eq!(
            vector_ingest_outbox::scan(None, 8)
                .0
                .into_iter()
                .map(|row| (row.mutation_id, row.phase))
                .collect::<Vec<_>>(),
            vec![
                (
                    10,
                    vector_ingest_outbox::VectorIngestIntentPhase::AwaitingFrontier
                ),
                (
                    11,
                    vector_ingest_outbox::VectorIngestIntentPhase::AwaitingVector
                ),
                (
                    12,
                    vector_ingest_outbox::VectorIngestIntentPhase::AwaitingVector
                ),
                (
                    13,
                    vector_ingest_outbox::VectorIngestIntentPhase::AwaitingFrontier
                ),
                (
                    14,
                    vector_ingest_outbox::VectorIngestIntentPhase::AwaitingFrontier
                ),
            ],
            "outbox transitions must follow each lane's applied prefix"
        );
        vector_ingest_outbox::clear_for_test();
    }

    #[test]
    fn dimension_mismatch_rejects_before_router_side_effects() {
        let _guard = vector_ingest_outbox::test_lock();
        reset_router_state();

        let error = prepare(vec![item(1, vec![1.0, 2.0]), item(2, vec![1.0, 2.0, 3.0])])
            .expect_err("invalid suffix must reject the complete Router batch");
        assert_eq!(
            error,
            RouterError::InvalidArgument(
                "values length 3 is not 1 to 1024 vectors of the vector index dims 2".to_string()
            )
        );
        assert!(
            prepare(vec![item(4, vec![1.0, 2.0, 3.0, 4.0])]).is_ok(),
            "two passage vectors of the index dims are one item"
        );
        vector_ingest_outbox::clear_for_test();
        assert_eq!(
            vector_ingest_outbox::total_len(),
            0,
            "invalid values must not mutate the Router ingestion outbox"
        );
        assert_eq!(
            prepare(vec![item(3, vec![4.0, 5.0])])
                .expect("valid batch")
                .len(),
            1
        );
        assert_eq!(
            mutation_counter(),
            0,
            "preparation must not allocate a stamp"
        );
    }

    #[test]
    fn non_finite_values_reject_before_router_side_effects() {
        let _guard = vector_ingest_outbox::test_lock();
        for non_finite in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            reset_router_state();

            let error = prepare(vec![
                item(1, vec![1.0, 2.0]),
                item(2, vec![1.0, non_finite]),
            ])
            .expect_err("non-finite suffix must reject the complete Router batch");
            assert_eq!(
                error,
                RouterError::InvalidArgument("values must be finite".to_string())
            );
            assert_eq!(
                vector_ingest_outbox::total_len(),
                0,
                "invalid values must not mutate the Router ingestion outbox"
            );
            assert_eq!(
                prepare(vec![item(3, vec![4.0, 5.0])])
                    .expect("valid batch")
                    .len(),
                1
            );
            assert_eq!(
                mutation_counter(),
                0,
                "preparation must not allocate a stamp"
            );
        }
    }
}
