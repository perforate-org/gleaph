//! Prepared query catalog on the router (plan wire blobs).

use crate::gql::DispatchRequest;
use candid::Principal;
use ic_cdk::api::msg_caller;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;

use crate::gql::build_router_block_plan;
use gleaph_gql_ic::decode_gql_params_blob;
use gleaph_gql_ic_wire::DecimalScale;
use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::heap_cache::{CacheLimits, HeapLruCache};
use gleaph_graph_kernel::plan_exec::{GqlExecutionMode, GqlQueryResult, ReadMode};
use gleaph_prepared_api::{
    GraphIdentity, MANIFEST_VERSION, OperationKind, PreparedManifest, PreparedOperation,
    PreparedOperationRecord, PreparedRegistration, PreparedSortSpec,
};
use gleaph_prepared_runtime::parse_prepared_source;
use leaph_gql::program_modification::classify_program;
use leaph_gql::type_check::NoSchema;
use leaph_gql_planner::PhysicalPlan;
use leaph_gql_planner::plan::PlanOp;
use leaph_gql_planner::wire::encode_block_plans;

use crate::decimal_scales::decimal_scales;
use crate::execution_path::check_prepared_execution_path;
use crate::facade::stable::ROUTER_PREPARED_PLANS;
use crate::facade::stable::graph_catalog;
use crate::facade::stable::prepared_catalog::{
    PreparedPlanKey, PreparedPlanRecord, PreparedPlanRecordV1, get_prepared_plan,
    insert_prepared_plan, remove_prepared_plan,
};
use crate::facade::store::RouterStore;
use crate::gql::dispatch_plan_blob;
use crate::graph_context;
use crate::index_catalog::graph_stats_for;
use crate::rbac::{
    authorize_prepared_execute, authorize_prepared_graph_change, authorize_prepared_registrar,
};
use crate::state::RouterError;
use crate::vector_sync;
use gleaph_auth::Privilege;

const POST_UPGRADE_PREPARED_CACHE_LIMIT: usize = 32;

/// Bounds of the derived sorted-plan heap cache: 128 variants and 4 MiB of plan blob bytes.
/// Past either bound the least recently used variant is evicted, so a long-lived canister cannot
/// grow the map without limit (GAP-2026-07-31-001).
const PREPARED_SORTED_CACHE_LIMITS: CacheLimits =
    CacheLimits::new(NonZeroUsize::new(128).unwrap(), 4 * 1024 * 1024);

/// Maximum number of operations accepted by one [`prepare`] batch (ADR 0061).
pub use gleaph_prepared_api::MAX_PREPARED_BATCH;

#[derive(Clone, Debug)]
pub(crate) struct PreparedQueryCache {
    _program: leaph_gql::ast::GqlProgram,
    _comments: Vec<leaph_gql::token::Comment>,
    pub(crate) plan: PhysicalPlan,
    pub(crate) plan_blob: Vec<u8>,
    /// The digits after the point that the result's columns of decimals are written with.
    decimal_scales: Vec<DecimalScale>,
    requires_write_path: bool,
}

enum PreparedCacheEntry {
    Ready(Box<PreparedQueryCache>),
    Failed(String),
}

/// One validated term of a caller-selected prepared ordering: the allowed key
/// text plus its normalized direction.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct PreparedSortTerm {
    key: String,
    descending: bool,
}

/// Cache-key identity of one normalized sort specification. Term order is
/// preserved because `ORDER BY a ASC, b DESC` and `ORDER BY b DESC, a ASC`
/// are different plans.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct PreparedSortSignature(Vec<PreparedSortTerm>);

type PreparedSortedCache =
    HeapLruCache<(PreparedPlanKey, PreparedSortSignature), PreparedQueryCache>;

fn sorted_variant_weight(
    _: &(PreparedPlanKey, PreparedSortSignature),
    cache: &PreparedQueryCache,
) -> usize {
    cache.plan_blob.len()
}

thread_local! {
    /// Derived sorted plans keyed by `(operation, normalized sort signature)`.
    /// Heap-only derived state (ADR 0053): stable storage keeps only the query
    /// source and metadata, and every entry rebuilds lazily after an upgrade
    /// or an upsert invalidation.
    static PREPARED_SORTED_CACHE: RefCell<PreparedSortedCache> =
        RefCell::new(HeapLruCache::new(PREPARED_SORTED_CACHE_LIMITS, sorted_variant_weight));
}

thread_local! {
    static PREPARED_QUERY_CACHE: RefCell<BTreeMap<PreparedPlanKey, PreparedCacheEntry>> =
        const { RefCell::new(BTreeMap::new()) };
}

/// Plan a prepared query through the production Router ingress planning seam.
///
/// This is the exact planning path used by prepared registration after authorization,
/// exposed without `msg_caller` so unit tests can drive it with an explicit principal.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "retained as the explicit test planning seam")
)]
pub(crate) fn plan_prepared_query(
    query: &str,
    caller: Principal,
) -> Result<(PhysicalPlan, GraphId, bool), RouterError> {
    let parsed =
        parse_prepared_source(query).map_err(|e| RouterError::InvalidArgument(e.to_string()))?;
    let planned = plan_prepared_program(&parsed.program, caller, None)?;
    Ok((planned.plan, planned.graph_id, planned.requires_write_path))
}

/// A prepared program planned for the one graph it runs on.
struct PlannedPrepared {
    plan: PhysicalPlan,
    graph_id: GraphId,
    requires_write_path: bool,
    decimal_scales: Vec<DecimalScale>,
}

fn plan_prepared_program(
    program: &leaph_gql::ast::GqlProgram,
    caller: Principal,
    forced_graph_id: Option<GraphId>,
) -> Result<PlannedPrepared, RouterError> {
    let store = RouterStore::new();
    let resolved = match forced_graph_id {
        Some(graph_id) => graph_context::ResolvedGraphContext::for_bound_graph(graph_id),
        None => graph_context::resolve_graph_context(&store, program, caller)?,
    };
    let seed = graph_context::session_graph_seed(&store, resolved, caller);
    leaph_gql::validate::validate_with_seed(program, Some(&seed))
        .map_err(|e| RouterError::InvalidArgument(e.to_string()))?;
    let tx = program
        .transaction_activity
        .as_ref()
        .ok_or_else(|| RouterError::InvalidArgument("missing transaction".into()))?;
    let block = tx
        .body
        .as_ref()
        .ok_or_else(|| RouterError::InvalidArgument("missing statement block".into()))?;
    let dispatch = crate::use_graph::resolve_ingress_dispatch(
        &store,
        program,
        block,
        caller,
        resolved.graph_id(),
    )?;
    crate::facade::stable::graph_type_catalog::validate_block_schema_for_graph(
        &dispatch.plan_block,
        &seed,
        dispatch.dispatch_graph_id,
    )?;
    let stats = graph_stats_for(dispatch.dispatch_graph_id);
    let open = NoSchema;
    let mut typed = None;
    let schema = crate::facade::stable::graph_type_catalog::property_schema_for_planning(
        dispatch.dispatch_graph_id,
        &open,
        &mut typed,
    )?;
    let plan = build_router_block_plan(&dispatch.plan_block, schema, &stats)?;
    let decimal_scales = decimal_scales(&dispatch.plan_block, schema);
    let requires_write_path = plan.has_dml();
    let classified = classify_program(program).requires_write_path();
    if requires_write_path != classified {
        return Err(RouterError::InvalidArgument(
            "planner DML content does not match program classification".into(),
        ));
    }
    if requires_write_path && !plan.is_pure_insert() {
        crate::gql::enforce_multi_dml_bundle_gate(&store, dispatch.dispatch_graph_id, block)?;
    }
    let session_current = graph_context::session_current_after_activity(&store, program, caller)?;
    let (graph_id, plan) = match crate::use_graph::analyze_use_graph_v2_dispatch(
        plan,
        &store,
        caller,
        session_current,
        resolved.graph_id(),
    )? {
        crate::use_graph::UseGraphV2Dispatch::EffectiveGraph { plan } => {
            (dispatch.dispatch_graph_id, plan)
        }
        crate::use_graph::UseGraphV2Dispatch::Single { graph_id, plan } => (graph_id, plan),
        crate::use_graph::UseGraphV2Dispatch::Multi { .. }
        | crate::use_graph::UseGraphV2Dispatch::Join { .. } => {
            return Err(RouterError::InvalidArgument(
                "prepared queries with multi-graph USE GRAPH merge are not supported".into(),
            ));
        }
    };
    Ok(PlannedPrepared {
        plan,
        graph_id,
        requires_write_path,
        decimal_scales,
    })
}

/// Leading-seed-prefix op classification, mirroring the graph executor's
/// `is_router_seed_skippable_op`: these ops are skipped on the wire only when effective
/// Router seed bindings ride along, so an index anchor among them must be servable by
/// Router seeding at dispatch time or the operation fails for every caller.
fn is_leading_seed_prefix_op(op: &PlanOp) -> bool {
    matches!(
        op,
        PlanOp::NodeScan { label: Some(_), .. }
            | PlanOp::PropertyFilter { .. }
            | PlanOp::IndexScan { .. }
            | PlanOp::IndexIntersection { .. }
    )
}

/// One index anchor extracted from a plan's leading seed prefix.
struct LeadingIndexAnchor {
    variable: String,
    property: String,
}

fn leading_index_anchors(plan: &PhysicalPlan) -> Vec<LeadingIndexAnchor> {
    let mut anchors = Vec::new();
    for op in plan
        .ops()
        .iter()
        .take_while(|op| is_leading_seed_prefix_op(op))
    {
        match op {
            PlanOp::IndexScan {
                variable, property, ..
            } => anchors.push(LeadingIndexAnchor {
                variable: variable.to_string(),
                property: property.to_string(),
            }),
            PlanOp::IndexIntersection {
                variable, scans, ..
            } => {
                for scan in scans {
                    anchors.push(LeadingIndexAnchor {
                        variable: variable.to_string(),
                        property: scan.property.to_string(),
                    });
                }
            }
            _ => {}
        }
    }
    anchors
}

/// Registration-time servability gate: every index anchor in a plan's leading seed prefix
/// must resolve to exactly one Active posting namespace in the Router index catalog — the
/// same resolution (`active_vertex_physical_index`) Router seeding performs at dispatch.
/// A leading anchor the executing topology does not serve would otherwise be rejected at
/// run time for every caller (`IndexScan(no index client)`, the 2026-08-24 knowledge-demo
/// shortest-path failure shape). Edge and conditional anchors stay dispatch-extracted:
/// edge extraction pairs with `EdgeBindEndpoints`, and conditional scans carry a designed
/// null-parameter full-scan fallback.
fn validate_leading_index_anchor_servability(
    graph_id: GraphId,
    plan: &PhysicalPlan,
) -> Result<(), RouterError> {
    for anchor in leading_index_anchors(plan) {
        let property_id = crate::facade::stable::ROUTER_PROPERTY_CATALOG
            .with_borrow(|catalog| catalog.get_id(graph_id, &anchor.property));
        let Some(property_id) = property_id else {
            return Err(RouterError::InvalidArgument(format!(
                "leading index anchor on variable '{}' cannot be served: property '{}' is not interned on this graph",
                anchor.variable, anchor.property
            )));
        };
        if let Err(reason) = crate::facade::stable::indexed_catalog::active_vertex_physical_index(
            graph_id,
            None,
            property_id,
        ) {
            return Err(RouterError::InvalidArgument(format!(
                "leading index anchor on variable '{}': index on property '{}' is defined but not served to the executing topology ({reason}); drop the index or add seeds/topology support",
                anchor.variable, anchor.property
            )));
        }
    }
    Ok(())
}

/// Registration-time validation of `@text-fusion` metadata.
///
/// Fusion is an execution contract, so a bad declaration must fail at `prepare` rather than for
/// every caller at run time: the directive must name at least two properties, the first must be
/// the property the plan's leading `TextScan` scores, there must be exactly one leading scan, and
/// every listed property must be covered by a planning-visible (Ready, attached) TEXT index on
/// the scan label.
fn validate_text_fusion(
    store: &RouterStore,
    graph_id: GraphId,
    plan: &PhysicalPlan,
    metadata: &Option<PreparedOperation>,
) -> Result<(), RouterError> {
    let Some(properties) = metadata
        .as_ref()
        .and_then(|metadata| metadata.text_fusion.as_ref())
    else {
        return Ok(());
    };
    if properties.len() < 2 {
        return Err(RouterError::InvalidArgument(
            "@text-fusion needs at least two properties".into(),
        ));
    }
    let Some((scan, tail)) = plan.ops().split_first() else {
        return Err(RouterError::InvalidArgument(
            "@text-fusion requires a leading TextScan".into(),
        ));
    };
    let PlanOp::TextScan {
        label, property, ..
    } = scan
    else {
        return Err(RouterError::InvalidArgument(
            "@text-fusion requires a leading TextScan".into(),
        ));
    };
    if tail.iter().any(|op| matches!(op, PlanOp::TextScan { .. })) {
        return Err(RouterError::InvalidArgument(
            "@text-fusion supports exactly one TextScan".into(),
        ));
    }
    let label_id = store
        .lookup_vertex_label_id(graph_id, label.as_ref())
        .map_err(|e| RouterError::InvalidArgument(format!("label {}: {e}", label.as_ref())))?;
    let primary = store
        .lookup_property_id(graph_id, property)
        .map_err(|e| RouterError::InvalidArgument(format!("scanned property {property}: {e}")))?;
    let mut ids = Vec::with_capacity(properties.len());
    for fused in properties {
        let id = store.lookup_property_id(graph_id, fused).map_err(|e| {
            RouterError::InvalidArgument(format!("@text-fusion property {fused}: {e}"))
        })?;
        ids.push(id);
    }
    if ids[0] != primary {
        return Err(RouterError::InvalidArgument(format!(
            "@text-fusion must list the scanned property {property:?} first"
        )));
    }
    let visible =
        crate::facade::stable::text_index_catalog::planning_visible_text_indexes(graph_id);
    for (fused, id) in properties.iter().zip(ids) {
        let covered = visible
            .iter()
            .any(|def| def.label_id == label_id && def.property_id == id);
        if !covered {
            return Err(RouterError::InvalidArgument(format!(
                "@text-fusion property {fused:?} has no Ready, attached TEXT index on this label"
            )));
        }
    }
    Ok(())
}

/// Register or replace named prepared operations in one atomic batch (idempotent upsert).
///
/// The batch is all-or-nothing: every operation is parsed, planned, and metadata-completed
/// before any stable record or heap-cache entry is written; a single failure leaves the catalog
/// unchanged and reports the first failing operation in batch order (ADR 0061).
pub fn prepare(operations: Vec<PreparedRegistration>) -> Result<(), RouterError> {
    prepare_batch_core(&operations, msg_caller())
}

pub(crate) fn prepare_batch_core(
    operations: &[PreparedRegistration],
    caller: Principal,
) -> Result<(), RouterError> {
    authorize_prepared_registrar(&caller)?;
    if operations.len() > MAX_PREPARED_BATCH {
        return Err(RouterError::InvalidArgument(format!(
            "prepared batch exceeds the limit of {MAX_PREPARED_BATCH} operations"
        )));
    }
    let mut names = BTreeSet::new();
    for operation in operations {
        crate::facade::store::validate_metadata_name(&operation.name)?;
        if !names.insert(operation.name.as_str()) {
            return Err(RouterError::InvalidArgument(format!(
                "duplicate prepared operation name {:?} in batch",
                operation.name
            )));
        }
    }
    // Phase 1: plan and complete metadata for every operation without writing. The first
    // failure in batch order aborts the whole batch before any catalog mutation.
    let store = RouterStore::new();
    let mut committed = Vec::with_capacity(operations.len());
    for operation in operations {
        let (cache, graph_id) = build_prepared_cache(&operation.query, caller, None)
            .map_err(|error| batch_op_error(&operation.name, error))?;
        let existing_graph = get_prepared_plan(&PreparedPlanKey::new(&operation.name))
            .map(|record| record.as_v1().graph_id);
        authorize_prepared_graph_change(&caller, graph_id, existing_graph)
            .map_err(|error| batch_op_error(&operation.name, error))?;
        // ADR 0074: extract the static requirement set from the exact plan that
        // was just built, through the same walker enforcement uses at execution time.
        let required_privileges = crate::authz::extract_live(&store, &cache.plan, graph_id);
        validate_leading_index_anchor_servability(graph_id, &cache.plan)
            .map_err(|error| batch_op_error(&operation.name, error))?;
        let mut metadata = operation.metadata.clone();
        if let Some(metadata) = &mut metadata {
            let open = NoSchema;
            let mut typed = None;
            let schema = crate::facade::stable::graph_type_catalog::property_schema_for_planning(
                graph_id, &open, &mut typed,
            )
            .map_err(|error| batch_op_error(&operation.name, error))?;
            crate::prepared_documentation::complete_parameter_metadata(
                &cache._program,
                schema,
                metadata,
            )
            .map_err(|error| {
                batch_op_error(&operation.name, RouterError::InvalidArgument(error))
            })?;
            crate::prepared_documentation::complete_result_schema(
                &cache._program,
                schema,
                metadata,
            )
            .map_err(|error| {
                batch_op_error(&operation.name, RouterError::InvalidArgument(error))
            })?;
            crate::prepared_documentation::apply_to_operation(
                &cache._program.doc_comments,
                metadata,
            );
        }
        validate_prepared_metadata(&operation.name, cache.requires_write_path, &metadata)
            .map_err(|error| batch_op_error(&operation.name, error))?;
        validate_text_fusion(&store, graph_id, &cache.plan, &metadata)
            .map_err(|error| batch_op_error(&operation.name, error))?;
        committed.push((
            PreparedPlanKey::new(&operation.name),
            PreparedPlanRecord::V1(PreparedPlanRecordV1 {
                graph_id,
                query: operation.query.clone(),
                metadata,
                required_privileges,
            }),
            cache,
        ));
    }
    // Phase 2: commit every stable record and heap-cache entry only after all operations
    // planned. Each commit first cascade-revokes stale `EXECUTE PreparedQuery` rows for the
    // name (ADR 0074): an EXECUTE row is valid only against the requirement set
    // it was published for, so replacing a record forces explicit re-publication.
    for (key, record, cache) in committed {
        revoke_stale_publication_rows(&key.name);
        insert_prepared_plan(key.clone(), record);
        // The source and metadata were just replaced: plans derived from the previous
        // generation must not survive. The new base plan is cached after the invalidation.
        invalidate_prepared_caches(&key);
        insert_prepared_cache(key, PreparedCacheEntry::Ready(Box::new(cache)));
    }
    Ok(())
}

/// Cascade-revoke every stored `EXECUTE PreparedQuery` row for `name`, all subjects.
///
/// ADR 0074 keeps publication bounded by its publisher's privileges **for the
/// requirement set published against**. There is no registration-time auto-seed (deleted in
/// slice 3); rows exist only through gated `GRANT EXECUTE ON PREPARED QUERY` statements, so
/// any upsert that replaces the requirement set — or any drop that removes the record — must
/// invalidate them. Infallible by construction: exact-key removals over a snapshot.
fn revoke_stale_publication_rows(name: &str) {
    let targets: Vec<_> = crate::facade::auth::grant_rows()
        .into_iter()
        .filter(|row| matches!(&row.privilege, Privilege::ExecutePreparedQuery { name: row_name } if row_name.as_str() == name))
        .map(|row| (row.subject, row.privilege))
        .collect();
    for (subject, privilege) in targets {
        let removed = crate::facade::auth::remove_grant(subject, &privilege);
        debug_assert!(
            removed,
            "revocation snapshot came from the same stable map within one message"
        );
    }
}

/// The one place that decides how a per-operation failure leaves a batch (ADR 0061):
///
/// - an authorization denial stays the bare `Forbidden` — it is not a fact about the
///   operation's content, and naming the operation would describe the catalog to a caller
///   who may not change it;
/// - a cross-graph name `Conflict` keeps its variant and names the operation;
/// - everything else is an operation-content failure: `InvalidArgument` naming the operation.
fn batch_op_error(name: &str, error: RouterError) -> RouterError {
    match error {
        RouterError::Forbidden => RouterError::Forbidden,
        RouterError::Conflict(message) => {
            RouterError::Conflict(format!("prepared op '{name}': {message}"))
        }
        other => RouterError::InvalidArgument(format!("prepared op '{name}': {other}")),
    }
}

fn validate_prepared_metadata(
    name: &str,
    requires_write_path: bool,
    metadata: &Option<PreparedOperation>,
) -> Result<(), RouterError> {
    let Some(metadata) = metadata else {
        return Ok(());
    };
    let expected_kind = if requires_write_path {
        OperationKind::Update
    } else {
        OperationKind::Query
    };
    if metadata.name != name {
        return Err(RouterError::InvalidArgument(format!(
            "prepared metadata name {:?} does not match upsert name {:?}",
            metadata.name, name
        )));
    }
    if metadata.kind != expected_kind {
        return Err(RouterError::InvalidArgument(format!(
            "prepared metadata kind for {name:?} does not match the planned execution path"
        )));
    }
    Ok(())
}

pub(crate) fn build_prepared_cache(
    query: &str,
    caller: Principal,
    forced_graph_id: Option<GraphId>,
) -> Result<(PreparedQueryCache, GraphId), RouterError> {
    let parsed =
        parse_prepared_source(query).map_err(|e| RouterError::InvalidArgument(e.to_string()))?;
    let PlannedPrepared {
        plan,
        graph_id,
        requires_write_path,
        decimal_scales,
    } = plan_prepared_program(&parsed.program, caller, forced_graph_id)?;
    let plan_blob = encode_block_plans(std::slice::from_ref(&plan), requires_write_path)
        .map_err(|e| RouterError::InvalidArgument(e.to_string()))?;
    Ok((
        PreparedQueryCache {
            _program: parsed.program,
            _comments: parsed.comments,
            plan,
            plan_blob,
            decimal_scales,
            requires_write_path,
        },
        graph_id,
    ))
}

fn insert_prepared_cache(key: PreparedPlanKey, entry: PreparedCacheEntry) {
    PREPARED_QUERY_CACHE.with_borrow_mut(|cache| {
        cache.insert(key, entry);
    });
}

fn cached_prepared_cache(key: &PreparedPlanKey) -> Option<PreparedQueryCache> {
    PREPARED_QUERY_CACHE.with_borrow(|cache| match cache.get(key) {
        Some(PreparedCacheEntry::Ready(entry)) => Some((**entry).clone()),
        Some(PreparedCacheEntry::Failed(reason)) => {
            let _ = reason;
            None
        }
        None => None,
    })
}

fn prepare_cache_for_execution(
    key: &PreparedPlanKey,
    graph_id: GraphId,
    record: &PreparedPlanRecordV1,
    caller: Principal,
) -> Result<PreparedQueryCache, RouterError> {
    if let Some(cache) = cached_prepared_cache(key) {
        return Ok(cache);
    }
    match build_prepared_cache(&record.query, caller, Some(graph_id)) {
        Ok((cache, planned_graph_id)) if planned_graph_id == graph_id => {
            insert_prepared_cache(
                key.clone(),
                PreparedCacheEntry::Ready(Box::new(cache.clone())),
            );
            Ok(cache)
        }
        Ok((_, planned_graph_id)) => Err(RouterError::InvalidArgument(format!(
            "prepared query resolved to graph {planned_graph_id:?}, expected {graph_id:?}"
        ))),
        Err(error) => {
            insert_prepared_cache(key.clone(), PreparedCacheEntry::Failed(error.to_string()));
            Err(error)
        }
    }
}

/// Live-walk input for the EXPLAIN AUTHORIZATION drift fallback (ADR 0084): replan the
/// record's current source exactly as execution would, so the diagnostic inherits
/// enforcement's stored-primary/live-fallback rule instead of a second semantics.
///
/// Heap-only: a successful replan lands in the ordinary prepared plan cache and nothing
/// touches stable state. `Err`/`None` fails closed — the explanation proceeds on the
/// stored requirement set rather than surfacing planner internals to the diagnostic.
pub(crate) fn live_requirements_for_explanation(
    key: &PreparedPlanKey,
    v1: &PreparedPlanRecordV1,
    asker: Principal,
) -> Option<PhysicalPlan> {
    let cache = prepare_cache_for_execution(key, v1.graph_id, v1, asker).ok()?;
    Some(cache.plan)
}

/// Best-effort prepared cache warmup after canister upgrade.
///
/// Stable query records remain authoritative. A failed parse or plan is recorded in heap state and
/// does not abort the upgrade; the next execution retries the failed entry lazily. The bounded
/// pass prevents a large catalog from exhausting the post-upgrade instruction budget.
pub(crate) fn rebuild_prepared_caches_after_upgrade() {
    PREPARED_QUERY_CACHE.with_borrow_mut(BTreeMap::clear);
    PREPARED_SORTED_CACHE.with_borrow_mut(HeapLruCache::clear);
    let records = ROUTER_PREPARED_PLANS.with_borrow(|plans| {
        plans
            .iter()
            .take(POST_UPGRADE_PREPARED_CACHE_LIMIT)
            .map(|entry| (entry.key().clone(), entry.value().as_v1().clone()))
            .collect::<Vec<_>>()
    });

    for (key, record) in records {
        let caller = graph_catalog::graph_entry(record.graph_id)
            .map_or_else(Principal::anonymous, |entry| entry.owner);
        match build_prepared_cache(&record.query, caller, Some(record.graph_id)) {
            Ok((cache, graph_id)) if graph_id == record.graph_id => {
                insert_prepared_cache(key, PreparedCacheEntry::Ready(Box::new(cache)));
            }
            Ok((_, graph_id)) => {
                insert_prepared_cache(
                    key,
                    PreparedCacheEntry::Failed(format!(
                        "prepared query resolved to graph {graph_id:?} during upgrade"
                    )),
                );
            }
            Err(error) => {
                insert_prepared_cache(key, PreparedCacheEntry::Failed(error.to_string()));
            }
        }
    }
}

/// Return the metadata snapshot for one logical graph (operator / codegen surface).
pub fn list_prepared(graph_name: Option<String>) -> Result<PreparedManifest, RouterError> {
    let caller = msg_caller();
    let store = RouterStore::new();
    let graph_id =
        graph_context::resolve_graph_id_or_default(&store, caller, graph_name.as_deref())?;
    let canonical_name = graph_catalog::graph_name(graph_id);
    let mut operations = ROUTER_PREPARED_PLANS.with_borrow(|plans| {
        plans
            .iter()
            .filter(|entry| entry.value().as_v1().graph_id == graph_id)
            .filter_map(|entry| entry.value().as_v1().metadata.clone())
            .collect::<Vec<_>>()
    });
    operations.sort_by(|left, right| left.name.cmp(&right.name));
    if operations.is_empty() {
        return Err(RouterError::NotFound(format!(
            "prepared metadata for graph {canonical_name:?}"
        )));
    }
    Ok(PreparedManifest {
        manifest_version: MANIFEST_VERSION,
        graph: GraphIdentity {
            id: canonical_name.unwrap_or_default(),
            name: None,
        },
        operations,
    })
}

pub fn drop_prepared(name: &str) -> Result<(), RouterError> {
    authorize_prepared_registrar(&msg_caller())?;
    let record = get_prepared_plan(&PreparedPlanKey::new(name))
        .ok_or_else(|| RouterError::NotFound(format!("prepared query {name:?}")))?;
    authorize_prepared_graph_change(&msg_caller(), record.as_v1().graph_id, None)?;
    drop_prepared_core(name)
}

/// Read-back for [`drop_prepared`], exposed separately so unit tests can drive
/// it directly without an IC message context.
fn drop_prepared_core(name: &str) -> Result<(), RouterError> {
    let key = PreparedPlanKey::new(name);
    if get_prepared_plan(&key).is_none() {
        return Err(RouterError::NotFound(format!("prepared query {name:?}")));
    }
    remove_prepared_plan(&key);
    // Stored EXECUTE rows for this name die with the record (ADR 0074):
    // re-registering the name must not inherit publications issued against a
    // superseded requirement set.
    revoke_stale_publication_rows(name);
    invalidate_prepared_caches(&key);
    Ok(())
}

/// Return the stored source and metadata of one registered prepared operation.
///
/// Lookup is by the Router-global operation name (ADR 0063); the bound graph is an
/// implementation detail of the record and is never exposed to the caller.
///
/// The record is returned only to a caller who passes the same graph visibility gate as
/// [`list_prepared`] on the record's bound graph. Any other caller gets the same `NotFound` as
/// an unregistered name, so the name space does not disclose which operations exist.
pub fn get_prepared(name: &str) -> Result<PreparedOperationRecord, RouterError> {
    get_prepared_core(name, msg_caller())
}

/// Read-back for [`get_prepared`], exposed separately so unit tests can drive it directly.
pub(crate) fn get_prepared_core(
    name: &str,
    caller: Principal,
) -> Result<PreparedOperationRecord, RouterError> {
    let not_found = || RouterError::NotFound(format!("prepared query {name:?}"));
    let record = get_prepared_plan(&PreparedPlanKey::new(name)).ok_or_else(not_found)?;
    let v1 = record.as_v1();
    RouterStore::new().authorize_graph_id(v1.graph_id, caller, not_found())?;
    Ok(PreparedOperationRecord {
        query: v1.query.clone(),
        metadata: v1.metadata.clone(),
    })
}

/// Read-only prepared execution with an explicit ADR 0029 consistency contract.
/// `ReadMode::Eventual` is the default contract; `ReadMode::AtLeast(token)` enforces the
/// read-your-writes barrier.
pub async fn prepared_query(
    name: String,
    params: Vec<u8>,
    sort: Option<Vec<PreparedSortSpec>>,
    read_mode: ReadMode,
) -> Result<GqlQueryResult, RouterError> {
    prepared_run(PreparedRun {
        name: &name,
        params: &params,
        mode: GqlExecutionMode::Query,
        entrypoint: "prepared_query",
        client_mutation_key: None,
        sort: sort.as_deref(),
        read_mode,
    })
    .await
}

pub async fn prepared_mutate(
    name: String,
    params: Vec<u8>,
    request: gleaph_graph_kernel::federation::MutationRequest,
) -> Result<GqlQueryResult, RouterError> {
    let result = prepared_run(PreparedRun {
        name: &name,
        params: &params,
        mode: GqlExecutionMode::Update,
        entrypoint: "prepared_mutate",
        client_mutation_key: Some(crate::gql::MutationKeyInput::Request(request)),
        sort: None,
        read_mode: ReadMode::Eventual,
    })
    .await;
    // ADR 0029: arm the recovery driver so a saga left non-terminal (canonical
    // committed, projection incomplete) converges without a client retry.
    crate::recovery::arm_if_needed();
    result
}

/// What a prepared-plan execution runs: which plan, with which arguments, and under which contract.
///
/// The eight values were positional arguments of both `prepared_run` and `prepared_run_unchecked`, in the same order - which is why
/// both carried the same `#[allow]`. Two `Option`s of different types are exactly the pair a transposition
/// leaves compiling.
struct PreparedRun<'a> {
    name: &'a str,
    params: &'a [u8],
    mode: GqlExecutionMode,
    entrypoint: &'a str,
    client_mutation_key: Option<crate::gql::MutationKeyInput>,
    sort: Option<&'a [PreparedSortSpec]>,
    read_mode: ReadMode,
}

async fn prepared_run(run: PreparedRun<'_>) -> Result<GqlQueryResult, RouterError> {
    let reply = run.mode.reply_execution();
    let result = prepared_run_unchecked(run).await?;
    crate::gql::ensure_reply_fits(&result, reply)?;
    Ok(result)
}

async fn prepared_run_unchecked(run: PreparedRun<'_>) -> Result<GqlQueryResult, RouterError> {
    let PreparedRun {
        name,
        params,
        mode,
        entrypoint,
        client_mutation_key,
        sort,
        read_mode,
    } = run;
    let caller = msg_caller();
    let store = RouterStore::new();
    let key = PreparedPlanKey::new(name);
    let record = get_prepared_plan(&key)
        .ok_or_else(|| RouterError::NotFound(format!("prepared query {name:?}")))?;
    let v1 = record.as_v1();
    // ADR 0074: prepared execution is default-deny; the caller needs an explicit
    // `EXECUTE PreparedQuery` grant (own or a bounded PUBLIC publication), or implicit-root
    // ownership of the query's bound graph.
    authorize_prepared_execute(&caller, name, v1.graph_id)?;
    let graph_id = v1.graph_id;
    let cache = prepare_cache_for_execution(&key, graph_id, v1, caller)?;
    let cache = match sort {
        Some(sort) if !sort.is_empty() => prepared_sorted_cache_for_execution(
            &cache,
            &key,
            v1.metadata.as_ref(),
            sort,
            caller,
            graph_id,
        )?,
        _ => cache,
    };
    // ADR 0074: the registration-time static requirement set stored on the record
    // is the primary checked artifact; the live walk of the dispatched plan stays as the
    // fail-closed fallback (catalog drift since registration; derived sorted plans whose
    // shape the stored set does not describe).
    crate::authz::enforce_prepared_data_plane_authorization(
        &store,
        &caller,
        graph_id,
        &v1.required_privileges,
        &cache.plan,
    )?;
    check_prepared_execution_path(entrypoint, mode, cache.requires_write_path)?;
    crate::gql::enforce_read_consistency(&store, graph_id, &read_mode).await?;
    let pmap =
        decode_gql_params_blob(params).map_err(|e| RouterError::InvalidArgument(e.to_string()))?;
    // ADR 0075: conditional policies re-resolve per invoking caller. The base plan
    // stays policy-free; the lowered shape is derived (and cached under the exact
    // resolved-constant fingerprint) only when a conditional grant binds this caller.
    let lowered = lower_prepared_for_execution(
        &store,
        &caller,
        graph_id,
        name,
        sort,
        &cache.plan,
        cache.requires_write_path,
    )?;
    let (plans, plan_blob) = match lowered {
        Some(hit) => (vec![hit.plan], hit.plan_blob),
        None => (vec![cache.plan.clone()], cache.plan_blob.clone()),
    };
    let stats = graph_stats_for(graph_id);
    // `@text-fusion` registration metadata: cross-index TEXT score fusion for the prepared
    // query's leading scan (sum of per-index identity scores; None = single index).
    let fusion = v1
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.text_fusion.clone());
    // ADR 0034: prepared queries that contain a supported `SEARCH` shape are lowered through the
    // same Router vector-index path as ad-hoc `gql_query`. The plan is single-graph by the
    // prepared upsert contract.
    //
    // Limitation: the SEARCH lowering currently executes at `ReadMode::Eventual`. Passing the
    // caller-supplied `read_mode` through to `try_execute_gql_search` would require extending the
    // vector-search branch to honor projection-lag barriers the same way non-search read dispatch
    // does. That is out of scope for this slice; social-demo semantic scenarios are read-only and
    // use the default eventual-read consistency.
    if mode == GqlExecutionMode::Query
        && let Some(plan) = plans.first()
        && leaph_gql_planner::plan_contains_search(plan)
        && let Some(result) = crate::gql_search::try_execute_gql_search_with_query_vector(
            crate::gql_search::SearchEntry {
                plan,
                graph_id,
                params_blob: params,
                mode,
                stats: &stats,
                store: &store,
                caller: msg_caller(),
            },
            |target, req| async move {
                vector_sync::vector_search(target, req)
                    .await
                    .map_err(RouterError::Internal)
            },
            crate::query_embedding::query_vector,
            crate::gql_text_scan::rank_text,
            crate::query_embedding::late_rerank,
            crate::gql_search::SearchOutput::Rows,
        )
        .await?
    {
        return Ok(result.with_decimal_scales(cache.decimal_scales));
    }

    // Plan 0297: prepared queries that contain a covered TEXT `SEARCH` shape are resolved through
    // the same Router text-scan path as ad-hoc `gql_query`. Without this hook the stored plan's
    // `TextScan` would dispatch to the graph shard, whose executor deliberately does not own text
    // scans ("unsupported plan query operator: TextScan"). Like the vector search hook above, the
    // lowering currently runs at `ReadMode::Eventual`; honoring the caller-supplied read mode is a
    // separate consistency slice.
    if mode == GqlExecutionMode::Query
        && let Some(plan) = plans.first()
        && let Some(result) = crate::gql_text_scan::try_execute_gql_text_scan(
            crate::gql_search::SearchEntry {
                plan,
                graph_id,
                params_blob: params,
                mode,
                stats: &stats,
                store: &store,
                caller: msg_caller(),
            },
            fusion.as_deref(),
        )
        .await?
    {
        return Ok(result.with_decimal_scales(cache.decimal_scales));
    }

    // ADR 0029: federated multi-DML bundles are rejected at upsert (the AST is
    // available there), so a prepared plan that reaches dispatch is never a federated multi-DML
    // bundle. The contract 1/2 multi-DML admission (anchored single-shard and roll-forward fan-out)
    // applies to ad-hoc execution only; prepared multi-DML on a federated graph stays rejected at
    // upsert, where the runtime shard count is not yet known.
    let result = dispatch_plan_blob(DispatchRequest {
        graph_id,
        plan_blob: &plan_blob,
        plans: &plans,
        pmap: &pmap,
        params,
        mode,
        client_mutation_key,
        stats: &stats,
        preflight: None,
        page: None,
    })
    .await?;
    Ok(result.with_decimal_scales(cache.decimal_scales))
}

/// Lowers conditional policies for one prepared execution ([ADR 0075]).
///
/// The base plan and blob stay policy-free (registration artifacts). When conditional
/// grants bind this caller (`caller ∪ PUBLIC`), the lowered shape is looked up in the
/// heap cache keyed by the exact resolved-constant fingerprint — plans are never reused
/// across callers with different resolutions — or derived by lowering the base plan and
/// re-encoding the blob. `None` means no conditional grant applies and the base shape
/// dispatches unchanged.
fn lower_prepared_for_execution(
    store: &RouterStore,
    caller: &Principal,
    graph_id: GraphId,
    name: &str,
    sort: Option<&[PreparedSortSpec]>,
    base_plan: &PhysicalPlan,
    requires_write_path: bool,
) -> Result<Option<crate::policy_pushdown::CachedLoweredPlan>, RouterError> {
    let lowered = crate::policy_pushdown::effective_policies(store, caller, graph_id)?;
    if lowered.is_empty() {
        return Ok(None);
    }
    // Cache identity: policy fingerprint plus the operation identity and the selected
    // sort terms (order preserved, direction normalized), so two derived shapes of one
    // query never alias.
    let mut fingerprint = lowered.fingerprint.clone();
    fingerprint.extend_from_slice(name.as_bytes());
    fingerprint.push(0xFF);
    if let Some(sort) = sort {
        for spec in sort {
            fingerprint.extend_from_slice(spec.key.as_bytes());
            fingerprint.push(u8::from(matches!(
                spec.direction.to_ascii_lowercase().as_str(),
                "desc" | "descending"
            )));
        }
        fingerprint.push(0xFE);
    }
    if let Some(cached) = crate::policy_pushdown::cached_lowered_plan(&fingerprint) {
        return Ok(Some(cached));
    }
    let ctx = crate::policy_pushdown::LoweringContext::new(store, graph_id);
    let mut plan = base_plan.clone();
    crate::policy_pushdown::lower_into_plan(
        &ctx,
        &mut plan,
        &lowered,
        crate::policy_pushdown::PolicyInput::Scan,
    );
    let plans = vec![plan.clone()];
    let plan_blob = encode_block_plans(&plans, requires_write_path)
        .map_err(|e| RouterError::InvalidArgument(e.to_string()))?;
    crate::policy_pushdown::insert_lowered_plan(&fingerprint, plan, plan_blob.clone());
    Ok(Some(crate::policy_pushdown::CachedLoweredPlan {
        plan: plans.into_iter().next().expect("one plan"),
        plan_blob,
    }))
}

/// Validate caller-supplied sort specifications against operation metadata and
/// normalize them. This is the single source of truth for both the AST
/// injection order and the sorted-plan cache-key identity: direction text is
/// case-insensitively canonicalized, keys must be declared in `allowed_sorts`
/// exactly once, and the caller's term order is preserved.
fn normalize_prepared_sort(
    metadata: &PreparedOperation,
    sort: &[PreparedSortSpec],
) -> Result<(PreparedSortSignature, Vec<leaph_gql::ast::SortItem>), RouterError> {
    let allowed: BTreeSet<&str> = metadata
        .allowed_sorts
        .iter()
        .map(|key| key.key.as_str())
        .collect();
    let mut seen = BTreeSet::new();
    let mut terms = Vec::with_capacity(sort.len());
    let mut items = Vec::with_capacity(sort.len());
    for spec in sort {
        if !allowed.contains(spec.key.as_str()) {
            return Err(RouterError::InvalidArgument(format!(
                "sort key {:?} is not allowed for prepared query {:?}",
                spec.key, metadata.name
            )));
        }
        if !seen.insert(spec.key.as_str()) {
            return Err(RouterError::InvalidArgument(format!(
                "duplicate prepared sort key {:?}",
                spec.key
            )));
        }
        let descending = match spec.direction.to_ascii_lowercase().as_str() {
            "asc" | "ascending" => false,
            "desc" | "descending" => true,
            _ => {
                return Err(RouterError::InvalidArgument(format!(
                    "invalid prepared sort direction {:?}",
                    spec.direction
                )));
            }
        };
        terms.push(PreparedSortTerm {
            key: spec.key.clone(),
            descending,
        });
        items.push(leaph_gql::ast::SortItem {
            span: leaph_gql::token::Span::DUMMY,
            expr: leaph_gql::ast::Expr::var(&spec.key),
            direction: Some(if descending {
                leaph_gql::ast::SortDirection::Desc
            } else {
                leaph_gql::ast::SortDirection::Asc
            }),
            null_order: None,
        });
    }
    Ok((PreparedSortSignature(terms), items))
}

fn cached_prepared_sorted_cache(
    plan_key: &PreparedPlanKey,
    signature: &PreparedSortSignature,
) -> Option<PreparedQueryCache> {
    PREPARED_SORTED_CACHE
        .with_borrow_mut(|cache| cache.get(&(plan_key.clone(), signature.clone())).cloned())
}

fn insert_prepared_sorted_cache(
    plan_key: PreparedPlanKey,
    signature: PreparedSortSignature,
    cache: PreparedQueryCache,
) {
    PREPARED_SORTED_CACHE.with_borrow_mut(|sorted| {
        // A variant heavier than the whole cache is simply rebuilt on its next use.
        let _ = sorted.insert((plan_key, signature), cache);
    });
}

/// Drop every heap plan derived from any operation's record, so each rebuilds from its source
/// against the catalog as it now is. Called when a graph type changes.
pub(crate) fn invalidate_all_prepared_caches() {
    PREPARED_QUERY_CACHE.with_borrow_mut(BTreeMap::clear);
    PREPARED_SORTED_CACHE.with_borrow_mut(HeapLruCache::clear);
}

/// Drop every heap plan derived from one operation's record: its base cache entry and all of
/// its sorted variants. Called when an upsert replaces the record (before the new base entry is
/// cached) or `drop_prepared` removes it, so no derived plan outlives the record it came from.
fn invalidate_prepared_caches(plan_key: &PreparedPlanKey) {
    PREPARED_QUERY_CACHE.with_borrow_mut(|cache| cache.remove(plan_key));
    PREPARED_SORTED_CACHE.with_borrow_mut(|sorted| sorted.retain(|(key, _)| key != plan_key));
}

/// Return the heap-cached derived plan for one normalized sort specification,
/// rebuilding and caching it on miss (GAP-2026-07-31-001).
pub(crate) fn prepared_sorted_cache_for_execution(
    base: &PreparedQueryCache,
    plan_key: &PreparedPlanKey,
    metadata: Option<&PreparedOperation>,
    sort: &[PreparedSortSpec],
    caller: Principal,
    graph_id: GraphId,
) -> Result<PreparedQueryCache, RouterError> {
    let metadata = metadata.ok_or_else(|| {
        RouterError::InvalidArgument("prepared sort requires operation metadata".into())
    })?;
    if metadata.kind != OperationKind::Query {
        return Err(RouterError::InvalidArgument(
            "prepared sort is only supported for query operations".into(),
        ));
    }
    let (signature, _) = normalize_prepared_sort(metadata, sort)?;
    if let Some(cached) = cached_prepared_sorted_cache(plan_key, &signature) {
        return Ok(cached);
    }
    let derived = prepare_sorted_cache(base, Some(metadata), sort, caller, graph_id)?;
    insert_prepared_sorted_cache(plan_key.clone(), signature, derived.clone());
    Ok(derived)
}

pub(crate) fn prepare_sorted_cache(
    base: &PreparedQueryCache,
    metadata: Option<&PreparedOperation>,
    sort: &[PreparedSortSpec],
    caller: Principal,
    graph_id: GraphId,
) -> Result<PreparedQueryCache, RouterError> {
    let metadata = metadata.ok_or_else(|| {
        RouterError::InvalidArgument("prepared sort requires operation metadata".into())
    })?;
    if metadata.kind != OperationKind::Query {
        return Err(RouterError::InvalidArgument(
            "prepared sort is only supported for query operations".into(),
        ));
    }
    let (_signature, items) = normalize_prepared_sort(metadata, sort)?;

    let mut program = base._program.clone();
    let tx = program
        .transaction_activity
        .as_mut()
        .ok_or_else(|| RouterError::InvalidArgument("prepared query has no transaction".into()))?;
    let body = tx.body.as_mut().ok_or_else(|| {
        RouterError::InvalidArgument("prepared query has no statement body".into())
    })?;
    let leaph_gql::ast::Statement::Query(query) = &mut body.first else {
        return Err(RouterError::InvalidArgument(
            "prepared sort requires a query statement".into(),
        ));
    };
    let result = query.left.result.as_mut().ok_or_else(|| {
        RouterError::InvalidArgument("prepared sort requires a result statement".into())
    })?;
    let order_by = leaph_gql::ast::OrderByClause {
        span: leaph_gql::token::Span::DUMMY,
        items,
    };
    match result {
        leaph_gql::ast::ResultStatement::Return(return_statement) => {
            let leaph_gql::ast::ReturnBody::Items {
                order_by: existing, ..
            } = &mut return_statement.body
            else {
                return Err(RouterError::InvalidArgument(
                    "prepared sort requires named result columns".into(),
                ));
            };
            *existing = Some(order_by);
        }
        leaph_gql::ast::ResultStatement::Select(select_statement) => {
            let existing = match &mut select_statement.body {
                leaph_gql::ast::SelectBody::Items { order_by, .. }
                | leaph_gql::ast::SelectBody::Star { order_by, .. } => order_by,
            };
            *existing = Some(order_by);
        }
        leaph_gql::ast::ResultStatement::Finish => {
            return Err(RouterError::InvalidArgument(
                "prepared sort requires a result statement".into(),
            ));
        }
    }

    let PlannedPrepared {
        plan,
        graph_id: planned_graph_id,
        requires_write_path,
        decimal_scales,
    } = plan_prepared_program(&program, caller, Some(graph_id))?;
    if planned_graph_id != graph_id {
        return Err(RouterError::InvalidArgument(
            "prepared sort changed the resolved graph".into(),
        ));
    }
    let plan_blob = encode_block_plans(std::slice::from_ref(&plan), requires_write_path)
        .map_err(|e| RouterError::InvalidArgument(e.to_string()))?;
    Ok(PreparedQueryCache {
        _program: program,
        _comments: base._comments.clone(),
        plan,
        plan_blob,
        decimal_scales,
        requires_write_path,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_PREPARED_BATCH, PreparedPlanRecord, PreparedPlanRecordV1, cached_prepared_cache,
        drop_prepared_core, get_prepared_core, get_prepared_plan, insert_prepared_plan,
        prepare_batch_core, rebuild_prepared_caches_after_upgrade, remove_prepared_plan,
    };
    use crate::authz::RequirementSet;
    use crate::facade::stable::prepared_catalog::PreparedPlanKey;
    use crate::state::RouterError;
    use gleaph_graph_kernel::entry::GraphId;
    use gleaph_prepared_api::{
        OperationKind, PreparedOperation, PreparedRegistration, ResultSchema, SemanticType,
    };

    #[test]
    fn prepared_key_is_router_global_by_name() {
        assert_eq!(PreparedPlanKey::new("q1").name, "q1");
        assert_ne!(PreparedPlanKey::new("q1"), PreparedPlanKey::new("q2"));
    }

    use candid::Principal;
    use gleaph_gql_ic::graph_registry::{GraphRegistryEntry, GraphStatus, ProvisioningState};
    use leaph_gql_planner::plan::{PlanOp, ShortestPathCost};

    #[test]
    fn prepared_block_plan_accepts_cost_by_inline_property() {
        let store = crate::facade::store::RouterStore::new();
        let owner = Principal::from_slice(&[1; 29]);
        crate::facade::auth::grant_admins(&[owner]);
        store
            .admin_register_graph(
                owner,
                GraphRegistryEntry {
                    graph_id: GraphId::from_raw(0),
                    canister_id: Principal::management_canister(),
                    owner,
                    admins: Default::default(),
                    status: GraphStatus::Active,
                    version: 1,
                    updated_at_ns: 0,
                    provisioning_state: ProvisioningState::None,
                    is_home: true,
                },
                "g1",
            )
            .expect("register");
        let query = "MATCH ANY SHORTEST (a:CitySrc)-[e:ROAD]->{1,5}(c:CityDst) COST BY e.distance RETURN a, c";
        let plan = crate::prepared::plan_prepared_query(query, owner)
            .expect("prepared planning seam should accept COST BY")
            .0;
        let cost = plan
            .ops()
            .iter()
            .find_map(|op| match op {
                PlanOp::ShortestPath { cost, .. } => Some(cost.clone()),
                _ => None,
            })
            .expect("ShortestPath cost");
        assert!(
            matches!(&cost, ShortestPathCost::EdgeCostExpr { edge_var, .. } if edge_var.as_ref() == "e"),
            "expected COST BY in prepared planning to lower to EdgeCostExpr, got {cost:?}"
        );
    }

    #[test]
    fn graph_tenant_registers_names_bound_to_its_own_graph() {
        use crate::facade::store::RouterStore;
        use crate::types::{GraphRegistryEntry, GraphStatus, ProvisioningState};

        let store = RouterStore::new();
        store.init_from_args(&crate::init::RouterInitArgs {
            issuing_principal: Principal::anonymous(),
            initial_admins: vec![],
            provision_canister: None,
        });
        let owner = Principal::from_slice(&[41; 29]);
        let outsider = Principal::from_slice(&[42; 29]);
        let registrar = Principal::from_slice(&[43; 29]);
        crate::facade::auth::grant_admins(&[registrar]);
        let graph_id = GraphId::from_raw(41);
        store
            .admin_register_graph(
                registrar,
                GraphRegistryEntry {
                    graph_id,
                    canister_id: Principal::management_canister(),
                    owner,
                    admins: Default::default(),
                    status: GraphStatus::Active,
                    version: 1,
                    updated_at_ns: 0,
                    provisioning_state: ProvisioningState::None,
                    is_home: true,
                },
                "prepared-tenant-home",
            )
            .expect("register graph");
        let registration = PreparedRegistration {
            name: "tenant-home-query".to_owned(),
            query: "MATCH (n) RETURN n".to_owned(),
            metadata: None,
        };
        // A denial is not an operation-content failure: it reaches the caller as the bare
        // authorization error, never wrapped in the `prepared op '<name>'` content shape.
        let denied = prepare_batch_core(std::slice::from_ref(&registration), outsider)
            .expect_err("a non-tenant cannot register");
        assert!(matches!(denied, RouterError::Forbidden), "{denied:?}");
        prepare_batch_core(std::slice::from_ref(&registration), owner)
            .expect("owner of the home graph registers");
        drop_prepared_core("tenant-home-query").expect("drop");

        // A name already bound to another graph cannot be taken over by a tenant.
        let other_graph = GraphId::from_raw(42);
        store
            .admin_register_graph(
                registrar,
                GraphRegistryEntry {
                    graph_id: other_graph,
                    canister_id: Principal::management_canister(),
                    owner: outsider,
                    admins: Default::default(),
                    status: GraphStatus::Active,
                    version: 1,
                    updated_at_ns: 0,
                    provisioning_state: ProvisioningState::None,
                    is_home: false,
                },
                "prepared-outside-home",
            )
            .expect("register other graph");
        insert_prepared_plan(
            PreparedPlanKey::new("collision-query"),
            PreparedPlanRecord::V1(PreparedPlanRecordV1 {
                graph_id: other_graph,
                query: "MATCH (n) RETURN n".into(),
                metadata: None,
                required_privileges: RequirementSet::default(),
            }),
        );
        let collision = PreparedRegistration {
            name: "collision-query".to_owned(),
            query: "MATCH (n) RETURN n".to_owned(),
            metadata: None,
        };
        let collision_error = prepare_batch_core(std::slice::from_ref(&collision), owner)
            .expect_err("cross-graph name must conflict");
        assert!(matches!(collision_error, RouterError::Conflict(_)));
        drop_prepared_core("collision-query").expect("cleanup");
    }
    #[test]
    fn batch_failures_keep_denials_bare_and_name_content_errors() {
        assert!(matches!(
            super::batch_op_error("op", RouterError::Forbidden),
            RouterError::Forbidden
        ));
        match super::batch_op_error("op", RouterError::Conflict("bound elsewhere".into())) {
            RouterError::Conflict(message) => {
                assert_eq!(message, "prepared op 'op': bound elsewhere");
            }
            other => panic!("conflict must keep its variant: {other:?}"),
        }
        match super::batch_op_error("op", RouterError::NotFound("graph".into())) {
            RouterError::InvalidArgument(message) => {
                assert!(message.starts_with("prepared op 'op': "), "{message}");
            }
            other => panic!("content failures name the operation: {other:?}"),
        }
    }

    #[test]
    fn upgrade_rebuilds_prepared_cache_from_source_with_doc_comments() {
        let store = crate::facade::store::RouterStore::new();
        let owner = Principal::from_slice(&[2; 29]);
        let graph_id = GraphId::from_raw(9);
        crate::facade::auth::grant_admins(&[owner]);
        store
            .admin_register_graph(
                owner,
                GraphRegistryEntry {
                    graph_id,
                    canister_id: Principal::management_canister(),
                    owner,
                    admins: Default::default(),
                    status: GraphStatus::Active,
                    version: 1,
                    updated_at_ns: 0,
                    provisioning_state: ProvisioningState::None,
                    is_home: false,
                },
                "prepared-runtime-cache",
            )
            .expect("register graph");

        let key = PreparedPlanKey::new("doc-query");
        insert_prepared_plan(
            key.clone(),
            PreparedPlanRecord::V1(PreparedPlanRecordV1 {
                graph_id,
                query: "/// generated docs\nMATCH (n:PreparedRuntimeCache) RETURN n".into(),
                metadata: None,
                required_privileges: RequirementSet::default(),
            }),
        );

        rebuild_prepared_caches_after_upgrade();

        let cache = cached_prepared_cache(&key).expect("cache rebuilt");
        assert_eq!(cache._program.doc_comments[0].text, "generated docs");
        assert_eq!(cache._comments[0].text, " generated docs");
        assert!(!cache.requires_write_path);
    }

    #[test]
    fn upgrade_rebuild_skips_invalid_source_without_blocking_valid_cache() {
        let store = crate::facade::store::RouterStore::new();
        let owner = Principal::from_slice(&[3; 29]);
        let graph_id = GraphId::from_raw(10);
        crate::facade::auth::grant_admins(&[owner]);
        store
            .admin_register_graph(
                owner,
                GraphRegistryEntry {
                    graph_id,
                    canister_id: Principal::management_canister(),
                    owner,
                    admins: Default::default(),
                    status: GraphStatus::Active,
                    version: 1,
                    updated_at_ns: 0,
                    provisioning_state: ProvisioningState::None,
                    is_home: false,
                },
                "prepared-runtime-invalid-source",
            )
            .expect("register graph");

        let valid_key = PreparedPlanKey::new("valid-query");
        let invalid_key = PreparedPlanKey::new("invalid-query");
        insert_prepared_plan(
            valid_key.clone(),
            PreparedPlanRecord::V1(PreparedPlanRecordV1 {
                graph_id,
                query: "MATCH (n:PreparedRuntimeValid) RETURN n".into(),
                metadata: None,
                required_privileges: RequirementSet::default(),
            }),
        );
        insert_prepared_plan(
            invalid_key.clone(),
            PreparedPlanRecord::V1(PreparedPlanRecordV1 {
                graph_id,
                query: "this is not a prepared query".into(),
                metadata: None,
                required_privileges: RequirementSet::default(),
            }),
        );

        rebuild_prepared_caches_after_upgrade();

        assert!(cached_prepared_cache(&valid_key).is_some());
        assert!(cached_prepared_cache(&invalid_key).is_none());

        remove_prepared_plan(&valid_key);
        remove_prepared_plan(&invalid_key);
    }

    fn home_graph(owner: Principal, graph_name: &str) -> GraphId {
        let store = crate::facade::store::RouterStore::new();
        crate::facade::auth::grant_admins(&[owner]);
        store
            .admin_register_graph(
                owner,
                GraphRegistryEntry {
                    graph_id: GraphId::from_raw(0),
                    canister_id: Principal::management_canister(),
                    owner,
                    admins: Default::default(),
                    status: GraphStatus::Active,
                    version: 1,
                    updated_at_ns: 0,
                    provisioning_state: ProvisioningState::None,
                    is_home: true,
                },
                graph_name,
            )
            .expect("register graph");
        // `admin_register_graph` interns the graph id from the name; resolve the canonical id.
        crate::facade::stable::graph_catalog::lookup_graph_id(graph_name)
            .expect("interned graph id")
    }

    fn registration(name: &str, query: &str) -> PreparedRegistration {
        PreparedRegistration {
            name: name.into(),
            query: query.into(),
            metadata: None,
        }
    }

    fn operation(name: &str) -> PreparedOperation {
        PreparedOperation {
            name: name.into(),
            description: None,
            kind: OperationKind::Query,
            parameters: vec![],
            result: ResultSchema { columns: vec![] },
            supports_consistency: false,
            supports_idempotency: false,
            allowed_sorts: vec![],
            text_fusion: None,
        }
    }

    #[test]
    fn batch_prepare_registers_all_operations() {
        let owner = Principal::from_slice(&[11; 29]);
        home_graph(owner, "batch-register");
        let operations = vec![
            registration("alpha", "MATCH (n) RETURN 'a' AS tag"),
            registration("beta", "MATCH (n) RETURN n"),
        ];
        prepare_batch_core(&operations, owner).expect("batch registers");
        let alpha = get_prepared_plan(&PreparedPlanKey::new("alpha")).expect("alpha stored");
        let alpha = alpha.as_v1();
        assert_eq!(alpha.query, "MATCH (n) RETURN 'a' AS tag");
        assert!(alpha.metadata.is_none());
        assert!(
            cached_prepared_cache(&PreparedPlanKey::new("alpha")).is_some(),
            "alpha heap cache must be inserted"
        );
        let beta = get_prepared_plan(&PreparedPlanKey::new("beta")).expect("beta stored");
        let beta = beta.as_v1();
        assert_eq!(beta.query, "MATCH (n) RETURN n");
        remove_prepared_plan(&PreparedPlanKey::new("alpha"));
        remove_prepared_plan(&PreparedPlanKey::new("beta"));
    }

    #[test]
    fn registration_stores_requirements_and_no_auto_seed() {
        use crate::rbac::authorize_prepared_execute;

        let owner = Principal::from_slice(&[21; 29]);
        home_graph(owner, "public-seed");
        prepare_batch_core(
            &[registration("seeded-q", "MATCH (n) RETURN 'a' AS tag")],
            owner,
        )
        .expect("batch registers");

        // Slice 3: registration no longer co-writes any EXECUTE row. An anonymous caller —
        // which can hold no stored row and is a tenant of no graph — is default-denied.
        assert!(
            matches!(
                authorize_prepared_execute(
                    &Principal::anonymous(),
                    "seeded-q",
                    GraphId::from_raw(0)
                ),
                Err(RouterError::Forbidden)
            ),
            "registration must not seed anonymous execution"
        );
        // Equivalence evidence (ADR 0074): the stored static requirement set must
        // equal a fresh dynamic walk of the same program against the same catalogs.
        let record = get_prepared_plan(&PreparedPlanKey::new("seeded-q")).expect("stored");
        let v1 = record.as_v1();
        let store = crate::facade::store::RouterStore::new();
        let (rebuilt, planned_graph) =
            super::build_prepared_cache(&v1.query, owner, Some(v1.graph_id))
                .expect("re-plan stored source");
        assert_eq!(planned_graph, v1.graph_id);
        let fresh = crate::authz::extract_live(&store, &rebuilt.plan, v1.graph_id);
        assert_eq!(
            v1.required_privileges, fresh,
            "stored static set must equal a fresh dynamic walk"
        );

        drop_prepared_core("seeded-q").expect("drop");
        assert!(get_prepared_plan(&PreparedPlanKey::new("seeded-q")).is_none());
    }

    #[test]
    fn batch_prepare_is_atomic_when_one_operation_fails() {
        let owner = Principal::from_slice(&[12; 29]);
        home_graph(owner, "batch-atomic");
        let operations = vec![
            registration("alpha", "MATCH (n) RETURN 'a' AS tag"),
            registration("broken", "this is not a prepared query"),
        ];
        let error = prepare_batch_core(&operations, owner).expect_err("batch must fail");
        assert!(error.to_string().contains("prepared op 'broken'"));
        assert!(
            get_prepared_plan(&PreparedPlanKey::new("alpha")).is_none(),
            "a failed batch must not commit the valid prefix"
        );
        assert!(
            cached_prepared_cache(&PreparedPlanKey::new("alpha")).is_none(),
            "a failed batch must not cache the valid prefix"
        );
    }

    #[test]
    fn batch_prepare_rejects_oversized_batch() {
        let owner = Principal::from_slice(&[13; 29]);
        home_graph(owner, "batch-limit");
        let operations: Vec<_> = (0..=MAX_PREPARED_BATCH)
            .map(|i| registration(&format!("op-{i}"), "MATCH (n) RETURN 'x' AS tag"))
            .collect();
        let error = prepare_batch_core(&operations, owner).expect_err("batch must exceed limit");
        assert!(error.to_string().contains("exceeds the limit"));
    }

    #[test]
    fn batch_prepare_rejects_empty_names() {
        let owner = Principal::from_slice(&[14; 29]);
        home_graph(owner, "batch-empty-name");
        let operations = vec![registration("", "MATCH (n) RETURN 'x' AS tag")];
        let error = prepare_batch_core(&operations, owner).expect_err("empty must fail");
        assert!(error.to_string().contains("must not be empty"));
    }

    #[test]
    fn batch_prepare_rejects_duplicate_names() {
        let owner = Principal::from_slice(&[14; 29]);
        home_graph(owner, "batch-duplicate");
        let operations = vec![
            registration("dup", "MATCH (n) RETURN 'x' AS tag"),
            registration("dup", "MATCH (n) RETURN n"),
        ];
        let error = prepare_batch_core(&operations, owner).expect_err("duplicate must fail");
        assert!(
            error
                .to_string()
                .contains("duplicate prepared operation name")
        );
    }

    #[test]
    fn batch_prepare_reports_the_first_failure_in_batch_order() {
        let owner = Principal::from_slice(&[19; 29]);
        home_graph(owner, "batch-first-failure");
        let operations = vec![
            registration("first-ok", "MATCH (n) RETURN 'a' AS tag"),
            registration("second-bad", "this is not a prepared query"),
            registration("third-bad", "also not a prepared query"),
        ];
        let error = prepare_batch_core(&operations, owner).expect_err("batch must fail");
        assert!(error.to_string().contains("prepared op 'second-bad'"));
        assert!(
            !error.to_string().contains("third-bad"),
            "iteration must stop at the first failure in batch order"
        );
        assert!(
            get_prepared_plan(&PreparedPlanKey::new("first-ok")).is_none(),
            "the valid prefix must not commit"
        );
    }

    #[test]
    fn batch_prepare_rejects_kind_mismatch() {
        let owner = Principal::from_slice(&[20; 29]);
        home_graph(owner, "batch-kind");
        // A read-only program registered with Update metadata must fail the planned-path check.
        let mut op = registration("read-only", "MATCH (n) RETURN 'x' AS tag");
        let mut metadata = operation("read-only");
        metadata.kind = OperationKind::Update;
        op.metadata = Some(metadata);
        let error = prepare_batch_core(&[op], owner).expect_err("kind mismatch must fail");
        assert!(error.to_string().contains("prepared op 'read-only'"));
        assert!(
            error
                .to_string()
                .contains("does not match the planned execution path")
        );
    }

    #[test]
    fn batch_prepare_with_no_operations_is_a_no_op() {
        let owner = Principal::from_slice(&[21; 29]);
        home_graph(owner, "batch-empty");
        prepare_batch_core(&[], owner).expect("empty batch is a no-op success");
    }

    #[test]
    fn batch_prepare_rejects_metadata_name_mismatch() {
        let owner = Principal::from_slice(&[15; 29]);
        home_graph(owner, "batch-meta-mismatch");
        let mut op = registration("real-name", "MATCH (n) RETURN 'x' AS tag");
        let mut metadata = operation("other-name");
        metadata.name = "other-name".into();
        op.metadata = Some(metadata);
        let error = prepare_batch_core(&[op], owner).expect_err("mismatch must fail");
        assert!(error.to_string().contains("prepared op 'real-name'"));
        assert!(error.to_string().contains("does not match"));
    }

    #[test]
    fn batch_prepare_completes_result_schema() {
        let owner = Principal::from_slice(&[16; 29]);
        home_graph(owner, "batch-result");
        let mut op = registration("scalar-op", "MATCH (n) RETURN 'ok' AS tag");
        op.metadata = Some(operation("scalar-op"));
        prepare_batch_core(&[op], owner).expect("batch registers");
        let stored = get_prepared_plan(&PreparedPlanKey::new("scalar-op")).expect("stored");
        let record = stored.as_v1();
        let columns = record
            .metadata
            .as_ref()
            .expect("completed metadata")
            .result
            .columns
            .clone();
        assert_eq!(columns.len(), 1);
        assert_eq!(columns[0].name, "tag");
        assert_eq!(columns[0].semantic_type, SemanticType::Text);
        remove_prepared_plan(&PreparedPlanKey::new("scalar-op"));
    }

    #[test]
    fn get_prepared_returns_stored_query_and_metadata() {
        let owner = Principal::from_slice(&[17; 29]);
        home_graph(owner, "get-prepared");
        let mut op = registration("fetch-me", "MATCH (n) RETURN 'ok' AS tag");
        op.metadata = Some(operation("fetch-me"));
        prepare_batch_core(&[op], owner).expect("register");
        let record = get_prepared_core("fetch-me", owner).expect("get_prepared");
        assert_eq!(record.query, "MATCH (n) RETURN 'ok' AS tag");
        let metadata = record.metadata.expect("metadata");
        assert_eq!(metadata.name, "fetch-me");
        assert_eq!(metadata.result.columns.len(), 1);
        remove_prepared_plan(&PreparedPlanKey::new("fetch-me"));
    }

    #[test]
    fn get_prepared_returns_not_found_for_missing_name() {
        let owner = Principal::from_slice(&[18; 29]);
        home_graph(owner, "get-prepared-missing");
        let error = get_prepared_core("nope", owner).expect_err("missing must fail");
        assert!(matches!(error, RouterError::NotFound(_)));
    }

    #[test]
    fn get_prepared_hides_record_from_caller_who_cannot_see_its_graph() {
        let owner = Principal::from_slice(&[19; 29]);
        let stranger = Principal::from_slice(&[20; 29]);
        home_graph(owner, "get-prepared-hidden");
        prepare_batch_core(
            &[registration("hidden-op", "MATCH (n) RETURN 'ok' AS tag")],
            owner,
        )
        .expect("register");

        let hidden = get_prepared_core("hidden-op", stranger).expect_err("stranger must not read");
        let missing = get_prepared_core("never-registered", stranger).expect_err("missing");
        assert_eq!(
            hidden,
            RouterError::NotFound("prepared query \"hidden-op\"".to_owned()),
            "a hidden record must answer exactly like an unregistered name"
        );
        assert!(matches!(missing, RouterError::NotFound(_)));
        assert!(get_prepared_core("hidden-op", Principal::anonymous()).is_err());
        assert!(get_prepared_core("hidden-op", owner).is_ok());
        remove_prepared_plan(&PreparedPlanKey::new("hidden-op"));
    }

    #[test]
    fn get_prepared_refuses_graph_with_incomplete_provisioning() {
        let owner = Principal::from_slice(&[21; 29]);
        home_graph(owner, "get-prepared-provisioning");
        prepare_batch_core(
            &[registration(
                "provisioning-op",
                "MATCH (n) RETURN 'ok' AS tag",
            )],
            owner,
        )
        .expect("register");
        crate::facade::store::RouterStore::new()
            .admin_set_graph_provisioning_state(
                owner,
                "get-prepared-provisioning",
                ProvisioningState::Pending {
                    request_id: "req-1".to_owned(),
                },
            )
            .expect("mark pending");

        let error = get_prepared_core("provisioning-op", owner).expect_err("pending graph");
        assert_eq!(error, RouterError::GraphUnavailable);
        remove_prepared_plan(&PreparedPlanKey::new("provisioning-op"));
    }
}

#[cfg(test)]
mod sorted_variant_cache_tests {
    use super::*;
    use crate::authz::RequirementSet;
    use candid::Principal;
    use gleaph_gql_ic::graph_registry::{GraphRegistryEntry, GraphStatus, ProvisioningState};
    use gleaph_prepared_api::{Column, ResultSchema, SemanticType, SortKey};

    /// Registers one graph and one query-kind prepared operation whose
    /// `allowed_sorts` are `allowed_keys`, returning the pieces the execution
    /// wrapper needs. The base plan is built through the production planning
    /// seam so cache hits exercise the same shapes as runtime.
    fn sorted_variant_fixture(
        unique: &str,
        graph_raw: u32,
        query: &str,
        allowed_keys: &[&str],
    ) -> (
        Principal,
        GraphId,
        PreparedPlanKey,
        PreparedOperation,
        PreparedQueryCache,
    ) {
        let store = RouterStore::new();
        let owner = Principal::from_slice(&[11u8, graph_raw as u8, 0, 0, 0, 0, 0, 0, 0]);
        let graph_id = GraphId::from_raw(graph_raw);
        crate::facade::auth::grant_admins(&[owner]);
        store
            .admin_register_graph(
                owner,
                GraphRegistryEntry {
                    graph_id,
                    canister_id: Principal::management_canister(),
                    owner,
                    admins: Default::default(),
                    status: GraphStatus::Active,
                    version: 1,
                    updated_at_ns: 0,
                    provisioning_state: ProvisioningState::None,
                    is_home: false,
                },
                &format!("sorted-variant-{unique}"),
            )
            .expect("register fixture graph");
        let metadata = PreparedOperation {
            name: unique.to_string(),
            description: None,
            kind: OperationKind::Query,
            parameters: vec![],
            result: ResultSchema {
                columns: vec![Column {
                    name: "n".into(),
                    semantic_type: SemanticType::Text,
                    nullable: false,
                }],
            },
            supports_consistency: false,
            supports_idempotency: false,
            allowed_sorts: allowed_keys
                .iter()
                .map(|key| SortKey {
                    key: (*key).to_string(),
                    label: None,
                })
                .collect(),
            text_fusion: None,
        };
        let key = PreparedPlanKey::new(unique);
        insert_prepared_plan(
            key.clone(),
            PreparedPlanRecord::V1(PreparedPlanRecordV1 {
                graph_id,
                query: query.to_string(),
                metadata: Some(metadata.clone()),
                required_privileges: RequirementSet::default(),
            }),
        );
        let (base, planned) =
            build_prepared_cache(query, owner, Some(graph_id)).expect("fixture base plan");
        assert_eq!(planned, graph_id);
        (owner, graph_id, key, metadata, base)
    }

    fn spec(key: &str, direction: &str) -> PreparedSortSpec {
        PreparedSortSpec {
            key: key.to_string(),
            direction: direction.to_string(),
        }
    }

    fn sorted_cache_len_for(key: &PreparedPlanKey) -> usize {
        PREPARED_SORTED_CACHE.with_borrow(|sorted| sorted.keys().filter(|(k, _)| k == key).count())
    }

    /// The discriminator for the hit path: after the first call seeds the map,
    /// the cached blob is mutated in place; a second call with an equivalent
    /// but differently-cased direction must return the mutated blob. A wrong
    /// implementation that re-plans instead of hitting the cache would return
    /// a freshly encoded blob and fail.
    #[test]
    fn sorted_variant_cache_hits_normalized_signature() {
        let (owner, graph_id, key, metadata, base) =
            sorted_variant_fixture("hit", 4101, "MATCH (n:HitLabel) RETURN n", &["n"]);
        let upper = vec![spec("n", "ASC")];
        let lower = vec![spec("n", "ascending")];
        let first = prepared_sorted_cache_for_execution(
            &base,
            &key,
            Some(&metadata),
            &upper,
            owner,
            graph_id,
        )
        .expect("first miss builds");
        assert_eq!(sorted_cache_len_for(&key), 1);

        let signature = PreparedSortSignature(vec![PreparedSortTerm {
            key: "n".into(),
            descending: false,
        }]);
        let mut mutated = PREPARED_SORTED_CACHE
            .with_borrow_mut(|sorted| sorted.get(&(key.clone(), signature.clone())).cloned())
            .expect("cached entry");
        mutated.plan_blob = b"MUTATED".to_vec();
        insert_prepared_sorted_cache(key.clone(), signature, mutated);

        let second = prepared_sorted_cache_for_execution(
            &base,
            &key,
            Some(&metadata),
            &lower,
            owner,
            graph_id,
        )
        .expect("second call hits");
        assert_eq!(second.plan_blob, b"MUTATED", "must reuse the heap entry");
        assert_ne!(first.plan_blob, second.plan_blob);
    }

    #[test]
    fn sorted_variant_term_order_and_direction_are_distinct_entries() {
        let (owner, graph_id, key, metadata, base) = sorted_variant_fixture(
            "distinct",
            4102,
            "MATCH (m:DistinctA), (n:DistinctB) RETURN m, n",
            &["m", "n"],
        );
        let asc_first = vec![spec("m", "asc"), spec("n", "desc")];
        let desc_first = vec![spec("n", "desc"), spec("m", "asc")];
        for specs in [&asc_first, &desc_first] {
            prepared_sorted_cache_for_execution(
                &base,
                &key,
                Some(&metadata),
                specs,
                owner,
                graph_id,
            )
            .expect("build variant");
        }
        assert_eq!(
            sorted_cache_len_for(&key),
            2,
            "`ORDER BY m, n` and `ORDER BY n, m` are different plans"
        );
    }

    /// Re-preparing an operation replaces its source/metadata generation, so
    /// previously derived plans must be purged rather than served stale.
    #[test]
    fn upsert_invalidates_prior_sorted_variants() {
        let (owner, graph_id, key, metadata, base) =
            sorted_variant_fixture("upsert", 4103, "MATCH (n:UpsertLabel) RETURN n", &["n"]);
        let specs = vec![spec("n", "desc")];
        prepared_sorted_cache_for_execution(&base, &key, Some(&metadata), &specs, owner, graph_id)
            .expect("seed variant");
        assert_eq!(sorted_cache_len_for(&key), 1);

        // The replacement generation carries no sort metadata at all; the
        // invalidation contract must not depend on the new generation still
        // supporting sorts.
        prepare_batch_core(
            &[PreparedRegistration {
                name: "upsert".into(),
                query: "MATCH (n:UpsertLabel) RETURN n".into(),
                metadata: None,
            }],
            owner,
        )
        .expect("re-upsert");

        assert_eq!(
            sorted_cache_len_for(&key),
            0,
            "derived plans must not survive their source generation"
        );
    }

    #[test]
    fn drop_prepared_purges_the_base_plan_and_sorted_variants() {
        let (owner, graph_id, key, metadata, base) =
            sorted_variant_fixture("drop", 4104, "MATCH (n:DropLabel) RETURN n", &["n"]);
        insert_prepared_cache(
            key.clone(),
            PreparedCacheEntry::Ready(Box::new(base.clone())),
        );
        let specs = vec![spec("n", "asc")];
        prepared_sorted_cache_for_execution(&base, &key, Some(&metadata), &specs, owner, graph_id)
            .expect("seed variant");
        assert!(cached_prepared_cache(&key).is_some());
        assert_eq!(sorted_cache_len_for(&key), 1);

        drop_prepared_core("drop").expect("drop");
        assert!(get_prepared_plan(&key).is_none());
        assert!(
            PREPARED_QUERY_CACHE.with_borrow(|cache| !cache.contains_key(&key)),
            "a dropped operation must not keep its base plan in the heap cache"
        );
        assert_eq!(sorted_cache_len_for(&key), 0);
    }

    #[test]
    fn post_upgrade_rebuild_clears_sorted_variants() {
        let (owner, graph_id, key, metadata, base) =
            sorted_variant_fixture("upgrade", 4105, "MATCH (n:UpgradeLabel) RETURN n", &["n"]);
        let specs = vec![spec("n", "descending")];
        prepared_sorted_cache_for_execution(&base, &key, Some(&metadata), &specs, owner, graph_id)
            .expect("seed variant");
        assert_eq!(sorted_cache_len_for(&key), 1);

        rebuild_prepared_caches_after_upgrade();

        assert_eq!(
            sorted_cache_len_for(&key),
            0,
            "upgrade warmup rebuilds only base plans; variants rebuild lazily"
        );
    }

    /// Fills the bounded map past its entry cap directly through the owning insert
    /// helper and asserts that the least recently used variant is evicted.
    #[test]
    fn sorted_cache_is_bounded_with_eviction() {
        let (_owner, _graph_id, key, _metadata, base) =
            sorted_variant_fixture("bounded", 4106, "MATCH (n:BoundedLabel) RETURN n", &["n"]);
        let signature_base = |i: u8| {
            PreparedSortSignature(vec![PreparedSortTerm {
                key: format!("k{i}"),
                descending: i % 2 == 1,
            }])
        };
        let limit = PREPARED_SORTED_CACHE_LIMITS.max_entries();
        for i in 0..limit {
            insert_prepared_sorted_cache(key.clone(), signature_base(i as u8), base.clone());
        }
        // Use the oldest variant so the second oldest becomes the eviction victim.
        assert!(cached_prepared_sorted_cache(&key, &signature_base(0)).is_some());
        insert_prepared_sorted_cache(key.clone(), signature_base(limit as u8), base.clone());
        PREPARED_SORTED_CACHE.with_borrow(|sorted| {
            assert_eq!(sorted.len(), limit);
            assert!(
                sorted.contains_key(&(key.clone(), signature_base(0))),
                "a recently used variant survives eviction"
            );
            assert!(
                !sorted.contains_key(&(key.clone(), signature_base(1))),
                "the least recently used variant is evicted first"
            );
        });
    }

    /// Error contracts are unchanged by the caching wrapper: non-query kinds
    /// and undeclared keys reject before any cache lookup or insert.
    #[test]
    fn sorted_wrapper_preserves_validation_errors() {
        let (_, _, err_key, mut update_meta, _) =
            sorted_variant_fixture("errorsa", 4107, "MATCH (n:ErrorsALabel) RETURN n", &["n"]);
        update_meta.kind = OperationKind::Update;
        let specs = vec![spec("n", "asc")];
        let error = prepared_sorted_cache_for_execution(
            &sorted_variant_fixture("errorsb", 4108, "MATCH (n:ErrorsBLabel) RETURN n", &["n"]).4,
            &err_key,
            Some(&update_meta),
            &specs,
            Principal::anonymous(),
            GraphId::from_raw(4107),
        )
        .expect_err("update kind must reject sort");
        assert!(
            matches!(error, RouterError::InvalidArgument(ref m) if m.contains("query operations")),
            "unexpected error {error:?}"
        );

        let (_, graph_id, key, metadata, base) =
            sorted_variant_fixture("errorsc", 4109, "MATCH (n:ErrorsCLabel) RETURN n", &["n"]);
        let disallowed = vec![spec("zzz", "asc")];
        let error = prepared_sorted_cache_for_execution(
            &base,
            &key,
            Some(&metadata),
            &disallowed,
            Principal::anonymous(),
            graph_id,
        )
        .expect_err("undeclared key must reject");
        assert!(
            matches!(error, RouterError::InvalidArgument(ref m) if m.contains("not allowed")),
            "unexpected error {error:?}"
        );
        assert_eq!(
            sorted_cache_len_for(&PreparedPlanKey::new("errorsa")),
            0,
            "failures never cache"
        );
        assert_eq!(sorted_cache_len_for(&key), 0, "failures never cache");
    }

    // ---- plan 0310 S2: leading-index-anchor servability guard ----

    /// Registers one graph with interned labels/properties and optional Active vertex
    /// indexes, each under an explicit index name so same-named properties can carry two
    /// namespaces (the migration-000002 hazard shape).
    fn servability_fixture(
        admin: Principal,
        graph_name: &str,
        labels: &[&str],
        edge_labels: &[&str],
        properties: &[&str],
        indexed: &[(&str, &str, &str)], // (index name, label, property)
    ) -> (RouterStore, GraphId) {
        use gleaph_gql_ic::graph_registry::{GraphRegistryEntry, GraphStatus, ProvisioningState};
        let store = RouterStore::new();
        store.init_from_args(&crate::init::RouterInitArgs {
            issuing_principal: Principal::anonymous(),
            initial_admins: vec![],
            provision_canister: None,
        });
        crate::facade::auth::grant_admins(&[admin]);
        store
            .admin_register_graph(
                admin,
                GraphRegistryEntry {
                    graph_id: GraphId::from_raw(0),
                    canister_id: Principal::management_canister(),
                    owner: admin,
                    admins: Default::default(),
                    status: GraphStatus::Active,
                    version: 1,
                    updated_at_ns: 0,
                    provisioning_state: ProvisioningState::None,
                    is_home: true,
                },
                graph_name,
            )
            .expect("register graph");
        let graph_id = graph_catalog::lookup_graph_id(graph_name).expect("graph id");
        for label in labels {
            store
                .admin_intern_vertex_label(admin, graph_name, label)
                .expect("intern vertex label");
        }
        for label in edge_labels {
            store
                .admin_intern_edge_label(admin, graph_name, label)
                .expect("intern edge label");
        }
        let owned: Vec<String> = properties.iter().map(ToString::to_string).collect();
        store
            .admin_intern_properties(admin, graph_name, &owned)
            .expect("intern properties");
        for (index_name, label, property) in indexed {
            let property_id = store
                .lookup_property_id(graph_id, property)
                .expect("interned property");
            let index_name_id =
                crate::facade::stable::index_name_catalog::intern_index_name(graph_id, index_name)
                    .expect("intern index name");
            let label_id = store
                .lookup_vertex_label_id(graph_id, label)
                .expect("label id");
            crate::facade::stable::indexed_catalog::create_named_index(
                graph_id,
                index_name_id,
                crate::planner_stats::IndexCatalogEntry {
                    kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                    vertex_label: Some(label.to_string()),
                    edge_label: None,
                    property: property.to_string(),
                    edge_direction: None,
                },
                property_id,
                label_id.raw(),
                None,
                false,
            )
            .expect("register active vertex index");
        }
        (store, graph_id)
    }

    #[test]
    fn text_fusion_registration_requires_a_leading_text_scan() {
        let fused_metadata = |properties: Vec<String>| PreparedOperation {
            name: "fused".into(),
            description: None,
            kind: OperationKind::Query,
            parameters: Vec::new(),
            result: ResultSchema {
                columns: Vec::new(),
            },
            supports_consistency: false,
            supports_idempotency: false,
            allowed_sorts: Vec::new(),
            text_fusion: Some(properties),
        };
        let store = RouterStore::new();
        let metadata = fused_metadata(vec!["body".into(), "title".into()]);
        let err = validate_text_fusion(
            &store,
            GraphId::from_raw(0),
            &PhysicalPlan::from_ops(vec![]),
            &Some(metadata),
        )
        .expect_err("empty plan must reject fusion");
        assert!(
            matches!(err, RouterError::InvalidArgument(ref msg) if msg.contains("leading TextScan")),
            "{err:?}"
        );

        let short = fused_metadata(vec!["body".into()]);
        let err = validate_text_fusion(
            &store,
            GraphId::from_raw(0),
            &PhysicalPlan::from_ops(vec![]),
            &Some(short),
        )
        .expect_err("single-property fusion must reject");
        assert!(
            matches!(err, RouterError::InvalidArgument(ref msg) if msg.contains("at least two")),
            "{err:?}"
        );
    }

    #[test]
    fn apply_accepts_leading_index_anchor_when_namespace_is_served() {
        let admin = Principal::from_slice(&[41; 29]);
        let (_store, graph_id) = servability_fixture(
            admin,
            "guard-served",
            &["Person"],
            &[],
            &["uid"],
            &[("idx_person_uid", "Person", "uid")],
        );
        let query = "MATCH (n:Person {uid: 'u1'}) RETURN n.uid AS uid";
        // The planner must actually lead with the anchor, else the acceptance is vacuous.
        let (cache, _) =
            build_prepared_cache(query, admin, Some(graph_id)).expect("plan served anchor");
        assert!(
            matches!(cache.plan.ops().first(), Some(PlanOp::IndexScan { .. })),
            "expected a leading IndexScan, got {:?}",
            cache.plan.ops().first()
        );
        prepare_batch_core(
            &[PreparedRegistration {
                name: "by-uid".into(),
                query: query.into(),
                metadata: None,
            }],
            admin,
        )
        .expect("served leading anchor must register");
    }

    #[test]
    fn apply_rejects_leading_index_anchor_when_namespace_is_not_uniquely_served() {
        // Mirrors the migration-000002 hazard: the same property actively indexed under
        // two labels leaves no unique posting namespace, so dispatch seeding cannot
        // resolve the anchor and execution fails at run time for every caller.
        let admin = Principal::from_slice(&[42; 29]);
        let (_store, graph_id) = servability_fixture(
            admin,
            "guard-ambiguous",
            &["Person", "Candidate"],
            &[],
            &["name"],
            &[
                ("idx_person_name", "Person", "name"),
                ("idx_candidate_name", "Candidate", "name"),
            ],
        );
        let query = "MATCH (n:Person {name: 'x'}) RETURN n.name AS name";
        let (cache, _) =
            build_prepared_cache(query, admin, Some(graph_id)).expect("plan ambiguous anchor");
        assert!(matches!(
            cache.plan.ops().first(),
            Some(PlanOp::IndexScan { .. })
        ));
        let error = prepare_batch_core(
            &[PreparedRegistration {
                name: "by-name".into(),
                query: query.into(),
                metadata: None,
            }],
            admin,
        )
        .expect_err("unservable leading anchor must fail registration");
        assert!(
            matches!(error, RouterError::InvalidArgument(ref message)
                if message.contains("'n'") && message.contains("'name'") && message.contains("not served to the executing topology")),
            "unexpected error {error:?}"
        );
        assert!(
            get_prepared_core("by-name", admin).is_err(),
            "rejected registration must leave no record"
        );
    }

    #[test]
    fn apply_ignores_non_leading_equality_without_served_namespace() {
        let admin = Principal::from_slice(&[43; 29]);
        let (_store, _graph_id) = servability_fixture(
            admin,
            "guard-nonleading",
            &["A", "B"],
            &["R"],
            &["name"],
            &[],
        );
        prepare_batch_core(
            &[PreparedRegistration {
                name: "trailing-pred".into(),
                query: "MATCH (a:A)-[r:R]->(b:B {name: 'x'}) RETURN b.name AS name".into(),
                metadata: None,
            }],
            admin,
        )
        .expect("non-leading equality must not demand a served namespace");
    }

    #[test]
    fn apply_keeps_demo_operations_accepted_under_demo_catalog() {
        // Demo catalog equivalent (migration 000002): only Document.title carries an
        // Active namespace; Concept.name is intentionally unindexed, so both demo reads
        // plan NodeScan-led and must keep registering.
        let admin = Principal::from_slice(&[44; 29]);
        let (_store, _graph_id) = servability_fixture(
            admin,
            "guard-demo",
            &["Concept", "Document"],
            &["RELATED_TO"],
            &["name", "title"],
            &[("idx_document_title", "Document", "title")],
        );
        prepare_batch_core(
            &[
                PreparedRegistration {
                    name: "shortest-path".into(),
                    query: "MATCH ANY SHORTEST \
                         (a:Concept {name: 'Graph databases'})<-[e:RELATED_TO]-{1,4}(b:Concept {name: 'Vector search'}) \
                         RETURN ELEMENT_ID(b) AS concept_id, b.name AS concept"
                        .into(),
                    metadata: None,
                },
                PreparedRegistration {
                    name: "variable-length-reach".into(),
                    query: "MATCH \
                         (a:Concept {name: 'Graph databases'})<-[e:RELATED_TO]-{1,3}(b:Concept) \
                         RETURN DISTINCT b.name AS concept, ELEMENT_ID(b) AS concept_id"
                        .into(),
                    metadata: None,
                },
            ],
            admin,
        )
        .expect("demo operations must register under the demo catalog");
    }
}
