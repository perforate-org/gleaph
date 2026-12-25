//! Parse, plan, and execute GQL against [`GraphStore`] (library / unit tests; RBAC on router).

mod merge_across;

use crate::facade::{CanonicalSegmentGuard, GraphStore};
use crate::gql_execution_context::GqlExecutionContext;
use crate::index::lookup::PropertyIndexLookup;
use crate::index::pending;
use crate::plan::{
    PlanBinding, PlanMutationBindings, PlanQueryResult, PlanQueryRow, SeededMutationRow,
    execute_mutation_tail_async, execute_plan_query, execute_plan_query_bindings,
    execute_plan_query_bindings_with_initial_rows, execute_plan_query_bindings_with_outcome,
    plan_contains_gleaph_finalize_call, read_prefix_len, seed_anchor::SeededPlan,
};
use gleaph_graph_kernel::entry::TaggedEdgeLabelId;
use gleaph_graph_kernel::entry::{ConstraintNameId, VertexLabelId};
use gleaph_graph_kernel::entry::{VertexId, VertexRef};
use gleaph_graph_kernel::federation::{
    ClaimId, EffectId, ElementIdEncodingKey, LocalVertexId, UniqueEffectOp, UniqueEffectReceipt,
};
use gleaph_graph_kernel::plan_exec::{
    GqlExecutionMode as KernelGqlExecutionMode, LabelStatsDelta, MutationId,
    SearchChainReceiptRecord, SeedBindingsWire, ShardEventSeq, UniqueClaimDispatch,
};
use gleaph_prepared_runtime::PreparedQueryRecord;
use leaph_gql::Value;
use leaph_gql::ast::{CmpOp, Statement, StatementBlock};
use leaph_gql::parser;
use leaph_gql::program_modification::classify_program;
use leaph_gql::type_check::NoSchema;
use leaph_gql_planner::plan::{PlanOp, ScanValue};
use leaph_gql_planner::{PlanBuildOptions, build_statement_plan_with_options};

#[cfg(feature = "canbench")]
use canbench_rs::bench_scope as canbench_scope;
use gleaph_gql_integration::path_extension::GLEAPH_PATH_EXTENSION_HANDLER;
use std::collections::BTreeMap;

#[cfg(target_family = "wasm")]
fn current_instruction_counter() -> u64 {
    ic_cdk::api::call_context_instruction_counter()
}

#[cfg(not(target_family = "wasm"))]
fn current_instruction_counter() -> u64 {
    0
}

#[cfg(all(feature = "batch-instr-log", target_family = "wasm"))]
fn log_wire_phase(entrypoint: &str, phase: &str, cost: u64) {
    let line = format!(
        "GLEAPH_WIRE_PHASE entrypoint={} phase={} cost={}",
        entrypoint, phase, cost
    );
    crate::instr_log::push(line);
}

#[cfg(all(feature = "batch-instr-log", not(target_family = "wasm")))]
#[inline]
#[allow(
    dead_code,
    reason = "one of a cfg-paired seam: this variant exists so callers compile unchanged in every feature/target combination"
)]
fn log_wire_phase(_entrypoint: &str, _phase: &str, _cost: u64) {}

#[cfg(not(feature = "batch-instr-log"))]
#[inline]
#[allow(
    dead_code,
    reason = "one of a cfg-paired seam: this variant exists so callers compile unchanged in every feature/target combination"
)]
fn log_wire_phase(_entrypoint: &str, _phase: &str, _cost: u64) {}

/// Opens a canbench scope when the `canbench` feature is enabled; no-op otherwise.
macro_rules! bench_scope {
    ($name:expr, $var:ident) => {
        #[cfg(feature = "canbench")]
        let $var = canbench_scope($name);
        #[cfg(not(feature = "canbench"))]
        let $var = ();
    };
}

/// Explicitly closes a canbench scope; no-op when `canbench` is disabled.
macro_rules! bench_scope_end {
    ($var:ident) => {
        #[cfg(feature = "canbench")]
        drop($var);
    };
}

/// Map the kernel's query/update mode onto the canister entrypoint it runs under.
#[must_use]
pub fn kernel_execution_mode(mode: KernelGqlExecutionMode) -> GqlCanisterExecutionMode {
    match mode {
        KernelGqlExecutionMode::Query => GqlCanisterExecutionMode::CompositeQuery,
        KernelGqlExecutionMode::Update => GqlCanisterExecutionMode::Update,
    }
}

fn gleaph_plan_options() -> PlanBuildOptions<'static> {
    PlanBuildOptions {
        stats: None,
        path_extensions: &GLEAPH_PATH_EXTENSION_HANDLER,
    }
}

fn plan_needs_mutation_executor(plan: &leaph_gql_planner::PhysicalPlan) -> bool {
    plan.has_dml() || plan_contains_gleaph_finalize_call(plan.ops())
}

/// The read-prefix sub-plan (leading ops before the first mutation op). The full plan's
/// binding layout and annotations are retained — the mutation-tail vars become unused slots.
fn read_prefix_plan(
    plan: &leaph_gql_planner::PhysicalPlan,
    prefix_len: usize,
) -> leaph_gql_planner::PhysicalPlan {
    let mut read_plan = plan.clone();
    read_plan.ops_mut().truncate(prefix_len);
    read_plan
}

/// What a write's walk reads (ADR 0168): its read prefix, then the pattern of a `MERGE` that
/// creates its far end as an optional match (ADR 0172).
fn walked_read_plan(
    plan: &leaph_gql_planner::PhysicalPlan,
    prefix_len: usize,
) -> leaph_gql_planner::PhysicalPlan {
    let mut read_plan = read_prefix_plan(plan, prefix_len);
    let tail = plan.ops().get(prefix_len..).unwrap_or_default();
    read_plan
        .ops_mut()
        .extend(gleaph_gql_integration::write_walk::walked_read_tail(tail));
    read_plan
}

/// Execute a DML plan in two phases (ADR 0029): run the read prefix (with index access)
/// to bind matched variables, then apply the mutation tail once per binding row in the
/// shard-local canonical segment. `router_seed` carries router-supplied seed rows plus the
/// leading-anchor skip flag; `None` means run the read prefix from a single empty row.
async fn execute_dml_plan_async(
    store: &GraphStore,
    plan: &leaph_gql_planner::PhysicalPlan,
    parameters: &BTreeMap<String, Value>,
    index: Option<&dyn PropertyIndexLookup>,
    execution: GqlExecutionContext,
    router_seed: Option<Vec<PlanQueryRow>>,
) -> Result<PlanMutationBindings, GqlRunError> {
    let seed_rows = read_phase_seed_rows(
        store,
        plan,
        parameters,
        index,
        &execution,
        router_seed,
        false,
    )
    .await?;
    let mutation_ops = &plan.ops()[read_prefix_len(plan.ops())..];
    let mutation = match seed_rows {
        None => {
            // Bare INSERT: run the mutation tail once with no seed rows.
            execute_mutation_tail_async(
                store,
                mutation_ops,
                Vec::new(),
                parameters,
                execution,
                None,
            )
            .await?
        }
        Some(rows) if rows.is_empty() => {
            // Read prefix produced zero matches; nothing to mutate.
            PlanMutationBindings::default()
        }
        Some(rows) => {
            execute_mutation_tail_async(store, mutation_ops, rows, parameters, execution, None)
                .await?
        }
    };
    Ok(mutation)
}

/// Complete-prefix seed rows replaced the leading anchors listed in
/// `replaced` ([`SeededPlan::replaced_anchors`]); re-apply each one against canonical Graph state,
/// that is the current local vertex without Property Index, so a stale seed row is dropped exactly
/// as the anchor would have dropped it. Residual ops ran in the executor and need no revalidation.
fn revalidate_replaced_anchors(
    store: &GraphStore,
    parameters: &BTreeMap<String, Value>,
    execution: &GqlExecutionContext,
    replaced: &[&PlanOp],
    rows: &mut Vec<PlanQueryRow>,
) -> Result<(), GqlRunError> {
    for op in replaced {
        revalidate_seed_anchor_op(store, parameters, execution, rows, op)?;
    }
    Ok(())
}

fn revalidate_seed_anchor_op(
    store: &GraphStore,
    parameters: &BTreeMap<String, Value>,
    execution: &GqlExecutionContext,
    rows: &mut Vec<PlanQueryRow>,
    op: &PlanOp,
) -> Result<(), GqlRunError> {
    match op {
        PlanOp::NodeScan {
            variable,
            label: Some(label_ref),
            ..
        } => {
            let Some(label_id) = execution.resolved_vertex_label_id(label_ref.as_ref()) else {
                return Err(GqlRunError::Plan(format!(
                    "resolved label id not found for {} in complete-prefix seed validation",
                    label_ref.as_ref()
                )));
            };
            rows.retain(|row| {
                let Some(PlanBinding::Vertex(vid)) = row.get(variable.as_ref()) else {
                    return false;
                };
                store.vertex_exists(*vid) && store.vertex_has_label(*vid, label_id)
            });
        }
        PlanOp::IndexScan {
            variable,
            property,
            value,
            cmp,
            ..
        } if *cmp == CmpOp::Eq => {
            let Some(property_id) = execution.resolved_property_id(property.as_ref()) else {
                return Err(GqlRunError::Plan(format!(
                    "resolved property id not found for {} in complete-prefix seed validation",
                    property.as_ref()
                )));
            };
            let expected = resolve_scan_value_to_value(value, parameters)?;
            rows.retain(|row| {
                let Some(PlanBinding::Vertex(vid)) = row.get(variable.as_ref()) else {
                    return false;
                };
                let actual = store.vertex_property(*vid, property_id);
                actual.as_ref() == Some(&expected)
            });
        }
        PlanOp::IndexIntersection {
            variable, scans, ..
        } => {
            rows.retain(|row| {
                let Some(PlanBinding::Vertex(vid)) = row.get(variable.as_ref()) else {
                    return false;
                };
                scans.iter().all(|scan| {
                    if scan.cmp != CmpOp::Eq {
                        return true;
                    }
                    let Some(property_id) = execution.resolved_property_id(scan.property.as_ref())
                    else {
                        return false;
                    };
                    let Ok(expected) = resolve_scan_value_to_value(&scan.value, parameters) else {
                        return false;
                    };
                    store.vertex_property(*vid, property_id).as_ref() == Some(&expected)
                })
            });
        }
        PlanOp::NodeScan { label: None, .. } | PlanOp::EdgeIndexScan { .. } => {
            // Non-equality scans and label-less scans do not impose a check beyond existence,
            // which seed hydration already verified. Edge seeds are not produced by the current
            // multi-variable path; equality range scans fall back to ordinary execution.
        }
        PlanOp::IndexScan { cmp, .. } if *cmp != CmpOp::Eq => {
            // Non-equality index scans are not validated here; the executor handles them when
            // they are not skipped.
        }
        _ => {}
    }
    Ok(())
}

fn resolve_scan_value_to_value(
    value: &ScanValue,
    parameters: &BTreeMap<String, Value>,
) -> Result<Value, GqlRunError> {
    match value {
        ScanValue::Literal(v) => Ok(v.clone()),
        ScanValue::Parameter(name) => parameters
            .get(crate::plan::query::param_map_key(name.as_ref()))
            .cloned()
            .ok_or_else(|| {
                GqlRunError::Plan(format!(
                    "missing parameter {} in complete-prefix seed validation",
                    name.as_ref()
                ))
            }),
        ScanValue::InList(_) => Err(GqlRunError::Plan(
            "complete-prefix seed validation does not support IN-list scan values".to_owned(),
        )),
        ScanValue::TextPrefix(_) => Err(GqlRunError::Plan(
            "complete-prefix seed validation does not support text-prefix scan values".to_owned(),
        )),
    }
}

/// Run a DML plan's read prefix and project the result to mutation seed rows. Returns `None`
/// when the plan has no read prefix (bare `INSERT`): the caller runs the tail once unseeded.
async fn read_phase_seed_rows(
    store: &GraphStore,
    plan: &leaph_gql_planner::PhysicalPlan,
    parameters: &BTreeMap<String, Value>,
    index: Option<&dyn PropertyIndexLookup>,
    execution: &GqlExecutionContext,
    router_seed: Option<Vec<PlanQueryRow>>,
    complete_prefix_rows: bool,
) -> Result<Option<Vec<SeededMutationRow>>, GqlRunError> {
    let prefix_len = read_prefix_len(plan.ops());
    if prefix_len == 0 {
        return Ok(None);
    }
    let read_plan = read_prefix_plan(plan, prefix_len);
    // Router seed rows replace the leading anchors they bind, including those at the
    // head of each arm of a leading CartesianProduct (disconnected MATCH paths); the residual ops,
    // filters included, still run on the supplied rows.
    let start = match router_seed {
        Some(rows) => SeededPlan::router_seed(read_plan.ops(), rows),
        None => SeededPlan::plain(
            read_plan.ops(),
            vec![crate::plan::empty_row_for_plan(&read_plan)],
        ),
    };
    let replaced = start.replaced_anchors().to_vec();
    let mut rows = execute_plan_query_bindings_with_initial_rows(
        store,
        start,
        parameters,
        index,
        execution.clone(),
    )
    .await?;

    // Complete rows were built by the Router, so the anchors they replaced are
    // re-checked against current canonical Graph state.
    let _phase_v0 = current_instruction_counter();
    if complete_prefix_rows {
        revalidate_replaced_anchors(store, parameters, execution, &replaced, &mut rows)?;
    }
    let _phase_v1 = current_instruction_counter();
    log_wire_phase(
        "read_phase_seed_rows",
        "revalidation",
        _phase_v1.saturating_sub(_phase_v0),
    );

    Ok(Some(rows.iter().map(SeededMutationRow::from_row).collect()))
}

/// Walk a write's read prefix across shards and write nothing (ADR 0168): the rows that finish it
/// here leave as exits for the shard that writes each, beside the rows the walk handed on.
async fn read_before_write(
    run: WirePlanRun<'_>,
    plans: &[leaph_gql_planner::PhysicalPlan],
    resume: Option<gleaph_graph_kernel::walk_wire::WalkRowsV1>,
) -> Result<TransactionBlockRun, GqlRunError> {
    let WirePlanRun {
        store,
        parameters,
        index,
        execution,
        seeds,
        mutation_id,
        ..
    } = run;
    let [plan] = plans else {
        return Err(GqlRunError::Plan(
            "a write's read prefix walks across shards for a write of one plan".into(),
        ));
    };
    let prefix_len = read_prefix_len(plan.ops());
    let tail = plan.ops().get(prefix_len..).unwrap_or_default();
    if prefix_len == 0
        || !gleaph_gql_integration::write_walk::writes_after_walk(tail)
        || mutation_id.is_some()
    {
        return Err(GqlRunError::Plan(
            "only a write's read prefix walks before the write, and it writes nothing".into(),
        ));
    }
    let read_plan = walked_read_plan(plan, prefix_len);
    let start = match (resume, seeds) {
        (Some(rows), None) => {
            let (resume, rows, carry) =
                crate::plan::query::rows_from_wire(store, &execution, &read_plan, rows)?;
            SeededPlan::resumed(read_plan.ops(), resume, rows, carry)?
        }
        (None, None) => SeededPlan::plain(
            read_plan.ops(),
            vec![crate::plan::empty_row_for_plan(&read_plan)],
        )
        .walking(read_plan.ops()),
        (None, Some(seeds)) if !seeds.completes_read_prefix() => {
            let (rows, _) = seed_initial_rows(store, &seeds)?;
            SeededPlan::router_seed(read_plan.ops(), rows).walking(read_plan.ops())
        }
        (_, Some(_)) => {
            return Err(GqlRunError::Plan(
                "a write's read prefix walks from its anchors' seeds or from walked rows".into(),
            ));
        }
    };
    let outcome = execute_plan_query_bindings_with_outcome(
        store,
        start,
        parameters,
        index,
        execution.clone(),
    )
    .await?;
    let mut walk_exits = outcome.walk_exits;
    let at =
        u32::try_from(prefix_len).map_err(|_| GqlRunError::Plan("plan too long to walk".into()))?;
    walk_exits.extend(crate::plan::query::writing_exits(
        store,
        parameters,
        execution,
        (at, tail),
        outcome.rows,
    )?);
    Ok(TransactionBlockRun {
        last_query_rows: PlanQueryResult::default(),
        last_read_row_count: 0,
        last_read_plan_rows: Vec::new(),
        label_stats_delta: LabelStatsDelta::default(),
        emitted_delta_first_seq: None,
        emitted_delta_last_seq: None,
        hot_forward_vertices: Vec::new(),
        search_chain_receipt: None,
        next_page: None,
        walk_exits,
    })
}

/// Ask whether a vertex `MERGE`'s pattern matches each of the write's read-prefix rows here, and
/// write nothing (ADR 0170): one row per read-prefix row, in order, whose
/// [`gleaph_graph_kernel::walk_wire::MERGE_PROBE_MATCHED`] says whether it matched.
async fn merge_probe(
    run: WirePlanRun<'_>,
    plans: &[leaph_gql_planner::PhysicalPlan],
) -> Result<TransactionBlockRun, GqlRunError> {
    let WirePlanRun {
        store,
        parameters,
        index,
        execution,
        seeds,
        mutation_id,
        ..
    } = run;
    let [plan] = plans else {
        return Err(GqlRunError::Plan(
            "a MERGE across shards is a write of one plan".into(),
        ));
    };
    let tail = plan
        .ops()
        .get(read_prefix_len(plan.ops())..)
        .unwrap_or_default();
    let matcher = merge_across::matcher(tail)
        .filter(|_| gleaph_gql_integration::write_walk::merges_across(plan.ops()))
        .filter(|_| seeds.is_none() && mutation_id.is_none())
        .ok_or_else(|| {
            GqlRunError::Plan(
                "only a vertex MERGE after a read prefix that reads no graph is probed, unseeded"
                    .into(),
            )
        })?;
    let rows = merge_across::rows_or_one(
        read_phase_seed_rows(store, plan, parameters, index, &execution, None, false).await?,
    );
    let matched = merge_across::probe(store, parameters, &execution, matcher, &rows).await?;
    let rows: Vec<_> = matched
        .into_iter()
        .map(|matched| {
            PlanQueryRow::single(
                gleaph_graph_kernel::walk_wire::MERGE_PROBE_MATCHED.to_owned(),
                PlanBinding::Value(Value::Bool(matched)),
            )
        })
        .collect();
    Ok(TransactionBlockRun {
        last_query_rows: PlanQueryResult::default(),
        last_read_row_count: rows.len(),
        last_read_plan_rows: rows,
        label_stats_delta: LabelStatsDelta::default(),
        emitted_delta_first_seq: None,
        emitted_delta_last_seq: None,
        hot_forward_vertices: Vec::new(),
        search_chain_receipt: None,
        next_page: None,
        walk_exits: Vec::new(),
    })
}

/// The rows other shards' walks of `plan`'s read prefix finished, to write here (ADR 0168). A row
/// whose vertex of this shard is gone is dropped, as a read drops it.
fn walked_seed_rows(
    store: &GraphStore,
    execution: &GqlExecutionContext,
    plan: &leaph_gql_planner::PhysicalPlan,
    rows: gleaph_graph_kernel::walk_wire::WalkRowsV1,
) -> Result<Vec<SeededMutationRow>, GqlRunError> {
    let prefix_len = read_prefix_len(plan.ops());
    let writes_here = u32::try_from(prefix_len)
        .ok()
        .map(gleaph_graph_kernel::walk_wire::WalkResumeV1::Writing);
    if Some(rows.resume) != writes_here || rows.within.is_some() {
        return Err(GqlRunError::Plan(
            "walked rows resume where the write's read prefix ends".into(),
        ));
    }
    let read_plan = walked_read_plan(plan, prefix_len);
    let (_, rows, _) = crate::plan::query::rows_from_wire(store, execution, &read_plan, rows)?;
    Ok(rows.iter().map(SeededMutationRow::from_row).collect())
}

fn plan_statement(
    stmt: &Statement,
) -> Result<leaph_gql_planner::PhysicalPlan, leaph_gql_planner::PlannerError> {
    build_statement_plan_with_options(stmt, gleaph_plan_options(), &NoSchema)
}

/// Canister entrypoint kind a GQL run executes under; it decides whether writes are allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GqlCanisterExecutionMode {
    /// Composite [`query`] entrypoint: program must not require a write path.
    CompositeQuery,
    /// [`update`] entrypoint: program must require a write path (mutations / DDL / CALL).
    Update,
}

#[derive(Debug)]
/// Why a GQL run (ad hoc, prepared or wire plan) failed.
pub enum GqlRunError {
    /// The GQL text did not parse, or the program has no transaction or statement block.
    Parse(String),
    /// Planning, plan decoding, result encoding or a mode check failed (e.g. a write program on
    /// a query entrypoint).
    Plan(String),
    /// A read operator failed.
    Query(crate::plan::PlanQueryError),
    /// A mutation operator failed.
    Mutation(crate::plan::PlanMutationError),
    /// A `ShardLocalGlobal` local-table claim conflicts (ADR 0030): either two claims in
    /// this mutation collide, or the value is already owned. Detected in the all-or-nothing preflight
    /// **before** any canonical write, so the mutation aborts cleanly with no partial state.
    UniquenessViolation(String),
}

impl std::fmt::Display for GqlRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Parse(s) => write!(f, "parse error: {s}"),
            Self::Plan(s) => write!(f, "plan error: {s}"),
            Self::Query(e) => write!(f, "{e}"),
            Self::Mutation(e) => write!(f, "{e}"),
            Self::UniquenessViolation(s) => write!(
                f,
                "{}{s}",
                gleaph_graph_kernel::federation::UNIQUENESS_VIOLATION_WIRE_PREFIX
            ),
        }
    }
}

impl std::error::Error for GqlRunError {}

impl From<crate::plan::PlanQueryError> for GqlRunError {
    fn from(value: crate::plan::PlanQueryError) -> Self {
        Self::Query(value)
    }
}

impl From<crate::plan::PlanMutationError> for GqlRunError {
    fn from(value: crate::plan::PlanMutationError) -> Self {
        Self::Mutation(value)
    }
}

fn enforce_execution_mode(
    mode: GqlCanisterExecutionMode,
    flags: leaph_gql::program_modification::ProgramModificationFlags,
) -> Result<(), GqlRunError> {
    match mode {
        GqlCanisterExecutionMode::CompositeQuery if flags.requires_write_path() => {
            Err(GqlRunError::Plan(
                "program modifies data or catalog (or uses CALL); use gql_execute instead".into(),
            ))
        }
        GqlCanisterExecutionMode::Update if !flags.requires_write_path() => Err(GqlRunError::Plan(
            "program is read-only; use gql_query instead".into(),
        )),
        _ => Ok(()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TransactionReadMaterialize {
    /// Existing behavior: last read statement returns fully materialized [`Value`] rows.
    Full,
    /// Skip per-row [`Value`] construction (paths, vertex records, …) when only a row count is needed.
    LastReadRowCountOnly,
    /// Keep last read statement as [`PlanQueryRow`] bindings (paths stay lazy until the caller materializes).
    LastReadBindingsOnly,
}

struct TransactionBlockRun {
    last_query_rows: PlanQueryResult,
    last_read_row_count: usize,
    last_read_plan_rows: Vec<PlanQueryRow>,
    label_stats_delta: LabelStatsDelta,
    emitted_delta_first_seq: Option<ShardEventSeq>,
    emitted_delta_last_seq: Option<ShardEventSeq>,
    hot_forward_vertices: Vec<u32>,
    /// ADR 0092 chain-survivor receipt recorded by the plan's `PlanOp::Search` arm
    /// (`None` when the bundle carries no SEARCH binding).
    search_chain_receipt: Option<SearchChainReceiptRecord>,
    /// Where a paged read's page ended (ADR 0158).
    next_page: Option<crate::gql_execution_context::ScanPosition>,
    /// Rows whose walk went on to other shards (ADR 0162).
    walk_exits: Vec<crate::plan::query::WalkExit>,
}

/// How the scalar mutation journal participates in one plan execution.
///
/// The three bools this replaces (`check_journal`, `write_incomplete_journal`,
/// `write_complete_journal`) could express eight combinations, but only four are real execution
/// shapes. Naming them keeps a caller from accidentally enabling, say, a complete-journal write
/// without replay checking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JournalMode {
    /// No journal read or write (bulk load owns its receipts).
    Disabled,
    /// Replay lookup only (query path).
    CheckOnly,
    /// Replay lookup + the completed record after success (single update).
    CompleteOnly,
    /// Replay lookup + incomplete record during execution + completed record (batch update).
    CompleteAndIncomplete,
}

impl JournalMode {
    pub(crate) const fn checks_replay(self) -> bool {
        !matches!(self, Self::Disabled)
    }

    /// Whether the canonical segment may append its incomplete record mid-execution.
    pub(crate) const fn writes_incomplete(self) -> bool {
        matches!(self, Self::CompleteAndIncomplete)
    }

    pub(crate) const fn writes_complete(self) -> bool {
        matches!(self, Self::CompleteOnly | Self::CompleteAndIncomplete)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
/// Outcome of one wire-plan run, in the shape the router's `ExecutePlanResult` carries.
pub struct WirePlanRunResult {
    /// Rows produced by the last read statement, or rows written by the mutation.
    pub row_count: usize,
    /// Candid-encoded result rows; set only for composite-query runs.
    pub rows_blob: Option<Vec<u8>>,
    /// Local ids of forward out-adjacency hubs touched by the DML, sorted and deduplicated (a
    /// router hint for bulk-ingest finalize).
    pub hot_forward_vertices: Vec<u32>,
    /// First label-stats delta event sequence number this run emitted, if any.
    pub emitted_delta_first_seq: Option<ShardEventSeq>,
    /// Last label-stats delta event sequence number this run emitted, if any.
    pub emitted_delta_last_seq: Option<ShardEventSeq>,
    /// ADR 0092 chain-survivor receipt for one SEARCH-bearing execution round.
    pub search_chain_receipt: Option<SearchChainReceiptRecord>,
    /// Where a paged read's page ended when it filled its `LIMIT` (ADR 0158); `None` otherwise.
    pub next_page: Option<crate::gql_execution_context::ScanPosition>,
    /// Rows whose walk went on to other shards, one entry per shard and resume point (ADR 0162).
    pub walk_exits: Vec<gleaph_graph_kernel::walk_wire::WalkExitV1>,
}

fn merge_hot_forward_vertices(target: &mut Vec<u32>, source: &[VertexId]) {
    target.extend(source.iter().map(|vid| u32::from(*vid)));
    target.sort_unstable();
    target.dedup();
}

fn procedure_value_rows_to_plan_rows(rows: &[BTreeMap<String, Value>]) -> Vec<PlanQueryRow> {
    rows.iter()
        .map(|row| {
            PlanQueryRow::from(
                row.iter()
                    .map(|(name, value)| (name.clone(), PlanBinding::Value(value.clone())))
                    .collect::<BTreeMap<_, _>>(),
            )
        })
        .collect()
}

fn record_mutation_procedure_rows(
    materialize: TransactionReadMaterialize,
    rows: &[BTreeMap<String, Value>],
    last_query_rows: &mut PlanQueryResult,
    last_read_row_count: &mut usize,
    last_read_plan_rows: &mut Vec<PlanQueryRow>,
) {
    if rows.is_empty() {
        return;
    }

    *last_read_row_count = rows.len();
    match materialize {
        TransactionReadMaterialize::Full => {
            last_query_rows.rows = rows.to_vec();
            last_read_plan_rows.clear();
        }
        TransactionReadMaterialize::LastReadRowCountOnly => {
            last_read_plan_rows.clear();
        }
        TransactionReadMaterialize::LastReadBindingsOnly => {
            *last_read_plan_rows = procedure_value_rows_to_plan_rows(rows);
        }
    }
}

fn trap_wire_mutation_failure(error: crate::plan::PlanMutationError) -> ! {
    let message = format!("wire mutation failed inside DML atomic section: {error}");
    #[cfg(target_family = "wasm")]
    {
        ic_cdk::trap(&message);
    }
    #[cfg(not(target_family = "wasm"))]
    {
        panic!("{message}");
    }
}

/// Pins one `Acquire` receipt per dispatched uniqueness claim, all owned by the single element the
/// segment created (ADR 0030). The Router's admission gate guarantees this segment is a
/// statically single-element INSERT, so every claim shares one `owner_element_id`; any other shape
/// is an admission/dispatch invariant violation and traps (rolling back the whole atomic segment
/// rather than recording mismatched commit evidence).
fn emit_unique_acquires(
    store: &GraphStore,
    element_id_key: &ElementIdEncodingKey,
    claims: &[UniqueClaimDispatch],
    mutation_id: Option<MutationId>,
    mutation: &PlanMutationBindings,
) {
    let Some(mutation_id) = mutation_id else {
        unique_acquire_trap("uniqueness claims dispatched without a mutation_id");
    };
    let owner_vertex = match mutation.created_vertices.as_slice() {
        [vertex_id] => *vertex_id,
        created => unique_acquire_trap(&format!(
            "expected exactly one created vertex for {} uniqueness claim(s), got {}",
            claims.len(),
            created.len()
        )),
    };
    let owner_element_id = store
        .path_vertex_element_id(element_id_key, owner_vertex)
        .map_or_else(
            || {
                unique_acquire_trap(
                    "owner element id unavailable after insert (no global vertex id)",
                )
            },
            |id| id.to_bytes().to_vec(),
        );
    for claim in claims {
        store.emit_unique_effect(UniqueEffectReceipt {
            effect_id: EffectId::new(mutation_id, claim.claim_ordinal),
            claim_id: Some(ClaimId::new(mutation_id, claim.claim_ordinal)),
            owner_element_id: owner_element_id.clone(),
            constraint_id: claim.constraint_id,
            encoded_value: claim.encoded_value.clone(),
            op: UniqueEffectOp::Acquire,
        });
    }
}

/// All-or-nothing preflight for `ShardLocalGlobal` local-table claims (ADR 0030), run
/// before any canonical write. Rejects a claim that collides with another claim in the same mutation
/// or with a value already present in the local table. Returns
/// [`GqlRunError::UniquenessViolation`] on the first conflict so the mutation aborts cleanly with no
/// partial state; on `Ok` every claim is provably insertable.
fn preflight_local_unique_claims(
    store: &GraphStore,
    claims: &[UniqueClaimDispatch],
) -> Result<(), GqlRunError> {
    let mut seen: std::collections::BTreeSet<(ConstraintNameId, &[u8])> =
        std::collections::BTreeSet::new();
    for claim in claims {
        if !seen.insert((claim.constraint_id, claim.encoded_value.as_slice())) {
            return Err(GqlRunError::UniquenessViolation(format!(
                "constraint {} value claimed twice in one mutation",
                claim.constraint_id
            )));
        }
        if store.local_unique_contains(claim.constraint_id, &claim.encoded_value) {
            return Err(GqlRunError::UniquenessViolation(format!(
                "constraint {} value already exists",
                claim.constraint_id
            )));
        }
    }
    Ok(())
}

/// Inserts the preflighted `ShardLocalGlobal` claims into the local unique table (ADR 0030),
/// all owned by the single element this segment created — mirroring [`emit_unique_acquires`]'
/// owner resolution. Runs inside the no-`await` canonical section. Any shape other than a single
/// created vertex is an admission/dispatch invariant violation and traps (rolling back the segment).
fn apply_local_unique_acquires(
    store: &GraphStore,
    element_id_key: &ElementIdEncodingKey,
    claims: &[UniqueClaimDispatch],
    mutation: &PlanMutationBindings,
) {
    let owner_vertex = match mutation.created_vertices.as_slice() {
        [vertex_id] => *vertex_id,
        created => unique_acquire_trap(&format!(
            "expected exactly one created vertex for {} local uniqueness claim(s), got {}",
            claims.len(),
            created.len()
        )),
    };
    let owner_element_id = store
        .path_vertex_element_id(element_id_key, owner_vertex)
        .map_or_else(
            || {
                unique_acquire_trap(
                    "owner element id unavailable after insert (no global vertex id)",
                )
            },
            |id| id.to_bytes().to_vec(),
        );
    for claim in claims {
        store.local_unique_insert(
            claim.constraint_id,
            claim.encoded_value.clone(),
            owner_element_id.clone(),
        );
    }
}

/// Pins one `Release` receipt per constrained value the segment freed (ADR 0030). Each
/// release was captured pre-delete with its canonical `encoded_value` and owning element id, so the
/// Router keys the same reservation and matches it by `owner_element_id`. `next_release_ordinal` is
/// the mutation-wide running `effect_ordinal` cursor: a single mutation can run several canonical
/// segments (one per DML statement), so the cursor must be carried **across** segments — restarting
/// it per segment would re-mint the same `EffectId`s and trap the outbox on a different receipt. It
/// is initialized past the mutation's `Acquire` ordinals so every effect id stays distinct and is
/// deterministic across replays. A `Release` carries no `claim_id` (the freeing mutation differs
/// from the original `Acquire`; matching is by owner).
fn emit_unique_releases(
    store: &GraphStore,
    mutation_id: Option<MutationId>,
    next_release_ordinal: &mut u32,
    mutation: &PlanMutationBindings,
) {
    let Some(mutation_id) = mutation_id else {
        unique_release_emit_trap("unique releases captured without a mutation_id");
    };
    for release in &mutation.released_unique_values {
        let effect_ordinal = *next_release_ordinal;
        *next_release_ordinal += 1;
        store.emit_unique_effect(UniqueEffectReceipt {
            effect_id: EffectId::new(mutation_id, effect_ordinal),
            claim_id: None,
            owner_element_id: release.owner_element_id.clone(),
            constraint_id: release.constraint_id,
            encoded_value: release.encoded_value.clone(),
            op: UniqueEffectOp::Release,
        });
    }
}

fn unique_release_emit_trap(message: &str) -> ! {
    let message = format!("unique-effect Release emit failed inside DML atomic section: {message}");
    #[cfg(target_family = "wasm")]
    {
        ic_cdk::trap(&message);
    }
    #[cfg(not(target_family = "wasm"))]
    {
        panic!("{message}");
    }
}

fn unique_acquire_trap(message: &str) -> ! {
    let message = format!("unique-effect Acquire emit failed inside DML atomic section: {message}");
    #[cfg(target_family = "wasm")]
    {
        ic_cdk::trap(&message);
    }
    #[cfg(not(target_family = "wasm"))]
    {
        panic!("{message}");
    }
}

pub(crate) fn extend_delta_seq_range(
    first: &mut Option<ShardEventSeq>,
    last: &mut Option<ShardEventSeq>,
    seq: ShardEventSeq,
) {
    if first.is_none() {
        *first = Some(seq);
    }
    *last = Some(seq);
}

/// Delivers any queued derived vector-index mutations, constructing the wasm client from
/// `vector_canister` routing. The vector client is not threaded through the execution path
/// (it has no vector reads); on native builds this is a no-op unless a test queued ops, in
/// which case [`crate::index::vector_pending::flush_pending`] journals them for repair.
async fn flush_vector_pending(mutation_id: Option<u64>) -> Result<(), crate::plan::PlanQueryError> {
    #[cfg(target_family = "wasm")]
    {
        let client = GraphStore::new()
            .federation_routing()
            .and_then(|r| r.vector_canister)
            .map(
                |vector_principal| crate::index::vector_ic::IcVectorCanisterClient {
                    vector_principal,
                },
            );
        let vx = client
            .as_ref()
            .map(|c| c as &dyn crate::index::vector_lookup::VectorCanisterLookup);
        crate::index::vector_pending::flush_pending(vx, mutation_id).await
    }
    #[cfg(not(target_family = "wasm"))]
    {
        crate::index::vector_pending::flush_pending(None, mutation_id).await
    }
}

/// Persists the staged text-document mutations to the durable outbox and delivers pending text
/// rows to the text canisters (plan 0297), constructing the wasm clients from the shard's text
/// routing targets (set by the Router TEXT attach handshake). On native builds no client exists,
/// so pending rows stay durable and the call defers.
async fn flush_text_pending() -> Result<(), crate::plan::PlanQueryError> {
    #[cfg(target_family = "wasm")]
    {
        crate::index::text_ic::drain_text_outbox_from_routing().await
    }
    #[cfg(not(target_family = "wasm"))]
    {
        crate::index::text_pending::drain_text_outbox(None).await
    }
}

/// Walk `block` in program order: run DML + flush pending; for read plans materialize [`Value`]
/// rows, only count rows, or retain binding rows for the last read statement.
async fn run_transaction_block(
    store: &GraphStore,
    block: &StatementBlock,
    parameters: &BTreeMap<String, Value>,
    index: Option<&dyn PropertyIndexLookup>,
    execution: GqlExecutionContext,
    materialize: TransactionReadMaterialize,
) -> Result<TransactionBlockRun, GqlRunError> {
    let result =
        run_transaction_block_inner(store, block, parameters, index, execution, materialize).await;
    if result.is_err() {
        persist_pending_to_outbox(store, 0);
    }
    result
}

async fn run_transaction_block_inner(
    store: &GraphStore,
    block: &StatementBlock,
    parameters: &BTreeMap<String, Value>,
    index: Option<&dyn PropertyIndexLookup>,
    execution: GqlExecutionContext,
    materialize: TransactionReadMaterialize,
) -> Result<TransactionBlockRun, GqlRunError> {
    let mut last_query_rows = PlanQueryResult::default();
    let mut last_read_row_count: usize = 0;
    let mut last_read_plan_rows: Vec<PlanQueryRow> = Vec::new();
    let mut label_stats_delta = LabelStatsDelta::default();
    let mut hot_forward_vertices = Vec::new();
    let mut pending_dml = false;
    for stmt in block.iter_statements() {
        if matches!(stmt, Statement::Session(_)) {
            continue;
        }
        let plan = plan_statement(stmt).map_err(|e| GqlRunError::Plan(e.to_string()))?;
        if plan_needs_mutation_executor(&plan) {
            let mutation =
                execute_dml_plan_async(store, &plan, parameters, index, execution.clone(), None)
                    .await?;
            merge_hot_forward_vertices(&mut hot_forward_vertices, &mutation.hot_forward_vertices);
            label_stats_delta.merge(mutation.label_stats_delta);
            record_mutation_procedure_rows(
                materialize,
                &mutation.procedure_rows,
                &mut last_query_rows,
                &mut last_read_row_count,
                &mut last_read_plan_rows,
            );
            pending_dml = true;
        } else {
            if pending_dml {
                pending::flush_all_pending(index, None).await?;
                flush_vector_pending(None).await?;
                flush_text_pending().await?;
                pending_dml = false;
            }
            match materialize {
                TransactionReadMaterialize::Full => {
                    last_query_rows =
                        execute_plan_query(store, &plan, parameters, index, execution.clone())
                            .await?;
                }
                TransactionReadMaterialize::LastReadRowCountOnly => {
                    let rows = execute_plan_query_bindings(
                        store,
                        &plan,
                        parameters,
                        index,
                        execution.clone(),
                    )
                    .await?;
                    last_read_row_count = rows.len();
                }
                TransactionReadMaterialize::LastReadBindingsOnly => {
                    last_read_plan_rows = execute_plan_query_bindings(
                        store,
                        &plan,
                        parameters,
                        index,
                        execution.clone(),
                    )
                    .await?;
                    last_read_row_count = last_read_plan_rows.len();
                }
            }
        }
    }
    persist_pending_to_outbox(store, 0);
    Ok(TransactionBlockRun {
        last_query_rows,
        last_read_row_count,
        last_read_plan_rows,
        label_stats_delta,
        emitted_delta_first_seq: None,
        emitted_delta_last_seq: None,
        hot_forward_vertices,
        search_chain_receipt: None,
        next_page: None,
        walk_exits: Vec::new(),
    })
}

async fn run_adhoc_gql_transaction(
    store: GraphStore,
    gql: &str,
    parameters: &BTreeMap<String, Value>,
    index: Option<&dyn PropertyIndexLookup>,
    mode: GqlCanisterExecutionMode,
    execution: GqlExecutionContext,
    materialize: TransactionReadMaterialize,
) -> Result<TransactionBlockRun, GqlRunError> {
    let program = parser::parse(gql).map_err(|e| GqlRunError::Parse(e.to_string()))?;

    let flags = classify_program(&program);
    enforce_execution_mode(mode, flags)?;

    let tx = program
        .transaction_activity
        .ok_or_else(|| GqlRunError::Parse("missing transaction".into()))?;
    let block = tx
        .body
        .as_ref()
        .ok_or_else(|| GqlRunError::Parse("missing statement block".into()))?;

    // Do not clear `pending` here: a failed `flush_pending` may re-queue postings for retry, and
    // the next update call must be able to flush them.

    run_transaction_block(&store, block, parameters, index, execution, materialize).await
}

/// Ad-hoc GQL text (not prepared). Caller supplies [`GqlCanisterExecutionMode`] matching the canister entrypoint.
///
/// # Errors
///
/// Returns [`GqlRunError::Parse`] when the text does not parse or has no statement block,
/// [`GqlRunError::Plan`] when the program does not match `mode` or cannot be planned, and
/// [`GqlRunError::Query`], [`GqlRunError::Mutation`] or [`GqlRunError::UniquenessViolation`] when
/// execution fails.
pub async fn run_adhoc_gql(
    store: GraphStore,
    gql: &str,
    parameters: &BTreeMap<String, Value>,
    index: Option<&dyn PropertyIndexLookup>,
    mode: GqlCanisterExecutionMode,
    execution: GqlExecutionContext,
) -> Result<PlanQueryResult, GqlRunError> {
    Ok(run_adhoc_gql_transaction(
        store,
        gql,
        parameters,
        index,
        mode,
        execution,
        TransactionReadMaterialize::Full,
    )
    .await?
    .last_query_rows)
}

/// Same as [`run_adhoc_gql`] for auth / parse / execution, but returns only the **row count** of the
/// last read statement and **does not** run [`crate::plan::query::materialize_plan_rows`] (no
/// `Value::Path` / full vertex hydration). Intended for callers that discard row payloads (e.g.
/// current IC canister `gql_query` / `gql_execute` stubs that only return `len`).
pub(crate) async fn run_adhoc_gql_last_read_row_count(
    store: GraphStore,
    gql: &str,
    parameters: &BTreeMap<String, Value>,
    index: Option<&dyn PropertyIndexLookup>,
    mode: GqlCanisterExecutionMode,
    execution: GqlExecutionContext,
) -> Result<usize, GqlRunError> {
    Ok(run_adhoc_gql_transaction(
        store,
        gql,
        parameters,
        index,
        mode,
        execution,
        TransactionReadMaterialize::LastReadRowCountOnly,
    )
    .await?
    .last_read_row_count)
}

/// Last read statement as binding rows (paths remain [`crate::plan::PlanBinding::Path`] until
/// [`crate::plan::materialize_plan_rows`] or [`PlanQueryResult::try_from_plan_rows`]).
///
/// # Errors
///
/// Returns [`GqlRunError::Parse`] when the text does not parse or has no statement block,
/// [`GqlRunError::Plan`] when the program does not match `mode` or cannot be planned, and
/// [`GqlRunError::Query`], [`GqlRunError::Mutation`] or [`GqlRunError::UniquenessViolation`] when
/// execution fails.
pub async fn run_adhoc_gql_last_read_plan_rows(
    store: GraphStore,
    gql: &str,
    parameters: &BTreeMap<String, Value>,
    index: Option<&dyn PropertyIndexLookup>,
    mode: GqlCanisterExecutionMode,
    execution: GqlExecutionContext,
) -> Result<Vec<PlanQueryRow>, GqlRunError> {
    Ok(run_adhoc_gql_transaction(
        store,
        gql,
        parameters,
        index,
        mode,
        execution,
        TransactionReadMaterialize::LastReadBindingsOnly,
    )
    .await?
    .last_read_plan_rows)
}

/// Prepared statement block runner for [`run_prepared_gql`] / [`run_prepared_gql_last_read_row_count`].
async fn run_prepared_gql_transaction(
    store: GraphStore,
    record: &PreparedQueryRecord,
    parameters: &BTreeMap<String, Value>,
    index: Option<&dyn PropertyIndexLookup>,
    mode: GqlCanisterExecutionMode,
    execution: GqlExecutionContext,
    materialize: TransactionReadMaterialize,
) -> Result<TransactionBlockRun, GqlRunError> {
    let program = &record.program;
    let flags = classify_program(program);
    if flags.requires_write_path() != record.requires_write_path {
        return Err(GqlRunError::Plan(
            "prepared query write-path metadata does not match program".into(),
        ));
    }
    enforce_execution_mode(mode, flags)?;

    let tx = program
        .transaction_activity
        .as_ref()
        .ok_or_else(|| GqlRunError::Parse("missing transaction".into()))?;
    let block = tx
        .body
        .as_ref()
        .ok_or_else(|| GqlRunError::Parse("missing statement block".into()))?;

    // Do not clear `pending` here: a failed `flush_pending` may re-queue postings for retry, and
    // the next update call must be able to flush them.

    run_transaction_block(&store, block, parameters, index, execution, materialize).await
}

/// Run a prepared program (in-memory record; registration lives on the router canister).
///
/// # Errors
///
/// Returns [`GqlRunError::Plan`] when the record's write-path flag disagrees with its program,
/// the program does not match `mode`, or a statement cannot be planned;
/// [`GqlRunError::Parse`] when it has no statement block; and [`GqlRunError::Query`],
/// [`GqlRunError::Mutation`] or [`GqlRunError::UniquenessViolation`] when execution fails.
pub async fn run_prepared_gql(
    store: GraphStore,
    record: &PreparedQueryRecord,
    parameters: &BTreeMap<String, Value>,
    index: Option<&dyn PropertyIndexLookup>,
    mode: GqlCanisterExecutionMode,
    execution: GqlExecutionContext,
) -> Result<PlanQueryResult, GqlRunError> {
    Ok(run_prepared_gql_transaction(
        store,
        record,
        parameters,
        index,
        mode,
        execution,
        TransactionReadMaterialize::Full,
    )
    .await?
    .last_query_rows)
}

fn seed_initial_rows(
    store: &GraphStore,
    seeds: &SeedBindingsWire,
) -> Result<(Vec<PlanQueryRow>, bool), GqlRunError> {
    use crate::facade::EdgeHandle;
    use crate::plan::EdgeBinding;

    let relation = match seeds {
        SeedBindingsWire::Relation(relation) => relation,
        SeedBindingsWire::MutationTarget(target) => {
            let rows = hydrate_seed_row(store, std::slice::from_ref(target), &[])?;
            return Ok((rows.into_iter().collect(), true));
        }
        // Walked rows are the write's own seeds, read with its plan (`walked_seed_rows`).
        SeedBindingsWire::Walked(_) => return Ok((Vec::new(), true)),
        // A MERGE share marks the rows the write's own read prefix yields.
        SeedBindingsWire::Merging(_) => return Ok((Vec::new(), false)),
    };
    let mut all_rows = Vec::new();
    for entry in &relation.entries {
        for &vid in &entry.local_vertex_ids {
            let vertex_id = VertexId::from(vid);
            if !store.is_vertex_live(vertex_id) {
                continue;
            }
            all_rows.push(PlanQueryRow::single(
                entry.variable.clone(),
                PlanBinding::Vertex(vertex_id),
            ));
        }
        for posting in &entry.local_edge_postings {
            let handle = EdgeHandle {
                owner_vertex_id: VertexId::from(posting.owner_vertex_id),
                label_id: TaggedEdgeLabelId::from_raw(posting.label_id),
                target: VertexRef::from_raw(posting.target),
                slot_index: posting.slot_index.into(),
            };
            let Some(edge) = store
                .find_outgoing_edge_record(handle)
                .map_err(|e| GqlRunError::Plan(e.to_string()))?
            else {
                continue;
            };
            all_rows.push(PlanQueryRow::single(
                entry.variable.clone(),
                PlanBinding::Edge(EdgeBinding::from_edge(handle, edge)),
            ));
        }
    }
    for row in &relation.rows {
        all_rows.extend(hydrate_seed_row(
            store,
            &row.vertex_bindings,
            &row.float64_bindings,
        )?);
    }
    Ok((all_rows, true))
}

/// Hydrate one row-shaped seed. `None` drops the row: a vertex is not live or lacks a
/// required label.
fn hydrate_seed_row(
    store: &GraphStore,
    vertex_bindings: &[gleaph_graph_kernel::plan_exec::SeedVertexBinding],
    float64_bindings: &[gleaph_graph_kernel::plan_exec::SeedFloat64Binding],
) -> Result<Option<PlanQueryRow>, GqlRunError> {
    let mut plan_row = PlanQueryRow::new();
    for vertex in vertex_bindings {
        let vertex_id = VertexId::from(vertex.local_vertex_id);
        if !store.is_vertex_live(vertex_id) {
            return Ok(None);
        }
        if !vertex.required_vertex_label_ids.is_empty() {
            let labels = store.vertex_labels(vertex_id);
            if !vertex
                .required_vertex_label_ids
                .iter()
                .copied()
                .map(VertexLabelId::from_raw)
                .all(|required| labels.contains(&required))
            {
                return Ok(None);
            }
        }
        plan_row
            .introduce(vertex.variable.clone(), PlanBinding::Vertex(vertex_id))
            .map_err(|e| GqlRunError::Plan(format!("seed row: {e}")))?;
    }
    for float64 in float64_bindings {
        plan_row
            .introduce(
                float64.variable.clone(),
                PlanBinding::Value(Value::Float64(float64.value)),
            )
            .map_err(|e| GqlRunError::Plan(format!("seed row: {e}")))?;
    }
    Ok(Some(plan_row))
}

/// ADR 0029 canonical critical section for a single DML plan.
///
/// This segment performs **only shard-local canonical writes**: it executes the plan's mutations
/// against [`GraphStore`], appends the label-stats projection *intent* to the durable delta log,
/// and records the shard-local mutation journal as `Incomplete`. There is no inter-canister
/// `await` between these steps, so by IC execution semantics the whole segment commits — or, on
/// trap, rolls back — atomically within one message handler.
///
/// The segment deliberately takes **no `PropertyIndexLookup` handle**: all remote inputs (resolved
/// labels, properties, catalog, seed bindings) are pre-resolved by the Router into `execution`
/// before execution begins, so the critical section cannot — and must not — issue any
/// inter-canister call. Index posting *delivery* happens after the successful wire-DML message via
/// the durable derived-index outbox (the asynchronous projection boundary), never inside it. The missing index parameter is the
/// structural enforcement of the "no remote call inside the critical section" invariant.
///
/// Matched-variable mutations (`MATCH ... DELETE`/`SET`/etc.) run their **read prefix in a
/// separate read phase** (with index access) *before* this segment; the resulting bindings
/// arrive as `seed_rows`, so this segment only applies the write-only mutation tail.
/// What the canonical mutation segment applies: the mutation tail, the rows it binds and the journal it advances.
///
/// Four values plus three `&mut` cursors - the two emitted delta bounds and the release ordinal - so a call site could swap the two
/// sequence slots (same type) and the journal would record the range backwards.
struct CanonicalMutationSegment<'a> {
    mutation_ops: &'a [PlanOp],
    seed_rows: Vec<SeededMutationRow>,
    executed: CanonicalWriteCursors<'a>,
}

/// The write cursors one canonical segment advances.
struct CanonicalWriteCursors<'a> {
    mutation_id: Option<MutationId>,
    emitted_delta_first_seq: &'a mut Option<ShardEventSeq>,
    emitted_delta_last_seq: &'a mut Option<ShardEventSeq>,
    next_release_ordinal: &'a mut u32,
}

async fn apply_canonical_mutation_segment(
    store: &GraphStore,
    parameters: &BTreeMap<String, Value>,
    execution: GqlExecutionContext,
    segment: CanonicalMutationSegment<'_>,
) -> Result<PlanMutationBindings, GqlRunError> {
    let CanonicalMutationSegment {
        mutation_ops,
        seed_rows,
        executed: cursors,
    } = segment;
    let CanonicalWriteCursors {
        mutation_id,
        emitted_delta_first_seq,
        emitted_delta_last_seq,
        next_release_ordinal,
    } = cursors;
    // Pin the canonical mutation segment as no-inter-canister-call.
    // Drop balances the depth counter; the trap-on-Drop-mismatch catches any
    // future re-entry that violates the no-`await`-between-writes invariant.
    let _canonical_segment_guard = CanonicalSegmentGuard::enter();
    let write_journal = execution.write_journal;
    let unique_claims = execution.unique_claims.clone();
    let local_unique_claims = execution.local_unique_claims.clone();
    // Resolve the router-issued encoding key into owned data for this no-`await` canonical segment;
    // the `Acquire`/`Release` owner element ids are encoded synchronously below.
    let element_id_key =
        crate::element_id_encoding::resolve_or_host_fixture(execution.element_id_encoding_key());
    // ADR 0030: all-or-nothing preflight of the ShardLocalGlobal claims **before** any
    // canonical write. Reject an intra-mutation duplicate or an already-present value here, so the
    // local inserts below either all apply with the canonical write or none do — no partial state.
    if !local_unique_claims.is_empty() {
        preflight_local_unique_claims(store, &local_unique_claims)?;
    }
    let _phase_t0 = current_instruction_counter();
    bench_scope!("canonical_mutation_tail", _scope_mutation_tail);
    let mutation = match execute_mutation_tail_async(
        store,
        mutation_ops,
        seed_rows,
        parameters,
        execution,
        mutation_id,
    )
    .await
    {
        Ok(mutation) => mutation,
        Err(error) => trap_wire_mutation_failure(error),
    };
    bench_scope_end!(_scope_mutation_tail);
    let _phase_t1 = current_instruction_counter();
    log_wire_phase(
        "apply_canonical_mutation_segment",
        "execute_mutation_tail_async",
        _phase_t1.saturating_sub(_phase_t0),
    );
    // ADR 0030: pin the cross-shard uniqueness `Acquire` receipts for the element created
    // in this segment. This runs inside the same no-`await` canonical section as the write above, so
    // the receipts commit (or roll back on trap) atomically with the canonical mutation.
    bench_scope!(
        "canonical_uniqueness_bookkeeping",
        _scope_unique_bookkeeping
    );
    if !unique_claims.is_empty() {
        emit_unique_acquires(
            store,
            &element_id_key,
            &unique_claims,
            mutation_id,
            &mutation,
        );
    }
    // ADR 0030: insert the preflighted ShardLocalGlobal claims into the local unique table,
    // owned by the element this segment created, inside the same no-`await` section as the canonical
    // write (so they commit or roll back atomically with it). The preflight above proved every claim
    // is clean, so these inserts cannot collide.
    if !local_unique_claims.is_empty() {
        apply_local_unique_acquires(store, &element_id_key, &local_unique_claims, &mutation);
    }
    // ADR 0030: pin one `Release` receipt per constrained value this segment freed
    // (captured pre-delete in `mutation.released_unique_values`), in the same atomic section. The
    // `effect_ordinal` cursor is carried across the mutation's segments so multi-statement DELETEs
    // never re-mint an `EffectId`.
    if !mutation.released_unique_values.is_empty() {
        emit_unique_releases(store, mutation_id, next_release_ordinal, &mutation);
    }
    // ADR 0030: free `ShardLocalGlobal` values directly in this shard's local unique table,
    // owner-matched so a value already reclaimed by another element is never wrongly removed. Runs in
    // the same no-`await` atomic section, so the canonical delete and the local free commit together.
    if !mutation.released_local_unique_values.is_empty() {
        for release in &mutation.released_local_unique_values {
            store.local_unique_remove_if_owner(
                release.constraint_id,
                &release.encoded_value,
                &release.owner_element_id,
            );
        }
    }
    bench_scope_end!(_scope_unique_bookkeeping);
    let has_delta = !mutation.label_stats_delta.vertex.is_empty()
        || !mutation.label_stats_delta.edge.is_empty();
    if let Some(mutation_id) = mutation_id
        && has_delta
    {
        bench_scope!("canonical_label_stats_delta_append", _scope_label_stats);
        let event = store
            .commit_append_label_stats_delta(mutation_id, mutation.label_stats_delta.clone())
            .map_err(GqlRunError::Plan)?;
        extend_delta_seq_range(
            emitted_delta_first_seq,
            emitted_delta_last_seq,
            event.shard_event_seq,
        );
        bench_scope_end!(_scope_label_stats);
    }
    if let Some(mutation_id) = mutation_id
        && write_journal
    {
        bench_scope!(
            "canonical_incomplete_journal_write",
            _scope_incomplete_journal
        );
        store.commit_record_incomplete_mutation_journal(
            mutation_id,
            *emitted_delta_first_seq,
            *emitted_delta_last_seq,
        );
        bench_scope_end!(_scope_incomplete_journal);
    }
    if let Some(mutation_id) = mutation_id {
        // A later plan may suspend and then be fenced. Commit this segment's derived intent
        // alongside its canonical effects, rather than leaving it in heap until the bundle ends.
        persist_pending_to_outbox(store, mutation_id.raw());
    }
    let _phase_t2 = current_instruction_counter();
    log_wire_phase(
        "apply_canonical_mutation_segment",
        "post_write_bookkeeping",
        _phase_t2.saturating_sub(_phase_t1),
    );
    Ok(mutation)
}

/// What one wire-plan run reads through: the graph, its parameters and resolved context, and where its seeds and mutation id come from.
///
/// Seven values repeated by the three wire-plan runners - two collections, a mode enum, an optional index trait object, the execution
/// context and two options - so a call site could pass the seeds where the mutation id belongs (both are in the request).
pub struct WirePlanRun<'a> {
    /// Graph the plans read and write.
    pub store: &'a GraphStore,
    /// Values for the plan's `$name` parameters.
    pub parameters: &'a BTreeMap<String, Value>,
    /// Entrypoint kind; must agree with whether the plans write.
    pub mode: GqlCanisterExecutionMode,
    /// Property-index lookup for index scans, or `None` to run without one.
    pub index: Option<&'a dyn PropertyIndexLookup>,
    /// Router-resolved per-execution context (caller, label and property tables, claims).
    pub execution: GqlExecutionContext,
    /// Router-supplied initial binding rows (federated seeds), or `None` to start from one
    /// empty row.
    pub seeds: Option<SeedBindingsWire>,
    /// Router-assigned mutation id for journaling and replay; `None` for reads.
    pub mutation_id: Option<MutationId>,
    /// Whether a read may hand rows to other shards, or picks up rows another shard handed it
    /// (ADR 0162); `None` keeps every row on this shard.
    pub walk: Option<WireWalk>,
}

/// How a one-plan read takes part in a walk across shards (ADR 0162).
#[derive(Clone, Debug)]
pub enum WireWalk {
    /// Run the plan from its start, handing rows on when their walk reaches another shard.
    Across,
    /// Run the plan from where another shard's walk stopped these rows.
    Resume(gleaph_graph_kernel::walk_wire::WalkRowsV1),
    /// Walk a write's read prefix, from its start or from these rows, and write nothing: rows
    /// that finish the prefix leave for the shard that writes them (ADR 0168).
    BeforeWrite(Option<gleaph_graph_kernel::walk_wire::WalkRowsV1>),
    /// Ask which read-prefix rows of a vertex `MERGE` match here, and write nothing (ADR 0170).
    MergeProbe,
}

async fn run_wire_plans_inner(
    run: WirePlanRun<'_>,
    plans: &[leaph_gql_planner::PhysicalPlan],
    requires_write_path: bool,
    materialize: TransactionReadMaterialize,
) -> Result<TransactionBlockRun, GqlRunError> {
    let WirePlanRun {
        store,
        parameters,
        mode,
        index,
        execution,
        seeds,
        mutation_id,
        mut walk,
    } = run;
    match walk.take() {
        Some(WireWalk::BeforeWrite(resume)) => {
            return read_before_write(
                WirePlanRun {
                    store,
                    parameters,
                    mode,
                    index,
                    execution,
                    seeds,
                    mutation_id,
                    walk: None,
                },
                plans,
                resume,
            )
            .await;
        }
        Some(WireWalk::MergeProbe) => {
            return merge_probe(
                WirePlanRun {
                    store,
                    parameters,
                    mode,
                    index,
                    execution,
                    seeds,
                    mutation_id,
                    walk: None,
                },
                plans,
            )
            .await;
        }
        other => walk = other,
    }
    crate::plan_wire_guard::validate_wire_plan_execution(
        match mode {
            GqlCanisterExecutionMode::CompositeQuery => {
                gleaph_graph_kernel::plan_exec::GqlExecutionMode::Query
            }
            GqlCanisterExecutionMode::Update => {
                gleaph_graph_kernel::plan_exec::GqlExecutionMode::Update
            }
        },
        plans,
        requires_write_path,
    )
    .map_err(|e| GqlRunError::Plan(e.0))?;

    if requires_write_path && mutation_id.is_none() {
        return Err(GqlRunError::Plan(
            "wire DML execution requires mutation_id".into(),
        ));
    }

    let mutation_target = match &seeds {
        Some(SeedBindingsWire::MutationTarget(target)) => Some(target),
        Some(
            SeedBindingsWire::Relation(_)
            | SeedBindingsWire::Walked(_)
            | SeedBindingsWire::Merging(_),
        )
        | None => None,
    };
    // ADR 0170: which rows of a vertex MERGE across shards other shards matched.
    let merging = match &seeds {
        Some(SeedBindingsWire::Merging(share)) => {
            if !matches!(plans, [plan] if gleaph_gql_integration::write_walk::merges_across(plan.ops()))
            {
                return Err(GqlRunError::Plan(
                    "a MERGE share seeds a vertex MERGE after a read prefix that reads no graph"
                        .into(),
                ));
            }
            Some(share)
        }
        _ => None,
    };
    // ADR 0168: rows other shards' walks of the read prefix finished, to write here.
    let mut walked = match &seeds {
        Some(SeedBindingsWire::Walked(bytes)) => {
            if plans.len() != 1 {
                return Err(GqlRunError::Plan(
                    "walked rows seed a write of one plan".into(),
                ));
            }
            Some(
                gleaph_graph_kernel::walk_wire::decode_walk_rows(bytes)
                    .map_err(GqlRunError::Plan)?,
            )
        }
        _ => None,
    };
    if let Some(target) = mutation_target {
        crate::plan_wire_guard::validate_mutation_target_plan(plans, target)
            .map_err(|e| GqlRunError::Plan(e.0))?;
    }

    let mut last_query_rows = PlanQueryResult::default();
    let mut last_read_row_count: usize = 0;
    let mut last_read_plan_rows: Vec<PlanQueryRow> = Vec::new();
    let mut label_stats_delta = LabelStatsDelta::default();
    let mut emitted_delta_first_seq = None;
    let mut emitted_delta_last_seq = None;
    let mut hot_forward_vertices = Vec::new();
    // ADR 0092: the SEARCH-bearing plan's chain-survivor receipt (last SEARCH wins for
    // multi-plan bundles; each plan execution owns exactly one receipt slot).
    let mut search_chain_receipt = None;
    let mut next_page = None;
    let mut walk_exits = Vec::new();
    let resumes = matches!(walk, Some(WireWalk::Resume(_)));
    if walk.is_some() && (plans.len() != 1 || requires_write_path || (resumes && seeds.is_some())) {
        return Err(GqlRunError::Plan(
            "a walk across shards runs one read plan, and resumed rows replace its seeds".into(),
        ));
    }
    // ADR 0030: the mutation-wide `Release` `effect_ordinal` cursor, carried across every
    // canonical segment so a multi-statement DELETE/REMOVE never re-mints an `EffectId`. Starts past
    // the mutation's `Acquire` ordinals (which occupy `0..unique_claims.len()`).
    let mut next_unique_release_ordinal = execution.unique_claims.len() as u32;

    let (mut seed_rows, mut skip_index, mut complete_prefix_rows) = if let Some(ref s) = seeds {
        let (rows, skip) = seed_initial_rows(store, s)?;
        (rows, skip, s.completes_read_prefix())
    } else {
        (Vec::new(), false, false)
    };
    // Tracks whether the router's seed relation has not yet been consumed by the first read plan.
    // This lets an explicitly empty seed relation (zero rows) still drive the first read plan
    // with skip-leading-scan semantics, while later plans in the bundle fall back to a synthetic
    // empty row as before (empty-hit dispatch, ADR 0034).
    let mut seeds_remaining = seeds.is_some();

    for plan in plans {
        if plan_needs_mutation_executor(plan) {
            // ADR 0029: read phase (with index) binds matched variables; consumes the router's
            // leading-anchor seed rows once, just like a read-only plan would.
            // When the router supplied complete rows for the entire read prefix,
            // skip the read phase entirely and use the seed rows as mutation inputs.
            let _phase_r0 = current_instruction_counter();
            bench_scope!("canonical_read_phase_seed_rows", _scope_read_phase);
            let router_seed =
                (skip_index && !seed_rows.is_empty()).then(|| std::mem::take(&mut seed_rows));
            // An exact input is authoritative even when hydration dropped it. Do not replace a
            // missing/tombstoned target with an ordinary MATCH scan.
            let mut mutation_seed_rows = if let Some(rows) = walked.take() {
                Some(walked_seed_rows(store, &execution, plan, rows)?)
            } else if mutation_target.is_some() && router_seed.is_none() {
                Some(Vec::new())
            } else {
                read_phase_seed_rows(
                    store,
                    plan,
                    parameters,
                    index,
                    &execution,
                    router_seed,
                    complete_prefix_rows,
                )
                .await?
            };
            // ADR 0170: every read-prefix row says whether another shard matched it, and the
            // MERGE creates only the rows none did.
            let merging_tail = merging.map(|share| {
                let mut rows = merge_across::rows_or_one(mutation_seed_rows.take());
                merge_across::mark(&mut rows, share);
                mutation_seed_rows = Some(rows);
                merge_across::skipping_creation_elsewhere(
                    plan.ops()
                        .get(read_prefix_len(plan.ops())..)
                        .unwrap_or_default(),
                )
            });
            let mutation_ops = merging_tail
                .as_deref()
                .unwrap_or_else(|| &plan.ops()[read_prefix_len(plan.ops())..]);
            let target_row_count = if let Some(target) = mutation_target {
                let rows = mutation_seed_rows.as_mut().ok_or_else(|| {
                    GqlRunError::Plan("mutation_target requires a read prefix".into())
                })?;
                if rows.len() > 1
                    || rows.iter().any(|row| {
                        row.vertices.get(&target.variable)
                            != Some(&VertexId::from(target.local_vertex_id))
                    })
                {
                    return Err(GqlRunError::Plan(
                        "mutation_target read prefix changed the fixed vertex".into(),
                    ));
                }
                // Recheck liveness after the read phase, immediately before the no-RPC write
                // segment. Hydration preceded that phase and is not a write-time existence proof.
                if !store.is_vertex_live(VertexId::from(target.local_vertex_id)) {
                    rows.clear();
                }
                Some(rows.len())
            } else {
                None
            };
            bench_scope_end!(_scope_read_phase);
            let _phase_r1 = current_instruction_counter();
            log_wire_phase(
                "run_wire_plans_inner",
                "read_phase_seed_rows",
                _phase_r1.saturating_sub(_phase_r0),
            );
            // ADR 0029: shard-local canonical critical section (no inter-canister call).
            let _phase_m0 = current_instruction_counter();
            let mutation = match mutation_seed_rows {
                None => {
                    // Bare INSERT: run the mutation tail once with no seed rows.
                    apply_canonical_mutation_segment(
                        store,
                        parameters,
                        execution.clone(),
                        CanonicalMutationSegment {
                            mutation_ops,
                            seed_rows: Vec::new(),
                            executed: CanonicalWriteCursors {
                                mutation_id,
                                emitted_delta_first_seq: &mut emitted_delta_first_seq,
                                emitted_delta_last_seq: &mut emitted_delta_last_seq,
                                next_release_ordinal: &mut next_unique_release_ordinal,
                            },
                        },
                    )
                    .await?
                }
                Some(rows) if rows.is_empty() => {
                    // Read prefix produced zero matches; nothing to mutate.
                    PlanMutationBindings::default()
                }
                Some(rows) => {
                    apply_canonical_mutation_segment(
                        store,
                        parameters,
                        execution.clone(),
                        CanonicalMutationSegment {
                            mutation_ops,
                            seed_rows: rows,
                            executed: CanonicalWriteCursors {
                                mutation_id,
                                emitted_delta_first_seq: &mut emitted_delta_first_seq,
                                emitted_delta_last_seq: &mut emitted_delta_last_seq,
                                next_release_ordinal: &mut next_unique_release_ordinal,
                            },
                        },
                    )
                    .await?
                }
            };
            let _phase_m1 = current_instruction_counter();
            log_wire_phase(
                "run_wire_plans_inner",
                "apply_canonical_mutation_segment",
                _phase_m1.saturating_sub(_phase_m0),
            );
            label_stats_delta.merge(mutation.label_stats_delta);
            merge_hot_forward_vertices(&mut hot_forward_vertices, &mutation.hot_forward_vertices);
            record_mutation_procedure_rows(
                materialize,
                &mutation.procedure_rows,
                &mut last_query_rows,
                &mut last_read_row_count,
                &mut last_read_plan_rows,
            );
            if let Some(count) = target_row_count {
                // The scalar handler persists this 0/1 result before any derived-index await.
                last_read_row_count = count;
            }
            skip_index = false;
            seed_rows.clear();
            complete_prefix_rows = false;
            seeds_remaining = false;
        } else {
            // Seeds apply to the first read plan that consumes them; `mem::take` consumes them once.
            // An explicitly empty seed relation must still drive that first plan with skip-leading-
            // scan semantics so aggregate `count(*)` over zero seed rows returns 0 (ADR 0034).
            // After consumption, subsequent plans fall back to a synthetic empty row as before.
            let use_seeds = if seeds_remaining {
                seeds_remaining = false;
                skip_index
            } else {
                skip_index && !seed_rows.is_empty()
            };
            let start = match walk.take() {
                Some(WireWalk::Resume(rows)) => {
                    let (resume, rows, carry) =
                        crate::plan::query::rows_from_wire(store, &execution, plan, rows)?;
                    SeededPlan::resumed(plan.ops(), resume, rows, carry)?
                }
                across => {
                    let start = if use_seeds {
                        SeededPlan::router_seed(plan.ops(), std::mem::take(&mut seed_rows))
                    } else {
                        SeededPlan::plain(plan.ops(), vec![crate::plan::empty_row_for_plan(plan)])
                    };
                    match across {
                        Some(_) => start.walking(plan.ops()),
                        None => start,
                    }
                }
            };
            match materialize {
                TransactionReadMaterialize::Full => {
                    let outcome = execute_plan_query_bindings_with_outcome(
                        store,
                        start,
                        parameters,
                        index,
                        execution.clone(),
                    )
                    .await?;
                    last_query_rows = PlanQueryResult {
                        rows: crate::plan::materialize_plan_rows(
                            store,
                            &crate::element_id_encoding::resolve_or_host_fixture(
                                execution.element_id_encoding_key(),
                            ),
                            execution.element_names(),
                            &outcome.rows,
                        )?,
                    };
                    search_chain_receipt = outcome.search_chain_receipt;
                    next_page = outcome.next_page;
                    walk_exits = outcome.walk_exits;
                }
                TransactionReadMaterialize::LastReadRowCountOnly => {
                    let outcome = execute_plan_query_bindings_with_outcome(
                        store,
                        start,
                        parameters,
                        index,
                        execution.clone(),
                    )
                    .await?;
                    last_read_row_count = outcome.rows.len();
                    search_chain_receipt = outcome.search_chain_receipt;
                    next_page = outcome.next_page;
                    walk_exits = outcome.walk_exits;
                }
                TransactionReadMaterialize::LastReadBindingsOnly => {
                    let outcome = execute_plan_query_bindings_with_outcome(
                        store,
                        start,
                        parameters,
                        index,
                        execution.clone(),
                    )
                    .await?;
                    last_read_row_count = outcome.rows.len();
                    last_read_plan_rows = outcome.rows;
                    search_chain_receipt = outcome.search_chain_receipt;
                    next_page = outcome.next_page;
                    walk_exits = outcome.walk_exits;
                }
            }
        }
    }
    Ok(TransactionBlockRun {
        last_query_rows,
        last_read_row_count,
        last_read_plan_rows,
        label_stats_delta,
        emitted_delta_first_seq,
        emitted_delta_last_seq,
        hot_forward_vertices,
        search_chain_receipt,
        next_page,
        walk_exits,
    })
}

fn replay_wire_plan(
    journal: crate::facade::stable::label_stats_delta::GraphMutationJournalEntry,
) -> Result<WirePlanRunResult, GqlRunError> {
    if !journal.is_completed() {
        return Err(GqlRunError::Plan(format!(
            "mutation {} was already applied locally but did not complete; advance label stats projection instead",
            journal.mutation_id()
        )));
    }
    Ok(WirePlanRunResult {
        row_count: usize::try_from(journal.row_count())
            .map_err(|_| GqlRunError::Plan("journal row count overflows usize".into()))?,
        rows_blob: None,
        hot_forward_vertices: journal
            .hot_forward_vertices()
            .iter()
            .copied()
            .map(LocalVertexId::raw)
            .collect(),
        emitted_delta_first_seq: journal.emitted_delta_first_seq(),
        emitted_delta_last_seq: journal.emitted_delta_last_seq(),
        search_chain_receipt: None,
        next_page: None,
        walk_exits: Vec::new(),
    })
}

/// Run pre-decoded wire plans from the router (no parse/plan on graph).
pub(crate) async fn run_wire_plans_last_read_row_count(
    run: WirePlanRun<'_>,
    plans: &[leaph_gql_planner::PhysicalPlan],
    bundle_requires_write: bool,
    journal: JournalMode,
) -> Result<WirePlanRunResult, GqlRunError> {
    let WirePlanRun {
        store,
        parameters,
        mode,
        index,
        execution,
        seeds,
        mutation_id,
        walk,
    } = run;
    use std::ops::ControlFlow;
    let replay_id = mutation_id.filter(|_| journal.checks_replay());
    let run =
        async {
            if let Some(id) = replay_id
            && let Some(journal) = store.mutation_journal_entry_for_replay(
                id, &gleaph_graph_kernel::plan_exec::GraphMutationRequestIdentityV1::PlanExecution,
            ).map_err(|error| GqlRunError::Plan(error.into()))?
        {
            return replay_wire_plan(journal);
        }
            crate::edge_inline_property_schema::set_execution_resolved_labels(
                execution.resolved_labels.clone(),
            );
            let element_id_key = crate::element_id_encoding::resolve_or_host_fixture(
                execution.element_id_encoding_key(),
            );
            let resolved_labels = execution.resolved_labels.clone();
            let resolved_properties = execution.resolved_properties.clone();
            let _phase_t0 = current_instruction_counter();
            let run_result = run_wire_plans_inner(
                WirePlanRun {
                    store,
                    parameters,
                    mode,
                    index,
                    execution,
                    seeds,
                    mutation_id,
                    walk,
                },
                plans,
                bundle_requires_write,
                TransactionReadMaterialize::LastReadBindingsOnly,
            )
            .await;
            let _phase_t1 = current_instruction_counter();
            log_wire_phase(
                "run_wire_plans_last_read_row_count",
                "run_wire_plans",
                _phase_t1.saturating_sub(_phase_t0),
            );
            if let Some(mutation_id) = mutation_id {
                bench_scope!("canonical_outbox_persist", _scope_outbox_persist);
                persist_pending_to_outbox(store, mutation_id.raw());
            }
            let _phase_t2 = current_instruction_counter();
            log_wire_phase(
                "run_wire_plans_last_read_row_count",
                "outbox_persist",
                _phase_t2.saturating_sub(_phase_t1),
            );
            let run = run_result?;
            if journal.writes_complete()
                && let Some(mutation_id) = mutation_id
            {
                bench_scope!("canonical_journal_commit", _scope_journal_commit);
                store.commit_record_completed_mutation_journal(crate::facade::JournalDelta {
                    mutation_id,
                    row_count: run.last_read_row_count as u64,
                    emitted_delta_first_seq: run.emitted_delta_first_seq,
                    emitted_delta_last_seq: run.emitted_delta_last_seq,
                    hot_forward_vertices: run
                        .hot_forward_vertices
                        .iter()
                        .copied()
                        .map(Into::into)
                        .collect(),
                });
            }
            let _phase_t3 = current_instruction_counter();
            log_wire_phase(
                "run_wire_plans_last_read_row_count",
                "journal_commit",
                _phase_t3.saturating_sub(_phase_t2),
            );
            let rows_blob = if mode == GqlCanisterExecutionMode::CompositeQuery {
                bench_scope!("canonical_result_encode", _scope_result_encode);
                let materialized = PlanQueryResult::try_from_plan_rows(
                    store,
                    &element_id_key,
                    crate::plan::ElementNames::new(
                        resolved_labels.as_ref(),
                        resolved_properties.as_ref(),
                    ),
                    &run.last_read_plan_rows,
                )?;
                let wire = crate::plan::ic_wire_from_plan_query_result(&materialized)
                    .map_err(|e| GqlRunError::Plan(e.to_string()))?;
                Some(
                    wire.encode_blob()
                        .map_err(|e| GqlRunError::Plan(e.to_string()))?,
                )
            } else {
                None
            };
            let _phase_t4 = current_instruction_counter();
            log_wire_phase(
                "run_wire_plans_last_read_row_count",
                "encode_rows",
                _phase_t4.saturating_sub(_phase_t3),
            );
            Ok(WirePlanRunResult {
                row_count: run.last_read_row_count,
                rows_blob,
                hot_forward_vertices: run.hot_forward_vertices,
                emitted_delta_first_seq: run.emitted_delta_first_seq,
                emitted_delta_last_seq: run.emitted_delta_last_seq,
                search_chain_receipt: run.search_chain_receipt,
                next_page: run.next_page,
                walk_exits: crate::plan::query::exits_to_wire(run.walk_exits)?,
            })
        };
    let result = if mode == GqlCanisterExecutionMode::Update {
        store.guard_plan_continuation(replay_id, run).await
    } else {
        Ok(ControlFlow::Continue(run.await))
    };
    // Also clean up when the guard drops a suspended execution on replay or expiry.
    crate::edge_inline_property_schema::clear_execution_resolved_labels();
    match result.map_err(|error| GqlRunError::Plan(error.into()))? {
        ControlFlow::Break(journal) => replay_wire_plan(journal),
        ControlFlow::Continue(result) => result,
    }
}

fn persist_pending_to_outbox(store: &GraphStore, mutation_id: u64) {
    crate::index::text_pending::persist_pending(mutation_id);
    let mut outbox_ops = pending::take_pending_as_outbox();
    outbox_ops.extend(crate::index::vector_pending::take_pending_as_outbox());
    if outbox_ops.is_empty() {
        return;
    }
    store.derived_index_outbox_append(mutation_id, outbox_ops);
    crate::facade::maintenance_timer::arm_if_needed();
}

/// Run a wire-encoded plan bundle from the router (no parse/plan on graph).
///
/// # Errors
///
/// Returns [`GqlRunError::Plan`] when the blob does not decode, the plans do not match
/// `run.mode`, a replayed mutation did not complete, or the rows cannot be encoded; and
/// [`GqlRunError::Query`], [`GqlRunError::Mutation`] or [`GqlRunError::UniquenessViolation`] when
/// execution fails.
pub async fn run_wire_plan_last_read_row_count(
    run: WirePlanRun<'_>,
    plan_blob: &[u8],
) -> Result<WirePlanRunResult, GqlRunError> {
    let WirePlanRun {
        store,
        parameters,
        mode,
        index,
        execution,
        seeds,
        mutation_id,
        walk,
    } = run;
    bench_scope!("canonical_plan_decode", _scope_plan_decode);
    let cached_bundle = crate::index::plan_cache::decode_plan_bundle_cached(plan_blob)
        .map_err(|e| GqlRunError::Plan(e.to_string()))?;
    bench_scope_end!(_scope_plan_decode);
    run_wire_plans_last_read_row_count(
        WirePlanRun {
            store,
            parameters,
            mode,
            index,
            execution,
            seeds,
            mutation_id,
            walk,
        },
        &cached_bundle.plans,
        cached_bundle.requires_write_path,
        JournalMode::CompleteOnly,
    )
    .await
}

/// Run a wire-encoded program (router → graph); skips parser, still plans locally.
///
/// # Errors
///
/// Returns [`GqlRunError::Plan`] when the record's write-path flag disagrees with its program,
/// the program does not match `mode`, or a statement cannot be planned;
/// [`GqlRunError::Parse`] when it has no statement block; and [`GqlRunError::Query`],
/// [`GqlRunError::Mutation`] or [`GqlRunError::UniquenessViolation`] when execution fails.
pub async fn run_program_gql_last_read_row_count(
    store: GraphStore,
    record: &PreparedQueryRecord,
    parameters: &BTreeMap<String, Value>,
    mode: GqlCanisterExecutionMode,
    execution: GqlExecutionContext,
) -> Result<usize, GqlRunError> {
    run_prepared_gql_last_read_row_count(store, record, parameters, None, mode, execution).await
}

/// Prepared counterpart to [`run_adhoc_gql_last_read_row_count`].
pub(crate) async fn run_prepared_gql_last_read_row_count(
    store: GraphStore,
    record: &PreparedQueryRecord,
    parameters: &BTreeMap<String, Value>,
    index: Option<&dyn PropertyIndexLookup>,
    mode: GqlCanisterExecutionMode,
    execution: GqlExecutionContext,
) -> Result<usize, GqlRunError> {
    Ok(run_prepared_gql_transaction(
        store,
        record,
        parameters,
        index,
        mode,
        execution,
        TransactionReadMaterialize::LastReadRowCountOnly,
    )
    .await?
    .last_read_row_count)
}

/// Prepared counterpart to [`run_adhoc_gql_last_read_plan_rows`].
///
/// # Errors
///
/// Returns [`GqlRunError::Plan`] when the record's write-path flag disagrees with its program,
/// the program does not match `mode`, or a statement cannot be planned;
/// [`GqlRunError::Parse`] when it has no statement block; and [`GqlRunError::Query`],
/// [`GqlRunError::Mutation`] or [`GqlRunError::UniquenessViolation`] when execution fails.
pub async fn run_prepared_gql_last_read_plan_rows(
    store: GraphStore,
    record: &PreparedQueryRecord,
    parameters: &BTreeMap<String, Value>,
    index: Option<&dyn PropertyIndexLookup>,
    mode: GqlCanisterExecutionMode,
    execution: GqlExecutionContext,
) -> Result<Vec<PlanQueryRow>, GqlRunError> {
    Ok(run_prepared_gql_transaction(
        store,
        record,
        parameters,
        index,
        mode,
        execution,
        TransactionReadMaterialize::LastReadBindingsOnly,
    )
    .await?
    .last_read_plan_rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gql_execution_context::GqlExecutionContext;
    use gleaph_graph_kernel::plan_exec::SeedRelationWire;
    use gleaph_prepared_runtime::{PreparedQueryRecord, prepare};
    use leaph_gql::Value;
    use leaph_gql_planner::plan::{PhysicalPlan, PlanOp};
    use leaph_gql_planner::wire::encode_block_plans;

    fn compile_prepared(source: &str) -> PreparedQueryRecord {
        prepare(source).expect("compile")
    }

    fn insert_vertex_plan(label: &str) -> PhysicalPlan {
        PhysicalPlan::from_ops(vec![PlanOp::InsertVertex {
            variable: Some("n".into()),
            labels: vec![label.into()],
            properties: vec![],
        }])
    }

    /// Scalar replay: a completed journal entry lets a second call with the same
    /// mutation id return the previously committed row count without re-executing the mutation.
    /// The incomplete journal is omitted for single-message scalar execution, but the complete
    /// journal remains the durable idempotency record.
    #[test]
    fn scalar_completed_journal_replay_returns_count_without_re_executing() {
        let store = GraphStore::new();
        let plan = insert_vertex_plan("ReplayTestVertex");
        let blob = encode_block_plans(std::slice::from_ref(&plan), true).expect("encode plan");
        let params = BTreeMap::new();
        let execution = GqlExecutionContext {
            write_journal: false,
            ..GqlExecutionContext::default()
        };

        let first = pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &params,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution: execution.clone(),
                seeds: None,
                mutation_id: Some(42.into()),
                walk: None,
            },
            &blob,
        ))
        .expect("first scalar mutation");
        assert!(
            store.mutation_journal_entry(42.into()).is_some(),
            "completed journal must be written"
        );
        let journal = store.mutation_journal_entry(42.into()).unwrap();
        assert!(
            journal.is_completed(),
            "scalar journal must be marked complete"
        );
        let initial_vertex_count = GraphStore::new().vertex_count();
        assert!(
            initial_vertex_count > 0,
            "mutation must create at least one vertex"
        );

        use ic_stable_structures::Storable;
        let before = journal.to_bytes().into_owned();

        let second = pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &params,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution,
                seeds: None,
                mutation_id: Some(42.into()),
                walk: None,
            },
            &blob,
        ))
        .expect("replay from completed journal");
        assert_eq!(
            second.row_count, first.row_count,
            "replay must return the same row count"
        );
        // The vertex count must remain unchanged, proving the mutation was not re-executed.
        assert_eq!(
            GraphStore::new().vertex_count(),
            initial_vertex_count,
            "completed-journal replay must not re-execute the mutation"
        );
        assert_eq!(
            store
                .mutation_journal_entry(42.into())
                .unwrap()
                .to_bytes()
                .as_ref(),
            before,
            "completed replay must not rewrite the journal entry"
        );
    }

    #[test]
    fn wire_plan_continuation_observes_terminal_outcome_before_set() {
        use crate::plan::query::{MockPropertyIndex, configure_test_index};
        use gleaph_graph_kernel::{federation::ShardId, index::PostingHit};
        use std::{
            future::Future,
            pin::pin,
            task::{Context, Poll, Waker},
        };
        let store = GraphStore::new();
        configure_test_index(&store);
        let program =
            parser::parse("MATCH (v:ContinuationVertex) SET v.nick = 'old-request' RETURN v.nick")
                .unwrap();
        let block = program
            .transaction_activity
            .as_ref()
            .unwrap()
            .body
            .as_ref()
            .unwrap();
        let mut plan =
            leaph_gql_planner::build_block_plan_with_schema(block, None, &NoSchema).unwrap();
        assert!(matches!(plan.ops()[0], PlanOp::NodeScan { .. }));
        plan.ops_mut()[0] = PlanOp::IndexScan {
            variable: "v".into(),
            property: "age".into(),
            value: ScanValue::Literal(Value::Int64(5)),
            cmp: CmpOp::Eq,
            property_projection: None,
            ordered_by_sort: None,
        };
        let prefix_program = parser::parse("INSERT (:ContinuationVertex {age: 5})").unwrap();
        let prefix = leaph_gql_planner::build_block_plan_with_schema(
            prefix_program
                .transaction_activity
                .as_ref()
                .unwrap()
                .body
                .as_ref()
                .unwrap(),
            None,
            &NoSchema,
        )
        .unwrap();
        let blobs = [
            encode_block_plans(std::slice::from_ref(&plan), true).unwrap(),
            encode_block_plans(&[prefix, plan], true).unwrap(),
        ];
        let parameters = BTreeMap::new();
        let age = crate::test_labels::property_id_for_name("age");
        let _catalog = crate::index::catalog_context::enter_vertex_indexed(&[age]);
        // The no-outcome control proves the same paused read really reaches SET if allowed.
        for (ordinal, (with_prefix, saved_count)) in [
            (false, None),
            (false, Some(0)),
            (false, Some(1)),
            (true, None),
            (true, Some(0)),
            (true, Some(1)),
        ]
        .into_iter()
        .enumerate()
        {
            let target = store
                .insert_vertex_named(
                    ["ContinuationVertex"],
                    [
                        ("age", Value::Int64(5)),
                        ("nick", Value::Text("later-write".into())),
                    ],
                )
                .unwrap();
            let nick = store.property_id("nick").unwrap();
            // Exclude setup postings; only the wire request may populate its own outbox rows.
            drop(pending::take_pending_as_outbox());
            let before_vertices = store.vertex_count();
            let id = MutationId::new(92_000 + ordinal as u64);
            let index = MockPropertyIndex::default();
            index.pause_equal_lookup.set(true);
            index.equal_hits.borrow_mut().push(PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: u32::try_from(u64::from(target)).unwrap(),
            });
            let mut future = pin!(run_wire_plan_last_read_row_count(
                WirePlanRun {
                    store: &store,
                    parameters: &parameters,
                    mode: GqlCanisterExecutionMode::Update,
                    index: Some(&index),
                    execution: GqlExecutionContext::default(),
                    seeds: None,
                    mutation_id: Some(id),
                    walk: None,
                },
                &blobs[usize::from(with_prefix)]
            ));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(
                future.as_mut().poll(&mut cx).is_pending(),
                "the real wire read phase must suspend"
            );
            assert_eq!(index.equal_calls.borrow().len(), 1);
            assert_eq!(
                store.vertex_count(),
                before_vertices + u32::from(with_prefix)
            );
            assert!(
                pending::take_pending_as_outbox().is_empty(),
                "committed prefix postings must be durable before suspension/cancellation"
            );
            let prefix_intents: Vec<_> = store
                .derived_index_outbox_peek(100)
                .into_iter()
                .filter(|(_, entry)| entry.mutation_id == id)
                .collect();
            assert_eq!(!prefix_intents.is_empty(), with_prefix);
            let saved = saved_count.map(|count| {
                store.commit_record_completed_mutation_journal(crate::facade::JournalDelta {
                    mutation_id: id,
                    row_count: count,
                    emitted_delta_first_seq: None,
                    emitted_delta_last_seq: None,
                    hot_forward_vertices: vec![],
                });
                store.mutation_journal_entry(id).unwrap()
            });
            index.pause_equal_lookup.set(false);
            let Poll::Ready(Ok(result)) = future.as_mut().poll(&mut cx) else {
                panic!("resumed wire execution must finish");
            };
            if let Some(saved) = saved {
                assert_eq!(
                    store
                        .derived_index_outbox_peek(100)
                        .into_iter()
                        .filter(|(_, entry)| entry.mutation_id == id)
                        .collect::<Vec<_>>(),
                    prefix_intents,
                    "replay must retain earlier durable intents, not publish them again"
                );
                assert_eq!(result.row_count as u64, saved.row_count());
                assert_eq!(store.mutation_journal_entry(id).as_ref(), Some(&saved));
                assert_eq!(
                    store.vertex_property(target, nick),
                    Some(Value::Text("later-write".into()))
                );
            } else {
                assert_eq!(
                    store.vertex_property(target, nick),
                    Some(Value::Text("old-request".into()))
                );
                assert!(store.mutation_journal_entry(id).unwrap().is_completed());
            }
        }
    }

    fn local_claim(constraint: u16, value: &[u8]) -> UniqueClaimDispatch {
        UniqueClaimDispatch {
            claim_ordinal: 0,
            constraint_id: ConstraintNameId::from_raw(constraint),
            encoded_value: value.to_vec(),
        }
    }

    /// ADR 0030 all-or-nothing acquire preflight: a fully-absent claim set passes, so the
    /// canonical write and the local inserts may proceed together.
    #[test]
    fn preflight_local_unique_claims_accepts_a_clean_set() {
        let store = GraphStore::new();
        let claims = vec![local_claim(60, b"a"), local_claim(60, b"b")];
        assert!(preflight_local_unique_claims(&store, &claims).is_ok());
    }

    /// Two claims in the same mutation collide: rejected before any write, so no partial local state.
    #[test]
    fn preflight_local_unique_claims_rejects_intra_mutation_duplicate() {
        let store = GraphStore::new();
        let claims = vec![local_claim(61, b"dup"), local_claim(61, b"dup")];
        assert!(matches!(
            preflight_local_unique_claims(&store, &claims),
            Err(GqlRunError::UniquenessViolation(_))
        ));
    }

    /// A claim whose value is already owned in the local table is rejected (graph-wide uniqueness).
    #[test]
    fn preflight_local_unique_claims_rejects_value_already_present() {
        let store = GraphStore::new();
        let constraint = ConstraintNameId::from_raw(62);
        store.local_unique_insert(constraint, b"taken".to_vec(), vec![1u8; 8]);
        let claims = vec![local_claim(62, b"taken")];
        assert!(matches!(
            preflight_local_unique_claims(&store, &claims),
            Err(GqlRunError::UniquenessViolation(_))
        ));
    }

    #[test]
    fn emit_unique_acquires_pins_acquire_for_the_created_vertex() {
        let store = GraphStore::new();
        let vid = store
            .insert_vertex_named(["AcqOwner"], Vec::<(&str, Value)>::new())
            .expect("create owner vertex");
        let expected_owner = store
            .path_vertex_element_id(&ElementIdEncodingKey::host_test_fixture(), vid)
            .expect("owner element id")
            .to_bytes()
            .to_vec();

        let claims = vec![UniqueClaimDispatch {
            claim_ordinal: 0,
            constraint_id: ConstraintNameId::from_raw(3),
            encoded_value: b"alice".to_vec(),
        }];
        let bindings = PlanMutationBindings::with_created_vertices_for_test(vec![vid]);

        emit_unique_acquires(
            &store,
            &ElementIdEncodingKey::host_test_fixture(),
            &claims,
            Some(42.into()),
            &bindings,
        );

        let evidence = store
            .unique_acquire_evidence(ClaimId::new(42.into(), 0))
            .expect("Acquire receipt pinned for the claim");
        assert_eq!(evidence.effect_id, EffectId::new(42.into(), 0));
        assert_eq!(
            evidence.owner_element_id, expected_owner,
            "owner element id must be the created vertex's canonical id"
        );
    }

    #[test]
    fn emit_unique_releases_pins_release_per_freed_value() {
        let store = GraphStore::new();
        let owner = vec![7u8; 8];
        let releases = vec![
            crate::plan::PendingUniqueRelease {
                constraint_id: ConstraintNameId::from_raw(3),
                encoded_value: b"alice".to_vec(),
                owner_element_id: owner.clone(),
            },
            crate::plan::PendingUniqueRelease {
                constraint_id: ConstraintNameId::from_raw(4),
                encoded_value: b"alias".to_vec(),
                owner_element_id: owner.clone(),
            },
        ];
        let bindings = PlanMutationBindings::with_released_unique_values_for_test(releases);

        // No Acquire claims in this (release-only) mutation, so the cursor starts at 0.
        let mut next_release_ordinal = 0u32;
        emit_unique_releases(
            &store,
            Some(70.into()),
            &mut next_release_ordinal,
            &bindings,
        );
        assert_eq!(
            next_release_ordinal, 2,
            "cursor advances once per freed value"
        );

        let effects = store.unique_release_effects_page(70.into(), None, 100);
        assert_eq!(effects.len(), 2);
        assert_eq!(effects[0].effect_id, EffectId::new(70.into(), 0));
        assert_eq!(effects[0].op, UniqueEffectOp::Release);
        assert_eq!(effects[0].claim_id, None, "a Release carries no claim_id");
        assert_eq!(effects[0].owner_element_id, owner);
        assert_eq!(effects[0].encoded_value, b"alice");
        assert_eq!(effects[1].effect_id, EffectId::new(70.into(), 1));
        assert_eq!(effects[1].encoded_value, b"alias");
    }

    #[test]
    fn emit_unique_releases_carries_ordinal_cursor_across_segments() {
        // A multi-statement DELETE runs several canonical segments under one mutation_id. The cursor
        // is carried across them, so the second segment's releases never re-mint an EffectId. The
        // cursor is seeded past any Acquire ordinals (here a single acquire occupies ordinal 0).
        let store = GraphStore::new();
        let seg1 = PlanMutationBindings::with_released_unique_values_for_test(vec![
            crate::plan::PendingUniqueRelease {
                constraint_id: ConstraintNameId::from_raw(3),
                encoded_value: b"old-a".to_vec(),
                owner_element_id: vec![1u8; 8],
            },
        ]);
        let seg2 = PlanMutationBindings::with_released_unique_values_for_test(vec![
            crate::plan::PendingUniqueRelease {
                constraint_id: ConstraintNameId::from_raw(3),
                encoded_value: b"old-b".to_vec(),
                owner_element_id: vec![2u8; 8],
            },
        ]);

        // Seed the cursor past one acquire ordinal, then run two segments.
        let mut next_release_ordinal = 1u32;
        emit_unique_releases(&store, Some(71.into()), &mut next_release_ordinal, &seg1);
        emit_unique_releases(&store, Some(71.into()), &mut next_release_ordinal, &seg2);
        assert_eq!(next_release_ordinal, 3);

        let effects = store.unique_release_effects_page(71.into(), None, 100);
        assert_eq!(effects.len(), 2);
        assert_eq!(
            effects[0].effect_id,
            EffectId::new(71.into(), 1),
            "first release skips the acquire ordinal (0)"
        );
        assert_eq!(
            effects[1].effect_id,
            EffectId::new(71.into(), 2),
            "second segment's release continues the cursor instead of restarting"
        );
    }

    #[test]
    #[should_panic(expected = "expected exactly one created vertex")]
    fn emit_unique_acquires_traps_when_owner_is_ambiguous() {
        // The single-element admission gate guarantees exactly one created vertex; a violation here
        // is a contract breach that must trap inside the atomic section, not emit a wrong owner.
        let store = GraphStore::new();
        let claims = vec![UniqueClaimDispatch {
            claim_ordinal: 0,
            constraint_id: ConstraintNameId::from_raw(3),
            encoded_value: b"alice".to_vec(),
        }];
        let bindings = PlanMutationBindings::with_created_vertices_for_test(vec![]);
        emit_unique_acquires(
            &store,
            &ElementIdEncodingKey::host_test_fixture(),
            &claims,
            Some(42.into()),
            &bindings,
        );
    }

    fn with_federation_routing(store: GraphStore) {
        store
            .set_federation_routing(Some(crate::facade::FederationRouting {
                router_canister: candid::Principal::management_canister(),
                index_canister: candid::Principal::management_canister(),
                shard_id: gleaph_graph_kernel::federation::ShardId::new(0),
                vector_canister: None,
                text_targets: Default::default(),
            }))
            .expect("set routing");
    }

    fn drain_repair_journal(store: GraphStore) {
        for (seq, _) in store.repair_journal_peek(usize::MAX) {
            store.repair_journal_remove(seq);
        }
    }

    fn drain_derived_index_outbox(store: GraphStore) {
        for (seq, _) in store.derived_index_outbox_peek(usize::MAX) {
            store.derived_index_outbox_remove(seq);
        }
    }

    #[test]
    fn transaction_gleaph_drain_deferred_maintenance_uses_mutation_path() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        pollster::block_on(run_adhoc_gql_transaction(
            store,
            "START TRANSACTION READ WRITE CALL GLEAPH.DRAIN_DEFERRED_MAINTENANCE() YIELD remaining_queue_len COMMIT",
            &params,
            None,
            GqlCanisterExecutionMode::Update,
            GqlExecutionContext::default(),
            TransactionReadMaterialize::LastReadRowCountOnly,
        ))
        .expect("gleaph drain transaction");
    }

    #[test]
    fn transaction_gleaph_drain_deferred_maintenance_yield_is_returnable() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        let result = pollster::block_on(run_adhoc_gql(
            store,
            "START TRANSACTION READ WRITE CALL GLEAPH.DRAIN_DEFERRED_MAINTENANCE() YIELD remaining_queue_len RETURN remaining_queue_len AS remaining COMMIT",
            &params,
            None,
            GqlCanisterExecutionMode::Update,
            GqlExecutionContext::default(),
        ))
        .expect("gleaph drain transaction");

        assert_eq!(
            result.rows,
            vec![BTreeMap::from([("remaining".into(), Value::Int64(0))])]
        );
    }

    #[test]
    fn update_mode_rejects_read_only_program() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        let err = pollster::block_on(run_adhoc_gql(
            store,
            "MATCH (n:Person) RETURN n",
            &params,
            None,
            GqlCanisterExecutionMode::Update,
            GqlExecutionContext::default(),
        ))
        .expect_err("expected plan error");
        assert!(
            err.to_string().contains("gql_query"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn composite_query_rejects_mutation_program() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        let err = pollster::block_on(run_adhoc_gql(
            store,
            "INSERT (n:Person {age: 1})",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect_err("expected plan error");
        assert!(
            err.to_string().contains("gql_execute"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn adhoc_write_allows_insert_via_update_entrypoint() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        pollster::block_on(run_adhoc_gql(
            store,
            "INSERT (n:TxTest {age: 1})",
            &params,
            None,
            GqlCanisterExecutionMode::Update,
            GqlExecutionContext::default(),
        ))
        .expect("insert");
        let q = pollster::block_on(run_adhoc_gql(
            store,
            "MATCH (n:TxTest) RETURN n.age",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("match");
        assert_eq!(q.rows.len(), 1);
        assert_eq!(q.rows[0].get("n.age"), Some(&Value::Int64(1)));
    }

    #[test]
    fn adhoc_dml_persists_derived_index_work_in_outbox() {
        let store = GraphStore::new();
        with_federation_routing(store);
        drain_repair_journal(store);
        drain_derived_index_outbox(store);

        pollster::block_on(run_adhoc_gql(
            store,
            "INSERT (:AdhocOutbox)",
            &BTreeMap::new(),
            None,
            GqlCanisterExecutionMode::Update,
            GqlExecutionContext::default(),
        ))
        .expect("ad-hoc DML");

        assert!(!store.derived_index_outbox_is_empty());
        assert!(store.repair_journal_is_empty());
        drain_derived_index_outbox(store);
        store.set_federation_routing(None).expect("clear routing");
    }

    // Regression: an inline
    // property-equality predicate on a **non-indexed** property still filters. Without
    // index stats the planner now emits a labeled NodeScan + residual PropertyFilter
    // (instead of an unexecutable IndexScan), so the equality is enforced.
    #[test]
    fn inline_property_equality_filters_without_index() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        for age in [1i64, 2] {
            pollster::block_on(run_adhoc_gql(
                store,
                &format!("INSERT (:FilterProbe {{age: {age}}})"),
                &params,
                None,
                GqlCanisterExecutionMode::Update,
                GqlExecutionContext::default(),
            ))
            .expect("insert probe vertex");
        }

        let q = pollster::block_on(run_adhoc_gql(
            store,
            "MATCH (n:FilterProbe {age: 1}) RETURN n",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("inline-property filtered match");
        assert_eq!(
            q.rows.len(),
            1,
            "inline property equality must filter on a non-indexed property"
        );
    }

    // Regression (defect #2 fixed, WHERE-clause form): same expectation as the inline
    // form, exercised through `WHERE n.age = 1`.
    #[test]
    fn where_property_equality_filters_without_index() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        for age in [1i64, 2] {
            pollster::block_on(run_adhoc_gql(
                store,
                &format!("INSERT (:WhereProbe {{age: {age}}})"),
                &params,
                None,
                GqlCanisterExecutionMode::Update,
                GqlExecutionContext::default(),
            ))
            .expect("insert probe vertex");
        }

        let q = pollster::block_on(run_adhoc_gql(
            store,
            "MATCH (n:WhereProbe) WHERE n.age = 1 RETURN n",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("WHERE-clause filtered match");
        assert_eq!(
            q.rows.len(),
            1,
            "WHERE property equality must filter on a non-indexed property"
        );
    }

    // Helpers for the NEXT edge-endpoint binding regressions below.
    fn plan_block(gql: &str) -> PhysicalPlan {
        use leaph_gql::{parser, type_check::NoSchema};
        use leaph_gql_planner::build_block_plan_with_schema;
        let program = parser::parse(gql).expect("parse");
        let block = program
            .transaction_activity
            .as_ref()
            .expect("transaction")
            .body
            .as_ref()
            .expect("body");
        build_block_plan_with_schema(block, None, &NoSchema).expect("plan block")
    }

    fn insert_two_bind_next_users(store: GraphStore, id1: &str, id2: &str) {
        let params = BTreeMap::new();
        let gql =
            format!("INSERT (:BindNextUser {{id: '{id1}'}}), (:BindNextUser {{id: '{id2}'}})");
        pollster::block_on(run_adhoc_gql(
            store,
            &gql,
            &params,
            None,
            GqlCanisterExecutionMode::Update,
            GqlExecutionContext::default(),
        ))
        .expect("seed users");
    }

    fn assert_one_bind_next_edge(store: GraphStore, expected_src: &str, expected_dst: &str) {
        let params = BTreeMap::new();
        let result = pollster::block_on(run_adhoc_gql(
            store,
            "MATCH (a:BindNextUser)-[e:BIND_NEXT_FOLLOWS]->(b:BindNextUser) RETURN a.id AS aid, b.id AS bid",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("traverse edge");
        assert_eq!(
            result.rows.len(),
            1,
            "exactly one directed edge should connect the two matched users"
        );
        let row = &result.rows[0];
        assert_eq!(
            row.get("aid"),
            Some(&Value::Text(expected_src.into())),
            "source endpoint must be the matched vertex"
        );
        assert_eq!(
            row.get("bid"),
            Some(&Value::Text(expected_dst.into())),
            "destination endpoint must be the matched vertex"
        );
    }

    // Regression (exec defect #2): a MATCH-bound vertex stays bound through RETURN / NEXT
    // so a following INSERT edge can reference it.  The native Graph execution path is
    // exercised here by building a full block plan (the same shape Router produces) and
    // running it through the canonical read-prefix + mutation-tail executor.
    #[test]
    fn block_match_next_insert_edge_keeps_endpoints() {
        let store = GraphStore::new();
        insert_two_bind_next_users(store, "alice", "bob");

        let plan = plan_block(
            "MATCH (a:BindNextUser {id: 'alice'}), (b:BindNextUser {id: 'bob'}) RETURN a NEXT INSERT (a)-[:BIND_NEXT_FOLLOWS]->(b)",
        );
        let params = BTreeMap::new();
        pollster::block_on(execute_dml_plan_async(
            &store,
            &plan,
            &params,
            None,
            GqlExecutionContext::default(),
            None,
        ))
        .expect("MATCH/RETURN/NEXT INSERT edge must preserve endpoint bindings");

        assert_one_bind_next_edge(store, "alice", "bob");
    }

    // Wire-equivalent regression: encode the same block plan as the Router would and run it
    // through the wire replay path.  This proves endpoint identity survives plan encoding,
    // bundle decoding, and the canonical mutation segment.
    #[test]
    fn wire_block_match_next_insert_edge_keeps_endpoints() {
        let store = GraphStore::new();
        insert_two_bind_next_users(store, "alice", "bob");

        let plan = plan_block(
            "MATCH (a:BindNextUser {id: 'alice'}), (b:BindNextUser {id: 'bob'}) RETURN a NEXT INSERT (a)-[:BIND_NEXT_FOLLOWS]->(b)",
        );
        let blob = encode_block_plans(&[plan], true).expect("encode plan");
        let params = BTreeMap::new();
        pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &params,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: None,
                mutation_id: Some(1.into()),
                walk: None,
            },
            &blob,
        ))
        .expect("wire update must preserve endpoint bindings");

        assert_one_bind_next_edge(store, "alice", "bob");
    }

    // Shared-source regression: the same previously matched source vertex can be bound in two
    // separate NEXT INSERT executions without duplicate source creation or endpoint loss.
    #[test]
    fn block_match_next_insert_edge_shares_source() {
        let store = GraphStore::new();
        // Seed alice, bob, and carol.
        let params = BTreeMap::new();
        pollster::block_on(run_adhoc_gql(
            store,
            "INSERT (:BindNextUser {id: 'alice'}), (:BindNextUser {id: 'bob'}), (:BindNextUser {id: 'carol'})",
            &params,
            None,
            GqlCanisterExecutionMode::Update,
            GqlExecutionContext::default(),
        ))
        .expect("seed three users");

        let plan_bob = plan_block(
            "MATCH (a:BindNextUser {id: 'alice'}), (b:BindNextUser {id: 'bob'}) RETURN a NEXT INSERT (a)-[:BIND_NEXT_FOLLOWS]->(b)",
        );
        let plan_carol = plan_block(
            "MATCH (a:BindNextUser {id: 'alice'}), (c:BindNextUser {id: 'carol'}) RETURN a NEXT INSERT (a)-[:BIND_NEXT_FOLLOWS]->(c)",
        );

        for plan in [&plan_bob, &plan_carol] {
            pollster::block_on(execute_dml_plan_async(
                &store,
                plan,
                &params,
                None,
                GqlExecutionContext::default(),
                None,
            ))
            .expect("shared-source NEXT INSERT must preserve endpoint bindings");
        }

        let result = pollster::block_on(run_adhoc_gql(
            store,
            "MATCH (a:BindNextUser {id: 'alice'})-[e:BIND_NEXT_FOLLOWS]->(b:BindNextUser) RETURN b.id AS bid ORDER BY bid",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("traverse shared-source edges");
        assert_eq!(result.rows.len(), 2, "alice should have two outgoing edges");
        assert_eq!(result.rows[0].get("bid"), Some(&Value::Text("bob".into())));
        assert_eq!(
            result.rows[1].get("bid"),
            Some(&Value::Text("carol".into()))
        );
    }

    /// SQL `DELETE` (lowered by `leaph-sql`) takes the label off and deletes only a vertex left
    /// with no label, so a vertex with another label stays in that label's table.
    #[test]
    fn sql_delete_takes_the_label_off_and_deletes_unlabelled_vertices() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        let run = |gql: &str, mode| {
            pollster::block_on(run_adhoc_gql(
                store,
                gql,
                &params,
                None,
                mode,
                GqlExecutionContext::default(),
            ))
            .unwrap_or_else(|err| panic!("{gql}: {err:?}"))
        };
        run(
            "INSERT (:SqlStaff&SqlTemp {name: 'both'}), (:SqlTemp {name: 'temp'})",
            GqlCanisterExecutionMode::Update,
        );
        let program =
            leaph_sql::to_program("DELETE FROM \"SqlTemp\"", &NoSchema).expect("lower DELETE");
        let block = program
            .transaction_activity
            .and_then(|activity| activity.body)
            .expect("statement block");
        pollster::block_on(run_transaction_block(
            &store,
            &block,
            &params,
            None,
            GqlExecutionContext::default(),
            TransactionReadMaterialize::Full,
        ))
        .expect("SQL DELETE");
        let read = GqlCanisterExecutionMode::CompositeQuery;
        assert_eq!(run("MATCH (n:SqlTemp) RETURN n", read).rows.len(), 0);
        assert_eq!(run("MATCH (n:SqlStaff) RETURN n", read).rows.len(), 1);
        assert_eq!(run("MATCH (n) RETURN n", read).rows.len(), 1);
    }

    /// A declared edge label reads as a SQL table (lowered by `leaph-sql`), whose `src` and
    /// `dst` are the element ids of its endpoints, so it joins to their tables.
    #[test]
    fn sql_edge_table_joins_its_endpoints_by_id() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        let run = |gql: &str| {
            pollster::block_on(run_adhoc_gql(
                store,
                gql,
                &params,
                None,
                GqlCanisterExecutionMode::Update,
                GqlExecutionContext::default(),
            ))
            .unwrap_or_else(|err| panic!("{gql}: {err:?}"))
        };
        run(
            "INSERT (:SqlP {name: 'ann'})-[:SqlLives {since: 2020}]->(:SqlC {name: 'Tokyo'}), \
             (:SqlP {name: 'bob'})-[:SqlLives {since: 2024}]->(:SqlC {name: 'Nara'})",
        );
        let program = parser::parse(
            "CREATE GRAPH TYPE t { NODE SqlP LABEL SqlP { name STRING }, \
             NODE SqlC LABEL SqlC { name STRING }, \
             (:SqlP)-[:SqlLives { since INT64 }]->(:SqlC) }",
        )
        .expect("graph type");
        let Statement::CreateGraphType(create) = &program
            .transaction_activity
            .as_ref()
            .and_then(|activity| activity.body.as_ref())
            .expect("body")
            .first
        else {
            panic!("CREATE GRAPH TYPE");
        };
        let schema = leaph_gql::type_check::GraphTypePropertySchema::try_from_definition(
            create.nested_definition().expect("definition"),
        )
        .expect("schema");
        let program = leaph_sql::to_program(
            "SELECT p.name, c.name AS city, l.since FROM sqllives l \
             JOIN sqlp p ON p.id = l.src JOIN sqlc c ON c.id = l.dst WHERE l.since > 2021",
            &schema,
        )
        .expect("lower");
        let block = program
            .transaction_activity
            .and_then(|activity| activity.body)
            .expect("statement block");
        let result = pollster::block_on(run_transaction_block(
            &store,
            &block,
            &params,
            None,
            GqlExecutionContext::default(),
            TransactionReadMaterialize::Full,
        ))
        .expect("SQL SELECT");
        assert_eq!(
            result.last_query_rows.rows.len(),
            1,
            "{:?}",
            result.last_query_rows.rows
        );
        let row = &result.last_query_rows.rows[0];
        assert_eq!(row.get("name"), Some(&Value::Text("bob".into())));
        assert_eq!(row.get("city"), Some(&Value::Text("Nara".into())));
        assert_eq!(row.get("since"), Some(&Value::Int64(2024)));
    }

    /// `DIFFERENT EDGES` and `TRAIL` (the planner's `DistinctEdges`) never bind one edge twice,
    /// also when an undirected or variable-length walk comes back over it; the write tail of a
    /// statement sees only the rows the check kept.
    #[test]
    fn different_edges_never_bind_one_edge_twice() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        let run = |gql: &str| {
            let mode = if gql.contains("INSERT") || gql.contains(" SET ") {
                GqlCanisterExecutionMode::Update
            } else {
                GqlCanisterExecutionMode::CompositeQuery
            };
            pollster::block_on(run_adhoc_gql(
                store,
                gql,
                &params,
                None,
                mode,
                GqlExecutionContext::default(),
            ))
            .unwrap_or_else(|err| panic!("{gql}: {err:?}"))
            .rows
            .len()
        };
        run("INSERT (:DeA {name: 'a'})-[:DeK]->(:DeB {name: 'b'})");
        // Walking the one edge there and back binds it to both `r` and `s`.
        assert_eq!(run("MATCH (x)-[r:DeK]-(y)-[s:DeK]-(z) RETURN x"), 2);
        assert_eq!(
            run("MATCH DIFFERENT EDGES (x)-[r:DeK]-(y)-[s:DeK]-(z) RETURN x"),
            0
        );
        assert_eq!(run("MATCH TRAIL (x)-[r:DeK]-(y)-[s:DeK]-(z) RETURN x"), 0);
        // A variable-length group shares the edge with the single edge before it.
        assert_eq!(
            run("MATCH (x:DeA)-[r:DeK]-(y)-[s:DeK]-{1,2}(z) RETURN x"),
            1
        );
        assert_eq!(
            run("MATCH DIFFERENT EDGES (x:DeA)-[r:DeK]-(y)-[s:DeK]-{1,2}(z) RETURN x"),
            0
        );
        assert_eq!(
            run("MATCH DIFFERENT EDGES (x:DeA)-[r:DeK]-{1,3}(y) RETURN x"),
            1
        );
        // The write tail runs only for the rows the check kept.
        run("MATCH DIFFERENT EDGES (x:DeA)-[r:DeK]-(y)-[s:DeK]-(z) SET x.hit = TRUE");
        assert_eq!(run("MATCH (x:DeA) FILTER x.hit IS NULL RETURN x"), 1);
        run("MATCH (x:DeA)-[r:DeK]-(y)-[s:DeK]-(z) SET x.hit = TRUE");
        assert_eq!(run("MATCH (x:DeA) FILTER x.hit = TRUE RETURN x"), 1);
    }

    /// `MERGE` reads its pattern on each row from the store as the rows before it left it: a
    /// pattern an earlier row created is matched, not created again; `ON CREATE` and `ON MATCH`
    /// run on the rows they name; an edge between bound endpoints is created once.
    #[test]
    fn merge_creates_each_pattern_once() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        let run = |gql: &str| {
            let mode = if gql.contains("MERGE") || gql.contains("INSERT") {
                GqlCanisterExecutionMode::Update
            } else {
                GqlCanisterExecutionMode::CompositeQuery
            };
            pollster::block_on(run_adhoc_gql(
                store,
                gql,
                &params,
                None,
                mode,
                GqlExecutionContext::default(),
            ))
            .unwrap_or_else(|err| panic!("{gql}: {err:?}"))
            .rows
            .len()
        };
        run("FOR x IN ['a', 'b', 'a'] MERGE (n:Mp {name: x}) \
             ON CREATE SET n.created = TRUE ON MATCH SET n.matched = TRUE");
        assert_eq!(run("MATCH (n:Mp) RETURN n"), 2);
        assert_eq!(run("MATCH (n:Mp) FILTER n.created = TRUE RETURN n"), 2);
        assert_eq!(
            run("MATCH (n:Mp {name: 'a'}) FILTER n.matched = TRUE RETURN n"),
            1
        );
        assert_eq!(
            run("MATCH (n:Mp {name: 'b'}) FILTER n.matched IS NULL RETURN n"),
            1
        );
        // Both rows bind the same endpoints: the second finds the edge the first made.
        run(
            "MATCH (a:Mp {name: 'a'}), (b:Mp {name: 'b'}) FOR x IN [1, 2] \
             MERGE (a)-[r:MpK]->(b) ON CREATE SET r.n = x ON MATCH SET r.again = x",
        );
        assert_eq!(run("MATCH (a)-[r:MpK]->(b) RETURN r"), 1);
        assert_eq!(
            run("MATCH (a)-[r:MpK]->(b) FILTER r.n = 1 AND r.again = 2 RETURN r"),
            1
        );
        // A pattern already there is not created again.
        run("MERGE (n:Mp {name: 'b'})");
        assert_eq!(run("MATCH (n:Mp) RETURN n"), 2);
    }

    /// `SET v += map` sets the properties the map names and keeps the others, whether the map is
    /// a literal or a parameter.
    #[test]
    fn merging_properties_keeps_the_others() {
        let store = GraphStore::new();
        let mut params = BTreeMap::new();
        params.insert(
            "p".to_owned(),
            Value::Record(vec![
                ("b".to_owned(), Value::Int64(3)),
                ("c".to_owned(), Value::Int64(4)),
            ]),
        );
        let run = |gql: &str| {
            let mode = if gql.contains("INSERT") || gql.contains("SET") {
                GqlCanisterExecutionMode::Update
            } else {
                GqlCanisterExecutionMode::CompositeQuery
            };
            pollster::block_on(run_adhoc_gql(
                store,
                gql,
                &params,
                None,
                mode,
                GqlExecutionContext::default(),
            ))
            .unwrap_or_else(|err| panic!("{gql}: {err:?}"))
            .rows
            .len()
        };
        run("INSERT (:Pm {a: 1, b: 2})");
        run("MATCH (n:Pm) SET n += $p");
        assert_eq!(
            run("MATCH (n:Pm) FILTER n.a = 1 AND n.b = 3 AND n.c = 4 RETURN n"),
            1
        );
        run("MATCH (n:Pm) SET n += {d: 5}");
        assert_eq!(
            run("MATCH (n:Pm) FILTER n.a = 1 AND n.b = 3 AND n.d = 5 RETURN n"),
            1
        );
    }

    /// List comprehensions and list predicates bind their element in their body only, and the
    /// predicates follow three-valued logic.
    #[test]
    fn list_comprehensions_and_predicates_evaluate() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        let run = |gql: &str| {
            let mode = if gql.contains("INSERT") {
                GqlCanisterExecutionMode::Update
            } else {
                GqlCanisterExecutionMode::CompositeQuery
            };
            pollster::block_on(run_adhoc_gql(
                store,
                gql,
                &params,
                None,
                mode,
                GqlExecutionContext::default(),
            ))
            .unwrap_or_else(|err| panic!("{gql}: {err:?}"))
            .rows
        };
        let value = |gql: &str| {
            let rows = run(gql);
            let [row] = rows.as_slice() else {
                panic!("{gql}: one row expected, got {rows:?}");
            };
            row.get("v")
                .cloned()
                .unwrap_or_else(|| panic!("{gql}: no column v"))
        };
        let ints = |items: &[i64]| Value::List(items.iter().copied().map(Value::Int64).collect());
        assert_eq!(
            value("RETURN [x IN [1, 2, 3] WHERE x > 1 | x * 10] AS v"),
            ints(&[20, 30])
        );
        assert_eq!(
            value("RETURN [x IN [1, 2, 3] | x + 1] AS v"),
            ints(&[2, 3, 4])
        );
        assert_eq!(
            value("RETURN [x IN [1, 2, 3] WHERE x <> 2] AS v"),
            ints(&[1, 3])
        );
        assert_eq!(value("RETURN [x IN NULL | x] AS v"), Value::Null);
        // The element hides a row variable of the same name in the body only.
        assert_eq!(
            value("LET x = 5 RETURN [x IN [1, 2] | x] AS v"),
            ints(&[1, 2])
        );
        for (query, expected) in [
            (
                "RETURN all(x IN [1, 2] WHERE x > 0) AS v",
                Value::Bool(true),
            ),
            ("RETURN all(x IN [1, NULL] WHERE x > 0) AS v", Value::Null),
            (
                "RETURN all(x IN [0, NULL] WHERE x > 0) AS v",
                Value::Bool(false),
            ),
            ("RETURN any(x IN [0, NULL] WHERE x > 0) AS v", Value::Null),
            (
                "RETURN any(x IN [1, NULL] WHERE x > 0) AS v",
                Value::Bool(true),
            ),
            (
                "RETURN none(x IN [0, -1] WHERE x > 0) AS v",
                Value::Bool(true),
            ),
            (
                "RETURN none(x IN [1, 0] WHERE x > 0) AS v",
                Value::Bool(false),
            ),
            (
                "RETURN single(x IN [1, 0] WHERE x > 0) AS v",
                Value::Bool(true),
            ),
            (
                "RETURN single(x IN [1, 2] WHERE x > 0) AS v",
                Value::Bool(false),
            ),
            (
                "RETURN single(x IN [1, NULL] WHERE x > 0) AS v",
                Value::Null,
            ),
            ("RETURN all(x IN [] WHERE x > 0) AS v", Value::Bool(true)),
            ("RETURN any(x IN [] WHERE x > 0) AS v", Value::Bool(false)),
        ] {
            assert_eq!(value(query), expected, "{query}");
        }
        assert_eq!(
            value("RETURN reduce(acc = 0, x IN [1, 2, 3] | acc + x) AS v"),
            Value::Int64(6)
        );
        assert_eq!(
            value("RETURN reduce(s = '', x IN ['a', 'b'] | s || x) AS v"),
            Value::Text("ab".into())
        );
        assert_eq!(
            value("RETURN reduce(acc = 1, x IN NULL | acc + x) AS v"),
            Value::Null
        );
        assert_eq!(
            value("LET acc = 100 RETURN reduce(acc = 0, x IN [1, 2] | acc + x) + acc AS v"),
            Value::Int64(103)
        );
        run("INSERT (:Lw {l: [x IN [1, 2] | x * 3]})");
        assert_eq!(value("MATCH (n:Lw) RETURN n.l AS v"), ints(&[3, 6]));
        // Over properties of matched vertices, in a filter and a projection.
        run("INSERT (:Lc {name: 'a', scores: [1, 5, 9]}), (:Lc {name: 'b', scores: [2, 3]})");
        assert_eq!(
            run("MATCH (n:Lc) FILTER any(s IN n.scores WHERE s > 4) RETURN n.name AS name").len(),
            1
        );
        assert_eq!(
            value("MATCH (n:Lc {name: 'b'}) RETURN [s IN n.scores | s * n.scores[0]] AS v"),
            ints(&[4, 6])
        );
    }

    /// Cypher's string and list functions, on values, on bound elements and in written values.
    #[test]
    fn cypher_string_and_list_functions_evaluate() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        // The Router's table for a plan that calls `keys` or `properties`: every property.
        let properties = gleaph_graph_kernel::plan_exec::ResolvedPropertyTable {
            properties: ["name", "age", "w", "l", "s"]
                .into_iter()
                .map(|name| gleaph_graph_kernel::plan_exec::ResolvedProperty {
                    name: name.to_owned(),
                    id: crate::test_labels::property_id_for_name(name),
                })
                .collect(),
            declared_numbers: vec![],
        };
        let run = |gql: &str| {
            let context = GqlExecutionContext {
                resolved_properties: Some(
                    gleaph_graph_kernel::name_index::PropertyIndex::try_from(properties.clone())
                        .expect("properties"),
                ),
                ..GqlExecutionContext::default()
            };
            let mode = if gql.contains("INSERT") || gql.contains("SET") {
                GqlCanisterExecutionMode::Update
            } else {
                GqlCanisterExecutionMode::CompositeQuery
            };
            pollster::block_on(run_adhoc_gql(store, gql, &params, None, mode, context))
                .map(|outcome| outcome.rows)
        };
        let value = |gql: &str| {
            let rows = run(gql).unwrap_or_else(|err| panic!("{gql}: {err:?}"));
            let [row] = rows.as_slice() else {
                panic!("{gql}: one row expected, got {rows:?}");
            };
            row.get("v")
                .cloned()
                .unwrap_or_else(|| panic!("{gql}: no column v"))
        };
        let text = |s: &str| Value::Text(s.to_owned());
        let texts = |items: &[&str]| Value::List(items.iter().map(|s| text(s)).collect());
        let ints = |items: &[i64]| Value::List(items.iter().copied().map(Value::Int64).collect());
        for (query, expected) in [
            ("RETURN replace('banana', 'an', 'o') AS v", text("booa")),
            ("RETURN split('a,b,c', ',') AS v", texts(&["a", "b", "c"])),
            ("RETURN substring('hello', 1, 3) AS v", text("ell")),
            ("RETURN substring('hello', 2) AS v", text("llo")),
            ("RETURN reverse('abc') AS v", text("cba")),
            ("RETURN reverse([1, 2, 3]) AS v", ints(&[3, 2, 1])),
            ("RETURN range(1, 5, 2) AS v", ints(&[1, 3, 5])),
            ("RETURN head([4, 5]) AS v", Value::Int64(4)),
            ("RETURN last([4, 5]) AS v", Value::Int64(5)),
            ("RETURN head([]) AS v", Value::Null),
            ("RETURN tail([4, 5, 6]) AS v", ints(&[5, 6])),
            ("RETURN replace(NULL, 'a', 'b') AS v", Value::Null),
            (
                "RETURN [x IN range(1, 4) WHERE mod(x, 2) = 0 | x * 10] AS v",
                ints(&[20, 40]),
            ),
        ] {
            assert_eq!(value(query), expected, "{query}");
        }
        assert!(run("RETURN range(1, 3, 0) AS v").is_err());
        assert!(run("RETURN substring('abc', -1) AS v").is_err());

        // Elements: keys and properties read the stored properties.
        run("INSERT (:Fp {name: 'a', age: 3})-[:Fk {w: 1}]->(:Fp {name: 'b'})").unwrap();
        let keys = value("MATCH (n:Fp {name: 'a'}) RETURN keys(n) AS v");
        let Value::List(mut keys) = keys else {
            panic!("keys(n) is a list, got {keys:?}");
        };
        keys.sort_by_key(|key| format!("{key:?}"));
        assert_eq!(keys, [text("age"), text("name")]);
        assert_eq!(
            value("MATCH (n:Fp {name: 'b'}) RETURN properties(n).name AS v"),
            text("b")
        );
        assert_eq!(
            value("MATCH (:Fp)-[e:Fk]->(:Fp) RETURN keys(e) AS v"),
            texts(&["w"])
        );
        assert_eq!(value("RETURN keys({x: 1, y: 2}) AS v"), texts(&["x", "y"]));

        // Written values: alone, and reading the row.
        run("INSERT (:Fw {l: tail([1, 2, 3]), s: reverse('ab')})").unwrap();
        assert_eq!(value("MATCH (n:Fw) RETURN n.l AS v"), ints(&[2, 3]));
        assert_eq!(value("MATCH (n:Fw) RETURN n.s AS v"), text("ba"));
        run("MATCH (n:Fw) SET n.s = replace(n.s, 'b', 'c')").unwrap();
        assert_eq!(value("MATCH (n:Fw) RETURN n.s AS v"), text("ca"));
    }

    /// A write after independent groups runs on the joined rows: `FOR` before an unrelated
    /// `MATCH`, and two unrelated `MATCH`es, both reach the write with every variable bound.
    #[test]
    fn writes_after_independent_groups_see_every_group() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        let run = |gql: &str| {
            let mode = if gql.contains("INSERT") || gql.contains("MERGE") {
                GqlCanisterExecutionMode::Update
            } else {
                GqlCanisterExecutionMode::CompositeQuery
            };
            pollster::block_on(run_adhoc_gql(
                store,
                gql,
                &params,
                None,
                mode,
                GqlExecutionContext::default(),
            ))
            .unwrap_or_else(|err| panic!("{gql}: {err:?}"))
            .rows
            .len()
        };
        run("INSERT (:Ig {name: 'a'}), (:Ih {name: 'b'})");
        run("FOR x IN [1, 2] MATCH (a:Ig), (b:Ih) INSERT (a)-[:IgK {x: x}]->(b)");
        assert_eq!(run("MATCH (a:Ig)-[r:IgK]->(b:Ih) RETURN r"), 2);
        run("MATCH (a:Ig) MATCH (b:Ih) INSERT (a)-[:IgL]->(b)");
        assert_eq!(run("MATCH (a:Ig)-[r:IgL]->(b:Ih) RETURN r"), 1);
        run("FOR x IN [1, 2] MATCH (a:Ig), (b:Ih) MERGE (a)-[r:IgM]->(b) ON MATCH SET r.again = x");
        assert_eq!(run("MATCH (a)-[r:IgM]->(b) FILTER r.again = 2 RETURN r"), 1);
    }

    /// An `INSERT` of many rows holds its anonymous edges back to write them together: the
    /// statement's later parts and the statements after it still find each of them.
    #[test]
    fn edges_inserted_per_row_are_there_for_whatever_reads_them_next() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        let run = |gql: &str| {
            let mode = if gql.contains("INSERT") {
                GqlCanisterExecutionMode::Update
            } else {
                GqlCanisterExecutionMode::CompositeQuery
            };
            pollster::block_on(run_adhoc_gql(
                store,
                gql,
                &params,
                None,
                mode,
                GqlExecutionContext::default(),
            ))
            .unwrap_or_else(|err| panic!("{gql}: {err:?}"))
            .rows
            .len()
        };
        let numbers = (0..12)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        run("INSERT (:HeA), (:HeB)");
        // More rows than are written at once, with vertices made along the way.
        run(&format!(
            "FOR x IN [{numbers}] FOR y IN [{numbers}] MATCH (a:HeA) \
             INSERT (a)-[:HeMany]->(:HeLeaf {{x: x, y: y}})"
        ));
        assert_eq!(run("MATCH (:HeA)-[r:HeMany]->(l:HeLeaf) RETURN r"), 144);
        assert_eq!(
            run("MATCH (:HeA)-[r:HeMany]->(l:HeLeaf {x: 7, y: 11}) RETURN r"),
            1
        );
        // `MERGE` finds the edge its own row inserted.
        run(
            "FOR x IN [1, 2] MATCH (a:HeA), (b:HeB) INSERT (a)-[:HeM]->(b) \
             MERGE (a)-[r:HeM]->(b) ON CREATE SET r.made = TRUE ON MATCH SET r.found = x",
        );
        assert_eq!(run("MATCH (:HeA)-[r:HeM]->(:HeB) RETURN r"), 2);
        assert_eq!(
            run("MATCH (:HeA)-[r:HeM]->(:HeB) FILTER r.made = TRUE RETURN r"),
            0
        );
        assert_eq!(
            run("MATCH (:HeA)-[r:HeM]->(:HeB) FILTER r.found = 2 RETURN r"),
            2
        );
        // A named edge keeps its place among anonymous ones, in every direction.
        run("FOR x IN [1, 2, 3] MATCH (a:HeA), (b:HeB) \
             INSERT (a)-[:HeN]->(b), (b)<-[r:HeN]-(a), (a)~[:HeN]~(b), (b)-[:HeN]->(a) \
             SET r.x = x");
        assert_eq!(run("MATCH (:HeA)-[r:HeN]->(:HeB) RETURN r"), 6);
        assert_eq!(
            run("MATCH (:HeA)-[r:HeN]->(:HeB) FILTER r.x IS NOT NULL RETURN r"),
            3
        );
        assert_eq!(run("MATCH (:HeA)~[r:HeN]~(:HeB) RETURN r"), 3);
        assert_eq!(run("MATCH (:HeB)-[r:HeN]->(:HeA) RETURN r"), 3);
        // Deleting a vertex takes the edge its row inserted along.
        run("MATCH (a:HeA), (l:HeLeaf {x: 3}) INSERT (a)-[:HeD]->(l) DETACH DELETE l");
        assert_eq!(run("MATCH (l:HeLeaf) RETURN l"), 132);
        assert_eq!(run("MATCH (:HeA)-[r:HeD]->(l) RETURN r"), 0);
        assert_eq!(run("MATCH (:HeA)-[r:HeMany]->(l) RETURN r"), 132);
    }

    /// SQL writes to an edge table (lowered by `leaph-sql`): `INSERT` names each endpoint by its
    /// label's key or by its id, fails as a whole when a value names no vertex, and `UPDATE`
    /// and `DELETE` change the edges a property filter picks.
    #[test]
    fn sql_labels_come_and_go_with_their_columns() {
        let store = GraphStore::new();
        let mut params = BTreeMap::new();
        let gql = |gql: &str, mode: GqlCanisterExecutionMode| {
            pollster::block_on(run_adhoc_gql(
                store,
                gql,
                &BTreeMap::new(),
                None,
                mode,
                GqlExecutionContext::default(),
            ))
            .unwrap_or_else(|err| panic!("{gql}: {err:?}"))
        };
        let query = |query: &str| gql(query, GqlCanisterExecutionMode::CompositeQuery).rows;
        gql(
            "INSERT (:SqlP {name: 'ann'}), (:SqlP {name: 'bob'})",
            GqlCanisterExecutionMode::Update,
        );
        let program = parser::parse(
            "CREATE GRAPH TYPE t { NODE SqlP LABEL SqlP { name STRING }, \
             NODE SqlE LABEL SqlE { name STRING, salary INT64 } }",
        )
        .expect("graph type");
        let Statement::CreateGraphType(create) = &program
            .transaction_activity
            .as_ref()
            .and_then(|activity| activity.body.as_ref())
            .expect("body")
            .first
        else {
            panic!("CREATE GRAPH TYPE");
        };
        let schema = leaph_gql::type_check::GraphTypePropertySchema::try_from_definition(
            create.nested_definition().expect("definition"),
        )
        .expect("schema");
        let sql = |sql: &str, params: &BTreeMap<String, Value>| {
            let block = leaph_sql::to_program(sql, &schema)
                .unwrap_or_else(|err| panic!("{sql}: {err}"))
                .transaction_activity
                .and_then(|activity| activity.body)
                .expect("statement block");
            pollster::block_on(run_transaction_block(
                &store,
                &block,
                params,
                None,
                GqlExecutionContext::default(),
                TransactionReadMaterialize::Full,
            ))
        };
        let ann = sql("SELECT id FROM sqlp WHERE name = 'ann'", &params)
            .expect("ann's id")
            .last_query_rows
            .rows[0]
            .get("id")
            .cloned()
            .expect("id");
        params.insert("ann".to_owned(), ann);
        // A row with an `id` adds the label to that vertex.
        sql("INSERT INTO sqle (id, salary) VALUES ($ann, 100)", &params).expect("add label");
        let rows = sql("SELECT name, salary FROM sqle", &params)
            .expect("read")
            .last_query_rows
            .rows;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].get("name"), Some(&Value::Text("ann".into())));
        assert_eq!(rows[0].get("salary"), Some(&Value::Int64(100)));
        assert!(
            sql("INSERT INTO sqle (id, salary) VALUES ($ann, 200)", &params).is_err(),
            "a vertex that already has the label is refused"
        );
        assert!(
            sql("INSERT INTO sqle (id) VALUES ('nobody')", &params).is_err(),
            "an id that names no vertex is refused"
        );
        // Values read the row as it was before the statement.
        sql(
            "UPDATE sqle SET salary = salary + 1, name = name || '!'",
            &params,
        )
        .expect("update from the row");
        let rows = sql("SELECT name, salary FROM sqle", &params)
            .expect("read")
            .last_query_rows
            .rows;
        assert_eq!(rows[0].get("name"), Some(&Value::Text("ann!".into())));
        assert_eq!(rows[0].get("salary"), Some(&Value::Int64(101)));
        // Taking the label off clears its own column and keeps the one `SqlP` declares too.
        sql("DELETE FROM sqle", &params).expect("take the label off");
        let rows = query("MATCH (v:SqlP) RETURN v.name AS name, v.salary AS salary ORDER BY name");
        let read: Vec<_> = rows
            .iter()
            .map(|row| (row.get("name"), row.get("salary")))
            .collect();
        assert_eq!(
            read,
            vec![
                (Some(&Value::Text("ann!".into())), Some(&Value::Null)),
                (Some(&Value::Text("bob".into())), Some(&Value::Null)),
            ]
        );
        assert!(query("MATCH (v:SqlE) RETURN v").is_empty());
    }

    #[test]
    fn label_expressions_select_vertices() {
        let store = GraphStore::new();
        let run = |gql: &str, mode| {
            pollster::block_on(run_adhoc_gql(
                store,
                gql,
                &BTreeMap::new(),
                None,
                mode,
                GqlExecutionContext::default(),
            ))
            .unwrap_or_else(|err| panic!("{gql}: {err:?}"))
        };
        run(
            "INSERT (:LxA), (:LxA), (:LxC), (:LxA&LxC)",
            GqlCanisterExecutionMode::Update,
        );
        for (query, count) in [
            ("MATCH (a:LxA&LxC) RETURN a", 1),
            ("MATCH (a:LxA|LxC) RETURN a", 4),
            ("MATCH (a:LxA&!LxC) RETURN a", 2),
        ] {
            let rows = run(query, GqlCanisterExecutionMode::CompositeQuery).rows;
            assert_eq!(rows.len(), count, "{query}");
        }
    }

    /// A vertex or edge returned whole is named from the Router's tables, which list every label
    /// and property for such a plan: its labels and property names, not their numbers.
    #[test]
    fn whole_elements_are_named_from_the_router_tables() {
        use crate::test_labels::{edge_label_id_for_name, vertex_label_id_for_name};
        use gleaph_graph_kernel::plan_exec::{
            ResolvedEdgeLabel, ResolvedLabelTable, ResolvedProperty, ResolvedPropertyTable,
            ResolvedVertexLabel,
        };
        let store = GraphStore::new();
        let execution = GqlExecutionContext {
            resolved_labels: Some(
                gleaph_graph_kernel::name_index::LabelIndex::try_from(ResolvedLabelTable {
                    vertex: vec![ResolvedVertexLabel {
                        name: "Wn".to_owned(),
                        id: vertex_label_id_for_name("Wn"),
                    }],
                    edge: vec![ResolvedEdgeLabel::new(
                        "Wk",
                        edge_label_id_for_name("Wk"),
                        gleaph_graph_kernel::entry::EdgeInlinePropertyProfile::no_inline_property(),
                    )],
                })
                .expect("labels"),
            ),
            resolved_properties: Some(
                gleaph_graph_kernel::name_index::PropertyIndex::try_from(ResolvedPropertyTable {
                    properties: ["name", "w"]
                        .into_iter()
                        .map(|name| ResolvedProperty {
                            name: name.to_owned(),
                            id: crate::test_labels::property_id_for_name(name),
                        })
                        .collect(),
                    declared_numbers: vec![],
                })
                .expect("properties"),
            ),
            ..GqlExecutionContext::default()
        };
        let run = |gql: &str, mode| {
            pollster::block_on(run_adhoc_gql(
                store,
                gql,
                &BTreeMap::new(),
                None,
                mode,
                execution.clone(),
            ))
            .unwrap_or_else(|err| panic!("{gql}: {err:?}"))
            .rows
        };
        run(
            "INSERT (:Wn {name: 'a'})-[:Wk {w: 1}]->(:Wn {name: 'b'})",
            GqlCanisterExecutionMode::Update,
        );
        let field = |record: &Value, name: &str| -> Value {
            let Value::Record(fields) = record else {
                panic!("a record, got {record:?}");
            };
            fields
                .iter()
                .find_map(|(field, value)| (field == name).then(|| value.clone()))
                .unwrap_or_else(|| panic!("no field {name} in {record:?}"))
        };
        let rows = run(
            "MATCH (n:Wn {name: 'a'})-[e:Wk]->() RETURN n, e",
            GqlCanisterExecutionMode::CompositeQuery,
        );
        let [row] = rows.as_slice() else {
            panic!("one row, got {rows:?}");
        };
        let vertex = row.get("n").expect("n");
        assert_eq!(
            field(vertex, "labels"),
            Value::List(vec![Value::Text("Wn".into())])
        );
        assert_eq!(
            field(vertex, "properties"),
            Value::Record(vec![("name".into(), Value::Text("a".into()))])
        );
        let edge = row.get("e").expect("e");
        assert_eq!(field(edge, "label"), Value::Text("Wk".into()));
        assert_eq!(
            field(edge, "properties"),
            Value::Record(vec![("w".into(), Value::Int64(1))])
        );
    }

    #[test]
    fn edge_endpoint_labels_are_enforced() {
        use crate::test_labels::{edge_label_id_for_name, vertex_label_id_for_name};
        use gleaph_graph_kernel::plan_exec::{
            EndpointOrientation, ResolvedEdgeEndpoints, ResolvedEdgeLabel, ResolvedLabelTable,
            ResolvedVertexLabel,
        };
        let store = GraphStore::new();
        let vertex = |name: &str| ResolvedVertexLabel {
            name: name.to_owned(),
            id: vertex_label_id_for_name(name),
        };
        let execution = GqlExecutionContext {
            resolved_labels: Some(
                gleaph_graph_kernel::name_index::LabelIndex::try_from(ResolvedLabelTable {
                    vertex: vec![vertex("EpA"), vertex("EpB"), vertex("EpC"), vertex("EpD")],
                    edge: vec![
                    ResolvedEdgeLabel::new(
                        "EpE",
                        edge_label_id_for_name("EpE"),
                        gleaph_graph_kernel::entry::EdgeInlinePropertyProfile::no_inline_property(),
                    )
                    .with_endpoints(vec![ResolvedEdgeEndpoints {
                        source: vec![vertex_label_id_for_name("EpA")],
                        destination: vec![vertex_label_id_for_name("EpB")],
                        orientation: EndpointOrientation::Directed,
                    }]),
                ],
                })
                .expect("labels"),
            ),
            ..GqlExecutionContext::default()
        };
        let run = |gql: &str| {
            pollster::block_on(run_adhoc_gql(
                store,
                gql,
                &BTreeMap::new(),
                None,
                GqlCanisterExecutionMode::Update,
                execution.clone(),
            ))
        };
        run("INSERT (:EpA)-[:EpE]->(:EpB)").expect("the type allows A to B");
        assert!(
            run("INSERT (:EpA)-[:EpE]->(:EpC)").is_err(),
            "the type does not allow A to C"
        );
        assert!(
            run("INSERT (:EpB)<-[:EpE]-(:EpC)").is_err(),
            "the direction of the pattern is the edge's"
        );
        run("INSERT (:EpB)<-[:EpE]-(:EpA)").expect("a left-pointing pattern from A to B");
        assert!(
            run("MATCH (a:EpA) REMOVE a:EpA").is_err(),
            "the source would no longer be A"
        );
        assert!(
            run("MATCH (b:EpB) REMOVE b:EpB").is_err(),
            "the destination would no longer be B"
        );
        run("MATCH (b:EpB) SET b:EpC").expect("adding a label keeps the edge allowed");
        run("MATCH (b:EpB) REMOVE b:EpC").expect("a label no endpoint needs comes off");
        run("INSERT (:EpA&EpD)").expect("an unconnected vertex");
        run("MATCH (a:EpD) REMOVE a:EpA").expect("a vertex without edges loses any label");
    }

    #[test]
    fn sql_edge_table_writes() {
        let store = GraphStore::new();
        let mut params = BTreeMap::new();
        pollster::block_on(run_adhoc_gql(
            store,
            "INSERT (:SqlP {name: 'ann'}), (:SqlP {name: 'bob'}), (:SqlC {name: 'Tokyo'})",
            &params,
            None,
            GqlCanisterExecutionMode::Update,
            GqlExecutionContext::default(),
        ))
        .expect("seed");
        let program = parser::parse(
            "CREATE GRAPH TYPE t { NODE SqlP LABEL SqlP { name STRING }, \
             NODE SqlC LABEL SqlC { name STRING }, \
             (:SqlP)-[:SqlLives { since INT64 }]->(:SqlC) }",
        )
        .expect("graph type");
        let Statement::CreateGraphType(create) = &program
            .transaction_activity
            .as_ref()
            .and_then(|activity| activity.body.as_ref())
            .expect("body")
            .first
        else {
            panic!("CREATE GRAPH TYPE");
        };
        let schema = leaph_gql::type_check::GraphTypePropertySchema::try_from_definition(
            create.nested_definition().expect("definition"),
        )
        .expect("schema")
        .with_node_key("SqlP".to_owned(), "name".to_owned());
        let sql = |sql: &str, params: &BTreeMap<String, Value>| {
            let block = leaph_sql::to_program(sql, &schema)
                .unwrap_or_else(|err| panic!("{sql}: {err}"))
                .transaction_activity
                .and_then(|activity| activity.body)
                .expect("statement block");
            pollster::block_on(run_transaction_block(
                &store,
                &block,
                params,
                None,
                GqlExecutionContext::default(),
                TransactionReadMaterialize::Full,
            ))
        };
        let tokyo = sql("SELECT id FROM sqlc", &params)
            .expect("city id")
            .last_query_rows
            .rows[0]
            .get("id")
            .cloned()
            .expect("id");
        params.insert("tokyo".to_owned(), tokyo);
        sql(
            "INSERT INTO sqllives (src, dst, since) VALUES ('ann', $tokyo, 2020), ('bob', $tokyo, 2024)",
            &params,
        )
        .expect("insert edges");
        assert!(
            sql(
                "INSERT INTO sqllives (src, dst, since) VALUES ('ann', $tokyo, 1), ('nobody', $tokyo, 2)",
                &params,
            )
            .is_err(),
            "an endpoint that names no vertex fails the whole INSERT"
        );
        sql(
            "UPDATE sqllives SET since = 2021 WHERE since = 2020",
            &params,
        )
        .expect("update");
        sql("DELETE FROM sqllives WHERE since > 2022", &params).expect("delete");
        let rows = sql(
            "SELECT p.name, l.since FROM sqllives l JOIN sqlp p ON p.id = l.src",
            &params,
        )
        .expect("read")
        .last_query_rows
        .rows;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].get("name"), Some(&Value::Text("ann".into())));
        assert_eq!(rows[0].get("since"), Some(&Value::Int64(2021)));
        // Starting from the vertex table, and keeping vertices without edges.
        let rows = sql(
            "SELECT p.name, l.since, c.name AS city FROM sqlp p \
             LEFT JOIN sqllives l ON l.src = p.id LEFT JOIN sqlc c ON c.id = l.dst \
             ORDER BY p.name",
            &params,
        )
        .expect("left join")
        .last_query_rows
        .rows;
        let read: Vec<_> = rows
            .iter()
            .map(|row| (row.get("name"), row.get("since"), row.get("city")))
            .collect();
        assert_eq!(
            read,
            vec![
                (
                    Some(&Value::Text("ann".into())),
                    Some(&Value::Int64(2021)),
                    Some(&Value::Text("Tokyo".into()))
                ),
                (
                    Some(&Value::Text("bob".into())),
                    Some(&Value::Null),
                    Some(&Value::Null)
                ),
            ]
        );
        let rows = sql(
            "SELECT c.name FROM sqlp p JOIN sqllives l ON l.src = p.id \
             JOIN sqlc c ON c.id = l.dst WHERE p.name = 'ann'",
            &params,
        )
        .expect("inner join from the vertex")
        .last_query_rows
        .rows;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].get("name"), Some(&Value::Text("Tokyo".into())));
    }

    // Regression (exec defect #1, fixed): a MATCH-bound variable stays bound across a
    // following INSERT clause so a later DELETE can reference it. Before the read-phase
    // seeding fix the segment failed with `MissingVertexBinding { variable: "d" }`.
    #[test]
    fn match_binding_survives_insert_for_following_delete() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        pollster::block_on(run_adhoc_gql(
            store,
            "INSERT (:BindHub)",
            &params,
            None,
            GqlCanisterExecutionMode::Update,
            GqlExecutionContext::default(),
        ))
        .expect("insert detached hub");

        pollster::block_on(run_adhoc_gql(
            store,
            "MATCH (d:BindHub) INSERT (:BindOrphan) DELETE d",
            &params,
            None,
            GqlCanisterExecutionMode::Update,
            GqlExecutionContext::default(),
        ))
        .expect("MATCH-bound variable must stay bound across INSERT for the following DELETE");

        let hub = pollster::block_on(run_adhoc_gql(
            store,
            "MATCH (n:BindHub) RETURN n",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("query hub");
        assert_eq!(hub.rows.len(), 0, "the matched hub must be deleted");

        let orphan = pollster::block_on(run_adhoc_gql(
            store,
            "MATCH (n:BindOrphan) RETURN n",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("query orphan");
        assert_eq!(orphan.rows.len(), 1, "the inserted orphan must persist");
    }

    #[test]
    fn wire_update_persists_label_stats_delta_and_dedupes_retry() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![PlanOp::InsertVertex {
            variable: Some("n".into()),
            labels: vec!["WireTelemetryPerson".into()],
            properties: vec![],
        }]);
        let blob = encode_block_plans(&[plan], true).expect("encode plan");
        let params = BTreeMap::new();

        pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &params,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: None,
                mutation_id: Some(42.into()),
                walk: None,
            },
            &blob,
        ))
        .expect("first wire update");

        let journal = store
            .get_mutation_journal_entry(42.into())
            .expect("journal entry after first update");
        assert!(journal.emitted_delta_first_seq().is_some());
        assert_eq!(
            journal.emitted_delta_first_seq(),
            journal.emitted_delta_last_seq()
        );
        let delta = store
            .pending_label_stats_deltas(journal.emitted_delta_first_seq().unwrap(), 10)
            .pop()
            .expect("pending delta");
        assert_eq!(delta.mutation_id, 42);
        assert_eq!(
            delta.label_stats_delta.vertex,
            vec![(
                crate::test_labels::vertex_label_id_for_name("WireTelemetryPerson"),
                1
            )]
        );

        pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &params,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: None,
                mutation_id: Some(42.into()),
                walk: None,
            },
            &blob,
        ))
        .expect("retry wire update");
        assert_eq!(
            store.get_mutation_journal_entry(42.into()),
            Some(journal.clone())
        );

        let q = pollster::block_on(run_adhoc_gql(
            store,
            "MATCH (n:WireTelemetryPerson) RETURN n",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("query inserted vertex");
        assert_eq!(q.rows.len(), 1);
    }

    // Plan 0088: a single-DML mutation persists derived-index work in the durable outbox and
    // completes without issuing an inter-canister index flush in the mutation message.
    #[test]
    fn wire_dml_completes_with_durable_outbox_delivery() {
        let store = GraphStore::new();
        with_federation_routing(store);
        drain_repair_journal(store);
        drain_derived_index_outbox(store);

        let blob =
            encode_block_plans(&[insert_vertex_plan("DeferFlushSolo")], true).expect("encode plan");
        let params = BTreeMap::new();

        pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &params,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: None,
                mutation_id: Some(701.into()),
                walk: None,
            },
            &blob,
        ))
        .expect("deferred flush still completes the single-DML mutation");

        let journal = store
            .mutation_journal_entry(701.into())
            .expect("journal entry recorded");
        assert!(
            journal.is_completed(),
            "single-DML mutation must complete despite a repair-journaled flush"
        );
        assert!(store.repair_journal_is_empty());
        assert!(!store.derived_index_outbox_is_empty());

        // Retry is idempotent: the early guard returns the cached Completed outcome.
        pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &params,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: None,
                mutation_id: Some(701.into()),
                walk: None,
            },
            &blob,
        ))
        .expect("retry of a completed mutation is idempotent");

        drain_repair_journal(store);
        drain_derived_index_outbox(store);
        store.set_federation_routing(None).expect("clear routing");
    }

    // Plan 0088: multiple DML statements share one durable outbox handoff and complete together.
    #[test]
    fn multi_dml_mutation_persists_all_outbox_operations() {
        let store = GraphStore::new();
        with_federation_routing(store);
        drain_repair_journal(store);
        drain_derived_index_outbox(store);

        let blob = encode_block_plans(
            &[
                insert_vertex_plan("DeferFlushFirst"),
                insert_vertex_plan("DeferFlushSecond"),
            ],
            true,
        )
        .expect("encode plan");
        let params = BTreeMap::new();

        pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &params,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: None,
                mutation_id: Some(702.into()),
                walk: None,
            },
            &blob,
        ))
        .expect("all DML statements complete before outbox delivery");

        let journal = store
            .mutation_journal_entry(702.into())
            .expect("completed entry recorded after the outbox append");
        assert!(
            journal.is_completed(),
            "the multi-DML bundle must complete once canonical writes and outbox entries commit"
        );

        drain_repair_journal(store);
        assert!(!store.derived_index_outbox_is_empty());
        drain_derived_index_outbox(store);
        store.set_federation_routing(None).expect("clear routing");
    }

    // ADR 0029: the canonical critical section commits shard-local canonical data, the
    // mutation-journal progress record, and the label-stats projection *intent* together, in one
    // message segment — independently of (and before) asynchronous index projection *delivery*
    // (the durable derived-index outbox). Here index delivery is deferred to maintenance, yet all
    // three owner-local facts are durably present.
    #[test]
    fn canonical_segment_commits_canonical_data_and_projection_intent_together() {
        let store = GraphStore::new();
        with_federation_routing(store);
        drain_repair_journal(store);
        drain_derived_index_outbox(store);

        let blob = encode_block_plans(&[insert_vertex_plan("Phase1Canonical")], true)
            .expect("encode plan");
        let params = BTreeMap::new();

        pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &params,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: None,
                mutation_id: Some(910.into()),
                walk: None,
            },
            &blob,
        ))
        .expect("canonical segment commits despite deferred projection delivery");

        // Mutation progress: the shard-local journal records the outcome in-segment.
        let journal = store
            .mutation_journal_entry(910.into())
            .expect("mutation journal entry recorded");
        assert!(
            journal.is_completed(),
            "single-DML canonical outcome must be journaled"
        );

        // Projection intent: the label-stats delta is durably logged in the same flow...
        let first_seq = journal
            .emitted_delta_first_seq()
            .expect("label-stats delta intent recorded");
        let delta = store
            .pending_label_stats_deltas(first_seq, 10)
            .pop()
            .expect("pending label-stats delta");
        assert_eq!(delta.mutation_id, 910);

        // ...while projection delivery (index postings) was deferred to the durable outbox,
        // proving canonical commit is decoupled from inter-canister projection delivery.
        assert!(store.repair_journal_is_empty());
        assert!(!store.derived_index_outbox_is_empty());

        // Canonical data: the vertex itself is durably present and locally readable.
        store.set_federation_routing(None).expect("clear routing");
        let q = pollster::block_on(run_adhoc_gql(
            store,
            "MATCH (n:Phase1Canonical) RETURN n",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("read back canonical vertex");
        assert_eq!(q.rows.len(), 1);

        drain_repair_journal(store);
        drain_derived_index_outbox(store);
    }

    #[test]
    fn wire_plan_seed_bindings_skip_label_intersection_prefix() {
        use gleaph_graph_kernel::plan_exec::SeedBindingEntry;
        use leaph_gql::ast::{Expr, ExprKind};
        use leaph_gql::types::LabelExpr;
        use leaph_gql_planner::plan::ProjectColumn;

        let store = GraphStore::new();
        let vid = store
            .insert_vertex_named(
                ["WireSeedPerson", "WireSeedEmployee"],
                Vec::<(&str, Value)>::new(),
            )
            .expect("vertex with both labels");
        let _person_only = store
            .insert_vertex_named(["WireSeedPerson"], Vec::<(&str, Value)>::new())
            .expect("person only");
        let local_vid = u32::try_from(u64::from(vid)).expect("local vertex id");
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("WireSeedPerson".into()),
                property_projection: None,
            },
            PlanOp::PropertyFilter {
                predicates: vec![Expr::new(ExprKind::IsLabeled {
                    expr: Box::new(Expr::new(ExprKind::Variable("n".into()))),
                    label: LabelExpr::Name("WireSeedEmployee".into()),
                    negated: false,
                })],
                stage: 0,
            },
            PlanOp::Project {
                columns: vec![ProjectColumn {
                    expr: Expr::new(ExprKind::Variable("n".into())),
                    alias: Some("n".into()),
                }],
                distinct: false,
            },
        ]);
        let blob = encode_block_plans(&[plan], false).expect("encode plan");
        let seeds = SeedBindingsWire::Relation(SeedRelationWire {
            entries: vec![SeedBindingEntry {
                variable: "n".into(),
                local_vertex_ids: vec![local_vid],
                local_edge_postings: Vec::new(),
            }],
            rows: Vec::new(),
            complete_prefix_rows: false,
        });
        let params = BTreeMap::new();

        let run = pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &params,
                mode: GqlCanisterExecutionMode::CompositeQuery,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: Some(seeds),
                mutation_id: None,
                walk: None,
            },
            &blob,
        ))
        .expect("wire seeded label intersection");

        assert_eq!(run.row_count, 1);
        let rows_blob = run.rows_blob.expect("composite query rows");
        let wire = gleaph_gql_ic::GqlWireRows::decode_blob(&rows_blob).expect("decode");
        let materialized =
            crate::plan::plan_query_result_from_ic_wire(wire).expect("materialize rows");
        assert_eq!(materialized.rows.len(), 1);
        assert!(materialized.rows[0].contains_key("n"));
    }

    #[test]
    fn wire_plan_seed_bindings_apply_to_first_read_in_multi_plan_bundle() {
        use gleaph_graph_kernel::plan_exec::SeedBindingEntry;
        use leaph_gql::ast::{CmpOp, Expr, ExprKind};
        use leaph_gql_planner::plan::{ProjectColumn, ScanValue};

        let store = GraphStore::new();
        let vid = store
            .insert_vertex_named(["WireMultiIxSeed"], [("age", Value::Uint8(5))])
            .expect("vertex");
        let local_vid = u32::try_from(u64::from(vid)).expect("local vertex id");
        let index_plan = PhysicalPlan::from_ops(vec![
            PlanOp::IndexScan {
                variable: "n".into(),
                property: "age".into(),
                value: ScanValue::Literal(Value::Int64(5)),
                cmp: CmpOp::Eq,
                property_projection: None,
                ordered_by_sort: None,
            },
            PlanOp::Project {
                columns: vec![ProjectColumn {
                    expr: Expr::new(ExprKind::Variable("n".into())),
                    alias: Some("n".into()),
                }],
                distinct: false,
            },
        ]);
        let tail_plan = PhysicalPlan::from_ops(vec![PlanOp::Project {
            columns: vec![ProjectColumn {
                expr: Expr::new(ExprKind::Literal(Value::Int64(1))),
                alias: Some("x".into()),
            }],
            distinct: false,
        }]);
        let blob = encode_block_plans(&[index_plan, tail_plan], false).expect("encode bundle");
        let seeds = SeedBindingsWire::Relation(SeedRelationWire {
            entries: vec![SeedBindingEntry {
                variable: "n".into(),
                local_vertex_ids: vec![local_vid],
                local_edge_postings: Vec::new(),
            }],
            rows: Vec::new(),
            complete_prefix_rows: false,
        });
        let params = BTreeMap::new();

        let run = pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &params,
                mode: GqlCanisterExecutionMode::CompositeQuery,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: Some(seeds),
                mutation_id: None,
                walk: None,
            },
            &blob,
        ))
        .expect("multi-plan wire bundle");

        assert_eq!(run.row_count, 1);
    }

    #[test]
    fn wire_plan_row_shaped_seeds_hydrate_vertex_and_distance_alias() {
        use gleaph_graph_kernel::plan_exec::{SeedFloat64Binding, SeedRowWire, SeedVertexBinding};
        use leaph_gql::ast::{Expr, ExprKind};
        use leaph_gql_planner::plan::{
            ProjectColumn, SearchOutputKind, SearchOutputPlan, SearchProviderPlan,
        };

        let store = GraphStore::new();
        let vid = store
            .insert_vertex_named(["RowSeedDocument"], Vec::<(&str, Value)>::new())
            .expect("vertex");
        let local_vid = u32::try_from(u64::from(vid)).expect("local vertex id");

        let full_plan = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "d".into(),
                label: Some("RowSeedDocument".into()),
                property_projection: None,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: Expr::var("query"),
                    limit: Expr::int(10),
                    filter: None,
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind: SearchOutputKind::Distance,
                    alias: "distance".into(),
                },
            },
            PlanOp::Project {
                columns: vec![
                    ProjectColumn {
                        expr: Expr::new(ExprKind::Variable("d".into())),
                        alias: Some("d".into()),
                    },
                    ProjectColumn {
                        expr: Expr::new(ExprKind::Variable("distance".into())),
                        alias: Some("distance".into()),
                    },
                ],
                distinct: false,
            },
        ]);
        let stripped_plan = PhysicalPlan::from_parts(
            full_plan.ops()[2..].to_vec(),
            full_plan.diagnostics().clone(),
            full_plan.annotations().clone(),
        );
        let blob = encode_block_plans(&[stripped_plan], false).expect("encode stripped plan");
        let seeds = SeedBindingsWire::Relation(SeedRelationWire {
            entries: Vec::new(),
            rows: vec![SeedRowWire {
                vertex_bindings: vec![SeedVertexBinding {
                    variable: "d".into(),
                    local_vertex_id: local_vid,
                    required_vertex_label_ids: Vec::new(),
                }],
                float64_bindings: vec![SeedFloat64Binding {
                    variable: "distance".into(),
                    value: 1.25,
                }],
            }],
            complete_prefix_rows: false,
        });
        let params = BTreeMap::new();

        let run = pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &params,
                mode: GqlCanisterExecutionMode::CompositeQuery,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: Some(seeds),
                mutation_id: None,
                walk: None,
            },
            &blob,
        ))
        .expect("wire row seed hydration");

        assert_eq!(run.row_count, 1);
        let rows_blob = run.rows_blob.expect("composite query rows");
        let wire = gleaph_gql_ic::GqlWireRows::decode_blob(&rows_blob).expect("decode");
        let materialized =
            crate::plan::plan_query_result_from_ic_wire(wire).expect("materialize rows");
        assert_eq!(materialized.rows.len(), 1);
        let row = &materialized.rows[0];
        assert!(row.contains_key("d"));
        assert_eq!(
            row.get("distance"),
            Some(&Value::Float64(1.25)),
            "distance alias must be hydrated from row-shaped seed"
        );
    }

    #[test]
    fn wire_plan_row_shaped_seed_skips_vertex_with_missing_required_label() {
        use gleaph_graph_kernel::plan_exec::{SeedFloat64Binding, SeedRowWire, SeedVertexBinding};
        use leaph_gql::ast::{Expr, ExprKind};
        use leaph_gql_planner::plan::{
            ProjectColumn, SearchOutputKind, SearchOutputPlan, SearchProviderPlan,
        };

        let store = GraphStore::new();
        let matching_vid = store
            .insert_vertex_named(["RowSeedDoc"], Vec::<(&str, Value)>::new())
            .expect("vertex");
        let other_vid = store
            .insert_vertex_named(["RowSeedOther"], Vec::<(&str, Value)>::new())
            .expect("other vertex");
        let matching_local = u32::try_from(u64::from(matching_vid)).expect("local vertex id");
        let other_local = u32::try_from(u64::from(other_vid)).expect("local vertex id");
        let required_label_id = crate::test_labels::vertex_label_id_for_name("RowSeedDoc");

        let full_plan = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "d".into(),
                label: Some("RowSeedDoc".into()),
                property_projection: None,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: Expr::var("query"),
                    limit: Expr::int(10),
                    filter: None,
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind: SearchOutputKind::Distance,
                    alias: "distance".into(),
                },
            },
            PlanOp::Project {
                columns: vec![ProjectColumn {
                    expr: Expr::new(ExprKind::Variable("d".into())),
                    alias: Some("d".into()),
                }],
                distinct: false,
            },
        ]);
        let stripped_plan = PhysicalPlan::from_parts(
            full_plan.ops()[2..].to_vec(),
            full_plan.diagnostics().clone(),
            full_plan.annotations().clone(),
        );
        let blob = encode_block_plans(&[stripped_plan], false).expect("encode stripped plan");
        let seeds = SeedBindingsWire::Relation(SeedRelationWire {
            entries: Vec::new(),
            rows: vec![
                SeedRowWire {
                    vertex_bindings: vec![SeedVertexBinding {
                        variable: "d".into(),
                        local_vertex_id: matching_local,
                        required_vertex_label_ids: vec![required_label_id.raw()],
                    }],
                    float64_bindings: vec![SeedFloat64Binding {
                        variable: "distance".into(),
                        value: 0.0,
                    }],
                },
                SeedRowWire {
                    vertex_bindings: vec![SeedVertexBinding {
                        variable: "d".into(),
                        local_vertex_id: other_local,
                        required_vertex_label_ids: vec![required_label_id.raw()],
                    }],
                    float64_bindings: vec![SeedFloat64Binding {
                        variable: "distance".into(),
                        value: 1.0,
                    }],
                },
            ],
            complete_prefix_rows: false,
        });
        let params = BTreeMap::new();

        let run = pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &params,
                mode: GqlCanisterExecutionMode::CompositeQuery,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: Some(seeds),
                mutation_id: None,
                walk: None,
            },
            &blob,
        ))
        .expect("wire row seed label enforcement");

        assert_eq!(run.row_count, 1);
    }

    #[test]
    fn wire_plan_row_shaped_seed_skips_missing_and_tombstoned_vertices() {
        use gleaph_graph_kernel::plan_exec::{SeedFloat64Binding, SeedRowWire, SeedVertexBinding};
        use leaph_gql::ast::{Expr, ExprKind};
        use leaph_gql_planner::plan::{
            ProjectColumn, SearchOutputKind, SearchOutputPlan, SearchProviderPlan,
        };

        let store = GraphStore::new();
        let present_vid = store
            .insert_vertex_named(["RowSeedPresent"], Vec::<(&str, Value)>::new())
            .expect("present vertex");
        let tombstoned_vid = store
            .insert_vertex_named(["RowSeedTombstoned"], Vec::<(&str, Value)>::new())
            .expect("tombstoned vertex");
        store
            .delete_vertex(tombstoned_vid)
            .expect("tombstone vertex");

        let present_local = u32::try_from(u64::from(present_vid)).expect("local vertex id");
        let tombstoned_local = u32::try_from(u64::from(tombstoned_vid)).expect("local vertex id");

        let full_plan = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "d".into(),
                label: Some("RowSeedPresent".into()),
                property_projection: None,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: Expr::var("query"),
                    limit: Expr::int(10),
                    filter: None,
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind: SearchOutputKind::Distance,
                    alias: "distance".into(),
                },
            },
            PlanOp::Project {
                columns: vec![ProjectColumn {
                    expr: Expr::new(ExprKind::Variable("d".into())),
                    alias: Some("d".into()),
                }],
                distinct: false,
            },
        ]);
        let stripped_plan = PhysicalPlan::from_parts(
            full_plan.ops()[2..].to_vec(),
            full_plan.diagnostics().clone(),
            full_plan.annotations().clone(),
        );
        let blob = encode_block_plans(&[stripped_plan], false).expect("encode stripped plan");
        let seeds = SeedBindingsWire::Relation(SeedRelationWire {
            entries: Vec::new(),
            rows: vec![
                SeedRowWire {
                    vertex_bindings: vec![SeedVertexBinding {
                        variable: "d".into(),
                        local_vertex_id: 9999,
                        required_vertex_label_ids: Vec::new(),
                    }],
                    float64_bindings: vec![SeedFloat64Binding {
                        variable: "distance".into(),
                        value: 0.0,
                    }],
                },
                SeedRowWire {
                    vertex_bindings: vec![SeedVertexBinding {
                        variable: "d".into(),
                        local_vertex_id: tombstoned_local,
                        required_vertex_label_ids: Vec::new(),
                    }],
                    float64_bindings: vec![SeedFloat64Binding {
                        variable: "distance".into(),
                        value: 1.0,
                    }],
                },
                SeedRowWire {
                    vertex_bindings: vec![SeedVertexBinding {
                        variable: "d".into(),
                        local_vertex_id: present_local,
                        required_vertex_label_ids: Vec::new(),
                    }],
                    float64_bindings: vec![SeedFloat64Binding {
                        variable: "distance".into(),
                        value: 2.0,
                    }],
                },
            ],
            complete_prefix_rows: false,
        });
        let params = BTreeMap::new();

        let run = pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &params,
                mode: GqlCanisterExecutionMode::CompositeQuery,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: Some(seeds),
                mutation_id: None,
                walk: None,
            },
            &blob,
        ))
        .expect("wire row seed missing/tombstone skip");

        assert_eq!(run.row_count, 1);
    }

    #[test]
    fn wire_plan_unstripped_search_rejected_by_executor() {
        use leaph_gql::ast::{Expr, ExprKind};
        use leaph_gql_planner::plan::{
            ProjectColumn, SearchOutputKind, SearchOutputPlan, SearchProviderPlan,
        };

        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "d".into(),
                label: Some("Doc".into()),
                property_projection: None,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: Expr::var("query"),
                    limit: Expr::int(10),
                    filter: None,
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind: SearchOutputKind::Distance,
                    alias: "distance".into(),
                },
            },
            PlanOp::Project {
                columns: vec![ProjectColumn {
                    expr: Expr::new(ExprKind::Variable("d".into())),
                    alias: Some("d".into()),
                }],
                distinct: false,
            },
        ]);
        let blob = encode_block_plans(&[plan], false).expect("encode plan");
        let err = pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &BTreeMap::new(),
                mode: GqlCanisterExecutionMode::CompositeQuery,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: None,
                mutation_id: None,
                walk: None,
            },
            &blob,
        ))
        .unwrap_err();
        assert!(
            err.to_string().contains(
                "SEARCH is parsed and planned but Router lowering is not implemented yet"
            ),
            "raw Search op must be rejected by the executor: {err}"
        );
    }

    #[test]
    fn wire_update_rejects_dml_without_mutation_id() {
        let store = GraphStore::new();
        let plan = PhysicalPlan::from_ops(vec![PlanOp::InsertVertex {
            variable: Some("n".into()),
            labels: vec!["WireMissingMutationIdPerson".into()],
            properties: vec![],
        }]);
        let blob = encode_block_plans(&[plan], true).expect("encode plan");
        let params = BTreeMap::new();

        let err = pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &params,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: None,
                mutation_id: None,
                walk: None,
            },
            &blob,
        ))
        .expect_err("missing mutation_id should fail before DML execution");

        match err {
            GqlRunError::Plan(message) => {
                assert_eq!(message, "wire DML execution requires mutation_id");
            }
            other => panic!("expected plan error, got: {other}"),
        }
    }

    #[test]
    fn prepared_composite_rejects_mutation_program() {
        let store = GraphStore::new();
        let record = compile_prepared("INSERT (n:PrepMut {age: 1})");
        let params = BTreeMap::new();
        let err = pollster::block_on(run_prepared_gql(
            store,
            &record,
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect_err("expected plan error");
        assert!(
            err.to_string().contains("gql_execute"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn prepared_update_rejects_read_only_program() {
        let store = GraphStore::new();
        let record = compile_prepared("MATCH (n:PrepRo) RETURN n");
        let params = BTreeMap::new();
        let err = pollster::block_on(run_prepared_gql(
            store,
            &record,
            &params,
            None,
            GqlCanisterExecutionMode::Update,
            GqlExecutionContext::default(),
        ))
        .expect_err("expected plan error");
        assert!(
            err.to_string().contains("gql_query"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn msg_caller_return_with_execution_context() {
        use gleaph_gql_ic::{PrincipalValue, value_as_principal};

        let p = candid::Principal::from_text("2vxsx-fae").expect("principal");
        let store = GraphStore::new();
        let params = BTreeMap::new();
        let q = pollster::block_on(run_adhoc_gql(
            store,
            "RETURN MSG_CALLER() AS c",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext {
                caller: Some(p),
                ..Default::default()
            },
        ))
        .expect("query");
        assert_eq!(q.rows.len(), 1);
        let cell = q.rows[0].get("c").expect("column c");
        let Value::Extension(ext) = cell else {
            panic!("expected extension, got {cell:?}");
        };
        let pv = ext.as_any().downcast_ref::<PrincipalValue>().expect("pv");
        assert_eq!(pv.0, p);
        assert_eq!(value_as_principal(cell), Some(p));
    }

    #[test]
    fn msg_caller_insert_mutation_stores_principal() {
        use gleaph_gql_ic::{PrincipalValue, value_as_principal};

        let p = candid::Principal::from_text("2vxsx-fae").expect("principal");
        let store = GraphStore::new();
        let params = BTreeMap::new();
        pollster::block_on(run_adhoc_gql(
            store,
            "INSERT (n:MsgCallerOwner {owner: MSG_CALLER()})",
            &params,
            None,
            GqlCanisterExecutionMode::Update,
            GqlExecutionContext {
                caller: Some(p),
                ..Default::default()
            },
        ))
        .expect("insert");
        let q = pollster::block_on(run_adhoc_gql(
            store,
            "MATCH (n:MsgCallerOwner) RETURN n.owner AS o",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext {
                caller: Some(p),
                ..Default::default()
            },
        ))
        .expect("read back");
        assert_eq!(q.rows.len(), 1);
        let o = q.rows[0].get("o").expect("o");
        let Value::Extension(ext) = o else {
            panic!("expected extension");
        };
        ext.as_any().downcast_ref::<PrincipalValue>().expect("pv");
        assert_eq!(value_as_principal(o), Some(p));
    }

    #[test]
    fn msg_caller_prepared_uses_execute_caller_not_registration() {
        use gleaph_gql_ic::value_as_principal;

        let exec = candid::Principal::from_text("2vxsx-fae").expect("exec");
        let store = GraphStore::new();
        let record = compile_prepared("RETURN MSG_CALLER() AS c");
        let params = BTreeMap::new();
        let q = pollster::block_on(run_prepared_gql(
            store,
            &record,
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext {
                caller: Some(exec),
                ..Default::default()
            },
        ))
        .expect("exec prepared");
        assert_eq!(
            value_as_principal(q.rows[0].get("c").expect("c")),
            Some(exec)
        );
    }

    #[test]
    fn last_read_row_count_matches_materialized_row_count() {
        let params = BTreeMap::new();
        let gql = "RETURN 1 AS x";
        let count = pollster::block_on(run_adhoc_gql_last_read_row_count(
            GraphStore::new(),
            gql,
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("row count");
        let full = pollster::block_on(run_adhoc_gql(
            GraphStore::new(),
            gql,
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("materialized");
        assert_eq!(count, full.rows.len());
    }

    #[test]
    fn last_read_plan_rows_materialize_same_as_run_adhoc_gql() {
        use crate::plan::PlanQueryResult;

        let store = GraphStore::new();
        let params = BTreeMap::new();
        let gql = "RETURN 1 AS x";
        let binding_rows = pollster::block_on(run_adhoc_gql_last_read_plan_rows(
            GraphStore::new(),
            gql,
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("bindings");
        let from_rows = PlanQueryResult::try_from_plan_rows(
            &store,
            &ElementIdEncodingKey::host_test_fixture(),
            crate::plan::ElementNames::default(),
            &binding_rows,
        )
        .expect("materialize");
        let direct = pollster::block_on(run_adhoc_gql(
            GraphStore::new(),
            gql,
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("direct");
        assert_eq!(from_rows, direct);
    }

    #[test]
    fn msg_caller_rejects_wrong_arity_at_execution() {
        let p = candid::Principal::from_text("2vxsx-fae").expect("principal");
        let store = GraphStore::new();
        let params = BTreeMap::new();
        let err = pollster::block_on(run_adhoc_gql(
            store,
            "RETURN MSG_CALLER(1) AS c",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext {
                caller: Some(p),
                ..Default::default()
            },
        ))
        .expect_err("arity");
        let s = err.to_string();
        assert!(
            s.contains("expects 0 argument") && s.contains("got 1"),
            "{s}"
        );
    }

    #[test]
    fn msg_caller_rejects_distinct() {
        let p = candid::Principal::from_text("2vxsx-fae").expect("principal");
        let store = GraphStore::new();
        let params = BTreeMap::new();
        let err = pollster::block_on(run_adhoc_gql(
            store,
            "RETURN MSG_CALLER(DISTINCT) AS c",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext {
                caller: Some(p),
                ..Default::default()
            },
        ))
        .expect_err("distinct");
        assert!(
            err.to_string().contains("does not support DISTINCT"),
            "{err}"
        );
    }

    #[test]
    fn msg_caller_requires_caller_without_execution_context() {
        let store = GraphStore::new();
        let params = BTreeMap::new();
        let err = pollster::block_on(run_adhoc_gql(
            store,
            "RETURN MSG_CALLER() AS c",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect_err("no caller");
        assert!(
            err.to_string()
                .contains("requires a canister caller context"),
            "{err}"
        );
    }

    fn setup_gql_weighted_graph(store: &GraphStore) {
        use gleaph_graph_kernel::entry::EdgeInlinePropertyEncoding;
        let a = store
            .insert_vertex_named(["WgtGqlA"], Vec::<(&str, Value)>::new())
            .expect("a");
        let b = store
            .insert_vertex_named(["WgtGqlB"], Vec::<(&str, Value)>::new())
            .expect("b");
        let c = store
            .insert_vertex_named(["WgtGqlC"], Vec::<(&str, Value)>::new())
            .expect("c");
        let label_id = crate::test_labels::edge_label_id_for_name("WgtGqlRoad");
        crate::test_labels::install_test_edge_inline_property_profile(
            label_id,
            gleaph_graph_kernel::entry::EdgeInlinePropertyProfile {
                byte_width: 2,
                encoding: EdgeInlinePropertyEncoding::RawU16,
            },
        );
        crate::test_labels::install_test_edge_inline_property(
            label_id,
            crate::test_labels::property_id_for_name("distance"),
        );
        store
            .insert_directed_edge_with_inline_property_bytes(
                a,
                b,
                Some(label_id),
                &1u16.to_le_bytes(),
            )
            .expect("a->b");
        store
            .insert_directed_edge_with_inline_property_bytes(
                b,
                c,
                Some(label_id),
                &1u16.to_le_bytes(),
            )
            .expect("b->c");
        store
            .insert_directed_edge_with_inline_property_bytes(
                a,
                c,
                Some(label_id),
                &100u16.to_le_bytes(),
            )
            .expect("a->c");
    }

    fn path_len(value: Option<&Value>) -> usize {
        match value {
            Some(Value::Path(elements)) => elements.len(),
            other => panic!("expected path value, got {other:?}"),
        }
    }

    #[test]
    fn adhoc_gleaph_cost_selects_weighted_shortest_path() {
        let store = GraphStore::new();
        setup_gql_weighted_graph(&store);
        let params = BTreeMap::new();
        let out = pollster::block_on(run_adhoc_gql(
            store,
            "MATCH p = ANY SHORTEST (a:WgtGqlA)-[e:WgtGqlRoad]->{1,5}(c:WgtGqlC) COST BY e.distance RETURN p",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("weighted adhoc gql");
        assert_eq!(out.rows.len(), 1);
        assert_eq!(path_len(out.rows[0].get("p")), 5);
    }

    #[test]
    fn prepared_gleaph_cost_selects_weighted_shortest_path() {
        let store = GraphStore::new();
        setup_gql_weighted_graph(&store);
        let record = compile_prepared(
            "MATCH p = ANY SHORTEST (a:WgtGqlA)-[e:WgtGqlRoad]->{1,5}(c:WgtGqlC) COST BY e.distance RETURN p",
        );
        let params = BTreeMap::new();
        let out = pollster::block_on(run_prepared_gql(
            store,
            &record,
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("prepared weighted gql");
        assert_eq!(out.rows.len(), 1);
        assert_eq!(path_len(out.rows[0].get("p")), 5);
    }

    #[test]
    fn adhoc_gleaph_cost_shortest_k_returns_weighted_paths() {
        let store = GraphStore::new();
        setup_gql_weighted_graph(&store);
        let params = BTreeMap::new();
        let out = pollster::block_on(run_adhoc_gql(
            store,
            "MATCH SHORTEST 2 (a:WgtGqlA)-[e:WgtGqlRoad]->{1,5}(c:WgtGqlC) COST BY e.distance RETURN c",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("weighted shortest k");
        assert_eq!(out.rows.len(), 2);
    }

    #[test]
    fn adhoc_gleaph_cost_rejects_bare_edge_variable() {
        let store = GraphStore::new();
        setup_gql_weighted_graph(&store);
        let params = BTreeMap::new();
        let err = pollster::block_on(run_adhoc_gql(
            store,
            "MATCH p = ANY SHORTEST (a:WgtGqlA)-[e:WgtGqlRoad]->{1,5}(c:WgtGqlC) GLEAPH.COST BY e RETURN p",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect_err("bare edge variable cost");
        match &err {
            GqlRunError::Plan(msg) => {
                assert!(
                    msg.contains("bare variable"),
                    "expected plan rejection, got: {err}"
                );
            }
            other => panic!("expected plan error, got: {other}"),
        }
    }

    /// The bench shape `GAP-GRAPH-TWO-LABELS-ON-A-BIG-VERTEX` describes, at the layer the bench traps in: one hub
    /// with 10 000 parallel edges on one label, then the first edges of a second label. The fifth one fails with
    /// `collect overflow`, which is the gap's symptom reproduced outside canbench.
    ///
    /// This is the contract, not a reproduction: a label's bucket that cannot take a leaf span any more promotes to a
    /// run-backed slab bucket, so a second label still joins a vertex whose first label filled the leaf.
    #[test]
    fn a_second_label_joins_a_ten_thousand_row_hub() {
        let store = GraphStore::new();
        let noise_dst = store
            .insert_vertex_named(["SkewNoiseDst"], Vec::<(&str, Value)>::new())
            .expect("noise dst");
        let target_dst = store
            .insert_vertex_named(["SkewTargetDst"], Vec::<(&str, Value)>::new())
            .expect("target dst");
        let hub = store
            .insert_vertex_named(["SkewHub"], Vec::<(&str, Value)>::new())
            .expect("hub");
        for _ in 0..10_000 {
            store
                .insert_directed_edge_named(
                    hub,
                    noise_dst,
                    Some("SkewNoise"),
                    Vec::<(&str, Value)>::new(),
                )
                .expect("noise edge");
        }
        // The bench fixture's own shape: 500 second-label edges, which is under the spill run's class cap and
        // therefore the run-backed promotion's regime. This is the fixture `expand_skewed_noise_10k_a_500b` builds,
        // so the bench that could not construct its graph now can.
        for index in 0..500 {
            store
                .insert_directed_edge_named(
                    hub,
                    target_dst,
                    Some("SkewTarget"),
                    Vec::<(&str, Value)>::new(),
                )
                .unwrap_or_else(|error| panic!("target edge {index} of the second label: {error}"));
        }
    }

    fn setup_gql_reused_dst_graph(store: &GraphStore) {
        let a = store
            .insert_vertex_named(["ReuseGqlA"], [("name", Value::Text("anchor".into()))])
            .expect("anchor");
        let b = store
            .insert_vertex_named(["ReuseGqlB"], [("name", Value::Text("other".into()))])
            .expect("neighbor");
        store
            .insert_directed_edge_named(a, a, Some("ReuseGqlRel"), Vec::<(&str, Value)>::new())
            .expect("self-loop");
        store
            .insert_directed_edge_named(a, b, Some("ReuseGqlRel"), Vec::<(&str, Value)>::new())
            .expect("out-edge");
    }

    #[test]
    fn adhoc_reused_dst_expand_only_keeps_self_loop() {
        let store = GraphStore::new();
        setup_gql_reused_dst_graph(&store);
        let params = BTreeMap::new();
        let out = pollster::block_on(run_adhoc_gql(
            store,
            "MATCH (a:ReuseGqlA)-[:ReuseGqlRel]->(a) RETURN a.name AS name",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("reused dst adhoc gql");
        assert_eq!(out.rows.len(), 1);
        assert_eq!(out.rows[0].get("name"), Some(&Value::Text("anchor".into())));
    }

    fn setup_gql_reused_dst_relabeled_graph(store: &GraphStore) {
        let a = store
            .insert_vertex_named(
                ["ReuseGqlPerson", "ReuseGqlUser"],
                [("name", Value::Text("anchor".into()))],
            )
            .expect("anchor");
        let b = store
            .insert_vertex_named(["ReuseGqlPerson"], [("name", Value::Text("other".into()))])
            .expect("neighbor");
        store
            .insert_directed_edge_named(a, a, Some("ReuseGqlRel"), Vec::<(&str, Value)>::new())
            .expect("self-loop");
        store
            .insert_directed_edge_named(a, b, Some("ReuseGqlRel"), Vec::<(&str, Value)>::new())
            .expect("out-edge");
    }

    #[test]
    fn adhoc_reused_dst_relabeled_endpoints_keep_self_loop() {
        let store = GraphStore::new();
        setup_gql_reused_dst_relabeled_graph(&store);
        let params = BTreeMap::new();
        let out = pollster::block_on(run_adhoc_gql(
            store,
            "MATCH (a:ReuseGqlPerson)-[:ReuseGqlRel]->(a:ReuseGqlUser) RETURN a.name AS name",
            &params,
            None,
            GqlCanisterExecutionMode::CompositeQuery,
            GqlExecutionContext::default(),
        ))
        .expect("reused relabeled dst adhoc gql");
        assert_eq!(out.rows.len(), 1);
        assert_eq!(out.rows[0].get("name"), Some(&Value::Text("anchor".into())));
    }
}

#[cfg(test)]
mod wave_4_regression_tests {
    use super::*;

    #[test]
    fn wave_4_regression_match_two_post_return_a_next_insert_reply_to() {
        use leaph_gql::{parser, type_check::NoSchema};
        use leaph_gql_planner::build_block_plan_with_schema;
        use std::collections::BTreeMap;
        let store = GraphStore::new();
        let params = BTreeMap::new();
        pollster::block_on(run_adhoc_gql(
            store,
            "INSERT (:User {user_id: 'alice', demo_graph: 'social'})",
            &params,
            None,
            GqlCanisterExecutionMode::Update,
            GqlExecutionContext::default(),
        ))
        .unwrap();
        for demo_id in [284u64, 4284u64] {
            let mut p = BTreeMap::new();
            p.insert("demo_id".to_string(), Value::Uint64(demo_id));
            p.insert("body".to_string(), Value::Text("x".to_string()));
            p.insert("is_public".to_string(), Value::Bool(true));
            pollster::block_on(run_adhoc_gql(
                store,
                "MATCH (a:User {user_id: 'alice', demo_graph: 'social'}) RETURN a NEXT INSERT (a)-[:POSTED {demo_edge_id: 'e', demo_kind: 'posted'}]->(b:Post {demo_id: $demo_id, demo_graph: 'social', body: $body, created_at: CURRENT_TIMESTAMP, is_public: $is_public})",
                &p,
                None,
                GqlCanisterExecutionMode::Update,
                GqlExecutionContext::default(),
            ))
            .unwrap();
        }
        let mut p = BTreeMap::new();
        p.insert("a_demo_id".to_string(), Value::Uint64(4284));
        p.insert("b_demo_id".to_string(), Value::Uint64(284));
        let gql = "MATCH (a:Post {demo_id: $a_demo_id, demo_graph: 'social'}), (b:Post {demo_id: $b_demo_id, demo_graph: 'social'}) RETURN a NEXT INSERT (a)-[:REPLY_TO {demo_edge_id: 'r', demo_kind: 'reply'}]->(b)";
        let program = parser::parse(gql).unwrap();
        let block = program
            .transaction_activity
            .as_ref()
            .unwrap()
            .body
            .as_ref()
            .unwrap();
        let plan = build_block_plan_with_schema(block, None, &NoSchema).unwrap();
        let result = pollster::block_on(execute_dml_plan_async(
            &store,
            &plan,
            &p,
            None,
            GqlExecutionContext::default(),
            None,
        ));
        result.expect("wave 4 shape must bind a and b");
    }

    #[test]
    fn wave_4_regression_wire_block_match_two_post_return_a_next_insert_reply_to() {
        use leaph_gql::{parser, type_check::NoSchema};
        use leaph_gql_planner::build_block_plan_with_schema;
        use leaph_gql_planner::wire::encode_block_plans;
        use std::collections::BTreeMap;
        let store = GraphStore::new();
        let params = BTreeMap::new();
        pollster::block_on(run_adhoc_gql(
            store,
            "INSERT (:User {user_id: 'alice', demo_graph: 'social'})",
            &params,
            None,
            GqlCanisterExecutionMode::Update,
            GqlExecutionContext::default(),
        ))
        .unwrap();
        for demo_id in [284u64, 4284u64] {
            let mut p = BTreeMap::new();
            p.insert("demo_id".to_string(), Value::Uint64(demo_id));
            p.insert("body".to_string(), Value::Text("x".to_string()));
            p.insert("is_public".to_string(), Value::Bool(true));
            pollster::block_on(run_adhoc_gql(
                store,
                "MATCH (a:User {user_id: 'alice', demo_graph: 'social'}) RETURN a NEXT INSERT (a)-[:POSTED {demo_edge_id: 'e', demo_kind: 'posted'}]->(b:Post {demo_id: $demo_id, demo_graph: 'social', body: $body, created_at: CURRENT_TIMESTAMP, is_public: $is_public})",
                &p,
                None,
                GqlCanisterExecutionMode::Update,
                GqlExecutionContext::default(),
            ))
            .unwrap();
        }
        let mut p = BTreeMap::new();
        p.insert("a_demo_id".to_string(), Value::Uint64(4284));
        p.insert("b_demo_id".to_string(), Value::Uint64(284));
        let gql = "MATCH (a:Post {demo_id: $a_demo_id, demo_graph: 'social'}), (b:Post {demo_id: $b_demo_id, demo_graph: 'social'}) RETURN a NEXT INSERT (a)-[:REPLY_TO {demo_edge_id: 'r', demo_kind: 'reply'}]->(b)";
        let program = parser::parse(gql).unwrap();
        let block = program
            .transaction_activity
            .as_ref()
            .unwrap()
            .body
            .as_ref()
            .unwrap();
        let plan = build_block_plan_with_schema(block, None, &NoSchema).unwrap();
        let blob = encode_block_plans(&[plan], true).expect("encode plan");
        let result = pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &p,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: None,
                mutation_id: Some(1.into()),
                walk: None,
            },
            &blob,
        ));
        result.expect("wire wave 4 shape must bind a and b");
    }

    #[test]
    fn wave_4_regression_complete_row_seed_skips_read_prefix() {
        use gleaph_graph_kernel::plan_exec::{
            SeedBindingsWire, SeedRelationWire, SeedRowWire, SeedVertexBinding,
        };
        use leaph_gql::{parser, type_check::NoSchema};
        use leaph_gql_planner::build_block_plan_with_schema;
        use leaph_gql_planner::wire::encode_block_plans;
        use std::collections::BTreeMap;

        let store = GraphStore::new();

        // Create the two endpoint posts directly so we know their local vertex ids.
        let a_id = store
            .insert_vertex_named(
                ["Post"],
                [
                    ("demo_id", Value::Uint64(4284)),
                    ("demo_graph", Value::Text("social".into())),
                ],
            )
            .expect("insert post a");
        let b_id = store
            .insert_vertex_named(
                ["Post"],
                [
                    ("demo_id", Value::Uint64(284)),
                    ("demo_graph", Value::Text("social".into())),
                ],
            )
            .expect("insert post b");

        let mut p = BTreeMap::new();
        p.insert("a_demo_id".to_string(), Value::Uint64(4284));
        p.insert("b_demo_id".to_string(), Value::Uint64(284));
        let gql = "MATCH (a:Post {demo_id: $a_demo_id, demo_graph: 'social'}), (b:Post {demo_id: $b_demo_id, demo_graph: 'social'}) RETURN a NEXT INSERT (a)-[:REPLY_TO {demo_edge_id: 'r', demo_kind: 'reply'}]->(b)";
        let program = parser::parse(gql).unwrap();
        let block = program
            .transaction_activity
            .as_ref()
            .unwrap()
            .body
            .as_ref()
            .unwrap();
        let plan = build_block_plan_with_schema(block, None, &NoSchema).unwrap();
        let blob = encode_block_plans(&[plan], true).expect("encode plan");

        let seeds = SeedBindingsWire::Relation(SeedRelationWire {
            entries: Vec::new(),
            rows: vec![SeedRowWire {
                vertex_bindings: vec![
                    SeedVertexBinding {
                        variable: "a".into(),
                        local_vertex_id: u32::try_from(u64::from(a_id)).unwrap(),
                        required_vertex_label_ids: Vec::new(),
                    },
                    SeedVertexBinding {
                        variable: "b".into(),
                        local_vertex_id: u32::try_from(u64::from(b_id)).unwrap(),
                        required_vertex_label_ids: Vec::new(),
                    },
                ],
                float64_bindings: Vec::new(),
            }],
            complete_prefix_rows: true,
        });

        let result = pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &p,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: Some(seeds),
                mutation_id: Some(1.into()),
                walk: None,
            },
            &blob,
        ));
        result.expect("complete row seed must insert REPLY_TO edge");
    }

    #[test]
    fn wave_4_complete_row_seed_skips_index_scan_prefix_without_index_client() {
        // The production feed-edge plan has IndexScan arms (demo_id indexed). With complete rows
        // the read phase must skip those scans entirely: no index client is attached, so the old
        // path failed with `IndexScan(no index client)` instead of inserting the edge.
        use gleaph_graph_kernel::plan_exec::{
            SeedBindingsWire, SeedRelationWire, SeedRowWire, SeedVertexBinding,
        };
        use leaph_gql::{parser, type_check::NoSchema};
        use leaph_gql_planner::build_block_plan_with_schema;
        use leaph_gql_planner::plan::PlanOp;
        use leaph_gql_planner::stats::TableStats;
        use leaph_gql_planner::wire::encode_block_plans;
        use std::collections::BTreeMap;

        let store = GraphStore::new();

        let a_id = store
            .insert_vertex_named(
                ["Post"],
                [
                    ("demo_id", Value::Uint64(4284)),
                    ("demo_graph", Value::Text("social".into())),
                ],
            )
            .expect("insert post a");
        let b_id = store
            .insert_vertex_named(
                ["Post"],
                [
                    ("demo_id", Value::Uint64(284)),
                    ("demo_graph", Value::Text("social".into())),
                ],
            )
            .expect("insert post b");

        let mut p = BTreeMap::new();
        p.insert("a_demo_id".to_string(), Value::Uint64(4284));
        p.insert("b_demo_id".to_string(), Value::Uint64(284));
        let gql = "MATCH (a:Post {demo_id: $a_demo_id, demo_graph: 'social'}), (b:Post {demo_id: $b_demo_id, demo_graph: 'social'}) RETURN a NEXT INSERT (a)-[:REPLY_TO {demo_edge_id: 'r', demo_kind: 'reply'}]->(b)";
        let program = parser::parse(gql).unwrap();
        let block = program
            .transaction_activity
            .as_ref()
            .unwrap()
            .body
            .as_ref()
            .unwrap();
        let mut stats = TableStats::default();
        stats
            .indexed_vertex_properties
            .insert("demo_id".to_string());
        let plan = build_block_plan_with_schema(block, Some(&stats), &NoSchema).unwrap();
        assert!(
            plan.ops().iter().any(|op| {
                matches!(
                    op,
                    PlanOp::CartesianProduct { left, right }
                        if left.iter().chain(right.iter()).any(|arm_op| {
                            matches!(arm_op, PlanOp::IndexScan { .. })
                        })
                )
            }),
            "test plan must be a CartesianProduct with IndexScan arms"
        );
        let blob = encode_block_plans(&[plan], true).expect("encode plan");

        let seeds = SeedBindingsWire::Relation(SeedRelationWire {
            entries: Vec::new(),
            rows: vec![SeedRowWire {
                vertex_bindings: vec![
                    SeedVertexBinding {
                        variable: "a".into(),
                        local_vertex_id: u32::try_from(u64::from(a_id)).unwrap(),
                        required_vertex_label_ids: Vec::new(),
                    },
                    SeedVertexBinding {
                        variable: "b".into(),
                        local_vertex_id: u32::try_from(u64::from(b_id)).unwrap(),
                        required_vertex_label_ids: Vec::new(),
                    },
                ],
                float64_bindings: Vec::new(),
            }],
            complete_prefix_rows: true,
        });

        let result = pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &p,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                // No index client: IndexScan arms must be skipped by the complete-row seed.
                execution: GqlExecutionContext::default(),
                seeds: Some(seeds),
                mutation_id: Some(1.into()),
                walk: None,
            },
            &blob,
        ));
        result.expect("complete row seed must skip IndexScan arms and insert REPLY_TO edge");
    }
    #[test]
    fn wave_4_complete_row_seed_drops_stale_property_value() {
        use gleaph_graph_kernel::plan_exec::{
            SeedBindingsWire, SeedRelationWire, SeedRowWire, SeedVertexBinding,
        };
        use leaph_gql::{parser, type_check::NoSchema};
        use leaph_gql_planner::build_block_plan_with_schema;
        use leaph_gql_planner::wire::encode_block_plans;
        use std::collections::BTreeMap;

        let store = GraphStore::new();

        let a_id = store
            .insert_vertex_named(
                ["Post"],
                [
                    ("demo_id", Value::Uint64(4284)),
                    ("demo_graph", Value::Text("social".into())),
                ],
            )
            .expect("insert post a");
        let b_id = store
            .insert_vertex_named(
                ["Post"],
                [
                    ("demo_id", Value::Uint64(284)),
                    ("demo_graph", Value::Text("social".into())),
                ],
            )
            .expect("insert post b");

        // Stale the canonical demo_id on `a` after the seed was produced.
        store
            .set_vertex_property(
                a_id,
                crate::test_labels::property_id_for_name("demo_id"),
                Value::Uint64(9999),
            )
            .expect("stale demo_id");

        let mut p = BTreeMap::new();
        p.insert("a_demo_id".to_string(), Value::Uint64(4284));
        p.insert("b_demo_id".to_string(), Value::Uint64(284));
        let gql = "MATCH (a:Post {demo_id: $a_demo_id, demo_graph: 'social'}), (b:Post {demo_id: $b_demo_id, demo_graph: 'social'}) RETURN a NEXT INSERT (a)-[:REPLY_TO {demo_edge_id: 'r', demo_kind: 'reply'}]->(b)";
        let program = parser::parse(gql).unwrap();
        let block = program
            .transaction_activity
            .as_ref()
            .unwrap()
            .body
            .as_ref()
            .unwrap();
        let plan = build_block_plan_with_schema(block, None, &NoSchema).unwrap();
        let blob = encode_block_plans(&[plan], true).expect("encode plan");

        let seeds = SeedBindingsWire::Relation(SeedRelationWire {
            entries: Vec::new(),
            rows: vec![SeedRowWire {
                vertex_bindings: vec![
                    SeedVertexBinding {
                        variable: "a".into(),
                        local_vertex_id: u32::try_from(u64::from(a_id)).unwrap(),
                        required_vertex_label_ids: Vec::new(),
                    },
                    SeedVertexBinding {
                        variable: "b".into(),
                        local_vertex_id: u32::try_from(u64::from(b_id)).unwrap(),
                        required_vertex_label_ids: Vec::new(),
                    },
                ],
                float64_bindings: Vec::new(),
            }],
            complete_prefix_rows: true,
        });

        let result = pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &p,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: Some(seeds),
                mutation_id: Some(1.into()),
                walk: None,
            },
            &blob,
        ))
        .expect("execution should complete");
        assert_eq!(
            result.row_count, 0,
            "stale property value must drop the row"
        );
    }

    #[test]
    fn wave_4_complete_row_seed_drops_missing_label() {
        use gleaph_graph_kernel::plan_exec::{
            SeedBindingsWire, SeedRelationWire, SeedRowWire, SeedVertexBinding,
        };
        use leaph_gql::{parser, type_check::NoSchema};
        use leaph_gql_planner::build_block_plan_with_schema;
        use leaph_gql_planner::wire::encode_block_plans;
        use std::collections::BTreeMap;

        let store = GraphStore::new();

        let a_id = store
            .insert_vertex_named(
                ["Post"],
                [
                    ("demo_id", Value::Uint64(4284)),
                    ("demo_graph", Value::Text("social".into())),
                ],
            )
            .expect("insert post a");
        let b_id = store
            .insert_vertex_named(
                ["Post"],
                [
                    ("demo_id", Value::Uint64(284)),
                    ("demo_graph", Value::Text("social".into())),
                ],
            )
            .expect("insert post b");

        // Remove the Post label from `a` after the seed was produced.
        let post_label_id = store
            .vertex_labels(a_id)
            .into_iter()
            .find(|label| *label == crate::test_labels::vertex_label_id_for_name("Post"))
            .expect("Post label");
        store
            .remove_vertex_label(a_id, post_label_id)
            .expect("fixture label removal");

        let mut p = BTreeMap::new();
        p.insert("a_demo_id".to_string(), Value::Uint64(4284));
        p.insert("b_demo_id".to_string(), Value::Uint64(284));
        let gql = "MATCH (a:Post {demo_id: $a_demo_id, demo_graph: 'social'}), (b:Post {demo_id: $b_demo_id, demo_graph: 'social'}) RETURN a NEXT INSERT (a)-[:REPLY_TO {demo_edge_id: 'r', demo_kind: 'reply'}]->(b)";
        let program = parser::parse(gql).unwrap();
        let block = program
            .transaction_activity
            .as_ref()
            .unwrap()
            .body
            .as_ref()
            .unwrap();
        let plan = build_block_plan_with_schema(block, None, &NoSchema).unwrap();
        let blob = encode_block_plans(&[plan], true).expect("encode plan");

        let seeds = SeedBindingsWire::Relation(SeedRelationWire {
            entries: Vec::new(),
            rows: vec![SeedRowWire {
                vertex_bindings: vec![
                    SeedVertexBinding {
                        variable: "a".into(),
                        local_vertex_id: u32::try_from(u64::from(a_id)).unwrap(),
                        required_vertex_label_ids: Vec::new(),
                    },
                    SeedVertexBinding {
                        variable: "b".into(),
                        local_vertex_id: u32::try_from(u64::from(b_id)).unwrap(),
                        required_vertex_label_ids: Vec::new(),
                    },
                ],
                float64_bindings: Vec::new(),
            }],
            complete_prefix_rows: true,
        });

        let result = pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &p,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: Some(seeds),
                mutation_id: Some(1.into()),
                walk: None,
            },
            &blob,
        ))
        .expect("execution should complete");
        assert_eq!(result.row_count, 0, "missing label must drop the row");
    }

    #[test]
    fn wave_4_complete_row_seed_drops_tombstoned_vertex() {
        use gleaph_graph_kernel::plan_exec::{
            SeedBindingsWire, SeedRelationWire, SeedRowWire, SeedVertexBinding,
        };
        use leaph_gql::{parser, type_check::NoSchema};
        use leaph_gql_planner::build_block_plan_with_schema;
        use leaph_gql_planner::wire::encode_block_plans;
        use std::collections::BTreeMap;

        let store = GraphStore::new();

        let a_id = store
            .insert_vertex_named(
                ["Post"],
                [
                    ("demo_id", Value::Uint64(4284)),
                    ("demo_graph", Value::Text("social".into())),
                ],
            )
            .expect("insert post a");
        let b_id = store
            .insert_vertex_named(
                ["Post"],
                [
                    ("demo_id", Value::Uint64(284)),
                    ("demo_graph", Value::Text("social".into())),
                ],
            )
            .expect("insert post b");

        // Delete vertex a so it becomes a tombstone; seed hydration will already drop it, but
        // this test guards the end-to-end path.
        store.detach_delete_vertex(a_id).expect("delete a");

        let mut p = BTreeMap::new();
        p.insert("a_demo_id".to_string(), Value::Uint64(4284));
        p.insert("b_demo_id".to_string(), Value::Uint64(284));
        let gql = "MATCH (a:Post {demo_id: $a_demo_id, demo_graph: 'social'}), (b:Post {demo_id: $b_demo_id, demo_graph: 'social'}) RETURN a NEXT INSERT (a)-[:REPLY_TO {demo_edge_id: 'r', demo_kind: 'reply'}]->(b)";
        let program = parser::parse(gql).unwrap();
        let block = program
            .transaction_activity
            .as_ref()
            .unwrap()
            .body
            .as_ref()
            .unwrap();
        let plan = build_block_plan_with_schema(block, None, &NoSchema).unwrap();
        let blob = encode_block_plans(&[plan], true).expect("encode plan");

        let seeds = SeedBindingsWire::Relation(SeedRelationWire {
            entries: Vec::new(),
            rows: vec![SeedRowWire {
                vertex_bindings: vec![
                    SeedVertexBinding {
                        variable: "a".into(),
                        local_vertex_id: u32::try_from(u64::from(a_id)).unwrap(),
                        required_vertex_label_ids: Vec::new(),
                    },
                    SeedVertexBinding {
                        variable: "b".into(),
                        local_vertex_id: u32::try_from(u64::from(b_id)).unwrap(),
                        required_vertex_label_ids: Vec::new(),
                    },
                ],
                float64_bindings: Vec::new(),
            }],
            complete_prefix_rows: true,
        });

        let result = pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &p,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: Some(seeds),
                mutation_id: Some(1.into()),
                walk: None,
            },
            &blob,
        ))
        .expect("execution should complete");
        assert_eq!(result.row_count, 0, "tombstoned vertex must drop the row");
    }

    #[test]
    fn wave_4_complete_row_seed_intersection_filters_stale_arm() {
        use gleaph_graph_kernel::plan_exec::{
            SeedBindingsWire, SeedRelationWire, SeedRowWire, SeedVertexBinding,
        };
        use leaph_gql::{parser, type_check::NoSchema};
        use leaph_gql_planner::build_block_plan_with_schema;
        use leaph_gql_planner::wire::encode_block_plans;
        use std::collections::BTreeMap;

        let store = GraphStore::new();

        let a_id = store
            .insert_vertex_named(
                ["Post"],
                [
                    ("demo_id", Value::Uint64(4284)),
                    ("demo_graph", Value::Text("social".into())),
                    ("topic", Value::Text("ic".into())),
                ],
            )
            .expect("insert post a");
        let b_id = store
            .insert_vertex_named(
                ["Post"],
                [
                    ("demo_id", Value::Uint64(284)),
                    ("demo_graph", Value::Text("social".into())),
                ],
            )
            .expect("insert post b");

        // Stale the `topic` arm of an intersection while demo_id stays correct.
        store
            .set_vertex_property(
                a_id,
                crate::test_labels::property_id_for_name("topic"),
                Value::Text("other".into()),
            )
            .expect("stale topic");

        let mut p = BTreeMap::new();
        p.insert("a_demo_id".to_string(), Value::Uint64(4284));
        p.insert("a_topic".to_string(), Value::Text("ic".into()));
        p.insert("b_demo_id".to_string(), Value::Uint64(284));
        let gql = "MATCH (a:Post {demo_id: $a_demo_id, topic: $a_topic, demo_graph: 'social'}), (b:Post {demo_id: $b_demo_id, demo_graph: 'social'}) RETURN a NEXT INSERT (a)-[:REPLY_TO {demo_edge_id: 'r', demo_kind: 'reply'}]->(b)";
        let program = parser::parse(gql).unwrap();
        let block = program
            .transaction_activity
            .as_ref()
            .unwrap()
            .body
            .as_ref()
            .unwrap();
        let plan = build_block_plan_with_schema(block, None, &NoSchema).unwrap();
        let blob = encode_block_plans(&[plan], true).expect("encode plan");

        let seeds = SeedBindingsWire::Relation(SeedRelationWire {
            entries: Vec::new(),
            rows: vec![SeedRowWire {
                vertex_bindings: vec![
                    SeedVertexBinding {
                        variable: "a".into(),
                        local_vertex_id: u32::try_from(u64::from(a_id)).unwrap(),
                        required_vertex_label_ids: Vec::new(),
                    },
                    SeedVertexBinding {
                        variable: "b".into(),
                        local_vertex_id: u32::try_from(u64::from(b_id)).unwrap(),
                        required_vertex_label_ids: Vec::new(),
                    },
                ],
                float64_bindings: Vec::new(),
            }],
            complete_prefix_rows: true,
        });

        let result = pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &p,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: Some(seeds),
                mutation_id: Some(1.into()),
                walk: None,
            },
            &blob,
        ))
        .expect("execution should complete");
        assert_eq!(
            result.row_count, 0,
            "stale intersection arm must drop the row"
        );
    }

    #[test]
    fn wave_4_complete_row_seed_keeps_matching_product_rows() {
        use gleaph_graph_kernel::plan_exec::{
            SeedBindingsWire, SeedRelationWire, SeedRowWire, SeedVertexBinding,
        };
        use leaph_gql::{parser, type_check::NoSchema};
        use leaph_gql_planner::build_block_plan_with_schema;
        use leaph_gql_planner::wire::encode_block_plans;
        use std::collections::BTreeMap;

        let store = GraphStore::new();

        // Two source posts and two target posts; only (a1,b1) matches the parameter filters.
        let a1 = store
            .insert_vertex_named(
                ["Post"],
                [
                    ("demo_id", Value::Uint64(1)),
                    ("demo_graph", Value::Text("social".into())),
                ],
            )
            .expect("insert a1");
        let a2 = store
            .insert_vertex_named(
                ["Post"],
                [
                    ("demo_id", Value::Uint64(2)),
                    ("demo_graph", Value::Text("social".into())),
                ],
            )
            .expect("insert a2");
        let b1 = store
            .insert_vertex_named(
                ["Post"],
                [
                    ("demo_id", Value::Uint64(3)),
                    ("demo_graph", Value::Text("social".into())),
                ],
            )
            .expect("insert b1");
        let b2 = store
            .insert_vertex_named(
                ["Post"],
                [
                    ("demo_id", Value::Uint64(4)),
                    ("demo_graph", Value::Text("social".into())),
                ],
            )
            .expect("insert b2");

        let mut p = BTreeMap::new();
        p.insert("a_demo_id".to_string(), Value::Uint64(1));
        p.insert("b_demo_id".to_string(), Value::Uint64(3));
        let gql = "MATCH (a:Post {demo_id: $a_demo_id, demo_graph: 'social'}), (b:Post {demo_id: $b_demo_id, demo_graph: 'social'}) RETURN a NEXT INSERT (a)-[:REPLY_TO {demo_edge_id: 'r', demo_kind: 'reply'}]->(b)";
        let program = parser::parse(gql).unwrap();
        let block = program
            .transaction_activity
            .as_ref()
            .unwrap()
            .body
            .as_ref()
            .unwrap();
        let plan = build_block_plan_with_schema(block, None, &NoSchema).unwrap();
        let blob = encode_block_plans(&[plan], true).expect("encode plan");

        let seeds = SeedBindingsWire::Relation(SeedRelationWire {
            entries: Vec::new(),
            rows: vec![
                SeedRowWire {
                    vertex_bindings: vec![
                        SeedVertexBinding {
                            variable: "a".into(),
                            local_vertex_id: u32::try_from(u64::from(a1)).unwrap(),
                            required_vertex_label_ids: Vec::new(),
                        },
                        SeedVertexBinding {
                            variable: "b".into(),
                            local_vertex_id: u32::try_from(u64::from(b1)).unwrap(),
                            required_vertex_label_ids: Vec::new(),
                        },
                    ],
                    float64_bindings: Vec::new(),
                },
                SeedRowWire {
                    vertex_bindings: vec![
                        SeedVertexBinding {
                            variable: "a".into(),
                            local_vertex_id: u32::try_from(u64::from(a2)).unwrap(),
                            required_vertex_label_ids: Vec::new(),
                        },
                        SeedVertexBinding {
                            variable: "b".into(),
                            local_vertex_id: u32::try_from(u64::from(b2)).unwrap(),
                            required_vertex_label_ids: Vec::new(),
                        },
                    ],
                    float64_bindings: Vec::new(),
                },
            ],
            complete_prefix_rows: true,
        });

        pollster::block_on(run_wire_plan_last_read_row_count(
            WirePlanRun {
                store: &store,
                parameters: &p,
                mode: GqlCanisterExecutionMode::Update,
                index: None,
                execution: GqlExecutionContext::default(),
                seeds: Some(seeds),
                mutation_id: Some(1.into()),
                walk: None,
            },
            &blob,
        ))
        .expect("execution should complete");
        let reply_edges = |vid| GraphStore::new().directed_out_edges(vid).unwrap().len();
        assert_eq!(
            reply_edges(a1) + reply_edges(a2),
            1,
            "only the supplied row matching the read-prefix filters must mutate"
        );
    }
}

#[cfg(test)]
mod journal_mode_tests {
    use super::JournalMode;

    #[test]
    fn journal_modes_cover_only_the_four_real_execution_shapes() {
        assert!(!JournalMode::Disabled.checks_replay());
        assert!(!JournalMode::Disabled.writes_incomplete());
        assert!(!JournalMode::Disabled.writes_complete());

        assert!(JournalMode::CheckOnly.checks_replay());
        assert!(!JournalMode::CheckOnly.writes_incomplete());
        assert!(!JournalMode::CheckOnly.writes_complete());

        assert!(JournalMode::CompleteOnly.checks_replay());
        assert!(!JournalMode::CompleteOnly.writes_incomplete());
        assert!(JournalMode::CompleteOnly.writes_complete());

        assert!(JournalMode::CompleteAndIncomplete.checks_replay());
        assert!(JournalMode::CompleteAndIncomplete.writes_incomplete());
        assert!(JournalMode::CompleteAndIncomplete.writes_complete());
    }
}
