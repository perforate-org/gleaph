//! Router-side execution of planner-lowered [`PlanOp::TextScan`] seed ops (plan 0297).
//!
//! Division of labor (plan 0297 planner-lowering): `leaph-gql`/`gql-planner` lower covered
//! `text_score(...)` uses into a leading [`PlanOp::TextScan`] with a structured
//! [`TextScanMode`] — this module is the Router-owned execution authority for that op. It
//! resolves the definition against the TEXT catalog (`Ready` + attached canister only;
//! anything else resolves as "function unknown" fail-closed), dispatches the definition
//! canister's `search` endpoint as a same-subnet composite query, merges hits under the
//! deterministic `(score desc, key asc)` contract, and seeds the plan flow exactly where the
//! op sits. A projected aliased `text_score` call that survived lowering is rewritten to the
//! seeded score binding, so the graph executor never evaluates the function.
//!
//! Both landed modes execute: `TopK { limit }` delivers the top-k ranked prefix; `Threshold
//! { cmp, bound }` keeps the hits whose engine score satisfies the comparison inside the
//! bounded search window (completeness beyond the window is marked truncated). The compound
//! `ThresholdTopK { cmp, bound, limit }` mode (plan 0329) retains the threshold on the
//! score-ranked window FIRST, then truncates to the limit — the top-k of the
//! threshold-filtered set, since `search` returns the score-ranked top-N window.

use crate::gql::DispatchRequest;
use std::collections::{BTreeMap, HashSet};

use gleaph_graph_kernel::entry::{GraphId, VertexLabelId};
use gleaph_graph_kernel::federation::ShardId;
use gleaph_graph_kernel::plan_exec::{
    GqlExecutionMode, GqlQueryResult, SeedFloat64Binding, SeedRelationWire, SeedRowWire,
    SeedVertexBinding,
};
use gleaph_graph_kernel::provisioning::init_args::TextPositions;
use gleaph_graph_kernel::text_wire::text_score_value;
use leaph_gql::GroupKey;
use leaph_gql::ast::{CmpOp, Expr, ExprKind};
use leaph_gql_planner::plan::{
    NodeLabelRef, PhysicalPlan, PlanOp, ProjectColumn, ScanValue, TextMatch, TextQuery,
    TextScanMode, TextTopkRank,
};
pub(crate) use leaph_gql_planner::text_scan::plan_mentions_text_score;
use leaph_gql_planner::text_scan::{
    contains_text_scan, expr_mentions_text_score, is_text_score_call, op_mentions_text_score,
    text_score_call_match,
};

use candid::Encode;

use crate::RouterStore;
use crate::facade::stable::text_index_catalog::{self, TextIndexDefRecord};
use crate::state::RouterError;

/// The text canister's ranked search for `matching`: `#[query] fn search(query: String,
/// k: u32)` or its phrase twin `search_phrase`, same arguments and hits.
#[cfg(target_family = "wasm")]
fn text_search_method(matching: TextMatch) -> &'static str {
    match matching {
        TextMatch::Terms => "search",
        TextMatch::Phrase => "search_phrase",
    }
}

/// The text canister's candidate-scoped search for `matching`: `#[query] fn
/// search_candidates(query, keys)` or its phrase twin `search_phrase_candidates`.
/// Controller-guarded on wasm; the native stub fails closed (plan 0344).
#[cfg(target_family = "wasm")]
fn text_search_candidates_method(matching: TextMatch) -> &'static str {
    match matching {
        TextMatch::Terms => "search_candidates",
        TextMatch::Phrase => "search_phrase_candidates",
    }
}

/// Admission cap on authorized prefix rows admitted into candidate scoring: one per candidate
/// key, so a prefix that binds each document once fills the TEXT-side key cap exactly. The
/// prefix runs with a row limit one past it, so a larger prefix shows itself without running whole.
const MAX_CANDIDATE_PREFIX_ROWS: usize = MAX_CANDIDATE_KEYS;
/// Admission cap on the encoded prefix payload admitted into candidate scoring.
const MAX_CANDIDATE_PREFIX_BYTES: usize = 1024 * 1024;
/// Admission cap on user (non-identity) columns in the retained prefix projection.
const MAX_CANDIDATE_USER_COLUMNS: usize = 16;
/// Admission cap on distinct TEXT candidate keys per call, shared with the canister.
use gleaph_graph_kernel::text_wire::MAX_CANDIDATE_KEYS;
/// Admission cap on the encoded `search_candidates` argument payload: room for a full key set
/// (eight bytes a key) beside a longest query.
const MAX_CANDIDATE_CALL_BYTES: usize = 64 * 1024;
const _: () = assert!(MAX_CANDIDATE_CALL_BYTES >= MAX_CANDIDATE_KEYS * 8 + 8 * 1024);
/// Internal prefix-projection alias carrying `ELEMENT_ID(scored variable)`.
const CANDIDATE_ID_ALIAS: &str = "__gleaph_cid";
/// Internal prefix-projection alias carrying `ELEMENT_ID(second variable)` for the
/// two-variable dual-score slice. Projected only then; the same-variable slice
/// reuses the single identity column.
const CANDIDATE_ID_ALIAS_2: &str = "__gleaph_cid2";
/// Internal prefix-projection alias prefix for retained user columns.
const CANDIDATE_COLUMN_ALIAS_PREFIX: &str = "__gleaph_c";

/// The most hits one TEXT `search` call answers; a deepening round asks for at most this many.
use gleaph_graph_kernel::text_wire::MAX_SEARCH_K;

// ════════════════════════════════════════════════════════════════════════════════
// Entry point
// ════════════════════════════════════════════════════════════════════════════════

/// Execute a read plan whose leading operator is a lowered [`PlanOp::TextScan`].
///
/// Returns `Ok(None)` when the plan contains no `TextScan`, letting the caller fall through
/// to normal dispatch. An unlowered residual `text_score` mention (no scan) fails closed
/// here with an explicit unsupported-shape error instead of reaching the graph executor.
pub(crate) async fn try_execute_gql_text_scan(
    entry: crate::gql_search::SearchEntry<'_>,
    fusion: Option<&[String]>,
) -> Result<Option<GqlQueryResult>, RouterError> {
    let crate::gql_search::SearchEntry { plan, mode, .. } = entry;
    let has_scan = contains_text_scan(plan.ops());
    if !has_scan && !plan_mentions_text_score(plan) {
        return Ok(None);
    }

    if mode != GqlExecutionMode::Query {
        return Err(RouterError::InvalidArgument(
            "text_score lowering only supports query mode in this slice".into(),
        ));
    }
    if plan.has_dml() {
        return Err(RouterError::InvalidArgument(
            "text_score is not supported in mutation programs in this slice".into(),
        ));
    }
    if !has_scan {
        return Err(RouterError::InvalidArgument(
            "text_score requires a covered TEXT index scan; this shape did not lower into a TextScan and is not supported in this slice".into(),
        ));
    }
    // A TextScan AFTER a traversal prefix is the plan 0344 candidate barrier: the
    // fully authorized prefix runs first and only its rows are scored.
    if !matches!(plan.ops().first(), Some(PlanOp::TextScan { .. })) {
        if fusion.is_some() {
            return Err(RouterError::InvalidArgument(
                "text fusion requires a leading TextScan in this slice".into(),
            ));
        }
        return execute_candidate_text_scan(entry).await.map(Some);
    }
    execute_leading_text_scan(entry, fusion).await.map(Some)
}

/// Execute a plan whose first operator is the `TextScan`: TEXT ranks over the whole index and
/// seeds the rest of the plan, widening round by round until the plan's filters keep the window.
async fn execute_leading_text_scan(
    entry: crate::gql_search::SearchEntry<'_>,
    fusion: Option<&[String]>,
) -> Result<GqlQueryResult, RouterError> {
    let crate::gql_search::SearchEntry {
        plan,
        graph_id,
        params_blob,
        mode,
        store,
        caller,
        ..
    } = entry;
    let shape = analyze_text_scan_shape(plan, graph_id, store)?;
    let params = gleaph_gql_ic::wire::decode_gql_params_blob(params_blob).map_err(|e| {
        RouterError::InvalidArgument(format!("failed to decode GQL parameters: {e}"))
    })?;
    let query = resolve_scan_query(shape.query.text(), &params)?;
    let matching = shape.query.matching();

    // Planning-visible definitions are always `Ready` with an attached canister; anything
    // else is absent by contract, which resolves as "function unknown" fail-closed.
    let def = resolve_text_index(graph_id, shape.label_id, shape.property_id, matching)?;
    let target = def
        .target
        .expect("planning-visible text definitions always carry a target");

    // One text canister serves exactly its home shard's doc-key space, so multi-shard
    // fan-out stays deferred rather than silently returning partial results.
    let shards = store.list_live_shards_for_graph_id(graph_id)?;
    let [shard] = shards.as_slice() else {
        return Err(RouterError::Conflict(format!(
            "text_score requires a single live shard for this graph; {} live shards are not supported until multi-shard text fan-out lands",
            shards.len()
        )));
    };

    // Fused properties: each extra property's own TEXT index is searched with the same query at
    // the same width and its score is summed into the primary hit for the same document key.
    let mut targets = vec![target];
    if let Some(properties) = fusion {
        for property_id in resolve_fusion_properties(properties, &shape, graph_id, store)? {
            let extra_def = resolve_text_index(graph_id, shape.label_id, property_id, matching)?;
            targets.push(
                extra_def
                    .target
                    .expect("planning-visible text definitions always carry a target"),
            );
        }
    }
    for target in &targets {
        let _ = crate::text_sync::admin_flush_text_canister(*target).await;
    }

    let want = LeadingWant::resolve(&shape.mode, shape.skip, &params)?;
    let executable_plan = rewrite_executable_plan(
        plan,
        shape.project_op_index,
        shape.alias.as_deref(),
        shape.skip_op_index,
    )?;
    let executable_plan_blob =
        leaph_gql_planner::wire::encode_block_plans(std::slice::from_ref(&executable_plan), false)
            .map_err(|e| RouterError::InvalidArgument(e.to_string()))?;

    // The TEXT index ranks without the plan's filters (and without the caller's grants), so the
    // filtered rows can fall short of the window: widen the TEXT request round by round until
    // they fill it, TEXT runs out of hits, or the request stops growing (ADR 0141).
    let mut rounds = crate::deepening::Rounds::new(want.first_request(), MAX_SEARCH_K);
    loop {
        let request = rounds.request_size();
        let mut hits = Vec::new();
        let mut exhausted = true;
        for target in &targets {
            let found = text_canister_search(*target, matching, query.clone(), request)
                .await
                .map_err(RouterError::Internal)?;
            exhausted &= found.len() < request as usize;
            merge_fused_hits(&mut hits, found);
        }
        if let Some((cmp, bound)) = want.threshold() {
            let ranked = hits.len();
            retain_threshold(&mut hits, cmp, bound);
            // One index ranks best first, so a hit under the bound means every hit over it is
            // already here. Fused sums carry no such order across the indexes.
            exhausted |= targets.len() == 1 && hits.len() < ranked;
        }
        let last_round = exhausted || !rounds.advance();
        // A threshold without a row count asks the graph only once, for the final hits.
        if !last_round && want.window().is_none() {
            continue;
        }

        let seeds_by_shard = build_text_scan_seeds(
            &shape.binding,
            shape.alias.as_deref(),
            &[def.label_id],
            shard.shard_id,
            &hits,
        )?;
        let mut result =
            crate::gql_search::dispatch_search_read_plan(crate::gql_search::SearchReadPlan {
                graph_id,
                stripped_plan_blob: &executable_plan_blob,
                stripped_plan: &executable_plan,
                seeds_by_shard,
                params_blob,
                mode,
                store,
                caller,
            })
            .await?;
        let filled = want
            .window()
            .is_some_and(|window| result.row_count >= u64::from(window));
        if !(filled || last_round) {
            continue;
        }
        if let Some(window) = want.window() {
            crate::gql_search::window_result_rows(
                &mut result,
                shape.skip,
                window.saturating_sub(shape.skip),
            )?;
        }
        // Short of the window with hits left in TEXT: the answer is incomplete.
        return Ok(result.with_truncated(!(filled || exhausted)));
    }
}

/// What the leading scan must deliver: a ranked row window, or every hit over a threshold.
#[derive(Clone, Copy, Debug, PartialEq)]
enum LeadingWant {
    /// The best `window` rows (OFFSET included), optionally only among hits over a threshold.
    Rows {
        window: u32,
        threshold: Option<(CmpOp, f64)>,
    },
    /// Every hit whose score passes the threshold.
    Threshold { cmp: CmpOp, bound: f64 },
}

impl LeadingWant {
    /// The want of `mode`, whose limit already counts the `skip` rows of a fused OFFSET.
    fn resolve(
        mode: &TextScanMode,
        skip: u32,
        params: &BTreeMap<String, leaph_gql::Value>,
    ) -> Result<Self, RouterError> {
        let want = match mode {
            TextScanMode::TopK { limit, .. } => Self::Rows {
                window: resolve_scan_limit(limit, params)?,
                threshold: None,
            },
            TextScanMode::Threshold { cmp, bound } => Self::Threshold {
                cmp: *cmp,
                bound: resolve_scan_bound(bound, params)?,
            },
            // The threshold applies to the ranked hits first, then the window: the top-k of the
            // threshold-filtered set (plan 0329).
            TextScanMode::ThresholdTopK {
                cmp, bound, limit, ..
            } => Self::Rows {
                window: resolve_scan_limit(limit, params)?,
                threshold: Some((*cmp, resolve_scan_bound(bound, params)?)),
            },
        };
        if let Self::Rows { window, .. } = want
            && window < skip
        {
            return Err(RouterError::InvalidArgument(
                "text_score window is narrower than its OFFSET".into(),
            ));
        }
        Ok(want)
    }

    /// The row window, `None` for a bare threshold.
    fn window(self) -> Option<u32> {
        match self {
            Self::Rows { window, .. } => Some(window),
            Self::Threshold { .. } => None,
        }
    }

    /// The score threshold hits must pass, if any.
    fn threshold(self) -> Option<(CmpOp, f64)> {
        match self {
            Self::Rows { threshold, .. } => threshold,
            Self::Threshold { cmp, bound } => Some((cmp, bound)),
        }
    }

    /// The first round's request: the window itself (every row may survive the filters), or as
    /// many hits as TEXT answers for a bare threshold, which needs all of them anyway.
    fn first_request(self) -> u32 {
        self.window().unwrap_or(MAX_SEARCH_K)
    }
}

// ════════════════════════════════════════════════════════════════════════════════
// Candidate-scoped non-leading text_score (plan 0344)
// ════════════════════════════════════════════════════════════════════════════════

/// Analyzed candidate barrier: everything the Router needs without catalog access.
/// Barrier ranking mode: row-capped top-k, or uncapped threshold filtering.
#[derive(Clone, Copy)]
enum CandidateBarrierMode {
    /// Deliver the `limit` rows under the `rank` contract (`TopK` scan mode).
    TopK { limit: u32, rank: TextTopkRank },
    /// Keep every row whose candidate score satisfies `cmp bound` (`Threshold`
    /// scan mode). Candidate scoring is all-match, so filtering is complete and
    /// the result is never truncated.
    Threshold { cmp: CmpOp, bound: f64 },
    /// Keep the `limit` rows of the threshold-filtered set under the `rank`
    /// contract (`ThresholdTopK` scan mode fused after a prefix). The threshold
    /// applies first on the complete candidate hit set, then ranking truncates —
    /// the candidate-scoped plan 0329 order — so the result is exact and never
    /// truncated.
    Compound {
        cmp: CmpOp,
        bound: f64,
        limit: u32,
        rank: TextTopkRank,
    },
}

/// Second residual score on a different (variable, property, label) triple:
/// slice 1 scores a distinct property of the scanned variable (same document
/// key, no second identity column); slice 2 scores a second prefix-bound
/// variable (own identity column, own label resolved from the prefix). Both
/// scores resolve their queries independently — no same-query requirement.
struct SecondBarrierScore {
    /// Second scored variable (equals the barrier variable in slice 1).
    variable: String,
    /// Second scored label name (equals the barrier label in slice 1).
    label: String,
    /// Second scored property name (resolved to an id by the caller).
    property: String,
    /// Second scored query (literal or `$param`, resolved per call) and its match kind.
    query: TextQuery,
    /// Trailing-`Project` column index holding the second residual call.
    score_col_idx: usize,
}

struct CandidateBarrierShape {
    /// Index of the barrier `TextScan` in `plan.ops()` (always > 0).
    scan_idx: usize,
    /// Index of the trailing `Project` after any duplicated late policy filters.
    project_idx: usize,
    /// Scored variable bound by the prefix.
    variable: String,
    /// Scan label / property names (resolved to ids by the caller).
    label: String,
    property: String,
    /// Scan query (literal or `$param`) and its match kind.
    query: TextQuery,
    /// Ranking mode: row-capped top-k, or uncapped threshold filtering.
    mode: CandidateBarrierMode,
    /// Rows to skip after ranking (a fused OFFSET parked as a trailing pure
    /// skip-`Limit` by the planner). Zero when the query carries no offset.
    skip: u32,
    /// The trailing `Project` carried `DISTINCT`: the execution dedups the fully
    /// projected rows (first occurrence wins, rank order preserved) before
    /// skip/take. False for the plain `RETURN` shape.
    distinct: bool,
    /// Trailing-`Project` column index holding the residual score call, when the
    /// `RETURN` projects one. A threshold-only `RETURN` carries no score column.
    score_col_idx: Option<usize>,
    /// Optional second residual score: same-variable distinct-property (slice 1)
    /// or second-variable (slice 2, own label and identity column).
    second: Option<SecondBarrierScore>,
    /// Count of retained user columns (excludes the score column).
    user_col_count: usize,
}

/// Pure shape analysis for the candidate barrier (no catalog, no I/O): exactly one
/// non-leading `TextScan` in `TopK` or `Threshold` mode, a non-empty cap-free
/// mention-free prefix, and exactly one trailing `Project` whose optional single
/// residual `text_score` call names the scanned (variable, property, query).
/// Anything else fails closed.
fn analyze_candidate_barrier_shape(
    plan: &PhysicalPlan,
    params: &BTreeMap<String, leaph_gql::Value>,
) -> Result<CandidateBarrierShape, RouterError> {
    let unsupported = |detail: &str| {
        RouterError::InvalidArgument(format!("candidate text_score unsupported: {detail}"))
    };
    let scan_positions: Vec<usize> = plan
        .ops()
        .iter()
        .enumerate()
        .filter(|(_, op)| matches!(op, PlanOp::TextScan { .. }))
        .map(|(idx, _)| idx)
        .collect();
    let [scan_idx] = scan_positions.as_slice() else {
        return Err(unsupported("exactly one TextScan is required"));
    };
    let scan_idx = *scan_idx;
    if scan_idx == 0 {
        return Err(unsupported("leading TextScan takes the seed path"));
    }
    let PlanOp::TextScan {
        variable,
        label,
        property,
        query,
        mode,
        ..
    } = &plan.ops()[scan_idx]
    else {
        unreachable!("position matched TextScan");
    };
    let mode = match mode {
        TextScanMode::TopK { limit, rank } => {
            let limit = resolve_scan_limit(limit, params)?;
            if limit == 0 || limit as usize > MAX_CANDIDATE_PREFIX_ROWS {
                return Err(unsupported(&format!(
                    "row LIMIT must be within 1..={MAX_CANDIDATE_PREFIX_ROWS}"
                )));
            }
            CandidateBarrierMode::TopK { limit, rank: *rank }
        }
        TextScanMode::Threshold { cmp, bound } => {
            let bound = resolve_scan_bound(bound, params)?;
            CandidateBarrierMode::Threshold { cmp: *cmp, bound }
        }
        TextScanMode::ThresholdTopK {
            cmp,
            bound,
            limit,
            rank,
        } => {
            let bound = resolve_scan_bound(bound, params)?;
            let limit = resolve_scan_limit(limit, params)?;
            if limit == 0 || limit as usize > MAX_CANDIDATE_PREFIX_ROWS {
                return Err(unsupported(&format!(
                    "row LIMIT must be within 1..={MAX_CANDIDATE_PREFIX_ROWS}"
                )));
            }
            CandidateBarrierMode::Compound {
                cmp: *cmp,
                bound,
                limit,
                rank: *rank,
            }
        }
    };
    let prefix = &plan.ops()[..scan_idx];
    if prefix.iter().any(|op| {
        matches!(
            op,
            PlanOp::TextScan { .. } | PlanOp::Limit { .. } | PlanOp::TopK { .. }
        ) || op_mentions_text_score(op)
            || nested_subplan_mentions(op)
    }) {
        return Err(unsupported(
            "the candidate prefix must be cap-free and mention-free",
        ));
    }
    // The tail must be the late-projected RETURN, optionally followed by the
    // planner-parked pure skip-`Limit` of a fused OFFSET. A `DISTINCT` tail is
    // accepted and carried as a flag for the execution dedup stage. Anything
    // else — a row count, a non-literal offset, a parameter — fails closed.
    // Policy lowering can leave the same late `PropertyFilter` on both sides of the
    // non-leading TextScan: one copy in the executable prefix (where Graph already applies
    // it) and one in the tail. Dropping the tail copy is safe only when the prefix contains
    // an identical predicate; a tail-only policy filter means the candidate set was never
    // authorized and must fail closed.
    let tail = &plan.ops()[scan_idx + 1..];
    let mut tail_start = 0;
    while let Some(PlanOp::PropertyFilter { predicates, stage }) = tail.get(tail_start) {
        if *stage != leaph_gql_planner::plan::PROPERTY_FILTER_STAGE_POLICY_CHAIN {
            break;
        }
        let duplicated = prefix.iter().any(|op| {
            matches!(
                op,
                PlanOp::PropertyFilter {
                    predicates: prefix_predicates,
                    ..
                } if prefix_predicates == predicates
            )
        });
        if !duplicated {
            return Err(unsupported(
                "a tail policy filter must already be applied by the candidate prefix",
            ));
        }
        tail_start += 1;
    }
    let project_idx = scan_idx + 1 + tail_start;
    let (columns, skip, distinct) = match &tail[tail_start..] {
        [PlanOp::Project { columns, distinct }] => (columns, 0, *distinct),
        [
            PlanOp::Project { columns, distinct },
            PlanOp::Limit {
                count: None,
                offset: Some(offset),
            },
        ] => (columns, resolve_skip_offset(offset)?, *distinct),
        _ => {
            return Err(unsupported(
                "only a single trailing Project, optionally followed by a pure skip Limit, is supported",
            ));
        }
    };
    // A skip after a threshold barrier stays unsupported in this slice: the
    // threshold lowering carries no TopK to fuse an OFFSET through, so no
    // planner path produces this shape — only a hand-built plan could.
    if skip > 0 && matches!(mode, CandidateBarrierMode::Threshold { .. }) {
        return Err(unsupported(
            "offset after a threshold barrier stays unsupported in this slice",
        ));
    }
    let mut score_col_idx = None;
    let mut second: Option<SecondBarrierScore> = None;
    for (idx, col) in columns.iter().enumerate() {
        if !expr_mentions_text_score(&col.expr) {
            continue;
        }
        if residual_call_matches_scan(&col.expr, variable, property, query) {
            if score_col_idx.is_some() {
                return Err(unsupported(
                    "the trailing Project carries the scanned call at most once",
                ));
            }
            score_col_idx = Some(idx);
            continue;
        }
        // Slice 1: a second bare call on the same variable with a distinct
        // property. Slice 2: a bare call on a second prefix-bound variable with
        // a label proven by the prefix. Anything else — a wrapped call, a third
        // call — fails closed.
        let Some((var2, prop2, query2)) = resolve_residual_call(&col.expr) else {
            return Err(unsupported(
                "the trailing Project carries at most the scanned call plus one bare second call",
            ));
        };
        if second.is_some() {
            return Err(unsupported(
                "the second residual call is accepted at most once",
            ));
        }
        // The second join is TopK-DESC-only in both slices: threshold and
        // compound barriers plus DISTINCT tails stay single-score and fail
        // closed, and an ASC second score would reorder the s1-ranked frame
        // the join keys off — so ASC + second rejects here.
        if !matches!(
            mode,
            CandidateBarrierMode::TopK {
                rank: TextTopkRank::ScoreDescNullsLast,
                ..
            }
        ) || distinct
        {
            return Err(unsupported(
                "a second text_score call is supported in the descending top-k form only, without DISTINCT",
            ));
        }
        if var2 == variable.to_string() {
            if prop2 == property.to_string() {
                return Err(unsupported(
                    "the second residual call must score a distinct property of the scanned variable",
                ));
            }
            second = Some(SecondBarrierScore {
                variable: var2,
                label: label.to_string(),
                property: prop2,
                query: query2,
                score_col_idx: idx,
            });
            continue;
        }
        // Slice 2: the second variable's label is proven from the barrier-free
        // prefix with the same helper the planner lowering uses. An unbound or
        // ambiguously labeled variable fails closed — the Router cannot key a
        // TEXT triple without an exact (label, property) index.
        let prefix = &plan.ops()[..scan_idx];
        let Some(label2) = leaph_gql_planner::text_scan::proven_prefix_label(prefix, &var2) else {
            return Err(unsupported(
                "the second scored variable needs a single proven label in the prefix",
            ));
        };
        second = Some(SecondBarrierScore {
            variable: var2,
            label: label2,
            property: prop2,
            query: query2,
            score_col_idx: idx,
        });
    }
    let score_cols = usize::from(score_col_idx.is_some()) + usize::from(second.is_some());
    // Optional-prefix contracts, opened slice by slice from a TopK-only and
    // single-score start (nested-keep).
    // The threshold-nested slice opens the Threshold mode with a null-drop
    // contract (SQL three-valued logic: `NULL > t` is UNKNOWN, so WHERE keeps
    // only TRUE rows). The compound-nested slice opens the Compound mode with
    // the same drop, then the mode-agnostic row window truncates the
    // scored-only set (`barrier_row_window` parks no skip for compound +
    // optional: OFFSET over a null-padded set has no stable meaning, and
    // DISTINCT over a truncated-then-deduped set would hide survivors, so
    // compound + optional admits neither). DISTINCT rides the
    // mode-agnostic rank → dedup → skip → take stage: the whole-row key is
    // null-safe (Null == Null, SQL DISTINCT semantics), so identical miss rows
    // collapse to one while scored rows keep their score-separated identity.
    if plan.ops()[..scan_idx]
        .iter()
        .any(|op| matches!(op, PlanOp::OptionalMatch { .. }))
    {
        if !matches!(
            mode,
            CandidateBarrierMode::TopK { .. }
                | CandidateBarrierMode::Threshold { .. }
                | CandidateBarrierMode::Compound { .. }
        ) {
            return Err(unsupported(
                "an OPTIONAL MATCH prefix is supported in the top-k, threshold, and compound forms only",
            ));
        }
        if second.is_some() {
            return Err(unsupported(
                "a second text_score call is unsupported with an OPTIONAL MATCH prefix",
            ));
        }
        // Compound + optional is exact-only: skip and DISTINCT would each
        // break the drop → truncate order (skip shifts the truncated set,
        // DISTINCT bypasses the row cap), so both stay rejected here while
        // the planner hoist already refuses the OFFSET shape.
        if matches!(mode, CandidateBarrierMode::Compound { .. }) && (distinct || skip != 0) {
            return Err(unsupported(
                "a compound barrier over an OPTIONAL MATCH prefix supports neither DISTINCT nor OFFSET",
            ));
        }
    }
    let user_col_count = columns.len() - score_cols;
    if user_col_count > MAX_CANDIDATE_USER_COLUMNS {
        return Err(unsupported("at most 16 retained user columns"));
    }
    Ok(CandidateBarrierShape {
        scan_idx,
        project_idx,
        variable: variable.to_string(),
        label: label.to_string(),
        property: property.to_string(),
        query: query.clone(),
        mode,
        skip,
        distinct,
        score_col_idx,
        second,
        user_col_count,
    })
}

/// The residual call must be the entire projected expression over the scanned
/// (variable, property) with a query matching the scan (literal-for-literal,
/// parameter-for-parameter).
/// Resolve a bare `text_score(v.prop, Q)` column expression into its triple.
/// Returns `None` for wrapped or malformed calls (rejected by the shape gate).
/// Pure: unit-tested without I/O.
fn resolve_residual_call(expr: &Expr) -> Option<(String, String, TextQuery)> {
    let matching = text_score_call_match(expr)?;
    let ExprKind::FunctionCall { args, distinct, .. } = &expr.kind else {
        return None;
    };
    if *distinct {
        return None;
    }
    let [target, query_arg] = args.as_slice() else {
        return None;
    };
    let ExprKind::PropertyAccess { expr, property } = &target.kind else {
        return None;
    };
    let ExprKind::Variable(variable) = &expr.kind else {
        return None;
    };
    let query = match &query_arg.kind {
        ExprKind::Literal(leaph_gql::Value::Text(text)) => {
            ScanValue::Literal(leaph_gql::Value::Text(text.clone()))
        }
        ExprKind::Parameter(name) => ScanValue::Parameter(name.as_str().into()),
        _ => return None,
    };
    Some((
        variable.clone(),
        property.clone(),
        TextQuery::new(query, matching),
    ))
}

fn residual_call_matches_scan(
    expr: &Expr,
    variable: &str,
    property: &str,
    query: &TextQuery,
) -> bool {
    if text_score_call_match(expr) != Some(query.matching()) {
        return false;
    }
    let ExprKind::FunctionCall { args, .. } = &expr.kind else {
        return false;
    };
    let [target, query_arg] = args.as_slice() else {
        return false;
    };
    let ExprKind::PropertyAccess {
        expr,
        property: prop,
    } = &target.kind
    else {
        return false;
    };
    if prop != property || !matches!(&expr.kind, ExprKind::Variable(v) if v == variable) {
        return false;
    }
    match (query.text(), &query_arg.kind) {
        (ScanValue::Literal(want), ExprKind::Literal(got)) => want == got,
        (ScanValue::Parameter(want), ExprKind::Parameter(got)) => {
            want.strip_prefix('$').unwrap_or(want.as_ref())
                == got.strip_prefix('$').unwrap_or(got.as_ref())
        }
        _ => false,
    }
}

/// One authorized prefix row: the TEXT candidate key (`None` for an OPTIONAL
/// MATCH miss — kept as a null-score row, never sent to TEXT), the optional
/// second-variable key (slice 2 only), plus retained user values.
struct CandidatePrefixRow {
    key: Option<u64>,
    key2: Option<u64>,
    values: Vec<gleaph_gql_ic::GqlWireValue>,
}

/// Join key for the second round trip (pure: unit-tested without I/O). The
/// same-variable slice reuses the shared document key (`None` for an OPTIONAL
/// MATCH miss — the caller keeps it as a null-score row); the two-variable slice
/// keys off the second variable's element id. `None` (a slice-2 row without a
/// second identity) never joins — the caller treats it as a scoreless drop.
fn second_join_key(row: &CandidatePrefixRow, two_variable: bool) -> Option<u64> {
    if two_variable { row.key2 } else { row.key }
}

/// Row window and post-dedup take for the barrier execution. A `DISTINCT` tail
/// bypasses the `k + skip` window (dedup only shrinks rows, so a pre-dedup
/// window is never exact) and takes after dedup → skip instead. The take is
/// the fused window minus the parked skip (the planner fuses `LIMIT k OFFSET
/// n` into a `k + n` window with a pure skip-`Limit`, so `window - skip` is
/// exactly `k`; saturating for hand-built shapes). Pure: unit-tested without I/O.
fn barrier_row_window(mode: &CandidateBarrierMode, distinct: bool, skip: u32) -> (usize, usize) {
    let window = match mode {
        CandidateBarrierMode::TopK { limit, .. } | CandidateBarrierMode::Compound { limit, .. } => {
            *limit as usize
        }
        // Threshold keeps every surviving row: filtering already happened above.
        CandidateBarrierMode::Threshold { .. } => usize::MAX,
    };
    let take = window.saturating_sub(skip as usize);
    let row_cap = if distinct { usize::MAX } else { window };
    (row_cap, take)
}

/// First-occurrence dedup over fully projected wire rows, mirroring Graph
/// `dedup_rows`: whole rows are alike by the rule of `=`, rank order preserved.
/// Pure: unit-tested without I/O.
fn dedup_wire_rows(
    rows: Vec<gleaph_gql_ic::GqlWireRow>,
) -> Result<Vec<gleaph_gql_ic::GqlWireRow>, gleaph_gql_ic::GqlWireDecodeError> {
    let mut seen = HashSet::new();
    let mut unique = Vec::with_capacity(rows.len());
    for row in rows {
        let key = row
            .columns
            .iter()
            .map(|(name, value)| {
                let value = value.try_into_gql_value_ref()?;
                Ok((name.clone(), GroupKey::from(value)))
            })
            .collect::<Result<Vec<_>, gleaph_gql_ic::GqlWireDecodeError>>()?;
        if seen.insert(key) {
            unique.push(row);
        }
    }
    Ok(unique)
}

/// Join TEXT scores onto prefix rows and rank under the barrier `rank`
/// contract: scored rows order `(score, key asc)` in the ranked direction
/// (stable within identical triples, preserving prefix order); rows with a
/// null identity (OPTIONAL MATCH misses) keep their prefix order in the null
/// group — trailing for nulls-last, heading for nulls-first. Rows with a
/// non-null key that never scored still drop. Truncates to the row limit, which
/// therefore counts null rows: `LIMIT k` consumes null slots. Pure:
/// unit-tested without I/O.
fn rank_candidate_rows(
    rows: Vec<CandidatePrefixRow>,
    scores: &BTreeMap<u64, u32>,
    limit: usize,
    rank: TextTopkRank,
) -> Vec<(Option<u32>, CandidatePrefixRow)> {
    let mut ranked: Vec<(Option<u32>, usize, CandidatePrefixRow)> = Vec::new();
    for (order, row) in rows.into_iter().enumerate() {
        let scored = row.key.and_then(|key| scores.get(&key).copied());
        if row.key.is_none() || scored.is_some() {
            ranked.push((scored, order, row));
        }
    }
    let nulls_first = matches!(rank, TextTopkRank::ScoreAscNullsFirst);
    let ascending = matches!(
        rank,
        TextTopkRank::ScoreAscNullsLast | TextTopkRank::ScoreAscNullsFirst
    );
    ranked.sort_by(|a, b| match (&a.0, &b.0) {
        (Some(score_a), Some(score_b)) => {
            let ord = if ascending {
                score_a.cmp(score_b)
            } else {
                score_b.cmp(score_a)
            };
            ord.then_with(|| a.2.key.cmp(&b.2.key))
                .then_with(|| a.1.cmp(&b.1))
        }
        (Some(_), None) if nulls_first => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) if nulls_first => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        // Null-null compares equal: `sort_by` is stable, so the null group
        // keeps prefix order with no key available to tie-break.
        (None, None) => std::cmp::Ordering::Equal,
    });
    ranked.truncate(limit);
    ranked
        .into_iter()
        .map(|(score, _, row)| (score, row))
        .collect()
}

/// Execute the candidate barrier: run the fully authorized prefix on the graph,
/// score only its document keys in TEXT, rank rows, and project the user columns
/// plus the score — no second graph round-trip (retained projection).
async fn execute_candidate_text_scan(
    entry: crate::gql_search::SearchEntry<'_>,
) -> Result<GqlQueryResult, RouterError> {
    let crate::gql_search::SearchEntry {
        plan,
        graph_id,
        params_blob,
        mode,
        stats,
        store,
        ..
    } = entry;
    let params = gleaph_gql_ic::wire::decode_gql_params_blob(params_blob).map_err(|e| {
        RouterError::InvalidArgument(format!("failed to decode GQL parameters: {e}"))
    })?;
    let barrier = analyze_candidate_barrier_shape(plan, &params)?;
    let query = resolve_scan_query(barrier.query.text(), &params)?;

    let label_id = store
        .lookup_vertex_label_id(graph_id, &barrier.label)
        .map_err(|e| {
            RouterError::NotFound(format!("candidate text label {}: {e}", barrier.label))
        })?;
    let property_id = store
        .lookup_property_id(graph_id, &barrier.property)
        .map_err(|e| {
            RouterError::NotFound(format!("candidate text property {}: {e}", barrier.property))
        })?;
    // Planning-visible definitions are always `Ready` with an attached canister;
    // anything else resolves as "function unknown" fail-closed.
    let def = resolve_text_index(graph_id, label_id, property_id, barrier.query.matching())?;
    let target = def
        .target
        .expect("planning-visible text definitions always carry a target");
    // Second triple: the second variable's own label (slice 2) or the barrier
    // label (slice 1), distinct property. Unready resolves fail-closed before
    // any I/O, exactly like the primary triple.
    let second_target = if let Some(second) = &barrier.second {
        let second_label_id = store
            .lookup_vertex_label_id(graph_id, &second.label)
            .map_err(|e| {
                RouterError::NotFound(format!("candidate text label {}: {e}", second.label))
            })?;
        let second_property_id = store
            .lookup_property_id(graph_id, &second.property)
            .map_err(|e| {
                RouterError::NotFound(format!("candidate text property {}: {e}", second.property))
            })?;
        let second_def = resolve_text_index(
            graph_id,
            second_label_id,
            second_property_id,
            second.query.matching(),
        )?;
        Some(
            second_def
                .target
                .expect("planning-visible text definitions always carry a target"),
        )
    } else {
        None
    };
    // One text canister serves exactly its home shard's doc-key space.
    let shards = store.list_live_shards_for_graph_id(graph_id)?;
    let [shard] = shards.as_slice() else {
        return Err(RouterError::Conflict(format!(
            "candidate text_score requires a single live shard for this graph; {} live shards are not supported until multi-shard text fan-out lands",
            shards.len()
        )));
    };
    let element_id_key = store.graph_element_id_encoding_key(graph_id)?;

    // Prefix executable plan: the barrier-free prefix plus a terminal projection
    // carrying ELEMENT_ID(scored variable) and the retained user columns.
    let PlanOp::Project { columns, .. } = plan.ops()[barrier.project_idx].clone() else {
        return Err(RouterError::InvalidArgument(
            "candidate text_score unsupported: trailing Project vanished".into(),
        ));
    };
    let mut prefix_ops: Vec<PlanOp> = plan.ops()[..barrier.scan_idx].to_vec();
    let mut internal_cols = Vec::with_capacity(barrier.user_col_count + 1);
    internal_cols.push(ProjectColumn {
        expr: Expr::new(ExprKind::ElementId(Box::new(Expr::new(
            ExprKind::Variable(barrier.variable.clone()),
        )))),
        alias: Some(CANDIDATE_ID_ALIAS.into()),
    });
    // Slice 2 carries the second variable's element id alongside: the s2 call
    // never reaches the graph (both score columns stay excluded below), but the
    // barrier needs the second key to address the second TEXT triple.
    let second_variable = barrier
        .second
        .as_ref()
        .filter(|second| second.variable != barrier.variable)
        .map(|second| second.variable.clone());
    if let Some(variable) = &second_variable {
        internal_cols.push(ProjectColumn {
            expr: Expr::new(ExprKind::ElementId(Box::new(Expr::new(
                ExprKind::Variable(variable.clone()),
            )))),
            alias: Some(CANDIDATE_ID_ALIAS_2.into()),
        });
    }
    let mut user_positions: Vec<usize> = Vec::with_capacity(barrier.user_col_count);
    for (idx, col) in columns.iter().enumerate() {
        if Some(idx) == barrier.score_col_idx
            || barrier
                .second
                .as_ref()
                .is_some_and(|second| idx == second.score_col_idx)
        {
            continue;
        }
        user_positions.push(idx);
        internal_cols.push(ProjectColumn {
            expr: col.expr.clone(),
            alias: Some(
                format!(
                    "{CANDIDATE_COLUMN_ALIAS_PREFIX}{}",
                    user_positions.len() - 1
                )
                .into(),
            ),
        });
    }
    prefix_ops.push(PlanOp::Project {
        columns: internal_cols,
        distinct: false,
    });
    // One row past the cap is enough to know the prefix is too large to score as candidates.
    prefix_ops.push(PlanOp::Limit {
        count: Some(Expr::new(ExprKind::Literal(leaph_gql::Value::Int64(
            i64::try_from(MAX_CANDIDATE_PREFIX_ROWS + 1).unwrap_or(i64::MAX),
        )))),
        offset: None,
    });
    // Output/binding_layout are derived by `from_parts` over the barrier-free prefix ops:
    // the appended terminal projection is Router-internal and never re-planned.
    let prefix_plan = PhysicalPlan::from_parts(
        prefix_ops,
        plan.diagnostics().clone(),
        plan.annotations().clone(),
    );
    let prefix_blob =
        leaph_gql_planner::wire::encode_block_plans(std::slice::from_ref(&prefix_plan), false)
            .map_err(|e| RouterError::InvalidArgument(e.to_string()))?;
    if prefix_blob.len() > MAX_CANDIDATE_PREFIX_BYTES {
        return Err(RouterError::InvalidArgument(format!(
            "candidate prefix plan of {} bytes exceeds the 1MiB admission cap",
            prefix_blob.len()
        )));
    }

    // The prefix runs through the canonical single-graph read pipeline (seed-anchor
    // resolution, policy lowering, sharded dispatch) with the barrier-free plan: the
    // Router never re-implements index-anchor dispatch for candidates.
    let prefix_result = crate::gql::dispatch_plan_blob(DispatchRequest {
        graph_id,
        plan_blob: &prefix_blob,
        plans: std::slice::from_ref(&prefix_plan),
        pmap: &params,
        params: params_blob,
        mode,
        client_mutation_key: None,
        stats,
        preflight: None,
        page: None,
    })
    .await?;
    let Some(rows_blob) = prefix_result.rows_blob.as_ref() else {
        return Err(RouterError::Internal(
            "candidate prefix returned no rows payload".into(),
        ));
    };
    if rows_blob.len() > MAX_CANDIDATE_PREFIX_BYTES {
        return Err(RouterError::InvalidArgument(format!(
            "candidate prefix payload of {} bytes exceeds the 1MiB admission cap",
            rows_blob.len()
        )));
    }
    let wire_rows = gleaph_gql_ic::GqlWireRows::decode_blob(rows_blob).map_err(|e| {
        RouterError::InvalidArgument(format!("candidate prefix decode failed: {e}"))
    })?;
    if wire_rows.rows.len() > MAX_CANDIDATE_PREFIX_ROWS {
        // Too many candidates to hand TEXT: when the prefix only filters the scored vertex,
        // rank over the whole index instead and let the same filters drop hits, widening
        // until they keep the window.
        if let Some(leading) = leading_form_of_barrier(plan, &barrier) {
            return execute_leading_text_scan(
                crate::gql_search::SearchEntry {
                    plan: &leading,
                    ..entry
                },
                None,
            )
            .await;
        }
        return Err(RouterError::InvalidArgument(format!(
            "candidate prefix of more than {MAX_CANDIDATE_PREFIX_ROWS} rows exceeds the admission cap; narrow the graph pattern before ranking"
        )));
    }
    let mut prefix_rows = Vec::with_capacity(wire_rows.rows.len());
    for row in &wire_rows.rows {
        let identity = row
            .columns
            .iter()
            .find(|(name, _)| name == CANDIDATE_ID_ALIAS)
            .map(|(_, value)| value)
            .ok_or_else(|| {
                RouterError::Internal("candidate prefix row lacks the identity column".into())
            })?;
        // An OPTIONAL MATCH miss carries Null here (the graph null-pads
        // unwritten bindings): the row is kept with no key as a null-score
        // row and never sent to TEXT. Any other non-bytes value is a wire break.
        let key: Option<u64> = match identity {
            gleaph_gql_ic::GqlWireValue::Null => None,
            gleaph_gql_ic::GqlWireValue::Bytes(id_bytes) => {
                let encoded: [u8; 8] = id_bytes.as_slice().try_into().map_err(|_| {
                    RouterError::InvalidArgument("candidate element id must be 8 bytes".into())
                })?;
                let global = gleaph_graph_kernel::federation::decode_global_vertex_id(
                    &element_id_key,
                    gleaph_graph_kernel::federation::EncodedVertexId(encoded),
                );
                if global.shard_id != shard.shard_id {
                    return Err(RouterError::InvalidArgument(
                        "candidate vertex shard does not match the live shard".into(),
                    ));
                }
                Some(u64::from(global.local_vertex_id))
            }
            _ => {
                return Err(RouterError::Internal(
                    "candidate identity column is not an element id".into(),
                ));
            }
        };
        let mut values = Vec::with_capacity(user_positions.len());
        for position in 0..user_positions.len() {
            let want = format!("{CANDIDATE_COLUMN_ALIAS_PREFIX}{position}");
            let value = row
                .columns
                .iter()
                .find(|(name, _)| *name == want)
                .map(|(_, value)| value.clone())
                .ok_or_else(|| {
                    RouterError::Internal(format!(
                        "candidate prefix row lacks retained column {want}"
                    ))
                })?;
            values.push(value);
        }
        // Slice 2 second key: same element-id decode and shard check as the
        // primary identity. Required exactly when the barrier carries a second
        // variable; absent otherwise (the same-variable slice never projects it).
        let key2 = if second_variable.is_some() {
            let identity2 = row
                .columns
                .iter()
                .find(|(name, _)| name == CANDIDATE_ID_ALIAS_2)
                .map(|(_, value)| value)
                .ok_or_else(|| {
                    RouterError::Internal(
                        "candidate prefix row lacks the second identity column".into(),
                    )
                })?;
            let gleaph_gql_ic::GqlWireValue::Bytes(id2_bytes) = identity2 else {
                return Err(RouterError::Internal(
                    "candidate second identity column is not an element id".into(),
                ));
            };
            let encoded2: [u8; 8] = id2_bytes.as_slice().try_into().map_err(|_| {
                RouterError::InvalidArgument("candidate element id must be 8 bytes".into())
            })?;
            let global2 = gleaph_graph_kernel::federation::decode_global_vertex_id(
                &element_id_key,
                gleaph_graph_kernel::federation::EncodedVertexId(encoded2),
            );
            if global2.shard_id != shard.shard_id {
                return Err(RouterError::InvalidArgument(
                    "candidate second vertex shard does not match the live shard".into(),
                ));
            }
            Some(u64::from(global2.local_vertex_id))
        } else {
            None
        };
        prefix_rows.push(CandidatePrefixRow { key, key2, values });
    }

    // Deduplicate keys into canonical ascending order for the TEXT call. No hit
    // carries row multiplicity; multiplicity is restored at join time. Null
    // identities (OPTIONAL MATCH misses) never reach TEXT.
    let mut keys: Vec<u64> = prefix_rows.iter().filter_map(|row| row.key).collect();
    keys.sort_unstable();
    keys.dedup();
    if keys.len() > MAX_CANDIDATE_KEYS {
        return Err(RouterError::InvalidArgument(format!(
            "{} distinct candidate keys exceed the 256-key admission cap",
            keys.len()
        )));
    }
    let mut scores: BTreeMap<u64, u32> = BTreeMap::new();
    if !keys.is_empty() {
        let args = Encode!(&(&query, &keys)).map_err(|e| {
            RouterError::Internal(format!("candidate text call encode failed: {e}"))
        })?;
        if args.len() > MAX_CANDIDATE_CALL_BYTES {
            return Err(RouterError::InvalidArgument(format!(
                "candidate text call of {} bytes exceeds the 32KiB admission cap",
                args.len()
            )));
        }
        let mut hits =
            text_canister_search_candidates(target, barrier.query.matching(), query, keys.clone())
                .await
                .map_err(RouterError::Internal)?;
        // Threshold and compound modes filter here, on the complete candidate hit
        // set: TEXT returns every candidate match, so retention is exact (never
        // a window). Compound truncates after ranking below.
        if let CandidateBarrierMode::Threshold { cmp, bound }
        | CandidateBarrierMode::Compound { cmp, bound, .. } = barrier.mode
        {
            retain_threshold(&mut hits, cmp, bound);
        }
        let mut seen: HashSet<u64> = HashSet::new();
        for hit in hits {
            if !seen.insert(hit.key) {
                return Err(RouterError::InvalidArgument(format!(
                    "duplicate candidate text hit for document key {}",
                    hit.key
                )));
            }
            if keys.binary_search(&hit.key).is_err() {
                return Err(RouterError::InvalidArgument(format!(
                    "candidate text hit for unrequested document key {}",
                    hit.key
                )));
            }
            let vertex_id = u32::try_from(hit.key).map_err(|_| {
                RouterError::InvalidArgument(format!(
                    "candidate text document key {} does not fit a local vertex id",
                    hit.key
                ))
            })?;
            let _ = vertex_id;
            scores.insert(hit.key, hit.score);
        }
    }

    // Second round trip: slice 1 reuses the candidate keys against the second
    // triple's index; slice 2 keys off the second variable's element ids.
    // Calls are sequential; the join below is symmetric (a row survives only
    // with both scores), so ranking afterwards stays exact. Caps apply per
    // call, independently.
    let mut second_scores: BTreeMap<u64, u32> = BTreeMap::new();
    if let (Some(second), Some(second_target)) = (&barrier.second, second_target) {
        let two_variable = second.variable != barrier.variable;
        let mut second_keys: Vec<u64> = prefix_rows
            .iter()
            .filter_map(|row| second_join_key(row, two_variable))
            .collect();
        second_keys.sort_unstable();
        second_keys.dedup();
        if second_keys.len() > MAX_CANDIDATE_KEYS {
            return Err(RouterError::InvalidArgument(format!(
                "{} distinct candidate second keys exceed the 256-key admission cap",
                second_keys.len()
            )));
        }
        let second_query = resolve_scan_query(second.query.text(), &params)?;
        let second_args = Encode!(&(&second_query, &second_keys)).map_err(|e| {
            RouterError::Internal(format!("candidate second text call encode failed: {e}"))
        })?;
        if second_args.len() > MAX_CANDIDATE_CALL_BYTES {
            return Err(RouterError::InvalidArgument(format!(
                "candidate second text call of {} bytes exceeds the 32KiB admission cap",
                second_args.len()
            )));
        }
        let second_hits = text_canister_search_candidates(
            second_target,
            second.query.matching(),
            second_query,
            second_keys.clone(),
        )
        .await
        .map_err(RouterError::Internal)?;
        let mut second_seen: HashSet<u64> = HashSet::new();
        for hit in second_hits {
            if !second_seen.insert(hit.key) {
                return Err(RouterError::InvalidArgument(format!(
                    "duplicate candidate second text hit for document key {}",
                    hit.key
                )));
            }
            if second_keys.binary_search(&hit.key).is_err() {
                return Err(RouterError::InvalidArgument(format!(
                    "candidate second text hit for unrequested document key {}",
                    hit.key
                )));
            }
            second_scores.insert(hit.key, hit.score);
        }
        // Symmetric scoreless drop: rows missing either score leave before rank.
        // Slice 2 joins on the second key — a row whose summary never scored
        // drops even when its document scored.
        prefix_rows.retain(|row| {
            second_join_key(row, two_variable).is_some_and(|key| second_scores.contains_key(&key))
        });
    }

    // Threshold-family null drop (SQL three-valued logic): an OPTIONAL MATCH
    // miss has no score, so `NULL cmp bound` is UNKNOWN and the WHERE keeps
    // only TRUE rows. Dropped before TEXT (misses never reach TEXT anyway) and
    // before rank, so a later truncate counts scored rows only — the same
    // drop → retain → truncate order the compound follow-up needs. A no-op
    // without an optional prefix: every key decodes non-null there.
    if matches!(
        barrier.mode,
        CandidateBarrierMode::Threshold { .. } | CandidateBarrierMode::Compound { .. }
    ) {
        prefix_rows.retain(|row| row.key.is_some());
    }

    let (row_cap, take) = barrier_row_window(&barrier.mode, barrier.distinct, barrier.skip);
    // Threshold barriers carry no rank contract (filtering, not ordering); the
    // rank call below only runs for TopK/Compound modes, so the DESC default
    // here is dead — but explicit, never inferred.
    let rank = match barrier.mode {
        CandidateBarrierMode::TopK { rank, .. } | CandidateBarrierMode::Compound { rank, .. } => {
            rank
        }
        CandidateBarrierMode::Threshold { .. } => TextTopkRank::ScoreDescNullsLast,
    };
    // The skip applies AFTER ranking on the fully ordered rows (never before):
    // the barrier scan already carries the inflated `k + skip` window, and scoring
    // is all-match, so skipping here yields exactly rows `skip..skip + k`. A
    // DISTINCT tail skips nothing here: dedup runs before skip/take below.
    let ranked: Vec<(Option<u32>, CandidatePrefixRow)> =
        rank_candidate_rows(prefix_rows, &scores, row_cap, rank)
            .into_iter()
            .skip(if barrier.distinct {
                0
            } else {
                barrier.skip as usize
            })
            .collect();
    // Output names follow the original trailing Project order (score included).
    if plan.output().columns.len() != columns.len() {
        return Err(RouterError::Internal(
            "candidate trailing Project and output schema disagree".into(),
        ));
    }
    let mut out_rows = Vec::with_capacity(ranked.len());
    for (score, row) in ranked {
        let mut out_cols = Vec::with_capacity(columns.len());
        // Resolve the second join key before `values` is moved into the user
        // iterator below.
        let second_lookup = barrier
            .second
            .as_ref()
            .and_then(|second| second_join_key(&row, second.variable != barrier.variable));
        let mut user_iter = row.values.into_iter();
        for (idx, out_col) in plan.output().columns.iter().enumerate() {
            if Some(idx) == barrier.score_col_idx {
                // An OPTIONAL MATCH miss projects a null score (the wire
                // carries `Null`; a prepared-manifest covering this shape must
                // declare the score column nullable).
                let score_value = score.map_or(gleaph_gql_ic::GqlWireValue::Null, |score| {
                    gleaph_gql_ic::GqlWireValue::Float64(text_score_value(score))
                });
                out_cols.push((out_col.name.to_string(), score_value));
            } else if barrier
                .second
                .as_ref()
                .is_some_and(|second| idx == second.score_col_idx)
            {
                // Slice 2 reads the second score by the second key; slice 1 by
                // the shared document key. The symmetric retain above guarantees
                // presence — a miss is an internal invariant break, never silent.
                let lookup = second_lookup.ok_or_else(|| {
                    RouterError::Internal("candidate second key missing after join".into())
                })?;
                let second_score = second_scores.get(&lookup).ok_or_else(|| {
                    RouterError::Internal("candidate second score missing after join".into())
                })?;
                out_cols.push((
                    out_col.name.to_string(),
                    gleaph_gql_ic::GqlWireValue::Float64(text_score_value(*second_score)),
                ));
            } else {
                let value = user_iter.next().ok_or_else(|| {
                    RouterError::Internal("candidate retained values underflow".into())
                })?;
                out_cols.push((out_col.name.to_string(), value));
            }
        }
        out_rows.push(gleaph_gql_ic::GqlWireRow { columns: out_cols });
    }
    if barrier.distinct {
        // DISTINCT is a set op on the RETURN rows: dedup the fully ordered
        // projection (first occurrence wins), then skip/take. The rank window
        // was bypassed above, so this take is exact, never a pre-dedup cut.
        out_rows = dedup_wire_rows(out_rows)
            .map_err(|e| RouterError::Internal(format!("candidate row decode failed: {e}")))?
            .into_iter()
            .skip(barrier.skip as usize)
            .take(take)
            .collect();
    }
    let row_count = out_rows.len() as u64;
    let out_blob = gleaph_gql_ic::GqlWireRows { rows: out_rows }
        .encode_blob()
        .map_err(|e| RouterError::Internal(format!("candidate result encode failed: {e}")))?;
    Ok(GqlQueryResult {
        row_count,
        rows_blob: Some(out_blob),
        phase: None,
        token: None,
        truncated: Some(false),
        search_chain_receipt: None,
        next_page: None,
        decimal_scales: None,
    })
}

/// The leading form of a barrier whose prefix only scans and filters the scored vertex:
/// `[scan(v), filters…, TextScan, Project, skip?]` becomes `[TextScan, filters…, Project, skip?]`.
///
/// Dropping the scan is sound because TEXT hits are vertices of the scanned label, and an index
/// scan's predicate stays in the prefix as a residual filter (with the `IsLabeled` filter that
/// keeps its label). `None` for anything the leading path cannot run: a traversal or optional
/// prefix, a second score, an ascending rank, or a `DISTINCT` tail.
fn leading_form_of_barrier(
    plan: &PhysicalPlan,
    barrier: &CandidateBarrierShape,
) -> Option<PhysicalPlan> {
    let descending = match barrier.mode {
        CandidateBarrierMode::TopK { rank, .. } | CandidateBarrierMode::Compound { rank, .. } => {
            rank == TextTopkRank::ScoreDescNullsLast
        }
        CandidateBarrierMode::Threshold { .. } => true,
    };
    if !descending || barrier.second.is_some() || barrier.distinct {
        return None;
    }
    let ops = plan.ops();
    let (scan, filters) = ops.get(..barrier.scan_idx)?.split_first()?;
    let binds_scored = match scan {
        PlanOp::NodeScan {
            variable,
            label: Some(_),
            ..
        }
        | PlanOp::IndexScan { variable, .. }
        | PlanOp::IndexIntersection { variable, .. }
        | PlanOp::IndexUnion { variable, .. } => **variable == *barrier.variable,
        _ => false,
    };
    let only_filters = filters
        .iter()
        .all(|op| matches!(op, PlanOp::PropertyFilter { .. } | PlanOp::Filter { .. }));
    if !(binds_scored && only_filters) {
        return None;
    }
    let mut leading = Vec::with_capacity(ops.len() - 1);
    leading.push(ops.get(barrier.scan_idx)?.clone());
    leading.extend(filters.iter().cloned());
    leading.extend(ops.get(barrier.project_idx..)?.iter().cloned());
    Some(PhysicalPlan::from_parts(
        leading,
        plan.diagnostics().clone(),
        plan.annotations().clone(),
    ))
}

/// Resolve the `@text-fusion` property list against the scanned shape.
///
/// The first property must be the property the plan's `TextScan` scored; the remaining
/// properties are extra indexes whose scores are summed into it. Missing indexes fail closed
/// (a fused query never silently degrades to single-index results).
fn resolve_fusion_properties(
    properties: &[String],
    shape: &TextScanShape,
    graph_id: GraphId,
    store: &RouterStore,
) -> Result<Vec<gleaph_graph_kernel::entry::PropertyId>, RouterError> {
    if properties.len() < 2 {
        return Err(RouterError::InvalidArgument(
            "text fusion needs at least two properties".into(),
        ));
    }
    let mut ids = Vec::with_capacity(properties.len());
    for property in properties {
        let property_id = store
            .lookup_property_id(graph_id, property)
            .map_err(|e| RouterError::NotFound(format!("text fusion property {property}: {e}")))?;
        ids.push(property_id);
    }
    if ids[0] != shape.property_id {
        return Err(RouterError::InvalidArgument(
            "text fusion must list the scanned property first".into(),
        ));
    }
    Ok(ids[1..].to_vec())
}

/// Sum fused index scores per document key and re-sort `(score DESC, key ASC)`.
///
/// Ties break on the caller-owned key, the same order every text canister ranks by, keeping the
/// merged order deterministic and replica-stable.
fn merge_fused_hits(hits: &mut Vec<TextHitWire>, additions: Vec<TextHitWire>) {
    use std::collections::BTreeMap;

    let mut merged: BTreeMap<u64, TextHitWire> = BTreeMap::new();
    for hit in hits.drain(..) {
        merged
            .entry(hit.key)
            .and_modify(|existing| existing.score = existing.score.saturating_add(hit.score))
            .or_insert(hit);
    }
    for hit in additions {
        merged
            .entry(hit.key)
            .and_modify(|existing| existing.score = existing.score.saturating_add(hit.score))
            .or_insert(hit);
    }
    let mut ordered: Vec<TextHitWire> = merged.into_values().collect();
    sort_hits_deterministically(&mut ordered);
    *hits = ordered;
}

// ════════════════════════════════════════════════════════════════════════════════
// Shape analysis
// ════════════════════════════════════════════════════════════════════════════════

/// One accepted shape: a single LEADING `TextScan` (the only position the planner emits)
/// plus at most one residual projected aliased call that this layer rewrites onto the
/// seeded score binding. Everything else fails closed with its container named.
#[derive(Debug)]
struct TextScanShape {
    /// Leading `TextScan` variable whose vertices the seed binds.
    binding: String,
    /// Resolved id of the scan label (seed requirement + definition matching).
    label_id: VertexLabelId,
    /// Indexed property named by the scan.
    property_id: gleaph_graph_kernel::entry::PropertyId,
    /// Structured scan mode from the planner (`TopK` / `Threshold` / `ThresholdTopK`).
    mode: TextScanMode,
    /// Scan query: a TEXT literal or `$param` reference, and its match kind.
    query: TextQuery,
    /// User-visible alias of a residual projected call, bound by the seed.
    alias: Option<String>,
    /// Index (in `plan.ops()`) of the `Project` carrying the residual call, if any.
    project_op_index: Option<usize>,
    /// Rows to skip after ranking: a fused OFFSET the planner parks as a trailing pure
    /// skip-`Limit`, whose rows the scan's limit already counts. Zero without an offset.
    skip: u32,
    /// Index (in `plan.ops()`) of that skip-`Limit`, which the Router applies itself.
    skip_op_index: Option<usize>,
}

fn analyze_text_scan_shape(
    plan: &PhysicalPlan,
    graph_id: GraphId,
    store: &RouterStore,
) -> Result<TextScanShape, RouterError> {
    let Some((scan @ PlanOp::TextScan { .. }, tail)) = plan.ops().split_first() else {
        return Err(RouterError::InvalidArgument(
            "TextScan must be the leading scan operator in this slice".into(),
        ));
    };
    let PlanOp::TextScan {
        variable,
        label,
        property,
        query,
        mode,
        ..
    } = scan
    else {
        unreachable!("split_first matched TextScan");
    };
    if tail.iter().any(|op| matches!(op, PlanOp::TextScan { .. })) {
        return Err(RouterError::InvalidArgument(
            "TextScan must appear exactly once in this slice".into(),
        ));
    }

    let label_id = resolve_vertex_label_id(graph_id, store, label)?;
    let property_id = store
        .lookup_property_id(graph_id, property)
        .map_err(|e| RouterError::NotFound(format!("text_score property {property}: {e}")))?;

    // Residual mentions after the scan: exactly one projected aliased call referencing the
    // scanned (variable, property) may survive; every other placement fails closed.
    let mut alias: Option<String> = None;
    let mut project_op_index: Option<usize> = None;
    for (idx, op) in tail.iter().enumerate() {
        if nested_subplan_mentions(op) {
            return Err(RouterError::InvalidArgument(
                "text_score inside sub-plans is not supported in this slice".into(),
            ));
        }
        if !op_mentions_text_score(op) {
            continue;
        }
        let PlanOp::Project { columns, .. } = op else {
            return Err(RouterError::InvalidArgument(
                "residual text_score references are only supported as projected expressions in this slice".into(),
            ));
        };
        for col in columns {
            if !expr_mentions_text_score(&col.expr) {
                continue;
            }
            if !is_text_score_call(&col.expr) {
                return Err(RouterError::InvalidArgument(
                    "residual text_score must be the entire projected expression in this slice"
                        .into(),
                ));
            }
            if alias.is_some() {
                return Err(RouterError::InvalidArgument(
                    "text_score must appear exactly once; reference the existing alias instead"
                        .into(),
                ));
            }
            let col_alias = col.alias.as_ref().ok_or_else(|| {
                RouterError::InvalidArgument(
                    "residual text_score projection requires an alias (`... AS score`)".into(),
                )
            })?;
            let (call_var, call_property) = extract_call_target(&col.expr)?;
            if call_var != variable.as_ref() || call_property != property.as_ref() {
                return Err(RouterError::InvalidArgument(format!(
                    "residual text_score must reference the scanned `{variable}.{property}`"
                )));
            }
            let scanned = query.matching().function_name();
            if text_score_call_match(&col.expr) != Some(query.matching()) {
                return Err(RouterError::InvalidArgument(format!(
                    "residual score must call `{scanned}`, the function the scan ranks by"
                )));
            }
            alias = Some(col_alias.to_string());
            project_op_index = Some(idx + 1);
        }
    }

    // A fused OFFSET parks a pure skip-`Limit` last; the Router skips after ranking, since only
    // it knows how many rows the widened rounds produced.
    let (skip, skip_op_index) = match tail.last() {
        Some(PlanOp::Limit {
            count: None,
            offset: Some(offset),
        }) if !matches!(mode, TextScanMode::Threshold { .. }) => {
            (resolve_skip_offset(offset)?, Some(tail.len()))
        }
        _ => (0, None),
    };

    Ok(TextScanShape {
        binding: variable.to_string(),
        label_id,
        property_id,
        mode: mode.clone(),
        query: query.clone(),
        alias,
        project_op_index,
        skip,
        skip_op_index,
    })
}

fn nested_subplan_mentions(op: &PlanOp) -> bool {
    match op {
        PlanOp::HashJoin { left, right, .. } | PlanOp::CartesianProduct { left, right } => {
            contains_text_scan(left)
                || contains_text_scan(right)
                || left.iter().any(op_mentions_text_score)
                || right.iter().any(op_mentions_text_score)
        }
        PlanOp::SetOperation { right, .. } => {
            contains_text_scan(right.ops()) || right.ops().iter().any(op_mentions_text_score)
        }
        PlanOp::OptionalMatch { sub_plan } | PlanOp::SemiApply { sub_plan, .. } => {
            contains_text_scan(sub_plan) || sub_plan.iter().any(op_mentions_text_score)
        }
        PlanOp::InlineProcedureCall { sub_plan, .. } => {
            contains_text_scan(sub_plan.ops()) || sub_plan.ops().iter().any(op_mentions_text_score)
        }
        PlanOp::UseGraph {
            sub_plan: Some(sp), ..
        } => contains_text_scan(sp) || sp.iter().any(op_mentions_text_score),
        _ => false,
    }
}

/// Extracts `(variable, property)` from a detected `text_score(v.prop, ...)` call.
fn extract_call_target(expr: &Expr) -> Result<(String, String), RouterError> {
    let ExprKind::FunctionCall { args, distinct, .. } = &expr.kind else {
        unreachable!("extract_call_target is only called on detected calls");
    };
    if *distinct {
        return Err(RouterError::InvalidArgument(
            "text_score does not accept DISTINCT".into(),
        ));
    }
    let [prop_arg, query_arg] = args.as_slice() else {
        return Err(RouterError::InvalidArgument(format!(
            "text_score expects exactly 2 arguments (property access, query); got {}",
            args.len()
        )));
    };
    let ExprKind::PropertyAccess {
        expr: target,
        property,
    } = &prop_arg.kind
    else {
        return Err(RouterError::InvalidArgument(
            "text_score first argument must be `<variable>.<property>`".into(),
        ));
    };
    let ExprKind::Variable(variable) = &target.kind else {
        return Err(RouterError::InvalidArgument(
            "text_score first argument must be a property access rooted at a variable".into(),
        ));
    };
    // The query argument must stay a literal-or-parameter shape even though the scan owns
    // the authoritative copy, so a rewritten column cannot drift from its scan.
    if !matches!(
        query_arg.kind,
        ExprKind::Literal(_) | ExprKind::Parameter(_)
    ) {
        return Err(RouterError::InvalidArgument(
            "text_score query must be a string literal or parameter".into(),
        ));
    }
    Ok((variable.clone(), property.clone()))
}

fn resolve_vertex_label_id(
    graph_id: GraphId,
    store: &RouterStore,
    label: &NodeLabelRef,
) -> Result<VertexLabelId, RouterError> {
    store
        .lookup_vertex_label_id(graph_id, label.as_ref())
        .map_err(|e| RouterError::InvalidArgument(format!("label {}: {e}", label.as_ref())))
}

// ════════════════════════════════════════════════════════════════════════════════
// ScanValue resolution (query / limit / threshold bound)
// ════════════════════════════════════════════════════════════════════════════════

fn scan_value_param_name(value: &ScanValue) -> Option<&str> {
    match value {
        ScanValue::Parameter(name) => Some(name.strip_prefix('$').unwrap_or(name.as_ref())),
        _ => None,
    }
}

fn resolve_scan_query(
    value: &ScanValue,
    params: &BTreeMap<String, leaph_gql::Value>,
) -> Result<String, RouterError> {
    let text = match value {
        ScanValue::Literal(leaph_gql::Value::Text(text)) => text.clone(),
        ScanValue::Parameter(_) => {
            let key = scan_value_param_name(value).expect("parameter checked above");
            match params.get(key) {
                Some(leaph_gql::Value::Text(text)) => text.clone(),
                Some(_) => {
                    return Err(RouterError::InvalidArgument(format!(
                        "text_score query parameter ${key} must evaluate to a string"
                    )));
                }
                None => {
                    return Err(RouterError::InvalidArgument(format!(
                        "missing parameter ${key}"
                    )));
                }
            }
        }
        _ => {
            return Err(RouterError::InvalidArgument(
                "TextScan query must be a TEXT literal or parameter".into(),
            ));
        }
    };
    Ok(text)
}

fn positive_u64(value: &leaph_gql::Value) -> Option<u64> {
    match value {
        leaph_gql::Value::Int8(x) if *x > 0 => Some(*x as u64),
        leaph_gql::Value::Int16(x) if *x > 0 => Some(*x as u64),
        leaph_gql::Value::Int32(x) if *x > 0 => Some(*x as u64),
        leaph_gql::Value::Int64(x) if *x > 0 => Some(*x as u64),
        leaph_gql::Value::Uint8(x) => Some(u64::from(*x)).filter(|v| *v > 0),
        leaph_gql::Value::Uint16(x) => Some(u64::from(*x)),
        leaph_gql::Value::Uint32(x) => Some(u64::from(*x)),
        leaph_gql::Value::Uint64(x) if *x > 0 => Some(*x),
        _ => None,
    }
}

/// Resolve a trailing skip-`Limit` offset: a non-negative integer literal only.
/// Parameters, negative values, and non-literals fail closed (parity with the
/// planner, which lowers literal offsets and leaves anything else residual).
fn resolve_skip_offset(offset: &Expr) -> Result<u32, RouterError> {
    let unsupported =
        |detail: &str| RouterError::InvalidArgument(format!("text_score unsupported: {detail}"));
    let ExprKind::Literal(leaph_gql::Value::Int64(n)) = &offset.kind else {
        return Err(unsupported(
            "skip Limit offset must be a non-negative integer literal",
        ));
    };
    u32::try_from(*n)
        .map_err(|_| unsupported("skip Limit offset must be a non-negative integer literal"))
}

fn resolve_scan_limit(
    value: &ScanValue,
    params: &BTreeMap<String, leaph_gql::Value>,
) -> Result<u32, RouterError> {
    let n: u64 = match value {
        ScanValue::Literal(v) => positive_u64(v).ok_or_else(|| {
            RouterError::InvalidArgument("TextScan top-k limit must be a positive integer".into())
        })?,
        ScanValue::Parameter(_) => {
            let key = scan_value_param_name(value).expect("parameter checked above");
            let resolved = params
                .get(key)
                .ok_or_else(|| RouterError::InvalidArgument(format!("missing parameter ${key}")))?;
            positive_u64(resolved).ok_or_else(|| {
                RouterError::InvalidArgument(format!(
                    "top-k limit parameter ${key} must be a positive integer"
                ))
            })?
        }
        _ => {
            return Err(RouterError::InvalidArgument(
                "TextScan top-k limit must be an integer literal or parameter".into(),
            ));
        }
    };
    u32::try_from(n)
        .map_err(|_| RouterError::InvalidArgument("TextScan top-k limit exceeds u32::MAX".into()))
}

/// Resolves the threshold bound to f64 for comparison against engine scores.
fn resolve_scan_bound(
    value: &ScanValue,
    params: &BTreeMap<String, leaph_gql::Value>,
) -> Result<f64, RouterError> {
    fn numeric_f64(value: &leaph_gql::Value) -> Option<f64> {
        match value {
            leaph_gql::Value::Int8(x) => Some(f64::from(*x)),
            leaph_gql::Value::Int16(x) => Some(f64::from(*x)),
            leaph_gql::Value::Int32(x) => Some(f64::from(*x)),
            leaph_gql::Value::Int64(x) => Some(*x as f64),
            leaph_gql::Value::Uint8(x) => Some(f64::from(*x)),
            leaph_gql::Value::Uint16(x) => Some(f64::from(*x)),
            leaph_gql::Value::Uint32(x) => Some(f64::from(*x)),
            leaph_gql::Value::Uint64(x) => Some(*x as f64),
            leaph_gql::Value::Float32(x) => Some(f64::from(*x)),
            leaph_gql::Value::Float64(x) => Some(*x),
            _ => None,
        }
    }
    match value {
        ScanValue::Literal(v) => numeric_f64(v).ok_or_else(|| {
            RouterError::InvalidArgument(
                "TextScan threshold bound must be a numeric literal or parameter".into(),
            )
        }),
        ScanValue::Parameter(_) => {
            let key = scan_value_param_name(value).expect("parameter checked above");
            let resolved = params
                .get(key)
                .ok_or_else(|| RouterError::InvalidArgument(format!("missing parameter ${key}")))?;
            numeric_f64(resolved).ok_or_else(|| {
                RouterError::InvalidArgument(format!(
                    "threshold bound parameter ${key} must be numeric"
                ))
            })
        }
        _ => Err(RouterError::InvalidArgument(
            "TextScan threshold bound must be a numeric literal or parameter".into(),
        )),
    }
}

/// Keeps hits whose engine score satisfies the normalized (`Gt` / `Ge`) comparison.
fn retain_threshold(hits: &mut Vec<TextHitWire>, cmp: CmpOp, bound: f64) {
    hits.retain(|hit| {
        let score = text_score_value(hit.score);
        match cmp {
            CmpOp::Gt => score > bound,
            CmpOp::Ge => score >= bound,
            // The planner normalizes reversed forms to `Gt`/`Ge`; any other operator never
            // lowers, so this arm is defensive only.
            _ => false,
        }
    });
}
// ════════════════════════════════════════════════════════════════════════════════
// Catalog resolution (fail-closed absent semantics)
// ════════════════════════════════════════════════════════════════════════════════

/// The planning-visible TEXT definition that serves `matching` over `(label_id,
/// property_id)`. A phrase query over a definition that keeps no positions fails here,
/// before any TEXT I/O, rather than degrading to a term search.
fn resolve_text_index(
    graph_id: GraphId,
    label_id: VertexLabelId,
    property_id: gleaph_graph_kernel::entry::PropertyId,
    matching: TextMatch,
) -> Result<TextIndexDefRecord, RouterError> {
    // Planning-visible = `Ready` + attached canister; everything else is absent by contract,
    // so an unmatched (label, property) pair reports the function itself as unknown instead
    // of leaking catalog lifecycle states to callers.
    let mut candidates: Vec<TextIndexDefRecord> =
        text_index_catalog::planning_visible_text_indexes(graph_id)
            .into_iter()
            .filter(|def| def.label_id == label_id && def.property_id == property_id)
            .collect();
    candidates.sort_by_key(|def| def.text_index_id);
    let def = candidates.into_iter().next().ok_or_else(|| {
        RouterError::NotFound(format!(
            "no ready TEXT index covers {} over label id {} property id {} for this graph",
            matching.function_name(),
            label_id.raw(),
            property_id.raw()
        ))
    })?;
    match (matching, def.positions) {
        (TextMatch::Terms, _) | (TextMatch::Phrase, TextPositions::Kept) => Ok(def),
        (TextMatch::Phrase, TextPositions::Omitted) => Err(RouterError::InvalidArgument(format!(
            "{} needs a TEXT index created WITH POSITIONS; the index on property id {} keeps none",
            matching.function_name(),
            property_id.raw()
        ))),
    }
}

// ════════════════════════════════════════════════════════════════════════════════
// Hybrid SEARCH: one TEXT ranking beside the vector index
// ════════════════════════════════════════════════════════════════════════════════

/// The ready TEXT index a hybrid `SEARCH` names (`TEXT INDEX name`). Like `text_score`, an index
/// that is not ready or has no canister is absent.
pub(crate) fn resolve_named_text_index(
    graph_id: GraphId,
    name: &str,
) -> Result<TextIndexDefRecord, RouterError> {
    let absent = || RouterError::NotFound(format!("text index {name}"));
    let index_name_id =
        crate::facade::stable::index_name_catalog::lookup_index_name_id(graph_id, name)
            .ok_or_else(absent)?;
    text_index_catalog::planning_visible_text_indexes(graph_id)
        .into_iter()
        .find(|def| def.index_name_id == index_name_id)
        .ok_or_else(absent)
}

/// What a hybrid `SEARCH` asks its TEXT index for each round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TextRanking {
    /// The best `k` hits over the whole index.
    Top(u32),
    /// Every hit among these document keys (ascending, deduplicated): the `SEARCH ... WHERE`
    /// candidates.
    Among(Vec<u64>),
}

/// One TEXT call of a hybrid `SEARCH`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TextRankingRequest {
    pub(crate) target: candid::Principal,
    pub(crate) query: String,
    pub(crate) ranking: TextRanking,
}

/// Runs one hybrid TEXT call against the text canister. Term matching only: quoted phrases
/// inside the query are parsed by the canister, as for `text_score`.
pub(crate) async fn rank_text(
    request: TextRankingRequest,
) -> Result<Vec<TextHitWire>, RouterError> {
    let TextRankingRequest {
        target,
        query,
        ranking,
    } = request;
    match ranking {
        TextRanking::Top(k) => text_canister_search(target, TextMatch::Terms, query, k).await,
        TextRanking::Among(keys) => {
            if keys.is_empty() {
                return Ok(Vec::new());
            }
            let args = Encode!(&(&query, &keys)).map_err(|e| {
                RouterError::Internal(format!("candidate text call encode failed: {e}"))
            })?;
            if args.len() > MAX_CANDIDATE_CALL_BYTES {
                return Err(RouterError::InvalidArgument(format!(
                    "candidate text call of {} bytes exceeds the 64KiB admission cap",
                    args.len()
                )));
            }
            text_canister_search_candidates(target, TextMatch::Terms, query, keys).await
        }
    }
    .map_err(RouterError::Internal)
}

/// One vertex of a TEXT ranking and its BM25 score (the text canister's fixed-point value).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RankedText {
    pub(crate) vertex: u32,
    pub(crate) score: u32,
}

/// The TEXT hits of one hybrid round as local vertex ids with their scores, best first under
/// the `(score desc, key asc)` contract, at most `window` of them. Hits outside `among` (when
/// the ranking was candidate-scoped) or repeated fail closed.
pub(crate) fn ranked_text_vertices(
    mut hits: Vec<TextHitWire>,
    among: Option<&[u64]>,
    window: u32,
) -> Result<Vec<RankedText>, RouterError> {
    sort_hits_deterministically(&mut hits);
    let mut seen: HashSet<u64> = HashSet::new();
    let mut ranked = Vec::with_capacity(hits.len());
    for hit in hits {
        if !seen.insert(hit.key) {
            return Err(RouterError::InvalidArgument(format!(
                "duplicate text search hit for document key {}",
                hit.key
            )));
        }
        if among.is_some_and(|keys| keys.binary_search(&hit.key).is_err()) {
            return Err(RouterError::InvalidArgument(format!(
                "candidate text hit for unrequested document key {}",
                hit.key
            )));
        }
        let vertex = u32::try_from(hit.key).map_err(|_| {
            RouterError::InvalidArgument(format!(
                "text search document key {} does not fit a local vertex id",
                hit.key
            ))
        })?;
        ranked.push(RankedText {
            vertex,
            score: hit.score,
        });
    }
    ranked.truncate(usize::try_from(window).unwrap_or(usize::MAX));
    Ok(ranked)
}

// ════════════════════════════════════════════════════════════════════════════════
// Transport (same-subnet composite query to the definition canister)
// ════════════════════════════════════════════════════════════════════════════════

/// Wire mirror of `text_canister::TextHit` (the router does not depend on the canister crate).
#[derive(Clone, Copy, Debug, PartialEq, Eq, candid::CandidType, serde::Deserialize)]
pub(crate) struct TextHitWire {
    pub key: u64,
    pub score: u32,
}

#[cfg(target_family = "wasm")]
async fn text_canister_search(
    target: candid::Principal,
    matching: TextMatch,
    query: String,
    k: u32,
) -> Result<Vec<TextHitWire>, String> {
    use ic_cdk::call::Call;

    let method = text_search_method(matching);
    Call::bounded_wait(target, method)
        .with_args(&(query, k))
        .await
        .map_err(|e| format!("text {method} call failed: {e}"))?
        .candid::<Result<Vec<TextHitWire>, String>>()
        .map_err(|_| format!("text {method} decode failed"))?
        .map_err(|detail| format!("text {method} rejected: {detail}"))
}

#[cfg(not(target_family = "wasm"))]
async fn text_canister_search(
    _target: candid::Principal,
    _matching: TextMatch,
    _query: String,
    _k: u32,
) -> Result<Vec<TextHitWire>, String> {
    Ok(Vec::new())
}

/// Candidate-scoped retrieval over the text canister's `search_candidates` endpoint (or
/// `search_phrase_candidates` for a phrase). The argument payload is pre-measured so the
/// 32KiB admission cap holds on every transport; every hit is validated against the
/// requested key set by the caller.
#[cfg(target_family = "wasm")]
async fn text_canister_search_candidates(
    target: candid::Principal,
    matching: TextMatch,
    query: String,
    keys: Vec<u64>,
) -> Result<Vec<TextHitWire>, String> {
    use ic_cdk::call::Call;

    let method = text_search_candidates_method(matching);
    Call::bounded_wait(target, method)
        .with_args(&(&query, &keys))
        .await
        .map_err(|e| format!("text {method} call failed: {e}"))?
        .candid::<Result<Vec<TextHitWire>, String>>()
        .map_err(|_| format!("text {method} decode failed"))?
        .map_err(|detail| format!("text {method} rejected: {detail}"))
}

/// Native transports cannot reach a text canister: fail closed instead of scoring
/// zero rows and masquerading as an exact top-k.
#[cfg(not(target_family = "wasm"))]
async fn text_canister_search_candidates(
    _target: candid::Principal,
    _matching: TextMatch,
    _query: String,
    _keys: Vec<u64>,
) -> Result<Vec<TextHitWire>, String> {
    Err("candidate text search requires the wasm transport".to_string())
}

// ════════════════════════════════════════════════════════════════════════════════
// Deterministic merge + seed emission
// ════════════════════════════════════════════════════════════════════════════════

/// Sort hits into the documented deterministic contract (score descending, key ascending
/// among equal scores). The canister already returns this order; re-sorting keeps the merge
/// deterministic regardless of wire-level tie presentation.
fn sort_hits_deterministically(hits: &mut [TextHitWire]) {
    hits.sort_unstable_by(|a, b| b.score.cmp(&a.score).then(a.key.cmp(&b.key)));
}

/// Build the single-shard seed relation. Each hit binds the scanned variable to its vertex;
/// when a residual projected call exists, the alias binds the score so ordinary downstream
/// machinery projects it without ever evaluating the function.
fn build_text_scan_seeds(
    binding: &str,
    alias: Option<&str>,
    required_label_ids: &[VertexLabelId],
    shard_id: ShardId,
    hits: &[TextHitWire],
) -> Result<BTreeMap<ShardId, SeedRelationWire>, RouterError> {
    let mut seen: HashSet<u64> = HashSet::new();
    let mut rows = Vec::with_capacity(hits.len());
    for hit in hits {
        // One search must not rank the same document twice.
        if !seen.insert(hit.key) {
            return Err(RouterError::InvalidArgument(format!(
                "duplicate text search hit for document key {}",
                hit.key
            )));
        }
        let vertex_id = u32::try_from(hit.key).map_err(|_| {
            RouterError::InvalidArgument(format!(
                "text search document key {} does not fit a local vertex id",
                hit.key
            ))
        })?;
        rows.push(SeedRowWire {
            vertex_bindings: vec![SeedVertexBinding {
                variable: binding.to_string(),
                local_vertex_id: vertex_id,
                required_vertex_label_ids: required_label_ids.iter().map(|l| l.raw()).collect(),
            }],
            float64_bindings: alias.map_or_default(|name| {
                vec![SeedFloat64Binding {
                    variable: name.to_string(),
                    value: text_score_value(hit.score),
                }]
            }),
        });
    }
    let mut by_shard = BTreeMap::new();
    by_shard.insert(
        shard_id,
        SeedRelationWire {
            entries: Vec::new(),
            rows,
            complete_prefix_rows: false,
        },
    );
    Ok(by_shard)
}

// ════════════════════════════════════════════════════════════════════════════════
// Plan rewrite
// ════════════════════════════════════════════════════════════════════════════════

/// Strip the leading `TextScan` (seeds replace the anchor scan) and swap the residual
/// projected call for a plain reference to the seeded alias variable.
fn rewrite_executable_plan(
    plan: &PhysicalPlan,
    project_op_index: Option<usize>,
    alias: Option<&str>,
    skip_op_index: Option<usize>,
) -> Result<PhysicalPlan, RouterError> {
    let rewrite_at = match (project_op_index, alias) {
        (Some(index), Some(name)) => Some((index, name)),
        (None, None) => None,
        (Some(_), None) | (None, Some(_)) => {
            return Err(RouterError::InvalidArgument(
                "internal: residual call and alias must agree".into(),
            ));
        }
    };
    let tail: Vec<PlanOp> = plan.ops()[1..]
        .iter()
        .enumerate()
        .filter(|(idx, _)| Some(idx + 1) != skip_op_index)
        .map(|(idx, op)| match rewrite_at {
            Some((index, name)) if idx + 1 == index => rewrite_project_op(op, name),
            _ => op.clone(),
        })
        .collect();
    Ok(PhysicalPlan::from_parts(
        tail,
        plan.diagnostics().clone(),
        plan.annotations().clone(),
    ))
}

fn rewrite_project_op(op: &PlanOp, alias: &str) -> PlanOp {
    let PlanOp::Project { columns, distinct } = op else {
        return op.clone();
    };
    let columns: Vec<ProjectColumn> = columns
        .iter()
        .map(|col| {
            if is_text_score_call(&col.expr) {
                ProjectColumn {
                    expr: Expr::new(ExprKind::Variable(alias.to_string())),
                    alias: col.alias.clone(),
                }
            } else {
                col.clone()
            }
        })
        .collect();
    PlanOp::Project {
        columns,
        distinct: *distinct,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leaph_gql_planner::plan::{NodeLabelRef, PhysicalPlan};

    fn vertices(ranked: Vec<RankedText>) -> Vec<u32> {
        ranked.into_iter().map(|r| r.vertex).collect()
    }

    #[test]
    fn ranked_text_vertices_orders_truncates_and_fails_closed() {
        let hits = vec![
            TextHitWire { key: 3, score: 1 },
            TextHitWire { key: 1, score: 4 },
            TextHitWire { key: 2, score: 4 },
        ];
        assert_eq!(
            vertices(ranked_text_vertices(hits.clone(), None, 2).expect("ranked")),
            vec![1, 2],
            "score desc, then key asc, cut to the window"
        );
        assert_eq!(
            ranked_text_vertices(hits.clone(), Some(&[1, 2, 3]), 10).expect("ranked"),
            vec![
                RankedText {
                    vertex: 1,
                    score: 4
                },
                RankedText {
                    vertex: 2,
                    score: 4
                },
                RankedText {
                    vertex: 3,
                    score: 1
                },
            ],
            "each vertex keeps its score"
        );
        let outside = ranked_text_vertices(hits, Some(&[1, 2]), 10).expect_err("unrequested");
        assert!(outside.to_string().contains("unrequested document key 3"));
        let repeated = ranked_text_vertices(
            vec![
                TextHitWire { key: 5, score: 1 },
                TextHitWire { key: 5, score: 2 },
            ],
            None,
            10,
        )
        .expect_err("duplicate");
        assert!(repeated.to_string().contains("duplicate text search hit"));
        let wide = ranked_text_vertices(
            vec![TextHitWire {
                key: u64::from(u32::MAX) + 1,
                score: 1,
            }],
            None,
            10,
        )
        .expect_err("key past u32");
        assert!(wide.to_string().contains("does not fit a local vertex id"));
    }

    /// Hits scoring the given whole points, in the wire's fixed point.
    fn hits(keys_scores: &[(u64, u32)]) -> Vec<TextHitWire> {
        keys_scores
            .iter()
            .map(|&(key, score)| TextHitWire {
                key,
                score: score << gleaph_graph_kernel::text_wire::TEXT_SCORE_FRACTION_BITS,
            })
            .collect()
    }

    fn text_scan_op() -> PlanOp {
        PlanOp::TextScan {
            variable: "n".into(),
            label: NodeLabelRef::from("Document"),
            property: "body".into(),
            query: TextQuery::new(
                ScanValue::Literal(leaph_gql::Value::Text("index".into())),
                TextMatch::Terms,
            ),
            mode: TextScanMode::Threshold {
                cmp: CmpOp::Gt,
                bound: ScanValue::Literal(leaph_gql::Value::Float64(0.5)),
            },
            property_projection: None,
        }
    }

    fn project_call_op(alias: &str) -> PlanOp {
        PlanOp::Project {
            columns: vec![ProjectColumn {
                expr: Expr::new(ExprKind::FunctionCall {
                    name: leaph_gql::ast::ObjectName::simple("text_score"),
                    args: vec![
                        Expr::new(ExprKind::PropertyAccess {
                            expr: Box::new(Expr::new(ExprKind::Variable("n".into()))),
                            property: "body".into(),
                        }),
                        Expr::new(ExprKind::Literal(leaph_gql::Value::Text("index".into()))),
                    ],
                    distinct: false,
                }),
                alias: Some(alias.into()),
            }],
            distinct: false,
        }
    }

    #[test]
    fn sort_orders_by_score_desc_then_key_asc() {
        let mut sorted = hits(&[(7, 9), (2, 12), (5, 9)]);
        sort_hits_deterministically(&mut sorted);
        assert_eq!(
            sorted.iter().map(|hit| hit.key).collect::<Vec<_>>(),
            vec![2, 5, 7],
            "highest score first; among equal scores the smaller key wins"
        );
    }

    #[test]
    fn seeds_bind_vertex_label_and_optional_score_alias() {
        let shard_id = ShardId::new(0);
        let by_shard = build_text_scan_seeds(
            "n",
            Some("score"),
            &[VertexLabelId::from_raw(4)],
            shard_id,
            &hits(&[(11, 30), (3, 20)]),
        )
        .expect("seeds");
        let rows = &by_shard[&shard_id].rows;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].vertex_bindings[0].variable, "n");
        assert_eq!(rows[0].vertex_bindings[0].local_vertex_id, 11);
        assert_eq!(
            rows[0].vertex_bindings[0].required_vertex_label_ids,
            vec![4]
        );
        assert_eq!(rows[0].float64_bindings[0].variable, "score");
        assert_eq!(rows[0].float64_bindings[0].value, 30.0);
        assert_eq!(rows[1].float64_bindings[0].value, 20.0);
    }

    #[test]
    fn seeds_without_alias_bind_no_score_columns() {
        let shard_id = ShardId::new(0);
        let by_shard =
            build_text_scan_seeds("n", None, &[], shard_id, &hits(&[(11, 30)])).expect("seeds");
        assert!(by_shard[&shard_id].rows[0].float64_bindings.is_empty());
    }

    #[test]
    fn duplicate_hit_keys_fail_closed() {
        let seeded = build_text_scan_seeds(
            "n",
            None,
            &[],
            ShardId::new(0),
            &hits(&[(11, 30), (11, 25)]),
        );
        assert!(
            matches!(seeded, Err(RouterError::InvalidArgument(ref msg)) if msg.contains("duplicate")),
            "unexpected result: {seeded:?}"
        );
    }

    #[test]
    fn oversized_document_keys_fail_closed() {
        let seeded = build_text_scan_seeds(
            "n",
            None,
            &[],
            ShardId::new(0),
            &hits(&[(u64::from(u32::MAX) + 1, 30)]),
        );
        assert!(matches!(seeded, Err(RouterError::InvalidArgument(_))));
    }

    #[test]
    fn threshold_compares_fractional_scores() {
        // BM25 scores are fractional: 1.5 passes `> 1` and fails `> 1.5`.
        let half_up = TextHitWire {
            key: 1,
            score: 3 << (gleaph_graph_kernel::text_wire::TEXT_SCORE_FRACTION_BITS - 1),
        };
        let mut over_one = vec![half_up];
        retain_threshold(&mut over_one, CmpOp::Gt, 1.0);
        assert_eq!(over_one.len(), 1);
        let mut over_one_and_half = vec![half_up];
        retain_threshold(&mut over_one_and_half, CmpOp::Gt, 1.5);
        assert!(over_one_and_half.is_empty());
    }

    #[test]
    fn threshold_retains_strict_and_inclusive_bounds_only() {
        let mut strict = hits(&[(1, 60), (2, 50), (3, 40)]);
        retain_threshold(&mut strict, CmpOp::Gt, 50.0);
        assert_eq!(strict.len(), 1, "`>` excludes equal scores");

        let mut inclusive = hits(&[(1, 60), (2, 50), (3, 40)]);
        retain_threshold(&mut inclusive, CmpOp::Ge, 50.0);
        assert_eq!(inclusive.len(), 2, "`>=` includes equal scores");

        // Defensive arm: un-lowerable operators keep nothing rather than guessing.
        let mut eq = hits(&[(1, 60)]);
        retain_threshold(&mut eq, CmpOp::Eq, 60.0);
        assert!(eq.is_empty());
    }

    #[test]
    fn scan_queries_resolve_literals_and_parameters() {
        let mut params = BTreeMap::new();
        params.insert("q".to_string(), leaph_gql::Value::Text("needle".into()));

        let literal = ScanValue::Literal(leaph_gql::Value::Text("literal".into()));
        assert_eq!(
            resolve_scan_query(&literal, &params).expect("literal"),
            "literal"
        );
        let parameter = ScanValue::Parameter("$q".into());
        assert_eq!(
            resolve_scan_query(&parameter, &params).expect("parameter"),
            "needle"
        );

        let mut wrong_type = BTreeMap::new();
        wrong_type.insert("q".to_string(), leaph_gql::Value::Int64(7));
        assert!(resolve_scan_query(&parameter, &wrong_type).is_err());
        assert!(resolve_scan_query(&parameter, &BTreeMap::new()).is_err());
        let numeric = ScanValue::Literal(leaph_gql::Value::Int64(7));
        assert!(resolve_scan_query(&numeric, &params).is_err());
    }

    #[test]
    fn topk_limits_resolve_positive_integers_with_clamp_headroom() {
        let mut params = BTreeMap::new();
        params.insert("k".to_string(), leaph_gql::Value::Int64(9));

        let literal = ScanValue::Literal(leaph_gql::Value::Int64(5));
        assert_eq!(resolve_scan_limit(&literal, &params).expect("literal"), 5);
        let parameter = ScanValue::Parameter("$k".into());
        assert_eq!(resolve_scan_limit(&parameter, &params).expect("param"), 9);

        let zero = ScanValue::Literal(leaph_gql::Value::Int64(0));
        assert!(resolve_scan_limit(&zero, &params).is_err());
        let negative = ScanValue::Literal(leaph_gql::Value::Int64(-3));
        assert!(resolve_scan_limit(&negative, &params).is_err());
        let overflowing = ScanValue::Literal(leaph_gql::Value::Uint64(u64::MAX));
        assert!(resolve_scan_limit(&overflowing, &params).is_err());
    }

    #[test]
    fn threshold_bounds_resolve_numeric_values_only() {
        let float = ScanValue::Literal(leaph_gql::Value::Float64(0.25));
        assert_eq!(
            resolve_scan_bound(&float, &BTreeMap::new()).expect("float"),
            0.25
        );
        let int = ScanValue::Literal(leaph_gql::Value::Int64(1));
        assert_eq!(
            resolve_scan_bound(&int, &BTreeMap::new()).expect("int"),
            1.0
        );

        let mut params = BTreeMap::new();
        params.insert("t".to_string(), leaph_gql::Value::Float64(0.75));
        let parameter = ScanValue::Parameter("$t".into());
        assert_eq!(
            resolve_scan_bound(&parameter, &params).expect("param"),
            0.75
        );

        let text = ScanValue::Literal(leaph_gql::Value::Text("high".into()));
        assert!(resolve_scan_bound(&text, &params).is_err());
    }

    #[test]
    fn detection_separates_scans_from_residual_mentions() {
        let scan_plan = PhysicalPlan::from_ops(vec![text_scan_op()]);
        assert!(contains_text_scan(scan_plan.ops()));
        assert!(!plan_mentions_text_score(&scan_plan));

        let mention_plan = PhysicalPlan::from_ops(vec![project_call_op("score")]);
        assert!(!contains_text_scan(mention_plan.ops()));
        assert!(plan_mentions_text_score(&mention_plan));

        let neutral = PhysicalPlan::from_ops(vec![PlanOp::NodeScan {
            variable: "n".into(),
            label: None,
            property_projection: None,
        }]);
        assert!(!contains_text_scan(neutral.ops()));
        assert!(!plan_mentions_text_score(&neutral));
    }

    #[test]
    fn entry_returns_none_for_unrelated_plans_and_rejects_unlowered_mentions() {
        let store = RouterStore::new();
        let graph_id = GraphId::from_raw(1);
        let stats = crate::planner_stats::RouterGraphStats::from_property_ids(
            graph_id,
            Default::default(),
            Default::default(),
        );

        let neutral = PhysicalPlan::from_ops(vec![PlanOp::NodeScan {
            variable: "n".into(),
            label: None,
            property_projection: None,
        }]);
        let result = futures::executor::block_on(try_execute_gql_text_scan(
            crate::gql_search::SearchEntry {
                plan: &neutral,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &stats,
                store: &store,
                caller: candid::Principal::anonymous(),
            },
            None,
        ))
        .expect("no error");
        assert!(result.is_none(), "unrelated plans must fall through");

        let unlowered = PhysicalPlan::from_ops(vec![project_call_op("score")]);
        let err = futures::executor::block_on(try_execute_gql_text_scan(
            crate::gql_search::SearchEntry {
                plan: &unlowered,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &stats,
                store: &store,
                caller: candid::Principal::anonymous(),
            },
            None,
        ))
        .expect_err("residual mention without a scan must fail closed");
        assert!(
            matches!(err, RouterError::InvalidArgument(ref msg) if msg.contains("did not lower")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn entry_enforces_query_mode_and_leading_scan_position() {
        let store = RouterStore::new();
        let graph_id = GraphId::from_raw(1);
        let stats = crate::planner_stats::RouterGraphStats::from_property_ids(
            graph_id,
            Default::default(),
            Default::default(),
        );

        let update_err = futures::executor::block_on(try_execute_gql_text_scan(
            crate::gql_search::SearchEntry {
                plan: &PhysicalPlan::from_ops(vec![text_scan_op()]),
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Update,
                stats: &stats,
                store: &store,
                caller: candid::Principal::anonymous(),
            },
            None,
        ))
        .expect_err("mutation programs are rejected in this slice");
        assert!(matches!(update_err, RouterError::InvalidArgument(_)));

        let trailing = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: None,
                property_projection: None,
            },
            text_scan_op(),
        ]);
        let position_err = futures::executor::block_on(try_execute_gql_text_scan(
            crate::gql_search::SearchEntry {
                plan: &trailing,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &stats,
                store: &store,
                caller: candid::Principal::anonymous(),
            },
            None,
        ))
        .expect_err("non-leading TextScan must be rejected");
        // Non-leading scans route to the candidate barrier first. This bare shape
        // (no trailing Project) still fails there even though a well-formed
        // compound barrier is accepted since the compound slice.
        assert!(
            matches!(position_err, RouterError::InvalidArgument(ref msg) if msg.contains("candidate text_score unsupported")),
            "unexpected error: {position_err:?}"
        );
    }

    fn compound_text_scan_op() -> PlanOp {
        PlanOp::TextScan {
            variable: "n".into(),
            label: NodeLabelRef::from("Document"),
            property: "body".into(),
            query: TextQuery::new(
                ScanValue::Literal(leaph_gql::Value::Text("index".into())),
                TextMatch::Terms,
            ),
            mode: TextScanMode::ThresholdTopK {
                cmp: CmpOp::Gt,
                bound: ScanValue::Literal(leaph_gql::Value::Float64(0.5)),
                limit: ScanValue::Literal(leaph_gql::Value::Int64(2)),
                rank: TextTopkRank::ScoreDescNullsLast,
            },
            property_projection: None,
        }
    }

    /// Store fixture with one graph whose (`Document`, `body`) pair is interned, so
    /// `analyze_text_scan_shape` can resolve the scan's label and property.
    fn analyzed_store() -> (RouterStore, GraphId) {
        use crate::facade::auth;
        use crate::init::RouterInitArgs;

        let store = RouterStore::new();
        let admin = candid::Principal::from_slice(&[1; 29]);
        store.init_from_args(&RouterInitArgs {
            issuing_principal: admin,
            initial_admins: vec![],
            provision_canister: None,
        });
        auth::grant_admins(&[admin]);
        crate::facade::store::catalog_test_support::register_graph(
            &store,
            admin,
            "tenant.text.compound",
        );
        let graph_id = store
            .resolve_graph_id("tenant.text.compound")
            .expect("graph");
        store
            .admin_intern_vertex_label(admin, "tenant.text.compound", "Document")
            .expect("label");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            "tenant.text.compound",
            "body",
        );
        (store, graph_id)
    }

    #[test]
    fn shape_analysis_accepts_compound_mode_and_carries_it() {
        let (store, graph_id) = analyzed_store();
        let plan = PhysicalPlan::from_ops(vec![compound_text_scan_op(), project_call_op("score")]);
        let shape = analyze_text_scan_shape(&plan, graph_id, &store).expect("compound shape");
        assert!(matches!(
            shape.mode,
            TextScanMode::ThresholdTopK { cmp: CmpOp::Gt, .. }
        ));
        assert_eq!(shape.alias.as_deref(), Some("score"));
    }

    #[test]
    fn shape_analysis_requires_the_residual_call_to_match_the_scan_kind() {
        let (store, graph_id) = analyzed_store();
        let PlanOp::TextScan {
            variable,
            label,
            property,
            query,
            mode,
            property_projection,
        } = compound_text_scan_op()
        else {
            unreachable!("compound_text_scan_op builds a TextScan");
        };
        let phrase_scan = PlanOp::TextScan {
            variable,
            label,
            property,
            query: TextQuery::new(query.text().clone(), TextMatch::Phrase),
            mode,
            property_projection,
        };
        // A `text_score` column over a phrase scan would label phrase scores as term scores.
        let plan = PhysicalPlan::from_ops(vec![phrase_scan.clone(), project_call_op("score")]);
        let err = analyze_text_scan_shape(&plan, graph_id, &store).expect_err("kind mismatch");
        assert!(err.to_string().contains("text_phrase_score"), "{err}");

        let PlanOp::Project {
            mut columns,
            distinct,
        } = project_call_op("score")
        else {
            unreachable!("project_call_op builds a Project");
        };
        let ExprKind::FunctionCall { name, .. } = &mut columns[0].expr.kind else {
            unreachable!("project_call_op projects a call");
        };
        *name = leaph_gql::ast::ObjectName::simple("text_phrase_score");
        let plan = PhysicalPlan::from_ops(vec![phrase_scan, PlanOp::Project { columns, distinct }]);
        let shape = analyze_text_scan_shape(&plan, graph_id, &store).expect("phrase shape");
        assert_eq!(shape.query.matching(), TextMatch::Phrase);
        assert_eq!(shape.alias.as_deref(), Some("score"));
    }

    #[test]
    fn compound_execution_retains_threshold_then_truncates_in_ranked_order() {
        // Score-ranked window (as `sort_hits_deterministically` produced): threshold
        // excludes some of the window, truncate to k < filtered len.
        let mut window = hits(&[(9, 20), (2, 70), (5, 50), (7, 50), (3, 90)]);
        sort_hits_deterministically(&mut window);
        retain_threshold(&mut window, CmpOp::Gt, 40.0);
        window.truncate(2);
        assert_eq!(
            window.iter().map(|hit| hit.key).collect::<Vec<_>>(),
            vec![3, 2],
            "top-k of the filtered set in (score DESC, key ASC) order"
        );
    }

    #[test]
    fn leading_want_counts_the_offset_in_its_window() {
        let mut params = BTreeMap::new();
        params.insert("k".to_string(), leaph_gql::Value::Int64(500));
        let top_k = TextScanMode::TopK {
            limit: ScanValue::Parameter("$k".into()),
            rank: TextTopkRank::ScoreDescNullsLast,
        };
        let want = LeadingWant::resolve(&top_k, 20, &params).expect("top-k want");
        assert_eq!(want.window(), Some(500));
        assert_eq!(want.threshold(), None);
        // A window wider than one TEXT call still starts there; the rounds clamp it.
        assert_eq!(want.first_request(), 500);
        let err = LeadingWant::resolve(&top_k, 501, &params).expect_err("offset past the window");
        assert!(err.to_string().contains("OFFSET"), "{err}");
    }

    #[test]
    fn leading_want_of_a_bare_threshold_asks_for_every_hit_at_once() {
        let mode = TextScanMode::Threshold {
            cmp: CmpOp::Gt,
            bound: ScanValue::Literal(leaph_gql::Value::Float64(1.5)),
        };
        let want = LeadingWant::resolve(&mode, 0, &BTreeMap::new()).expect("threshold want");
        assert_eq!(want.window(), None);
        assert_eq!(want.threshold(), Some((CmpOp::Gt, 1.5)));
        assert_eq!(want.first_request(), MAX_SEARCH_K);
    }

    #[test]
    fn leading_want_of_a_compound_keeps_both_halves() {
        let mode = TextScanMode::ThresholdTopK {
            cmp: CmpOp::Ge,
            bound: ScanValue::Literal(leaph_gql::Value::Float64(2.0)),
            limit: ScanValue::Literal(leaph_gql::Value::Int64(10)),
            rank: TextTopkRank::ScoreDescNullsLast,
        };
        let want = LeadingWant::resolve(&mode, 0, &BTreeMap::new()).expect("compound want");
        assert_eq!(want.window(), Some(10));
        assert_eq!(want.threshold(), Some((CmpOp::Ge, 2.0)));
    }

    #[test]
    fn compound_empty_post_threshold_set_yields_empty_seeds_without_error() {
        let mut window = hits(&[(1, 30), (2, 20)]);
        retain_threshold(&mut window, CmpOp::Gt, 90.0);
        assert!(window.is_empty());
        window.truncate(5);
        let seeded = build_text_scan_seeds("n", Some("score"), &[], ShardId::new(0), &window)
            .expect("empty hits seed cleanly");
        assert!(seeded[&ShardId::new(0)].rows.is_empty());
    }

    #[test]
    fn resolver_matrix_is_visible_only_for_ready_targeted_definitions() {
        use crate::facade::auth;
        use crate::init::RouterInitArgs;

        let store = RouterStore::new();
        let admin = candid::Principal::from_slice(&[1; 29]);
        store.init_from_args(&RouterInitArgs {
            issuing_principal: admin,
            initial_admins: vec![],
            provision_canister: None,
        });
        auth::grant_admins(&[admin]);
        crate::facade::store::catalog_test_support::register_graph(
            &store,
            admin,
            "tenant.text.exec",
        );
        let graph_id = store.resolve_graph_id("tenant.text.exec").expect("graph");
        store
            .admin_intern_vertex_label(admin, "tenant.text.exec", "Document")
            .expect("label");
        let label_id = store
            .lookup_vertex_label_id(graph_id, "Document")
            .expect("label id");
        let property_id = crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            "tenant.text.exec",
            "body",
        );
        let index_name_id = crate::facade::stable::index_name_catalog::intern_index_name(
            graph_id,
            "doc_body_text_idx",
        )
        .expect("intern name");
        let raw_id = text_index_catalog::allocate_text_index_id().expect("allocate");

        // Absent: nothing registered yet.
        assert!(resolve_text_index(graph_id, label_id, property_id, TextMatch::Terms).is_err());

        // Provisioned definitions are born `Backfilling`: planner-INVISIBLE even though
        // a row exists, closing the empty-but-visible false-negative window.
        text_index_catalog::register_text_index(
            graph_id,
            text_index_catalog::TextIndexDefinition {
                text_index_id: raw_id,
                index_name_id,
                label_id,
                property_id,
                analyzer_id: crate::index_catalog::TEXT_INDEX_ANALYZER_V0,
                kinds: vec![],
                positions: Default::default(),
                language: Default::default(),
                stop_words: Default::default(),
                document_limit: Default::default(),
                target: Some(candid::Principal::management_canister()),
            },
            false,
        )
        .expect("register provisioned definition");
        assert!(
            resolve_text_index(graph_id, label_id, property_id, TextMatch::Terms).is_err(),
            "Backfilling definitions must stay invisible to text execution"
        );

        // Convergence flips `Backfilling -> Ready`: only now does the resolver bind.
        text_index_catalog::complete_text_backfill(graph_id, raw_id).expect("converge backfill");
        let resolved = resolve_text_index(graph_id, label_id, property_id, TextMatch::Terms)
            .expect("Ready definition resolves");
        assert_eq!(resolved.text_index_id, raw_id);

        // A phrase needs positions: the definition above keeps none, so it fails before
        // any TEXT I/O instead of degrading to a term search.
        let err = resolve_text_index(graph_id, label_id, property_id, TextMatch::Phrase)
            .expect_err("no positions");
        assert!(err.to_string().contains("WITH POSITIONS"), "{err}");

        // A definition created WITH POSITIONS serves both kinds.
        let title_id = crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            "tenant.text.exec",
            "title",
        );
        let title_name_id = crate::facade::stable::index_name_catalog::intern_index_name(
            graph_id,
            "doc_title_text_idx",
        )
        .expect("intern name");
        let title_raw_id = text_index_catalog::allocate_text_index_id().expect("allocate");
        text_index_catalog::register_text_index(
            graph_id,
            text_index_catalog::TextIndexDefinition {
                text_index_id: title_raw_id,
                index_name_id: title_name_id,
                label_id,
                property_id: title_id,
                analyzer_id: crate::index_catalog::TEXT_INDEX_ANALYZER_V0,
                kinds: vec![],
                positions: TextPositions::Kept,
                language: Default::default(),
                stop_words: Default::default(),
                document_limit: Default::default(),
                target: Some(candid::Principal::management_canister()),
            },
            false,
        )
        .expect("register provisioned definition");
        text_index_catalog::complete_text_backfill(graph_id, title_raw_id)
            .expect("converge backfill");
        for matching in [TextMatch::Terms, TextMatch::Phrase] {
            let resolved = resolve_text_index(graph_id, label_id, title_id, matching)
                .expect("a positional definition serves every kind");
            assert_eq!(resolved.text_index_id, title_raw_id);
        }
    }
}

#[cfg(test)]
mod candidate_barrier_tests {
    use super::super::gql_text_scan::*;
    use leaph_gql::ast::{Expr, ExprKind};
    use leaph_gql_planner::plan::{
        NodeLabelRef, PhysicalPlan, PlanAnnotations, PlanDiagnostics, PlanOp, ProjectColumn,
        ScanValue, TextScanMode,
    };
    use std::collections::BTreeMap;

    fn test_plan(ops: Vec<PlanOp>) -> PhysicalPlan {
        PhysicalPlan::from_parts(ops, PlanDiagnostics::default(), PlanAnnotations::default())
    }

    fn node_scan_d() -> PlanOp {
        PlanOp::NodeScan {
            variable: "d".into(),
            label: Some(NodeLabelRef::from("Document")),
            property_projection: None,
        }
    }

    fn barrier_scan(limit: i64) -> PlanOp {
        barrier_scan_with_rank(limit, TextTopkRank::ScoreDescNullsLast)
    }

    fn barrier_scan_with_rank(limit: i64, rank: TextTopkRank) -> PlanOp {
        PlanOp::TextScan {
            variable: "d".into(),
            label: NodeLabelRef::from("Document"),
            property: "body".into(),
            query: TextQuery::new(
                ScanValue::Literal(leaph_gql::Value::Text("hello".into())),
                TextMatch::Terms,
            ),
            mode: TextScanMode::TopK {
                limit: ScanValue::Literal(leaph_gql::Value::Int64(limit)),
                rank,
            },
            property_projection: None,
        }
    }

    fn score_call_expr() -> Expr {
        Expr::new(ExprKind::FunctionCall {
            name: leaph_gql::ast::ObjectName::simple("text_score"),
            args: vec![
                Expr::new(ExprKind::PropertyAccess {
                    expr: Box::new(Expr::new(ExprKind::Variable("d".into()))),
                    property: "body".into(),
                }),
                Expr::new(ExprKind::Literal(leaph_gql::Value::Text("hello".into()))),
            ],
            distinct: false,
        })
    }

    fn barrier_scan_threshold() -> PlanOp {
        PlanOp::TextScan {
            variable: "d".into(),
            label: NodeLabelRef::from("Document"),
            property: "body".into(),
            query: TextQuery::new(
                ScanValue::Literal(leaph_gql::Value::Text("hello".into())),
                TextMatch::Terms,
            ),
            mode: TextScanMode::Threshold {
                cmp: CmpOp::Gt,
                bound: ScanValue::Literal(leaph_gql::Value::Float64(0.5)),
            },
            property_projection: None,
        }
    }

    fn barrier_scan_compound() -> PlanOp {
        PlanOp::TextScan {
            variable: "d".into(),
            label: NodeLabelRef::from("Document"),
            property: "body".into(),
            query: TextQuery::new(
                ScanValue::Literal(leaph_gql::Value::Text("hello".into())),
                TextMatch::Terms,
            ),
            mode: TextScanMode::ThresholdTopK {
                cmp: CmpOp::Gt,
                bound: ScanValue::Literal(leaph_gql::Value::Float64(0.5)),
                limit: ScanValue::Literal(leaph_gql::Value::Int64(10)),
                rank: TextTopkRank::ScoreDescNullsLast,
            },
            property_projection: None,
        }
    }

    fn tail_project_no_score() -> PlanOp {
        PlanOp::Project {
            columns: vec![ProjectColumn {
                expr: Expr::new(ExprKind::PropertyAccess {
                    expr: Box::new(Expr::new(ExprKind::Variable("d".into()))),
                    property: "title".into(),
                }),
                alias: None,
            }],
            distinct: false,
        }
    }

    fn tail_project() -> PlanOp {
        PlanOp::Project {
            columns: vec![
                ProjectColumn {
                    expr: Expr::new(ExprKind::PropertyAccess {
                        expr: Box::new(Expr::new(ExprKind::Variable("d".into()))),
                        property: "title".into(),
                    }),
                    alias: None,
                },
                ProjectColumn {
                    expr: score_call_expr(),
                    alias: Some("score".into()),
                },
            ],
            distinct: false,
        }
    }

    fn tail_project_distinct() -> PlanOp {
        let PlanOp::Project { columns, .. } = tail_project() else {
            panic!("tail");
        };
        PlanOp::Project {
            columns,
            distinct: true,
        }
    }

    fn params() -> BTreeMap<String, leaph_gql::Value> {
        BTreeMap::new()
    }

    fn policy_filter(property: &str, value: i64) -> PlanOp {
        PlanOp::PropertyFilter {
            predicates: vec![Expr::new(ExprKind::Compare {
                left: Box::new(Expr::new(ExprKind::PropertyAccess {
                    expr: Box::new(Expr::new(ExprKind::Variable("d".into()))),
                    property: property.into(),
                })),
                op: CmpOp::Gt,
                right: Box::new(Expr::new(ExprKind::Literal(leaph_gql::Value::Int64(value)))),
            })],
            stage: leaph_gql_planner::plan::PROPERTY_FILTER_STAGE_POLICY_CHAIN,
        }
    }

    #[test]
    fn barrier_shape_drops_a_tail_policy_filter_already_applied_by_the_prefix() {
        let policy = policy_filter("rank", 5);
        let plan = test_plan(vec![
            node_scan_d(),
            policy.clone(),
            barrier_scan(20),
            policy,
            tail_project(),
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert_eq!(shape.scan_idx, 2);
        assert_eq!(shape.project_idx, 4);

        let tail_only = test_plan(vec![
            node_scan_d(),
            barrier_scan(20),
            policy_filter("rank", 5),
            tail_project(),
        ]);
        assert!(
            analyze_candidate_barrier_shape(&tail_only, &params()).is_err(),
            "a tail-only policy filter must fail closed"
        );
    }

    #[test]
    fn barrier_shape_accepts_target_layout() {
        let plan = test_plan(vec![node_scan_d(), barrier_scan(20), tail_project()]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert_eq!(shape.scan_idx, 1);
        assert_eq!(shape.variable, "d");
        assert!(matches!(
            shape.mode,
            CandidateBarrierMode::TopK {
                limit: 20,
                rank: TextTopkRank::ScoreDescNullsLast
            }
        ));
        assert_eq!(shape.score_col_idx, Some(1));
        assert_eq!(shape.user_col_count, 1);
    }

    #[test]
    fn barrier_shape_pairs_the_residual_call_with_the_scan_kind() {
        let phrase = |op: PlanOp| {
            let PlanOp::TextScan {
                variable,
                label,
                property,
                query,
                mode,
                property_projection,
            } = op
            else {
                unreachable!("a TextScan");
            };
            PlanOp::TextScan {
                variable,
                label,
                property,
                query: TextQuery::new(query.text().clone(), TextMatch::Phrase),
                mode,
                property_projection,
            }
        };
        let phrase_tail = || {
            let PlanOp::Project {
                mut columns,
                distinct,
            } = tail_project()
            else {
                unreachable!("a Project");
            };
            let ExprKind::FunctionCall { name, .. } = &mut columns[1].expr.kind else {
                unreachable!("the score column is a call");
            };
            *name = leaph_gql::ast::ObjectName::simple("text_phrase_score");
            PlanOp::Project { columns, distinct }
        };
        let plan = test_plan(vec![node_scan_d(), phrase(barrier_scan(20)), phrase_tail()]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("phrase shape");
        assert_eq!(shape.query.matching(), TextMatch::Phrase);
        assert_eq!(shape.score_col_idx, Some(1));
        // A `text_score` column over a phrase barrier is not the scanned call; as a second
        // call on the same property it fails closed.
        let plan = test_plan(vec![
            node_scan_d(),
            phrase(barrier_scan(20)),
            tail_project(),
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        let plan = test_plan(vec![node_scan_d(), barrier_scan(20), phrase_tail()]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
    }

    #[test]
    fn barrier_shape_rejects_leading_scan_limit_prefix_and_over_limit() {
        // Leading scan takes the seed path.
        let plan = test_plan(vec![barrier_scan(20), tail_project()]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        // A Limit inside the prefix narrows candidates before scoring.
        let plan = test_plan(vec![
            node_scan_d(),
            PlanOp::Limit {
                count: None,
                offset: None,
            },
            barrier_scan(20),
            tail_project(),
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        // LIMIT beyond the admission cap fails closed.
        let over = i64::try_from(MAX_CANDIDATE_PREFIX_ROWS + 1).expect("cap fits");
        let plan = test_plan(vec![node_scan_d(), barrier_scan(over), tail_project()]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        let at_cap = i64::try_from(MAX_CANDIDATE_PREFIX_ROWS).expect("cap fits");
        let plan = test_plan(vec![node_scan_d(), barrier_scan(at_cap), tail_project()]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_ok());
    }

    fn index_scan_d() -> PlanOp {
        PlanOp::IndexScan {
            variable: "d".into(),
            property: "year".into(),
            value: ScanValue::Literal(leaph_gql::Value::Int64(2000)),
            cmp: CmpOp::Gt,
            property_projection: None,
            ordered_by_sort: None,
        }
    }

    fn labeled_d() -> PlanOp {
        PlanOp::PropertyFilter {
            predicates: vec![Expr::new(ExprKind::IsLabeled {
                expr: Box::new(Expr::new(ExprKind::Variable("d".into()))),
                label: leaph_gql::types::LabelExpr::Name("Document".into()),
                negated: false,
            })],
            stage: 0,
        }
    }

    /// The leading form's ops, rendered for comparison (`PlanOp` has no equality).
    fn leading_form(ops: Vec<PlanOp>) -> Option<String> {
        let plan = test_plan(ops);
        let barrier = analyze_candidate_barrier_shape(&plan, &params()).expect("barrier shape");
        leading_form_of_barrier(&plan, &barrier).map(|leading| format!("{:?}", leading.ops()))
    }

    fn rendered(ops: Vec<PlanOp>) -> String {
        format!("{ops:?}")
    }

    #[test]
    fn a_filter_only_prefix_has_a_leading_form_without_its_scan() {
        let year = policy_filter("year", 2000);
        let leading = leading_form(vec![
            index_scan_d(),
            labeled_d(),
            year.clone(),
            barrier_scan(15),
            tail_project(),
            skip_limit_op(5),
        ])
        .expect("index-anchored filters run as a leading scan");
        assert_eq!(
            leading,
            rendered(vec![
                barrier_scan(15),
                labeled_d(),
                year,
                tail_project(),
                skip_limit_op(5)
            ])
        );
        // A labeled node scan drops the same way; the compound and threshold modes carry over.
        let leading = leading_form(vec![node_scan_d(), barrier_scan_compound(), tail_project()])
            .expect("node-scan prefix");
        assert_eq!(
            leading,
            rendered(vec![barrier_scan_compound(), tail_project()])
        );
        assert!(
            leading_form(vec![
                node_scan_d(),
                barrier_scan_threshold(),
                tail_project_no_score()
            ])
            .is_some()
        );
    }

    #[test]
    fn prefixes_the_leading_path_cannot_run_have_no_leading_form() {
        // A prefix that binds another vertex is a join, not a filter.
        let second_scan = PlanOp::NodeScan {
            variable: "a".into(),
            label: Some(NodeLabelRef::from("Author")),
            property_projection: None,
        };
        assert_eq!(
            leading_form(vec![
                node_scan_d(),
                second_scan,
                barrier_scan(10),
                tail_project()
            ]),
            None
        );
        // The leading scan ranks best first only.
        assert_eq!(
            leading_form(vec![
                node_scan_d(),
                barrier_scan_with_rank(10, TextTopkRank::ScoreAscNullsLast),
                tail_project()
            ]),
            None
        );
        // DISTINCT dedups across the whole candidate set.
        assert_eq!(
            leading_form(vec![
                node_scan_d(),
                barrier_scan(10),
                tail_project_distinct()
            ]),
            None
        );
        // A second score needs both indexes over one candidate set.
        assert_eq!(
            leading_form(vec![node_scan_d(), barrier_scan(10), tail_project_dual()]),
            None
        );
    }

    #[test]
    fn barrier_shape_rejects_score_mismatch_and_wrapped_score() {
        // No score mention at all: accepted with no score column (threshold-only
        // RETURN shape; the same layout holds for TopK).
        let mut project = tail_project();
        let PlanOp::Project { columns, .. } = &mut project else {
            panic!("project");
        };
        columns[1].expr = Expr::new(ExprKind::Literal(leaph_gql::Value::Int64(1)));
        let plan = test_plan(vec![node_scan_d(), barrier_scan(20), project]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert_eq!(shape.score_col_idx, None);
        assert_eq!(shape.user_col_count, 2);
        // Score call wrapped in arithmetic is not the entire expression.
        let mut project = tail_project();
        let PlanOp::Project { columns, .. } = &mut project else {
            panic!("project");
        };
        columns[1].expr = Expr::new(ExprKind::BinaryOp {
            left: Box::new(score_call_expr()),
            op: leaph_gql::ast::BinaryOp::Add,
            right: Box::new(Expr::new(ExprKind::Literal(leaph_gql::Value::Int64(1)))),
        });
        let plan = test_plan(vec![node_scan_d(), barrier_scan(20), project]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
    }

    #[test]
    fn barrier_shape_accepts_threshold_with_and_without_score_column() {
        // Threshold-only RETURN: no residual score column.
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan_threshold(),
            tail_project_no_score(),
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert!(matches!(
            shape.mode,
            CandidateBarrierMode::Threshold { bound, .. } if bound == 0.5
        ));
        assert_eq!(shape.score_col_idx, None);
        assert_eq!(shape.user_col_count, 1);
        // Projected score alongside the threshold still resolves to the same barrier.
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan_threshold(),
            tail_project(),
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert!(matches!(shape.mode, CandidateBarrierMode::Threshold { .. }));
        assert_eq!(shape.score_col_idx, Some(1));
        assert_eq!(shape.user_col_count, 1);
    }

    #[test]
    // Intentional contract change: the candidate compound barrier
    // (`ThresholdTopK` after a prefix) is now accepted — the threshold applies on
    // the complete candidate hit set and ranking truncates after, so the result
    // stays exact. The former rejection was the pre-compound slice boundary.
    fn barrier_shape_accepts_compound_after_prefix() {
        let mut scan = barrier_scan_threshold();
        let PlanOp::TextScan { mode, .. } = &mut scan else {
            panic!("scan");
        };
        *mode = TextScanMode::ThresholdTopK {
            cmp: CmpOp::Gt,
            bound: ScanValue::Literal(leaph_gql::Value::Float64(0.5)),
            limit: ScanValue::Literal(leaph_gql::Value::Int64(10)),
            rank: TextTopkRank::ScoreDescNullsLast,
        };
        let plan = test_plan(vec![node_scan_d(), scan, tail_project_no_score()]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert!(matches!(
            shape.mode,
            CandidateBarrierMode::Compound { bound, limit: 10, rank: TextTopkRank::ScoreDescNullsLast, .. } if bound == 0.5
        ));
        // The row LIMIT cap is reapplied to the compound limit: 0 and past the prefix cap
        // fail closed, exactly like the TopK admission gate.
        for bad_limit in [
            0,
            i64::try_from(MAX_CANDIDATE_PREFIX_ROWS + 1).expect("cap fits"),
        ] {
            let mut bad_scan = barrier_scan_threshold();
            let PlanOp::TextScan { mode, .. } = &mut bad_scan else {
                panic!("scan");
            };
            *mode = TextScanMode::ThresholdTopK {
                cmp: CmpOp::Gt,
                bound: ScanValue::Literal(leaph_gql::Value::Float64(0.5)),
                limit: ScanValue::Literal(leaph_gql::Value::Int64(bad_limit)),
                rank: TextTopkRank::ScoreDescNullsLast,
            };
            let bad_plan = test_plan(vec![node_scan_d(), bad_scan, tail_project_no_score()]);
            assert!(
                analyze_candidate_barrier_shape(&bad_plan, &params()).is_err(),
                "compound limit {bad_limit} must fail closed"
            );
        }
    }

    fn skip_limit_op(skip: i64) -> PlanOp {
        PlanOp::Limit {
            count: None,
            offset: Some(Expr::new(ExprKind::Literal(leaph_gql::Value::Int64(skip)))),
        }
    }

    #[test]
    fn barrier_shape_accepts_trailing_skip_and_rejects_non_skip_limits() {
        // A pure skip-Limit parks after the RETURN: the shape carries the skip.
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan(15),
            tail_project(),
            skip_limit_op(5),
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert_eq!(shape.skip, 5);
        assert!(matches!(
            shape.mode,
            CandidateBarrierMode::TopK {
                limit: 15,
                rank: TextTopkRank::ScoreDescNullsLast
            }
        ));
        // A row count is a second cap, not a skip.
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan(15),
            tail_project(),
            PlanOp::Limit {
                count: Some(Expr::new(ExprKind::Literal(leaph_gql::Value::Int64(5)))),
                offset: Some(Expr::new(ExprKind::Literal(leaph_gql::Value::Int64(5)))),
            },
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        // A parameterized offset fails closed (parity with the planner).
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan(15),
            tail_project(),
            PlanOp::Limit {
                count: None,
                offset: Some(Expr::new(ExprKind::Parameter("$skip".into()))),
            },
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        // A negative offset fails closed.
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan(15),
            tail_project(),
            skip_limit_op(-1),
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        // A skip after a threshold barrier stays unsupported: the threshold
        // lowering carries no TopK to fuse an OFFSET through.
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan_threshold(),
            tail_project_no_score(),
            skip_limit_op(5),
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
    }

    #[test]
    fn barrier_shape_carries_distinct_across_modes() {
        // A DISTINCT tail is accepted and carried as a flag; the plain tail
        // stays flag-free.
        let plan = test_plan(vec![node_scan_d(), barrier_scan(20), tail_project()]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert!(!shape.distinct);
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan(20),
            tail_project_distinct(),
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert!(shape.distinct);
        assert!(matches!(
            shape.mode,
            CandidateBarrierMode::TopK {
                limit: 20,
                rank: TextTopkRank::ScoreDescNullsLast
            }
        ));
        // Threshold + DISTINCT opens together: the dedup stage is mode-agnostic.
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan_threshold(),
            tail_project_no_score(),
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert!(!shape.distinct);
        let mut scan = barrier_scan_threshold();
        let PlanOp::Project { columns, .. } = tail_project_no_score() else {
            panic!("tail");
        };
        let distinct_tail = PlanOp::Project {
            columns,
            distinct: true,
        };
        let plan = test_plan(vec![node_scan_d(), scan.clone(), distinct_tail]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert!(shape.distinct);
        assert!(matches!(shape.mode, CandidateBarrierMode::Threshold { .. }));
        // Compound + DISTINCT opens through the same flag.
        let PlanOp::TextScan { mode, .. } = &mut scan else {
            panic!("scan");
        };
        *mode = TextScanMode::ThresholdTopK {
            cmp: CmpOp::Gt,
            bound: ScanValue::Literal(leaph_gql::Value::Float64(0.5)),
            limit: ScanValue::Literal(leaph_gql::Value::Int64(10)),
            rank: TextTopkRank::ScoreDescNullsLast,
        };
        let PlanOp::Project { columns, .. } = tail_project_no_score() else {
            panic!("tail");
        };
        let plan = test_plan(vec![
            node_scan_d(),
            scan,
            PlanOp::Project {
                columns,
                distinct: true,
            },
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert!(shape.distinct);
        assert!(matches!(
            shape.mode,
            CandidateBarrierMode::Compound {
                limit: 10,
                rank: TextTopkRank::ScoreDescNullsLast,
                ..
            }
        ));
        // DISTINCT + skip is accepted (dedup runs before skip); threshold +
        // skip stays rejected with or without DISTINCT.
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan(15),
            tail_project_distinct(),
            skip_limit_op(5),
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert!(shape.distinct);
        assert_eq!(shape.skip, 5);
        let PlanOp::Project { columns, .. } = tail_project_no_score() else {
            panic!("tail");
        };
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan_threshold(),
            PlanOp::Project {
                columns,
                distinct: true,
            },
            skip_limit_op(5),
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
    }

    #[test]
    fn barrier_row_window_bypasses_cap_for_distinct() {
        // Plain tails keep the `k + skip` window as the row cap.
        assert_eq!(
            barrier_row_window(
                &CandidateBarrierMode::TopK {
                    limit: 10,
                    rank: TextTopkRank::ScoreDescNullsLast
                },
                false,
                0
            ),
            (10, 10)
        );
        // A DISTINCT tail ranks the full candidate set and takes after dedup.
        assert_eq!(
            barrier_row_window(
                &CandidateBarrierMode::TopK {
                    limit: 10,
                    rank: TextTopkRank::ScoreDescNullsLast
                },
                true,
                0
            ),
            (usize::MAX, 10)
        );
        // With a parked skip the take is the fused window minus the skip
        // (LIMIT k OFFSET n fuses to a k + n window), never the window.
        assert_eq!(
            barrier_row_window(
                &CandidateBarrierMode::TopK {
                    limit: 15,
                    rank: TextTopkRank::ScoreDescNullsLast
                },
                true,
                5
            ),
            (usize::MAX, 10)
        );
        assert_eq!(
            barrier_row_window(
                &CandidateBarrierMode::Compound {
                    cmp: CmpOp::Gt,
                    bound: 0.5,
                    limit: 15,
                    rank: TextTopkRank::ScoreDescNullsLast,
                },
                true,
                5
            ),
            (usize::MAX, 10)
        );
        // Threshold never windows, with or without DISTINCT.
        for distinct in [false, true] {
            assert_eq!(
                barrier_row_window(
                    &CandidateBarrierMode::Threshold {
                        cmp: CmpOp::Gt,
                        bound: 0.5
                    },
                    distinct,
                    0
                ),
                (usize::MAX, usize::MAX)
            );
        }
    }

    #[test]
    fn dedup_wire_rows_keeps_first_occurrence_on_whole_rows() {
        use gleaph_gql_ic::{GqlWireRow, GqlWireValue};
        let row = |title: &str, score: f64| GqlWireRow {
            columns: vec![
                ("title".to_string(), GqlWireValue::Text(title.into())),
                ("s".to_string(), GqlWireValue::Float64(score)),
            ],
        };
        let mut rows = vec![
            row("a", 3.0),
            row("b", 2.0),
            row("a", 3.0),
            // Same title, different score: a whole-row key keeps both.
            // A document-identity dedup would wrongly collapse these.
            row("a", 1.0),
            row("b", 2.0),
        ];
        rows = dedup_wire_rows(rows).expect("rows");
        assert_eq!(rows, vec![row("a", 3.0), row("b", 2.0), row("a", 1.0)]);
        // NULL titles dedup together, matching the Graph whole-row contract.
        let mut nulls = vec![
            GqlWireRow {
                columns: vec![("title".to_string(), GqlWireValue::Null)],
            },
            GqlWireRow {
                columns: vec![("title".to_string(), GqlWireValue::Null)],
            },
        ];
        nulls = dedup_wire_rows(nulls).expect("rows");
        assert_eq!(nulls.len(), 1);
        // Null-mixed whole rows: identical miss rows collapse to one, while a
        // scored row never merges with a miss row (the score column differs).
        // A null-skipping misimplementation would keep both miss rows; a
        // null-blind one would merge the scored row into the miss group.
        let miss = || GqlWireRow {
            columns: vec![
                ("title".to_string(), GqlWireValue::Null),
                ("s".to_string(), GqlWireValue::Null),
            ],
        };
        let mut mixed = vec![row("a", 3.0), miss(), row("a", 3.0), miss()];
        mixed = dedup_wire_rows(mixed).expect("rows");
        assert_eq!(mixed, vec![row("a", 3.0), miss()]);
    }

    fn score_call_on(property: &str) -> Expr {
        Expr::new(ExprKind::FunctionCall {
            name: leaph_gql::ast::ObjectName::simple("text_score"),
            args: vec![
                Expr::new(ExprKind::PropertyAccess {
                    expr: Box::new(Expr::new(ExprKind::Variable("d".into()))),
                    property: property.into(),
                }),
                Expr::new(ExprKind::Literal(leaph_gql::Value::Text("hello".into()))),
            ],
            distinct: false,
        })
    }

    fn tail_project_dual() -> PlanOp {
        PlanOp::Project {
            columns: vec![
                ProjectColumn {
                    expr: Expr::new(ExprKind::PropertyAccess {
                        expr: Box::new(Expr::new(ExprKind::Variable("d".into()))),
                        property: "title".into(),
                    }),
                    alias: None,
                },
                ProjectColumn {
                    expr: score_call_expr(),
                    alias: Some("s1".into()),
                },
                ProjectColumn {
                    expr: score_call_on("blurb"),
                    alias: Some("s2".into()),
                },
            ],
            distinct: false,
        }
    }

    #[test]
    fn barrier_shape_accepts_second_same_variable_call() {
        let plan = test_plan(vec![node_scan_d(), barrier_scan(20), tail_project_dual()]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert_eq!(shape.score_col_idx, Some(1));
        let second = shape.second.expect("second score recorded");
        assert_eq!(second.property, "blurb");
        assert_eq!(second.score_col_idx, 2);
        // The second join composes with a parked skip.
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan(15),
            tail_project_dual(),
            skip_limit_op(5),
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert!(shape.second.is_some());
        assert_eq!(shape.skip, 5);
    }

    #[test]
    fn barrier_shape_accepts_asc_topk_and_rejects_asc_second_call() {
        // ASC barriers admit the same shapes as DESC — except the second
        // join: an ASC second score would reorder the s1-ranked frame the
        // join keys off, so ASC + second fails closed while DESC + second
        // stays composed (see `barrier_shape_accepts_second_same_variable_call`).
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan_with_rank(20, TextTopkRank::ScoreAscNullsLast),
            tail_project(),
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert!(matches!(
            shape.mode,
            CandidateBarrierMode::TopK {
                limit: 20,
                rank: TextTopkRank::ScoreAscNullsLast
            }
        ));
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan_with_rank(20, TextTopkRank::ScoreAscNullsLast),
            tail_project_dual(),
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan_with_rank(20, TextTopkRank::ScoreAscNullsFirst),
            tail_project_dual(),
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
    }

    #[test]
    fn barrier_shape_rejects_second_call_violations() {
        // The scanned call twice is not a dual score.
        let PlanOp::Project { columns, .. } = tail_project() else {
            panic!("tail");
        };
        let mut dup = columns.clone();
        dup.push(ProjectColumn {
            expr: score_call_expr(),
            alias: Some("s1b".into()),
        });
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan(20),
            PlanOp::Project {
                columns: dup,
                distinct: false,
            },
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        let _ = plan;
        // A second variable with no prefix binding stays out of slice 2: the
        // label cannot be proven.
        let other_var = Expr::new(ExprKind::FunctionCall {
            name: leaph_gql::ast::ObjectName::simple("text_score"),
            args: vec![
                Expr::new(ExprKind::PropertyAccess {
                    expr: Box::new(Expr::new(ExprKind::Variable("s".into()))),
                    property: "text".into(),
                }),
                Expr::new(ExprKind::Literal(leaph_gql::Value::Text("hello".into()))),
            ],
            distinct: false,
        });
        let PlanOp::Project { columns, .. } = tail_project() else {
            panic!("tail");
        };
        let mut mixed = columns.clone();
        mixed.push(ProjectColumn {
            expr: other_var,
            alias: Some("s2".into()),
        });
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan(20),
            PlanOp::Project {
                columns: mixed,
                distinct: false,
            },
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        // Threshold and compound barriers stay single-score.
        for scan in [barrier_scan_threshold(), {
            let mut scan = barrier_scan_threshold();
            let PlanOp::TextScan { mode, .. } = &mut scan else {
                panic!("scan");
            };
            *mode = TextScanMode::ThresholdTopK {
                cmp: CmpOp::Gt,
                bound: ScanValue::Literal(leaph_gql::Value::Float64(0.5)),
                limit: ScanValue::Literal(leaph_gql::Value::Int64(10)),
                rank: TextTopkRank::ScoreDescNullsLast,
            };
            scan
        }] {
            let plan = test_plan(vec![node_scan_d(), scan, tail_project_dual()]);
            assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        }
        // DISTINCT plus a second call stays out of both slices.
        let PlanOp::Project { columns, .. } = tail_project_dual() else {
            panic!("tail");
        };
        let plan = test_plan(vec![
            node_scan_d(),
            barrier_scan(20),
            PlanOp::Project {
                columns,
                distinct: true,
            },
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
    }

    fn node_scan_s() -> PlanOp {
        PlanOp::NodeScan {
            variable: "s".into(),
            label: Some(NodeLabelRef::from("Summary")),
            property_projection: None,
        }
    }

    fn score_call_on_var(variable: &str, property: &str) -> Expr {
        Expr::new(ExprKind::FunctionCall {
            name: leaph_gql::ast::ObjectName::simple("text_score"),
            args: vec![
                Expr::new(ExprKind::PropertyAccess {
                    expr: Box::new(Expr::new(ExprKind::Variable(variable.into()))),
                    property: property.into(),
                }),
                Expr::new(ExprKind::Literal(leaph_gql::Value::Text("hello".into()))),
            ],
            distinct: false,
        })
    }

    fn tail_project_dual_var() -> PlanOp {
        PlanOp::Project {
            columns: vec![
                ProjectColumn {
                    expr: Expr::new(ExprKind::PropertyAccess {
                        expr: Box::new(Expr::new(ExprKind::Variable("d".into()))),
                        property: "title".into(),
                    }),
                    alias: None,
                },
                ProjectColumn {
                    expr: score_call_expr(),
                    alias: Some("s1".into()),
                },
                ProjectColumn {
                    expr: score_call_on_var("s", "text"),
                    alias: Some("s2".into()),
                },
            ],
            distinct: false,
        }
    }

    #[test]
    fn barrier_shape_accepts_second_variable_call() {
        let plan = test_plan(vec![
            node_scan_d(),
            node_scan_s(),
            barrier_scan(20),
            tail_project_dual_var(),
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert_eq!(shape.score_col_idx, Some(1));
        let second = shape.second.expect("second score recorded");
        assert_eq!(second.variable, "s");
        assert_eq!(second.label, "Summary");
        assert_eq!(second.property, "text");
        assert_eq!(second.score_col_idx, 2);
        // The second join composes with a parked skip.
        let plan = test_plan(vec![
            node_scan_d(),
            node_scan_s(),
            barrier_scan(15),
            tail_project_dual_var(),
            skip_limit_op(5),
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert!(shape.second.is_some());
        assert_eq!(shape.skip, 5);
    }

    #[test]
    fn barrier_shape_rejects_second_variable_violations() {
        // Ambiguously labeled second variable: the TEXT triple is unprovable.
        let ambiguous = PlanOp::NodeScan {
            variable: "s".into(),
            label: Some(NodeLabelRef::from("Other")),
            property_projection: None,
        };
        let plan = test_plan(vec![
            node_scan_d(),
            node_scan_s(),
            ambiguous,
            barrier_scan(20),
            tail_project_dual_var(),
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        // A third call stays out of both slices.
        let PlanOp::Project { columns, .. } = tail_project_dual_var() else {
            panic!("tail");
        };
        let mut triple = columns.clone();
        triple.push(ProjectColumn {
            expr: score_call_on("blurb"),
            alias: Some("s3".into()),
        });
        let plan = test_plan(vec![
            node_scan_d(),
            node_scan_s(),
            barrier_scan(20),
            PlanOp::Project {
                columns: triple,
                distinct: false,
            },
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        // Threshold and compound barriers stay single-score for slice 2 too.
        for scan in [barrier_scan_threshold(), {
            let mut scan = barrier_scan_threshold();
            let PlanOp::TextScan { mode, .. } = &mut scan else {
                panic!("scan");
            };
            *mode = TextScanMode::ThresholdTopK {
                cmp: CmpOp::Gt,
                bound: ScanValue::Literal(leaph_gql::Value::Float64(0.5)),
                limit: ScanValue::Literal(leaph_gql::Value::Int64(10)),
                rank: TextTopkRank::ScoreDescNullsLast,
            };
            scan
        }] {
            let plan = test_plan(vec![
                node_scan_d(),
                node_scan_s(),
                scan,
                tail_project_dual_var(),
            ]);
            assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        }
        // DISTINCT plus a slice-2 second call stays rejected.
        let PlanOp::Project { columns, .. } = tail_project_dual_var() else {
            panic!("tail");
        };
        let plan = test_plan(vec![
            node_scan_d(),
            node_scan_s(),
            barrier_scan(20),
            PlanOp::Project {
                columns,
                distinct: true,
            },
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
    }

    #[test]
    fn barrier_shape_accepts_optional_match_prefix_topk() {
        // A pure-traversal OPTIONAL MATCH in the prefix keeps the TopK shape:
        // the scored variable binds inside the optional branch.
        let optional = PlanOp::OptionalMatch { sub_plan: vec![] };
        let plan = test_plan(vec![
            node_scan_d(),
            optional,
            barrier_scan(20),
            tail_project(),
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert_eq!(shape.scan_idx, 2);
        assert!(matches!(
            shape.mode,
            CandidateBarrierMode::TopK {
                limit: 20,
                rank: TextTopkRank::ScoreDescNullsLast
            }
        ));
    }

    #[test]
    fn barrier_shape_accepts_optional_match_threshold_and_compound() {
        let optional = || PlanOp::OptionalMatch { sub_plan: vec![] };
        // Threshold + OPTIONAL MATCH opens with the null-drop contract: the
        // WHERE keeps only TRUE rows, so misses leave before rank.
        let plan = test_plan(vec![
            node_scan_d(),
            optional(),
            barrier_scan_threshold(),
            tail_project_no_score(),
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert!(matches!(shape.mode, CandidateBarrierMode::Threshold { .. }));
        // DISTINCT rides along: dedup runs on the scored-only set after rank.
        let PlanOp::Project { columns, .. } = tail_project_no_score() else {
            panic!("tail");
        };
        let plan = test_plan(vec![
            node_scan_d(),
            optional(),
            barrier_scan_threshold(),
            PlanOp::Project {
                columns,
                distinct: true,
            },
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert!(shape.distinct);
        assert!(matches!(shape.mode, CandidateBarrierMode::Threshold { .. }));
        // Compound + OPTIONAL MATCH opens exact-only with the same drop:
        // misses leave before rank, then the row window truncates the
        // scored-only set.
        let mut scan = barrier_scan(20);
        let PlanOp::TextScan { mode, .. } = &mut scan else {
            panic!("scan");
        };
        *mode = TextScanMode::ThresholdTopK {
            cmp: CmpOp::Gt,
            bound: ScanValue::Literal(leaph_gql::Value::Float64(0.5)),
            limit: ScanValue::Literal(leaph_gql::Value::Int64(10)),
            rank: TextTopkRank::ScoreDescNullsLast,
        };
        let plan = test_plan(vec![
            node_scan_d(),
            optional(),
            scan,
            tail_project_no_score(),
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert!(matches!(
            shape.mode,
            CandidateBarrierMode::Compound {
                limit: 10,
                rank: TextTopkRank::ScoreDescNullsLast,
                ..
            }
        ));
        assert_eq!(shape.skip, 0);
        assert!(!shape.distinct);
        // Compound + DISTINCT + optional stays rejected: dedup bypasses the
        // row cap, so a truncated-then-deduped set could hide survivors.
        let plan = test_plan(vec![
            node_scan_d(),
            optional(),
            barrier_scan_compound(),
            tail_project_distinct(),
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        // Compound + skip + optional stays rejected: OFFSET over a
        // null-padded set has no stable meaning (the planner hoist already
        // refuses the shape; this is the Router-side backstop).
        let plan = test_plan(vec![
            node_scan_d(),
            optional(),
            barrier_scan_compound(),
            tail_project_no_score(),
            skip_limit_op(3),
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        // A second call + threshold + OPTIONAL MATCH stays rejected.
        let PlanOp::Project { columns, .. } = tail_project_dual() else {
            panic!("tail");
        };
        let plan = test_plan(vec![
            node_scan_d(),
            optional(),
            barrier_scan_threshold(),
            PlanOp::Project {
                columns,
                distinct: false,
            },
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        // Skip + threshold + OPTIONAL MATCH stays rejected: the threshold
        // lowering carries no TopK to fuse an OFFSET through.
        let plan = test_plan(vec![
            node_scan_d(),
            optional(),
            barrier_scan_threshold(),
            tail_project_no_score(),
            skip_limit_op(5),
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
    }

    #[test]
    fn barrier_shape_rejects_optional_match_combinations() {
        let optional = || PlanOp::OptionalMatch { sub_plan: vec![] };
        // Threshold mode opens with the null-drop contract (covered as an
        // accept in `barrier_shape_accepts_optional_match_threshold`).
        // Compound mode opens with the exact-only contract (covered as an
        // accept in `barrier_shape_accepts_optional_match_threshold_and_compound`);
        // compound + DISTINCT + optional stays rejected.
        let mut scan = barrier_scan(20);
        let PlanOp::TextScan { mode, .. } = &mut scan else {
            panic!("scan");
        };
        *mode = TextScanMode::ThresholdTopK {
            cmp: CmpOp::Gt,
            bound: ScanValue::Literal(leaph_gql::Value::Float64(0.5)),
            limit: ScanValue::Literal(leaph_gql::Value::Int64(10)),
            rank: TextTopkRank::ScoreDescNullsLast,
        };
        let plan = test_plan(vec![
            node_scan_d(),
            optional(),
            scan,
            tail_project_distinct(),
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        // A second call has no null-row contract: fail closed, with DISTINCT too.
        let plan = test_plan(vec![
            node_scan_d(),
            optional(),
            barrier_scan(20),
            tail_project_dual(),
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        let PlanOp::Project { columns, .. } = tail_project_dual() else {
            panic!("tail");
        };
        let plan = test_plan(vec![
            node_scan_d(),
            optional(),
            barrier_scan(20),
            PlanOp::Project {
                columns,
                distinct: true,
            },
        ]);
        assert!(analyze_candidate_barrier_shape(&plan, &params()).is_err());
        // DISTINCT over an OPTIONAL MATCH prefix is TopK-only, single-score:
        // the whole-row dedup key is null-safe, so identical miss rows
        // collapse while scored rows keep score-separated identity.
        let plan = test_plan(vec![
            node_scan_d(),
            optional(),
            barrier_scan(20),
            tail_project_distinct(),
        ]);
        let shape = analyze_candidate_barrier_shape(&plan, &params()).expect("shape");
        assert!(shape.distinct);
        assert!(matches!(
            shape.mode,
            CandidateBarrierMode::TopK {
                limit: 20,
                rank: TextTopkRank::ScoreDescNullsLast
            }
        ));
    }

    #[test]
    fn rank_candidate_rows_keeps_nulls_last_in_prefix_order() {
        use gleaph_gql_ic::GqlWireValue;
        let row = |key: Option<u64>| CandidatePrefixRow {
            key,
            key2: None,
            values: vec![GqlWireValue::Null],
        };
        let scores: BTreeMap<u64, u32> = [(1, 10), (3, 30)].into_iter().collect();
        let rows = vec![
            row(None),
            row(Some(1)),
            row(None),
            row(Some(3)),
            row(Some(9)),
        ];
        let ranked = rank_candidate_rows(rows, &scores, 20, TextTopkRank::ScoreDescNullsLast);
        // Scored first by (score desc, key asc); unscored non-null key 9 still
        // drops; null rows trail in prefix order.
        assert_eq!(ranked.len(), 4);
        assert_eq!(ranked[0].0, Some(30));
        assert_eq!(ranked[1].0, Some(10));
        assert_eq!(ranked[2].0, None);
        assert_eq!(ranked[3].0, None);
        assert_eq!(ranked[2].1.key, None);
        assert_eq!(ranked[3].1.key, None);
        // Truncation counts null slots: a window of 3 keeps one null row.
        let rows = vec![row(None), row(Some(1)), row(None), row(Some(3))];
        let ranked = rank_candidate_rows(rows, &scores, 3, TextTopkRank::ScoreDescNullsLast);
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].0, Some(30));
        assert_eq!(ranked[1].0, Some(10));
        assert_eq!(ranked[2].0, None);
    }

    #[test]
    fn rank_candidate_rows_orders_ascending_with_null_placement() {
        use gleaph_gql_ic::GqlWireValue;
        let row = |key: Option<u64>| CandidatePrefixRow {
            key,
            key2: None,
            values: vec![GqlWireValue::Null],
        };
        // Equal scores tie-break key-ascending under both directions (the
        // fixture lists key 2 before key 1 so a stable-only sort would fail).
        let scores: BTreeMap<u64, u32> = [(1, 10), (2, 10), (3, 30)].into_iter().collect();
        let rows = vec![
            row(None),
            row(Some(2)),
            row(Some(1)),
            row(None),
            row(Some(3)),
            row(Some(9)),
        ];
        // ASC nulls-last: scored ascending with key-ascending ties, unscored
        // non-null key 9 still drops, nulls trail in prefix order.
        let ranked = rank_candidate_rows(rows, &scores, 20, TextTopkRank::ScoreAscNullsLast);
        assert_eq!(ranked.len(), 5);
        assert_eq!(ranked[0].0, Some(10));
        assert_eq!(ranked[0].1.key, Some(1));
        assert_eq!(ranked[1].0, Some(10));
        assert_eq!(ranked[1].1.key, Some(2));
        assert_eq!(ranked[2].0, Some(30));
        assert_eq!(ranked[3].0, None);
        assert_eq!(ranked[4].0, None);
        // ASC nulls-first: the null group heads in prefix order, then the
        // scored rows ascend exactly as above.
        let rows = vec![
            row(None),
            row(Some(2)),
            row(Some(1)),
            row(None),
            row(Some(3)),
            row(Some(9)),
        ];
        let ranked = rank_candidate_rows(rows, &scores, 20, TextTopkRank::ScoreAscNullsFirst);
        assert_eq!(ranked.len(), 5);
        assert_eq!(ranked[0].0, None);
        assert_eq!(ranked[1].0, None);
        assert_eq!(ranked[2].1.key, Some(1));
        assert_eq!(ranked[3].1.key, Some(2));
        assert_eq!(ranked[4].0, Some(30));
        // LIMIT consumes null slots from the placed side: a window of 3 over
        // [scored, null, scored] keeps one null under nulls-last …
        let rows = vec![row(Some(3)), row(None), row(Some(1))];
        let ranked = rank_candidate_rows(rows, &scores, 2, TextTopkRank::ScoreAscNullsLast);
        assert_eq!(
            ranked.iter().map(|(score, _)| *score).collect::<Vec<_>>(),
            vec![Some(10), Some(30)]
        );
        // … and two nulls under nulls-first.
        let rows = vec![row(Some(3)), row(None), row(Some(1))];
        let ranked = rank_candidate_rows(rows, &scores, 2, TextTopkRank::ScoreAscNullsFirst);
        assert_eq!(
            ranked.iter().map(|(score, _)| *score).collect::<Vec<_>>(),
            vec![None, Some(10)]
        );
    }

    #[test]
    fn second_join_key_returns_none_for_null_primary() {
        use gleaph_gql_ic::GqlWireValue;
        let row = CandidatePrefixRow {
            key: None,
            key2: None,
            values: vec![GqlWireValue::Null],
        };
        assert_eq!(second_join_key(&row, false), None);
    }

    #[test]
    fn second_join_key_selects_identity_per_slice() {
        use gleaph_gql_ic::GqlWireValue;
        let row = CandidatePrefixRow {
            key: Some(11),
            key2: Some(77),
            values: vec![GqlWireValue::Null],
        };
        // Slice 1 reuses the shared document key.
        assert_eq!(second_join_key(&row, false), Some(11));
        // Slice 2 keys off the second variable's element id.
        assert_eq!(second_join_key(&row, true), Some(77));
        // A slice-2 row without a second identity never joins: the retain
        // below drops it exactly like a scoreless row.
        let mut rows = vec![
            row,
            CandidatePrefixRow {
                key: Some(12),
                key2: None,
                values: vec![GqlWireValue::Null],
            },
        ];
        let second_scores: BTreeMap<u64, u32> = [(77, 5)].into_iter().collect();
        rows.retain(|row| {
            second_join_key(row, true).is_some_and(|key| second_scores.contains_key(&key))
        });
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].key, Some(11));
        // Ranking stays on the first score: s2 never reorders.
        let scores: BTreeMap<u64, u32> = [(11, 30), (12, 90)].into_iter().collect();
        let ranked = rank_candidate_rows(rows, &scores, 10, TextTopkRank::ScoreDescNullsLast);
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].0, Some(30));
    }

    #[test]
    fn resolve_residual_call_accepts_bare_calls_only() {
        let (var, prop, query) =
            resolve_residual_call(&score_call_on("blurb")).expect("bare call resolves");
        assert_eq!(var, "d");
        assert_eq!(prop, "blurb");
        assert!(matches!(
            query.text(),
            ScanValue::Literal(leaph_gql::Value::Text(_))
        ));
        assert_eq!(query.matching(), TextMatch::Terms);
        // A wrapped call (score arithmetic) is not a joinable residual.
        let wrapped = Expr::new(ExprKind::BinaryOp {
            op: leaph_gql::ast::BinaryOp::Add,
            left: Box::new(score_call_expr()),
            right: Box::new(score_call_on("blurb")),
        });
        assert!(resolve_residual_call(&wrapped).is_none());
        assert!(resolve_residual_call(&Expr::new(ExprKind::Variable("d".into()))).is_none());
    }

    #[test]
    fn rank_preserves_multiplicity_drops_unmatched_and_truncates() {
        use gleaph_gql_ic::GqlWireValue;
        let rows = vec![
            CandidatePrefixRow {
                key: Some(3),
                key2: None,
                values: vec![GqlWireValue::Int64(3)],
            },
            CandidatePrefixRow {
                key: Some(1),
                key2: None,
                values: vec![GqlWireValue::Int64(1)],
            },
            CandidatePrefixRow {
                key: Some(3),
                key2: None,
                values: vec![GqlWireValue::Int64(33)],
            },
            CandidatePrefixRow {
                key: Some(9),
                key2: None,
                values: vec![GqlWireValue::Int64(9)],
            },
        ];
        let scores: BTreeMap<u64, u32> = [(1, 10), (3, 30)].into_iter().collect();
        let ranked = rank_candidate_rows(rows, &scores, 20, TextTopkRank::ScoreDescNullsLast);
        // Key 9 unmatched (dropped); key 3 twice (both prefix paths survive).
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked[0].1.key, Some(3));
        assert_eq!(ranked[1].1.key, Some(3));
        assert_eq!(ranked[2].1.key, Some(1));
        // Stable within identical (score, key): first prefix occurrence first.
        assert!(matches!(ranked[0].1.values[0], GqlWireValue::Int64(3)));
        assert!(matches!(ranked[1].1.values[0], GqlWireValue::Int64(33)));
        // Truncation keeps the head of the ranked order.
        let rows = vec![
            CandidatePrefixRow {
                key: Some(1),
                key2: None,
                values: vec![],
            },
            CandidatePrefixRow {
                key: Some(3),
                key2: None,
                values: vec![],
            },
        ];
        let ranked = rank_candidate_rows(rows, &scores, 1, TextTopkRank::ScoreDescNullsLast);
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].0, Some(30));
    }

    #[test]
    fn fused_hits_sum_scores_per_key_and_break_ties_by_key() {
        let mut hits = vec![
            TextHitWire { key: 2, score: 2 },
            TextHitWire { key: 1, score: 1 },
        ];
        let extra = vec![
            TextHitWire { key: 2, score: 3 },
            TextHitWire { key: 5, score: 4 },
        ];
        merge_fused_hits(&mut hits, extra);
        assert_eq!(
            hits,
            vec![
                TextHitWire { key: 2, score: 5 },
                TextHitWire { key: 5, score: 4 },
                TextHitWire { key: 1, score: 1 },
            ]
        );
        // A second merge is idempotent for keys already present only when the addition is absent;
        // duplicate keys accumulate (saturating) and the order stays deterministic.
        merge_fused_hits(&mut hits, vec![TextHitWire { key: 2, score: 1 }]);
        assert_eq!(hits[0].key, 2);
        assert_eq!(hits[0].score, 6);
    }

    #[test]
    fn rank_breaks_score_ties_by_key_ascending() {
        use gleaph_gql_ic::GqlWireValue;
        let rows = vec![
            CandidatePrefixRow {
                key: Some(7),
                key2: None,
                values: vec![GqlWireValue::Null],
            },
            CandidatePrefixRow {
                key: Some(2),
                key2: None,
                values: vec![GqlWireValue::Null],
            },
        ];
        let scores: BTreeMap<u64, u32> = [(7, 5), (2, 5)].into_iter().collect();
        let ranked = rank_candidate_rows(rows, &scores, 10, TextTopkRank::ScoreDescNullsLast);
        assert_eq!(ranked[0].1.key, Some(2));
        assert_eq!(ranked[1].1.key, Some(7));
    }
}
